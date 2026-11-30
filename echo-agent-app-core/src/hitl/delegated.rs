//! 原surface传输的调用级派生。允许独立子调用在同一窗口/渠道请求人工输入，
//! 配对权威使用子调用自己的运行坐标，不借父前台journal或任务局部状态。
use super::HitlRequestScope;
use echo_agent::error::{ReactError, Result};
use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
use futures::future::BoxFuture;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct DelegatedHitlBinding {
    pub(crate) source: HitlRequestScope,
    pub(crate) target: HitlRequestScope,
    pub(crate) receipt: Option<super::InvocationHitlReceipt>,
}

tokio::task_local! {
    static DELEGATED_HITL: Arc<DelegatedHitlBinding>;
}

fn accepts_coordinate(
    actual: &Option<String>,
    expected: &Option<String>,
    target: &Option<String>,
) -> bool {
    actual
        .as_ref()
        .is_none_or(|value| expected.as_ref() == Some(value) || target.as_ref() == Some(value))
}

/// 只有原宿主行为scope才能安装此重绑定；来自其它surface的显式身份一律拒绝。
/// channel/sender/session传输身份保留，替换的只是已绑定子调用的运行坐标。
pub(crate) fn override_scope(source: &HitlRequestScope) -> Result<Option<HitlRequestScope>> {
    let binding = DELEGATED_HITL.try_with(Clone::clone).ok();
    let Some(binding) = binding else {
        return Ok(None);
    };
    let coordinates = [
        (
            &source.workspace_id,
            &binding.source.workspace_id,
            &binding.target.workspace_id,
        ),
        (
            &source.host_generation,
            &binding.source.host_generation,
            &binding.target.host_generation,
        ),
        (
            &source.conversation_id,
            &binding.source.conversation_id,
            &binding.target.conversation_id,
        ),
        (
            &source.root_turn_id,
            &binding.source.root_turn_id,
            &binding.target.root_turn_id,
        ),
    ];
    if coordinates
        .into_iter()
        .any(|(actual, expected, target)| !accepts_coordinate(actual, expected, target))
    {
        return Err(ReactError::Other(
            "delegated HITL transport belongs to another original scope".into(),
        ));
    }
    let mut scope = source.clone();
    scope.workspace_id = binding.target.workspace_id.clone();
    scope.host_generation = binding.target.host_generation.clone();
    scope.conversation_id = binding.target.conversation_id.clone();
    scope.root_turn_id = binding.target.root_turn_id.clone();
    scope.turn_id = binding.target.turn_id.clone();
    scope.run_id = binding.target.run_id.clone();
    Ok(Some(scope))
}

/// 原物理传输可继续被监督子调用持有；每个请求先flush子调用自己的journal。
struct DelegatedProvider {
    original: Option<Arc<dyn HumanLoopProvider>>,
    journal: Arc<crate::chat_event_log::ChatJournalSession>,
    binding: Arc<DelegatedHitlBinding>,
    cancel: echo_agent::agent::CancellationToken,
}

impl HumanLoopProvider for DelegatedProvider {
    fn request(&self, request: HumanLoopRequest) -> BoxFuture<'_, Result<HumanLoopResponse>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Err(ReactError::Other(
                    "delegated HITL invocation is cancelled".into(),
                ));
            }
            let original = self.original.as_ref().ok_or_else(|| {
                ReactError::Other("HITL is unavailable for this original invocation".into())
            })?;
            self.journal.flush().await?;
            DELEGATED_HITL
                .scope(self.binding.clone(), original.request(request))
                .await
        })
    }
}

pub(crate) fn provider(
    original: Option<Arc<dyn HumanLoopProvider>>,
    journal: Arc<crate::chat_event_log::ChatJournalSession>,
    binding: DelegatedHitlBinding,
    cancel: echo_agent::agent::CancellationToken,
) -> Arc<dyn HumanLoopProvider> {
    Arc::new(DelegatedProvider {
        original,
        journal,
        binding: Arc::new(binding),
        cancel,
    })
}

/// 独立Run先保存原传输来源；后续有限turn换身份时不丢失最初surface归属。
struct SourceTransport {
    original: Arc<dyn HumanLoopProvider>,
    source: HitlRequestScope,
}
impl HumanLoopProvider for SourceTransport {
    fn request(&self, request: HumanLoopRequest) -> BoxFuture<'_, Result<HumanLoopResponse>> {
        Box::pin(async move {
            match DELEGATED_HITL.try_with(Clone::clone).ok() {
                Some(current) => {
                    DELEGATED_HITL
                        .scope(
                            Arc::new(DelegatedHitlBinding {
                                source: self.source.clone(),
                                target: current.target.clone(),
                                receipt: current.receipt.clone(),
                            }),
                            self.original.request(request),
                        )
                        .await
                }
                None => self.original.request(request).await,
            }
        })
    }
}

pub(crate) fn retain_source_transport(
    original: Arc<dyn HumanLoopProvider>,
    source: HitlRequestScope,
) -> Arc<dyn HumanLoopProvider> {
    Arc::new(SourceTransport { original, source })
}

pub(crate) fn resources_scope(
    resources: &crate::chat_resources::ChatResources,
) -> HitlRequestScope {
    HitlRequestScope {
        workspace_id: Some(resources.execution_scope.workspace_id().to_owned()),
        host_generation: resources
            .workspace_io_receipt
            .as_ref()
            .map(|receipt| receipt.host_generation().to_owned()),
        conversation_id: resources.conv_id.clone(),
        root_turn_id: (!resources.root_message_id.is_empty())
            .then(|| resources.root_message_id.clone()),
        turn_id: (!resources.root_message_id.is_empty()).then(|| resources.root_message_id.clone()),
        ..Default::default()
    }
}

/// GUI入口在接纳时提供原观察factory与已捕获runtime；子调用仅派生自己的
/// request owner，不从当前窗口焦点或全局provider注册表重新发现路由。
struct InvocationRoutedProvider {
    original: Arc<dyn HumanLoopProvider>,
    factory: super::ChannelGuiHitlFactory,
    runtime: super::ChannelHitlContext,
}
impl HumanLoopProvider for InvocationRoutedProvider {
    fn request(&self, request: HumanLoopRequest) -> BoxFuture<'_, Result<HumanLoopResponse>> {
        Box::pin(async move {
            let Some(binding) = DELEGATED_HITL.try_with(Clone::clone).ok() else {
                return self.original.request(request).await;
            };
            let target = binding.target.clone();
            let fixed_target = target.clone();
            let resolver: super::HitlScopeResolver = Arc::new(move || Ok(fixed_target.clone()));
            let provider = (self.factory)(target.clone(), resolver, Some(self.runtime.clone()))?;
            let paired = super::pair_request(request, target)?;
            let mut outcome =
                super::HitlOutcomeGuard::new(paired.identity.clone(), |identity, outcome| {
                    provider.observe_outcome(identity, outcome).map(|_| ())
                });
            let (response, selected) = provider.request_observed(paired).await.into_parts();
            outcome.finish(selected);
            response
        })
    }
}

pub fn invocation_routed_provider(
    original: Arc<dyn HumanLoopProvider>,
    factory: super::ChannelGuiHitlFactory,
    runtime: super::ChannelHitlContext,
) -> Arc<dyn HumanLoopProvider> {
    Arc::new(InvocationRoutedProvider {
        original,
        factory,
        runtime,
    })
}

/// 原provider的准入与结算检查使用相同的调用派生，不能只在pair阶段换身份。
pub fn invocation_request_scope(scope: HitlRequestScope) -> Result<HitlRequestScope> {
    Ok(override_scope(&scope)?.unwrap_or(scope))
}

/// 仅当前真实调用在请求future内可取得的密封执行收据。
pub fn current_invocation_hitl_receipt() -> Option<super::InvocationHitlReceipt> {
    DELEGATED_HITL
        .try_with(|binding| binding.receipt.clone())
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent() -> HitlRequestScope {
        HitlRequestScope {
            workspace_id: Some("scope-a".into()),
            host_generation: Some("host-a".into()),
            conversation_id: Some("parent-conversation".into()),
            root_turn_id: Some("parent-root".into()),
            turn_id: Some("parent-turn".into()),
            channel_id: Some("original-channel".into()),
            channel_conversation_id: Some("original-channel-conversation".into()),
            sender_id: Some("original-sender".into()),
            sender_incarnation: Some("original-incarnation".into()),
            ..Default::default()
        }
    }

    fn binding() -> Arc<DelegatedHitlBinding> {
        Arc::new(DelegatedHitlBinding {
            source: parent(),
            receipt: None,
            target: HitlRequestScope {
                workspace_id: Some("scope-a".into()),
                host_generation: Some("host-a".into()),
                conversation_id: Some("child-conversation".into()),
                root_turn_id: Some("child-execution".into()),
                turn_id: Some("child-turn".into()),
                run_id: Some("original-run".into()),
                ..Default::default()
            },
        })
    }

    #[tokio::test]
    async fn child_pair_owns_its_turn_and_preserves_original_channel_transport() -> Result<()> {
        let original = parent();
        DELEGATED_HITL
            .scope(binding(), async {
                let paired = super::super::pair_request(
                    HumanLoopRequest::input("需要确认中文🙂"),
                    original.clone(),
                )?;
                paired.validate()?;
                assert_eq!(
                    paired.identity.scope.conversation_id.as_deref(),
                    Some("child-conversation")
                );
                assert_eq!(
                    paired.identity.scope.root_turn_id.as_deref(),
                    Some("child-execution")
                );
                assert_eq!(
                    paired.identity.scope.run_id.as_deref(),
                    Some("original-run")
                );
                assert_eq!(paired.identity.scope.channel_id, original.channel_id);
                assert_eq!(
                    paired.identity.scope.channel_conversation_id,
                    original.channel_conversation_id
                );
                assert_eq!(paired.identity.scope.sender_id, original.sender_id);
                assert_eq!(
                    paired.identity.scope.sender_incarnation,
                    original.sender_incarnation
                );
                assert!(!original.accepts(&paired.identity.scope));
                Ok::<(), echo_agent::error::ReactError>(())
            })
            .await?;
        assert!(
            override_scope(&original)?.is_none(),
            "child invocation scope leaked into caller"
        );
        Ok(())
    }

    #[tokio::test]
    async fn child_pair_rejects_another_workspace_generation_or_source_conversation() {
        DELEGATED_HITL
            .scope(binding(), async {
                for bad in [
                    HitlRequestScope {
                        workspace_id: Some("scope-b".into()),
                        ..parent()
                    },
                    HitlRequestScope {
                        host_generation: Some("host-b".into()),
                        ..parent()
                    },
                    HitlRequestScope {
                        conversation_id: Some("another-parent".into()),
                        ..parent()
                    },
                ] {
                    assert!(
                        super::super::pair_request(HumanLoopRequest::input("must reject"), bad)
                            .is_err()
                    );
                }
            })
            .await;
    }
}
