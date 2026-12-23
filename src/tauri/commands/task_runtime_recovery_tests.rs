//! 复用真实SQL runtime、Framework driver/tool事件与同一IPC实现；不手填current行。
use super::*;
use echo_agent::agent::{
    Agent, AgentEvent, CancellationToken, EventEnvelope, EventIdentity, ReactAgentBuilder,
};
use echo_agent::runtime::{AgentTurnDriver, EventSink, SinkControl, TurnRequest};
use echo_agent::tools::{Tool, ToolFailureCategory, ToolParameters, ToolResult};
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicUsize, Ordering};

struct EffectProbe(Arc<AtomicUsize>);
impl Tool for EffectProbe {
    fn name(&self) -> &str {
        "recovery_effect_probe"
    }
    fn description(&self) -> &str {
        "Produce one controlled partial effect for recovery validation"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{}})
    }
    fn execute<'a>(
        &'a self,
        _: ToolParameters,
    ) -> BoxFuture<'a, echo_agent::error::Result<ToolResult>> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::failure(
                ToolFailureCategory::PartialSideEffect,
                "controlled effect occurred; inspect before releasing its recovery barrier",
            ))
        })
    }
}

struct OriginalEffectSink {
    store: Arc<TaskRuntimeStore>,
    run: String,
    execution: String,
}
#[async_trait::async_trait]
impl EventSink for OriginalEffectSink {
    async fn on_event(&self, envelope: EventEnvelope) -> echo_agent::error::Result<SinkControl> {
        if matches!(
            &envelope.payload,
            AgentEvent::ToolCall { .. } | AgentEvent::ToolResult { .. }
        ) && (envelope.run_id.as_ref().map(|value| value.as_str()) != Some(self.run.as_str())
            || envelope.execution_id.as_ref().map(|value| value.as_str())
                != Some(self.execution.as_str()))
        {
            return Err(echo_agent::error::ReactError::Other(
                "tool source left its original invocation".into(),
            ));
        }
        match envelope.payload {
            AgentEvent::ToolCall {
                call_id,
                invocation,
            } => self.store.record_tool_started(
                &self.run,
                &self.execution,
                &call_id,
                &invocation.name,
                false,
            ),
            AgentEvent::ToolResult { .. } => {
                // 工具已产生实际效果，此处注入“终态观察丢失”；保原Running
                // 来源，让真正恢复逻辑形成UNKNOWN屏障，不伪造RecoveryBlocked。
                return Err(echo_agent::error::ReactError::Other(
                    "controlled loss of original tool terminal observation".into(),
                ));
            }
            _ => Ok(()),
        }
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(SinkControl::Continue)
    }
}

async fn original_state(
    root: &std::path::Path,
) -> anyhow::Result<echo_agent_app_core::api::AppState> {
    use echo_agent_app_core::api as core;
    let agent = core::agent_handle::AgentHandle::new(
        ReactAgentBuilder::new()
            .system_prompt("recovery IPC original owner")
            .build()?,
    );
    core::AppState::from_shared(
        agent,
        None,
        Arc::new(core::hitl::HitlDispatcher::new()),
        Some(core::infra::create_conversation_store_in(root)?),
        Some(core::infra::create_runtime_state_store_in(root)?),
        Default::default(),
        Arc::new(core::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            root.join("mcp.json"),
            Default::default(),
        )),
        core::product_data_io::ProductDataIoService::new(),
    )
}

#[tokio::test]
async fn inspected_recovery_ipc_releases_only_the_exact_barrier_without_resume_or_replay()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let state = original_state(directory.path()).await?;
    let original_control = state
        .workspace_access()
        .workspace_control_for_scope("global")
        .await?;
    let generation = original_control.generation();
    let runtime = original_control.runtime().clone();
    let store = runtime
        .task_runtime()
        .ok_or_else(|| anyhow::anyhow!("original TaskRuntime unavailable"))?;
    let run = "recovery-ipc-original-run";
    let execution = "recovery-ipc-original-execution";
    store.create_run_with_profile(
        run,
        runtime.execution_scope().workspace_id(),
        "recovery-ipc-original-conversation",
        "original-root",
        DomainProfile::General,
        "检查原效果后解除屏障，不重放",
        "goal_run",
        AttendedMode::Attended,
        TaskRunExecutionProfile::long_running(),
    )?;
    store.transition_run(run, TaskRunStatus::Running)?;
    let cancellation = store.register_run_cancellation(run, CancellationToken::new())?;
    let effects = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(
        echo_agent::testing::MockLlmClient::new()
            .then_tool_call("original-effect-call", "recovery_effect_probe", "{}")
            .with_response("原工具部分失败；等待人工核对"),
    );
    let agent = ReactAgentBuilder::new()
        .enable_tools()
        .llm_client(model.clone())
        .tool(Box::new(EffectProbe(effects.clone())))
        .build()?;
    let identity = EventIdentity::new("recovery-ipc-stream", "recovery-ipc-turn")?
        .with_run_id(run)?
        .with_conversation_id("recovery-ipc-original-conversation")?
        .with_execution_id(execution)?;
    // producer 与外层 driver 使用同一原接纳身份；不让默认 invocation 另造 execution。
    let invocation = echo_agent::agent::AgentInvocationContext {
        runtime: Some(echo_agent::tools::ExternalRunContext {
            run_id: Some(run.into()),
            conversation_id: identity.conversation_id.as_ref().map(ToString::to_string),
            turn_id: Some(identity.turn_id.to_string()),
            execution_id: Some(execution.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let observed = AgentTurnDriver
        .drive(
            &agent,
            TurnRequest::new(identity, "执行一次受控工具").invocation(invocation),
            &OriginalEffectSink {
                store: store.clone(),
                run: run.into(),
                execution: execution.into(),
            },
        )
        .await;
    // drive 返回 receipt 前已读同一 producer 到物理 EOF；再等待原 Agent close 的结算。
    agent.close().await?;
    let receipt = observed?;
    assert_eq!(
        receipt.delivery,
        echo_agent::runtime::TurnDeliveryOutcome::Failed(echo_agent::error::AgentFailure::message(
            "other",
            "controlled loss of original tool terminal observation",
        )),
        "original terminal delivery fault must remain visible in its typed receipt"
    );
    assert!(
        !matches!(
            &receipt.outcome,
            echo_agent::runtime::TurnOutcome::Completed
        ),
        "terminal delivery failure must not become completed execution: {receipt:?}"
    );
    assert!(receipt.final_answer.is_none());
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "original effect must finish once before the source EOF/close receipt"
    );
    drop(cancellation);
    assert_eq!(
        store.recover_incomplete()?,
        1,
        "original unsafe effect must enter actual recovery exactly once"
    );
    assert_eq!(
        store.get_run(run)?.map(|run| run.status),
        Some(TaskRunStatus::Interrupted)
    );
    let active_owner = store.register_run_cancellation(run, CancellationToken::new())?;
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "must execute the original effect exactly once"
    );
    let source = store.list_recovery_blockers(run)?;
    assert_eq!(
        source.len(),
        1,
        "real partial-effect tool result must establish its source barrier"
    );
    let barrier = source
        .first()
        .ok_or_else(|| anyhow::anyhow!("original barrier missing"))?;
    assert_eq!(barrier.execution_id.as_deref(), Some(execution));
    assert_eq!(barrier.call_id.as_deref(), Some("original-effect-call"));
    assert_eq!(barrier.tool_name.as_deref(), Some("recovery_effect_probe"));
    let before = serde_json::to_value(store.get_run_state(run)?)?;
    let invoke = |workspace: String,
                  generation: String,
                  target_execution: Option<String>,
                  reason: String| {
        resolve_recovery_execution_in_state(
            &state,
            workspace,
            generation,
            run.into(),
            target_execution,
            Some("original-effect-call".into()),
            reason,
        )
    };
    // Active real supervisor registration remains authoritative until cleanup;
    // an ended model receipt alone does not release it.
    assert!(
        invoke(
            "global".into(),
            generation.clone(),
            Some(execution.into()),
            "已检查原效果".into()
        )
        .await
        .is_err()
    );
    assert_eq!(serde_json::to_value(store.get_run_state(run)?)?, before);
    drop(active_owner);
    assert!(!store.is_run_active(run));
    for (workspace, epoch, target, reason) in [
        (
            "other-scope".to_owned(),
            generation.clone(),
            Some(execution.to_owned()),
            "已检查".to_owned(),
        ),
        (
            "global".to_owned(),
            "foreign-host-generation".to_owned(),
            Some(execution.to_owned()),
            "已检查".to_owned(),
        ),
        (
            "global".to_owned(),
            generation.clone(),
            Some(execution.to_owned()),
            "  ".to_owned(),
        ),
        (
            "global".to_owned(),
            generation.clone(),
            Some("foreign-execution".to_owned()),
            "已检查".to_owned(),
        ),
    ] {
        assert!(invoke(workspace, epoch, target, reason).await.is_err());
        assert_eq!(
            serde_json::to_value(store.get_run_state(run)?)?,
            before,
            "refusal must preserve original current state"
        );
    }
    let calls_before = model.call_count();
    invoke(
        "global".into(),
        generation,
        Some(execution.into()),
        "已检查原工具的实际效果，仅解除屏障，不重放".into(),
    )
    .await
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    assert!(store.list_recovery_blockers(run)?.is_empty());
    assert_eq!(
        store.get_run(run)?.map(|run| run.status),
        Some(TaskRunStatus::Interrupted)
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        model.call_count(),
        calls_before,
        "resolution cannot run another model turn"
    );
    let events = store.list_events(run, 0)?;
    let resolutions = events
        .iter()
        .filter(|event| event.event_type == RuntimeEventKind::RecoveryResolved)
        .collect::<Vec<_>>();
    assert_eq!(resolutions.len(), 1);
    let resolution = resolutions
        .first()
        .ok_or_else(|| anyhow::anyhow!("recovery source receipt missing"))?;
    assert_eq!(
        resolution
            .payload
            .get("decision")
            .and_then(serde_json::Value::as_str),
        Some("skip")
    );
    assert_eq!(
        resolution
            .payload
            .get("effect")
            .and_then(serde_json::Value::as_str),
        Some("only_original_recovery_barrier_released")
    );
    Ok(())
}
