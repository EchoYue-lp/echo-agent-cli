use super::chat_event_store_tests::{checkpoint_payload, delete_control_row, put_checkpoint_row};
use super::*;
use crate::conversation_projection::{NativeTurnSource, SavedExecutionStep, SavedMessage};
use crate::tasks::task_runtime::{
    RuntimeEventKind,
    executor::{ExecEvent, SubagentEventMetadata},
};
use echo_agent::agent::{
    AgentEvent, AgentPhase, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
    ExecutionStatus, ExecutionStatusKind, ToolInvocation,
};

fn source() -> NativeTurnSource {
    NativeTurnSource {
        workspace_id: "workspace".into(),
        conversation_id: "conversation".into(),
        root_turn_id: "turn".into(),
        turn_id: "turn".into(),
        execution_id: "main-execution".into(),
    }
}

fn append(
    log: &ChatEventLog,
    sequence: u64,
    payload: AgentEvent,
) -> Result<ChatEventEnvelope, String> {
    let identity = EventIdentity::new("main-stream", "turn")
        .and_then(|value| value.with_conversation_id("conversation"))
        .and_then(|value| value.with_message_id("turn"))
        .and_then(|value| value.with_execution_id("main-execution"))
        .map_err(|error| error.to_string())?;
    let event = EventEnvelope::new(&identity, sequence, None, payload)
        .map_err(|error| error.to_string())?;
    log.append(
        "workspace",
        Some("conversation"),
        "turn",
        ChatDriverEvent::Agent(Box::new(event)),
    )
    .map_err(|error| error.to_string())
}

fn block(id: &str, phase: AssistantPhase, text: &str) -> AssistantMessageBlock {
    AssistantMessageBlock {
        provider_source: None,
        block_id: id.into(),
        request_id: format!("request-{id}"),
        sequence: 0,
        phase,
        delta: text.into(),
        complete: true,
        provider: Some("controlled-fixture".into()),
        reasoning: None,
    }
}

fn invocation_event(
    ordinal: u64,
    event: RuntimeEventKind,
    parent_event: &str,
) -> Result<ExecEvent, String> {
    use echo_agent::subagent::{
        ExecutionMode, SubagentEvent, SubagentEventPayload, SubagentInvocationIdentity,
        SubagentOutcome, SubagentStatus,
    };
    let identity = EventIdentity::new("child-stream", "turn")
        .and_then(|value| value.with_conversation_id("conversation"))
        .and_then(|value| value.with_run_id("run"))
        .and_then(|value| value.with_message_id("turn"))
        .and_then(|value| value.with_execution_id("child-execution"))
        .and_then(|value| value.with_parent_event_id(parent_event))
        .map_err(|error| error.to_string())?;
    let lineage = echo_agent::tools::SubagentLineage {
        agent_name: Some("child-agent".into()),
        execution_id: Some("child-execution".into()),
        run_id: Some("run".into()),
        parent_agent: Some("main".into()),
        parent_execution_id: Some("main-execution".into()),
        parent_event_id: Some(parent_event.into()),
        agent_path: Some("root/child-agent".into()),
        ..Default::default()
    };
    let mut invocation =
        SubagentInvocationIdentity::from_lineage("main", "child-agent", &identity, Some(&lineage))
            .map_err(|error| error.to_string())?;
    invocation.agent_session_id = Some("child-session".into());
    invocation.child_conversation_id = Some("child-conversation".into());
    invocation.child_turn_id = Some("child-turn".into());
    invocation.child_message_id = Some("child-message".into());
    let original = match event {
        RuntimeEventKind::Started => SubagentEvent::DispatchStarted {
            parent: "main".into(),
            agent: "child-agent".into(),
            mode: ExecutionMode::Sync,
            task: "核对原记录".into(),
            execution_id: Some("child-execution".into()),
            run_id: Some("run".into()),
            conversation_id: Some("conversation".into()),
            message_id: Some("turn".into()),
            background: false,
        },
        RuntimeEventKind::Completed => SubagentEvent::DispatchCompleted {
            parent: "main".into(),
            agent: "child-agent".into(),
            duration_ms: 1,
            tokens_used: None,
            iterations: Some(1),
            output: "原子代理结果🙂".into(),
            outcome: SubagentOutcome::terminal(
                SubagentStatus::Completed,
                "原子代理结果🙂",
                Vec::new(),
            ),
            execution_id: Some("child-execution".into()),
            run_id: Some("run".into()),
        },
        _ => return Err("unsupported native activity fixture event".into()),
    };
    let value = serde_json::to_value(&original).map_err(|error| error.to_string())?;
    let payload = value
        .as_object()
        .and_then(|variants| variants.values().next())
        .cloned()
        .ok_or("original event payload missing")?;
    let envelope = EventEnvelope::new(
        &identity,
        ordinal,
        identity.parent_event_id.clone(),
        SubagentEventPayload {
            invocation,
            event: original,
        },
    )
    .map_err(|error| error.to_string())?;
    Ok(ExecEvent::invocation(
        "workspace",
        "conversation",
        "run",
        "child-execution",
        event,
        payload,
    )
    .with_agent("child-agent")
    .with_framework_event(SubagentEventMetadata {
        schema_version: envelope.schema_version,
        event_id: envelope.event_id.to_string(),
        content_hash: envelope.content_hash.clone(),
        sequence: ordinal,
        stream_id: envelope.stream_id.to_string(),
        turn_id: envelope.turn_id.to_string(),
        message_id: Some("turn".into()),
        execution_id: "child-execution".into(),
        parent_event_id: Some(parent_event.into()),
        timestamp: envelope.timestamp.to_rfc3339(),
        parent_agent: "main".into(),
        agent_name: "child-agent".into(),
        agent_session_id: envelope.payload.invocation.agent_session_id,
        child_conversation_id: envelope.payload.invocation.child_conversation_id,
        child_turn_id: envelope.payload.invocation.child_turn_id,
        child_message_id: envelope.payload.invocation.child_message_id,
        parent_execution_id: envelope.payload.invocation.parent_execution_id,
        agent_path: envelope.payload.invocation.agent_path,
    }))
}
fn subagent(
    log: &ChatEventLog,
    ordinal: u64,
    event: RuntimeEventKind,
    parent_event: &str,
) -> Result<ChatEventEnvelope, String> {
    log.append(
        "workspace",
        Some("conversation"),
        "turn",
        ChatDriverEvent::Execution(Box::new(invocation_event(ordinal, event, parent_event)?)),
    )
    .map_err(|error| error.to_string())
}

fn read(log: &ChatEventLog) -> Result<NativePresentationSupplement, String> {
    loop {
        match log.native_presentation(&source()) {
            Err(ChatEventLogError::NativeHistoryPending { .. }) => continue,
            value => return value.map_err(|error| error.to_string()),
        }
    }
}

fn saved(
    log: &ChatEventLog,
    id: &str,
    canonical: &echo_agent::llm::types::Message,
    supplement: Option<NativePresentationSupplement>,
) -> Result<SavedMessage, String> {
    let original = log
        .native_history_publications("workspace", "conversation", canonical)
        .map_err(|error| error.to_string())?;
    let view = crate::conversation_projection::project_native_history_publication(
        canonical,
        "workspace",
        "conversation",
        &original,
    )?
    .ok_or("native view missing")?;
    let mut steps = vec![SavedExecutionStep {
        step_type: "assistant".into(),
        index: Some(0),
        call_id: None,
    }];
    if canonical
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty())
    {
        steps.push(SavedExecutionStep {
            step_type: "tool".into(),
            index: None,
            call_id: Some("call-1".into()),
        });
    }
    Ok(SavedMessage {
        message_id: Some(id.into()),
        role: "assistant".into(),
        created_at: Utc::now().to_rfc3339(),
        content: view.content,
        native_presentation: supplement,
        presentation_unavailable: false,
        assistant_blocks: Some(view.blocks),
        final_answer_confirmed: view.final_answer_confirmed,
        execution_status: view.execution_status,
        final_answer_source: view.final_answer_source,
        turn_source: view.turn_source,
        internal_agent: false,
        agent_input: None,
        tool_calls: canonical.tool_calls.clone(),
        tool_result: None,
        execution_steps: Some(steps),
        attachments: None,
    })
}

#[cfg(not(feature = "test-utils"))]
#[test]
fn native_presentation_keeps_original_order_and_public_artifacts_after_4096_prune_cold_reopen()
-> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    native_presentation_retention_case(temp.path())
}

// 两种测试入口复用唯一原正文；root 由各 wrapper 的独立 TempDir 保有。
pub(crate) fn native_presentation_retention_case(root: &std::path::Path) -> Result<(), String> {
    let retention = ChatEventRetention {
        segment_rollover_bytes: 1,
        max_segments: 2,
        max_replay_events: 4,
    };
    let log = ChatEventLog::open(root, retention).map_err(|error| error.to_string())?;
    append(
        &log,
        1,
        AgentEvent::ExecutionStatus(ExecutionStatus {
            adapter_generated: false,
            execution_id: "main-execution".into(),
            request_id: None,
            sequence: 1,
            phase: AgentPhase::Thinking,
            status: ExecutionStatusKind::Started,
            reason: None,
        }),
    )?;
    let a = block("a", AssistantPhase::Commentary, "先核对来源");
    let b = block("b", AssistantPhase::PartialAnswer, "已得到子运行记录");
    let final_block = block("final", AssistantPhase::FinalAnswer, "最终结果独立显示");
    let first = append(&log, 2, AgentEvent::AssistantMessage { block: a.clone() })?;
    let tool = append(
        &log,
        3,
        AgentEvent::ToolCall {
            call_id: "call-1".into(),
            invocation: ToolInvocation {
                requested_name: "agent_tool".into(),
                requested_args: serde_json::json!({"private_argument":"do-not-copy-this-argument"}),
                name: "agent_tool".into(),
                args: serde_json::json!({"private_argument":"do-not-copy-this-argument"}),
                rewrites: Vec::new(),
            },
        },
    )?;
    let native_tool = match &tool.payload {
        ChatDriverEvent::Agent(event) => event.event_id.to_string(),
        _ => return Err("tool identity missing".into()),
    };
    let child = subagent(&log, 1, RuntimeEventKind::Started, &native_tool)?;
    let spec = serde_json::json!({"$schema":"https://vega.github.io/schema/vega-lite/v5.json","mark":"bar","data":{"values":[{"name":"原图表🙂","value":7}]}});
    let chart = append(&log, 4, AgentEvent::Chart { spec: spec.clone() })?;
    let second = append(&log, 5, AgentEvent::AssistantMessage { block: b.clone() })?;
    subagent(&log, 2, RuntimeEventKind::Completed, &native_tool)?;
    append(
        &log,
        6,
        AgentEvent::AssistantMessage {
            block: final_block.clone(),
        },
    )?;
    let settled = ExecutionStatus {
        adapter_generated: false,
        execution_id: "main-execution".into(),
        request_id: Some("request-final".into()),
        sequence: 2,
        phase: AgentPhase::Terminal,
        status: ExecutionStatusKind::Settled,
        reason: None,
    };
    append(&log, 7, AgentEvent::FinalAnswer("最终结果独立显示".into()))?;
    append(&log, 8, AgentEvent::ExecutionStatus(settled.clone()))?;
    let live = read(&log)?;
    assert_eq!(
        live.records
            .iter()
            .map(|record| record.cursor.sequence)
            .collect::<Vec<_>>(),
        vec![
            tool.sequence,
            child.sequence,
            chart.sequence,
            second.sequence.saturating_add(1)
        ]
    );
    assert!(live.prefix_complete);
    let serialized = serde_json::to_string(&live).map_err(|error| error.to_string())?;
    assert!(
        !serialized.contains("do-not-copy-this-argument"),
        "只保存工具引用，不能永久复制原参数"
    );
    for _ in 0..4100 {
        log.append(
            "workspace",
            Some("conversation"),
            "turn",
            ChatDriverEvent::TurnStatus {
                status: "completed".into(),
            },
        )
        .map_err(|error| error.to_string())?;
    }
    let tail = log
        .replay("workspace", Some("conversation"), "turn", 0)
        .map_err(|error| error.to_string())?;
    assert!(
        tail.retained_earliest_cursor
            .is_some_and(|floor| floor > second.sequence)
    );
    drop(log);
    let cold_log = ChatEventLog::open(root, retention).map_err(|error| error.to_string())?;
    let cold = read(&cold_log)?;
    assert_eq!(
        serde_json::to_value(&live.records).map_err(|error| error.to_string())?,
        serde_json::to_value(&cold.records).map_err(|error| error.to_string())?
    );
    assert_eq!(cold.journal_identity, live.journal_identity);
    let canonical = |value: AssistantMessageBlock| {
        let mut message = echo_agent::llm::types::Message::assistant(value.delta.clone());
        message.assistant_blocks = Some(vec![value.clone()]);
        message.approved_assistant_blocks = Some(vec![value]);
        message
    };
    let mut ca = canonical(a);
    ca.tool_calls = Some(vec![echo_agent::llm::types::ToolCall {
        provider_source: None,
        id: "call-1".into(),
        call_type: "function".into(),
        function: echo_agent::llm::types::FunctionCall {
            name: "agent_tool".into(),
            arguments: "{}".into(),
        },
    }]);
    let cb = canonical(b);
    let mut cf = canonical(final_block);
    cf.execution_status = Some(settled);
    let messages = vec![
        saved(&cold_log, "a", &ca, Some(cold.clone()))?,
        saved(&cold_log, "b", &cb, None)?,
        saved(&cold_log, "final", &cf, None)?,
    ];
    assert_eq!(
        messages
            .first()
            .and_then(|message| message.assistant_blocks.as_ref())
            .and_then(|blocks| blocks.first())
            .and_then(|block| block.journal_source.as_ref())
            .map(|cursor| cursor.sequence),
        Some(first.sequence)
    );
    assert!(
        messages
            .last()
            .is_some_and(|message| message.final_answer_confirmed)
    );
    // 给同源React消费的控制夹具；默认测试不写产品数据，不运行模型/工具/App。
    if let Some(output) = std::env::var_os("ECHO_UI_PRESENTATION_FIXTURE_OUT") {
        let data = serde_json::json!({"verification":"controlled original ChatEventLog -> real checkpoint/prune/cold DTO; not live provider/native App","live":live,"cold":cold,"messages":messages});
        std::fs::write(
            PathBuf::from(output),
            serde_json::to_vec_pretty(&data).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
    }
    // 表语义替代：露出的派生覆盖与 presentation anchor 都是 `chat_control`
    // 当前行；用同一 control_id 改写/删除它们，而不是改写派生文件。
    let selected =
        stream_id("workspace", Some("conversation"), "turn").map_err(|error| error.to_string())?;
    let coverage_payload = checkpoint_payload(&cold_log, "workspace", "conversation", "coverage")?
        .ok_or("coverage row missing")?;
    let mut old: PersistedCheckpoint<NativePublicationCoverage> =
        serde_json::from_value(coverage_payload).map_err(|error| error.to_string())?;
    old.state.presentation = None;
    put_checkpoint_row(
        &cold_log,
        "workspace",
        "conversation",
        "coverage",
        serde_json::to_value(&old).map_err(|error| error.to_string())?,
        Some(old.sequence),
    )?;
    delete_control_row(
        &cold_log,
        "workspace",
        "conversation",
        &presentation_key(&selected, "turn").map_err(|error| error.to_string())?,
    )?;
    assert!(
        read(&cold_log).is_err(),
        "missing current presentation coverage must be explicit; no replay repair or complete-empty result"
    );
    assert!(
        saved(&cold_log, "final", &cf, None)?.final_answer_confirmed,
        "展示缺口不改变原final许可"
    );
    Ok(())
}

#[test]
fn native_presentation_new_generation_never_proves_old_parent_had_no_artifacts()
-> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    log.append(
        "workspace",
        Some("conversation"),
        "new-turn",
        ChatDriverEvent::TurnStatus {
            status: "completed".into(),
        },
    )
    .map_err(|error| error.to_string())?;
    assert!(matches!(
        log.native_presentation(&source()),
        Err(ChatEventLogError::NativeHistoryGap { .. })
    ));
    Ok(())
}

// 正向调用真实标准工具；反控只变原结果/调用见证，不假造Chart事件。
#[tokio::test]
async fn standard_chart_result_projection_requires_declared_public_data_and_exact_call_scope()
-> Result<(), String> {
    use echo_agent::tools::{Tool as _, ToolParameters};
    for mode in [
        "json",
        "duplicate",
        "native-content-conflict",
        "call-pruned",
        "duplicate-pruned",
        "plain",
        "failed",
        "truncated",
        "foreign-call",
        "foreign-execution",
        "child",
        "bad-mime",
        "bad-schema",
        "ambiguous",
        "missing-call",
    ] {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let retention = if mode == "call-pruned" || mode == "duplicate-pruned" {
            ChatEventRetention {
                segment_rollover_bytes: 1,
                max_segments: 2,
                max_replay_events: 4,
            }
        } else {
            ChatEventRetention::default()
        };
        let log = ChatEventLog::open(temp.path(), retention).map_err(|error| error.to_string())?;
        append(
            &log,
            1,
            AgentEvent::ExecutionStatus(ExecutionStatus {
                adapter_generated: false,
                execution_id: "main-execution".into(),
                request_id: None,
                sequence: 1,
                phase: AgentPhase::Thinking,
                status: ExecutionStatusKind::Started,
                reason: None,
            }),
        )?;
        let args = serde_json::json!({"chart_type":"bar","x_field":"类","y_field":"值","data":[{"类":"甲🙂","值":7}]});
        let parameters: ToolParameters =
            serde_json::from_value(args.clone()).map_err(|error| error.to_string())?;
        let mut result = echo_agent::tools::chart::GenerateChartTool
            .execute(parameters)
            .await
            .map_err(|error| error.to_string())?;
        result.metadata.insert(
            "private_log".into(),
            "must-not-copy-private-chart-log".into(),
        );
        if mode != "missing-call" {
            let payload = AgentEvent::ToolCall {
                call_id: "actual-chart-call".into(),
                invocation: ToolInvocation {
                    requested_name: "generate_chart".into(),
                    requested_args: args.clone(),
                    name: "generate_chart".into(),
                    args: args.clone(),
                    rewrites: Vec::new(),
                },
            };
            let call = if mode == "foreign-execution" || mode == "child" {
                let turn = if mode == "child" {
                    "child-turn"
                } else {
                    "turn"
                };
                let identity = EventIdentity::new("foreign-chart-stream", turn)
                    .and_then(|id| id.with_conversation_id("conversation"))
                    .and_then(|id| id.with_message_id("turn"))
                    .and_then(|id| id.with_execution_id("foreign-execution"))
                    .map_err(|error| error.to_string())?;
                log.append(
                    "workspace",
                    Some("conversation"),
                    "turn",
                    ChatDriverEvent::Agent(Box::new(
                        EventEnvelope::new(&identity, 2, None, payload)
                            .map_err(|error| error.to_string())?,
                    )),
                )
                .map_err(|error| error.to_string())?
            } else {
                append(&log, 2, payload)?
            };
            if mode == "call-pruned" || mode == "duplicate-pruned" {
                for _ in 0..20 {
                    log.append(
                        "workspace",
                        Some("conversation"),
                        "turn",
                        ChatDriverEvent::TurnStatus {
                            status: "running".into(),
                        },
                    )
                    .map_err(|error| error.to_string())?;
                }
                // running 只 Flush；追加原非终态 SyncData safe point，才能触发真实 coverage/prune。
                log.append(
                    "workspace",
                    Some("conversation"),
                    "turn",
                    ChatDriverEvent::TurnConfiguration {
                        permission_mode: "default".into(),
                        approval_policy: "on-request".into(),
                        attachments: Vec::new(),
                    },
                )
                .map_err(|error| error.to_string())?;
                assert!(
                    log.replay("workspace", Some("conversation"), "turn", 0)
                        .map_err(|error| error.to_string())?
                        .retained_earliest_cursor
                        .is_some_and(|floor| floor > call.sequence)
                );
            }
            if mode == "duplicate" || mode == "duplicate-pruned" {
                log.append(
                    "workspace",
                    Some("conversation"),
                    "turn",
                    call.payload.clone(),
                )
                .map_err(|error| error.to_string())?;
            }
            if mode == "native-content-conflict" {
                let ChatDriverEvent::Agent(original) = &call.payload else {
                    return Err("原调用类型丢失".into());
                };
                let mut changed = original.as_ref().clone();
                if let AgentEvent::ToolCall { invocation, .. } = &mut changed.payload {
                    invocation
                        .args
                        .as_object_mut()
                        .ok_or("原调用args不是对象")?
                        .insert(
                            "title".into(),
                            serde_json::json!("同nativeID的不同调用内容"),
                        );
                }
                // 仅故障反控：保相同原nativeID，改变内容摘要，不能冒第二次真实工具执行。
                changed.content_hash = format!("conflict-{}", changed.content_hash);
                log.append(
                    "workspace",
                    Some("conversation"),
                    "turn",
                    ChatDriverEvent::Agent(Box::new(changed)),
                )
                .map_err(|error| error.to_string())?;
            }
            if mode == "ambiguous" {
                append(
                    &log,
                    3,
                    AgentEvent::ToolCall {
                        call_id: "actual-chart-call".into(),
                        invocation: ToolInvocation {
                            requested_name: "generate_chart".into(),
                            requested_args: args.clone(),
                            name: "generate_chart".into(),
                            args,
                            rewrites: Vec::new(),
                        },
                    },
                )?;
            }
        }
        match mode {
            "plain" => {
                result.data = None;
                result.mime_type = None;
            }
            "failed" => {
                result.success = false;
                result.error = Some("原工具失败".into());
            }
            "truncated" => result.truncated = true,
            "bad-mime" => result.mime_type = Some("application/json".into()),
            "bad-schema" => {
                let data = result
                    .data
                    .as_mut()
                    .and_then(serde_json::Value::as_object_mut)
                    .ok_or("真实标准工具data缺失")?;
                data.insert(
                    "$schema".into(),
                    serde_json::json!("https://example.invalid/not-vega"),
                );
            }
            _ => {}
        }
        append(
            &log,
            4,
            AgentEvent::ToolResult {
                call_id: if mode == "foreign-call" {
                    "other-call"
                } else {
                    "actual-chart-call"
                }
                .into(),
                name: "generate_chart".into(),
                result,
            },
        )?;
        let supplement = read(&log)?;
        let charts = supplement
            .records
            .iter()
            .filter(|record| matches!(record.payload, NativePresentationPayload::Chart { .. }))
            .count();
        assert_eq!(
            charts,
            usize::from(mode == "json" || mode == "duplicate" || mode == "call-pruned"),
            "原调用/公开data资格错误: {mode}"
        );
        let serialized = serde_json::to_string(&supplement).map_err(|error| error.to_string())?;
        assert!(!serialized.contains("must-not-copy-private-chart-log"));
        assert!(!serialized.contains("requested_args"));
    }
    Ok(())
}

#[test]
fn goal_revision_keeps_original_facts_without_creating_graph_display_activity() -> Result<(), String>
{
    let exec = ExecEvent::run(
        "workspace",
        "conversation",
        "run-1",
        RuntimeEventKind::RunGoalUpdated,
        serde_json::json!({"goal_revision":2,"requirement_count":6}),
    );
    let envelope = ChatEventEnvelope {
        journal_generation: None,
        schema_version: super::CHAT_EVENT_SCHEMA_VERSION,
        event_id: "goal-revision-event".into(),
        content_hash: "controlled-hash".into(),
        sequence: 7,
        stream_id: "main-stream".into(),
        workspace_id: "workspace".into(),
        conversation_id: Some("conversation".into()),
        root_turn_id: "turn".into(),
        turn_id: "turn".into(),
        message_id: "turn".into(),
        timestamp: Utc::now(),
        payload: ChatDriverEvent::Execution(Box::new(exec)),
    };
    assert!(
        presentation_record(&envelope, &[]).is_none(),
        "Goal changes cannot create graph activities"
    );
    let ChatDriverEvent::Execution(event) = &envelope.payload else {
        return Err("Goal source missing".into());
    };
    assert_eq!(event.run_id, "run-1");
    assert_eq!(
        event.payload.get("goal_revision"),
        Some(&serde_json::json!(2))
    );
    assert_eq!(
        event.payload.get("requirement_count"),
        Some(&serde_json::json!(6))
    );
    assert_eq!(envelope.sequence, 7);
    assert_eq!(envelope.message_id, "turn");
    let retired = serde_json::json!({"kind":"task_revision","data":{"event":event}});
    assert!(
        serde_json::from_value::<NativePresentationPayload>(retired).is_err(),
        "retired graph display data must not be accepted as current activity"
    );
    Ok(())
}

#[test]
fn native_activity_projection_ignores_unrelated_run_events() -> Result<(), String> {
    let exec = ExecEvent::run(
        "workspace",
        "conversation",
        "run-1",
        RuntimeEventKind::RunStarted,
        serde_json::json!({}),
    );
    let envelope = ChatEventEnvelope {
        journal_generation: None,
        schema_version: super::CHAT_EVENT_SCHEMA_VERSION,
        event_id: "unrelated-event".into(),
        content_hash: "controlled-hash".into(),
        sequence: 8,
        stream_id: "main-stream".into(),
        workspace_id: "workspace".into(),
        conversation_id: Some("conversation".into()),
        root_turn_id: "turn".into(),
        turn_id: "turn".into(),
        message_id: "turn".into(),
        timestamp: Utc::now(),
        payload: ChatDriverEvent::Execution(Box::new(exec)),
    };
    assert!(presentation_record(&envelope, &[]).is_none());
    Ok(())
}

#[test]
fn question_projection_keeps_identity_and_bounds_prompt() -> Result<(), String> {
    use crate::hitl::{HitlRequestIdentity, HitlRequestKind, HitlRequestScope};
    let identity = HitlRequestIdentity {
        request_id: "req-1".into(),
        response_target: "target-1".into(),
        scope: HitlRequestScope {
            workspace_id: Some("workspace".into()),
            conversation_id: Some("conversation".into()),
            ..Default::default()
        },
        kind: HitlRequestKind::Input,
    };
    let envelope = ChatEventEnvelope {
        journal_generation: None,
        schema_version: super::CHAT_EVENT_SCHEMA_VERSION,
        event_id: "question-event".into(),
        content_hash: "controlled-hash".into(),
        sequence: 9,
        stream_id: "main-stream".into(),
        workspace_id: "workspace".into(),
        conversation_id: Some("conversation".into()),
        root_turn_id: "turn".into(),
        turn_id: "turn".into(),
        message_id: "turn".into(),
        timestamp: Utc::now(),
        payload: ChatDriverEvent::InputRequest {
            request_id: "req-1".into(),
            identity: Some(identity.clone()),
            prompt: "问题".repeat(400),
        },
    };
    let record = presentation_record(&envelope, &[]).ok_or("question record missing")?;
    match record.payload {
        NativePresentationPayload::QuestionRequest {
            request_id,
            identity: recorded,
            prompt,
        } => {
            assert_eq!(request_id, "req-1");
            assert_eq!(recorded, identity);
            assert_eq!(prompt.chars().count(), QUESTION_PROMPT_CHARS + 1);
            assert!(prompt.ends_with('…'));
            // 私有 context 与答复正文不进入展示补充。
            assert!(!prompt.contains("context"));
        }
        _ => return Err("expected question request payload".to_string()),
    }
    Ok(())
}

#[test]
fn question_release_projection_keeps_cleanup_and_explicit_outcome_separate() -> Result<(), String> {
    use crate::hitl::{HitlRequestIdentity, HitlRequestKind, HitlRequestScope};
    let identity = HitlRequestIdentity {
        request_id: "req-2".into(),
        response_target: "target-2".into(),
        scope: HitlRequestScope {
            workspace_id: Some("workspace".into()),
            conversation_id: Some("conversation".into()),
            ..Default::default()
        },
        kind: HitlRequestKind::Approval,
    };
    let envelope = ChatEventEnvelope {
        journal_generation: None,
        schema_version: super::CHAT_EVENT_SCHEMA_VERSION,
        event_id: "question-released-event".into(),
        content_hash: "controlled-hash".into(),
        sequence: 10,
        stream_id: "main-stream".into(),
        workspace_id: "workspace".into(),
        conversation_id: Some("conversation".into()),
        root_turn_id: "turn".into(),
        turn_id: "turn".into(),
        message_id: "turn".into(),
        timestamp: Utc::now(),
        payload: ChatDriverEvent::HitlRequestReleased {
            identity: identity.clone(),
            outcome: None,
        },
    };
    let record = presentation_record(&envelope, &[]).ok_or("release record missing")?;
    match record.payload {
        NativePresentationPayload::QuestionReleased {
            identity: recorded,
            outcome,
        } => {
            assert_eq!(recorded, identity);
            assert!(outcome.is_none());
        }
        _ => return Err("expected question released payload".to_string()),
    }
    let settled = ChatEventEnvelope {
        payload: ChatDriverEvent::HitlRequestReleased {
            identity: identity.clone(),
            outcome: Some(crate::hitl::HitlRequestOutcome::Approved),
        },
        ..envelope
    };
    let record = presentation_record(&settled, &[]).ok_or("settled record missing")?;
    assert!(
        matches!(record.payload, NativePresentationPayload::QuestionReleased {
        identity: recorded, outcome: Some(crate::hitl::HitlRequestOutcome::Approved),
    } if recorded == identity)
    );
    Ok(())
}

#[test]
fn malformed_current_presentation_is_rejected_without_replaying_changes() -> Result<(), String> {
    for mode in ["coverage-version", "activity-body"] {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(mode);
        let retention = ChatEventRetention::default();
        let log = ChatEventLog::open(&root, retention).map_err(|error| error.to_string())?;
        let parent = append(
            &log,
            1,
            AgentEvent::AssistantMessage {
                block: block("body", AssistantPhase::Commentary, "原始正文"),
            },
        )?;
        let ChatDriverEvent::Agent(parent_event) = &parent.payload else {
            return Err("original source event missing".into());
        };
        subagent(
            &log,
            1,
            RuntimeEventKind::Started,
            parent_event.event_id.as_str(),
        )?;
        let live = read(&log)?;
        assert_eq!(
            live.records
                .iter()
                .filter(|record| matches!(
                    record.payload,
                    NativePresentationPayload::Subagent { .. }
                ))
                .count(),
            1
        );
        let database = log
            .store
            .get()
            .map_err(|error| error.to_string())?
            .database()
            .clone();
        let change_count =
            super::chat_event_store_tests::change_row_count(&log, "workspace", "conversation")?;
        let damaged_id = if mode == "coverage-version" {
            let mut coverage: PersistedCheckpoint<serde_json::Value> = serde_json::from_value(
                checkpoint_payload(&log, "workspace", "conversation", "coverage")?
                    .ok_or("coverage missing")?,
            )
            .map_err(|error| error.to_string())?;
            coverage
                .state
                .get_mut("presentation")
                .and_then(serde_json::Value::as_object_mut)
                .ok_or("presentation coverage missing")?
                .remove("projection_version");
            put_checkpoint_row(
                &log,
                "workspace",
                "conversation",
                "coverage",
                serde_json::to_value(coverage).map_err(|error| error.to_string())?,
                Some(2),
            )?;
            read_business(&database,|connection|connection.query_row("SELECT source_content_id FROM echo_product_chat_projection WHERE workspace_id='workspace' AND conversation_id='conversation' AND publication_key='coverage'",[],|row|row.get::<_,String>(0)).map_err(|error|ChatEventLogError::Storage(error.to_string()))).map_err(|error|error.to_string())?
        } else {
            let id=read_business(&database,|connection|connection.query_row("SELECT source_content_id FROM echo_product_chat_projection WHERE workspace_id='workspace' AND conversation_id='conversation' AND publication_key LIKE 'activity-body:%' ORDER BY publication_key DESC LIMIT 1",[],|row|row.get::<_,String>(0)).map_err(|error|ChatEventLogError::Storage(error.to_string()))).map_err(|error|error.to_string())?;
            write_business(&database,|connection|{
                connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE content_id=?1",echo_agent::sqlite::rusqlite::params![id]).map_err(|error|ChatEventLogError::Storage(error.to_string()))?;Ok(())
            }).map_err(|error|error.to_string())?;
            id
        };
        let raw = |database: &echo_agent::sqlite::SqliteDatabase| -> Result<Vec<u8>, String> {
            read_business(database, |connection| {
                connection
                    .query_row(
                        "SELECT payload FROM echo_agent_content_blob WHERE content_id=?1",
                        echo_agent::sqlite::rusqlite::params![damaged_id],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .map_err(|error| ChatEventLogError::Storage(error.to_string()))
            })
            .map_err(|error| error.to_string())
        };
        let before = raw(&database)?;
        drop(log);
        let cold = ChatEventLog::open(&root, retention).map_err(|error| error.to_string())?;
        assert!(
            read(&cold).is_err(),
            "{mode}: damaged current presentation must be rejected, never replay repaired"
        );
        assert_eq!(
            raw(&database)?,
            before,
            "{mode}: refusing the read must preserve the exact damaged current original"
        );
        assert_eq!(
            super::chat_event_store_tests::change_row_count(&cold, "workspace", "conversation")?,
            change_count,
            "{mode}: malformed current rows cannot be repaired by consuming or rewriting original history"
        );
    }
    Ok(())
}

#[cfg(feature = "test-utils")]
#[tokio::test]
async fn native_presentation_batch_loads_each_root_once_and_keeps_missing_source_unavailable()
-> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = Arc::new(
        ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?,
    );
    let mut sources = Vec::new();
    for root in 0..3 {
        let turn = format!("turn-{root}");
        for execution in 0..2 {
            let execution_id = format!("execution-{root}-{execution}");
            let identity = EventIdentity::new(format!("stream-{root}-{execution}"), &turn)
                .and_then(|value| value.with_conversation_id("conversation"))
                .and_then(|value| value.with_message_id(&turn))
                .and_then(|value| value.with_execution_id(&execution_id))
                .map_err(|error| error.to_string())?;
            let event = EventEnvelope::new(
                &identity,
                1,
                None,
                AgentEvent::ToolCall {
                    call_id: format!("call-{root}-{execution}"),
                    invocation: ToolInvocation {
                        requested_name: "read_file".into(),
                        requested_args: serde_json::json!({}),
                        name: "read_file".into(),
                        args: serde_json::json!({}),
                        rewrites: Vec::new(),
                    },
                },
            )
            .map_err(|error| error.to_string())?;
            log.append(
                "workspace",
                Some("conversation"),
                &turn,
                ChatDriverEvent::Agent(Box::new(event)),
            )
            .map_err(|error| error.to_string())?;
            sources.push(NativeTurnSource {
                workspace_id: "workspace".into(),
                conversation_id: "conversation".into(),
                root_turn_id: turn.clone(),
                turn_id: turn.clone(),
                execution_id,
            });
        }
    }
    let cancel = echo_agent::agent::CancellationToken::new();
    log.native_presentations_batch_async("workspace", "conversation", &sources, &cancel)
        .await
        .map_err(|error| error.to_string())?;
    let mut missing = sources.first().cloned().ok_or("source fixture missing")?;
    missing.execution_id = "missing-original-witness".into();
    sources.push(missing);
    let observer = native_history_perf_io::Observation::begin(temp.path().to_path_buf())?;
    let values = log
        .native_presentations_batch_async("workspace", "conversation", &sources, &cancel)
        .await
        .map_err(|error| error.to_string())?;
    let counts = observer.finish()?;
    assert_eq!(values.len(), 7);
    for value in values.iter().take(6) {
        let value = value.as_ref().map_err(|error| error.to_string())?;
        assert!(value.prefix_complete);
        assert_eq!(
            value.records.len(),
            2,
            "same root retains both original executions"
        );
    }
    assert!(matches!(
        values.last(),
        Some(Err(ChatEventLogError::NativeHistoryGap { .. }))
    ));
    let coverage = counts
        .get("coverage_load")
        .ok_or("missing current coverage read observation")?;
    assert_eq!(
        (coverage.attempted, coverage.succeeded, coverage.failed),
        (1, 1, 0),
        "one exact current coverage read serves the whole batch"
    );
    for operation in ["journal_sync", "coverage_save", "anchor_save"] {
        assert!(
            counts
                .get(operation)
                .is_none_or(|count| count.attempted == 0),
            "current read must not invent a {operation} operation"
        );
    }
    assert_eq!(
        counts
            .get("presentation_load")
            .ok_or("missing root count")?
            .attempted,
        3
    );
    assert_eq!(
        counts
            .get("anchor_load")
            .ok_or("missing witness count")?
            .attempted,
        7
    );
    Ok(())
}

#[test]
fn ordinary_invocation_source_rejects_foreign_or_incomplete_metadata_without_writing_history()
-> Result<(), String> {
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(root.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    let original = append(
        &log,
        1,
        AgentEvent::AssistantMessage {
            block: block("original", AssistantPhase::Commentary, "原来源"),
        },
    )?;
    let ChatDriverEvent::Agent(parent) = original.payload else {
        return Err("original parent missing".into());
    };
    let event = invocation_event(1, RuntimeEventKind::Started, parent.event_id.as_str())?;
    validate_driver_event(&ChatDriverEvent::Execution(Box::new(event.clone())))
        .map_err(|error| error.to_string())?;
    validate_event_stream_identity(
        "workspace",
        Some("conversation"),
        "turn",
        &ChatDriverEvent::Execution(Box::new(event.clone())),
    )
    .map_err(|error| error.to_string())?;
    let before =
        super::chat_event_store_tests::change_row_count(&log, "workspace", "conversation")?;
    for mode in [
        "execution",
        "agent",
        "scope",
        "workspace",
        "conversation",
        "message",
        "parent",
        "parent-execution",
        "parent-event",
        "payload-execution",
        "payload-run",
        "sequence",
        "event-id",
        "hash",
        "stream",
        "timestamp",
        "version",
        "session",
        "child-conversation",
        "child-turn",
        "child-message",
    ] {
        let mut changed = event.clone();
        match mode {
            "execution" => changed.execution_id = Some("foreign".into()),
            "agent" => changed.agent = Some("foreign".into()),
            "scope" => changed.scope = crate::tasks::task_runtime::executor::ExecEventScope::Run,
            "workspace" => changed.workspace_id = "foreign".into(),
            "conversation" => changed.conversation_id = "foreign".into(),
            "payload-execution" => {
                changed
                    .payload
                    .as_object_mut()
                    .ok_or("payload not an object")?
                    .insert("execution_id".into(), serde_json::json!("foreign"));
            }
            "payload-run" => {
                changed
                    .payload
                    .as_object_mut()
                    .ok_or("payload not an object")?
                    .insert("run_id".into(), serde_json::json!("foreign"));
            }
            _ => {
                let metadata = changed.framework_event.as_mut().ok_or("metadata missing")?;
                match mode {
                    "message" => metadata.message_id = Some("foreign".into()),
                    "parent" => metadata.parent_agent = "foreign".into(),
                    "parent-execution" => {
                        metadata.parent_execution_id = Some(metadata.execution_id.clone())
                    }
                    "parent-event" => metadata.parent_event_id = Some(metadata.event_id.clone()),
                    "sequence" => metadata.sequence = 0,
                    "event-id" => metadata.event_id.clear(),
                    "hash" => metadata.content_hash = "sha256:damaged".into(),
                    "stream" => metadata.stream_id.clear(),
                    "timestamp" => metadata.timestamp = "invalid".into(),
                    "version" => metadata.schema_version = 0,
                    "session" => metadata.agent_session_id = None,
                    "child-conversation" => metadata.child_conversation_id = Some("".into()),
                    "child-turn" => metadata.child_turn_id = None,
                    "child-message" => metadata.child_message_id = Some(" ".into()),
                    _ => return Err(format!("unknown test mode {mode}")),
                }
            }
        }
        assert!(
            log.append(
                "workspace",
                Some("conversation"),
                "turn",
                ChatDriverEvent::Execution(Box::new(changed))
            )
            .is_err(),
            "{mode}: invalid source reached the original history writer"
        );
        assert_eq!(
            super::chat_event_store_tests::change_row_count(&log, "workspace", "conversation")?,
            before,
            "{mode}: rejection changed history"
        );
    }
    Ok(())
}

#[test]
fn ordinary_invocation_presentation_keeps_original_hash_parent_and_all_child_window_ids()
-> Result<(), String> {
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(root.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    let parent = append(
        &log,
        1,
        AgentEvent::AssistantMessage {
            block: block("original", AssistantPhase::Commentary, "原来源"),
        },
    )?;
    let ChatDriverEvent::Agent(parent_event) = parent.payload else {
        return Err("parent source missing".into());
    };
    let event = invocation_event(1, RuntimeEventKind::Started, parent_event.event_id.as_str())?;
    let expected = event
        .framework_event
        .clone()
        .ok_or("expected metadata missing")?;
    let actual = log
        .append(
            "workspace",
            Some("conversation"),
            "turn",
            ChatDriverEvent::Execution(Box::new(event)),
        )
        .map_err(|error| error.to_string())?;
    let supplement = read(&log)?;
    let record = supplement
        .records
        .iter()
        .find(|record| record.cursor.sequence == actual.sequence)
        .ok_or("original invocation activity missing")?;
    assert_eq!(record.content_hash, actual.content_hash);
    assert_eq!(record.event_id, actual.event_id);
    assert_eq!(
        record.scope.conversation_id.as_deref(),
        Some("conversation")
    );
    assert_eq!(record.scope.root_turn_id, "turn");
    let NativePresentationPayload::Subagent { event } = &record.payload else {
        return Err("ordinary invocation payload missing".into());
    };
    let metadata = event
        .framework_event
        .as_ref()
        .ok_or("record lost original witness")?;
    assert_eq!(metadata, &expected);
    assert_eq!(
        metadata.parent_event_id.as_deref(),
        Some(parent_event.event_id.as_str())
    );
    assert_eq!(
        metadata.parent_execution_id.as_deref(),
        Some("main-execution")
    );
    assert_eq!(metadata.agent_session_id.as_deref(), Some("child-session"));
    assert_eq!(
        metadata.child_conversation_id.as_deref(),
        Some("child-conversation")
    );
    assert_eq!(metadata.child_turn_id.as_deref(), Some("child-turn"));
    assert_eq!(metadata.child_message_id.as_deref(), Some("child-message"));
    let wire = serde_json::to_value(event).map_err(|error| error.to_string())?;
    assert!(wire.get("task_id").is_none());
    assert!(wire.get("subagent_run_id").is_none());
    assert!(wire.pointer("/framework_event/plan_revision").is_none());
    assert_eq!(
        wire.get("execution_id").and_then(serde_json::Value::as_str),
        Some("child-execution")
    );
    Ok(())
}
