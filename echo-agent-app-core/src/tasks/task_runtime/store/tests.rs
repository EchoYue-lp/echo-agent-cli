// 原Run/输入/取消/恢复/CAS/配额合同的SQL无图载体。原完整图与文件后端测试已保全。
#[cfg(test)]
mod tests {
    use super::*;
    fn fresh() -> Result<TaskRuntimeStore, StoreError> {
        TaskRuntimeStore::new_in_memory()
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))
    }

    struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl RunDriverExecutionReceipt for DropFlag {
        fn release(self: Box<Self>) -> futures::future::BoxFuture<'static, ()> {
            Box::pin(async move {
                drop(self);
            })
        }
    }

    struct ReleaseOrder(
        std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
        &'static str,
    );

    impl RunDriverExecutionReceipt for ReleaseOrder {
        fn release(self: Box<Self>) -> futures::future::BoxFuture<'static, ()> {
            Box::pin(async move {
                if let Ok(mut order) = self.0.lock() {
                    order.push(self.1);
                }
            })
        }
    }

    fn durable_input_resume_fixture(
        store: &TaskRuntimeStore,
    ) -> Result<TaskRunResumeIdentity, StoreError> {
        // 恢复正控须经过真实创建入口冻结原深度策略，不能用历史查询夹具绕过资格绑定。
        store.create_run_for_active_workspace_with_profile(
            "resume-source",
            "same-conversation",
            "message",
            DomainProfile::General,
            "准确恢复原输入",
            "agent_task_plan",
            AttendedMode::Attended,
            TaskRunExecutionProfile::conversation_turn(),
        )?;
        store.configure_run_continuation("resume-source", true, false, None, None)?;
        store.transition_run("resume-source", TaskRunStatus::Running)?;
        store.request_pause("resume-source")?;
        Ok(TaskRunResumeIdentity::capture(
            &store
                .get_run_state("resume-source")?
                .ok_or_else(|| StoreError::RunNotFound("resume-source".into()))?,
        ))
    }

    fn durable_input_source(
        store: &TaskRuntimeStore,
        input_id: &str,
        revision: u64,
        text: &str,
        channel: bool,
    ) -> Result<RunInputSnapshot, Box<dyn std::error::Error>> {
        use crate::conversation_input::{
            ChannelExecutionIntent, ChannelInputBinding, ConversationInputAddress,
            ConversationInputIdentity, ConversationInputPayload, ConversationInputSource,
            FrozenChannelContext,
        };
        let address = ConversationInputAddress {
            workspace_id: store.active_workspace_id().to_string(),
            conversation_id: "same-conversation".to_string(),
        };
        let payload = if channel {
            ConversationInputPayload::new_for_channel(
                &address,
                text.to_string(),
                Vec::new(),
                None,
                ChannelInputBinding {
                    version: 1,
                    channel_id: "weixin".to_string(),
                    account_id: "original-account".to_string(),
                    credential_generation: "original-generation".to_string(),
                    peer_id: "original-peer".to_string(),
                    provider_message_id: input_id.to_string(),
                    workspace_generation: "workspace-generation".to_string(),
                    context: FrozenChannelContext::Absent,
                    execution: ChannelExecutionIntent::Chat,
                },
            )?
        } else {
            ConversationInputPayload::new(text.to_string(), Vec::new())?
        };
        let identity = ConversationInputIdentity {
            address,
            input_id: input_id.to_string(),
            revision,
            payload_sha256: payload.payload_sha256.clone(),
        };
        Ok(RunInputSnapshot {
            source: if channel {
                ConversationInputSource::Channel
            } else {
                ConversationInputSource::Gui
            },
            identity,
            payload,
        })
    }

    fn seed_task_query_run(
        store: &TaskRuntimeStore,
        id: &str,
        profile: TaskRunExecutionProfile,
    ) -> Result<(), StoreError> {
        let timestamp = chrono::DateTime::parse_from_rfc3339("2026-10-25T01:00:00Z")
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))?
            .with_timezone(&Utc);
        store.commit_runtime_event(RuntimeJournalEvent::new(id, None, RuntimeEventKind::RunCreated,
            serde_json::json!({ "goal": format!("目标 {id} 中文 🧭"), "workspace_id": store.active_workspace_id(),
                "conversation_id": "same-conversation", "root_message_id": "message", "domain_profile": "general",
                "route": "diagnostic-route-is-not-provenance", "attended_mode": "attended",
                "created_at": timestamp, "execution_profile": profile }), timestamp))?;
        Ok(())
    }

    fn create_paused_run(store: &TaskRuntimeStore, run_id: &str) -> Result<TaskRun, StoreError> {
        store.create_run(
            run_id,
            &store.active_workspace_id(),
            "conversation",
            "message",
            DomainProfile::General,
            "original goal",
            "",
            AttendedMode::Attended,
        )?;
        store.transition_run(run_id, TaskRunStatus::Running)?;
        store.transition_run(run_id, TaskRunStatus::Paused)
    }

    fn test_driver_admission(
        store: &std::sync::Arc<TaskRuntimeStore>,
        run_id: &str,
    ) -> Result<RunDriverAdmissionReservation, String> {
        store
            .reserve_run_driver_admission(
                run_id.to_string(),
                echo_agent::agent::CancellationToken::new(),
            )
            .map_err(|error| error.to_string())
    }

    #[test]
    fn interrupted_is_boot_recovery_only_and_cannot_resume_same_run() -> Result<(), StoreError> {
        let store = std::sync::Arc::new(fresh()?);
        store.create_run(
            "accepted-pending",
            &store.active_workspace_id(),
            "conversation",
            "root",
            DomainProfile::General,
            "continue from saved results",
            "task",
            AttendedMode::Attended,
        )?;
        assert!(
            store
                .transition_run("accepted-pending", TaskRunStatus::Interrupted)
                .is_err()
        );
        assert!(
            store
                .finalize_run_evidence("accepted-pending", TaskRunStatus::Interrupted, None)
                .is_err()
        );
        assert_eq!(
            store
                .get_run("accepted-pending")?
                .ok_or_else(|| { StoreError::RunNotFound("accepted-pending".to_string()) })?
                .status,
            TaskRunStatus::Pending
        );

        assert_eq!(store.recover_incomplete()?, 1);
        let interrupted = store
            .get_run_state("accepted-pending")?
            .ok_or_else(|| StoreError::RunNotFound("accepted-pending".to_string()))?;
        assert_eq!(interrupted.run.status, TaskRunStatus::Interrupted);
        assert!(store.resume_task_run("accepted-pending").is_err());
        let identity = TaskRunResumeIdentity::capture(&interrupted);
        assert!(store.resume_task_run_expected(&identity).is_err());
        assert_eq!(
            store
                .get_run("accepted-pending")?
                .ok_or_else(|| { StoreError::RunNotFound("accepted-pending".to_string()) })?
                .status,
            TaskRunStatus::Interrupted
        );
        Ok(())
    }

    /// 原 driver 实际 receipt 直接保存；是否完成 Run 仍由物理工作结算决定。
    async fn save_original_receipt_async(
        store: &std::sync::Arc<TaskRuntimeStore>,
        run_id: &str,
    ) -> Result<(), StoreError> {
        use echo_agent::runtime::{AgentTurnDriver, EventSink, SinkControl, TurnRequest};
        struct SourceSink<'a> {
            store: &'a TaskRuntimeStore,
            run_id: &'a str,
            source: NativeAgentSource,
        }
        #[async_trait::async_trait]
        impl EventSink for SourceSink<'_> {
            async fn on_event(
                &self,
                envelope: echo_agent::agent::EventEnvelope,
            ) -> echo_agent::error::Result<SinkControl> {
                if matches!(
                    &envelope.payload,
                    echo_agent::agent::AgentEvent::AssistantMessage { .. }
                        | echo_agent::agent::AgentEvent::ExecutionStatus(_)
                        | echo_agent::agent::AgentEvent::FinalAnswer(_)
                        | echo_agent::agent::AgentEvent::Error { .. }
                        | echo_agent::agent::AgentEvent::Cancelled
                ) {
                    self.store.record_native_agent_event_for(self.run_id,&self.source,serde_json::json!({"kind":"native_agent_event","execution_id":envelope.execution_id,"agent_envelope":envelope}))
                        .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                }
                Ok(SinkControl::Continue)
            }
        }
        store.configure_run_continuation(run_id, true, false, None, None)?;
        let turn_id = format!("{run_id}:verified-test-turn");
        store.claim_run_turn(
            run_id,
            &turn_id,
            RunTurnOrigin::User,
            TurnVisibility::Visible,
        )?;
        let run = store
            .get_run(run_id)?
            .ok_or_else(|| StoreError::RunNotFound(run_id.into()))?;
        let mut identity = echo_agent::agent::EventIdentity::new(
            format!("{run_id}:original-completion"),
            &turn_id,
        )
        .and_then(|identity| identity.with_conversation_id(run.conversation_id))
        .and_then(|identity| identity.with_run_id(run_id))
        .and_then(|identity| identity.with_execution_id(&turn_id))
        .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        // cron 原始消息可缺省；不能为完成夹具造一个触发消息身份。
        if !run.root_message_id.is_empty() {
            identity = identity
                .with_message_id(run.root_message_id)
                .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        }
        let source = store.bind_native_primary_source(run_id, &identity)?;
        // 原 producer 必须接收本次已准入身份；默认 invocation 会生成另一 execution。
        let invocation = echo_agent::agent::AgentInvocationContext {
            runtime: Some(echo_agent::tools::ExternalRunContext {
                conversation_id: identity
                    .conversation_id
                    .as_ref()
                    .map(|id| id.as_str().to_string()),
                run_id: Some(run_id.to_string()),
                turn_id: Some(turn_id.clone()),
                message_id: identity
                    .message_id
                    .as_ref()
                    .map(|id| id.as_str().to_string()),
                execution_id: Some(turn_id.clone()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let agent = echo_agent::testing::MockAgent::new("original-completion-source")
            .with_response("original accepted answer");
        let receipt = AgentTurnDriver
            .drive(
                &agent,
                TurnRequest::new(identity, "complete this controlled ordinary run")
                    .invocation(invocation),
                &SourceSink {
                    store,
                    run_id,
                    source,
                },
            )
            .await
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        if !matches!(receipt.outcome, echo_agent::runtime::TurnOutcome::Completed) {
            return Err(StoreError::InvalidPlan(format!(
                "actual completion fixture failed: {receipt:?}"
            )));
        }
        store.finish_run_turn_with_result(
            run_id,
            RunTurnCompletion {
                turn_id: &turn_id,
                status: RunTurnStatus::Ended,
                elapsed_seconds: 0,
                final_message_id: receipt.final_message_id.as_ref().map(|id| id.as_str()),
                error_fingerprint: None,
            },
            None,
            Some(receipt.final_answer.as_deref()),
        )?;
        Ok(())
    }

    async fn complete_with_original_receipt_async(
        store: &std::sync::Arc<TaskRuntimeStore>,
        run_id: &str,
    ) -> Result<(), StoreError> {
        save_original_receipt_async(store, run_id).await?;
        if !store.complete_run_if_quiescent(run_id)? {
            return Err(StoreError::InvalidPlan(
                "actual source fixture could not settle its direct result".into(),
            ));
        }
        Ok(())
    }
    pub(super) fn complete_with_original_receipt(
        store: &std::sync::Arc<TaskRuntimeStore>,
        run_id: &str,
    ) -> Result<(), StoreError> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))?
            .block_on(complete_with_original_receipt_async(store, run_id))
    }
    fn seed_named_lightweight_run(
        store: &TaskRuntimeStore,
        run_id: &str,
    ) -> Result<(), StoreError> {
        store.create_run(
            run_id,
            &store.active_workspace_id(),
            "conversation",
            "root",
            DomainProfile::General,
            "history projection",
            "",
            AttendedMode::Attended,
        )?;
        Ok(())
    }
    fn seed_lightweight_run(store: &TaskRuntimeStore) -> Result<(), StoreError> {
        store.create_run(
            "r1",
            &store.active_workspace_id(),
            "c1",
            "m1",
            DomainProfile::General,
            "g",
            "",
            AttendedMode::Attended,
        )?;
        store.transition_run("r1", TaskRunStatus::Running)?;
        Ok(())
    }
    fn last_frame_event_types(
        store: &TaskRuntimeStore,
        run_id: &str,
    ) -> Result<Vec<String>, String> {
        let database = store
            .sqlite_database()
            .ok_or_else(|| "original SQL owner missing".to_string())?;
        let applied=database.read_blocking(None,|connection| {
            let fail=|error: &dyn std::fmt::Display| echo_agent::error::ReactError::Other(error.to_string());
            let (resulting_revision, content):(Vec<u8>,String)=connection.query_row(
                "SELECT resulting_revision,result_content_id FROM echo_agent_task_operation_receipt WHERE run_id=?1 ORDER BY resulting_revision DESC,operation_id DESC LIMIT 1",
                [run_id],|row|Ok((row.get(0)?,row.get(1)?))).map_err(|error|fail(&error))?;
            let (codec,bytes)=echo_agent::sqlite::get_content(connection,&content)?
                .ok_or_else(||echo_agent::error::ReactError::Other("original operation receipt content missing".into()))?;
            if codec!=echo_agent::sqlite::CODEC_JSON {return Err(echo_agent::error::ReactError::Other("operation receipt has unsupported codec".into()));}
            let receipt:serde_json::Value=serde_json::from_slice(&bytes).map_err(|error|fail(&error))?;
            if receipt.get("run_id").and_then(serde_json::Value::as_str)!=Some(run_id)
                || receipt.get("resulting_revision").and_then(serde_json::Value::as_u64)!=Some(echo_agent::sqlite::decode_sequence(&resulting_revision)?) {
                return Err(echo_agent::error::ReactError::Other("operation receipt identity/revision differs from the actual SQL row".into()));
            }
            receipt.get("applied_sequences").and_then(serde_json::Value::as_array)
                .ok_or_else(||echo_agent::error::ReactError::Other("original SQL operation has no applied sequences".into()))?
                .iter().map(|value|value.as_u64().ok_or_else(||echo_agent::error::ReactError::Other("operation sequence lost its exact integer".into())))
                .collect::<Result<Vec<_>,_>>()
        }).map_err(|error|error.to_string())?;
        let applied = applied
            .into_iter()
            .map(|sequence| i64::try_from(sequence).map_err(|error| error.to_string()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let events = store
            .list_events(run_id, 0)
            .map_err(|error| error.to_string())?;
        let selected = events
            .iter()
            .filter(|event| applied.contains(&event.seq))
            .collect::<Vec<_>>();
        if selected.iter().map(|event| event.seq).collect::<Vec<_>>() != applied {
            return Err(
                "SQL mutation receipt does not bind the same complete ordered event batch".into(),
            );
        }
        Ok(selected
            .into_iter()
            .map(|event| event.event_type.as_str().to_owned())
            .collect())
    }

    #[test]
    fn canonical_goal_host_refs_keep_legacy_and_user_versions_without_inventing_inputs()
    -> Result<(), Box<dyn std::error::Error>> {
        use echo_agent::tools::files::artifact::{ArtifactPageLimit, read_artifact_page};
        let directory = tempfile::tempdir()?;
        // SQL 构造器接收 data-root，内部自行派生 tasks 诊断目录。
        let root = directory.path().join(".echo");
        let store = TaskRuntimeStore::new_in_memory_with_shadow_root(&root)?;
        let initial = format!(
            "{}LEGACY_INITIAL_GOAL_TAIL_3872🧭",
            "initial goal detail ".repeat(600)
        );
        store.create_run(
            "goal-host",
            &store.active_workspace_id(),
            "same-conversation",
            "initial-turn",
            DomainProfile::General,
            &initial,
            "agent_task_plan",
            AttendedMode::Attended,
        )?;
        assert_eq!(
            store
                .raw_input_history_reference("goal-host", None)?
                .source_records,
            0
        );
        let first = store
            .canonical_goal_reference("goal-host")?
            .ok_or("legacy长Goal缺host ref")?;
        let config = crate::infra::tool_output_artifact_config(Some(directory.path()));
        let descriptor =
            |goal: &CanonicalGoalReference| echo_agent::tools::artifact::ToolOutputArtifactRef {
                path: goal.artifact.path.clone(),
                artifact_bytes: goal.artifact.bytes,
                payload_bytes: goal.artifact.bytes,
                sha256: goal.goal_sha256.clone(),
                retention: config.retention.clone(),
            };
        let old = descriptor(&first);
        assert!(
            old.path
                .starts_with(directory.path().join(".echo/artifacts"))
        );
        assert!(read_artifact_page(&config, &old, None, ArtifactPageLimit::Bytes(31)).is_ok());
        let cursor = read_artifact_page(&config, &old, None, ArtifactPageLimit::Bytes(31))?
            .next_cursor
            .ok_or("旧Goal cursor缺失")?;
        store.transition_run("goal-host", TaskRunStatus::Running)?;
        store.transition_run("goal-host", TaskRunStatus::Paused)?;
        let revised = format!(
            "{}USER_UPDATED_GOAL_TAIL_5739🧭",
            "updated user goal detail ".repeat(600)
        );
        let updated = store.update_run_goal(
            "goal-host",
            1,
            &revised,
            "用户显式修改长Goal",
            RunGoalActorSource::Gui,
        )?;
        let current = store
            .canonical_goal_reference("goal-host")?
            .ok_or("用户长Goal缺host ref")?;
        assert_eq!(current.goal_revision, 2);
        assert_eq!(current.goal_sha256, updated.goal_sha256);
        assert_ne!(current.artifact.path, first.artifact.path);
        assert_eq!(
            store
                .raw_input_history_reference("goal-host", None)?
                .source_records,
            0,
            "canonical Goal引用不能伪造成新的用户输入事实"
        );
        assert!(
            store
                .qualify_canonical_goal_reference("goal-host", &first)
                .is_err()
        );
        store.qualify_canonical_goal_reference("goal-host", &current)?;
        assert!(
            read_artifact_page(&config, &old, Some(&cursor), ArtifactPageLimit::Bytes(31)).is_ok()
        );
        assert_eq!(std::fs::read_to_string(&first.artifact.path)?, initial);
        assert_eq!(std::fs::read_to_string(&current.artifact.path)?, revised);
        let new_descriptor = descriptor(&current);
        assert!(
            read_artifact_page(
                &config,
                &new_descriptor,
                Some(&cursor),
                ArtifactPageLimit::Bytes(31)
            )
            .is_err()
        );
        drop(store);
        let reopened = TaskRuntimeStore::new_in_memory_with_shadow_root(&root)?;
        let restored = reopened
            .canonical_goal_reference("goal-host")?
            .ok_or("冷重开Goal ref缺失")?;
        assert_eq!(restored.artifact.path, current.artifact.path);
        assert_eq!(restored.goal_sha256, current.goal_sha256);
        std::fs::write(&restored.artifact.path, "坏Goal缓存")?;
        let repaired = reopened
            .canonical_goal_reference("goal-host")?
            .ok_or("Goal缓存重建缺失")?;
        assert_eq!(std::fs::read_to_string(&repaired.artifact.path)?, revised);
        let current_run = reopened.get_run("goal-host")?.ok_or("当前Goal缺失")?;
        assert_eq!(
            (
                current_run.goal,
                current_run.goal_revision,
                current_run.goal_sha256
            ),
            (updated.goal, updated.goal_revision, updated.goal_sha256)
        );
        // 同一canonical Goal的已发布引用不能仅因当前投影显示模式改变而失去资格。
        let middle = format!("{}MIDDLE_GOAL_TAIL_1672🧭", "middle detail ".repeat(40));
        reopened.update_run_goal(
            "goal-host",
            2,
            &middle,
            "用户改中段Goal",
            RunGoalActorSource::Gui,
        )?;
        let middle_ref = reopened
            .canonical_goal_reference("goal-host")?
            .ok_or("recovery420之外须发布中段Goal")?;
        reopened.configure_run_continuation("goal-host", true, false, None, None)?;
        assert!(
            reopened.canonical_goal_reference("goal-host")?.is_none(),
            "原GoalContract仍能内联中段Goal"
        );
        reopened.qualify_canonical_goal_reference("goal-host", &middle_ref)?;
        assert_eq!(std::fs::read_to_string(&middle_ref.artifact.path)?, middle);
        Ok(())
    }

    #[test]
    fn cancelled_run_keeps_user_goal_and_retry_identity_after_cold_reopen()
    -> Result<(), Box<dyn std::error::Error>> {
        for actor in [RunGoalActorSource::Gui, RunGoalActorSource::Channel] {
            let directory = tempfile::tempdir()?;
            let store = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
            store.create_run(
                "cancel-goal",
                &store.active_workspace_id(),
                "same-conversation",
                "message",
                DomainProfile::General,
                "智能体仅在首次建立时设置的目标",
                "agent_task_plan",
                AttendedMode::Attended,
            )?;
            store.transition_run("cancel-goal", TaskRunStatus::Running)?;
            store.transition_run("cancel-goal", TaskRunStatus::Paused)?;
            let user_updated = store.update_run_goal(
                "cancel-goal",
                1,
                "用户显式修改后的目标，取消执行也保留🧭",
                "用户在原入口明确修改",
                actor,
            )?;
            assert_eq!(user_updated.goal_revision, 2);
            assert!(store.request_cancel("cancel-goal")?);
            let after_cancel = store.get_run("cancel-goal")?.ok_or("取消后原运行缺失")?;
            assert_eq!(after_cancel.status, TaskRunStatus::Cancelled);
            assert_eq!(after_cancel.goal, user_updated.goal);
            assert_eq!(after_cancel.goal_revision, user_updated.goal_revision);
            assert_eq!(after_cancel.goal_sha256, user_updated.goal_sha256);
            let before_duplicate_cancel = store.list_events("cancel-goal", 0)?.len();
            assert!(!store.request_cancel("cancel-goal")?);
            assert_eq!(
                store.list_events("cancel-goal", 0)?.len(),
                before_duplicate_cancel
            );
            drop(store);
            let reopened = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
            let retry = reopened.create_run(
                "cancel-goal",
                &reopened.active_workspace_id(),
                "same-conversation",
                "message",
                DomainProfile::General,
                "智能体仅在首次建立时设置的目标",
                "agent_task_plan",
                AttendedMode::Attended,
            )?;
            assert_eq!(retry.status, TaskRunStatus::Cancelled);
            assert_eq!(retry.goal, user_updated.goal);
            assert_eq!(retry.goal_revision, user_updated.goal_revision);
            assert_eq!(retry.goal_sha256, user_updated.goal_sha256);
            let events = reopened.list_events("cancel-goal", 0)?;
            assert_eq!(events.len(), before_duplicate_cancel);
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.event_type == RuntimeEventKind::RunGoalUpdated)
                    .count(),
                1,
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.event_type == RuntimeEventKind::RunCancelled)
                    .count(),
                1,
            );
        }
        Ok(())
    }

    #[test]
    fn durable_input_acceptance_reopens_full_source_beyond_recent_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
        seed_task_query_run(
            &store,
            "source-run",
            TaskRunExecutionProfile::conversation_turn(),
        )?;
        let original_text = format!("{}末尾必须保留中文与🧭", "完整来源 ".repeat(1600));
        let input = durable_input_source(&store, "source-first", 1, &original_text, true)?;
        let accepted = store.accept_run_steer_input(
            "source-run",
            "exact-turn",
            input.source,
            &input.identity,
            &input.payload,
        )?;
        assert!(!accepted.duplicate);
        assert!(
            store
                .get_run_state("source-run")?
                .ok_or("原任务缺失")?
                .recent_constraints
                .is_empty()
        );
        for index in 0..12 {
            let later = durable_input_source(
                &store,
                &format!("later-{index}"),
                1,
                &format!("后续输入 {index}"),
                false,
            )?;
            store.accept_run_steer_input(
                "source-run",
                "exact-turn",
                later.source,
                &later.identity,
                &later.payload,
            )?;
            // 既有已投递近期投影独立保留，不能用新的admission历史替代它。
            store.record_run_steer("source-run", "exact-turn", &later.payload.text)?;
        }
        let state = store.get_run_state("source-run")?.ok_or("原任务缺失")?;
        assert_eq!(state.recent_constraints.len(), 8);
        assert!(
            state
                .recent_constraints
                .iter()
                .all(|item| item.text != original_text)
        );
        drop(store);
        let reopened = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
        let retried = reopened.accept_run_steer_input(
            "source-run",
            "exact-turn",
            input.source,
            &input.identity,
            &input.payload,
        )?;
        assert!(retried.duplicate);
        assert_eq!(retried.journal_sequence, accepted.journal_sequence);
        let events = reopened.list_events("source-run", 0)?;
        let source_events = events
            .iter()
            .filter(|event| {
                event.event_type == RuntimeEventKind::RunInputAccepted
                    && event
                        .payload
                        .get("input_snapshot")
                        .and_then(|snapshot| snapshot.get("identity"))
                        .and_then(|identity| identity.get("input_id"))
                        .and_then(serde_json::Value::as_str)
                        == Some("source-first")
            })
            .collect::<Vec<_>>();
        assert_eq!(source_events.len(), 1);
        let event = source_events.first().ok_or("原来源事件缺失")?;
        let recovered: RunInputSnapshot = serde_json::from_value(
            event
                .payload
                .get("input_snapshot")
                .cloned()
                .ok_or("原来源快照缺失")?,
        )?;
        assert_eq!(recovered.payload.text, original_text);
        assert_eq!(recovered.identity, input.identity);
        assert_eq!(
            recovered.payload.channel_binding,
            input.payload.channel_binding
        );
        assert!(recovered.validate().is_ok());
        Ok(())
    }

    #[test]
    fn durable_input_acceptance_rejects_conflicts_stale_revision_and_foreign_address()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = fresh()?;
        seed_task_query_run(
            &store,
            "source-run",
            TaskRunExecutionProfile::conversation_turn(),
        )?;
        let first = durable_input_source(&store, "same-source", 2, "当前修订", false)?;
        store.accept_run_steer_input(
            "source-run",
            "exact-turn",
            first.source,
            &first.identity,
            &first.payload,
        )?;
        let mut cases = Vec::new();
        cases.push(durable_input_source(
            &store,
            "same-source",
            2,
            "同修订不同内容",
            false,
        )?);
        cases.push(durable_input_source(
            &store,
            "same-source",
            1,
            "迟到旧修订",
            false,
        )?);
        let mut foreign_conversation =
            durable_input_source(&store, "foreign-conversation", 1, "错误会话", false)?;
        foreign_conversation.identity.address.conversation_id = "another-conversation".to_string();
        cases.push(foreign_conversation);
        let mut foreign_workspace =
            durable_input_source(&store, "foreign-workspace", 1, "错误工作区", false)?;
        foreign_workspace.identity.address.workspace_id = "another-workspace".to_string();
        cases.push(foreign_workspace);
        let before = store.list_events("source-run", 0)?.len();
        for candidate in cases {
            assert!(
                store
                    .accept_run_steer_input(
                        "source-run",
                        "exact-turn",
                        candidate.source,
                        &candidate.identity,
                        &candidate.payload
                    )
                    .is_err()
            );
        }
        assert!(
            store
                .accept_run_steer_input(
                    "source-run",
                    "other-turn",
                    first.source,
                    &first.identity,
                    &first.payload
                )
                .is_err()
        );
        assert_eq!(store.list_events("source-run", 0)?.len(), before);
        let next = durable_input_source(&store, "same-source", 3, "新修订", false)?;
        assert!(
            !store
                .accept_run_steer_input(
                    "source-run",
                    "exact-turn",
                    next.source,
                    &next.identity,
                    &next.payload
                )?
                .duplicate
        );
        Ok(())
    }

    #[test]
    fn durable_input_acceptance_projection_degradation_does_not_reappend_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
        seed_task_query_run(
            &store,
            "source-run",
            TaskRunExecutionProfile::conversation_turn(),
        )?;
        let input = durable_input_source(&store, "projection-fault", 1, "物理事实已确认", false)?;
        store.fail_next_runtime_mutation_projection_for_test();
        let accepted = store.accept_run_steer_input(
            "source-run",
            "exact-turn",
            input.source,
            &input.identity,
            &input.payload,
        )?;
        assert!(!accepted.duplicate);
        drop(store);
        let reopened = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
        let duplicate = reopened.accept_run_steer_input(
            "source-run",
            "exact-turn",
            input.source,
            &input.identity,
            &input.payload,
        )?;
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.journal_sequence, accepted.journal_sequence);
        assert_eq!(
            reopened
                .list_events("source-run", 0)?
                .iter()
                .filter(|event| event.event_type == RuntimeEventKind::RunInputAccepted)
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn durable_initial_goal_uses_full_source_and_exact_created_run_after_reopen()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let store = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
        let original = format!("{}原始Goal尾部🧭", "完整原文 ".repeat(1600));
        let input = durable_input_source(&store, "initial-source", 1, &original, false)?;
        let create = |store: &TaskRuntimeStore, source: &RunInputSnapshot| {
            store.create_run_for_active_workspace_with_source(
                "initial-run",
                "same-conversation",
                "initial-turn",
                DomainProfile::General,
                &source.payload.text,
                "agent_task_plan",
                AttendedMode::Attended,
                TaskRunExecutionProfile::conversation_turn(),
                None,
                source,
            )
        };
        let run = create(&store, &input)?;
        assert_eq!(run.goal, original);
        let before = store.list_events("initial-run", 0)?;
        assert_eq!(
            before
                .iter()
                .filter(|event| event.event_type == RuntimeEventKind::RunCreated)
                .count(),
            1
        );
        assert_eq!(
            before
                .iter()
                .filter(|event| event.event_type == RuntimeEventKind::RunInputAccepted)
                .count(),
            1
        );
        assert!(
            store
                .get_run_state("initial-run")?
                .ok_or("任务缺失")?
                .recent_constraints
                .is_empty()
        );
        drop(store);
        let reopened = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
        assert_eq!(create(&reopened, &input)?.goal, original);
        assert_eq!(reopened.list_events("initial-run", 0)?.len(), before.len());
        let mut foreign = input.clone();
        foreign.identity.input_id = "different-source".to_string();
        assert!(create(&reopened, &foreign).is_err());
        assert_eq!(reopened.list_events("initial-run", 0)?.len(), before.len());
        Ok(())
    }

    #[test]
    fn durable_input_resume_expected_accepts_source_and_resume_in_the_original_frame()
    -> Result<(), Box<dyn std::error::Error>> {
        for continuation in [false, true] {
            let directory = tempfile::tempdir()?;
            let store = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
            let expected = durable_input_resume_fixture(&store)?;
            let input = durable_input_source(&store, "resume-input", 1, "恢复同一原任务", false)?;
            if continuation {
                assert!(matches!(
                    store.resume_and_claim_run_turn_expected_with_input(
                        &expected,
                        "source-resume-turn",
                        RunTurnOrigin::Resume,
                        TurnVisibility::Visible,
                        &input,
                    )?,
                    RunTurnClaimOutcome::Started(_)
                ));
            } else {
                assert_eq!(
                    store
                        .resume_task_run_expected_with_input(
                            &expected,
                            "source-resume-turn",
                            &input
                        )?
                        .status,
                    TaskRunStatus::Running
                );
            }
            let frame = last_frame_event_types(&store, "resume-source")?;
            assert_eq!(
                frame.first().map(String::as_str),
                Some("run_input_accepted")
            );
            assert!(frame.iter().any(|event| event == "run_status_changed"));
            assert_eq!(
                frame
                    .iter()
                    .filter(|event| event.as_str() == "run_turn_started")
                    .count(),
                usize::from(continuation)
            );
            assert_eq!(
                store
                    .list_events("resume-source", 0)?
                    .iter()
                    .filter(|event| event.event_type == RuntimeEventKind::RunInputAccepted)
                    .count(),
                1
            );
        }
        Ok(())
    }

    #[test]
    fn task_history_run_pages_share_formal_visibility_and_stable_tie_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = TaskRuntimeStore::new_in_memory()?;
        for index in 0..25 {
            seed_task_query_run(
                &store,
                &format!("run-{index:02}"),
                TaskRunExecutionProfile::long_running(),
            )?;
        }
        seed_task_query_run(
            &store,
            "zz-ordinary-turn",
            TaskRunExecutionProfile::conversation_turn(),
        )?;
        assert!(
            store
                .latest_task_ui_run_for_conversation("same-conversation")?
                .is_some()
        );
        let first = store.query_task_runs_page("generation-a", &[], 20, None)?;
        assert_eq!(first.items.len(), 20);
        assert_eq!(
            first.items.first().map(|run| run.run_id.as_str()),
            Some("run-24")
        );
        assert_eq!(
            first.items.last().map(|run| run.run_id.as_str()),
            Some("run-05")
        );
        let cursor = first
            .next_continuation
            .as_deref()
            .ok_or("missing next continuation")?;
        let second = store.query_task_runs_page("generation-a", &[], 20, Some(cursor))?;
        assert_eq!(second.items.len(), 5);
        assert_eq!(
            second.items.last().map(|run| run.run_id.as_str()),
            Some("run-00")
        );
        assert!(second.next_continuation.is_none());
        assert!(
            first
                .items
                .iter()
                .chain(second.items.iter())
                .all(|run| run.run_id != "zz-ordinary-turn")
        );
        Ok(())
    }

    #[test]
    fn task_history_continuations_reject_changed_scope_filters_and_invalid_limits()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = TaskRuntimeStore::new_in_memory()?;
        for id in ["a", "b", "c"] {
            seed_task_query_run(&store, id, TaskRunExecutionProfile::long_running())?;
        }
        let page = store.query_task_runs_page("generation-a", &[], 1, None)?;
        let cursor = page.next_continuation.as_deref().ok_or("missing cursor")?;
        assert!(
            store
                .query_task_runs_page("generation-b", &[], 1, Some(cursor))
                .is_err()
        );
        let mut changed_scope: serde_json::Value = serde_json::from_str(cursor)?;
        changed_scope
            .as_object_mut()
            .ok_or("cursor is not an object")?
            .insert("workspace_id".into(), serde_json::json!("foreign"));
        let changed_scope = serde_json::to_string(&changed_scope)?;
        assert!(
            store
                .query_task_runs_page("generation-a", &[], 1, Some(&changed_scope))
                .is_err()
        );
        assert!(
            store
                .query_task_runs_page("generation-a", &[TaskRunStatus::Completed], 1, Some(cursor))
                .is_err()
        );
        assert!(
            store
                .query_task_runs_page("generation-a", &[], 2, Some(cursor))
                .is_err()
        );
        assert!(
            store
                .query_task_runs_page("generation-a", &[], 0, None)
                .is_err()
        );
        assert!(
            store
                .query_task_runs_page("generation-a", &[], 21, None)
                .is_err()
        );
        assert!(
            store
                .query_task_runs_page("generation-a", &[], 1, Some("invalid"))
                .is_err()
        );
        // A new header at the same timestamp sorts above the first read's upper bound.
        seed_task_query_run(&store, "z-new", TaskRunExecutionProfile::long_running())?;
        let next = store.query_task_runs_page("generation-a", &[], 1, Some(cursor))?;
        assert_eq!(next.items.first().map(|run| run.run_id.as_str()), Some("b"));
        let refreshed = store.query_task_runs_page("generation-a", &[], 1, None)?;
        assert_eq!(
            refreshed.items.first().map(|run| run.run_id.as_str()),
            Some("z-new")
        );
        // 当前 SQL authority 在写入前拒绝异 scope，不先制造非法当前行。
        let before = serde_json::to_value(store.list_runs_in(&[])?)?;
        let foreign = store.create_run(
            "foreign",
            "another-workspace",
            "other-conversation",
            "other-message",
            DomainProfile::General,
            "foreign",
            "agent_task_plan",
            AttendedMode::Attended,
        );
        assert!(matches!(
            foreign,
            Err(StoreError::Shadow(ShadowError::Rebuild(_)))
        ));
        assert!(store.get_run("foreign")?.is_none());
        assert_eq!(serde_json::to_value(store.list_runs_in(&[])?)?, before);
        let database = store.sqlite_database().ok_or("SQL owner missing")?;
        let rejected_rows: i64 = database.read_blocking(None, |connection| {
            connection.query_row(
                "SELECT (SELECT count(*) FROM echo_agent_task_run WHERE run_id='foreign') + (SELECT count(*) FROM echo_agent_task_record WHERE run_id='foreign') + (SELECT count(*) FROM echo_agent_task_operation_receipt WHERE run_id='foreign')",
                [], |row| row.get(0),
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        assert_eq!(rejected_rows, 0, "拒绝接纳不能留下部分运行、事件或回执");

        // 绕过 writer 的任务自有损坏夹具仍覆盖 reader：合法 header 不能接纳另一 scope 的正文。
        let mut foreign_body = store.get_run("z-new")?.ok_or("selected run missing")?;
        foreign_body.workspace_id = "another-workspace".to_string();
        database.transaction_blocking(None, |transaction| {
            let content = echo_agent::sqlite::put_json(
                transaction,
                echo_agent::sqlite::CODEC_JSON,
                &foreign_body,
            )?;
            transaction
                .execute(
                    "UPDATE echo_agent_task_run SET payload_content_id=?1 WHERE run_id='z-new'",
                    [content],
                )
                .map(|_| ())
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        assert!(
            store
                .query_task_runs_page("generation-a", &[], 1, None)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn task_history_live_pages_keep_creation_order_and_normalize_statuses()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = TaskRuntimeStore::new_in_memory()?;
        for id in ["a", "b", "c"] {
            seed_task_query_run(&store, id, TaskRunExecutionProfile::long_running())?;
        }
        let first = store.query_task_runs_page(
            "generation-live",
            &[TaskRunStatus::Running, TaskRunStatus::Pending],
            1,
            None,
        )?;
        assert_eq!(
            first.items.first().map(|run| run.run_id.as_str()),
            Some("c")
        );
        let cursor = first.next_continuation.as_deref().ok_or("缺少续页位置")?;
        // 状态和updated_at在页间变化，不改变创建顺序；live查询可排除已不匹配的行。
        store.transition_run("b", TaskRunStatus::Cancelled)?;
        let second = store.query_task_runs_page(
            "generation-live",
            &[
                TaskRunStatus::Pending,
                TaskRunStatus::Pending,
                TaskRunStatus::Running,
            ],
            1,
            Some(cursor),
        )?;
        assert_eq!(
            second.items.first().map(|run| run.run_id.as_str()),
            Some("a")
        );
        assert!(second.next_continuation.is_none());
        let refreshed = store.query_task_runs_page("generation-live", &[], 20, None)?;
        assert_eq!(
            refreshed
                .items
                .iter()
                .map(|run| run.run_id.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "b", "a"]
        );
        Ok(())
    }

    #[test]
    fn task_history_event_pages_are_bounded_and_lossless() -> Result<(), Box<dyn std::error::Error>>
    {
        let store = TaskRuntimeStore::new_in_memory()?;
        seed_task_query_run(&store, "events", TaskRunExecutionProfile::long_running())?;
        for index in 0..300 {
            store.commit_runtime_event(RuntimeJournalEvent::for_append(
                "events",
                None,
                RuntimeEventKind::Note,
                serde_json::json!({ "message": format!("记录 {index} 中文 🧭") }),
            ))?;
        }
        let first = store.query_task_event_page("events", 0, 20)?;
        assert_eq!(first.events.len(), 20);
        assert!(first.has_more);
        assert_eq!(first.next_after_sequence, 20);
        let second = store.query_task_event_page("events", first.next_after_sequence, 256)?;
        assert_eq!(second.events.len(), 256);
        assert!(second.has_more);
        assert_eq!(second.next_after_sequence, 276);
        let last = store.query_task_event_page("events", second.next_after_sequence, 256)?;
        assert_eq!(last.events.len(), 25);
        assert!(!last.has_more);
        assert_eq!(last.next_after_sequence, 301);
        let empty = store.query_task_event_page("events", last.next_after_sequence, 256)?;
        assert!(empty.events.is_empty());
        assert_eq!(empty.next_after_sequence, 301);
        assert!(!empty.has_more);
        assert!(store.query_task_event_page("events", 302, 20).is_err());
        assert!(store.query_task_event_page("events", -1, 20).is_err());
        assert!(store.query_task_event_page("events", 0, 257).is_err());
        let serialized = serde_json::to_value(TaskEventPage {
            events: Vec::new(),
            next_after_sequence: i64::MAX,
            has_more: false,
        })?;
        assert_eq!(
            serialized
                .get("next_after_sequence")
                .and_then(serde_json::Value::as_str),
            Some(i64::MAX.to_string().as_str())
        );
        Ok(())
    }

    #[tokio::test]
    async fn aggregate_shutdown_drains_normal_io_then_reports_original_unknown_pool_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::runtime::{ApplicationLifecycleOwner, ApplicationLifecycleReason};
        use std::sync::Arc;
        use std::time::Duration;

        let store = Arc::new(fresh()?);
        let mock =
            Arc::new(echo_agent::testing::MockLlmClient::new().with_model_name("test-model"));
        let primary = crate::agent_handle::AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("test-model")
                .llm_client(mock.clone())
                .build()?,
        );
        let pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(primary, None, None, 2, false).await,
        );
        pool.set_llm_client_override_for_test(mock).await;
        let service = crate::product_data_io::ProductDataIoService::new();
        let normal_flow = service.begin_owned_flow("independent original normal I/O")?;
        let mut lifecycle =
            ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
        lifecycle.bind_task_runtime(store.clone());
        lifecycle.bind_pool(pool.clone());
        lifecycle.bind_product_data_io(service.clone());

        store.create_run(
            "aggregate-unknown",
            &store.active_workspace_id(),
            "conversation",
            "message",
            DomainProfile::General,
            "goal",
            "task",
            AttendedMode::Attended,
        )?;
        store.transition_run("aggregate-unknown", TaskRunStatus::Running)?;
        let execution = pool.acquire("aggregate-original-agent").await?;
        assert_eq!(pool.active_execution_count(), 1);
        let (backend_release, backend_hold) = tokio::sync::oneshot::channel();
        let original_backend = tokio::spawn(async move {
            backend_hold
                .await
                .map_err(|_| "original backend release disappeared")?;
            Ok::<_, &'static str>("original backend physically completed")
        });
        let admission = store.reserve_run_driver_admission(
            "aggregate-unknown".to_string(),
            echo_agent::agent::CancellationToken::new(),
        )?;
        let registration = store.register_observed_run_driver::<()>(
            admission,
            store.lease_active_workspace_generation()?,
        )?;
        let observed = registration
            .start(move |mut owner| async move {
                owner.retain(execution).map_err(|error| error.to_string())?;
                Err(RunDriverFailure::Observation {
                    run_id: "aggregate-unknown".to_string(),
                    execution_id: Some("original-backend".to_string()),
                })
            })
            .await?;
        assert!(matches!(
            observed,
            Err(RunDriverFailure::Observation { .. })
        ));
        assert!(!original_backend.is_finished());
        let original_intent = store
            .unresolved_physical_owner_intents("aggregate-unknown")?
            .into_iter()
            .next()
            .ok_or("original owner intent missing")?;

        // 取消作用于仍被监督的原 owner；请求本身不伪造终态或释放物理占用。
        assert!(store.request_cancel("aggregate-unknown")?);
        assert_eq!(
            store.unresolved_physical_owner_intents("aggregate-unknown")?,
            vec![original_intent.clone()]
        );
        assert!(store.direct_run_result("aggregate-unknown")?.is_none());

        let (normal_entered_tx, normal_entered_rx) = tokio::sync::oneshot::channel();
        let (normal_release, normal_hold) = tokio::sync::oneshot::channel();
        let normal = tokio::spawn(async move {
            let result = normal_flow
                .run_async("actual normal I/O completion", async move {
                    let _ = normal_entered_tx.send(());
                    normal_hold
                        .await
                        .map_err(|_| "normal I/O release disappeared")
                })
                .await;
            normal_flow.settle(result.as_ref().err().map(ToString::to_string));
            result
        });
        normal_entered_rx.await?;
        let initial = lifecycle.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
        let settlement = lifecycle.start_join(initial);
        {
            let first = settlement.clone().wait();
            tokio::pin!(first);
            assert!(futures::poll!(first.as_mut()).is_pending());
        }
        normal_release
            .send(())
            .map_err(|_| "normal I/O was abandoned")?;
        normal.await???;

        // Preserve this observation before releasing the actual unknown owner.
        // The old aggregate waits on total pool occupancy here indefinitely.
        let prompt_observation =
            tokio::time::timeout(Duration::from_secs(1), settlement.clone().wait()).await;
        assert_eq!(pool.active_execution_count(), 1);
        assert_eq!(
            store.get_run("aggregate-unknown")?.map(|run| run.status),
            Some(TaskRunStatus::Running)
        );
        assert!(
            store
                .reserve_run_driver_admission(
                    "aggregate-unknown".to_string(),
                    echo_agent::agent::CancellationToken::new(),
                )
                .is_err()
        );

        // Test-owned genuine late completion: release and join the SAME backend
        // before admitting any original physical settlement or releasing quota.
        backend_release
            .send(())
            .map_err(|_| "original backend disappeared")?;
        assert_eq!(
            original_backend.await??,
            "original backend physically completed"
        );
        let completed = store.record_physical_owner_completion(&original_intent)?;
        {
            let mut supervisor = store
                .run_driver_supervisor
                .lock()
                .map_err(|_| "supervisor lock poisoned")?;
            let retained = supervisor
                .uncertain_drivers
                .values_mut()
                .find(|record| record.intent.owner_id == original_intent.owner_id)
                .ok_or("same original uncertainty record missing")?;
            retained.intent = completed;
            retained.physical_terminal_observed = true;
            retained.pending_terminal = Some(TaskRunStatus::Cancelled);
        }
        store.retry_run_settlement_debts().await?;
        assert_eq!(
            store.get_run("aggregate-unknown")?.map(|run| run.status),
            Some(TaskRunStatus::Cancelled)
        );
        assert_eq!(pool.active_execution_count(), 0);
        let _settled_after_original_proof =
            tokio::time::timeout(Duration::from_secs(1), settlement.wait())
                .await
                .map_err(
                    |_| "original aggregate failed to finish after genuine backend completion",
                )?;
        let observation = prompt_observation.map_err(|_| {
            "aggregate waited forever on unknown pool ownership after normal I/O had actually drained"
        })?;
        assert!(
            !observation.is_clean(),
            "unknown ownership was reported as clean shutdown"
        );
        Ok(())
    }

    #[test]
    fn orphan_unsafe_effect_is_interrupted_without_replay_or_lost_history()
    -> Result<(), Box<dyn std::error::Error>> {
        for long_running in [false, true] {
            let store = fresh()?;
            if long_running {
                seed_named_lightweight_run(&store, "orphan-unsafe")?;
            } else {
                store.create_run(
                    "orphan-unsafe",
                    &store.active_workspace_id(),
                    "conversation",
                    "message",
                    DomainProfile::General,
                    "goal",
                    "task",
                    AttendedMode::Attended,
                )?;
            }
            store.transition_run("orphan-unsafe", TaskRunStatus::Running)?;
            store.record_tool_started(
                "orphan-unsafe",
                "original-execution",
                "unsafe-call",
                "write_file",
                false,
            )?;
            let intent = PhysicalOwnerIntent {
                run_id: "orphan-unsafe".to_string(),
                owner_id: "dead-owner".to_string(),
                execution_id: None,
                workspace_id: store.active_workspace_id(),
                process_epoch: Some(uuid::Uuid::new_v4().to_string()),
                physical_terminal_observed: false,
            };
            store.commit_runtime_event(RuntimeJournalEvent::for_append(
                "orphan-unsafe",
                None,
                RuntimeEventKind::RecoveryBlocked,
                serde_json::json!({"physical_owner_intent":intent}),
            ))?;
            let before = store.list_events("orphan-unsafe", 0)?;
            assert_eq!(store.recover_incomplete()?, 1);
            assert_eq!(
                store.get_run("orphan-unsafe")?.map(|run| run.status),
                Some(TaskRunStatus::Interrupted)
            );
            let after = store.list_events("orphan-unsafe", 0)?;
            assert_eq!(
                serde_json::to_value(&after[..before.len()])?,
                serde_json::to_value(&before)?
            );
            assert!(
                store
                    .unresolved_physical_owner_intents("orphan-unsafe")?
                    .is_empty(),
                "the dead process admission fence must retire without claiming physical EOF"
            );
            assert!(
                store
                    .get_run_state("orphan-unsafe")?
                    .is_some_and(|state| !state.event_index.recovery_blockers.is_empty()),
                "the unresolved external write must remain visible"
            );
            assert!(
                store.resume_task_run("orphan-unsafe").is_err(),
                "interruption must never replay the original external write"
            );
            let settled = serde_json::to_value(after)?;
            assert_eq!(store.recover_incomplete()?, 0);
            assert_eq!(
                serde_json::to_value(store.list_events("orphan-unsafe", 0)?)?,
                settled
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn physical_owner_intent_survives_restart_and_blocks_recovery_and_replay()
    -> Result<(), Box<dyn std::error::Error>> {
        for protected_status in [TaskRunStatus::Running, TaskRunStatus::Paused] {
            let directory = tempfile::tempdir()?;
            let store = std::sync::Arc::new(TaskRuntimeStore::new_in_memory_with_shadow_root(
                directory.path(),
            )?);
            let create_ordinary = |run_id: &str| -> Result<(), StoreError> {
                store.create_run(
                    run_id,
                    &store.active_workspace_id(),
                    "ordinary-conversation",
                    "message",
                    DomainProfile::General,
                    "ordinary goal",
                    "task",
                    AttendedMode::Attended,
                )?;
                store.transition_run(run_id, TaskRunStatus::Running)?;
                Ok(())
            };
            create_ordinary("ordinary-before")?;
            store.create_run(
                "owner-run",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "goal",
                "task",
                AttendedMode::Attended,
            )?;
            store.transition_run("owner-run", TaskRunStatus::Running)?;
            if protected_status == TaskRunStatus::Paused {
                store.transition_run("owner-run", protected_status)?;
            }
            let mut intent = PhysicalOwnerIntent {
                run_id: "owner-run".to_string(),
                owner_id: "原始-owner".to_string(),
                execution_id: Some("original-execution".to_string()),
                workspace_id: store.active_workspace_id(),
                process_epoch: None,
                physical_terminal_observed: false,
            };
            store.begin_physical_owner_intent(&mut intent)?;
            assert!(
                intent
                    .process_epoch
                    .as_ref()
                    .is_some_and(|epoch| !epoch.is_empty())
            );
            store.record_background_cell_started(
                "owner-run",
                "protected-cell",
                "original cell",
                "command-hash",
                None,
                Some("original-execution"),
                Some("original-call"),
            )?;
            // The same pending guidance/interrupt obligations are now ordinary
            // invocation commands; no fabricated graph identity is persisted.
            use super::super::agent_invocation_store::{
                AgentInvocationCommandInput, AgentInvocationCommandOperation,
                AgentInvocationCommandPhase, AgentInvocationInput, AgentInvocationStatus,
                AgentInvocationStore, AgentSessionInput,
            };
            let calls = AgentInvocationStore::bind(
                store.clone(),
                "owner-run",
                store
                    .sqlite_database()
                    .ok_or("SQL owner missing")?
                    .product_data_generation(),
            )?;
            calls.register_session(AgentSessionInput {
                session_id: "protected-session".into(),
                agent_id: "protected-agent".into(),
                agent_role: "researcher".into(),
                conversation_id: "protected-conversation".into(),
            })?;
            calls.record_call(
                AgentInvocationInput {
                    execution_id: "original-execution".into(),
                    session_id: "protected-session".into(),
                    parent_run_id: "owner-run".into(),
                    parent_execution_id: None,
                    turn_id: "protected-turn".into(),
                    status: AgentInvocationStatus::Accepted,
                    outcome: None,
                    result: None,
                },
                0,
            )?;
            for (command_id, operation, message_sha256) in [
                (
                    "protected-guidance",
                    AgentInvocationCommandOperation::SendMessage,
                    Some(format!(
                        "{:x}",
                        <sha2::Sha256 as sha2::Digest>::digest(b"preserve original owner")
                    )),
                ),
                (
                    "protected-interrupt",
                    AgentInvocationCommandOperation::Interrupt,
                    None,
                ),
            ] {
                calls.record_command(
                    AgentInvocationCommandInput {
                        command_id: command_id.into(),
                        execution_id: "original-execution".into(),
                        session_id: "protected-session".into(),
                        operation,
                        message_sha256,
                        phase: AgentInvocationCommandPhase::Persisted,
                        observation: None,
                        detail: None,
                    },
                    0,
                )?;
            }
            let original_commands = serde_json::to_value((
                calls.command("protected-guidance")?,
                calls.command("protected-interrupt")?,
            ))?;
            drop(calls);
            // Creation order puts the protected run between independent runs.
            create_ordinary("ordinary-after")?;
            let before = store.list_events("owner-run", 0)?;
            drop(store);
            let store = std::sync::Arc::new(TaskRuntimeStore::new_in_memory_with_shadow_root(
                directory.path(),
            )?);
            let reconciler = crate::tasks::task_runtime::TaskRunBootReconciler::for_store(&store);
            assert_eq!(reconciler.recover_once().await?, 2);
            for run_id in ["ordinary-before", "ordinary-after"] {
                assert_eq!(
                    store.get_run(run_id)?.map(|run| run.status),
                    Some(TaskRunStatus::Interrupted)
                );
                assert!(store.resume_task_run(run_id).is_err());
            }
            assert_eq!(reconciler.recover_once().await?, 2);
            assert!(matches!(
                store.resume_task_run("owner-run"),
                Err(StoreError::RecoveryBlocked { .. })
            ));
            assert!(matches!(
                store.reserve_run_driver_admission(
                    "owner-run".to_string(),
                    echo_agent::agent::CancellationToken::new()
                ),
                Err(StoreError::RecoveryBlocked { .. })
            ));
            assert_eq!(
                store.get_run("owner-run")?.map(|run| run.status),
                Some(protected_status)
            );
            assert_eq!(
                serde_json::to_value(store.list_events("owner-run", 0)?)?,
                serde_json::to_value(before)?
            );
            assert!(
                store
                    .list_background_cells("owner-run")?
                    .iter()
                    .any(|cell| cell.cell_id == "protected-cell" && cell.is_active())
            );
            let recovered_calls = AgentInvocationStore::locate_session(
                store.clone(),
                "protected-session",
                store
                    .sqlite_database()
                    .ok_or("SQL owner missing")?
                    .product_data_generation(),
            )?
            .ok_or("original session missing after cold reopen")?;
            assert_eq!(
                serde_json::to_value((
                    recovered_calls.command("protected-guidance")?,
                    recovered_calls.command("protected-interrupt")?
                ))?,
                original_commands,
                "cold recovery must preserve original pending command payloads and phases"
            );
            drop(recovered_calls);
            let mut wrong = intent.clone();
            wrong.execution_id = Some("replacement".to_string());
            assert!(store.acknowledge_physical_owner_intent(&wrong).is_err());
            assert_eq!(
                store.unresolved_physical_owner_intents("owner-run")?,
                vec![intent.clone()]
            );
            assert!(store.acknowledge_physical_owner_intent(&intent).is_err());
            let intent = store.record_physical_owner_completion(&intent)?;
            store.acknowledge_physical_owner_intent(&intent)?;
            assert!(
                store
                    .unresolved_physical_owner_intents("owner-run")?
                    .is_empty()
            );
            assert!(
                store
                    .reserve_run_driver_admission(
                        "owner-run".to_string(),
                        echo_agent::agent::CancellationToken::new()
                    )
                    .is_ok()
            );
            store.create_run(
                "corrupt-owner",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "goal",
                "task",
                AttendedMode::Attended,
            )?;
            store.transition_run("corrupt-owner", TaskRunStatus::Running)?;
            store.commit_runtime_event(RuntimeJournalEvent::for_append(
                "corrupt-owner",
                None,
                RuntimeEventKind::RecoveryBlocked,
                serde_json::json!({ "physical_owner_intent": "malformed original fact" }),
            ))?;
            assert!(
                store.recover_incomplete().is_err(),
                "malformed owner facts must not be silently skipped"
            );
        }
        Ok(())
    }

    #[test]
    fn terminal_process_owner_debts_retire_without_rewriting_committed_run_status()
    -> Result<(), Box<dyn std::error::Error>> {
        for status in [
            TaskRunStatus::Completed,
            TaskRunStatus::Failed,
            TaskRunStatus::Cancelled,
        ] {
            for epoch in [None, Some(uuid::Uuid::new_v4().to_string())] {
                let store = std::sync::Arc::new(fresh()?);
                seed_named_lightweight_run(&store, "terminal-debt")?;
                if status != TaskRunStatus::Pending {
                    store.transition_run("terminal-debt", TaskRunStatus::Running)?;
                    if status == TaskRunStatus::Completed {
                        complete_with_original_receipt(&store, "terminal-debt")?;
                    } else {
                        store.transition_run("terminal-debt", status)?;
                    }
                }
                let intent = PhysicalOwnerIntent {
                    run_id: "terminal-debt".to_string(),
                    owner_id: "old-owner".to_string(),
                    execution_id: None,
                    workspace_id: store.active_workspace_id(),
                    process_epoch: epoch,
                    physical_terminal_observed: false,
                };
                store.commit_runtime_event(RuntimeJournalEvent::for_append(
                    "terminal-debt",
                    None,
                    RuntimeEventKind::RecoveryBlocked,
                    serde_json::json!({"physical_owner_intent":intent}),
                ))?;
                assert_eq!(store.recover_incomplete()?, 0);
                assert_eq!(
                    store.get_run("terminal-debt")?.map(|run| run.status),
                    Some(status)
                );
                assert!(
                    store
                        .unresolved_physical_owner_intents("terminal-debt")?
                        .is_empty()
                );
                assert_eq!(store.recover_incomplete()?, 0);
            }
        }
        let store = std::sync::Arc::new(fresh()?);
        seed_named_lightweight_run(&store, "current-terminal")?;
        store.transition_run("current-terminal", TaskRunStatus::Running)?;
        let mut intent = PhysicalOwnerIntent {
            run_id: "current-terminal".to_string(),
            owner_id: "live-owner".to_string(),
            execution_id: None,
            workspace_id: store.active_workspace_id(),
            process_epoch: None,
            physical_terminal_observed: false,
        };
        store.begin_physical_owner_intent(&mut intent)?;
        complete_with_original_receipt(&store, "current-terminal")?;
        assert_eq!(store.recover_incomplete()?, 0);
        assert_eq!(
            store.unresolved_physical_owner_intents("current-terminal")?,
            vec![intent]
        );
        Ok(())
    }

    #[tokio::test]
    async fn registered_observation_retains_original_resources_and_shutdown_reports_unknown()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = std::sync::Arc::new(fresh()?);
        let _resource_scope = store.test_resource_scope();
        store.create_run(
            "observed-run",
            &store.active_workspace_id(),
            "conversation",
            "message",
            DomainProfile::General,
            "goal",
            "task",
            AttendedMode::Attended,
        )?;
        store.transition_run("observed-run", TaskRunStatus::Running)?;
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = dropped.clone();
        let admission = store.reserve_run_driver_admission(
            "observed-run".to_string(),
            echo_agent::agent::CancellationToken::new(),
        )?;
        let registration = store.register_observed_run_driver::<()>(
            admission,
            store.lease_active_workspace_generation()?,
        )?;
        let observed = registration
            .start(move |mut owner| async move {
                owner
                    .retain(DropFlag(flag))
                    .map_err(|error| error.to_string())?;
                Err(RunDriverFailure::Observation {
                    run_id: "observed-run".to_string(),
                    execution_id: Some("exact-execution".to_string()),
                })
            })
            .await?;
        assert!(
            matches!(observed, Err(RunDriverFailure::Observation { run_id, execution_id }) if run_id == "observed-run" && execution_id.as_deref() == Some("exact-execution"))
        );
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            store.get_run("observed-run")?.map(|run| run.status),
            Some(TaskRunStatus::Running)
        );
        assert!(store.shutdown_run_drivers().await.is_err());
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            store
                .reserve_run_driver_admission(
                    "observed-run".to_string(),
                    echo_agent::agent::CancellationToken::new()
                )
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn known_completion_write_failure_retries_cleanup_without_reexecution()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("tasks");
        let saved = directory.path().join("tasks-saved");
        let store = std::sync::Arc::new(TaskRuntimeStore::new_in_memory_with_shadow_root(&root)?);
        let _resource_scope = store.test_resource_scope();
        store.create_run(
            "cleanup-run",
            &store.active_workspace_id(),
            "conversation",
            "message",
            DomainProfile::General,
            "goal",
            "task",
            AttendedMode::Attended,
        )?;
        store.transition_run("cleanup-run", TaskRunStatus::Running)?;
        let executed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let admission = test_driver_admission(&store, "cleanup-run")?;
        let registration = store.register_observed_run_driver::<()>(
            admission,
            store.lease_active_workspace_generation()?,
        )?;
        let count = executed.clone();
        let flag = dropped.clone();
        let root_copy = root.clone();
        let saved_copy = saved.clone();
        let result = registration
            .start(move |mut owner| async move {
                owner
                    .retain(DropFlag(flag))
                    .map_err(|error| error.to_string())?;
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::fs::rename(&root_copy, &saved_copy)
                    .map_err(|e| RunDriverFailure::from(e.to_string()))?;
                std::fs::write(&root_copy, "reject completion write")
                    .map_err(|e| RunDriverFailure::from(e.to_string()))?;
                Err(RunDriverFailure::from("original physical failure"))
            })
            .await?;
        assert!(result.is_err());
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
        std::fs::remove_file(&root)?;
        std::fs::rename(&saved, &root)?;
        store.retry_run_settlement_debts().await?;
        store.retry_run_settlement_debts().await?;
        assert_eq!(executed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            store
                .unresolved_physical_owner_intents("cleanup-run")?
                .is_empty()
        );
        assert_eq!(
            store.get_run("cleanup-run")?.ok_or("run missing")?.status,
            TaskRunStatus::Failed
        );
        store.shutdown_run_drivers().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cancel_registered_before_start_preserves_owner_until_original_future_returns()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = std::sync::Arc::new(fresh()?);
        let _resource_scope = store.test_resource_scope();
        store.create_run(
            "before-start",
            &store.active_workspace_id(),
            "conversation",
            "message",
            DomainProfile::General,
            "goal",
            "task",
            AttendedMode::Attended,
        )?;
        store.transition_run("before-start", TaskRunStatus::Running)?;
        let cancel = echo_agent::agent::CancellationToken::new();
        let admission =
            store.reserve_run_driver_admission("before-start".to_string(), cancel.clone())?;
        let registration = store.register_observed_run_driver::<()>(
            admission,
            store.lease_active_workspace_generation()?,
        )?;
        assert!(
            store
                .unresolved_physical_owner_intents("before-start")?
                .is_empty()
        );
        let before = store.list_events("before-start", 0)?.len();
        assert!(store.request_cancel("before-start")?);
        assert!(cancel.is_cancelled());
        assert_eq!(
            store.get_run("before-start")?.ok_or("run missing")?.status,
            TaskRunStatus::Running
        );
        assert!(
            store
                .list_events("before-start", 0)?
                .iter()
                .skip(before)
                .all(|event| event.event_type != RuntimeEventKind::RunCancelled)
        );
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = count.clone();
        let result = registration
            .start(move |_owner| async move {
                assert!(cancel.is_cancelled());
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(RunDriverFailure::from(
                    "same physical owner acknowledged cancellation",
                ))
            })
            .await?;
        assert!(result.is_err());
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            store.get_run("before-start")?.ok_or("run missing")?.status,
            TaskRunStatus::Cancelled
        );
        store.shutdown_run_drivers().await?;
        Ok(())
    }

    #[test]
    fn known_completion_admission_clears_same_intent_without_relocking_run()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = std::sync::Arc::new(fresh()?);
        store.create_run(
            "lock-order",
            &store.active_workspace_id(),
            "conversation",
            "message",
            DomainProfile::General,
            "goal",
            "task",
            AttendedMode::Attended,
        )?;
        store.transition_run("lock-order", TaskRunStatus::Running)?;
        let mut first = PhysicalOwnerIntent {
            run_id: "lock-order".to_string(),
            owner_id: "original".to_string(),
            execution_id: None,
            workspace_id: store.active_workspace_id(),
            process_epoch: None,
            physical_terminal_observed: false,
        };
        store.begin_physical_owner_intent(&mut first)?;
        complete_with_original_receipt(&store, "lock-order")?;
        store.record_physical_owner_completion(&first)?;
        let mut next = PhysicalOwnerIntent {
            owner_id: "next".to_string(),
            ..first
        };
        store.begin_physical_owner_intent(&mut next)?;
        assert_eq!(
            store.unresolved_physical_owner_intents("lock-order")?,
            vec![next]
        );
        Ok(())
    }

    #[test]
    fn create_run_rejects_same_id_with_different_identity() -> Result<(), String> {
        let store = TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?;
        store
            .create_run(
                "same-run",
                &store.active_workspace_id(),
                "conversation-a",
                "root-a",
                DomainProfile::General,
                "goal-a",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        let duplicate = store.create_run(
            "same-run",
            &store.active_workspace_id(),
            "conversation-b",
            "root-b",
            DomainProfile::General,
            "goal-b",
            "task",
            AttendedMode::Attended,
        );
        assert!(duplicate.is_err_and(|error| error.to_string().contains("different immutable")));
        Ok(())
    }

    #[test]
    fn create_run_retry_remains_idempotent_after_goal_update() -> Result<(), String> {
        let store = TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?;
        store
            .create_run(
                "goal-run",
                &store.active_workspace_id(),
                "conversation",
                "root",
                DomainProfile::General,
                "goal A",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("goal-run", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .transition_run("goal-run", TaskRunStatus::Paused)
            .map_err(|error| error.to_string())?;
        store
            .update_run_goal(
                "goal-run",
                1,
                "goal B",
                "user refined goal",
                RunGoalActorSource::Cli,
            )
            .map_err(|error| error.to_string())?;

        let existing = store
            .create_run(
                "goal-run",
                &store.active_workspace_id(),
                "conversation",
                "root",
                DomainProfile::General,
                "goal A",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        assert_eq!(existing.goal, "goal B");
        assert_eq!(existing.goal_revision, 2);
        Ok(())
    }

    #[tokio::test]
    async fn dropped_waiter_shutdown_settles_run_and_releases_execution_receipt()
    -> Result<(), String> {
        let store = std::sync::Arc::new(
            TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?,
        );
        let _resource_scope = store.test_resource_scope();
        store
            .create_run(
                "dropped-waiter",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "settle dropped waiter",
                "",
                AttendedMode::Unattended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("dropped-waiter", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        let generation_lease = store
            .lease_active_workspace_generation()
            .map_err(|error| error.to_string())?;
        let cancel = echo_agent::agent::CancellationToken::new();
        let driver_cancel = cancel.clone();
        let admission = store
            .reserve_run_driver_admission("dropped-waiter".to_string(), cancel)
            .map_err(|error| error.to_string())?;
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dropped_for_driver = std::sync::Arc::clone(&dropped);
        let waiter = store
            .spawn_run_driver(
                admission,
                generation_lease,
                move |mut receipt_owner| async move {
                    receipt_owner
                        .retain(DropFlag(dropped_for_driver))
                        .map_err(|error| error.to_string())?;
                    driver_cancel.cancelled().await;
                    Err::<(), String>("driver cancelled during shutdown".to_string())
                },
            )
            .map_err(|error| error.to_string())?;
        drop(waiter);

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.shutdown_run_drivers(),
        )
        .await
        .map_err(|_| "TaskRun driver shutdown timed out".to_string())?
        .map_err(|error| error.to_string())?;
        let run = store
            .get_run("dropped-waiter")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "settled run disappeared".to_string())?;
        assert_eq!(run.status, TaskRunStatus::Cancelled);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_reporter_failure_is_published_once_to_all_waiters() -> Result<(), String> {
        let store = std::sync::Arc::new(
            TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?,
        );
        store.abort_next_run_driver_shutdown_reporter_for_test();

        let first_store = std::sync::Arc::clone(&store);
        let second_store = std::sync::Arc::clone(&store);
        let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(2), async move {
            tokio::join!(
                first_store.shutdown_run_drivers(),
                second_store.shutdown_run_drivers()
            )
        })
        .await
        .map_err(|_| "concurrent TaskRun shutdown waiters timed out".to_string())?;
        let first = first.err().ok_or_else(|| {
            "first shutdown waiter did not observe the reporter failure".to_string()
        })?;
        let second = second.err().ok_or_else(|| {
            "second shutdown waiter did not observe the reporter failure".to_string()
        })?;
        assert_eq!(first, second);
        assert!(
            first
                .driver_errors
                .iter()
                .any(|error| error.contains("shutdown reporter failed"))
        );

        let repeated = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.shutdown_run_drivers(),
        )
        .await
        .map_err(|_| "repeated TaskRun shutdown waiter timed out".to_string())?
        .err()
        .ok_or_else(|| "repeated shutdown waiter lost the reporter failure".to_string())?;
        assert_eq!(first, repeated);
        assert_eq!(store.active_run_driver_count()?, 0);
        assert_eq!(store.active_run_driver_receipt_count()?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn independent_run_drivers_release_only_their_exact_receipts() -> Result<(), String> {
        let store = std::sync::Arc::new(
            TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?,
        );
        let _resource_scope = store.test_resource_scope();
        store
            .create_run(
                "overlap",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "exact driver receipt",
                "",
                AttendedMode::Unattended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("overlap", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .transition_run("overlap", TaskRunStatus::Paused)
            .map_err(|error| error.to_string())?;

        store
            .create_run(
                "overlap-second",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "independent receipt",
                "",
                AttendedMode::Unattended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("overlap-second", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .transition_run("overlap-second", TaskRunStatus::Paused)
            .map_err(|error| error.to_string())?;
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel();
        let first_dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second_dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (first_tx, first_rx) = tokio::sync::oneshot::channel::<()>();
        let (second_tx, second_rx) = tokio::sync::oneshot::channel::<()>();
        let first_flag = std::sync::Arc::clone(&first_dropped);
        let first_admission = test_driver_admission(&store, "overlap")?;
        let first_waiter = store
            .spawn_run_driver(
                first_admission,
                store
                    .lease_active_workspace_generation()
                    .map_err(|error| error.to_string())?,
                move |mut receipt_owner| async move {
                    receipt_owner
                        .retain(DropFlag(first_flag))
                        .map_err(|error| error.to_string())?;
                    first_started_tx
                        .send(())
                        .map_err(|_| "first start observer closed".to_string())?;
                    first_rx.await.map_err(|error| error.to_string())
                },
            )
            .map_err(|error| error.to_string())?;
        first_started_rx.await.map_err(|error| error.to_string())?;
        let rejection = store
            .reserve_run_driver_admission(
                "overlap".to_string(),
                echo_agent::agent::CancellationToken::new(),
            )
            .err()
            .ok_or_else(|| "same unsettled run accepted a second physical owner".to_string())?;
        assert!(
            matches!(rejection, StoreError::RecoveryBlocked { run_id, .. } if run_id == "overlap")
        );
        let second_flag = std::sync::Arc::clone(&second_dropped);
        let second_admission = test_driver_admission(&store, "overlap-second")?;
        let second_waiter = store
            .spawn_run_driver(
                second_admission,
                store
                    .lease_active_workspace_generation()
                    .map_err(|error| error.to_string())?,
                move |mut receipt_owner| async move {
                    receipt_owner
                        .retain(DropFlag(second_flag))
                        .map_err(|error| error.to_string())?;
                    second_rx.await.map_err(|error| error.to_string())
                },
            )
            .map_err(|error| error.to_string())?;

        first_tx
            .send(())
            .map_err(|_| "first driver receiver closed".to_string())?;
        first_waiter.await.map_err(|error| error.to_string())??;
        assert!(first_dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!second_dropped.load(std::sync::atomic::Ordering::SeqCst));

        second_tx
            .send(())
            .map_err(|_| "second driver receiver closed".to_string())?;
        second_waiter.await.map_err(|error| error.to_string())??;
        assert!(second_dropped.load(std::sync::atomic::Ordering::SeqCst));
        store.wait_for_run_driver_idle("overlap").await;
        store.wait_for_run_driver_idle("overlap-second").await;
        assert!(!store.is_run_active("overlap"));
        assert!(!store.is_run_active("overlap-second"));
        store
            .shutdown_run_drivers()
            .await
            .map_err(|error| error.to_string())
    }

    #[test]
    fn overlapping_run_cancellation_tokens_release_in_any_order_and_cancel_together()
    -> Result<(), String> {
        let store = std::sync::Arc::new(
            TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?,
        );
        store
            .create_run(
                "cancel-overlap",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "cancel every active driver",
                "",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("cancel-overlap", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        let first = echo_agent::agent::CancellationToken::new();
        let second = echo_agent::agent::CancellationToken::new();
        let first_guard = store
            .register_run_cancellation("cancel-overlap", first.clone())
            .map_err(|error| error.to_string())?;
        let second_guard = store
            .register_run_cancellation("cancel-overlap", second.clone())
            .map_err(|error| error.to_string())?;
        assert!(
            store
                .request_pause("cancel-overlap")
                .map_err(|error| error.to_string())?
        );
        assert!(first.is_cancelled());
        assert!(second.is_cancelled());

        drop(first_guard);
        assert!(store.is_run_active("cancel-overlap"));
        drop(second_guard);
        assert!(!store.is_run_active("cancel-overlap"));

        let shared = echo_agent::agent::CancellationToken::new();
        let third_guard = store
            .register_run_cancellation("cancel-overlap", shared.clone())
            .map_err(|error| error.to_string())?;
        let fourth_guard = store
            .register_run_cancellation("cancel-overlap", shared)
            .map_err(|error| error.to_string())?;
        drop(fourth_guard);
        assert!(store.is_run_active("cancel-overlap"));
        drop(third_guard);
        assert!(!store.is_run_active("cancel-overlap"));
        Ok(())
    }

    #[tokio::test]
    async fn opaque_driver_context_rejects_forged_wrong_stale_and_cross_run_receipts()
    -> Result<(), String> {
        let store = std::sync::Arc::new(
            TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?,
        );
        let _resource_scope = store.test_resource_scope();
        for run_id in ["context-overlap", "context-second", "context-other"] {
            store
                .create_run(
                    run_id,
                    &store.active_workspace_id(),
                    "conversation",
                    "message",
                    DomainProfile::General,
                    "opaque driver execution context",
                    "",
                    AttendedMode::Unattended,
                )
                .map_err(|error| error.to_string())?;
            store
                .transition_run(run_id, TaskRunStatus::Running)
                .map_err(|error| error.to_string())?;
        }

        let (first_context_tx, first_context_rx) = std::sync::mpsc::sync_channel(1);
        let (finish_first_tx, finish_first_rx) = tokio::sync::oneshot::channel::<()>();
        let first_store = std::sync::Arc::clone(&store);
        let first_waiter = store
            .spawn_run_driver(
                test_driver_admission(&store, "context-overlap")?,
                store
                    .lease_active_workspace_generation()
                    .map_err(|error| error.to_string())?,
                move |receipt_owner| {
                    let context_sent = first_context_tx
                        .send(receipt_owner.execution_context_id())
                        .map_err(|_| "first context receiver closed".to_string());
                    async move {
                        context_sent?;
                        finish_first_rx.await.map_err(|error| error.to_string())?;
                        complete_with_original_receipt_async(&first_store, "context-overlap")
                            .await
                            .map_err(|error| error.to_string())
                    }
                },
            )
            .map_err(|error| error.to_string())?;
        let first_context = first_context_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|error| format!("first driver context was not published: {error}"))?;

        let second_store = store.clone();
        let (second_context_tx, second_context_rx) = std::sync::mpsc::sync_channel(1);
        let (finish_second_tx, finish_second_rx) = tokio::sync::oneshot::channel::<()>();
        let second_waiter = store
            .spawn_run_driver(
                test_driver_admission(&store, "context-second")?,
                store
                    .lease_active_workspace_generation()
                    .map_err(|error| error.to_string())?,
                move |receipt_owner| {
                    let context_sent = second_context_tx
                        .send(receipt_owner.execution_context_id())
                        .map_err(|_| "second context receiver closed".to_string());
                    async move {
                        context_sent?;
                        finish_second_rx.await.map_err(|error| error.to_string())?;
                        complete_with_original_receipt_async(&second_store, "context-second")
                            .await
                            .map_err(|error| error.to_string())
                    }
                },
            )
            .map_err(|error| error.to_string())?;
        let second_context = second_context_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|error| format!("second driver context was not published: {error}"))?;
        assert_ne!(first_context, second_context);

        let (other_context_tx, other_context_rx) = std::sync::mpsc::sync_channel(1);
        let (finish_other_tx, finish_other_rx) = tokio::sync::oneshot::channel::<()>();
        let other_store = std::sync::Arc::clone(&store);
        let other_waiter = store
            .spawn_run_driver(
                test_driver_admission(&store, "context-other")?,
                store
                    .lease_active_workspace_generation()
                    .map_err(|error| error.to_string())?,
                move |receipt_owner| {
                    let context_sent = other_context_tx
                        .send(receipt_owner.execution_context_id())
                        .map_err(|_| "other context receiver closed".to_string());
                    async move {
                        context_sent?;
                        finish_other_rx.await.map_err(|error| error.to_string())?;
                        complete_with_original_receipt_async(&other_store, "context-other")
                            .await
                            .map_err(|error| error.to_string())
                    }
                },
            )
            .map_err(|error| error.to_string())?;
        let other_context = other_context_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|error| format!("other driver context was not published: {error}"))?;

        let first_released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        store
            .retain_run_driver_receipt_from_context(
                "context-overlap",
                &first_context,
                DropFlag(std::sync::Arc::clone(&first_released)),
            )
            .map_err(|_| "first exact context was rejected".to_string())?;
        let second_released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        store
            .retain_run_driver_receipt_from_context(
                "context-second",
                &second_context,
                DropFlag(std::sync::Arc::clone(&second_released)),
            )
            .map_err(|_| "second exact context was rejected".to_string())?;

        for (label, run_id, context_id) in [
            (
                "forged sequential token",
                "context-overlap",
                "eko-task-driver:2".to_string(),
            ),
            (
                "wrong nonce",
                "context-overlap",
                format!("{first_context}-wrong"),
            ),
            (
                "cross-run context",
                "context-overlap",
                other_context.clone(),
            ),
        ] {
            let rejected_released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let rejected = store
                .retain_run_driver_receipt_from_context(
                    run_id,
                    &context_id,
                    DropFlag(std::sync::Arc::clone(&rejected_released)),
                )
                .err()
                .ok_or_else(|| format!("{label} unexpectedly retained a receipt"))?;
            drop(rejected);
            assert!(rejected_released.load(std::sync::atomic::Ordering::SeqCst));
        }
        assert_eq!(store.active_run_driver_receipt_count()?, 2);

        finish_first_tx
            .send(())
            .map_err(|_| "first driver receiver closed".to_string())?;
        first_waiter.await.map_err(|error| error.to_string())??;
        assert!(first_released.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!second_released.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(store.active_run_driver_receipt_count()?, 1);

        let stale_released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stale = store
            .retain_run_driver_receipt_from_context(
                "context-overlap",
                &first_context,
                DropFlag(std::sync::Arc::clone(&stale_released)),
            )
            .err()
            .ok_or_else(|| "stale driver context unexpectedly retained a receipt".to_string())?;
        drop(stale);
        assert!(stale_released.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!second_released.load(std::sync::atomic::Ordering::SeqCst));

        finish_second_tx
            .send(())
            .map_err(|_| "second driver receiver closed".to_string())?;
        second_waiter.await.map_err(|error| error.to_string())??;
        assert!(second_released.load(std::sync::atomic::Ordering::SeqCst));

        finish_other_tx
            .send(())
            .map_err(|_| "other driver receiver closed".to_string())?;
        other_waiter.await.map_err(|error| error.to_string())??;
        assert_eq!(store.active_run_driver_receipt_count()?, 0);
        store
            .shutdown_run_drivers()
            .await
            .map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn independent_driver_cleanup_failure_retains_only_its_exact_receipt()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("tasks");
        let blocked_root = temp.path().join("tasks-blocked");
        let store = std::sync::Arc::new(
            TaskRuntimeStore::new_in_memory_with_shadow_root(root.clone())
                .map_err(|error| error.to_string())?,
        );
        let _resource_scope = store.test_resource_scope();
        store
            .create_run(
                "overlap-abandon",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "exact abandoned driver receipt",
                "",
                AttendedMode::Unattended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("overlap-abandon", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;

        store
            .create_run(
                "independent-completed",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "independent completion",
                "",
                AttendedMode::Unattended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("independent-completed", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        let first_store = store.clone();
        let first_dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second_dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel::<()>();
        let (finish_first_tx, finish_first_rx) = tokio::sync::oneshot::channel::<()>();
        let first_flag = std::sync::Arc::clone(&first_dropped);
        let first_admission = test_driver_admission(&store, "overlap-abandon")?;
        let first_waiter = store
            .spawn_run_driver(
                first_admission,
                store
                    .lease_active_workspace_generation()
                    .map_err(|error| error.to_string())?,
                move |mut receipt_owner| async move {
                    receipt_owner
                        .retain(DropFlag(first_flag))
                        .map_err(|error| error.to_string())?;
                    first_started_tx
                        .send(())
                        .map_err(|_| "first driver start receiver closed".to_string())?;
                    finish_first_rx.await.map_err(|error| error.to_string())?;
                    complete_with_original_receipt_async(&first_store, "overlap-abandon")
                        .await
                        .map_err(|error| error.to_string())?;
                    std::fs::rename(&root, &blocked_root)
                        .map_err(|error| format!("block task root: {error}"))?;
                    std::fs::write(&root, b"block directory recreation")
                        .map_err(|error| format!("replace task root: {error}"))?;
                    Err::<(), String>("injected first driver failure".to_string())
                },
            )
            .map_err(|error| error.to_string())?;
        first_started_rx.await.map_err(|error| error.to_string())?;

        let second_flag = std::sync::Arc::clone(&second_dropped);
        let store_for_second = std::sync::Arc::clone(&store);
        let second_admission = test_driver_admission(&store, "independent-completed")?;
        let second_waiter = store
            .spawn_run_driver(
                second_admission,
                store
                    .lease_active_workspace_generation()
                    .map_err(|error| error.to_string())?,
                move |mut receipt_owner| async move {
                    receipt_owner
                        .retain(DropFlag(second_flag))
                        .map_err(|error| error.to_string())?;
                    complete_with_original_receipt_async(&store_for_second, "independent-completed")
                        .await
                        .map_err(|error| error.to_string())
                },
            )
            .map_err(|error| error.to_string())?;
        second_waiter.await.map_err(|error| error.to_string())??;
        assert!(second_dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!first_dropped.load(std::sync::atomic::Ordering::SeqCst));

        finish_first_tx
            .send(())
            .map_err(|_| "first driver receiver closed".to_string())?;
        let first_error = first_waiter
            .await
            .map_err(|error| error.to_string())?
            .err()
            .ok_or_else(|| "first driver failure was not reported".to_string())?;
        let original_io_error = std::fs::metadata(temp.path().join("tasks/state.sqlite"))
            .err()
            .ok_or_else(|| {
                "blocked original SQLite path unexpectedly remained readable".to_string()
            })?;
        assert!(
            first_error.contains("SQLite physical file changed")
                && first_error.contains(&original_io_error.to_string()),
            "actual first_error: {first_error}"
        );
        assert_eq!(store.active_run_driver_receipt_count()?, 1);
        let shutdown_error = store
            .shutdown_run_drivers()
            .await
            .err()
            .ok_or_else(|| "original first driver cleanup failure was hidden".to_string())?;
        assert!(shutdown_error.abandoned_settlements.is_empty());
        assert!(
            shutdown_error
                .driver_errors
                .iter()
                .any(|error| error.contains("overlap-abandon") && error.contains("owner"))
        );
        assert!(!first_dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(second_dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(store.active_run_driver_count()?, 1);
        {
            let supervisor = store
                .run_driver_supervisor
                .lock()
                .map_err(|_| "supervisor lock poisoned".to_string())?;
            assert_eq!(supervisor.uncertain_drivers.len(), 1);
            assert!(supervisor.settlement_debts.is_empty());
            let original = supervisor
                .uncertain_drivers
                .values()
                .next()
                .ok_or_else(|| "original completion-write owner missing".to_string())?;
            assert_eq!(original.intent.run_id, "overlap-abandon");
            assert!(original.physical_terminal_observed);
            assert!(!original.intent.physical_terminal_observed);
        }
        assert_eq!(store.active_run_driver_receipt_count()?, 1);

        std::fs::remove_file(temp.path().join("tasks")).map_err(|error| error.to_string())?;
        std::fs::rename(temp.path().join("tasks-blocked"), temp.path().join("tasks"))
            .map_err(|error| error.to_string())?;
        store
            .retry_run_settlement_debts()
            .await
            .map_err(|error| error.to_string())?;
        assert!(first_dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(second_dropped.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(store.active_run_driver_receipt_count()?, 0);
        let run = store
            .get_run("overlap-abandon")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "overlap run disappeared".to_string())?;
        assert_eq!(run.status, TaskRunStatus::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn exact_driver_releases_pool_before_memory_generation() -> Result<(), String> {
        let store = std::sync::Arc::new(
            TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?,
        );
        let _resource_scope = store.test_resource_scope();
        store
            .create_run(
                "lifo-receipts",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "release pool before memory",
                "",
                AttendedMode::Unattended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("lifo-receipts", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .transition_run("lifo-receipts", TaskRunStatus::Paused)
            .map_err(|error| error.to_string())?;

        let release_order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let memory_order = std::sync::Arc::clone(&release_order);
        let pool_order = std::sync::Arc::clone(&release_order);
        let admission = test_driver_admission(&store, "lifo-receipts")?;
        let waiter = store
            .spawn_run_driver(
                admission,
                store
                    .lease_active_workspace_generation()
                    .map_err(|error| error.to_string())?,
                move |mut receipt_owner| async move {
                    receipt_owner
                        .retain(ReleaseOrder(memory_order, "memory"))
                        .map_err(|error| error.to_string())?;
                    receipt_owner
                        .retain(ReleaseOrder(pool_order, "pool"))
                        .map_err(|error| error.to_string())?;
                    Ok::<(), String>(())
                },
            )
            .map_err(|error| error.to_string())?;
        waiter.await.map_err(|error| error.to_string())??;
        let observed = release_order
            .lock()
            .map_err(|_| "release order lock is poisoned".to_string())?
            .clone();
        assert_eq!(observed, ["pool", "memory"]);
        store
            .shutdown_run_drivers()
            .await
            .map_err(|error| error.to_string())
    }

    #[test]
    fn create_run_emits_run_created_event() -> Result<(), StoreError> {
        let s = fresh()?;
        let run = s.create_run(
            "r1",
            &s.active_workspace_id(),
            "c1",
            "m1",
            DomainProfile::AiCoding,
            "review runtime",
            "",
            AttendedMode::Attended,
        )?;
        assert_eq!(run.status, TaskRunStatus::Pending);
        let evs = s.list_events("r1", 0)?;
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].event_type, RuntimeEventKind::RunCreated);
        Ok(())
    }

    #[test]
    fn artifact_round_trip_preserves_path_and_metadata() -> std::result::Result<(), String> {
        let store = TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?;
        store
            .create_run(
                "artifact-run",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "artifact round trip",
                "",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        let artifact = Artifact {
            id: "artifact-1".to_string(),
            run_id: "artifact-run".to_string(),
            execution_id: None,
            kind: ArtifactKind::Trace,
            title: "Complete tool output".to_string(),
            path: Some("/tmp/tool-output.log".to_string()),
            metadata: serde_json::json!({
                "sha256": "abcdef",
                "retention": "conversation_or_30d",
            }),
        };
        store
            .add_artifact(&artifact)
            .map_err(|error| error.to_string())?;

        let artifacts = store
            .list_artifacts("artifact-run")
            .map_err(|error| error.to_string())?;
        let restored = artifacts
            .first()
            .ok_or_else(|| "artifact was not restored".to_string())?;
        assert_eq!(restored.path, artifact.path);
        assert_eq!(restored.metadata, artifact.metadata);
        Ok(())
    }

    #[test]
    fn transition_run_appends_status_event_atomically() -> Result<(), StoreError> {
        let s = fresh()?;
        s.create_run(
            "r1",
            &s.active_workspace_id(),
            "c1",
            "m1",
            DomainProfile::General,
            "g",
            "",
            AttendedMode::Attended,
        )?;
        let run = s.transition_run("r1", TaskRunStatus::Running)?;
        assert_eq!(run.status, TaskRunStatus::Running);
        let evs = s.list_events("r1", 0)?;
        // RunCreated + RunStatusChanged
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[1].event_type, RuntimeEventKind::RunStatusChanged);
        Ok(())
    }

    #[test]
    fn run_goal_update_rejects_stale_revision_without_an_event() -> Result<(), String> {
        let store = TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?;
        create_paused_run(&store, "goal-conflict").map_err(|error| error.to_string())?;
        let before = store
            .list_events("goal-conflict", 0)
            .map_err(|error| error.to_string())?
            .len();

        let error = store
            .update_run_goal(
                "goal-conflict",
                9,
                "revised goal",
                "explicit correction",
                RunGoalActorSource::Tui,
            )
            .err()
            .ok_or_else(|| "stale goal revision was accepted".to_string())?;
        assert!(matches!(error, StoreError::GoalConflict { .. }));
        assert_eq!(
            store
                .list_events("goal-conflict", 0)
                .map_err(|error| error.to_string())?
                .len(),
            before
        );
        Ok(())
    }

    #[test]
    fn illegal_transition_is_rejected_and_leaves_no_event() -> Result<(), StoreError> {
        let s = std::sync::Arc::new(fresh()?);
        s.create_run(
            "r1",
            &s.active_workspace_id(),
            "c1",
            "m1",
            DomainProfile::General,
            "g",
            "",
            AttendedMode::Attended,
        )?;
        // First transition to Running (was Pending → now legal).
        s.transition_run("r1", TaskRunStatus::Running)?;
        // Running → Completed is legal. Now test that Completed → Running is
        // illegal (terminal state → non-terminal is always rejected).
        let _before = s.list_events("r1", 0)?.len();
        complete_with_original_receipt(&s, "r1")?;
        let before_terminal = s.list_events("r1", 0)?.len();
        let err = s
            .transition_run("r1", TaskRunStatus::Running)
            .err()
            .ok_or_else(|| {
                StoreError::InvalidPlan("illegal transition unexpectedly succeeded".to_string())
            })?;
        assert!(matches!(err, StoreError::IllegalTransition { .. }));
        // No new event was appended — the tx rolled back.
        assert_eq!(s.list_events("r1", 0)?.len(), before_terminal);
        Ok(())
    }

    #[test]
    fn latest_run_for_conversation_orders_by_created_desc() -> Result<(), StoreError> {
        let s = fresh()?;
        s.create_run(
            "r1",
            &s.active_workspace_id(),
            "c1",
            "m1",
            DomainProfile::General,
            "g1",
            "",
            AttendedMode::Attended,
        )?;
        std::thread::sleep(std::time::Duration::from_millis(10));
        s.create_run(
            "r2",
            &s.active_workspace_id(),
            "c1",
            "m2",
            DomainProfile::General,
            "g2",
            "",
            AttendedMode::Attended,
        )?;
        let latest = s
            .latest_run_for_conversation("c1")?
            .ok_or_else(|| StoreError::RunNotFound("latest run for c1".to_string()))?;
        assert_eq!(latest.run_id, "r2");
        Ok(())
    }

    #[test]
    fn budget_update_requires_existing_continuation_and_preserves_policy() -> Result<(), StoreError>
    {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        assert!(
            store
                .update_run_continuation_budgets("r1", Some(100), Some(60))
                .is_err()
        );
        store.configure_run_continuation("r1", true, true, None, None)?;
        let updated = store.update_run_continuation_budgets("r1", Some(100), Some(60))?;
        assert_eq!(updated.token_budget, Some(100));
        assert_eq!(updated.time_budget_seconds, Some(60));
        assert!(updated.auto_resume_after_restart);
        assert!(
            store
                .update_run_continuation_budgets("r1", Some(0), None)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn lowering_budget_atomically_pauses_and_cancels_active_driver() -> Result<(), StoreError> {
        let store = std::sync::Arc::new(fresh()?);
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, true, None, None)?;
        assert!(matches!(
            store.claim_run_turn("r1", "turn-1", RunTurnOrigin::User, TurnVisibility::Visible)?,
            RunTurnClaimOutcome::Started(_)
        ));
        assert!(!store.account_run_turn_usage("r1", "turn-1", "usage-1", 40, 20)?);
        let token = echo_agent::agent::CancellationToken::new();
        let registration = store.register_run_cancellation("r1", token.clone())?;

        let updated = store.update_run_continuation_budgets("r1", Some(60), None)?;

        assert!(token.is_cancelled());
        assert_eq!(updated.token_budget, Some(60));
        assert_eq!(
            updated.pause.as_ref().map(|pause| pause.reason),
            Some(RunPauseReason::TokenBudget)
        );
        assert_eq!(
            store
                .get_run("r1")?
                .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?
                .status,
            TaskRunStatus::Paused
        );
        let budget_event = store
            .list_events("r1", 0)?
            .into_iter()
            .rev()
            .find(|event| event.event_type == RuntimeEventKind::RunContinuationConfigured)
            .ok_or_else(|| StoreError::InvalidPlan("budget event missing".to_string()))?;
        assert_eq!(
            budget_event
                .payload
                .get("pause_reason")
                .and_then(serde_json::Value::as_str),
            Some("token_budget")
        );
        drop(registration);
        Ok(())
    }

    #[test]
    fn cell_terminal_and_defer_race_cannot_leave_lost_wakeup() -> Result<(), String> {
        let store = std::sync::Arc::new(fresh().map_err(|error| error.to_string())?);
        seed_lightweight_run(&store).map_err(|error| error.to_string())?;
        store
            .configure_run_continuation("r1", true, false, None, None)
            .map_err(|error| error.to_string())?;
        store
            .record_background_cell_started(
                "r1",
                "cell-1",
                "cargo test",
                "hash",
                Some("turn-1"),
                None,
                Some("call-1"),
            )
            .map_err(|error| error.to_string())?;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

        let defer_store = store.clone();
        let defer_barrier = barrier.clone();
        let defer = std::thread::spawn(move || {
            defer_barrier.wait();
            defer_store.defer_continuation_for_active_cells("r1")
        });
        let terminal_store = store.clone();
        let terminal = std::thread::spawn(move || {
            barrier.wait();
            terminal_store.record_background_cell_finished(
                "r1",
                "cell-1",
                "cargo test",
                BackgroundCellPhase::Succeeded,
                Some(BackgroundCellTerminalCause::Exited),
                None,
                Some(0),
                BackgroundCellArtifactStatus::NotRequested,
                None,
                2,
                false,
                Some("ok"),
                None,
                None,
                Some("call-1"),
            )?;
            super::super::continuation::wake_deferred_when_runtime_quiet(&terminal_store, "r1");
            Ok::<(), StoreError>(())
        });

        defer
            .join()
            .map_err(|_| "defer thread panicked".to_string())?
            .map_err(|error| error.to_string())?;
        terminal
            .join()
            .map_err(|_| "terminal thread panicked".to_string())?
            .map_err(|error| error.to_string())?;
        let continuation = store
            .get_run_state("r1")
            .map_err(|error| error.to_string())?
            .and_then(|state| state.continuation)
            .ok_or_else(|| "continuation missing".to_string())?;
        assert!(!continuation.deferred);
        Ok(())
    }

    #[test]
    fn cell_terminal_retry_uses_the_exact_checkpointed_terminal_fact() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.record_background_cell_started(
            "r1",
            "cell-retry",
            "prepared name",
            "hash",
            None,
            None,
            Some("start-call"),
        )?;

        for _ in 0..2 {
            store.record_background_cell_finished(
                "r1",
                "cell-retry",
                "terminal name",
                BackgroundCellPhase::Succeeded,
                Some(BackgroundCellTerminalCause::Exited),
                None,
                Some(0),
                BackgroundCellArtifactStatus::NotRequested,
                None,
                2,
                false,
                Some("ok"),
                None,
                None,
                None,
            )?;
        }

        let cells = store.list_background_cells("r1")?;
        let cell = cells
            .iter()
            .find(|cell| cell.cell_id == "cell-retry")
            .ok_or_else(|| StoreError::InvalidPlan("terminal cell missing".to_string()))?;
        assert_eq!(cell.name, "terminal name");
        assert_eq!(cell.call_id, None);
        assert_eq!(cell.phase, BackgroundCellPhase::Succeeded);
        assert_eq!(
            store
                .list_events("r1", 0)?
                .iter()
                .filter(|event| {
                    event.event_type == RuntimeEventKind::BackgroundCellFinished
                        && event
                            .payload
                            .get("cell_id")
                            .and_then(serde_json::Value::as_str)
                            == Some("cell-retry")
                })
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn concurrent_run_turn_claim_has_one_authoritative_winner() -> Result<(), String> {
        let store = std::sync::Arc::new(fresh().map_err(|error| error.to_string())?);
        seed_lightweight_run(&store).map_err(|error| error.to_string())?;
        store
            .configure_run_continuation("r1", true, false, None, None)
            .map_err(|error| error.to_string())?;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
        let mut threads = Vec::new();
        for index in 0..16 {
            let store = store.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                store.claim_run_turn(
                    "r1",
                    &format!("turn-{index}"),
                    RunTurnOrigin::Continuation,
                    TurnVisibility::Internal,
                )
            }));
        }
        let mut started = Vec::new();
        let mut already_running = 0_usize;
        for thread in threads {
            let outcome = thread
                .join()
                .map_err(|_| "RunTurn claim thread panicked".to_string())?
                .map_err(|error| error.to_string())?;
            match outcome {
                RunTurnClaimOutcome::Started(summary) => started.push(summary),
                RunTurnClaimOutcome::NotSubmitted(
                    ContinuationNotSubmittedReason::AlreadyRunning,
                ) => already_running = already_running.saturating_add(1),
                other => return Err(format!("unexpected claim outcome: {other:?}")),
            }
        }
        assert_eq!(started.len(), 1);
        assert_eq!(already_running, 15);
        assert_eq!(started.first().map(|turn| turn.ordinal), Some(1));
        assert_eq!(
            store
                .get_run_state("r1")
                .map_err(|error| error.to_string())?
                .and_then(|state| state.continuation)
                .and_then(|state| state.active_turn)
                .map(|turn| turn.ordinal),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn run_turn_accounting_is_idempotent_and_rejects_cross_turn_events() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, Some(100), None)?;
        assert!(matches!(
            store.claim_run_turn("r1", "turn-1", RunTurnOrigin::User, TurnVisibility::Visible,)?,
            RunTurnClaimOutcome::Started(_)
        ));
        assert!(
            store
                .account_run_turn_usage("r1", "wrong-turn", "usage-1", 10, 20)
                .is_err()
        );
        assert!(
            store
                .record_run_turn_compaction("r1", "wrong-turn", "compact-1")
                .is_err()
        );
        assert!(
            store
                .finish_run_turn(
                    "r1",
                    RunTurnCompletion {
                        turn_id: "wrong-turn",
                        status: RunTurnStatus::Ended,
                        elapsed_seconds: 7,
                        final_message_id: None,
                        error_fingerprint: None,
                    },
                )
                .is_err()
        );
        assert!(!store.account_run_turn_usage("r1", "turn-1", "usage-1", 10, 20)?);
        assert!(!store.account_run_turn_usage("r1", "turn-1", "usage-1", 10, 20)?);
        store.record_run_turn_compaction("r1", "turn-1", "compact-1")?;
        store.record_run_turn_compaction("r1", "turn-1", "compact-1")?;
        let first = store.finish_run_turn(
            "r1",
            RunTurnCompletion {
                turn_id: "turn-1",
                status: RunTurnStatus::Ended,
                elapsed_seconds: 7,
                final_message_id: Some("message-1"),
                error_fingerprint: None,
            },
        )?;
        let replay = store.finish_run_turn(
            "r1",
            RunTurnCompletion {
                turn_id: "turn-1",
                status: RunTurnStatus::Failed,
                elapsed_seconds: 99,
                final_message_id: None,
                error_fingerprint: Some("must-not-overwrite"),
            },
        )?;
        assert_eq!(first, replay);
        assert_eq!(replay.tokens_used, 30);
        assert_eq!(replay.time_used_seconds, 7);
        assert_eq!(replay.compaction_count, 1);
        let last = replay
            .last_turn
            .ok_or_else(|| StoreError::InvalidPlan("finished RunTurn missing".to_string()))?;
        assert_eq!(last.input_tokens, 10);
        assert_eq!(last.output_tokens, 20);
        assert_eq!(last.compaction_count, 1);
        assert_eq!(last.status, RunTurnStatus::Ended);
        assert_eq!(last.final_message_id.as_deref(), Some("message-1"));
        assert!(matches!(
            store.claim_run_turn(
                "r1",
                "turn-1",
                RunTurnOrigin::Continuation,
                TurnVisibility::Internal,
            ),
            Err(StoreError::InvalidPlan(_))
        ));
        Ok(())
    }

    #[test]
    fn time_budget_stops_at_exact_boundary_and_cannot_be_bypassed_by_resume()
    -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, Some(7))?;
        assert!(matches!(
            store.claim_run_turn("r1", "turn-1", RunTurnOrigin::User, TurnVisibility::Visible)?,
            RunTurnClaimOutcome::Started(_)
        ));
        let state = store.finish_run_turn(
            "r1",
            RunTurnCompletion {
                turn_id: "turn-1",
                status: RunTurnStatus::Ended,
                elapsed_seconds: 7,
                final_message_id: None,
                error_fingerprint: None,
            },
        )?;
        assert_eq!(state.time_budget_seconds, Some(7));
        assert_eq!(state.time_used_seconds, 7);
        assert!(matches!(
            store.claim_run_turn(
                "r1",
                "turn-2",
                RunTurnOrigin::Continuation,
                TurnVisibility::Internal,
            )?,
            RunTurnClaimOutcome::NotSubmitted(ContinuationNotSubmittedReason::TimeBudgetExhausted)
        ));

        assert!(store.request_pause_with_reason(
            "r1",
            RunPauseReason::TimeBudget,
            Some("configured time budget exhausted"),
        )?);
        let error = store
            .resume_task_run("r1")
            .err()
            .ok_or_else(|| StoreError::InvalidPlan("resume unexpectedly succeeded".to_string()))?;
        assert!(error.to_string().contains("time budget"));
        Ok(())
    }

    #[test]
    fn one_hundred_turns_and_compactions_replay_without_double_accounting() -> Result<(), StoreError>
    {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        let initial_goal_sha256 = store
            .get_run("r1")?
            .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?
            .goal_sha256;
        store.configure_run_continuation("r1", true, false, None, None)?;
        for ordinal in 1..=100_u64 {
            let turn_id = format!("soak-turn-{ordinal}");
            assert!(matches!(
                store.claim_run_turn(
                    "r1",
                    &turn_id,
                    RunTurnOrigin::Continuation,
                    TurnVisibility::Internal,
                )?,
                RunTurnClaimOutcome::Started(_)
            ));
            let provider_event_id = format!("usage-{ordinal}");
            assert!(!store.account_run_turn_usage("r1", &turn_id, &provider_event_id, 1, 2,)?);
            assert!(!store.account_run_turn_usage("r1", &turn_id, &provider_event_id, 1, 2,)?);
            let compaction_event_id = format!("compact-{ordinal}");
            store.record_run_turn_compaction("r1", &turn_id, &compaction_event_id)?;
            store.record_run_turn_compaction("r1", &turn_id, &compaction_event_id)?;
            store.finish_run_turn(
                "r1",
                RunTurnCompletion {
                    turn_id: &turn_id,
                    status: RunTurnStatus::Ended,
                    elapsed_seconds: 1,
                    final_message_id: None,
                    error_fingerprint: None,
                },
            )?;
        }

        let events = store.list_events("r1", 0)?;
        let journal_sequence = events
            .last()
            .and_then(|event| u64::try_from(event.seq).ok())
            .ok_or_else(|| StoreError::InvalidPlan("replay sequence is unavailable".to_string()))?;
        let replayed = super::super::event_rebuild::fold_fixture_for_test(&events)
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))?
            .run_state_with_sequence(journal_sequence)
            .continuation
            .ok_or_else(|| StoreError::InvalidPlan("soak continuation missing".to_string()))?;
        assert_eq!(replayed.tokens_used, 300);
        assert_eq!(replayed.time_used_seconds, 100);
        assert_eq!(replayed.compaction_count, 100);
        assert_eq!(replayed.next_turn_ordinal, 101);
        assert!(replayed.active_turn.is_none());
        assert_eq!(
            store
                .get_run("r1")?
                .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?
                .goal_sha256,
            initial_goal_sha256
        );
        Ok(())
    }

    #[test]
    fn provider_retry_schedule_rebuilds_and_counts_across_fingerprints() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, None)?;
        let base = Utc::now() - chrono::Duration::hours(1);

        for (turn_id, fingerprint, expected_attempt, offset) in [
            ("retry-turn-1", "provider-a", 1_u32, 0_i64),
            ("retry-turn-2", "provider-a", 2_u32, 1_i64),
            ("retry-turn-3", "provider-b", 3_u32, 2_i64),
        ] {
            assert!(matches!(
                store.claim_run_turn(
                    "r1",
                    turn_id,
                    RunTurnOrigin::Continuation,
                    TurnVisibility::Internal,
                )?,
                RunTurnClaimOutcome::Started(_)
            ));
            store.finish_run_turn(
                "r1",
                RunTurnCompletion {
                    turn_id,
                    status: RunTurnStatus::Failed,
                    elapsed_seconds: 1,
                    final_message_id: None,
                    error_fingerprint: Some(fingerprint),
                },
            )?;
            let scheduled = store.schedule_provider_retry_at(
                "r1",
                fingerprint,
                base + chrono::Duration::seconds(offset),
            )?;
            assert_eq!(scheduled.state().attempt_count, expected_attempt);
            assert_eq!(scheduled.state().error_fingerprint, fingerprint);
        }

        let events = store.list_events("r1", 0)?;
        let journal_sequence = events
            .last()
            .and_then(|event| u64::try_from(event.seq).ok())
            .ok_or_else(|| StoreError::InvalidPlan("replay sequence is unavailable".to_string()))?;
        let replayed = super::super::event_rebuild::fold_fixture_for_test(&events)
            .map_err(|error| StoreError::InvalidPlan(error.to_string()))?
            .run_state_with_sequence(journal_sequence)
            .continuation
            .and_then(|state| state.provider_retry)
            .ok_or_else(|| StoreError::InvalidPlan("provider retry did not rebuild".to_string()))?;
        assert_eq!(replayed.attempt_count, 3);
        assert_eq!(replayed.error_fingerprint, "provider-b");
        assert_eq!(replayed.first_failure_at, base);
        assert_eq!(
            stable_provider_retry_delay_millis("r1", "provider-b", 1),
            stable_provider_retry_delay_millis("r1", "provider-b", 1)
        );
        Ok(())
    }

    #[test]
    fn provider_retry_claim_waits_then_success_clears_schedule() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, None)?;
        assert!(matches!(
            store.claim_run_turn(
                "r1",
                "failed-turn",
                RunTurnOrigin::Continuation,
                TurnVisibility::Internal,
            )?,
            RunTurnClaimOutcome::Started(_)
        ));
        store.finish_run_turn(
            "r1",
            RunTurnCompletion {
                turn_id: "failed-turn",
                status: RunTurnStatus::Failed,
                elapsed_seconds: 1,
                final_message_id: None,
                error_fingerprint: Some("provider-a"),
            },
        )?;
        store.schedule_provider_retry_at("r1", "provider-a", Utc::now())?;
        assert!(matches!(
            store.claim_run_turn(
                "r1",
                "too-early",
                RunTurnOrigin::Continuation,
                TurnVisibility::Internal,
            )?,
            RunTurnClaimOutcome::NotSubmitted(ContinuationNotSubmittedReason::ProviderRetryBackoff)
        ));

        let past = Utc::now() - chrono::Duration::hours(1);
        store.schedule_provider_retry_at("r1", "provider-b", past)?;
        assert!(matches!(
            store.claim_run_turn(
                "r1",
                "successful-retry",
                RunTurnOrigin::Continuation,
                TurnVisibility::Internal,
            )?,
            RunTurnClaimOutcome::Started(_)
        ));
        let state = store.finish_run_turn(
            "r1",
            RunTurnCompletion {
                turn_id: "successful-retry",
                status: RunTurnStatus::Ended,
                elapsed_seconds: 1,
                final_message_id: None,
                error_fingerprint: None,
            },
        )?;
        assert!(state.provider_retry.is_none());
        Ok(())
    }

    #[test]
    fn fifth_provider_failure_atomically_pauses_and_explicit_resume_resets_retry()
    -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, true, None, None)?;
        let base = Utc::now() - chrono::Duration::hours(1);
        for attempt in 1..=MAX_PROVIDER_RETRY_ATTEMPTS {
            let turn_id = format!("retry-exhaustion-{attempt}");
            assert!(matches!(
                store.claim_run_turn(
                    "r1",
                    &turn_id,
                    RunTurnOrigin::Continuation,
                    TurnVisibility::Internal,
                )?,
                RunTurnClaimOutcome::Started(_)
            ));
            store.finish_run_turn(
                "r1",
                RunTurnCompletion {
                    turn_id: &turn_id,
                    status: RunTurnStatus::Failed,
                    elapsed_seconds: 1,
                    final_message_id: None,
                    error_fingerprint: Some("provider-a"),
                },
            )?;
            let disposition = store.schedule_provider_retry_at(
                "r1",
                "provider-a",
                base + chrono::Duration::seconds(i64::from(attempt)),
            )?;
            assert_eq!(disposition.state().attempt_count, attempt);
        }
        let snapshot = store
            .get_run_state("r1")?
            .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?;
        assert_eq!(snapshot.run.status, TaskRunStatus::Paused);
        let continuation = snapshot
            .continuation
            .ok_or_else(|| StoreError::InvalidPlan("continuation missing".to_string()))?;
        assert!(
            continuation
                .provider_retry
                .as_ref()
                .is_some_and(|retry| retry.exhausted)
        );
        assert_eq!(
            continuation.pause.map(|pause| pause.reason),
            Some(RunPauseReason::ProviderUnavailable)
        );

        store.resume_task_run("r1")?;
        let resumed = store
            .get_run_state("r1")?
            .and_then(|snapshot| snapshot.continuation)
            .ok_or_else(|| StoreError::InvalidPlan("resumed continuation missing".to_string()))?;
        assert!(resumed.provider_retry.is_none());
        Ok(())
    }

    #[test]
    fn competing_user_resumes_have_one_cas_winner() -> Result<(), String> {
        let store = std::sync::Arc::new(fresh().map_err(|error| error.to_string())?);
        create_paused_run(&store, "race").map_err(|error| error.to_string())?;
        let snapshot = store
            .get_run_state("race")
            .map_err(|error| error.to_string())?
            .ok_or("paused run missing")?;
        let identity = TaskRunResumeIdentity::capture(&snapshot);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let mut threads = Vec::new();
        for _ in 0..2 {
            let store = store.clone();
            let identity = identity.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                store.resume_task_run_expected(&identity)
            }));
        }
        barrier.wait();
        let outcomes = threads
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .map_err(|_| "user resume thread panicked".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
        assert_eq!(
            outcomes.iter().filter(|outcome| outcome.is_err()).count(),
            1
        );
        assert_eq!(
            store
                .get_run("race")
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Running)
        );
        Ok(())
    }

    #[test]
    fn resume_task_run_transitions_paused_to_running() -> Result<(), String> {
        let s = fresh().map_err(|error| error.to_string())?;
        seed_lightweight_run(&s).map_err(|error| error.to_string())?;
        // Simulate user interrupt: Running -> Paused.
        s.transition_run("r1", TaskRunStatus::Paused)
            .map_err(|error| error.to_string())?;
        let run = s
            .get_run("r1")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "resumable TaskRun missing".to_string())?;
        assert_eq!(run.status, TaskRunStatus::Paused);

        // Resume: Paused -> Running.
        let run = s.resume_task_run("r1").map_err(|error| error.to_string())?;
        assert_eq!(run.status, TaskRunStatus::Running);

        // Event log contains the Paused and Running transitions.
        let evs = s.list_events("r1", 0).map_err(|error| error.to_string())?;
        let status_changes: Vec<_> = evs
            .iter()
            .filter(|e| e.event_type == RuntimeEventKind::RunStatusChanged)
            .collect();
        assert!(status_changes.len() >= 2);
        assert_eq!(
            last_frame_event_types(&s, "r1")?,
            [
                "run_status_changed",
                "run_pause_reason_changed",
                "run_continuation_resumed",
            ]
        );
        Ok(())
    }

    #[test]
    fn expected_resume_and_run_turn_claim_commit_in_one_frame() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, None)?;
        store.request_pause("r1")?;
        let expected = TaskRunResumeIdentity::capture(
            &store
                .get_run_state("r1")?
                .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?,
        );
        let before_events = store.list_events("r1", 0)?.len();
        assert!(
            store
                .resume_and_claim_run_turn_expected(
                    &expected,
                    "invalid-origin-turn",
                    RunTurnOrigin::Continuation,
                    TurnVisibility::Internal,
                )
                .is_err()
        );
        assert_eq!(store.list_events("r1", 0)?.len(), before_events);

        assert!(matches!(
            store.resume_and_claim_run_turn_expected(
                &expected,
                "resume-turn",
                RunTurnOrigin::Resume,
                TurnVisibility::Visible,
            )?,
            RunTurnClaimOutcome::Started(ref turn) if turn.turn_id == "resume-turn"
        ));
        assert_eq!(
            last_frame_event_types(&store, "r1").map_err(StoreError::InvalidPlan)?,
            [
                "run_status_changed",
                "run_pause_reason_changed",
                "run_continuation_resumed",
                "run_turn_started",
            ]
        );
        assert_eq!(
            store
                .get_run("r1")?
                .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?
                .status,
            TaskRunStatus::Running
        );
        Ok(())
    }

    #[test]
    fn expected_resume_allows_only_execution_path_diagnostic_suffix() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, None)?;
        store.request_pause("r1")?;
        let expected = TaskRunResumeIdentity::capture(
            &store
                .get_run_state("r1")?
                .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?,
        );
        store.record_execution_path("r1", "formal_plan")?;

        assert!(matches!(
            store.resume_and_claim_run_turn_expected(
                &expected,
                "diagnostic-race-resume",
                RunTurnOrigin::Resume,
                TurnVisibility::Visible,
            )?,
            RunTurnClaimOutcome::Started(ref turn)
                if turn.turn_id == "diagnostic-race-resume"
        ));
        Ok(())
    }

    #[test]
    fn expected_resume_sequence_rejects_status_attachment_and_continuation_aba()
    -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, None)?;
        store.request_pause("r1")?;
        let first = store
            .get_run_state("r1")?
            .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?;
        let status_epoch = TaskRunResumeIdentity::capture(&first);
        store.resume_task_run_expected(&status_epoch)?;
        store.request_pause("r1")?;
        let before_status_retry = store.list_events("r1", 0)?.len();
        assert!(store.resume_task_run_expected(&status_epoch).is_err());
        assert_eq!(store.list_events("r1", 0)?.len(), before_status_retry);

        let attachment_epoch = TaskRunResumeIdentity::capture(
            &store
                .get_run_state("r1")?
                .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?,
        );
        store.set_run_attachments(
            "r1",
            &[crate::attachments::AttachmentRef {
                path: std::path::PathBuf::from("/tmp/resume-epoch.txt"),
                name: "resume-epoch.txt".to_string(),
                mime_type: "text/plain".to_string(),
                source: crate::types::AttachmentSource::default(),
            }],
        )?;
        let before_attachment_retry = store.list_events("r1", 0)?.len();
        assert!(store.resume_task_run_expected(&attachment_epoch).is_err());
        assert_eq!(store.list_events("r1", 0)?.len(), before_attachment_retry);

        let continuation_epoch = TaskRunResumeIdentity::capture(
            &store
                .get_run_state("r1")?
                .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?,
        );
        store.configure_run_continuation("r1", true, false, Some(100), None)?;
        let before_continuation_retry = store.list_events("r1", 0)?.len();
        assert!(store.resume_task_run_expected(&continuation_epoch).is_err());
        assert_eq!(store.list_events("r1", 0)?.len(), before_continuation_retry);
        Ok(())
    }

    #[test]
    fn idle_long_horizon_run_accepts_pause_resume_and_cancel() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, None)?;
        for ordinal in 1..=3 {
            let turn_id = format!("turn-{ordinal}");
            assert!(matches!(
                store.claim_run_turn(
                    "r1",
                    &turn_id,
                    RunTurnOrigin::Continuation,
                    TurnVisibility::Internal,
                )?,
                RunTurnClaimOutcome::Started(_)
            ));
            store.finish_run_turn(
                "r1",
                RunTurnCompletion {
                    turn_id: &turn_id,
                    status: RunTurnStatus::Ended,
                    elapsed_seconds: 1,
                    final_message_id: None,
                    error_fingerprint: None,
                },
            )?;
        }
        assert_eq!(
            store
                .get_run_state("r1")?
                .and_then(|state| state.continuation)
                .and_then(|state| state.blocker_audit)
                .map(|audit| audit.consecutive_turns),
            Some(3)
        );

        assert!(store.request_pause("r1")?);
        let paused = store
            .get_run_state("r1")?
            .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?;
        assert_eq!(paused.run.status, TaskRunStatus::Paused);
        assert_eq!(
            paused
                .continuation
                .as_ref()
                .and_then(|state| state.pause.as_ref())
                .map(|pause| pause.reason),
            Some(RunPauseReason::User)
        );

        assert_eq!(store.resume_task_run("r1")?.status, TaskRunStatus::Running);
        assert!(
            store
                .get_run_state("r1")?
                .and_then(|state| state.continuation)
                .and_then(|state| state.blocker_audit)
                .is_none()
        );
        assert!(store.request_cancel("r1")?);
        assert_eq!(
            store
                .get_run("r1")?
                .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?
                .status,
            TaskRunStatus::Cancelled
        );
        Ok(())
    }

    #[test]
    fn physical_owner_metadata_preserves_business_progress_fingerprint() -> Result<(), StoreError> {
        // Classification-only event stream, not physical-execution proof. The
        // real shared-driver three-turn regression exercises actual ownership.
        let event = |sequence, kind, payload| {
            RuntimeJournalEvent::for_append("progress-run", None, kind, payload)
                .project(sequence)
                .map_err(|sequence| {
                    StoreError::InvalidPlan(format!("fixture sequence overflow: {sequence}"))
                })
        };
        let mut events = vec![
            event(
                1,
                RuntimeEventKind::ToolStarted,
                serde_json::json!({"call_id":"original-call"}),
            )?,
            event(
                2,
                RuntimeEventKind::RunTurnStarted,
                serde_json::json!({"turn_id":"turn"}),
            )?,
        ];
        let original_progress = run_progress_fingerprint(&events);
        let intent = PhysicalOwnerIntent {
            run_id: "progress-run".to_string(),
            owner_id: "original-owner".to_string(),
            execution_id: None,
            workspace_id: "workspace".to_string(),
            process_epoch: None,
            physical_terminal_observed: false,
        };
        let completed = PhysicalOwnerIntent {
            physical_terminal_observed: true,
            ..intent.clone()
        };
        for (sequence, kind, owner) in [
            (3, RuntimeEventKind::RecoveryBlocked, &intent),
            (4, RuntimeEventKind::RecoveryBlocked, &completed),
            (5, RuntimeEventKind::RecoveryResolved, &completed),
        ] {
            events.push(event(
                sequence,
                kind,
                serde_json::json!({"physical_owner_intent":owner}),
            )?);
            assert_eq!(run_progress_fingerprint(&events), original_progress);
            assert!(!run_turn_made_progress(&events, "turn"));
        }
        // 恢复记账本身不算业务进展，即使没有 physical_owner_intent 字段。
        for (kind, payload) in [
            (
                RuntimeEventKind::RecoveryBlocked,
                serde_json::json!({"call_id":"original-call","reason":"tool outcome requires recovery"}),
            ),
            (
                RuntimeEventKind::RecoveryResolved,
                serde_json::json!({"call_id":"original-call","decision":"retry"}),
            ),
        ] {
            let mut progressed = events.clone();
            progressed.push(event(6, kind, payload)?);
            assert_eq!(run_progress_fingerprint(&progressed), original_progress);
            assert!(!run_turn_made_progress(&progressed, "turn"));
        }
        let directory =
            tempfile::tempdir().map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        let path = directory.path().join("actual-progress.txt");
        let bytes = "真实业务产物进展🧭".as_bytes();
        std::fs::write(&path, bytes).map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        assert_eq!(
            std::fs::read(&path).map_err(|error| StoreError::InvalidPlan(error.to_string()))?,
            bytes
        );
        let sha256 = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(bytes));
        // 真实完成/产物对照仍推进指纹，不能因同样携带 owner 字段而被排除。
        for (kind, payload) in [
            (
                RuntimeEventKind::ToolCompleted,
                serde_json::json!({"call_id":"original-call","physical_owner_intent":completed}),
            ),
            (
                RuntimeEventKind::ArtifactProduced,
                serde_json::json!({"artifact":{"id":"original-artifact","run_id":"progress-run","kind":"trace","title":"实际产物","path":path,"metadata":{"sha256":sha256}}}),
            ),
        ] {
            let mut progressed = events.clone();
            progressed.push(event(6, kind, payload)?);
            assert_eq!(
                run_progress_fingerprint(&progressed),
                format!("6:{}", kind.as_str())
            );
            assert!(run_turn_made_progress(&progressed, "turn"));
        }
        Ok(())
    }

    #[test]
    fn boot_recovery_settles_planless_conversation_turn_without_deadlock() -> Result<(), String> {
        let store = std::sync::Arc::new(fresh().map_err(|error| error.to_string())?);
        store
            .create_run_with_profile(
                "taskrun:conversation-before-restart",
                &store.active_workspace_id(),
                "conversation-before-restart",
                "conversation-before-restart",
                DomainProfile::General,
                "answer the user",
                "agent_task_plan",
                AttendedMode::Attended,
                TaskRunExecutionProfile::conversation_turn(),
            )
            .map_err(|error| error.to_string())?;
        store
            .configure_run_continuation(
                "taskrun:conversation-before-restart",
                true,
                false,
                None,
                None,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run(
                "taskrun:conversation-before-restart",
                TaskRunStatus::Running,
            )
            .map_err(|error| error.to_string())?;
        store
            .claim_run_turn(
                "taskrun:conversation-before-restart",
                "conversation-before-restart",
                RunTurnOrigin::User,
                TurnVisibility::Visible,
            )
            .map_err(|error| error.to_string())?;
        store
            .record_background_cell_started(
                "taskrun:conversation-before-restart",
                "conversation-cell",
                "long-running command",
                "command-hash",
                Some("conversation-before-restart"),
                None,
                Some("conversation-call"),
            )
            .map_err(|error| error.to_string())?;

        let recovery_store = store.clone();
        let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
        let _recovery = std::thread::spawn(move || {
            let _sent = result_tx.send(recovery_store.recover_incomplete());
        });
        let recovered = result_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .map_err(|error| format!("planless conversation recovery did not settle: {error}"))?
            .map_err(|error| error.to_string())?;
        assert_eq!(recovered, 1);
        let snapshot = store
            .get_run_state("taskrun:conversation-before-restart")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "recovered conversation run disappeared".to_string())?;
        assert_eq!(snapshot.run.status, TaskRunStatus::Interrupted);
        assert!(
            snapshot
                .continuation
                .as_ref()
                .is_some_and(|continuation| continuation.active_turn.is_none())
        );
        let cell = snapshot
            .background_cells
            .first()
            .ok_or_else(|| "recovered conversation cell disappeared".to_string())?;
        assert_eq!(cell.phase, BackgroundCellPhase::Failed);
        assert_eq!(
            cell.terminal_cause,
            Some(BackgroundCellTerminalCause::Interrupted)
        );
        Ok(())
    }

    #[test]
    fn cold_ownerless_run_is_interrupted_and_requires_new_run() -> Result<(), String> {
        let store = fresh().map_err(|error| error.to_string())?;
        store
            .create_run_with_profile(
                "direct-run-before-restart",
                &store.active_workspace_id(),
                "background:direct-before-restart",
                "",
                DomainProfile::General,
                "complete direct read-only work",
                "agent_autonomous",
                AttendedMode::Unattended,
                TaskRunExecutionProfile::long_running(),
            )
            .map_err(|error| error.to_string())?;
        store
            .configure_run_continuation("direct-run-before-restart", true, true, None, None)
            .map_err(|error| error.to_string())?;
        store
            .transition_run("direct-run-before-restart", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;

        let store = std::sync::Arc::new(store);
        let recovery_store = store.clone();
        let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
        let _recovery = std::thread::spawn(move || {
            let _sent = result_tx.send(recovery_store.recover_incomplete());
        });
        let recovered = result_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .map_err(|error| format!("planless orchestrated recovery did not settle: {error}"))?
            .map_err(|error| error.to_string())?;
        assert_eq!(recovered, 1);
        let snapshot = store
            .get_run_state("direct-run-before-restart")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "recovered orchestrated run disappeared".to_string())?;
        assert_eq!(snapshot.run.status, TaskRunStatus::Interrupted);
        assert!(store.resume_task_run("direct-run-before-restart").is_err());
        let identity = TaskRunResumeIdentity::capture(&snapshot);
        assert!(store.resume_task_run_expected(&identity).is_err());
        Ok(())
    }

    #[test]
    fn boot_recovery_rejects_finished_metadata_without_original_result() -> Result<(), String> {
        let store = fresh().map_err(|error| error.to_string())?;
        store
            .create_run_with_profile(
                "taskrun:finished-before-settlement",
                &store.active_workspace_id(),
                "finished-before-settlement",
                "finished-before-settlement",
                DomainProfile::General,
                "answer the user",
                "agent_task_plan",
                AttendedMode::Attended,
                TaskRunExecutionProfile::conversation_turn(),
            )
            .map_err(|error| error.to_string())?;
        store
            .configure_run_continuation(
                "taskrun:finished-before-settlement",
                true,
                false,
                None,
                None,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("taskrun:finished-before-settlement", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .claim_run_turn(
                "taskrun:finished-before-settlement",
                "finished-before-settlement",
                RunTurnOrigin::User,
                TurnVisibility::Visible,
            )
            .map_err(|error| error.to_string())?;
        store
            .finish_run_turn(
                "taskrun:finished-before-settlement",
                RunTurnCompletion {
                    turn_id: "finished-before-settlement",
                    status: RunTurnStatus::Ended,
                    elapsed_seconds: 1,
                    final_message_id: Some("answer-1"),
                    error_fingerprint: None,
                },
            )
            .map_err(|error| error.to_string())?;

        assert_eq!(
            store
                .recover_incomplete()
                .map_err(|error| error.to_string())?,
            1
        );
        let snapshot = store
            .get_run_state("taskrun:finished-before-settlement")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "settlement-debt run disappeared".to_string())?;
        assert_eq!(snapshot.run.status, TaskRunStatus::Interrupted);
        assert!(
            snapshot
                .continuation
                .is_some_and(|continuation| continuation.active_turn.is_none())
        );
        assert!(
            store
                .direct_run_result("taskrun:finished-before-settlement")
                .map_err(|error| error.to_string())?
                .is_none(),
            "RunTurn结束元数据不能补造原Driver结果"
        );
        assert!(
            store
                .transition_run(
                    "taskrun:finished-before-settlement",
                    TaskRunStatus::Completed
                )
                .is_err(),
            "恢复不得绕过真实结果门禁"
        );
        Ok(())
    }

    #[test]
    fn boot_recovery_preserves_original_conversation_result_after_cold_reopen()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let run_id = "taskrun:real-result-before-restart";
        let store = std::sync::Arc::new(TaskRuntimeStore::new_in_memory_with_shadow_root(
            directory.path(),
        )?);
        store.create_run_with_profile(
            run_id,
            &store.active_workspace_id(),
            "original-conversation",
            "original-root-message",
            DomainProfile::General,
            "answer the original user",
            "agent_task_plan",
            AttendedMode::Attended,
            TaskRunExecutionProfile::conversation_turn(),
        )?;
        store.transition_run(run_id, TaskRunStatus::Running)?;
        complete_with_original_receipt(&store, run_id)?;
        let result = store
            .direct_run_result(run_id)?
            .ok_or("original Driver result missing")?;
        assert_eq!(result.status, RunTurnStatus::Ended);
        assert_eq!(
            result.final_answer.as_deref(),
            Some("original accepted answer")
        );
        let terminal = store
            .shadow
            .current_direct_result(run_id, &result.turn_id)?
            .ok_or("original terminal current row missing")?;
        assert_eq!(
            terminal
                .payload
                .pointer("/direct_result/source")
                .and_then(serde_json::Value::as_str),
            Some("native")
        );
        let source_id = terminal
            .payload
            .pointer("/direct_result/event_id")
            .and_then(serde_json::Value::as_str)
            .ok_or("original native source pointer missing")?
            .to_string();
        let source = store
            .shadow
            .current_native_fact(run_id, &source_id)?
            .ok_or("original native result source missing")?;
        let envelope = super::super::terminal_records::native_envelope(&source)?;
        assert_eq!(envelope.turn_id.as_str(), result.turn_id);
        assert_eq!(
            envelope.message_id.as_ref().map(|id| id.as_str()),
            result.final_message_id.as_deref()
        );
        assert!(matches!(
            envelope.payload,
            echo_agent::agent::AgentEvent::FinalAnswer(ref answer)
                if Some(answer.as_str()) == result.final_answer.as_deref()
        ));
        let before = serde_json::to_value(store.get_run_state(run_id)?)?;
        let source_before = serde_json::to_value(&source)?;
        let events_before = serde_json::to_value(store.list_events(run_id, 0)?)?;
        assert_eq!(
            store.get_run(run_id)?.map(|run| run.status),
            Some(TaskRunStatus::Completed)
        );
        drop(store);

        let reopened = TaskRuntimeStore::new_in_memory_with_shadow_root(directory.path())?;
        assert_eq!(reopened.recover_incomplete()?, 0);
        assert_eq!(reopened.direct_run_result(run_id)?, Some(result));
        assert_eq!(
            serde_json::to_value(reopened.get_run_state(run_id)?)?,
            before
        );
        assert_eq!(
            serde_json::to_value(reopened.shadow.current_native_fact(run_id, &source_id)?)?,
            serde_json::json!(source_before)
        );
        assert_eq!(
            serde_json::to_value(reopened.list_events(run_id, 0)?)?,
            events_before
        );
        assert_eq!(reopened.recover_incomplete()?, 0);
        assert_eq!(
            serde_json::to_value(reopened.list_events(run_id, 0)?)?,
            events_before
        );
        Ok(())
    }

    #[test]
    fn boot_recovery_failure_keeps_running_marker_and_is_retryable()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, None)?;
        assert!(matches!(
            store.claim_run_turn(
                "r1",
                "original-turn",
                RunTurnOrigin::User,
                TurnVisibility::Visible
            )?,
            RunTurnClaimOutcome::Started(_)
        ));
        store.account_run_turn_usage("r1", "original-turn", "original-provider-event", 40, 2)?;
        let before = serde_json::to_value(store.get_run_state("r1")?)?;
        let events_before = serde_json::to_value(store.list_events("r1", 0)?)?;
        let storage_before = recovery_storage_counts(&store)?;
        store.fail_next_recovery_commit_for_test();

        assert!(matches!(
            store.recover_incomplete(),
            Err(StoreError::InvalidPlan(message))
                if message == "injected recovery commit failure before original SQL transaction"
        ));
        assert_eq!(
            serde_json::to_value(store.list_events("r1", 0)?)?,
            events_before
        );
        assert_eq!(serde_json::to_value(store.get_run_state("r1")?)?, before);
        assert_eq!(recovery_storage_counts(&store)?, storage_before);
        assert_eq!(
            store.get_run("r1")?.map(|run| run.status),
            Some(TaskRunStatus::Running)
        );
        let current = store
            .get_run_state("r1")?
            .ok_or("original current state missing")?;
        let continuation = current
            .continuation
            .ok_or("original continuation missing")?;
        assert_eq!(
            continuation
                .active_turn
                .as_ref()
                .map(|turn| turn.turn_id.as_str()),
            Some("original-turn")
        );
        assert_eq!(continuation.tokens_used, 42);

        assert_eq!(store.recover_incomplete()?, 1);
        assert_eq!(
            store.get_run("r1")?.map(|run| run.status),
            Some(TaskRunStatus::Interrupted)
        );
        let settled = store
            .get_run_state("r1")?
            .ok_or("recovered state missing")?;
        let continuation = settled
            .continuation
            .ok_or("recovered continuation missing")?;
        assert!(continuation.active_turn.is_none());
        assert_eq!(continuation.tokens_used, 42);
        assert_eq!(
            continuation.last_turn.as_ref().map(|turn| turn.status),
            Some(RunTurnStatus::Failed)
        );
        assert_eq!(store.recover_incomplete()?, 0);
        Ok(())
    }

    #[test]
    fn boot_recovery_repairs_projection_after_atomic_event_commit()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, None)?;
        assert!(matches!(
            store.claim_run_turn(
                "r1",
                "original-turn",
                RunTurnOrigin::User,
                TurnVisibility::Visible
            )?,
            RunTurnClaimOutcome::Started(_)
        ));
        store.fail_next_recovery_projection_for_test();

        assert!(matches!(
            store.recover_incomplete(),
            Err(StoreError::Shadow(
                ShadowError::CommittedProjectionDegraded { .. }
            ))
        ));
        let authoritative = store
            .get_run_state("r1")?
            .ok_or("committed recovery current missing")?;
        assert_eq!(authoritative.run.status, TaskRunStatus::Interrupted);
        let continuation = authoritative
            .continuation
            .ok_or("recovered continuation missing")?;
        assert!(continuation.active_turn.is_none());
        assert_eq!(
            continuation.last_turn.as_ref().map(|turn| turn.status),
            Some(RunTurnStatus::Failed)
        );
        assert_eq!(
            continuation
                .last_turn
                .as_ref()
                .and_then(|turn| turn.error_fingerprint.as_deref()),
            Some("process_interrupted")
        );
        assert!(continuation.pause.is_none());
        let after_commit = serde_json::to_value(store.get_run_state("r1")?)?;
        let events_after_commit = serde_json::to_value(store.list_events("r1", 0)?)?;
        assert_eq!(
            store
                .list_events("r1", 0)?
                .iter()
                .filter(|event| boot_recovery_payload(event).is_some())
                .count(),
            1
        );

        assert_eq!(store.recover_incomplete()?, 0);
        assert_eq!(
            serde_json::to_value(store.get_run_state("r1")?)?,
            after_commit
        );
        assert_eq!(
            serde_json::to_value(store.list_events("r1", 0)?)?,
            events_after_commit
        );
        assert_eq!(
            store.get_run("r1")?.map(|run| run.status),
            Some(TaskRunStatus::Interrupted)
        );
        Ok(())
    }

    fn boot_recovery_payload(event: &RuntimeTaskEvent) -> Option<&serde_json::Value> {
        event.payload.get("recovery").filter(|recovery| {
            recovery.get("kind").and_then(serde_json::Value::as_str) == Some("boot_recovery")
        })
    }

    fn recovery_storage_counts(store: &TaskRuntimeStore) -> echo_agent::error::Result<[i64; 6]> {
        let database = store.sqlite_database().ok_or_else(|| {
            echo_agent::error::ReactError::Other("original recovery SQL owner missing".into())
        })?;
        database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT (SELECT count(*) FROM echo_agent_task_run),
                        (SELECT count(*) FROM echo_agent_task_record),
                        (SELECT count(*) FROM echo_agent_task_operation_receipt),
                        (SELECT count(*) FROM echo_agent_content_blob),
                        (SELECT count(*) FROM echo_agent_content_hash_window),
                        (SELECT count(*) FROM echo_agent_metadata_node)",
                    [],
                    |row| {
                        Ok([
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ])
                    },
                )
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })
    }

    #[test]
    fn boot_recovery_closes_orphan_turn_and_records_interruption() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.configure_run_continuation("r1", true, false, None, None)?;
        assert!(matches!(
            store.claim_run_turn(
                "r1",
                "turn-before-restart",
                RunTurnOrigin::User,
                TurnVisibility::Visible,
            )?,
            RunTurnClaimOutcome::Started(_)
        ));
        store.account_run_turn_usage("r1", "turn-before-restart", "usage-1", 40, 2)?;

        assert_eq!(store.recover_incomplete()?, 1);
        let state = store
            .get_run_state("r1")?
            .and_then(|state| state.continuation)
            .ok_or_else(|| StoreError::InvalidPlan("continuation missing".to_string()))?;
        assert!(state.active_turn.is_none());
        assert_eq!(state.tokens_used, 42);
        assert_eq!(
            state.last_turn.as_ref().map(|turn| turn.status),
            Some(RunTurnStatus::Failed)
        );
        assert_eq!(
            state
                .last_turn
                .as_ref()
                .and_then(|turn| turn.error_fingerprint.as_deref()),
            Some("process_interrupted")
        );
        assert!(state.pause.is_none());
        assert_eq!(
            store
                .get_run("r1")?
                .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?
                .status,
            TaskRunStatus::Interrupted
        );
        Ok(())
    }

    #[test]
    fn boot_recovery_closes_orphan_cell_without_replaying_it() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.record_background_cell_started(
            "r1",
            "orphan-cell",
            "cargo test --workspace",
            "command-hash",
            Some("turn-before-restart"),
            None,
            Some("call-before-restart"),
        )?;

        assert_eq!(store.recover_incomplete()?, 1);
        let cells = store.list_background_cells("r1")?;
        let cell = cells
            .iter()
            .find(|cell| cell.cell_id == "orphan-cell")
            .ok_or_else(|| StoreError::InvalidPlan("orphan cell was not rebuilt".to_string()))?;
        assert_eq!(cell.phase, BackgroundCellPhase::Failed);
        assert_eq!(
            cell.terminal_cause,
            Some(BackgroundCellTerminalCause::Interrupted)
        );
        assert!(!cell.is_active());
        let recovered_cell_count = store
            .list_events("r1", 0)?
            .iter()
            .filter(|event| {
                boot_recovery_payload(event)
                    .and_then(|recovery| recovery.get("cells"))
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|cells| {
                        cells.iter().any(|cell| {
                            json_string(cell, "cell_id").as_deref() == Some("orphan-cell")
                        })
                    })
            })
            .count();
        assert_eq!(recovered_cell_count, 1);
        assert_eq!(store.recover_incomplete()?, 0);
        Ok(())
    }

    #[test]
    fn boot_recovery_closes_active_cell_owned_by_already_paused_run_once() -> Result<(), StoreError>
    {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        store.record_background_cell_started(
            "r1",
            "paused-orphan-cell",
            "sleep 30",
            "hash",
            Some("turn-before-pause"),
            None,
            Some("call-before-pause"),
        )?;
        store.transition_run("r1", TaskRunStatus::Paused)?;

        assert_eq!(store.recover_incomplete()?, 1);
        let cells = store.list_background_cells("r1")?;
        let cell = cells
            .iter()
            .find(|cell| cell.cell_id == "paused-orphan-cell")
            .ok_or_else(|| StoreError::InvalidPlan("paused orphan cell missing".to_string()))?;
        assert_eq!(cell.phase, BackgroundCellPhase::Failed);
        assert_eq!(
            cell.terminal_cause,
            Some(BackgroundCellTerminalCause::Interrupted)
        );
        assert_eq!(store.recover_incomplete()?, 0);
        assert_eq!(
            store
                .list_events("r1", 0)?
                .into_iter()
                .filter(|event| {
                    boot_recovery_payload(event)
                        .and_then(|recovery| recovery.get("cells"))
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|cells| {
                            cells.iter().any(|cell| {
                                json_string(cell, "cell_id").as_deref()
                                    == Some("paused-orphan-cell")
                            })
                        })
                })
                .count(),
            1
        );
        assert_eq!(
            store.get_run("r1")?.map(|run| run.status),
            Some(TaskRunStatus::Interrupted)
        );
        assert!(store.resume_task_run("r1").is_err());
        Ok(())
    }

    #[test]
    fn cancelled_registration_drop_only_releases_in_memory_ownership() -> Result<(), StoreError> {
        let store = std::sync::Arc::new(fresh()?);
        store.create_run(
            "cancelled-driver",
            &store.active_workspace_id(),
            "conversation",
            "message",
            DomainProfile::General,
            "cancel interrupted driver",
            "",
            AttendedMode::Unattended,
        )?;
        store.transition_run("cancelled-driver", TaskRunStatus::Running)?;
        let token = echo_agent::agent::CancellationToken::new();
        let registration = store.register_run_cancellation("cancelled-driver", token.clone())?;

        token.cancel();
        drop(registration);

        let run = store
            .get_run("cancelled-driver")?
            .ok_or_else(|| StoreError::RunNotFound("cancelled-driver".to_string()))?;
        assert_eq!(run.status, TaskRunStatus::Running);
        assert!(!store.is_run_active("cancelled-driver"));
        Ok(())
    }

    #[test]
    fn cancel_request_retains_driver_ownership_until_registration_drop() -> Result<(), StoreError> {
        let store = std::sync::Arc::new(fresh()?);
        store.create_run(
            "cancel-request-driver",
            &store.active_workspace_id(),
            "conversation",
            "message",
            DomainProfile::General,
            "cancel active driver without releasing its registry slot",
            "",
            AttendedMode::Unattended,
        )?;
        store.transition_run("cancel-request-driver", TaskRunStatus::Running)?;
        let token = echo_agent::agent::CancellationToken::new();
        let registration =
            store.register_run_cancellation("cancel-request-driver", token.clone())?;

        assert!(store.request_cancel("cancel-request-driver")?);
        assert!(token.is_cancelled());
        assert!(store.is_run_active("cancel-request-driver"));
        assert_eq!(
            store
                .get_run("cancel-request-driver")?
                .ok_or_else(|| StoreError::RunNotFound("cancel-request-driver".to_string()))?
                .status,
            TaskRunStatus::Running
        );

        // This manual owner now acknowledges its own completion, before
        // dropping the registry guard; the request alone was nonterminal.
        store.finalize_run("cancel-request-driver", TaskRunStatus::Cancelled, None)?;
        drop(registration);
        assert!(!store.is_run_active("cancel-request-driver"));
        assert_eq!(
            store
                .get_run("cancel-request-driver")?
                .ok_or_else(|| StoreError::RunNotFound("cancel-request-driver".to_string()))?
                .status,
            TaskRunStatus::Cancelled
        );
        Ok(())
    }

    #[test]
    fn cancelled_nested_registration_restores_outer_driver() -> Result<(), StoreError> {
        let store = std::sync::Arc::new(fresh()?);
        store.create_run(
            "nested-cancelled-driver",
            &store.active_workspace_id(),
            "conversation",
            "message",
            DomainProfile::General,
            "cancel nested driver",
            "",
            AttendedMode::Unattended,
        )?;
        store.transition_run("nested-cancelled-driver", TaskRunStatus::Running)?;
        let outer_token = echo_agent::agent::CancellationToken::new();
        let outer_registration =
            store.register_run_cancellation("nested-cancelled-driver", outer_token.clone())?;
        let inner_token = outer_token.child_token();
        let inner_registration =
            store.register_run_cancellation("nested-cancelled-driver", inner_token.clone())?;

        inner_token.cancel();
        drop(inner_registration);

        let run = store
            .get_run("nested-cancelled-driver")?
            .ok_or_else(|| StoreError::RunNotFound("nested-cancelled-driver".to_string()))?;
        assert_eq!(run.status, TaskRunStatus::Running);
        assert!(store.is_run_active("nested-cancelled-driver"));
        assert!(!outer_token.is_cancelled());

        drop(outer_registration);
        assert!(!store.is_run_active("nested-cancelled-driver"));
        Ok(())
    }

    #[test]
    fn tool_failure_boundary_persists_recovery_contract() -> Result<(), StoreError> {
        let store = fresh()?;
        seed_lightweight_run(&store)?;
        let failure = echo_agent::tools::ToolFailure::new(
            echo_agent::tools::ToolFailureCategory::PartialSideEffect,
        )
        .with_postcondition("verify target hash");

        store.record_tool_started("r1", "t1:1", "call-1", "write_file", false)?;
        store.record_tool_finished(
            "r1",
            "t1:1",
            "call-1",
            "write_file",
            false,
            "write interrupted",
            Some(&failure),
        )?;

        let event = store
            .list_events("r1", 0)?
            .into_iter()
            .find(|event| event.event_type == RuntimeEventKind::ToolFailed)
            .ok_or_else(|| {
                StoreError::InvalidPlan(
                    "original run r1 has no persisted tool failure event".to_string(),
                )
            })?;
        assert_eq!(
            event
                .payload
                .get("failure")
                .and_then(|failure| failure.get("category"))
                .and_then(serde_json::Value::as_str),
            Some("partial_side_effect")
        );
        assert_eq!(
            event
                .payload
                .get("failure")
                .and_then(|failure| failure.get("postcondition"))
                .and_then(serde_json::Value::as_str),
            Some("verify target hash")
        );
        Ok(())
    }

    #[test]
    fn find_in_progress_run_by_conversation_returns_running() -> Result<(), StoreError> {
        let s = fresh()?;
        seed_lightweight_run(&s)?; // run "r1" in conversation "c1" is now Running.
        let found = s
            .find_in_progress_run_by_conversation("c1")?
            .ok_or_else(|| StoreError::RunNotFound("in-progress run for c1".to_string()))?;
        assert_eq!(found.run_id, "r1");
        Ok(())
    }

    #[test]
    fn find_in_progress_run_by_conversation_returns_paused() -> Result<(), StoreError> {
        let s = fresh()?;
        seed_lightweight_run(&s)?;
        s.transition_run("r1", TaskRunStatus::Paused)?;
        let found = s
            .find_in_progress_run_by_conversation("c1")?
            .ok_or_else(|| StoreError::RunNotFound("paused run for c1".to_string()))?;
        assert_eq!(found.run_id, "r1");
        Ok(())
    }

    #[test]
    fn find_in_progress_run_by_conversation_returns_none_for_completed() -> Result<(), StoreError> {
        let s = std::sync::Arc::new(fresh()?);
        seed_lightweight_run(&s)?;
        complete_with_original_receipt(&s, "r1")?;
        let found = s.find_in_progress_run_by_conversation("c1")?;
        assert!(found.is_none());
        Ok(())
    }

    #[test]
    fn file_path_rejects_illegal_transition_and_appends_no_event() -> Result<(), StoreError> {
        let s = std::sync::Arc::new(fresh()?);
        s.create_run(
            "r1",
            &s.active_workspace_id(),
            "c1",
            "m1",
            DomainProfile::General,
            "g",
            "",
            AttendedMode::Attended,
        )?;
        s.transition_run("r1", TaskRunStatus::Running)?;
        complete_with_original_receipt(&s, "r1")?;
        let before = s.list_events("r1", 0)?.len();
        let err = s
            .transition_run("r1", TaskRunStatus::Running)
            .err()
            .ok_or_else(|| {
                StoreError::InvalidPlan(
                    "illegal file transition unexpectedly succeeded".to_string(),
                )
            })?;
        assert!(matches!(err, StoreError::IllegalTransition { .. }));
        // No new event appended — the file-path validation rejected before writing.
        assert_eq!(s.list_events("r1", 0)?.len(), before);
        Ok(())
    }

    #[test]
    fn conversation_removal_deletes_only_its_task_runs() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = TaskRuntimeStore::new_in_memory_with_shadow_root(temp.path().join("tasks"))?;
        for (run_id, conversation_id) in [
            ("conversation-run-a", "conversation-delete"),
            ("conversation-run-b", "conversation-delete"),
            ("retained-run", "conversation-keep"),
        ] {
            store.create_run(
                run_id,
                &store.active_workspace_id(),
                conversation_id,
                "message",
                DomainProfile::General,
                run_id,
                "chat",
                AttendedMode::Attended,
            )?;
        }

        store.remove_conversation("conversation-delete")?;

        assert!(store.get_run("conversation-run-a")?.is_none());
        assert!(store.get_run("conversation-run-b")?.is_none());
        assert!(store.get_run("retained-run")?.is_some());
        assert!(
            store
                .list_runs_for_conversation("conversation-delete")?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn conversation_removal_fails_closed_while_a_driver_is_active()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = std::sync::Arc::new(TaskRuntimeStore::new_in_memory_with_shadow_root(
            temp.path().join("tasks"),
        )?);
        store.create_run(
            "active-delete-run",
            &store.active_workspace_id(),
            "conversation-delete",
            "message",
            DomainProfile::General,
            "active run",
            "chat",
            AttendedMode::Attended,
        )?;
        let registration = store.register_run_cancellation(
            "active-delete-run",
            echo_agent::agent::CancellationToken::new(),
        )?;

        assert!(matches!(
            store.remove_conversation("conversation-delete"),
            Err(StoreError::ConversationHasActiveRuns { .. })
        ));
        assert!(store.get_run("active-delete-run")?.is_some());
        drop(registration);
        store.remove_conversation("conversation-delete")?;
        assert!(store.get_run("active-delete-run")?.is_none());
        Ok(())
    }
}
