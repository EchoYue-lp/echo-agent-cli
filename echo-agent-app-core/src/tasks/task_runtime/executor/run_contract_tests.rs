// 原Run-native/usage/真实进程配额与退出合同，去除正式图夹具。
#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use futures::stream::{self, BoxStream};

    struct ScriptedTurnAgent {
        script: fn(&str) -> Vec<AgentEvent>,
        execution_id: String,
    }

    impl ScriptedTurnAgent {
        fn new(script: fn(&str) -> Vec<AgentEvent>, execution_id: &str) -> Self {
            Self {
                script,
                execution_id: execution_id.to_string(),
            }
        }
    }

    impl Agent for ScriptedTurnAgent {
        fn name(&self) -> &str {
            "scripted-task-turn"
        }

        fn model_name(&self) -> &str {
            "scripted-model"
        }

        fn system_prompt(&self) -> &str {
            ""
        }

        fn execute_stream_message_with_invocation_context<'a>(
            &'a self,
            _message: echo_agent::llm::types::Message,
            _cancel: echo_agent::agent::CancellationToken,
            _invocation: echo_agent::agent::AgentInvocationContext,
        ) -> BoxFuture<
            'a,
            echo_agent::error::Result<BoxStream<'a, echo_agent::error::Result<AgentEvent>>>,
        > {
            let events = (self.script)(&self.execution_id);
            Box::pin(async move {
                Ok(Box::pin(stream::iter(events.into_iter().map(Ok))) as BoxStream<'a, _>)
            })
        }
    }

    // 测试source显式声明自身结算；通用正文确认不替代原生执行终态。
    fn scripted_execution_status(
        execution_id: &str,
        kind: echo_agent::agent::ExecutionStatusKind,
        sequence: u64,
    ) -> AgentEvent {
        AgentEvent::ExecutionStatus(echo_agent::agent::ExecutionStatus {
            adapter_generated: false,
            execution_id: execution_id.into(),
            request_id: None,
            sequence,
            phase: if kind == echo_agent::agent::ExecutionStatusKind::Started {
                echo_agent::agent::AgentPhase::Thinking
            } else {
                echo_agent::agent::AgentPhase::Terminal
            },
            status: kind,
            reason: None,
        })
    }

    fn turn_identity(
        run: &TaskRun,
        turn_id: &str,
    ) -> Result<echo_agent::agent::EventIdentity, String> {
        echo_agent::agent::EventIdentity::for_chat(
            Some(run.conversation_id.clone()),
            turn_id,
            run.root_message_id.clone(),
            Some(run.run_id.clone()),
        )
        .map_err(|error| error.to_string())
    }

    async fn drive_scripted_run_turn(
        store: Arc<TaskRuntimeStore>,
        run: &TaskRun,
        turn_id: &str,
        script: fn(&str) -> Vec<AgentEvent>,
    ) -> Result<TurnReceipt, String> {
        let _resources = store.test_resource_scope();
        store
            .configure_run_continuation(&run.run_id, true, false, None, None)
            .map_err(|error| error.to_string())?;
        let claim = store
            .claim_run_turn(
                &run.run_id,
                turn_id,
                RunTurnOrigin::User,
                TurnVisibility::Visible,
            )
            .map_err(|error| error.to_string())?;
        if !matches!(claim, super::super::store::RunTurnClaimOutcome::Started(ref started) if started.turn_id == turn_id)
        {
            return Err(format!(
                "scripted source did not claim its original RunTurn: {claim:?}"
            ));
        }
        let identity = turn_identity(run, turn_id)?
            .with_execution_id(turn_id)
            .map_err(|error| error.to_string())?;
        let blocking = TaskRuntimeOperation::new(store);
        let sink =
            EkoAgentTurnSink::for_run(run, &identity, blocking.clone(), HashSet::new(), None)
                .map_err(|error| error.to_string())?;
        let request = TurnRequest::new(identity, "test").mode(TurnMode::Execute);
        let receipt = AgentTurnDriver
            .drive(&ScriptedTurnAgent::new(script, turn_id), request, &sink)
            .await
            .map_err(|error| error.to_string())?;
        super::super::turn_lifecycle::persist_run_turn_terminal(&blocking, &run.run_id, &receipt)
            .await?;
        Ok(receipt)
    }

    async fn publication_run_fixture(
        root: &std::path::Path,
    ) -> anyhow::Result<(
        Arc<TaskRuntimeStore>,
        crate::agent_handle::AgentHandle,
        Arc<crate::chat_event_log::ChatEventLog>,
        Arc<super::super::command_cells::CommandCellRuntimeService>,
    )> {
        use echo_agent::testing::{MockLlmClient, MockTool};
        let store = Arc::new(TaskRuntimeStore::new_in_memory_with_shadow_root(
            root.join("store"),
        )?);
        let log = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
            store
                .sqlite_database()
                .ok_or_else(|| anyhow::anyhow!("original SQL owner missing"))?,
        )?);
        let runtime = super::super::command_cells::CommandCellRuntimeService::new(
            Arc::new(echo_agent::sandbox::LocalSandbox::new(Default::default())),
            log.clone(),
            crate::product_data_io::ProductDataIoService::new(),
        )
        .map_err(anyhow::Error::msg)?;
        runtime.bind_store(&store);
        let llm = Arc::new(
            MockLlmClient::new()
                .with_model_name("publication-fixture")
                .then_tool_call("publication-read", "read_file", r#"{"path":"README.md"}"#)
                .with_response("受控 publication 原公开回答🧭"),
        );
        let agent = crate::agent_handle::AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("publication-fixture")
                .llm_client(llm)
                .tool(Box::new(MockTool::new("read_file").with_parameters(serde_json::json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]})).with_response("原只读证据")))
                .build()?,
        );
        Ok((store, agent, log, runtime))
    }

    fn seed_direct_run(store: &TaskRuntimeStore) -> Result<String, String> {
        let id = uuid::Uuid::new_v4().to_string();
        store
            .create_run(
                &id,
                &store.active_workspace_id(),
                "c1",
                "m1",
                DomainProfile::General,
                "observe original run effects",
                "",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run(&id, TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        Ok(id)
    }
    #[tokio::test]
    async fn owned_run_usage_is_durable_without_trace_and_trace_projection_never_rebills()
    -> anyhow::Result<()> {
        use echo_agent::agent::{
            EventEnvelope, EventIdentity, ModelCallObservation, ModelCallOutcome,
        };
        for with_trace in [false, true] {
            let directory = tempfile::tempdir()?;
            let (workspace, conversation, original_owner, journal_identity, path, generation) = {
                let (store, _agent, log, runtime) =
                    publication_run_fixture(directory.path()).await?;
                let _resources = store.test_resource_scope();
                let run_id = seed_direct_run(&store).map_err(anyhow::Error::msg)?;
                let run = store
                    .get_run(&run_id)?
                    .ok_or_else(|| anyhow::anyhow!("run missing"))?;
                let turn = "actual-owned-usage-turn";
                // 原公开配置/claim必须真实进入Started；Ok也可能是NotSubmitted。
                store.configure_run_continuation(&run_id, true, false, None, None)?;
                let claim = store.claim_run_turn(
                    &run_id,
                    turn,
                    RunTurnOrigin::User,
                    TurnVisibility::Visible,
                )?;
                anyhow::ensure!(
                    matches!(&claim, super::super::store::RunTurnClaimOutcome::Started(started) if started.turn_id == turn),
                    "usage fixture original claim was not Started: {claim:?}"
                );
                let errors = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
                let trace: Option<ExecSink> = if with_trace {
                    let log = log.clone();
                    let errors = errors.clone();
                    Some(Arc::new(move |event| {
                        if event.event == RuntimeEventKind::Usage {
                            // 原Exec trace可投到Run根；费用必须按显式native source去重，不能猜Run ID。
                            for _ in 0..2 {
                                if let Err(error) = log.append(
                                    &event.workspace_id,
                                    Some(&event.conversation_id),
                                    "trace-original-run-root",
                                    crate::chat_driver::ChatDriverEvent::Execution(Box::new(
                                        event.clone(),
                                    )),
                                ) {
                                    errors
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner())
                                        .push(error.to_string());
                                }
                            }
                        }
                    }))
                } else {
                    None
                };
                let identity = EventIdentity::for_chat(
                    Some(run.conversation_id.clone()),
                    turn,
                    turn,
                    Some(run_id.clone()),
                )?
                .with_execution_id("original-native-execution-distinct-from-run")?;
                let sink = EkoAgentTurnSink::for_run(
                    &run,
                    &identity,
                    TaskRuntimeOperation::new(store.clone()),
                    HashSet::new(),
                    trace,
                )?;
                let started = AgentEvent::ExecutionStatus(echo_agent::agent::ExecutionStatus {
                    adapter_generated: false,
                    execution_id: "original-native-execution-distinct-from-run".into(),
                    request_id: None,
                    sequence: 1,
                    phase: echo_agent::agent::AgentPhase::Thinking,
                    status: echo_agent::agent::ExecutionStatusKind::Started,
                    reason: None,
                });
                let waiting = AgentEvent::ExecutionStatus(echo_agent::agent::ExecutionStatus {
                    adapter_generated: false,
                    execution_id: "original-native-execution-distinct-from-run".into(),
                    request_id: Some("owned-logical-call".into()),
                    sequence: 2,
                    phase: echo_agent::agent::AgentPhase::Thinking,
                    status: echo_agent::agent::ExecutionStatusKind::Waiting,
                    reason: None,
                });
                let usage = AgentEvent::LlmUsage {
                    model: "source-model".into(),
                    prompt_tokens: 100,
                    completion_tokens: 20,
                    total_tokens: 120,
                    cached_prompt_tokens: 50,
                    cache_creation_prompt_tokens: 5,
                    usage_reported: true,
                    observation: Some(ModelCallObservation {
                        call_id: "owned-logical-call".into(),
                        attempt_id: "actual-attempt".into(),
                        outcome: ModelCallOutcome::Completed,
                        request_duration_ms: 1200,
                        first_output_ms: Some(100),
                        last_output_ms: Some(1100),
                        output_samples: 2,
                        timing_comparable: true,
                    }),
                };
                for (index, payload) in [started, waiting, usage].into_iter().enumerate() {
                    let event = EventEnvelope::new(
                        &identity,
                        u64::try_from(index)?.saturating_add(1),
                        None,
                        payload,
                    )?;
                    EventSink::on_event(&sink, event.clone()).await?;
                    if matches!(event.payload, AgentEvent::LlmUsage { .. }) {
                        EventSink::on_event(&sink, event).await?;
                    }
                }
                assert!(
                    errors
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .is_empty()
                );
                let snapshot = log.conversation_usage(&run.workspace_id, &run.conversation_id)?;
                assert_eq!(
                    (
                        snapshot.main.steps,
                        snapshot.main.attempts,
                        snapshot.main.pending_calls
                    ),
                    (1, 1, 0)
                );
                assert_eq!(
                    (
                        snapshot.main.input_tokens,
                        snapshot.main.output_tokens,
                        snapshot.main.cached_tokens
                    ),
                    (100, 20, 50)
                );
                assert_eq!(snapshot.turns, 1);
                assert!(snapshot.turns_known);
                let events = log.replay(&run.workspace_id, Some(&run.conversation_id), turn, 0)?;
                assert_eq!(events.events.iter().filter(|event|matches!(&event.payload,
                    crate::chat_driver::ChatDriverEvent::Agent(agent) if matches!(agent.payload,AgentEvent::LlmUsage {..}))).count(),1);
                // This fixture directly owns the sink; unlike the production
                // driver it must explicitly join the same session's EOF drain.
                sink.run_turn
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("original RunTurn persistence owner missing"))?
                    .close()
                    .await?;
                runtime.shutdown().await.map_err(anyhow::Error::msg)?;
                drop(sink);
                drop(runtime);
                let database = log.sqlite_database()?;
                (
                    run.workspace_id,
                    run.conversation_id,
                    Arc::downgrade(&log),
                    snapshot.journal_identity,
                    database.path().to_path_buf(),
                    database.product_data_generation().to_owned(),
                )
            };
            assert!(
                original_owner.upgrade().is_none(),
                "释放原log owner后才叫cold reopen"
            );
            // Cold-open the producer's original SQL database, never a new log root.
            let database = echo_agent::sqlite::SqliteDatabase::open_existing_workspace_core(
                path, generation, &workspace,
            )?
            .ok_or_else(|| anyhow::anyhow!("original usage database missing"))?;
            let cold = crate::chat_event_log::ChatEventLog::from_database(database)?;
            let restored = cold.conversation_usage(&workspace, &conversation)?;
            assert_eq!(restored.journal_identity, journal_identity);
            assert_eq!(
                (
                    restored.main.steps,
                    restored.main.attempts,
                    restored.main.pending_calls
                ),
                (1, 1, 0)
            );
            assert_eq!(
                (
                    restored.main.input_tokens,
                    restored.main.output_tokens,
                    restored.main.cached_tokens
                ),
                (100, 20, 50)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn owned_run_usage_never_unlocks_native_publication_without_a_source_witness()
    -> anyhow::Result<()> {
        use echo_agent::agent::{EventEnvelope, EventIdentity};
        let directory = tempfile::tempdir()?;
        let (store, _agent, log, _runtime) = publication_run_fixture(directory.path()).await?;
        let _resources = store.test_resource_scope();
        let run_id = seed_direct_run(&store).map_err(anyhow::Error::msg)?;
        let run = store
            .get_run(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("run missing"))?;
        let turn = "usage-observation-is-not-started";
        store.configure_run_continuation(&run_id, true, false, None, None)?;
        let claim =
            store.claim_run_turn(&run_id, turn, RunTurnOrigin::User, TurnVisibility::Visible)?;
        anyhow::ensure!(
            matches!(&claim, super::super::store::RunTurnClaimOutcome::Started(started) if started.turn_id == turn),
            "usage fixture original claim was not Started: {claim:?}"
        );
        let identity =
            EventIdentity::for_chat(Some(run.conversation_id.clone()), turn, turn, Some(run_id))?
                .with_execution_id("usage-only-execution")?;
        let sink = EkoAgentTurnSink::for_run(
            &run,
            &identity,
            TaskRuntimeOperation::new(store),
            HashSet::new(),
            None,
        )?;
        for (index, payload) in [
            AgentEvent::LlmUsage {
                model: "observed".into(),
                prompt_tokens: 10,
                completion_tokens: 2,
                total_tokens: 12,
                cached_prompt_tokens: 0,
                cache_creation_prompt_tokens: 0,
                usage_reported: true,
                observation: None,
            },
            AgentEvent::FinalAnswer("没有原发布见证，不能给正文补资格".into()),
        ]
        .into_iter()
        .enumerate()
        {
            EventSink::on_event(
                &sink,
                EventEnvelope::new(
                    &identity,
                    u64::try_from(index)?.saturating_add(1),
                    None,
                    payload,
                )?,
            )
            .await?;
        }
        let replay = log.replay(&run.workspace_id, Some(&run.conversation_id), turn, 0)?;
        assert_eq!(replay.events.iter().filter(|event|matches!(&event.payload,
            crate::chat_driver::ChatDriverEvent::Agent(agent) if matches!(agent.payload,AgentEvent::LlmUsage {..}))).count(),1);
        assert!(!replay.events.iter().any(|event|matches!(&event.payload,
            crate::chat_driver::ChatDriverEvent::Agent(agent) if matches!(agent.payload,AgentEvent::FinalAnswer(_)|AgentEvent::ExecutionStatus(_)))));
        Ok(())
    }

    #[tokio::test]
    async fn owned_run_usage_retries_original_accounting_after_journal_success()
    -> anyhow::Result<()> {
        use echo_agent::agent::{EventEnvelope, EventIdentity};
        let directory = tempfile::tempdir()?;
        let (store, _agent, log, _runtime) = publication_run_fixture(directory.path()).await?;
        let _resources = store.test_resource_scope();
        let run_id = seed_direct_run(&store).map_err(anyhow::Error::msg)?;
        let run = store
            .get_run(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("run missing"))?;
        let turn = "restore-original-accounting-after-error";
        store.configure_run_continuation(&run_id, true, false, None, None)?;
        let claim =
            store.claim_run_turn(&run_id, turn, RunTurnOrigin::User, TurnVisibility::Visible)?;
        anyhow::ensure!(
            matches!(&claim, super::super::store::RunTurnClaimOutcome::Started(started) if started.turn_id == turn),
            "usage fixture original claim was not Started: {claim:?}"
        );
        let identity = EventIdentity::for_chat(
            Some(run.conversation_id.clone()),
            turn,
            turn,
            Some(run_id.clone()),
        )?
        .with_execution_id("actual-usage-execution")?;
        let sink = EkoAgentTurnSink::for_run(
            &run,
            &identity,
            TaskRuntimeOperation::new(store.clone()),
            HashSet::new(),
            None,
        )?;
        let usage = EventEnvelope::new(
            &identity,
            1,
            None,
            AgentEvent::LlmUsage {
                model: "source-model".into(),
                prompt_tokens: 10,
                completion_tokens: 2,
                total_tokens: 12,
                cached_prompt_tokens: 0,
                cache_creation_prompt_tokens: 0,
                usage_reported: true,
                observation: None,
            },
        )?;
        let database = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("original accounting SQL owner missing"))?;
        // 装配先绑定原active RunTurn；仅拒绝真实usage入账事务，原日志仍须先耐久。
        database.transaction_blocking(None, |connection| {
            connection
                .execute_batch(
                    "CREATE TRIGGER reject_original_usage_accounting BEFORE INSERT ON echo_product_task_record
                     WHEN NEW.record_kind='event' AND NEW.status='run_turn_usage_accounted'
                     BEGIN SELECT RAISE(ABORT,'original usage accounting fault'); END",
                )
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        let first = EventSink::on_event(&sink, usage.clone()).await;
        assert!(first.is_err(), "原accounting失败必须保留");
        assert!(log.replay(&run.workspace_id,Some(&run.conversation_id),turn,0)?.events.iter().any(|event|
            matches!(&event.payload,crate::chat_driver::ChatDriverEvent::Agent(agent) if matches!(agent.payload,AgentEvent::LlmUsage {..}))),
            "此次故障发生在原LU已journal之后");
        assert_eq!(
            store
                .get_run_state(&run_id)?
                .and_then(|state| state.continuation)
                .ok_or_else(|| anyhow::anyhow!("continuation missing after accounting fault"))?
                .tokens_used,
            0,
            "失败事务不得提前计费"
        );
        database.transaction_blocking(None, |connection| {
            connection
                .execute_batch("DROP TRIGGER reject_original_usage_accounting")
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        EventSink::on_event(&sink, usage.clone()).await?;
        EventSink::on_event(&sink, usage).await?;
        let continuation = store
            .get_run_state(&run_id)?
            .and_then(|state| state.continuation)
            .ok_or_else(|| anyhow::anyhow!("continuation missing"))?;
        assert_eq!(
            continuation.tokens_used, 12,
            "同envelope重试须完成原费用且不得重复加账"
        );
        let stats = log.conversation_usage(&run.workspace_id, &run.conversation_id)?;
        assert_eq!(
            (
                stats.main.input_tokens,
                stats.main.output_tokens,
                stats.main.attempts
            ),
            (10, 2, 1)
        );
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_task_progress_save_fact_cannot_create_execution_head() -> anyhow::Result<()>
    {
        let store = Arc::new(TaskRuntimeStore::new_in_memory()?);
        let _resources = store.test_resource_scope();
        let run_id = seed_direct_run(&store).map_err(anyhow::Error::msg)?;
        let run = store
            .get_run(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("run missing"))?;
        let turn = "no-native-head-turn";
        store.configure_run_continuation(&run_id, true, false, None, None)?;
        let claim =
            store.claim_run_turn(&run_id, turn, RunTurnOrigin::User, TurnVisibility::Visible)?;
        anyhow::ensure!(
            matches!(&claim, super::super::store::RunTurnClaimOutcome::Started(started) if started.turn_id == turn),
            "save-fact fixture original claim was not Started: {claim:?}"
        );
        let identity = turn_identity(&run, turn)
            .map_err(anyhow::Error::msg)?
            .with_execution_id(turn)?;
        let sink = EkoAgentTurnSink::for_run(
            &run,
            &identity,
            TaskRuntimeOperation::new(store.clone()),
            HashSet::new(),
            None,
        )?;
        let save = echo_agent::memory::TranscriptProjectionSettlement {
            status: echo_agent::memory::TranscriptProjectionSettlementStatus::Blocked,
            operation_id: Some("not-an-execution-head".into()),
            conversation_id: Some(run.conversation_id.clone()),
            generation_id: None,
            attempt: 1,
            error_class: Some(echo_agent::memory::TranscriptProjectionErrorClass::OutcomeUnknown),
            detail: None,
        };
        sink.on_event(echo_agent::agent::EventEnvelope::new(
            &identity,
            1,
            None,
            AgentEvent::TranscriptProjectionSettlement(save),
        )?)
        .await?;
        sink.on_event(echo_agent::agent::EventEnvelope::new(
            &identity,
            2,
            None,
            AgentEvent::FinalAnswer("must not bootstrap publication".into()),
        )?)
        .await?;
        assert!(!store.list_events(&run_id, 0)?.iter().any(|event| {
            event
                .payload
                .get("kind")
                .and_then(serde_json::Value::as_str)
                == Some("native_agent_event")
        }));
        Ok(())
    }

    #[tokio::test]
    async fn task_turn_driver_rejects_stream_without_terminal() -> Result<(), String> {
        fn missing_terminal(execution_id: &str) -> Vec<AgentEvent> {
            vec![
                scripted_execution_status(
                    execution_id,
                    echo_agent::agent::ExecutionStatusKind::Started,
                    0,
                ),
                AgentEvent::AssistantMessage {
                    block: echo_agent::agent::AssistantMessageBlock {
                        provider_source: None,
                        block_id: "missing-terminal-block".to_string(),
                        request_id: "missing-terminal-request".to_string(),
                        sequence: 1,
                        phase: echo_agent::agent::AssistantPhase::Commentary,
                        delta: "partial output".to_string(),
                        complete: true,
                        provider: Some("eko-native-test-fixture".to_string()),
                        reasoning: None,
                    },
                },
            ]
        }

        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let run_id = seed_direct_run(&store)?;
        let run = store
            .get_run(&run_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "missing-terminal run was not created".to_string())?;
        let receipt = drive_scripted_run_turn(
            store.clone(),
            &run,
            "missing-terminal-turn",
            missing_terminal,
        )
        .await?;

        // 原envelope在EOF先报告agent_stream；后续projection诊断不能覆盖这一首因。
        assert!(
            matches!(receipt.outcome, TurnOutcome::Failed(ref failure)
            if failure.code == "agent_stream"
                && failure.message == "agent stream ended without a terminal event"),
            "original missing-terminal receipt: {receipt:?}"
        );
        assert!(receipt.final_answer.is_none());
        assert_eq!(receipt.usage().tokens_used, None);
        Ok(())
    }

    #[tokio::test]
    async fn task_turn_driver_preserves_typed_provider_timeout_and_cancel() -> Result<(), String> {
        fn provider_failure(execution_id: &str) -> Vec<AgentEvent> {
            let failure = echo_agent::error::AgentFailure {
                category: echo_agent::error::AgentFailureCategory::Llm,
                terminal_kind: echo_agent::error::AgentTerminalKind::TimedOut,
                retryable: true,
                code: "llm_timeout".to_string(),
                http_status: Some(504),
                message: "provider timed out".to_string(),
            };
            vec![
                scripted_execution_status(
                    execution_id,
                    echo_agent::agent::ExecutionStatusKind::Started,
                    0,
                ),
                AgentEvent::Error {
                    source: "llm".to_string(),
                    message: failure.message.clone(),
                    failure,
                },
                scripted_execution_status(
                    execution_id,
                    echo_agent::agent::ExecutionStatusKind::Failed,
                    1,
                ),
            ]
        }

        fn cancelled(execution_id: &str) -> Vec<AgentEvent> {
            vec![
                scripted_execution_status(
                    execution_id,
                    echo_agent::agent::ExecutionStatusKind::Started,
                    0,
                ),
                AgentEvent::Cancelled,
                scripted_execution_status(
                    execution_id,
                    echo_agent::agent::ExecutionStatusKind::Cancelled,
                    1,
                ),
            ]
        }

        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let run_id = seed_direct_run(&store)?;
        let run = store
            .get_run(&run_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "typed-terminal run was not created".to_string())?;
        let failed =
            drive_scripted_run_turn(store.clone(), &run, "provider-timeout", provider_failure)
                .await?;
        match failed.outcome {
            TurnOutcome::Failed(failure) => {
                assert_eq!(
                    failure.category,
                    echo_agent::error::AgentFailureCategory::Llm
                );
                assert_eq!(
                    failure.terminal_kind,
                    echo_agent::error::AgentTerminalKind::TimedOut
                );
                assert!(failure.retryable);
                assert_eq!(failure.code, "llm_timeout");
                assert_eq!(failure.http_status, Some(504));
            }
            other => return Err(format!("expected typed provider failure, got {other:?}")),
        }
        let cancelled =
            drive_scripted_run_turn(store.clone(), &run, "cancelled-turn", cancelled).await?;
        assert!(matches!(cancelled.outcome, TurnOutcome::Cancelled));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn task_runtime_operation_keeps_async_heartbeat_responsive() -> Result<(), String> {
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let operation = TaskRuntimeOperation::new(store);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let operation = tokio::spawn(async move {
            operation
                .run("TaskRuntime operation heartbeat test", move |_store| {
                    let _ignored = entered_tx.send(());
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .map_err(|error| {
                            StoreError::InvalidPlan(format!(
                                "TaskRuntime operation release failed: {error}"
                            ))
                        })?;
                    Ok(())
                })
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(1), entered_rx)
            .await
            .map_err(|_| "blocking operation did not start".to_string())?
            .map_err(|_| "blocking operation start signal was dropped".to_string())?;
        let heartbeat_started = std::time::Instant::now();
        tokio::time::timeout(std::time::Duration::from_millis(250), async {
            for _ in 0..64 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "async heartbeat stalled behind TaskRuntime file I/O".to_string())?;
        if heartbeat_started.elapsed() >= std::time::Duration::from_millis(250) {
            return Err("async heartbeat did not remain responsive".to_string());
        }
        release_tx
            .send(())
            .map_err(|error| format!("failed to release blocking operation: {error}"))?;
        operation
            .await
            .map_err(|error| format!("TaskRuntime operation failed to join: {error}"))?
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn accepted_blocking_operation_finishes_after_caller_drop() -> Result<(), String> {
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let operation = TaskRuntimeOperation::new(store.clone());
        let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completed_in_operation = completed.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let caller = tokio::spawn(async move {
            operation
                .run_owned("caller drop contract", move || {
                    let _ignored = entered_tx.send(());
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
                    completed_in_operation.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
                .await
        });
        entered_rx
            .await
            .map_err(|_| "blocking operation never started".to_string())?;
        caller.abort();
        let caller_result = caller.await;
        if !caller_result.is_err_and(|error| error.is_cancelled()) {
            return Err("blocking caller was not cancelled".to_string());
        }
        let shutdown_store = store.clone();
        let shutdown = tokio::spawn(async move { shutdown_store.shutdown_operations().await });
        tokio::task::yield_now().await;
        if shutdown.is_finished() {
            return Err("operation shutdown ignored the accepted blocking task".to_string());
        }
        release_tx
            .send(())
            .map_err(|error| format!("failed to release detached operation: {error}"))?;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !completed.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "accepted blocking operation stopped with its caller".to_string())?;
        shutdown
            .await
            .map_err(|error| format!("operation shutdown failed to join: {error}"))??;
        if store.active_operation_count() != 0 {
            return Err("operation supervisor did not return to idle".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn sealed_operation_admission_cannot_revive_after_join() -> Result<(), String> {
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let operation = TaskRuntimeOperation::new(store.clone());
        let parked_operation = operation.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let parked = tokio::spawn(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.await;
            parked_operation.reserve_settlement("parked settlement after seal")
        });
        entered_rx
            .await
            .map_err(|_| "parked settlement never reached its admission barrier".to_string())?;
        store.shutdown_operations().await?;
        release_tx
            .send(())
            .map_err(|_| "failed to release parked settlement".to_string())?;
        let result = parked
            .await
            .map_err(|error| format!("parked settlement task failed to join: {error}"))?;
        if !result.is_err_and(|error| error.to_string().contains("admission is closed")) {
            return Err("sealed TaskRuntime admission accepted a post-join settlement".to_string());
        }
        if store.active_operation_count() != 0 {
            return Err("post-join settlement revived TaskRuntime operation activity".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn final_factory_managers_share_one_physical_slot_across_workspace_shell_cell_and_code()
    -> Result<(), String> {
        use echo_agent::tools::cell::{
            CommandCellDelta, CommandCellLaunchReceipt, CommandCellPhase,
        };
        use echo_agent::tools::{ToolContext, ToolParameters};
        let fixture = tempfile::tempdir().map_err(|error| error.to_string())?;
        let cwd_a = fixture.path().join("workspace-a");
        let cwd_b = fixture.path().join("workspace-b");
        for path in [&cwd_a, &cwd_b] {
            std::fs::create_dir(path).map_err(|error| error.to_string())?;
        }
        let store_a = Arc::new(
            TaskRuntimeStore::open_for_workspace(
                fixture.path().join("tasks-a"),
                "mixed-workspace-a",
            )
            .map_err(|error| error.to_string())?,
        );
        let store_b = Arc::new(
            TaskRuntimeStore::open_for_workspace(
                fixture.path().join("tasks-b"),
                "mixed-workspace-b",
            )
            .map_err(|error| error.to_string())?,
        );
        let _lifetime_a = store_a.test_resource_scope();
        let _lifetime_b = store_b.test_resource_scope();
        let scope_a = crate::workspace::WorkspaceExecutionScope::workspace(
            &crate::workspace::WorkspaceId::from_raw("mixed-workspace-a".to_string()),
            &cwd_a,
        );
        let scope_b = crate::workspace::WorkspaceExecutionScope::workspace(
            &crate::workspace::WorkspaceId::from_raw("mixed-workspace-b".to_string()),
            &cwd_b,
        );
        let io = crate::product_data_io::ProductDataIoService::new();
        let occupancy_root = fixture.path().join("atomic-occupancy");
        std::fs::create_dir(&occupancy_root).map_err(|error| error.to_string())?;
        let mut manager = echo_agent::sandbox::SandboxManager::with_configs(
            echo_agent::sandbox::LocalConfig {
                allowed_write_paths: vec![occupancy_root.clone()],
                ..Default::default()
            },
            None,
            None,
            echo_agent::sandbox::SandboxPolicy::local_os(),
        );
        manager.set_allow_fallback(false);
        let sandbox: Arc<dyn echo_agent::sandbox::SandboxExecutor> = Arc::new(manager);
        // 必须实际具备原 run_code 隔离；缺失时失败，不用假 capability 或降级执行代签。
        if !sandbox
            .is_available_at(echo_agent::sandbox::IsolationLevel::OsSandbox)
            .await
        {
            return Err(
                "mixed workspace fixture requires the actual OS-isolated local backend".to_string(),
            );
        }
        let cells = super::super::command_cells::CommandCellRuntimeService::new(
            sandbox.clone(),
            Arc::new(
                crate::chat_event_log::ChatEventLog::open(
                    fixture.path().join("chat-events"),
                    Default::default(),
                )
                .map_err(|error| error.to_string())?,
            ),
            io.clone(),
        )?;
        let created_a = crate::infra::create_agent_with_diagnostics(
            &crate::infra::AgentCreateParams {
                working_dir: Some(cwd_a.clone()),
                workspace_data_root: Some(fixture.path().join("product-a")),
                execution_scope: Some(scope_a),
                task_runtime_store: Some(store_a),
                command_cell_runtime: Some(cells.clone()),
                product_data_io: Some(io.clone()),
                sandbox_executor: Some(sandbox.clone()),
                ..Default::default()
            },
            &crate::config::EkoConfig::default(),
        )
        .await?;
        let created_b = crate::infra::create_agent_with_diagnostics(
            &crate::infra::AgentCreateParams {
                working_dir: Some(cwd_b.clone()),
                workspace_data_root: Some(fixture.path().join("product-b")),
                execution_scope: Some(scope_b.clone()),
                task_runtime_store: Some(store_b.clone()),
                command_cell_runtime: Some(cells.clone()),
                product_data_io: Some(io.clone()),
                sandbox_executor: Some(sandbox.clone()),
                ..Default::default()
            },
            &crate::config::EkoConfig::default(),
        )
        .await?;
        let registry_b =
            cells.scoped_for_agent(scope_b.clone(), Some(store_b.clone()), sandbox);
        let manager_a = created_a.agent.tool_manager().clone();
        let manager_b = created_b.agent.tool_manager().clone();
        let cancel = Arc::new(CancellationToken::new());
        let make_context = |cwd: &std::path::Path, id: &str| {
            // 与普通 Chat 的原调用合同一致：本次根用户消息同时绑定 turn 与 message，
            // 由 ShellTool 传入原 cell owner，不能在产品层免除根消息身份校验。
            let root_message_id = format!("mixed-{id}-root-message");
            ToolContext {
                working_dir: Some(cwd.to_path_buf()),
                conversation_id: Some(format!("mixed-{id}")),
                turn_id: Some(root_message_id.clone()),
                message_id: Some(root_message_id),
                execution_id: Some(format!("mixed-{id}-execution")),
                call_id: Some(format!("mixed-{id}-call")),
                cancel: Some(cancel.clone()),
                ..Default::default()
            }
        };
        let quote_path =
            |path: &std::path::Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
        let occupancy_path = quote_path(&occupancy_root.join("occupied"));
        let overlap_path = quote_path(&occupancy_root.join("overlap"));
        let payload = |id: &str| {
            format!(
                "occupancy={occupancy_path}; overlap={overlap_path}; if ! mkdir \"$occupancy\"; then printf overlap > \"$overlap\"; exit 91; fi; trap 'rmdir live-{id}; rmdir \"$occupancy\"' EXIT; mkdir live-{id} || exit 92; echo $$ > pid-{id}; printf started > started-{id}; while [ ! -e release-{id} ]; do sleep 0.01; done; printf mixed-{id}-effect"
            )
        };
        let foreground_context = make_context(&cwd_a, "foreground");
        let foreground_parameters: ToolParameters = serde_json::from_value(serde_json::json!({
            "command": payload("foreground"), "timeout": 5,
        }))
        .map_err(|error| error.to_string())?;
        // 本用例不请求模型；直接经过 factory 最终 ToolManager 与原工具/物理后端。
        // 不注入 provider、不手动占槽或释放许可，不替换命令 executor。
        let foreground = tokio::spawn(async move {
            manager_a
                .execute_tool_with_context("shell", foreground_parameters, &foreground_context)
                .await
                .map_err(|error| error.to_string())
        });
        let first_started = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !cwd_a.join("started-foreground").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        struct SilentSink;
        impl crate::chat_driver::ChatSink for SilentSink {
            fn on_event(&self, _: crate::chat_driver::ChatDriverEvent) -> bool {
                true
            }
        }
        use echo_agent::memory::{
            ConversationStore, EnsureConversationProjectionRequest, NewConversation,
            SqliteConversationStore,
        };
        let database = store_b
            .sqlite_database()
            .ok_or("mixed workspace database missing")?;
        let conversations =
            SqliteConversationStore::from_database(database).map_err(|e| e.to_string())?;
        let authority = conversations
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: NewConversation {
                    conversation_id: "mixed-background".into(),
                    user_id: "fixture".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await
            .map_err(|e| e.to_string())?
            .authority;
        let mut background_context = make_context(&cwd_b, "background");
        let identity = echo_agent::agent::EventIdentity::for_chat(
            Some("mixed-background".into()),
            "mixed-background-root-message",
            "mixed-background-root-message",
            None,
        )
        .and_then(|identity| identity.with_execution_id("mixed-background-execution"))
        .map_err(|e| e.to_string())?;
        let owner = crate::chat_resources::ChatToolExecutionScope::capture_root(
            Arc::new(crate::chat_resources::ChatResources {
                notification_source: None,
                execution_scope: scope_b,
                workspace_io_receipt: None,
                store: Some(store_b),
                pool: None,
                sink: Arc::new(SilentSink),
                webhook_emitter: None,
                conv_id: Some("mixed-background".into()),
                root_message_id: "mixed-background-root-message".into(),
                attachments: Vec::new(),
                cancel: (*cancel).clone(),
                review_integration: None,
                memory_generation: None,
                human_loop_provider: None,
            }),
            identity,
        )?;
        owner
            .pin_conversation_authority(&authority)
            .map_err(|e| e.to_string())?;
        background_context.tool_execution_scope = Some(owner);
        let background_parameters: ToolParameters = serde_json::from_value(serde_json::json!({
            "command": payload("background"), "background": true, "timeout": 5,
        }))
        .map_err(|error| error.to_string())?;
        let arguments = serde_json::to_value(&background_parameters).map_err(|e| e.to_string())?;
        background_context.canonical_invocation =
            Some(Arc::new(echo_agent::agent::ToolInvocation {
                requested_name: "shell".into(),
                requested_args: arguments.clone(),
                name: "shell".into(),
                args: arguments,
                rewrites: Vec::new(),
            }));
        // 同一原 5 秒观察绝对期限只捕获一次；后续输出增量不会重启预算。
        let cell_observation_deadline = tokio::time::Instant::now()
            .checked_add(std::time::Duration::from_secs(5))
            .ok_or("mixed cell observation deadline overflow")?;
        // 观察真实 Agent 启动的 Cell 必须重新进入原调用范围。只知道工作区或 cell_id 不能读取。
        let observed_context = background_context.clone();
        async fn wait_as_owner(
            registry: &dyn echo_agent::tools::cell::CommandCellRegistry,
            context: &ToolContext,
            id: &str,
            cursor: u64,
            yield_ms: u64,
        ) -> Result<CommandCellDelta, String> {
            let scope = context.tool_execution_scope.as_ref().ok_or("missing original scope")?;
            let receipt = scope
                .scope(context, Box::pin(async {
                    let delta = registry.wait(id, cursor, yield_ms).await
                        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                    let raw = serde_json::to_string(&delta)
                        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                    Ok(echo_agent::tools::ToolResult::success(raw))
                }))
                .await
                .map_err(|error| error.to_string())?;
            serde_json::from_str(&receipt.output).map_err(|error| error.to_string())
        }
        let background_manager = manager_b.clone();
        let mut background = tokio::spawn(async move {
            background_manager
                .execute_tool_with_context("shell", background_parameters, &background_context)
                .await
                .map_err(|error| error.to_string())
        });
        let code_context = make_context(&cwd_b, "code");
        let code_parameters: ToolParameters = serde_json::from_value(serde_json::json!({
            "language": "bash", "code": payload("code"), "timeout": 5,
        }))
        .map_err(|error| error.to_string())?;
        let code = tokio::spawn(async move {
            manager_b
                .execute_tool_with_context("run_code", code_parameters, &code_context)
                .await
                .map_err(|error| error.to_string())
        });
        let background_early =
            tokio::time::timeout(std::time::Duration::from_secs(1), &mut background).await;
        let launch_returned_before_foreground_release = background_early.is_ok();
        let background_result = background_early.ok();
        let parse_early_receipt = || -> Result<CommandCellLaunchReceipt, String> {
            let result = background_result
                .as_ref()
                .ok_or("background launch did not return while foreground held capacity")?
                .as_ref()
                .map_err(|error| error.to_string())?
                .as_ref()
                .map_err(Clone::clone)?;
            if !result.success {
                return Err(format!(
                    "background launch returned failure, not a receipt: {result:?}"
                ));
            }
            serde_json::from_value(
                result
                    .data
                    .clone()
                    .ok_or("background launch has no original receipt")?,
            )
            .map_err(|error| error.to_string())
        };
        let early_receipt = parse_early_receipt();
        let receipt_before_foreground_release = early_receipt.is_ok();
        let queued_before_release: Result<CommandCellDelta, String> = async {
            let receipt = early_receipt.as_ref().map_err(Clone::clone)?;
            assert!(matches!(
                registry_b.wait(&receipt.cell_id, 0, 0).await,
                Err(echo_agent::tools::cell::CommandCellError::NotFound { .. })
            ));
            wait_as_owner(registry_b.as_ref(), &observed_context, &receipt.cell_id, 0, 0).await
        }
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let initial_second_started =
            cwd_b.join("started-background").exists() || cwd_b.join("started-code").exists();
        let available_while_foreground_live = PROCESS_EXECUTION_GOVERNOR.shell.available_permits();
        let operations = [
            (&cwd_a, "foreground"),
            (&cwd_b, "background"),
            (&cwd_b, "code"),
        ];
        let observation = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                // live/started 只用于释放夹具门闩；峰值判据由负载自己的原子占用与永久冲突记录提供。
                // 冲突直接记录并失败，绝不另排队以掩盖产品没有限制真实并发的问题。
                for (cwd, id) in operations {
                    if cwd.join(format!("started-{id}")).exists() {
                        std::fs::write(cwd.join(format!("release-{id}")), "release")
                            .map_err(|error| error.to_string())?;
                    }
                }
                if operations
                    .iter()
                    .all(|(cwd, id)| cwd.join(format!("started-{id}")).exists())
                {
                    return Ok::<(), String>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        // 无论目标观察是否失败，先打开全部自有门闩并取消失败样本，再收集原任务和 cell owner。
        let mut release_errors = Vec::new();
        for (cwd, id) in operations {
            if let Err(error) = std::fs::write(cwd.join(format!("release-{id}")), "release") {
                release_errors.push(error.to_string());
            }
        }
        if observation.is_err()
            || observation.as_ref().is_ok_and(|result| result.is_err())
            || !release_errors.is_empty()
        {
            cancel.cancel();
        }
        let foreground_result = foreground.await.map_err(|error| error.to_string());
        let code_result = code.await.map_err(|error| error.to_string());
        let background_result = match background_result {
            Some(result) => result.map_err(|error| error.to_string()),
            None => background.await.map_err(|error| error.to_string()),
        };
        let terminal: Result<(CommandCellDelta, String), String> = async {
            let result = background_result
                .as_ref()
                .map_err(Clone::clone)?
                .as_ref()
                .map_err(Clone::clone)?;
            let receipt: CommandCellLaunchReceipt = serde_json::from_value(
                result
                    .data
                    .clone()
                    .ok_or_else(|| format!("no original receipt: {result:?}"))?,
            )
            .map_err(|error| error.to_string())?;
            tokio::time::timeout_at(cell_observation_deadline, async {
                let mut cursor = 0;
                let mut output = String::new();
                loop {
                    let remaining = cell_observation_deadline
                        .saturating_duration_since(tokio::time::Instant::now());
                    let yield_ms = u64::try_from(remaining.as_millis())
                        .unwrap_or(u64::MAX)
                        .min(5000);
                    let delta = wait_as_owner(
                        registry_b.as_ref(), &observed_context, &receipt.cell_id, cursor, yield_ms,
                    ).await?;
                    output.push_str(&delta.new_output);
                    cursor = delta.next_cursor;
                    if delta.is_drained() {
                        return Ok((delta, output));
                    }
                }
            })
            .await
            .map_err(|_| "original background cell has no terminal receipt".to_string())?
        }
        .await;
        let shutdown = cells.shutdown().await;
        drop(created_a);
        drop(created_b);
        drop(registry_b);
        drop(cells);
        let io_shutdown = io.join_shutdown().await;
        let available_after = PROCESS_EXECUTION_GOVERNOR.shell.available_permits();
        eprintln!(
            "mixed factory workspace: first_started={first_started}; launch_returned_before_release={launch_returned_before_foreground_release}; receipt_before_release={receipt_before_foreground_release}; early_receipt={early_receipt:?}; initial_second_started={initial_second_started}; queued={queued_before_release:?}; overlap={}; available_held={available_while_foreground_live}; available_after={available_after}; foreground={foreground_result:?}; code={code_result:?}; terminal={terminal:?}",
            occupancy_root.join("overlap").exists()
        );
        shutdown?;
        io_shutdown?;
        observation.map_err(|_| {
            "mixed payloads did not all start before the original command deadlines".to_string()
        })??;
        if !release_errors.is_empty() {
            return Err(release_errors.join("; "));
        }
        let foreground_result = foreground_result??;
        let code_result = code_result??;
        let (terminal, background_output) = terminal?;
        let queued_before_release = queued_before_release?;
        assert!(first_started && receipt_before_foreground_release);
        assert!(!initial_second_started);
        assert_eq!(available_while_foreground_live, 0);
        assert_eq!(
            queued_before_release.snapshot.phase,
            CommandCellPhase::Queued
        );
        assert!(
            !occupancy_root.join("overlap").exists(),
            "real gated payloads overlapped"
        );
        assert!(
            !occupancy_root.join("occupied").exists(),
            "original payload did not release its atomic occupancy"
        );
        assert_eq!(available_after, 1);
        assert!(
            foreground_result.success
                && foreground_result.output.contains("mixed-foreground-effect")
        );
        assert!(code_result.success && code_result.output.contains("mixed-code-effect"));
        assert_eq!(terminal.snapshot.exit_code, Some(0));
        assert!(background_output.contains("mixed-background-effect"));
        Ok(())
    }

    #[tokio::test]
    async fn unattended_owned_turn_preserves_real_native_execution_header() -> anyhow::Result<()> {
        use echo_agent::agent::{AgentEvent, EventEnvelope, ExecutionStatusKind};
        let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".echo-semantic/local/cron-publication-tests");
        std::fs::create_dir_all(&directory)?;
        let root = tempfile::tempdir_in(directory)?;
        let (store, agent, _log, runtime) = publication_run_fixture(root.path()).await?;
        let _scope = store.test_resource_scope();
        let result = launch_unattended_run(
            store.clone(),
            agent,
            "cron",
            "definition-fixture",
            "occurrence-fixture",
            "原 producer 身份核对",
            CancellationToken::new(),
        )
        .await;
        runtime.shutdown().await.map_err(anyhow::Error::msg)?;
        drop(runtime);
        let run_id = result?;
        let native = store
            .list_events(&run_id, 0)?
            .into_iter()
            .filter(|event| {
                event
                    .payload
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    == Some("native_agent_event")
            })
            .map(|event| {
                let raw = event
                    .payload
                    .get("agent_envelope")
                    .ok_or_else(|| anyhow::anyhow!("original native envelope missing"))?;
                Ok(serde_json::from_value::<EventEnvelope>(raw.clone())?)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let source = native
            .iter()
            .find_map(|event| match &event.payload {
                AgentEvent::ExecutionStatus(status)
                    if status.status == ExecutionStatusKind::Started =>
                {
                    Some(status.execution_id.clone())
                }
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("original typed Started missing"))?;
        anyhow::ensure!(!source.is_empty(), "real source execution empty");
        anyhow::ensure!(
            !native.is_empty(),
            "original producer did not persist native events"
        );
        for event in &native {
            anyhow::ensure!(
                event.execution_id.as_ref().map(|id| id.as_str()) == Some(source.as_str()),
                "original canonical header lost typed source execution"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn unattended_owned_turn_publishes_strict_cold_history_without_raw_fallback()
    -> anyhow::Result<()> {
        use echo_agent::llm::types::Role;
        let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".echo-semantic/local/cron-publication-tests");
        std::fs::create_dir_all(&directory)?;
        let root = tempfile::tempdir_in(directory)?;
        let (store, agent, log, runtime) = publication_run_fixture(root.path()).await?;
        let _scope = store.test_resource_scope();
        let result = launch_unattended_run(
            store.clone(),
            agent.clone(),
            "cron",
            "definition-fixture",
            "occurrence-fixture",
            "原 producer 冷历史核对",
            CancellationToken::new(),
        )
        .await;
        runtime.shutdown().await.map_err(anyhow::Error::msg)?;
        drop(runtime);
        let run_id = result?;
        let run = store
            .get_run(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("original run missing"))?;
        let inner = agent.inner().clone();
        let messages = inner.read().await.get_messages().await;
        let message = messages
            .iter()
            .rev()
            .find(|message| {
                message.role == Role::Assistant
                    && message.content.as_text().as_deref() == Some("受控 publication 原公开回答🧭")
            })
            .ok_or_else(|| anyhow::anyhow!("original canonical assistant message missing"))?;
        anyhow::ensure!(
            message.execution_status.is_some(),
            "synthetic Model did not produce native canonical status"
        );
        let events =
            log.native_history_publications(&run.workspace_id, &run.conversation_id, message)?;
        let view = crate::conversation_projection::project_native_history_publication(
            message,
            &run.workspace_id,
            &run.conversation_id,
            &events,
        )
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("native view missing"))?;
        anyhow::ensure!(
            view.final_answer_confirmed
                && view.content.as_deref() == Some("受控 publication 原公开回答🧭"),
            "original unattended producer did not publish cold history"
        );
        let empty = crate::conversation_projection::project_native_history_publication(
            message,
            &run.workspace_id,
            &run.conversation_id,
            &[],
        )
        .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            empty.is_some_and(|view| !view.final_answer_confirmed && view.content.is_none()),
            "missing publication gained raw fallback"
        );
        let missing_settled = events
            .iter()
            .filter(|event| {
                !matches!(&event.payload,
            crate::chat_driver::ChatDriverEvent::Agent(native)
                if matches!(&native.payload, AgentEvent::ExecutionStatus(status)
                    if status.status == echo_agent::agent::ExecutionStatusKind::Settled))
            })
            .cloned()
            .collect::<Vec<_>>();
        let incomplete = crate::conversation_projection::project_native_history_publication(
            message,
            &run.workspace_id,
            &run.conversation_id,
            &missing_settled,
        )
        .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            incomplete.is_some_and(|view| !view.final_answer_confirmed),
            "missing real Settled was manufactured"
        );
        // 纯 consumer 故障夹具：不得把另一原 owner 或后继产品失败当本次成功。
        let mut foreign = events.clone();
        for event in &mut foreign {
            if let crate::chat_driver::ChatDriverEvent::Agent(native) = &mut event.payload {
                let identity = echo_agent::agent::EventIdentity::for_chat(
                    Some(run.conversation_id.clone()),
                    native.turn_id.as_str(),
                    native
                        .message_id
                        .as_ref()
                        .map(|id| id.as_str())
                        .unwrap_or(native.turn_id.as_str()),
                    Some(run.run_id.clone()),
                )?
                .with_execution_id("foreign-synthetic-owner")?;
                let mut payload = native.payload.clone();
                if let AgentEvent::ExecutionStatus(status) = &mut payload {
                    status.execution_id = "foreign-synthetic-owner".to_string();
                }
                **native = echo_agent::agent::EventEnvelope::new(
                    &identity,
                    native.sequence,
                    native.parent_event_id.clone(),
                    payload,
                )?;
            }
        }
        let wrong_owner = crate::conversation_projection::project_native_history_publication(
            message,
            &run.workspace_id,
            &run.conversation_id,
            &foreign,
        )
        .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            wrong_owner.is_some_and(|view| !view.final_answer_confirmed),
            "foreign publication owner gained success"
        );
        let mut product_failed = events.clone();
        for event in &mut product_failed {
            if let crate::chat_driver::ChatDriverEvent::TurnStatus { status } = &mut event.payload {
                *status = "failed".to_string();
            }
        }
        let failed = crate::conversation_projection::project_native_history_publication(
            message,
            &run.workspace_id,
            &run.conversation_id,
            &product_failed,
        )
        .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            failed.is_some_and(|view| !view.final_answer_confirmed),
            "product failure was hidden by native Settled"
        );
        let database = log.sqlite_database()?;
        let path = database.path().to_path_buf();
        let generation = database.product_data_generation().to_owned();
        drop(database);
        let original_log = Arc::downgrade(&log);
        drop(inner);
        drop(agent);
        drop(_scope);
        drop(store);
        drop(log);
        anyhow::ensure!(
            original_log.upgrade().is_none(),
            "original log is still live"
        );
        let database = echo_agent::sqlite::SqliteDatabase::open_existing_workspace_core(
            path,
            generation,
            &run.workspace_id,
        )?
        .ok_or_else(|| anyhow::anyhow!("original publication database missing"))?;
        let cold = crate::chat_event_log::ChatEventLog::from_database(database)?;
        let cold_events =
            cold.native_history_publications(&run.workspace_id, &run.conversation_id, message)?;
        let cold_view = crate::conversation_projection::project_native_history_publication(
            message,
            &run.workspace_id,
            &run.conversation_id,
            &cold_events,
        )
        .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            cold_view.is_some_and(|view| view.final_answer_confirmed),
            "cold original publication not recoverable"
        );
        Ok(())
    }

    #[tokio::test]
    async fn accepted_native_batch_drains_after_task_operation_admission_closes()
    -> anyhow::Result<()> {
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "accepted-native-batch",
            Some("test"),
        )?;
        check_owned_native_batch(database, false).await
    }

    #[tokio::test]
    async fn format11_primary_fragments_do_not_duplicate_task_native_notes() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let transcript = crate::state::transcript::TranscriptStore::open(
            &root.path().join("state.sqlite"),
            "accepted-native-batch",
            "test",
        )?;
        check_owned_native_batch(transcript.database().clone(), true).await
    }

    async fn check_owned_native_batch(
        database: echo_agent::sqlite::SqliteDatabase,
        format11: bool,
    ) -> anyhow::Result<()> {
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "test",
        )?);
        store.create_run(
            "run",
            "test",
            "conversation",
            "turn",
            DomainProfile::General,
            "goal",
            "task",
            AttendedMode::Attended,
        )?;
        let log = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
            database,
        )?);
        store.transition_run("run", TaskRunStatus::Running)?;
        store.configure_run_continuation("run", true, false, None, None)?;
        let claim =
            store.claim_run_turn("run", "turn", RunTurnOrigin::User, TurnVisibility::Visible)?;
        anyhow::ensure!(
            matches!(claim, super::super::store::RunTurnClaimOutcome::Started(ref started) if started.turn_id == "turn"),
            "original native batch RunTurn was not claimed: {claim:?}"
        );
        let identity = echo_agent::agent::EventIdentity::new("accepted-original-stream", "turn")?
            .with_conversation_id("conversation")?
            .with_run_id("run")?
            .with_message_id("turn")?;
        let identity = if format11 {
            identity.with_execution_id("turn")?
        } else {
            identity
        };
        let source = store.bind_native_primary_source("run", &identity)?;
        let session = RunTurnPersistence::bind_session(
            TaskRuntimeOperation::new(store.clone()),
            log.clone(),
            "test".into(),
            "conversation".into(),
            "turn".into(),
            (
                source,
                vec![echo_agent::tools::InvocationResourceGuard::new(
                    store.clone(),
                )],
                CancellationToken::new(),
            ),
        );
        let envelope = echo_agent::agent::EventEnvelope::new(
            &identity,
            1,
            None,
            AgentEvent::AssistantMessage {
                block: echo_agent::agent::AssistantMessageBlock {
                    provider_source: None,
                    block_id: "original-block".into(),
                    request_id: "original-request".into(),
                    sequence: 1,
                    phase: echo_agent::agent::AssistantPhase::Commentary,
                    delta: "original delta accepted before close".into(),
                    complete: false,
                    provider: None,
                    reasoning: None,
                },
            },
        )?;
        let id = envelope.event_id.to_string();
        let final_event = echo_agent::agent::EventEnvelope::new(
            &identity,
            2,
            None,
            AgentEvent::FinalAnswer("original final answer".into()),
        )?;
        let final_id = final_event.event_id.to_string();
        session
            .on_event(crate::chat_driver::ChatDriverEvent::Agent(Box::new(
                envelope,
            )))
            .await?;
        if format11 {
            session
                .on_event(crate::chat_driver::ChatDriverEvent::Agent(Box::new(
                    final_event,
                )))
                .await?;
        }
        store
            .begin_operation_shutdown()
            .map_err(anyhow::Error::msg)?;
        session.close().await?;
        if format11 {
            assert!(store.repository.current_native_fact("run", &id)?.is_none());
            assert!(
                store
                    .repository
                    .current_native_fact("run", &final_id)?
                    .is_some()
            );
            let replay = log.replay("test", Some("conversation"), "turn", 0)?;
            assert!(replay.events.iter().any(|event| matches!(&event.payload,
                crate::chat_driver::ChatDriverEvent::Agent(envelope)
                    if envelope.event_id.as_str() == id.as_str())));
        } else {
            assert!(
                store.repository.current_native_fact("run", &id)?.is_some(),
                "accepted original fact must drain under its reserved owner after phase one"
            );
        }
        drop(session);
        store
            .operation_supervisor()
            .join()
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }
    #[tokio::test]
    async fn long_run_root_tools_keep_original_scope_without_child_session() -> anyhow::Result<()> {
        use crate::state::workspace_transition_tests as production_scenario;
        use crate::tasks::task_runtime::work_arrangement::WorkArrangementStore;
        use crate::tool_execution::{
            ToolExecutionOwner, ToolExecutionRepository, ToolExecutionStatus,
        };
        use echo_agent::llm::types::Role;
        use echo_agent::memory::NewConversation;
        use echo_agent::testing::MockLlmClient;

        const SELECTOR: &str = "tasks::task_runtime::executor::tests::long_run_root_tools_keep_original_scope_without_child_session";
        const RUN: &str = "long-root-original-run";
        const CONVERSATION: &str = "long-root-original-conversation";
        const ROOT_MESSAGE: &str = "long-root-original-user-message";
        const RUNTIME_STATE: &str = "long-root-original-runtime-state";
        const GOAL: &str =
            "LONG_ROOT_ORIGINAL_GOAL: maintain this user's work list and report the original Run";
        const PROJECT_RULE: &str = "LONG_ROOT_ORIGINAL_PROJECT_ONLY";
        const ANSWER: &str = "The original Root tools completed their work.";

        struct ChildStartupDirectory(std::path::PathBuf);
        impl ChildStartupDirectory {
            fn enter(root: &std::path::Path) -> anyhow::Result<Self> {
                // The wrapper constructs this future in the parent but polls it
                // only in its exact isolated child. Never change a shared cwd.
                anyhow::ensure!(
                    std::env::var("ECHO_STATE_PRODUCTION_SCENARIO_CHILD")
                        .ok()
                        .as_deref()
                        == Some(SELECTOR),
                    "Root startup cwd requires the original isolated child"
                );
                let original = std::env::current_dir()?;
                std::env::set_current_dir(root)?;
                Ok(Self(original))
            }
        }
        impl Drop for ChildStartupDirectory {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }

        production_scenario::isolated_extension_scenario(SELECTOR, Box::pin(async {
            let result = async {
                let directory = production_scenario::extension_scenario_directory()?;
                let root = directory.path().canonicalize()?;
                let _startup_directory = ChildStartupDirectory::enter(&root)?;
                assert_eq!(std::env::current_dir()?, root);
                super::super::worktree::run_git(&root, &["init", "-b", "main"])?;
                std::fs::write(root.join("AGENTS.md"), PROJECT_RULE)?;
                let state = production_scenario::production_scenario_state(
                    crate::infra::AgentCreateParams {
                        context_prepared_by_invocation: false,
                        working_dir: Some(root.clone()),
                        project: Some(root.to_string_lossy().into_owned()),
                        workspace_data_root: Some(root.clone()),
                        conversation_id: Some(RUNTIME_STATE.into()),
                        ..Default::default()
                    },
                    None,
                ).await.map_err(anyhow::Error::msg)?;
                let runtime = state.workspace_access().global_chat_runtime();
                let database = runtime.sqlite_database().map_err(anyhow::Error::msg)?;
                let store = runtime.task_runtime().ok_or_else(|| anyhow::anyhow!("original TaskRuntime missing"))?;
                let workspace = runtime.execution_scope().workspace_id().to_string();
                assert_eq!(runtime.execution_scope().root(), root.as_path(),
                    "the original global scope must retain this child's actual startup directory");
                assert_eq!(runtime.workspace_io_receipt().data_root(), root.as_path());
                assert_eq!(database.path().parent(), Some(root.join(".echo").as_path()),
                    "original business database must stay in the task-owned product root");
                assert!(store.project_environment().is_none(), "this remains the original no-environment path");
                assert!(store.sqlite_database().is_some_and(|owner| owner.same_owner(&database)));
                runtime.ensure_conversation(NewConversation {
                    conversation_id: CONVERSATION.into(), user_id: "default".into(),
                    agent_type: None, title: None,
                }).await?;
                store.create_run_with_profile(RUN, &workspace, CONVERSATION, ROOT_MESSAGE,
                    DomainProfile::General, GOAL, "long_root_regression", AttendedMode::Attended,
                    super::super::TaskRunExecutionProfile::long_running())?;
                store.configure_run_continuation(RUN, true, false, None, None)?;
                store.transition_run(RUN, TaskRunStatus::Running)?;
                let model = Arc::new(MockLlmClient::new()
                    .with_model_name("long-root-captured-transport")
                    .then_tool_call("long-root-todo", "todo_update",
                        r#"{"todo_id":"root-work","content":"Original Root work","status":"completed","expected_revision":"0"}"#)
                    .then_tool_call("long-root-status", "check_run_status",
                        r#"{"run_id":"long-root-original-run"}"#)
                    .with_response(ANSWER));
                let agent = runtime.primary_agent();
                let runtime_state_before = agent.read(|agent| agent.conversation_id().map(str::to_owned)).await;
                assert_eq!(runtime_state_before.as_deref(), Some(RUNTIME_STATE));
                assert!(agent.read(|agent| agent.critic_owner().is_none()).await);
                agent.write(|agent| agent.set_llm_client(model.clone())).await;
                let original_runtime = Arc::new(runtime.clone());
                let returned = tokio::time::timeout(std::time::Duration::from_secs(30), drive_agent_run_with_resources(
                    store.clone(), agent.clone(), RUN, "root-regression", "original-admission", GOAL,
                    CancellationToken::new(), None, Some(runtime.workspace_io_receipt().invocation()),
                    Vec::new(), Some(original_runtime), None,
                )).await??;
                assert_eq!(returned, RUN);
                let observed_run = store.get_run_state(RUN)?;
                let observed_direct = store.direct_run_result(RUN)?;
                let observed_failure = store.list_events(RUN, 0)?.into_iter().rev()
                    .find(|event| event.event_type == RuntimeEventKind::RunTurnFinished)
                    .and_then(|event| event.payload.get("agent_failure").cloned());
                eprintln!("Original Root run={:?}; direct={observed_direct:?}; failure={observed_failure:?}",
                    observed_run.as_ref().map(|state|state.run.status));
                assert_eq!(model.call_count(), 3, "the actual producer must consume both tool results before answering");
                assert_eq!(production_scenario::production_scenario_unscripted_main_calls(&state)
                    .map_err(anyhow::Error::msg)?, 0, "the production fixture must not supply a fallback main answer");
                assert_eq!(production_scenario::production_scenario_critic_calls(&state)
                    .map_err(anyhow::Error::msg)?, 0, "ordinary Root work must not send an automatic critique");
                for messages in model.all_calls() {
                    let input = messages.iter().filter_map(|message| message.content.as_text())
                        .collect::<Vec<_>>().join("\n");
                    assert!(input.contains(GOAL), "actual model request lost the original user goal: {input}");
                    assert!(input.contains(PROJECT_RULE), "actual model request lost the captured project: {input}");
                }
                let last_messages = model.last_messages().ok_or_else(|| anyhow::anyhow!("actual model request missing"))?;
                assert_eq!(last_messages.iter().filter(|message| message.role == Role::Tool).count(), 2);
                let snapshot = store.get_run_state(RUN)?.ok_or_else(|| anyhow::anyhow!("original Run missing"))?;
                assert_eq!(snapshot.run.status, TaskRunStatus::Completed);
                assert_eq!(snapshot.run.workspace_id, workspace);
                assert_eq!(snapshot.run.conversation_id, CONVERSATION);
                assert_eq!(snapshot.run.root_message_id, ROOT_MESSAGE);
                assert_eq!(snapshot.run.goal, GOAL);
                let direct = store.direct_run_result(RUN)?.ok_or_else(|| anyhow::anyhow!("actual Root result missing"))?;
                assert_eq!(direct.status, RunTurnStatus::Ended);
                assert_eq!(direct.final_answer.as_deref(), Some(ANSWER));
                let turn = snapshot.continuation.as_ref().and_then(|continuation|continuation.last_turn.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("actual Root Turn missing"))?;
                assert_eq!(turn.turn_id, direct.turn_id);
                let repository = ToolExecutionRepository::from_database(database.clone())?;
                let owner = ToolExecutionOwner::Chat { message_id: direct.turn_id.clone() };
                for (call, name) in [("long-root-todo", "todo_update"), ("long-root-status", "check_run_status")] {
                    let summary = repository.checked_summary_for(&workspace, &owner, call)?
                        .ok_or_else(|| anyhow::anyhow!("actual Root tool result missing: {name}"))?;
                    assert_eq!(summary.database_id, database.database_id());
                    assert_eq!(summary.workspace_id, workspace);
                    assert_eq!(summary.conversation_id.as_deref(), Some(CONVERSATION));
                    assert_eq!(summary.run_id.as_deref(), Some(RUN));
                    assert_eq!(summary.owner, owner);
                    assert_eq!(summary.name, name);
                    assert_eq!(summary.status, ToolExecutionStatus::Succeeded);
                    let saved = repository.detail_manifest(&workspace, &summary.detail_ref)?;
                    let result = saved.result.ok_or_else(|| anyhow::anyhow!("original canonical ToolResult missing"))?;
                    assert!(result.success, "actual Root tool failed: {name}: {result:?}");
                    if name == "check_run_status" {
                        let status: serde_json::Value = serde_json::from_str(&result.output)?;
                        assert_eq!(status["run_id"], RUN);
                        assert_eq!(status["run_status"], "running");
                        assert_eq!(status["goal"], GOAL);
                    }
                }
                let todos = WorkArrangementStore::read_page(&store, RUN, None, 10)?;
                assert_eq!(todos.items.len(), 1);
                assert_eq!(todos.items[0].item.todo_id, "root-work");
                assert_eq!(todos.items[0].owner.database_id, database.database_id());
                assert_eq!(todos.items[0].owner.owner_conversation_id, CONVERSATION);
                let child_records: i64 = database.read_blocking(None, |connection| {
                    connection.query_row("SELECT count(*) FROM echo_product_task_record WHERE run_id=?1 AND record_kind IN ('agent_session','agent_invocation')",
                        [RUN], |row|row.get(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))
                })?;
                assert_eq!(child_records, 0, "a long Run Root must not create a child/session invocation");
                assert!(store.agent_invocation_page(RUN, None, 10)?.items.is_empty());
                assert!(store.sqlite_database().is_some_and(|owner| owner.same_owner(&database)));
                assert_eq!(agent.read(|agent|agent.conversation_id().map(str::to_owned)).await, runtime_state_before);
                Ok::<(), anyhow::Error>(())
            }.await;
            result.map_err(|error| error.to_string())
        })).await.map_err(anyhow::Error::msg)
    }

    #[tokio::test]
    async fn primary_tool_detail_projection_failure_is_debt_not_turn_failure() -> anyhow::Result<()>
    {
        use echo_agent::agent::EventIdentity;
        use echo_agent::tools::ToolResult;

        fn tool_result_then_settled(execution_id: &str) -> Vec<AgentEvent> {
            vec![
                scripted_execution_status(
                    execution_id,
                    echo_agent::agent::ExecutionStatusKind::Started,
                    0,
                ),
                AgentEvent::ToolResult {
                    call_id: "detail-observation-failure".to_string(),
                    name: "read_file".to_string(),
                    result: ToolResult::success("original tool result"),
                },
                // 原生 Settled 需要已确认的最终正文（AgentOutputProjection::finish）；
                // 缺这一条会被规范校验判为 "settled execution omitted its confirmed final payload"。
                AgentEvent::FinalAnswer("original final answer".to_string()),
                scripted_execution_status(
                    execution_id,
                    echo_agent::agent::ExecutionStatusKind::Settled,
                    1,
                ),
            ]
        }

        let directory = tempfile::tempdir()?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace(
            directory.path(),
            "projection-debt-workspace",
        )?);
        let _resources = store.test_resource_scope();
        let run_id = seed_direct_run(&store).map_err(anyhow::Error::msg)?;
        let run = store
            .get_run(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("projection-debt run missing"))?;
        let turn = "projection-debt-turn";
        store.configure_run_continuation(&run_id, true, false, None, None)?;
        assert!(
            matches!(
                store.claim_run_turn(
                    &run_id,
                    turn,
                    RunTurnOrigin::User,
                    TurnVisibility::Visible
                )?,
                super::super::store::RunTurnClaimOutcome::Started(_)
            ),
            "projection-debt fixture must enter its real RunTurn"
        );
        let execution = "projection-debt-execution";
        // message_id 必须与 owned journal 的 root_turn_id 相同（append 校验）；
        // run id 与 execution id 保持在原身份上。
        let identity = EventIdentity::for_chat(
            Some(run.conversation_id.clone()),
            turn,
            turn,
            Some(run_id.clone()),
        )?
        .with_execution_id(execution)?;
        let database = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("projection-debt original SQL owner missing"))?;
        let chat_events = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
            database,
        )?);
        // 不可用的 tool detail repository：每次投影读都会 Err，真实工具结果未写。
        let blocked = directory.path().join("blocked-tool-details");
        std::fs::write(
            &blocked,
            b"file where a tool-detail repository directory is needed",
        )?;
        let unavailable = Arc::new(
            crate::tool_execution::ToolExecutionRepository::without_initialization(blocked.clone()),
        );
        assert!(unavailable.database_id().is_err());
        let projection_owner = crate::tool_execution_projection::ToolProjectionOwner::retained(
            unavailable,
            Some(store.clone()),
            chat_events.clone(),
            (),
        );
        let blocking = TaskRuntimeOperation::new(store.clone());
        let native_source = store.bind_native_primary_source(&run.run_id, &identity)?;
        let sink = EkoAgentTurnSink::for_run_scoped(
            &run,
            turn,
            blocking.clone(),
            HashSet::new(),
            None,
            (
                None,
                Some(projection_owner),
                CancellationToken::new(),
                Vec::new(),
            ),
            (native_source, identity.clone()),
        );
        let request = TurnRequest::new(identity, "projection debt fixture").mode(TurnMode::Execute);
        let receipt = AgentTurnDriver
            .drive(
                &ScriptedTurnAgent::new(tool_result_then_settled, execution),
                request,
                &sink,
            )
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(
            matches!(&receipt.outcome, TurnOutcome::Completed),
            "a tool-detail observation read failure must not change the original turn outcome: {receipt:?}"
        );
        // 已确认的最终正文仍由原 Settled 保留（不是观察失败改写的完成原因）。
        assert_eq!(
            receipt.final_answer.as_deref(),
            Some("original final answer"),
            "confirmed final payload missing from the completed receipt"
        );
        // 原 ToolResult 事件在投影读失败前已发布到原 chat journal。
        let replay = chat_events.replay(&run.workspace_id, Some(&run.conversation_id), turn, 0)?;
        assert!(
            replay.events.iter().any(|envelope| matches!(
                &envelope.payload,
                crate::chat_driver::ChatDriverEvent::Agent(event)
                    if matches!(
                        &event.payload,
                        AgentEvent::ToolResult { call_id, .. }
                            if call_id == "detail-observation-failure"
                    )
            )),
            "original tool result event was not published before the observation failure"
        );
        // 投影读失败单列为生命周期债务，不静默消失。
        let supervisor = store.operation_supervisor();
        let failures = {
            let state = supervisor
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.orphan_failures.clone()
        };
        assert!(
            failures
                .iter()
                .any(|failure| failure.contains("observe original primary run tool detail")),
            "tool-detail observation failure must be recorded as lifecycle debt: {failures:?}"
        );
        if let Some(publication) = sink.run_turn.as_ref() {
            publication.close().await?;
        }
        Ok(())
    }
}
