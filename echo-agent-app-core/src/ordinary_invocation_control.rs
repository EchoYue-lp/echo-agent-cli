//! 普通委派控制的薄路由：当前事实仍属AgentInvocationStore，实时控制仍属Framework。
use super::*;
use crate::tasks::task_runtime::agent_invocation_store::{
    AgentInvocation, AgentInvocationCommand, AgentInvocationCommandInput,
    AgentInvocationCommandObservation as Observation, AgentInvocationCommandOperation as Operation,
    AgentInvocationCommandPhase as Phase, AgentInvocationOutcome, AgentInvocationStatus,
    AgentInvocationStore,
};

/// 原普通子调用的完整控制地址。没有PlanTask/claim/attempt产品字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct OrdinaryInvocationTarget {
    pub workspace_id: String,
    pub parent_run_id: String,
    pub session_id: String,
    pub execution_id: String,
    /// 原物理库持久产品代际；由agent_list提供，不从GUI当前焦点推断。
    pub scope_generation: String,
}

fn runtime_error(error: impl std::fmt::Display) -> AgentControlError {
    AgentControlError::Runtime(error.to_string())
}
fn store_error(error: impl std::fmt::Display) -> StoreError {
    StoreError::InvalidPlan(error.to_string())
}
fn status(call: &AgentInvocation) -> &'static str {
    match call.invocation.status {
        AgentInvocationStatus::Accepted => "accepted",
        AgentInvocationStatus::Running => "running",
        AgentInvocationStatus::Paused => "paused",
        AgentInvocationStatus::Settled => "settled",
    }
}
fn outcome(call: &AgentInvocation) -> Option<String> {
    call.invocation.outcome.map(|outcome| {
        match outcome {
            AgentInvocationOutcome::Completed => "completed",
            AgentInvocationOutcome::Failed => "failed",
            AgentInvocationOutcome::Cancelled => "cancelled",
            AgentInvocationOutcome::Interrupted => "interrupted",
            AgentInvocationOutcome::Unknown => "unknown",
            AgentInvocationOutcome::Rejected => "rejected",
        }
        .to_string()
    })
}
fn revision(call: &AgentInvocation) -> Result<i64, AgentControlError> {
    i64::try_from(call.revision).map_err(|_| {
        AgentControlError::Invalid(
            "ordinary invocation revision exceeds the current control cursor range".into(),
        )
    })
}

impl AgentControlService {
    pub(super) async fn load_ordinary_invocation(
        &self,
        target: &OrdinaryInvocationTarget,
    ) -> Result<(AgentInvocationStore, AgentInvocation, TaskRun), AgentControlError> {
        for value in [
            &target.workspace_id,
            &target.parent_run_id,
            &target.session_id,
            &target.execution_id,
            &target.scope_generation,
        ] {
            if value.trim().is_empty() || value.chars().count() > 512 || value.contains('\0') {
                return Err(AgentControlError::Invalid(
                    "ordinary invocation requires bounded complete original identity".into(),
                ));
            }
        }
        if self.task_runtime.active_workspace_id() != target.workspace_id {
            return Err(AgentControlError::TargetUnavailable(
                "ordinary invocation belongs to another bound runtime".into(),
            ));
        }
        let runtime = self.task_runtime.clone();
        let target = target.clone();
        self.task_runtime_blocking
            .run_owned("read exact ordinary Agent invocation", move || {
                // 跨父turn的同子session保留首次存储owner，parent_run_id只是真实本次来源。
                let calls = AgentInvocationStore::locate_session(
                    runtime.clone(),
                    &target.session_id,
                    &target.scope_generation,
                )
                .map_err(store_error)?
                .ok_or_else(|| store_error("ordinary session original owner is absent"))?;
                let call = calls
                    .call(&target.execution_id)
                    .map_err(store_error)?
                    .ok_or_else(|| store_error("ordinary invocation is absent"))?;
                if call.invocation.session_id != target.session_id
                    || call.invocation.parent_run_id != target.parent_run_id
                    || call.owner.scope_id != target.workspace_id
                    || call.owner.product_data_generation != target.scope_generation
                {
                    return Err(store_error(
                        "ordinary invocation target differs from original SQL identity",
                    ));
                }
                let source = runtime
                    .get_run(&call.invocation.parent_run_id)?
                    .ok_or_else(|| store_error("ordinary invocation source run is absent"))?;
                if source.workspace_id != target.workspace_id {
                    return Err(store_error(
                        "ordinary invocation source conversation differs from its original owner",
                    ));
                }
                Ok((calls, call, source))
            })
            .await
            .map_err(runtime_error)
    }

    pub(super) async fn validate_ordinary_tool_source(
        &self,
        target: &OrdinaryInvocationTarget,
        context: &ToolContext,
    ) -> Result<ConversationTarget, AgentControlError> {
        let (_, _, source) = self.load_ordinary_invocation(target).await?;
        let current = context.run_id.as_deref().ok_or_else(|| {
            AgentControlError::Invalid(
                "ordinary controls require the original invocation source run".into(),
            )
        })?;
        let run = self.get_run(current).await?.ok_or_else(|| {
            AgentControlError::TargetUnavailable("ordinary control source run is absent".into())
        })?;
        if run.workspace_id != source.workspace_id
            || run.conversation_id != source.conversation_id
            || context.conversation_id.as_deref() != Some(run.conversation_id.as_str())
        {
            return Err(AgentControlError::Invalid(
                "ordinary control source differs from the original conversation".into(),
            ));
        }
        Ok(ConversationTarget {
            workspace_id: source.workspace_id,
            conversation_id: source.conversation_id,
            workspace_generation: None,
        })
    }

    pub(super) async fn list_ordinary_invocations(
        &self,
        request: &AgentListRequest,
        group: Option<&HashSet<AgentAddress>>,
        limit: usize,
    ) -> Result<Vec<AgentListEntry>, AgentControlError> {
        if request
            .workspace_id
            .as_deref()
            .is_some_and(|scope| scope != self.task_runtime.active_workspace_id())
        {
            return Ok(Vec::new());
        }
        let runtime = self.task_runtime.clone();
        let candidates=self.task_runtime_blocking.run_owned("discover bounded ordinary invocation targets",move||{
            let db=runtime.sqlite_database().ok_or_else(||store_error("ordinary control discovery requires original SQLite owner"))?;
            db.read_blocking(None,|connection|{
                // 先按原logical scope与删除保留标记裁剪，再取有界header；
                // 外来namespace不能消耗当前limit，也不能先decode外来payload。
                let mut query=connection.prepare("SELECT c.run_id,c.record_id FROM echo_product_task_record c JOIN echo_product_task_run r ON r.run_id=c.run_id WHERE c.record_kind='agent_invocation' AND r.workspace_id=?1 AND NOT EXISTS(SELECT 1 FROM echo_product_task_record d WHERE d.run_id=c.run_id AND d.record_kind='deletion') ORDER BY CASE c.status WHEN 'running' THEN 0 WHEN 'accepted' THEN 1 WHEN 'paused' THEN 2 ELSE 3 END, c.run_id,c.record_id LIMIT 33")
                    .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                let rows=query.query_map([runtime.active_workspace_id()],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?)))
                    .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                let rows=rows.collect::<Result<Vec<_>,_>>().map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                Ok((rows,db.product_data_generation().to_string()))
            }).map_err(store_error)
        }).await.map_err(runtime_error)?;
        let mut entries = Vec::new();
        for (owner, execution) in candidates.0 {
            let runtime = self.task_runtime.clone();
            let generation = candidates.1.clone();
            let call = self
                .task_runtime_blocking
                .run_owned("read discovered ordinary invocation", move || {
                    let calls = AgentInvocationStore::bind(runtime, &owner, &generation)
                        .map_err(store_error)?;
                    calls.call(&execution).map_err(store_error)?.ok_or_else(|| {
                        store_error("discovered ordinary invocation current row disappeared")
                    })
                })
                .await
                .map_err(runtime_error)?;
            let target = OrdinaryInvocationTarget {
                workspace_id: call.owner.scope_id.clone(),
                parent_run_id: call.invocation.parent_run_id.clone(),
                session_id: call.invocation.session_id.clone(),
                execution_id: call.invocation.execution_id.clone(),
                scope_generation: call.owner.product_data_generation.clone(),
            };
            // 同一精确SQL校验服务用于发现、API和模型控制，无测试假注册。
            let (_, _, source) = self.load_ordinary_invocation(&target).await?;
            let address = AgentAddress::new(
                WorkspaceId::from_raw(source.workspace_id),
                source.conversation_id,
            );
            if group.is_some_and(|group| !group.contains(&address))
                || request
                    .status
                    .as_deref()
                    .is_some_and(|wanted| wanted != status(&call))
            {
                continue;
            }
            let typed = AgentTarget::AgentInvocation { target };
            entries.push(AgentListEntry {
                target: typed.clone(),
                status: status(&call).into(),
                summary: Some(bounded_text(&call.invocation.agent_role, MAX_SUMMARY_CHARS)),
                cursor: Some(self.cursor_token(&typed, revision(&call)?)),
            });
            if entries.len() >= limit {
                break;
            }
        }
        Ok(entries)
    }

    pub(super) async fn inspect_ordinary_invocation(
        &self,
        target: &OrdinaryInvocationTarget,
    ) -> Result<AgentInspectResponse, AgentControlError> {
        let (calls, call, _) = self.load_ordinary_invocation(target).await?;
        let execution = target.execution_id.clone();
        let summary = if call.invocation.result.is_some() {
            self.task_runtime_blocking
                .run_owned("read exact ordinary invocation result", move || {
                    calls.result(&execution).map_err(store_error)
                })
                .await
                .map_err(runtime_error)?
                .and_then(|value| {
                    value
                        .pointer("/outcome/summary")
                        .or_else(|| value.get("summary"))
                        .or_else(|| value.get("output"))
                        .and_then(Value::as_str)
                        .map(|text| bounded_text(text, MAX_SUMMARY_CHARS))
                })
        } else {
            None
        };
        let typed = AgentTarget::AgentInvocation {
            target: target.clone(),
        };
        Ok(AgentInspectResponse {
            target: typed.clone(),
            status: status(&call).into(),
            phase: Some(status(&call).into()),
            outcome: outcome(&call),
            summary,
            cursor: self.cursor_token(&typed, revision(&call)?),
            needs_attention: call.invocation.outcome == Some(AgentInvocationOutcome::Unknown)
                || call.invocation.status == AgentInvocationStatus::Paused,
        })
    }

    pub(super) async fn observe_ordinary_invocation(
        &self,
        target: &OrdinaryInvocationTarget,
        after: i64,
    ) -> Result<Option<AgentWaitEvent>, AgentControlError> {
        let (_, call, _) = self.load_ordinary_invocation(target).await?;
        let seq = revision(&call)?;
        if seq <= after {
            return Ok(None);
        }
        let typed = AgentTarget::AgentInvocation {
            target: target.clone(),
        };
        Ok(Some(AgentWaitEvent {
            target: typed.clone(),
            kind: if call.invocation.outcome == Some(AgentInvocationOutcome::Unknown) {
                "needs_attention"
            } else if call.invocation.status == AgentInvocationStatus::Settled {
                "terminal"
            } else {
                "invocation_changed"
            }
            .into(),
            summary: outcome(&call),
            cursor: self.cursor_token(&typed, seq),
        }))
    }

    fn ordinary_executor(
        &self,
    ) -> Result<Arc<echo_agent::subagent::SubagentExecutor>, AgentControlError> {
        self.invocation_executor.as_ref().and_then(std::sync::Weak::upgrade)
            .ok_or_else(||AgentControlError::TargetUnavailable("original ordinary invocation executor capability has retired or was never bound".into()))
    }

    async fn begin_ordinary_command(
        &self,
        target: &OrdinaryInvocationTarget,
        command_id: &str,
        operation: Operation,
        text: &str,
    ) -> Result<(AgentInvocationStore, AgentInvocationCommand), AgentControlError> {
        let (calls, call, _) = self.load_ordinary_invocation(target).await?;
        if call.invocation.outcome == Some(AgentInvocationOutcome::Unknown) {
            return Err(AgentControlError::TargetUnavailable(
                "ordinary invocation effect remains UNKNOWN; automatic resend is forbidden".into(),
            ));
        }
        let command_id = self.validate_id(command_id, "command_id")?;
        let input = AgentInvocationCommandInput {
            command_id,
            execution_id: target.execution_id.clone(),
            session_id: target.session_id.clone(),
            operation,
            message_sha256: if operation == Operation::SendMessage {
                Some(hex::encode(Sha256::digest(text.as_bytes())))
            } else {
                None
            },
            phase: Phase::Persisted,
            observation: None,
            detail: None,
        };
        let owned = calls.clone();
        let record = self
            .task_runtime_blocking
            .run_owned("persist exact ordinary invocation command", move || {
                if let Some(existing) = owned.command(&input.command_id).map_err(store_error)? {
                    if existing.command.execution_id != input.execution_id
                        || existing.command.session_id != input.session_id
                        || existing.command.operation != input.operation
                        || existing.command.message_sha256 != input.message_sha256
                    {
                        return Err(store_error(
                            "ordinary command id conflicts with its original target or text",
                        ));
                    }
                    return Ok(existing);
                }
                owned.record_command(input, 0).map_err(store_error)
            })
            .await
            .map_err(runtime_error)?;
        Ok((calls, record))
    }

    pub(super) async fn message_ordinary_invocation(
        &self,
        target: OrdinaryInvocationTarget,
        request: &AgentMessageRequest,
    ) -> Result<AgentControlReceipt, AgentControlError> {
        let command_id = request.command_id.as_deref().ok_or_else(|| {
            AgentControlError::Invalid("ordinary invocation message requires command_id".into())
        })?;
        let executor = self.ordinary_executor()?;
        let reservation = self
            .task_runtime_blocking
            .reserve_settlement("ordinary invocation message lifecycle")
            .map_err(runtime_error)?;
        let (calls, record) = self
            .begin_ordinary_command(&target, command_id, Operation::SendMessage, &request.text)
            .await?;
        if record.replayed {
            return Ok(command_receipt("message", target, &record, true));
        }
        let (_, call, _) = self.load_ordinary_invocation(&target).await?;
        if call.invocation.status == AgentInvocationStatus::Settled {
            return self
                .reject_ordinary_command(
                    "message",
                    target,
                    calls,
                    record,
                    "ordinary invocation already settled",
                )
                .await;
        }
        let (accepted_tx, accepted_rx) =
            tokio::sync::oneshot::channel::<Result<AgentInvocationCommand, StoreError>>();
        let blocking = self.task_runtime_blocking.clone();
        let target_for_worker = target.clone();
        let text = request.text.clone();
        self.task_runtime_blocking.spawn_reserved_settlement(
            "ordinary invocation message lifecycle",
            reservation,
            async move {
                let delivery = executor
                    .send_message_tracked(&target_for_worker.execution_id, 1, text)
                    .await;
                let mut record = match delivery {
                    Ok(mut receipt) => {
                        let record = transition(
                            &blocking,
                            &calls,
                            record,
                            Phase::MailboxAccepted,
                            None,
                            None,
                        )
                        .await?;
                        let _ = accepted_tx.send(Ok(record.clone()));
                        let drained = receipt.wait_for_drained().await;
                        let record = if drained.was_drained() {
                            transition(&blocking, &calls, record, Phase::Drained, None, None)
                                .await?
                        } else {
                            record
                        };
                        let settled = receipt.wait_for_turn_settled().await;
                        let detail = serde_json::to_string(&settled).map_err(store_error)?;
                        transition(
                            &blocking,
                            &calls,
                            record,
                            Phase::TurnSettled,
                            None,
                            Some(detail),
                        )
                        .await?
                    }
                    Err(error) => {
                        let observation = if matches!(
                            error,
                            echo_agent::subagent::SubagentControlError::ExecutionNotSettled { .. }
                        ) {
                            Observation::Unknown
                        } else {
                            Observation::Rejected
                        };
                        let record = transition(
                            &blocking,
                            &calls,
                            record,
                            Phase::Persisted,
                            Some(observation),
                            Some(error.to_string()),
                        )
                        .await?;
                        let _ = accepted_tx.send(Ok(record.clone()));
                        record
                    }
                };
                // 保留原命令事实；这不是Agent调用/TaskRun终态写入。
                record.replayed = false;
                Ok(record)
            },
        );
        let record=accepted_rx.await.map_err(|_|AgentControlError::Runtime("ordinary message lifecycle acceptance receipt lost; query the original command, do not resend".into()))?
            .map_err(runtime_error)?;
        Ok(command_receipt("message", target, &record, false))
    }

    async fn reject_ordinary_command(
        &self,
        operation: &str,
        target: OrdinaryInvocationTarget,
        calls: AgentInvocationStore,
        record: AgentInvocationCommand,
        detail: &str,
    ) -> Result<AgentControlReceipt, AgentControlError> {
        let record = transition(
            &self.task_runtime_blocking,
            &calls,
            record,
            Phase::Persisted,
            Some(Observation::Rejected),
            Some(detail.into()),
        )
        .await
        .map_err(runtime_error)?;
        Ok(command_receipt(operation, target, &record, false))
    }

    pub(super) async fn interrupt_ordinary_invocation(
        &self,
        target: OrdinaryInvocationTarget,
        request: &AgentInterruptRequest,
    ) -> Result<AgentControlReceipt, AgentControlError> {
        let executor = self.ordinary_executor()?;
        let reservation = self
            .task_runtime_blocking
            .reserve_settlement("ordinary invocation interruption settlement")
            .map_err(runtime_error)?;
        let (calls, record) = self
            .begin_ordinary_command(
                &target,
                &request.command_id,
                Operation::Interrupt,
                &request.reason,
            )
            .await?;
        if record.replayed {
            return Ok(command_receipt("interrupt", target, &record, true));
        }
        let (_, call, _) = self.load_ordinary_invocation(&target).await?;
        if call.invocation.status == AgentInvocationStatus::Settled {
            let record = transition(
                &self.task_runtime_blocking,
                &calls,
                record,
                Phase::TurnSettled,
                None,
                Some("original invocation already physically settled".into()),
            )
            .await
            .map_err(runtime_error)?;
            return Ok(command_receipt("interrupt", target, &record, false));
        }
        let blocking = self.task_runtime_blocking.clone();
        let execution = target.execution_id.clone();
        let receiver=self.task_runtime_blocking.spawn_reserved_settlement("ordinary invocation interruption settlement",reservation,async move{
            match executor.interrupt_subagent(&execution,1).await {
                Ok(outcome)=>{let phase=if outcome.settled{Phase::TurnSettled}else{Phase::Persisted};transition(&blocking,&calls,record,phase,None,Some(json!({"requested":outcome.requested,"settled":outcome.settled,"terminal_status":outcome.terminal_status.map(|status|status.as_str())}).to_string())).await},
                Err(error)=>{let observation=if matches!(error,echo_agent::subagent::SubagentControlError::ExecutionNotSettled{..}){Observation::Unknown}else{Observation::Rejected};transition(&blocking,&calls,record,Phase::Persisted,Some(observation),Some(error.to_string())).await}
            }
        });
        let record = receiver
            .await
            .map_err(|_| {
                AgentControlError::Runtime(
                    "ordinary interrupt observation lost; query the original command".into(),
                )
            })?
            .map_err(runtime_error)?;
        Ok(command_receipt("interrupt", target, &record, false))
    }
}

async fn transition(
    blocking: &TaskRuntimeOperation,
    calls: &AgentInvocationStore,
    record: AgentInvocationCommand,
    phase: Phase,
    observation: Option<Observation>,
    detail: Option<String>,
) -> Result<AgentInvocationCommand, StoreError> {
    let calls = calls.clone();
    let mut input = record.command;
    input.phase = phase;
    input.observation = observation;
    input.detail = detail;
    blocking
        .run_owned("settle original ordinary invocation command", move || {
            calls
                .record_command(input, record.revision)
                .map_err(store_error)
        })
        .await
}
fn command_receipt(
    operation: &str,
    target: OrdinaryInvocationTarget,
    record: &AgentInvocationCommand,
    duplicate: bool,
) -> AgentControlReceipt {
    let phase = record.command.phase.as_str().to_string();
    let state = match record.command.observation {
        Some(Observation::Rejected) => "rejected",
        Some(Observation::Unknown) => "unknown",
        None => record.command.phase.as_str(),
    };
    AgentControlReceipt {
        operation: operation.into(),
        target: AgentTarget::AgentInvocation { target },
        status: state.into(),
        phase,
        outcome: None,
        duplicate,
        message_id: None,
        command_id: Some(record.command.command_id.clone()),
        cursor: None,
        detail: record.command.detail.clone(),
    }
}

#[cfg(test)]
mod scope_discovery_tests {
    use super::*;
    use crate::tasks::task_runtime::agent_invocation_store::{
        AgentInvocationInput, AgentSessionInput,
    };
    use crate::tasks::task_runtime::{AttendedMode, DomainProfile, TaskRunStatus};

    fn admit_real_call(
        runtime: Arc<TaskRuntimeStore>,
        scope: &str,
        run: &str,
        session: &str,
        execution: &str,
    ) -> anyhow::Result<()> {
        runtime.create_run(
            run,
            scope,
            "original-source-conversation",
            "original-message",
            DomainProfile::General,
            "ordinary independent work",
            "chat",
            AttendedMode::Attended,
        )?;
        let database = runtime
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("original SQL owner absent"))?;
        let calls = AgentInvocationStore::bind(runtime, run, database.product_data_generation())?;
        calls.register_session(AgentSessionInput {
            session_id: session.into(),
            agent_id: session.into(),
            agent_role: "summarizer".into(),
            conversation_id: format!("child-{session}"),
        })?;
        calls.record_call(
            AgentInvocationInput {
                execution_id: execution.into(),
                session_id: session.into(),
                parent_run_id: run.into(),
                parent_execution_id: Some(format!("parent-{run}")),
                turn_id: format!("turn-{execution}"),
                status: AgentInvocationStatus::Accepted,
                outcome: None,
                result: None,
            },
            0,
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_discovery_filters_same_database_foreign_namespace_before_header_limit()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "scope-discovery-generation",
            Some("scope-local"),
        )?;
        let local = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "scope-local",
        )?);
        let foreign = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "scope-foreign",
        )?);
        // 真正经两个TaskRuntime/AgentInvocationStore创建，所有foreign header先于local。
        // 原无scope SQL会被前33条foreign耗尽并在bind foreign owner时拒绝。
        for index in 0..40 {
            let id = format!("aaa-foreign-{index:02}");
            admit_real_call(
                foreign.clone(),
                "scope-foreign",
                &id,
                &format!("session-{id}"),
                &format!("execution-{id}"),
            )?;
        }
        admit_real_call(
            local.clone(),
            "scope-local",
            "zzz-local-run",
            "session-local",
            "execution-local",
        )?;
        let router = Arc::new(AgentRouter::with_database(
            root.path().join("router"),
            database.clone(),
        )?);
        let workspace = Arc::new(WorkspaceRegistry::with_base_dir(
            root.path().join("workspaces"),
        )?);
        let service = AgentControlService::new(router, local.clone(), workspace);
        let entries = service
            .list(AgentListRequest {
                scope: AgentListScope::AgentInvocation,
                workspace_id: Some("scope-local".into()),
                group_id: None,
                status: None,
                limit: 1,
            })
            .await?;
        assert_eq!(entries.entries.len(), 1);
        let entry = entries
            .entries
            .first()
            .ok_or_else(|| anyhow::anyhow!("local target was starved by foreign headers"))?;
        let AgentTarget::AgentInvocation { target } = &entry.target else {
            return Err(anyhow::anyhow!(
                "ordinary discovery returned a different target kind"
            ));
        };
        assert_eq!(target.workspace_id, "scope-local");
        assert_eq!(target.session_id, "session-local");
        assert_eq!(target.execution_id, "execution-local");
        assert_eq!(target.scope_generation, database.product_data_generation());
        assert_eq!(
            foreign
                .get_run("aaa-foreign-00")?
                .ok_or_else(|| anyhow::anyhow!("foreign original run missing"))?
                .workspace_id,
            "scope-foreign"
        );
        assert_eq!(
            local.list_runs_in(&[TaskRunStatus::Pending])?.len(),
            1,
            "discovery cannot adopt or rebuild foreign runs"
        );
        local
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg)?;
        foreign
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }
    #[tokio::test]
    async fn ordinary_queries_keep_exact_terminal_result_after_three_hundred_unrelated_records()
    -> anyhow::Result<()> {
        use crate::tasks::task_runtime::agent_invocation_store::{
            AgentInvocationOutcome, AgentInvocationResultInput,
        };
        use crate::tasks::task_runtime::work_arrangement::{
            WorkArrangementStore, WorkTodoInput, WorkTodoStatus,
        };
        let root = tempfile::tempdir()?;
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "ordinary-query-generation",
            Some("global"),
        )?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "global",
        )?);
        admit_real_call(
            runtime.clone(),
            "global",
            "run-bounded",
            "session-bounded",
            "execution-bounded",
        )?;
        let calls = AgentInvocationStore::bind(
            runtime.clone(),
            "run-bounded",
            database.product_data_generation(),
        )?;
        let accepted = calls
            .call("execution-bounded")?
            .ok_or_else(|| anyhow::anyhow!("real accepted call missing"))?;
        let mut input = AgentInvocationInput {
            execution_id: accepted.invocation.execution_id.clone(),
            session_id: accepted.invocation.session_id.clone(),
            parent_run_id: accepted.invocation.parent_run_id.clone(),
            parent_execution_id: accepted.invocation.parent_execution_id.clone(),
            turn_id: accepted.invocation.turn_id.clone(),
            status: AgentInvocationStatus::Running,
            outcome: None,
            result: None,
        };
        let running = calls.record_call(input.clone(), accepted.revision)?;
        let todos = WorkArrangementStore::bind(
            runtime.clone(),
            "run-bounded",
            database.product_data_generation(),
        )?;
        for index in 0..300 {
            todos.update(
                WorkTodoInput {
                    todo_id: format!("unrelated-{index}"),
                    content: format!("unrelated observation {index}"),
                    status: WorkTodoStatus::Pending,
                },
                0,
            )?;
        }
        input.status = AgentInvocationStatus::Settled;
        input.outcome = Some(AgentInvocationOutcome::Completed);
        input.result = Some(AgentInvocationResultInput {
            source_execution_id: "execution-bounded".into(),
            source_event_id: None,
            value: serde_json::json!({"status":"completed","summary":"完成 ✅ adapter result"}),
        });
        let settled = calls.record_call(input, running.revision)?;
        let service = AgentControlService::new(
            Arc::new(AgentRouter::new(root.path().join("router"))),
            runtime.clone(),
            Arc::new(WorkspaceRegistry::with_base_dir(
                root.path().join("workspaces"),
            )?),
        );
        let target = AgentTarget::AgentInvocation {
            target: OrdinaryInvocationTarget {
                workspace_id: "global".into(),
                parent_run_id: "run-bounded".into(),
                session_id: "session-bounded".into(),
                execution_id: "execution-bounded".into(),
                scope_generation: database.product_data_generation().into(),
            },
        };
        let listed = service
            .list(AgentListRequest {
                scope: AgentListScope::AgentInvocation,
                workspace_id: Some("global".into()),
                group_id: None,
                status: None,
                limit: 1,
            })
            .await?;
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(
            listed.entries.first().map(|entry| entry.status.as_str()),
            Some("settled")
        );
        let inspected = service.inspect(target.clone()).await?;
        assert_eq!(inspected.outcome.as_deref(), Some("completed"));
        assert_eq!(inspected.summary.as_deref(), Some("完成 ✅ adapter result"));
        let waited = service
            .wait(
                AgentWaitRequest {
                    targets: vec![target.clone()],
                    after_cursor: Some(
                        service.cursor_token(&target, i64::try_from(accepted.revision)?),
                    ),
                    timeout_ms: 0,
                },
                None,
            )
            .await?;
        assert_eq!(waited.status, AgentWaitStatus::Changed);
        assert_eq!(waited.events.len(), 1);
        assert_eq!(
            waited.events.first().map(|event| event.kind.as_str()),
            Some("terminal")
        );
        assert_eq!(
            calls.call("execution-bounded")?.map(|call| call.revision),
            Some(settled.revision)
        );
        runtime
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }
}
