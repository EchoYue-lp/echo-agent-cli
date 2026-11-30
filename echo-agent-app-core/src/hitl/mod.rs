//! HITL (Human-in-the-Loop) unification module.
//!
//! Provides a dispatcher that routes approval/input requests to the
//! 当前GUI与IM渠道；dispatcher、配对身份和请求结算保持原权威。

pub mod channel_entry;
pub mod channel_provider;
pub(crate) mod delegated;
mod execution;
pub use delegated::{
    current_invocation_hitl_receipt, invocation_request_scope, invocation_routed_provider,
};
pub use execution::InvocationHitlReceipt;
pub mod dispatcher;
pub mod outcome;
pub mod pairing;

pub use channel_provider::{ChannelHumanLoopProvider, ChannelHumanLoopResolution};
pub use dispatcher::{HitlDispatcher, HitlProviderRegistration};
pub use outcome::{HitlOutcomeGuard, HitlRequestOutcome, ObservedHumanLoopResult};
pub use pairing::{
    HitlRequestIdentity, HitlRequestKind, HitlRequestScope, HitlScopeResolver,
    PairedHumanLoopProvider, PairedHumanLoopRequest, pair_request,
};

pub use channel_entry::{
    ChannelGuiHitlFactory, ChannelGuiHitlFactorySlot, ChannelHitlContext, ChannelHumanLoopEntry,
};

/// Cached providers retain neither a turn's transport nor its stream owner.
struct TurnProvider {
    original: std::sync::Weak<dyn echo_agent::human_loop::HumanLoopProvider>,
    journal: Option<(
        std::sync::Weak<crate::chat_event_log::ChatJournalSession>,
        crate::chat_event_log::ChatJournalCompletion,
    )>,
}

impl echo_agent::human_loop::HumanLoopProvider for TurnProvider {
    fn request(
        &self,
        mut request: echo_agent::human_loop::HumanLoopRequest,
    ) -> futures::future::BoxFuture<
        '_,
        echo_agent::error::Result<echo_agent::human_loop::HumanLoopResponse>,
    > {
        let provider = self.original.upgrade();
        let journal = self
            .journal
            .as_ref()
            .map(|(journal, completion)| (journal.upgrade(), completion.clone()));
        Box::pin(async move {
            let provider = provider.ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "original turn human-loop owner is no longer active".into(),
                )
            })?;
            if let Some((journal, completion)) = journal {
                let began = tokio::time::Instant::now();
                let budget = pairing::effective_request_timeout(request.timeout);
                let flush = async move {
                    match journal {
                        Some(journal) => journal.flush().await,
                        None => completion.await.map_err(|failure| {
                            echo_agent::error::ReactError::Other(format!(
                                "{}: {}",
                                failure.code, failure.message
                            ))
                        }),
                    }
                };
                match tokio::time::timeout(budget, flush).await {
                    Ok(result) => result?,
                    Err(_) => return Ok(echo_agent::human_loop::HumanLoopResponse::Timeout),
                }
                let Some(remaining) = budget.checked_sub(began.elapsed()) else {
                    return Ok(echo_agent::human_loop::HumanLoopResponse::Timeout);
                };
                if remaining.is_zero() {
                    return Ok(echo_agent::human_loop::HumanLoopResponse::Timeout);
                }
                request.timeout = Some(remaining);
            }
            provider.request(request).await
        })
    }
}

/// The active ChatResources/request owns the provider; an idle Agent does not.
#[cfg(any(feature = "channels", test))]
pub(crate) fn turn_owned_human_loop_provider(
    provider: &std::sync::Arc<dyn echo_agent::human_loop::HumanLoopProvider>,
) -> std::sync::Arc<dyn echo_agent::human_loop::HumanLoopProvider> {
    std::sync::Arc::new(TurnProvider {
        original: std::sync::Arc::downgrade(provider),
        journal: None,
    })
}

pub(crate) fn turn_owned_human_loop_provider_with_journal(
    provider: &std::sync::Arc<dyn echo_agent::human_loop::HumanLoopProvider>,
    journal: &std::sync::Arc<crate::chat_event_log::ChatJournalSession>,
) -> std::sync::Arc<dyn echo_agent::human_loop::HumanLoopProvider> {
    std::sync::Arc::new(TurnProvider {
        original: std::sync::Arc::downgrade(provider),
        journal: Some((
            std::sync::Arc::downgrade(journal),
            journal.completion_receipt(),
        )),
    })
}

#[cfg(test)]
mod turn_provider_tests {
    use super::turn_owned_human_loop_provider;
    use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
    use std::sync::Arc;
    use tokio::sync::Notify;

    struct OriginalProvider {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl HumanLoopProvider for OriginalProvider {
        fn request(
            &self,
            _request: HumanLoopRequest,
        ) -> futures::future::BoxFuture<'_, echo_agent::error::Result<HumanLoopResponse>> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(HumanLoopResponse::Text("原请求的回答".into()))
            })
        }
    }

    #[tokio::test]
    async fn cached_agent_provider_does_not_retain_an_idle_turn() {
        let original: Arc<dyn HumanLoopProvider> = Arc::new(OriginalProvider {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        });
        let weak = Arc::downgrade(&original);
        let cached = turn_owned_human_loop_provider(&original);
        drop(original);
        assert!(weak.upgrade().is_none());
        assert!(
            cached
                .request(HumanLoopRequest::input("late request"))
                .await
                .is_err_and(|error| error.to_string().contains("no longer active"))
        );
    }

    #[tokio::test]
    async fn active_request_retains_original_provider_until_its_real_answer() -> anyhow::Result<()>
    {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let original: Arc<dyn HumanLoopProvider> = Arc::new(OriginalProvider {
            entered: entered.clone(),
            release: release.clone(),
        });
        let weak = Arc::downgrade(&original);
        let cached = turn_owned_human_loop_provider(&original);
        let request = tokio::spawn(async move {
            cached
                .request(HumanLoopRequest::input("original request"))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified()).await?;
        drop(original);
        assert!(weak.upgrade().is_some());
        release.notify_one();
        assert!(matches!(request.await??, HumanLoopResponse::Text(text) if text == "原请求的回答"));
        assert!(weak.upgrade().is_none());
        Ok(())
    }

    async fn blocked_stream_prefix() -> anyhow::Result<(
        tempfile::TempDir,
        Arc<crate::chat_event_log::ChatJournalSession>,
        Arc<crate::chat_event_log::ChatEventLog>,
        Arc<Notify>,
    )> {
        use crate::chat_driver::ChatDriverEvent;
        use crate::chat_event_log::{
            ChatEventLog, ChatEventRetention, ChatJournalBatchObserver,
            bind_owned_run_chat_session_with_observer,
        };
        use echo_agent::agent::{AgentEvent, AssistantMessageBlock, AssistantPhase};
        use echo_agent::runtime::{EventEnvelope, EventIdentity};
        let directory = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            directory.path(),
            ChatEventRetention::default(),
        )?);
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let observed_entered = entered.clone();
        let observed_release = release.clone();
        let observer: ChatJournalBatchObserver = Arc::new(move |_| {
            let entered = observed_entered.clone();
            let release = observed_release.clone();
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Ok(())
            })
        });
        let journal = Arc::new(bind_owned_run_chat_session_with_observer(
            log.clone(),
            "workspace".into(),
            "conversation".into(),
            "root".into(),
            Vec::new(),
            tokio_util::sync::CancellationToken::new(),
            observer,
        ));
        let identity = EventIdentity::for_chat(Some("conversation".into()), "root", "root", None)?;
        journal
            .on_event(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                &identity,
                1,
                None,
                AgentEvent::AssistantMessage {
                    block: AssistantMessageBlock {
                        provider_source: None,
                        block_id: "block".into(),
                        request_id: "request".into(),
                        sequence: 1,
                        phase: AssistantPhase::Commentary,
                        delta: "未提交的原增量🙂".into(),
                        complete: false,
                        provider: None,
                        reasoning: None,
                    },
                },
            )?)))
            .await?;
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified()).await?;
        Ok((directory, journal, log, release))
    }

    #[tokio::test]
    async fn canonical_hitl_waits_for_original_pending_stream_batch() -> anyhow::Result<()> {
        use crate::chat_driver::ChatDriverEvent;
        use echo_agent::agent::AgentEvent;
        let (_directory, journal, log, release) = blocked_stream_prefix().await?;
        let channel = Arc::new(
            super::ChannelHumanLoopProvider::new()
                .with_scope(super::HitlRequestScope {
                    workspace_id: Some("workspace".into()),
                    conversation_id: Some("conversation".into()),
                    root_turn_id: Some("root".into()),
                    turn_id: Some("root".into()),
                    ..Default::default()
                })
                .with_journal(log.clone()),
        );
        let mut prompts = channel.subscribe_prompts();
        let original: Arc<dyn HumanLoopProvider> = channel.clone();
        let provider = super::turn_owned_human_loop_provider_with_journal(&original, &journal);
        let mut request = HumanLoopRequest::input("原请求");
        request.timeout = Some(std::time::Duration::from_secs(2));
        let waiting = provider.request(request);
        futures::pin_mut!(waiting);
        // One poll reaches the asynchronous flush. The original provider must
        // not publish its prompt while the accepted prefix is still blocked.
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        assert!(matches!(
            prompts.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        release.notify_one();
        let answer = async {
            let prompt =
                tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
            let replay = log.replay("workspace", Some("conversation"), "root", 0)?;
            let source = replay.events.iter().position(|event| matches!(&event.payload,
                ChatDriverEvent::Agent(envelope) if matches!(&envelope.payload, AgentEvent::AssistantMessage { .. })))
                .ok_or_else(|| anyhow::anyhow!("original source prefix missing"))?;
            let wait = replay
                .events
                .iter()
                .position(|event| matches!(&event.payload, ChatDriverEvent::InputRequest { .. }))
                .ok_or_else(|| anyhow::anyhow!("canonical wait missing"))?;
            assert!(source < wait);
            let target = prompt
                .split_whitespace()
                .skip_while(|word| *word != "/reply")
                .nth(1)
                .ok_or_else(|| anyhow::anyhow!("original reply target missing"))?;
            assert!(matches!(
                channel.try_resolve_message(&format!("/reply {target} 原回答")),
                super::ChannelHumanLoopResolution::Resolved(_)
            ));
            Ok::<(), anyhow::Error>(())
        };
        let (response, answered) = tokio::join!(waiting, answer);
        answered?;
        assert!(matches!(response?, HumanLoopResponse::Text(text) if text == "原回答"));
        journal.close().await?;
        Ok(())
    }

    #[derive(Default)]
    struct BudgetProbe(std::sync::Mutex<Vec<Option<std::time::Duration>>>);
    impl HumanLoopProvider for BudgetProbe {
        fn request(
            &self,
            request: HumanLoopRequest,
        ) -> futures::future::BoxFuture<'_, echo_agent::error::Result<HumanLoopResponse>> {
            self.0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(request.timeout);
            Box::pin(async { Ok(HumanLoopResponse::Text("accepted".into())) })
        }
    }

    #[tokio::test]
    async fn default_and_capped_hitl_budgets_include_original_flush_time() -> anyhow::Result<()> {
        for configured in [None, Some(std::time::Duration::from_secs(600))] {
            let (_directory, journal, _log, release) = blocked_stream_prefix().await?;
            let probe = Arc::new(BudgetProbe::default());
            let original: Arc<dyn HumanLoopProvider> = probe.clone();
            let provider = super::turn_owned_human_loop_provider_with_journal(&original, &journal);
            let mut request = HumanLoopRequest::input("budget");
            request.timeout = configured;
            let waiting = provider.request(request);
            futures::pin_mut!(waiting);
            assert!(futures::poll!(waiting.as_mut()).is_pending());
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert!(
                probe
                    .0
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .is_empty()
            );
            release.notify_one();
            let response =
                tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await??;
            assert!(matches!(response, HumanLoopResponse::Text(text) if text == "accepted"));
            let remaining = probe
                .0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .last()
                .copied()
                .flatten()
                .ok_or_else(|| anyhow::anyhow!("effective original budget missing"))?;
            assert!(!remaining.is_zero());
            assert!(remaining < std::time::Duration::from_secs(300));
            journal.close().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn exhausted_hitl_budget_never_enters_the_original_provider() -> anyhow::Result<()> {
        let (_directory, journal, _log, release) = blocked_stream_prefix().await?;
        let probe = Arc::new(BudgetProbe::default());
        let original: Arc<dyn HumanLoopProvider> = probe.clone();
        let provider = super::turn_owned_human_loop_provider_with_journal(&original, &journal);
        let mut request = HumanLoopRequest::input("expired budget");
        request.timeout = Some(std::time::Duration::ZERO);
        assert!(matches!(
            provider.request(request).await?,
            HumanLoopResponse::Timeout
        ));
        assert!(
            probe
                .0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        release.notify_one();
        journal.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn invocation_descendant_keeps_transport_after_parent_stream_commits()
    -> anyhow::Result<()> {
        let (_directory, journal, _log, release) = blocked_stream_prefix().await?;
        let probe = Arc::new(BudgetProbe::default());
        let original: Arc<dyn HumanLoopProvider> = probe;
        let weak = Arc::downgrade(&original);
        let invocation = echo_agent::tools::InvocationResourceGuard::new(original.clone());
        let provider = super::turn_owned_human_loop_provider_with_journal(&original, &journal);
        release.notify_one();
        journal.close().await?;
        drop(journal);
        drop(original);
        assert!(weak.upgrade().is_some());
        assert!(
            matches!(provider.request(HumanLoopRequest::input("original descendant")).await?,
            HumanLoopResponse::Text(text) if text == "accepted")
        );
        drop(invocation);
        assert!(weak.upgrade().is_none());
        assert!(
            provider
                .request(HumanLoopRequest::input("expired descendant"))
                .await
                .is_err()
        );
        Ok(())
    }
}
