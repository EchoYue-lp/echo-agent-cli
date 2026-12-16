//! IM-only requests keep their direct provider. When a desktop observer exists,
//! the existing dispatcher owns one pair and arbitration across the two futures.
use super::{
    ChannelHumanLoopProvider, HitlDispatcher, HitlRequestScope, HitlScopeResolver,
    PairedHumanLoopProvider, PairedHumanLoopRequest,
};
use echo_agent::error::ReactError;
use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
use futures::future::BoxFuture;
use std::sync::{Arc, Mutex};

pub type ChannelGuiHitlFactory = Arc<
    dyn Fn(
            HitlRequestScope,
            HitlScopeResolver,
            Option<ChannelHitlContext>,
        ) -> Result<Arc<dyn PairedHumanLoopProvider>, ReactError>
        + Send
        + Sync,
>;
pub type ChannelGuiHitlFactorySlot = Arc<Mutex<Option<ChannelGuiHitlFactory>>>;

/// The original storage handles needed by a paired observer. This value has no
/// AppState, Agent, pool or permanent invocation/workspace receipt.
#[derive(Clone)]
pub struct ChannelHitlContext {
    workspace_id: String,
    workspace_generation: String,
    tools: Arc<crate::tool_execution::ToolExecutionRepository>,
    log: Arc<crate::chat_event_log::ChatEventLog>,
}
impl ChannelHitlContext {
    pub fn from_runtime(runtime: &crate::state::ScopedChatRuntime) -> Self {
        Self {
            workspace_id: runtime.execution_scope().workspace_id().into(),
            workspace_generation: runtime.workspace_host_generation().into(),
            tools: runtime.tool_executions(),
            log: runtime.hitl_chat_events(),
        }
    }
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }
    pub fn workspace_generation(&self) -> &str {
        &self.workspace_generation
    }
    pub fn tool_executions(&self) -> Arc<crate::tool_execution::ToolExecutionRepository> {
        self.tools.clone()
    }
    pub fn chat_events(&self) -> Arc<crate::chat_event_log::ChatEventLog> {
        self.log.clone()
    }
}

pub struct ChannelHumanLoopEntry {
    channel: Arc<ChannelHumanLoopProvider>,
    gui: ChannelGuiHitlFactorySlot,
    scope: HitlScopeResolver,
    runtime: Option<ChannelHitlContext>,
}
impl ChannelHumanLoopEntry {
    pub fn new(
        channel: Arc<ChannelHumanLoopProvider>,
        gui: ChannelGuiHitlFactorySlot,
        scope: HitlScopeResolver,
    ) -> Self {
        Self {
            channel,
            gui,
            scope,
            runtime: None,
        }
    }

    pub fn with_runtime(mut self, runtime: crate::state::ScopedChatRuntime) -> Self {
        self.runtime = Some(ChannelHitlContext::from_runtime(&runtime));
        self
    }
}
struct GuiPairedEntry {
    factory: ChannelGuiHitlFactory,
    scope: HitlScopeResolver,
    runtime: Option<ChannelHitlContext>,
    original_provider:
        Mutex<Option<(super::HitlRequestIdentity, Arc<dyn PairedHumanLoopProvider>)>>,
}
impl PairedHumanLoopProvider for GuiPairedEntry {
    fn request_paired(
        &self,
        paired: PairedHumanLoopRequest,
    ) -> BoxFuture<'_, Result<HumanLoopResponse, ReactError>> {
        Box::pin(async move { self.request_observed(paired).await.into_parts().0 })
    }

    fn request_observed(
        &self,
        paired: PairedHumanLoopRequest,
    ) -> BoxFuture<'_, super::ObservedHumanLoopResult> {
        Box::pin(async move {
            let provider = paired.validate().and_then(|()| {
                (self.factory)(
                    paired.identity.scope.clone(),
                    self.scope.clone(),
                    self.runtime.clone(),
                )
            });
            match provider {
                Ok(provider) => {
                    *self
                        .original_provider
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) =
                        Some((paired.identity.clone(), provider.clone()));
                    provider.request_observed(paired).await
                }
                Err(error) => super::ObservedHumanLoopResult::new(Err(error), false),
            }
        })
    }

    fn observe_outcome(
        &self,
        identity: &super::HitlRequestIdentity,
        outcome: super::HitlRequestOutcome,
    ) -> echo_agent::error::Result<bool> {
        // Use the original paired scope even if the active foreground has advanced.
        let original = self
            .original_provider
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|(original, _)| original == identity)
            .map(|(_, provider)| provider.clone());
        match original {
            Some(observer) => observer.observe_outcome(identity, outcome),
            None => Ok(false),
        }
    }
}
impl HumanLoopProvider for ChannelHumanLoopEntry {
    fn request(
        &self,
        request: HumanLoopRequest,
    ) -> BoxFuture<'_, Result<HumanLoopResponse, ReactError>> {
        Box::pin(async move {
            let factory = self
                .gui
                .lock()
                .map_err(|_| {
                    ReactError::Other("Original GUI HITL observer unavailable".to_string())
                })?
                .clone();
            let Some(factory) = factory else {
                return self.channel.request(request).await;
            };
            let dispatcher =
                Arc::new(HitlDispatcher::new().with_scope_resolver(self.scope.clone()));
            let _im = dispatcher
                .register_paired_owned("original IM request", self.channel.clone())
                .await;
            let _gui = dispatcher
                .register_paired_owned(
                    "original desktop observer",
                    Arc::new(GuiPairedEntry {
                        factory,
                        scope: self.scope.clone(),
                        runtime: self.runtime.clone(),
                        original_provider: Mutex::new(None),
                    }),
                )
                .await;
            dispatcher.request(request).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hitl::{ChannelHumanLoopResolution, HitlRequestIdentity};
    use echo_agent::human_loop::HumanLoopKind;
    use tokio::sync::{mpsc, oneshot};

    type GuiDelivery = (PairedHumanLoopRequest, oneshot::Sender<HumanLoopResponse>);
    struct GuiObserver(
        mpsc::UnboundedSender<GuiDelivery>,
        Arc<Mutex<Vec<(HitlRequestIdentity, super::super::HitlRequestOutcome)>>>,
    );
    impl PairedHumanLoopProvider for GuiObserver {
        fn request_paired(
            &self,
            paired: PairedHumanLoopRequest,
        ) -> BoxFuture<'_, Result<HumanLoopResponse, ReactError>> {
            Box::pin(async move {
                paired.validate()?;
                let (answer, response) = oneshot::channel();
                self.0
                    .send((paired, answer))
                    .map_err(|_| ReactError::Other("GUI observer unavailable".into()))?;
                response
                    .await
                    .map_err(|error| ReactError::Other(error.to_string()))
            })
        }

        fn observe_outcome(
            &self,
            identity: &HitlRequestIdentity,
            outcome: super::super::HitlRequestOutcome,
        ) -> echo_agent::error::Result<bool> {
            self.1
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((identity.clone(), outcome));
            Ok(true)
        }
    }

    #[tokio::test]
    async fn real_channel_entry_shares_one_pair_and_rejects_late_answers_after_either_surface_wins()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let log = Arc::new(crate::chat_event_log::ChatEventLog::open(
            directory.path(),
            crate::chat_event_log::ChatEventRetention::default(),
        )?);
        let scope = HitlRequestScope {
            workspace_id: Some("original-workspace".into()),
            conversation_id: Some("original-conversation".into()),
            root_turn_id: Some("original-root".into()),
            turn_id: Some("original-turn".into()),
            channel_id: Some("qqbot".into()),
            sender_incarnation: Some("original-incarnation".into()),
            ..Default::default()
        };
        let observed_scope = scope.clone();
        let resolver: HitlScopeResolver = Arc::new(move || Ok(observed_scope.clone()));
        let channel = Arc::new(
            ChannelHumanLoopProvider::new()
                .with_scope_resolver(resolver.clone())
                .with_journal(log.clone()),
        );
        let mut prompts = channel.subscribe_prompts();
        let (deliver, mut gui_deliveries) = mpsc::unbounded_channel();
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let observer = Arc::new(GuiObserver(deliver, outcomes.clone()));
        let factory_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = factory_calls.clone();
        let factory: ChannelGuiHitlFactory = Arc::new(move |_, _, _| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(observer.clone())
        });
        let entry = Arc::new(ChannelHumanLoopEntry::new(
            channel.clone(),
            Arc::new(Mutex::new(Some(factory))),
            resolver,
        ));
        let mut old_identity: Option<HitlRequestIdentity> = None;
        for kind in [
            HumanLoopKind::Approval,
            HumanLoopKind::Input,
            HumanLoopKind::Selection,
        ] {
            // IM first, GUI first, and both submissions in the same executor turn.
            for winner in 0..3 {
                let (mut request, expected_task_id, answer, response) = match kind {
                    HumanLoopKind::Approval => (
                        HumanLoopRequest::approval("read", serde_json::json!({})),
                        None,
                        "y",
                        HumanLoopResponse::Approved,
                    ),
                    HumanLoopKind::Input => (
                        HumanLoopRequest::input("中文输入🙂"),
                        None,
                        "中文\n🙂",
                        HumanLoopResponse::Text("中文\n🙂".into()),
                    ),
                    HumanLoopKind::Selection => (
                        HumanLoopRequest::selection("task", "choose", vec!["Continue".into()]),
                        Some("task"),
                        "1",
                        HumanLoopResponse::Selection {
                            selection: "Continue".into(),
                            instructions: None,
                        },
                    ),
                };
                // Expected scope comes from this fixture's inputs, not the
                // delivered pair: only Selection explicitly supplies a task.
                let expected_scope = HitlRequestScope {
                    task_id: expected_task_id.map(str::to_owned),
                    ..scope.clone()
                };
                request.request_id = Some("reused-original-id".into());
                request.timeout = Some(std::time::Duration::from_secs(2));
                let actor = entry.clone();
                let waiting = tokio::spawn(async move { actor.request(request).await });
                let (paired, gui_answer) =
                    tokio::time::timeout(std::time::Duration::from_secs(2), gui_deliveries.recv())
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("GUI delivery missing"))?;
                let prompt =
                    tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv())
                        .await??;
                assert_eq!(paired.identity.scope, expected_scope);
                assert_eq!(paired.identity.request_id, "reused-original-id");
                assert!(prompt.contains(&paired.identity.response_target));
                if let Some(old) = old_identity.as_ref() {
                    assert_ne!(old.response_target, paired.identity.response_target);
                    assert!(matches!(
                        channel.try_resolve_message(&format!(
                            "/reply {} {answer}",
                            old.response_target
                        )),
                        ChannelHumanLoopResolution::Rejected(_)
                    ));
                }
                if winner != 1 {
                    assert!(matches!(
                        channel.try_resolve_message(&format!(
                            "/reply {} {answer}",
                            paired.identity.response_target
                        )),
                        ChannelHumanLoopResolution::Resolved(_)
                    ));
                }
                if winner != 0 {
                    gui_answer
                        .send(response)
                        .map_err(|_| anyhow::anyhow!("eligible GUI future disappeared"))?;
                }
                let result =
                    tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await???;
                assert!(matches!(
                    (&kind, result),
                    (HumanLoopKind::Approval, HumanLoopResponse::Approved)
                        | (HumanLoopKind::Input, HumanLoopResponse::Text(_))
                        | (
                            HumanLoopKind::Selection,
                            HumanLoopResponse::Selection { .. }
                        )
                ));
                let expected = if kind == HumanLoopKind::Approval {
                    super::super::HitlRequestOutcome::Approved
                } else {
                    super::super::HitlRequestOutcome::Answered
                };
                assert!(
                    outcomes
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .is_empty(),
                    "the GUI observer must not duplicate the channel journal writer"
                );
                let replay = log.replay(
                    "original-workspace",
                    Some("original-conversation"),
                    "original-root",
                    0,
                )?;
                let recorded: Vec<_> = replay
                    .events
                    .iter()
                    .filter_map(|event| match &event.payload {
                        crate::chat_driver::ChatDriverEvent::HitlRequestReleased {
                            identity,
                            outcome: Some(outcome),
                        } if identity == &paired.identity => Some(*outcome),
                        _ => None,
                    })
                    .collect();
                assert_eq!(recorded, vec![expected]);
                assert!(!matches!(
                    channel.try_resolve_message(&format!(
                        "/reply {} {answer}",
                        paired.identity.response_target
                    )),
                    ChannelHumanLoopResolution::Resolved(_)
                ));
                old_identity = Some(paired.identity);
                // A front-removal notification may announce no pending work.
                while prompts.try_recv().is_ok() {}
            }
        }
        assert_eq!(
            factory_calls.load(std::sync::atomic::Ordering::SeqCst),
            9,
            "outcome observation must reuse the original admitted GUI provider, not resolve another instance"
        );
        Ok(())
    }

    #[tokio::test]
    async fn gui_outcome_reuses_the_original_provider_when_embedding_has_no_journal()
    -> anyhow::Result<()> {
        let channel = Arc::new(ChannelHumanLoopProvider::new());
        let (deliver, mut received) = mpsc::unbounded_channel();
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let original = Arc::new(GuiObserver(deliver, outcomes.clone()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let factory: ChannelGuiHitlFactory = Arc::new(move |_, _, _| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(original.clone())
        });
        let entry = Arc::new(ChannelHumanLoopEntry::new(
            channel,
            Arc::new(Mutex::new(Some(factory))),
            Arc::new(|| Ok(Default::default())),
        ));
        let actor = entry.clone();
        let task = tokio::spawn(async move {
            actor
                .request(HumanLoopRequest::input("original GUI reply"))
                .await
        });
        let (paired, answer) =
            tokio::time::timeout(std::time::Duration::from_secs(2), received.recv())
                .await?
                .ok_or_else(|| anyhow::anyhow!("original GUI provider did not receive pair"))?;
        answer
            .send(HumanLoopResponse::Text("original GUI answer".into()))
            .map_err(|_| anyhow::anyhow!("original GUI response owner disappeared"))?;
        assert!(
            matches!(task.await??,HumanLoopResponse::Text(text) if text=="original GUI answer")
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "outcome must not create another GUI provider or choose a new scope"
        );
        assert_eq!(
            *outcomes.lock().unwrap_or_else(|error| error.into_inner()),
            vec![(paired.identity, super::super::HitlRequestOutcome::Answered)]
        );
        Ok(())
    }

    #[tokio::test]
    async fn absent_desktop_factory_keeps_original_direct_im_provider() -> anyhow::Result<()> {
        let channel = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = channel.subscribe_prompts();
        let entry = Arc::new(ChannelHumanLoopEntry::new(
            channel.clone(),
            Default::default(),
            Arc::new(|| Ok(HitlRequestScope::default())),
        ));
        let waiting =
            tokio::spawn(async move { entry.request(HumanLoopRequest::input("direct")).await });
        let prompt =
            tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
        let target = prompt
            .split_whitespace()
            .skip_while(|word| *word != "/reply")
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("target missing"))?;
        assert!(matches!(
            channel.try_resolve_message(&format!("/reply {target} original IM answer")),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        assert!(
            matches!(waiting.await??, HumanLoopResponse::Text(text) if text == "original IM answer")
        );
        Ok(())
    }
}
