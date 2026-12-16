use super::*;
use echo_agent::agent::{AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity};

fn native_block(phase: AssistantPhase, delta: &str, ordinal: u64) -> AgentEvent {
    AgentEvent::AssistantMessage {
        block: AssistantMessageBlock {
            provider_source: None,
            block_id: format!("block-{ordinal}"),
            request_id: "request-native".into(),
            sequence: ordinal,
            phase,
            delta: delta.into(),
            complete: true,
            provider: Some("canonical-fixture".into()),
            reasoning: None,
        },
    }
}

async fn original_sink(
    store: Arc<TaskRuntimeStore>,
) -> anyhow::Result<(
    EkoAgentTurnSink,
    TaskRun,
    String,
    EventIdentity,
    Arc<std::sync::Mutex<Vec<ExecEvent>>>,
)> {
    let run_id = "native-projection-run";
    store.create_run(
        run_id,
        &store.active_workspace_id(),
        "native-conversation",
        "native-message",
        DomainProfile::General,
        "original goal",
        "agent_run",
        AttendedMode::Attended,
    )?;
    store.configure_run_continuation(run_id, true, false, None, None)?;
    store.transition_run(run_id, TaskRunStatus::Running)?;
    let execution = "original-native-execution".to_string();
    let turn_id = "original-native-turn";
    assert!(
        matches!(
            store.claim_run_turn(
                run_id,
                turn_id,
                RunTurnOrigin::User,
                TurnVisibility::Visible
            )?,
            super::super::store::RunTurnClaimOutcome::Started(_)
        ),
        "native producer must enter an actual lightweight RunTurn"
    );
    let run = store
        .get_run(run_id)?
        .ok_or_else(|| anyhow::anyhow!("original Run missing"))?;
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = observed.clone();
    let trace: ExecSink = Arc::new(move |event| {
        capture
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(event)
    });
    let identity = EventIdentity::for_chat(
        Some(run.conversation_id.clone()),
        turn_id,
        "native-message",
        Some(run.run_id.clone()),
    )?
    .with_execution_id(&execution)?;
    assert_ne!(
        identity.turn_id.as_str(),
        execution.as_str(),
        "actual turn and execution identities remain separate"
    );
    let sink = EkoAgentTurnSink::for_run(
        &run,
        &identity,
        TaskRuntimeOperation::new(store),
        HashSet::new(),
        Some(trace),
    )?;
    Ok((sink, run, execution, identity, observed))
}

#[tokio::test]
async fn native_sink_preserves_envelope_order_and_cold_recovers_sql_without_settling_run()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let store = Arc::new(TaskRuntimeStore::open_for_workspace(
        root.path(),
        "native-workspace",
    )?);
    let resources = store.test_resource_scope();
    let (sink, run, execution, identity, observed) = original_sink(store.clone()).await?;
    let mut reasoning = native_block(AssistantPhase::Reasoning, "", 2);
    if let AgentEvent::AssistantMessage { block } = &mut reasoning {
        block.reasoning = Some(echo_agent::llm::types::ReasoningBlock::Signed {
            thinking: "原生思考".into(),
            signature: "original-signature".into(),
        });
    }
    let payloads = vec![
        native_block(AssistantPhase::Commentary, "开始检查", 1),
        reasoning,
        AgentEvent::ToolCall {
            call_id: "native-call".into(),
            invocation: echo_agent::agent::ToolInvocation {
                requested_name: "read_file".into(),
                requested_args: serde_json::json!({"path":"README.md"}),
                name: "read_file".into(),
                args: serde_json::json!({"path":"README.md"}),
                rewrites: Vec::new(),
            },
        },
        native_block(AssistantPhase::PartialAnswer, "已找到边界", 4),
        AgentEvent::FinalAnswer("原执行确认回答".into()),
    ];
    let mut expected = Vec::new();
    for (index, payload) in payloads.into_iter().enumerate() {
        let envelope = EventEnvelope::new(
            &identity,
            u64::try_from(index)?.saturating_add(1),
            None,
            payload,
        )?;
        if !matches!(&envelope.payload, AgentEvent::ToolCall { .. }) {
            expected.push(serde_json::to_value(&envelope)?);
        }
        sink.on_event(envelope.clone()).await?;
        if index == 0 {
            // Lose the in-memory dedup cache after the durable commit: a new
            // original sink must not append a second journal observation.
            let observer_identity = EventIdentity::for_chat(
                Some(run.conversation_id.clone()),
                identity.turn_id.as_str(),
                "native-message",
                Some(run.run_id.clone()),
            )?
            .with_execution_id(&execution)?;
            assert_ne!(
                observer_identity.stream_id, identity.stream_id,
                "a live observer stream is not a new producer or a source-owner authority"
            );
            let resumed = EkoAgentTurnSink::for_run(
                &run,
                &observer_identity,
                TaskRuntimeOperation::new(store.clone()),
                HashSet::new(),
                None,
            )?;
            resumed.on_event(envelope.clone()).await?;
            let mut conflicting = envelope.clone();
            conflicting.timestamp = conflicting
                .timestamp
                .checked_add_signed(chrono::Duration::seconds(1))
                .ok_or_else(|| anyhow::anyhow!("fixture timestamp overflow"))?;
            assert!(sink.on_event(conflicting.clone()).await.is_err());
            let rebuilt = EkoAgentTurnSink::for_run(
                &run,
                &identity,
                TaskRuntimeOperation::new(store.clone()),
                HashSet::new(),
                None,
            )?;
            assert!(rebuilt.on_event(conflicting).await.is_err());
            sink.on_event(envelope).await?;
        }
    }
    let live = observed
        .lock()
        .map_err(|_| anyhow::anyhow!("observer poisoned"))?
        .clone();
    assert_eq!(
        live.iter().map(|event| event.event).collect::<Vec<_>>(),
        vec![
            RuntimeEventKind::Note,
            RuntimeEventKind::Note,
            RuntimeEventKind::ToolStarted,
            RuntimeEventKind::Note,
            RuntimeEventKind::Note
        ]
    );
    let notes = live
        .iter()
        .filter(|event| event.event == RuntimeEventKind::Note)
        .map(|event| {
            event
                .payload
                .get("agent_envelope")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("native envelope lost"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert_eq!(notes, expected);
    assert_eq!(
        store
            .get_run(&run.run_id)?
            .ok_or_else(|| anyhow::anyhow!("run lost"))?
            .status,
        TaskRunStatus::Running
    );
    assert!(live.iter().all(|event| event.scope == ExecEventScope::Run
        && event.run_id == run.run_id
        && event.workspace_id == run.workspace_id
        && event.conversation_id == run.conversation_id
        && event.execution_id.as_deref() == Some(execution.as_str())));
    drop(sink);
    drop(store);
    drop(resources);
    let reopened = TaskRuntimeStore::open_for_workspace(root.path(), "native-workspace")?;
    let replay = reopened.list_events(&run.run_id, 0)?;
    let durable = replay
        .iter()
        .filter(|event| {
            event.event_type == RuntimeEventKind::Note
                && event
                    .payload
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    == Some("native_agent_event")
        })
        .map(|event| {
            event
                .payload
                .get("agent_envelope")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("replayed envelope lost"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert_eq!(durable, expected);
    Ok(())
}

#[tokio::test]
async fn native_sink_status_error_cancel_and_wrong_owner_never_promote_original_lifecycle()
-> anyhow::Result<()> {
    let store = Arc::new(TaskRuntimeStore::new_in_memory()?);
    let _resources = store.test_resource_scope();
    let (sink, run, execution, identity, observed) = original_sink(store.clone()).await?;
    let events = [
        AgentEvent::ExecutionStatus(echo_agent::agent::ExecutionStatus {
            execution_id: execution.clone(),
            request_id: None,
            sequence: 1,
            phase: AgentEvent::Cancelled.phase(),
            status: echo_agent::agent::ExecutionStatusKind::Settled,
            reason: None,
            adapter_generated: false,
        }),
        AgentEvent::Cancelled,
        AgentEvent::error_message("native", "unsettled failure"),
    ];
    for (index, payload) in events.into_iter().enumerate() {
        sink.on_event(EventEnvelope::new(
            &identity,
            u64::try_from(index)?.saturating_add(1),
            None,
            payload,
        )?)
        .await?;
    }
    let wrong = EventIdentity::for_chat(
        Some(run.conversation_id.clone()),
        "other-turn",
        "native-message",
        Some("other-run".into()),
    )?
    .with_execution_id(&execution)?;
    assert!(
        sink.on_event(EventEnvelope::new(
            &wrong,
            1,
            None,
            native_block(AssistantPhase::Commentary, "must reject", 1)
        )?)
        .await
        .is_err()
    );
    for missing_run in [true, false] {
        let mut missing = EventEnvelope::new(
            &identity,
            10,
            None,
            native_block(AssistantPhase::Commentary, "missing owner", 10),
        )?;
        if missing_run {
            missing.run_id = None;
        } else {
            missing.conversation_id = None;
        }
        assert!(sink.on_event(missing).await.is_err());
    }
    let wrong_execution = EventIdentity::for_chat(
        Some(run.conversation_id.clone()),
        identity.turn_id.as_str(),
        "native-message",
        Some(run.run_id.clone()),
    )?
    .with_execution_id("foreign-execution")?;
    assert!(
        sink.on_event(EventEnvelope::new(
            &wrong_execution,
            11,
            None,
            native_block(AssistantPhase::Commentary, "wrong execution", 11)
        )?)
        .await
        .is_err()
    );
    for (conversation, turn, execution_id) in [
        (
            "foreign-conversation",
            identity.turn_id.as_str(),
            execution.as_str(),
        ),
        (
            run.conversation_id.as_str(),
            "foreign-turn",
            execution.as_str(),
        ),
    ] {
        let wrong = EventIdentity::for_chat(
            Some(conversation.into()),
            turn,
            "native-message",
            Some(run.run_id.clone()),
        )?
        .with_execution_id(execution_id)?;
        assert!(
            sink.on_event(EventEnvelope::new(
                &wrong,
                12,
                None,
                native_block(
                    AssistantPhase::Commentary,
                    "must reject exact owner drift",
                    12
                )
            )?)
            .await
            .is_err()
        );
    }
    let mut missing_execution = EventEnvelope::new(
        &identity,
        13,
        None,
        native_block(AssistantPhase::Commentary, "missing execution", 13),
    )?;
    missing_execution.execution_id = None;
    assert!(sink.on_event(missing_execution).await.is_err());
    assert!(
        store.direct_run_result(&run.run_id)?.is_none(),
        "provider status/error/cancel observations cannot mint a settled result"
    );
    assert_eq!(
        observed
            .lock()
            .map_err(|_| anyhow::anyhow!("observer poisoned"))?
            .len(),
        3
    );
    assert_eq!(
        store
            .get_run(&run.run_id)?
            .ok_or_else(|| anyhow::anyhow!("run lost"))?
            .status,
        TaskRunStatus::Running
    );
    Ok(())
}

#[tokio::test]
async fn native_run_usage_and_tool_result_keep_exact_sources_without_creating_goal_success()
-> anyhow::Result<()> {
    let store = Arc::new(TaskRuntimeStore::new_in_memory()?);
    let _resources = store.test_resource_scope();
    let (sink, run, execution, identity, observed) = original_sink(store.clone()).await?;
    let usage = EventEnvelope::new(
        &identity,
        1,
        None,
        AgentEvent::LlmUsage {
            model: "native-accounted".into(),
            prompt_tokens: 11,
            completion_tokens: 7,
            total_tokens: 18,
            cached_prompt_tokens: 0,
            cache_creation_prompt_tokens: 0,
            usage_reported: true,
            observation: None,
        },
    )?;
    sink.on_event(usage.clone()).await?;
    sink.on_event(usage.clone()).await?;
    let rebuilt = EkoAgentTurnSink::for_run(
        &run,
        &identity,
        TaskRuntimeOperation::new(store.clone()),
        HashSet::new(),
        None,
    )?;
    rebuilt.on_event(usage.clone()).await?;
    let state = store
        .get_run_state(&run.run_id)?
        .ok_or_else(|| anyhow::anyhow!("original current Run missing"))?;
    assert_eq!(
        state
            .continuation
            .ok_or_else(|| anyhow::anyhow!("original continuation missing"))?
            .tokens_used,
        18,
        "same original provider event cannot charge usage twice after cache loss"
    );
    let mut conflicting = usage;
    conflicting.timestamp = conflicting
        .timestamp
        .checked_add_signed(chrono::Duration::seconds(1))
        .ok_or_else(|| anyhow::anyhow!("fixture timestamp overflow"))?;
    assert!(sink.on_event(conflicting).await.is_err());
    let invocation = echo_agent::agent::ToolInvocation {
        requested_name: "read_file".into(),
        requested_args: serde_json::json!({"path":"原输入🌱.md"}),
        name: "read_file".into(),
        args: serde_json::json!({"path":"原输入🌱.md"}),
        rewrites: Vec::new(),
    };
    sink.on_event(EventEnvelope::new(
        &identity,
        2,
        None,
        AgentEvent::ToolCall {
            call_id: "exact-source-call".into(),
            invocation: invocation.clone(),
        },
    )?)
    .await?;
    let result = echo_agent::tools::ToolResult::success_json(serde_json::json!({
        "integer":u64::MAX,"present_false":false,"present_null":null,"original":"完整工具结果🌱",
    }));
    sink.on_event(EventEnvelope::new(
        &identity,
        3,
        None,
        AgentEvent::ToolResult {
            call_id: "exact-source-call".into(),
            name: "read_file".into(),
            result: result.clone(),
        },
    )?)
    .await?;
    let events = observed
        .lock()
        .map_err(|_| anyhow::anyhow!("source observer unavailable"))?
        .clone();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event == RuntimeEventKind::Usage)
            .count(),
        1
    );
    let started = events
        .iter()
        .find(|event| event.event == RuntimeEventKind::ToolStarted)
        .ok_or_else(|| anyhow::anyhow!("tool start source missing"))?;
    assert_eq!(
        started.payload.get("invocation"),
        Some(&serde_json::to_value(invocation)?)
    );
    let completed = events
        .iter()
        .find(|event| event.event == RuntimeEventKind::ToolCompleted)
        .ok_or_else(|| anyhow::anyhow!("tool result source missing"))?;
    assert_eq!(
        completed.payload.get("result"),
        Some(&serde_json::to_value(result)?)
    );
    assert_eq!(completed.execution_id.as_deref(), Some(execution.as_str()));
    assert!(
        !events
            .iter()
            .any(|event| event.event == RuntimeEventKind::RunCompleted)
    );
    assert!(store.direct_run_result(&run.run_id)?.is_none());
    assert_eq!(
        store
            .get_run(&run.run_id)?
            .ok_or_else(|| anyhow::anyhow!("original Run disappeared"))?
            .status,
        TaskRunStatus::Running
    );
    Ok(())
}
