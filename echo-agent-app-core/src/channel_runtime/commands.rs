//! 06c：渠道命令解析与命令响应/分发（从 `channel_runtime.rs` 原样搬移）。
//!
//! 纯解析、纯格式化与命令响应/dispatch；不拥有状态、不新建消息循环。
//! 所有项 `pub(super)`；旧路径由 root 私有 `use` 兼容。

#[allow(unused_imports)]
use super::*;

#[allow(unused_imports)]
use super::execution::*;

#[allow(unused_imports)]
use super::ingress::*;

#[allow(unused_imports)]
use super::recovery::*;

#[allow(unused_imports)]
use super::session::*;

#[cfg(feature = "channels")]
pub(super) async fn render_agent_command_result(
    control: &Option<ControlEffectObserver>,
    result: Result<String, crate::text_commands::agent_router::AgentTextCommandError>,
) -> String {
    use crate::text_commands::agent_router::AgentTextCommandError;
    match result {
        Ok(text) => {
            report_channel_control(control, ControlEffectOutcome::Applied).await;
            text
        }
        Err(error) => {
            let effect = match &error {
                AgentTextCommandError::InvalidInput(_) => ControlEffectOutcome::Rejected { reason: "Agent control syntax or group member input was rejected before dispatch".to_string() },
                AgentTextCommandError::Unavailable(_) => ControlEffectOutcome::NotAdmitted { reason: "The original Agent routing service was unavailable before dispatch".to_string() },
                AgentTextCommandError::Operation(_) => ControlEffectOutcome::Unknown { reason: "The original Agent routing owner did not return a confirmed operation result".to_string() },
            };
            report_channel_control(control, effect).await;
            error.to_string()
        }
    }
}

#[cfg(feature = "channels")]
pub(super) fn channel_resume_dispatch(
    expected: crate::tasks::task_runtime::TaskRunResumeIdentity,
    _continuation_enabled: bool,
    turn_id: &str,
) -> crate::tasks::task_runtime::RunTurnBinding {
    crate::tasks::task_runtime::RunTurnBinding::resume_expected(expected, turn_id)
}

#[cfg(feature = "channels")]
pub(super) fn channel_resume_rejects_attachments(is_resume: bool, attachment_count: usize) -> bool {
    is_resume && attachment_count > 0
}

#[cfg(feature = "channels")]
pub(super) fn is_task_run_control_command(command: &str) -> bool {
    matches!(
        command,
        "/subagent-message"
            | "/subagent-followup"
            | "/subagent-interrupt"
            | "/subagent-wait"
            | "/task-goal"
            | "/task-run"
            | "/task-status"
            | "/task-pause"
            | "/task-resume"
            | "/task-cancel"
            | "/task-budget"
    )
}

#[cfg(feature = "channels")]
pub(super) fn parse_channel_budget(value: &str, label: &str) -> Result<Option<u64>, String> {
    if matches!(value, "none" | "unbounded") {
        return Ok(None);
    }
    let budget = value
        .parse::<u64>()
        .map_err(|error| format!("Invalid {label} budget: {error}"))?;
    if budget == 0 {
        return Err(format!("{label} budget must be positive or 'none'."));
    }
    Ok(Some(budget))
}

impl AppChannelMessageHandler {
    pub(super) fn generation_receipts(
        runtime: &crate::state::ScopedChatRuntime,
    ) -> Result<crate::foreground_turn::ForegroundExecutionReceipts, String> {
        let task_generation = runtime
            .task_runtime()
            .as_ref()
            .map(|store| store.lease_foreground_generation())
            .transpose()
            .map_err(|error| format!("TaskRuntime generation is unavailable: {error}"))?;
        let mut receipts =
            crate::foreground_turn::ForegroundExecutionReceipts::new(task_generation);
        if let Some(integration) = runtime.review_integration().as_ref() {
            let memory_generation = integration
                .lease_generation()
                .map_err(|error| format!("Memory generation is unavailable: {error}"))?;
            receipts.retain(memory_generation);
        }
        Ok(receipts)
    }

    pub(super) async fn current_scoped_task_run(
        &self,
        conv: &str,
        requested_run_id: Option<&str>,
    ) -> Result<
        (
            crate::state::ScopedChatRuntime,
            Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
            crate::tasks::task_runtime::RunStateSnapshot,
        ),
        String,
    > {
        let runtime = if let Some(id) = requested_run_id.filter(|id| !id.trim().is_empty()) {
            let (scopes, complete) =
                channel_input_scopes(&self.admission.app_state, &self.captured_runtime()).await?;
            let mut selected = None;
            let mut foreign_conversation = false;
            for scope in scopes {
                let database = scope
                    .log
                    .sqlite_database()
                    .map_err(|error| error.to_string())?;
                let scope_id = scope.workspace_id.clone();
                let run_id = id.to_string();
                let candidate = self
                    .admission
                    .app_state
                    .session
                    .product_data_io
                    .run("locate original channel TaskRun owner", move || {
                        crate::tasks::task_runtime::business_tables::load_run_owner_header(
                            &database, &scope_id, &run_id,
                        )
                    })
                    .await
                    .map_err(|error| error.to_string())?
                    .map_err(|error| error.to_string())?;
                if let Some(header) = candidate {
                    if header.conversation_id != conv {
                        foreign_conversation = true;
                        continue;
                    }
                    if selected.is_some() {
                        return Err(
                            "TaskRun identity is ambiguous across original physical scopes.".into(),
                        );
                    }
                    selected = Some(scope);
                }
            }
            if !complete {
                return Err("original TaskRun scope discovery is incomplete".into());
            }
            let scope = selected.ok_or_else(|| {
                if foreign_conversation {
                    format!("TaskRun {id} belongs to another conversation.")
                } else {
                    "No TaskRun was found for this conversation.".into()
                }
            })?;
            let (_publication, control) = self
                .admission
                .app_state
                .workspace_access()
                .channel_control_for_generation(&scope.workspace_id, &scope.workspace_generation)
                .await
                .map_err(|error| error.to_string())?;
            control.runtime().clone()
        } else {
            self.control_runtime()
                .await
                .map_err(|error| error.to_string())?
        };
        let (store, snapshot) =
            Self::current_task_run(runtime.task_runtime(), conv, requested_run_id).await?;
        Ok((runtime, store, snapshot))
    }

    pub(super) async fn current_task_run(
        store: Option<Arc<crate::tasks::task_runtime::TaskRuntimeStore>>,
        conv: &str,
        requested_run_id: Option<&str>,
    ) -> Result<
        (
            Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
            crate::tasks::task_runtime::RunStateSnapshot,
        ),
        String,
    > {
        let store = store.ok_or_else(|| "TaskRuntime store is unavailable".to_string())?;
        let requested_run_id = requested_run_id
            .filter(|run_id| !run_id.trim().is_empty())
            .map(str::to_string);
        let conversation_id = conv.to_string();
        let snapshot = Self::task_runtime_io(store.clone(), "load channel TaskRun", move |store| {
            let run = match requested_run_id {
                Some(run_id) => store.get_run(&run_id)?,
                None => store.latest_run_for_conversation(&conversation_id)?,
            }
            .ok_or_else(|| {
                crate::tasks::task_runtime::StoreError::InvalidPlan(
                    "No TaskRun was found for this conversation.".to_string(),
                )
            })?;
            if run.conversation_id != conversation_id {
                return Err(crate::tasks::task_runtime::StoreError::InvalidPlan(
                    format!("TaskRun {} belongs to another conversation.", run.run_id),
                ));
            }
            store.get_run_state(&run.run_id)?.ok_or_else(|| {
                crate::tasks::task_runtime::StoreError::InvalidPlan(format!(
                    "TaskRun {} has no event projection.",
                    run.run_id
                ))
            })
        })
        .await?;
        Ok((store, snapshot))
    }

    pub(super) async fn task_runtime_io<T, F>(
        store: Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
        operation: &'static str,
        function: F,
    ) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(
                Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
            ) -> Result<T, crate::tasks::task_runtime::StoreError>
            + Send
            + 'static,
    {
        crate::tasks::task_runtime::TaskRuntimeOperation::new(store)
            .run_store(operation, function)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) fn agent_router_command_response<'a>(
        &'a self,
        message: &'a str,
        conversation_id: &'a str,
        control: Option<ControlEffectObserver>,
    ) -> futures::future::BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let trimmed = message.trim();
            let (command, arguments) = trimmed
                .split_once(char::is_whitespace)
                .unwrap_or((trimmed, ""));
            match command {
                "/agent-list" => Some(
                    render_agent_command_result(
                        &control,
                        crate::text_commands::agent_router::list_agent_endpoints_result(Some(
                            &self.admission.app_state,
                        ))
                        .await,
                    )
                    .await,
                ),
                "/agent-send" => {
                    let mut parts = arguments.splitn(3, char::is_whitespace);
                    let (Some(workspace_id), Some(target_conversation_id), Some(text)) =
                        (parts.next(), parts.next(), parts.next())
                    else {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "Agent control arguments are incomplete".to_string(),
                            },
                        )
                        .await;
                        return Some(
                            "Usage: /agent-send <workspace-id> <conversation-id> <message>"
                                .to_string(),
                        );
                    };
                    if text.trim().is_empty() {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "Agent control arguments are incomplete".to_string(),
                            },
                        )
                        .await;
                        return Some(
                            "Usage: /agent-send <workspace-id> <conversation-id> <message>"
                                .to_string(),
                        );
                    }
                    let from = match self
                        .admission
                        .app_state
                        .agent_directory()
                        .current_agent_address(Some(conversation_id))
                        .await
                    {
                        Ok(address) => address,
                        Err(error) => {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::NotAdmitted {
                                    reason: "Agent source lookup did not admit a send".to_string(),
                                },
                            )
                            .await;
                            return Some(format!("Agent source resolution failed: {error}"));
                        }
                    };
                    Some(
                        render_agent_command_result(
                            &control,
                            crate::text_commands::agent_router::send_agent_text_result(
                                Some(&self.admission.app_state),
                                from,
                                workspace_id,
                                target_conversation_id,
                                text,
                            )
                            .await,
                        )
                        .await,
                    )
                }
                "/agent-status" => {
                    let mut parts = arguments.split_whitespace();
                    let (Some(workspace_id), Some(target_conversation_id)) =
                        (parts.next(), parts.next())
                    else {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "Agent control arguments are incomplete".to_string(),
                            },
                        )
                        .await;
                        return Some(
                            "Usage: /agent-status <workspace-id> <conversation-id> [message-id]"
                                .to_string(),
                        );
                    };
                    Some(
                        render_agent_command_result(
                            &control,
                            crate::text_commands::agent_router::agent_delivery_status_result(
                                Some(&self.admission.app_state),
                                workspace_id,
                                target_conversation_id,
                                parts
                                    .next()
                                    .map(str::trim)
                                    .filter(|value| !value.is_empty()),
                            )
                            .await,
                        )
                        .await,
                    )
                }
                "/agent-group" => {
                    let args = arguments.split_whitespace().collect::<Vec<_>>();
                    Some(
                        render_agent_command_result(
                            &control,
                            crate::text_commands::agent_router::execute_agent_group_command_result(
                                Some(&self.admission.app_state),
                                &args,
                            )
                            .await,
                        )
                        .await,
                    )
                }
                _ => None,
            }
        })
    }

    pub(super) fn task_run_command_response<'a>(
        &'a self,
        message: &'a str,
        conv: &'a str,
        control: Option<ControlEffectObserver>,
    ) -> futures::future::BoxFuture<'a, Option<ChannelTaskRunControl>> {
        Box::pin(async move {
            let mut parts = message.split_whitespace();
            let command = parts.next()?;
            if !is_task_run_control_command(command) {
                return None;
            }
            if matches!(
                command,
                "/subagent-message"
                    | "/subagent-followup"
                    | "/subagent-interrupt"
                    | "/subagent-wait"
            ) {
                use crate::agent_control::{
                    AgentControlError, AgentControlService, AgentInterruptRequest,
                    AgentMessageDelivery, AgentMessageRequest, AgentTarget, AgentWaitRequest,
                    OrdinaryInvocationTarget,
                };
                use crate::text_commands::task_run_control as parse;
                let values = parts.collect::<Vec<_>>();
                let parsed = match command {
                    "/subagent-message" => parse::parse_subagent_control_args(
                        &values,
                        parse::SUBAGENT_MESSAGE_USAGE,
                        true,
                    ),
                    "/subagent-followup" => parse::parse_subagent_control_args(
                        &values,
                        parse::SUBAGENT_FOLLOWUP_USAGE,
                        true,
                    ),
                    "/subagent-interrupt" => parse::parse_subagent_control_args(
                        &values,
                        parse::SUBAGENT_INTERRUPT_USAGE,
                        false,
                    ),
                    "/subagent-wait" => parse::parse_subagent_wait_args(&values),
                    _ => return None,
                };
                let parsed = match parsed {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "ordinary invocation target is incomplete".into(),
                            },
                        )
                        .await;
                        return Some(ChannelTaskRunControl::Reply(error));
                    }
                };
                let (runtime, store, source) = match self
                    .current_scoped_task_run(conv, Some(&parsed.run_id))
                    .await
                {
                    Ok(value) => value,
                    Err(error) => {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::NotAdmitted {
                                reason: "original invocation Run scope was not available".into(),
                            },
                        )
                        .await;
                        return Some(ChannelTaskRunControl::Reply(error));
                    }
                };
                // 原消息所属Run/工作区先选定；只观察该会话已存在的executor，
                // 不创建新Agent，不从GUI焦点或全局投影补找服务。
                let result:Result<serde_json::Value,AgentControlError>=async {
                    let database=store.sqlite_database().ok_or_else(||AgentControlError::TargetUnavailable("original invocation SQL owner unavailable".into()))?;
                    if parsed.scope_generation!=database.product_data_generation() {
                        return Err(AgentControlError::TargetUnavailable("ordinary invocation database generation changed".into()));
                    }
                    let target=AgentTarget::AgentInvocation{target:OrdinaryInvocationTarget {
                        workspace_id:runtime.execution_scope().workspace_id().to_owned(),
                        parent_run_id:parsed.run_id,session_id:parsed.session_id,
                        execution_id:parsed.execution_id,scope_generation:parsed.scope_generation,
                    }};
                    let service=if command=="/subagent-wait" {
                        AgentControlService::for_invocation_reads(&runtime,self.admission.app_state.agent_router.clone(),self.admission.app_state.workspace.registry.clone())?
                    } else {
                        let pool=runtime.pool().ok_or_else(||AgentControlError::TargetUnavailable("original invocation pool unavailable".into()))?;
                        let executor=pool.existing_invocation_executor(&source.run.conversation_id).await
                            .map_err(|error|AgentControlError::Runtime(error.to_string()))?
                            .ok_or_else(||AgentControlError::TargetUnavailable("original invocation executor is no longer live; no replacement created".into()))?;
                        AgentControlService::for_invocations(&runtime,&executor,self.admission.app_state.agent_router.clone(),self.admission.app_state.workspace.registry.clone())?
                    };
                    let value=if command=="/subagent-wait" {
                        serde_json::to_value(service.wait(AgentWaitRequest {targets:vec![target],after_cursor:None,timeout_ms:1000},None).await?)
                    } else if command=="/subagent-interrupt" {
                        let command_id=parsed.command_id.ok_or_else(||AgentControlError::Invalid("ordinary cancellation requires its original command id".into()))?;
                        serde_json::to_value(service.interrupt(AgentInterruptRequest{target,reason:"原IM用户请求取消此调用".into(),command_id}).await?)
                    } else {
                        // Follow-up是对这个活动调用的安全边界消息；不重建已退役
                        // 的next-attempt/DAG指导，也不把accepted当作已读或完成。
                        let text=parsed.instruction.ok_or_else(||AgentControlError::Invalid("ordinary invocation message is absent".into()))?;
                        serde_json::to_value(service.message(AgentMessageRequest {target,text,command_id:parsed.command_id,
                            message_id:None,correlation_id:None,delivery:AgentMessageDelivery::Live,from:None}).await?)
                    };
                    value.map_err(|error|AgentControlError::Runtime(error.to_string()))
                }.await;
                let reply = match result {
                    Ok(receipt) => {
                        let rejected = receipt.get("status").and_then(serde_json::Value::as_str)
                            == Some("rejected");
                        report_channel_control(
                            &control,
                            if rejected {
                                ControlEffectOutcome::Rejected {
                                    reason: "original invocation control rejected the request"
                                        .into(),
                                }
                            } else {
                                ControlEffectOutcome::Applied
                            },
                        )
                        .await;
                        receipt.to_string()
                    }
                    Err(error) => {
                        let reason = format!(
                            "original invocation control did not confirm settlement: {error}"
                        );
                        let outcome = if matches!(
                            &error,
                            AgentControlError::Runtime(_) | AgentControlError::Router(_)
                        ) {
                            ControlEffectOutcome::Unknown { reason }
                        } else {
                            ControlEffectOutcome::Rejected { reason }
                        };
                        report_channel_control(&control, outcome).await;
                        format!("Subagent control failed: {error}")
                    }
                };
                return Some(ChannelTaskRunControl::Reply(reply));
            }
            if command == "/task-goal" {
                let values = parts.collect::<Vec<_>>();
                let parsed =
                    match crate::text_commands::task_run_control::parse_run_goal_update_args(
                        &values,
                    ) {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::Rejected {
                                    reason: "Task control arguments are invalid".to_string(),
                                },
                            )
                            .await;
                            return Some(ChannelTaskRunControl::Reply(error));
                        }
                    };
                let (_runtime, store, snapshot) = match self
                    .current_scoped_task_run(conv, parsed.requested_run_id.as_deref())
                    .await
                {
                    Ok(value) => value,
                    Err(error) => {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::NotAdmitted {
                                reason:
                                    "Task control parsing or target lookup did not admit an operation"
                                        .to_string(),
                            },
                        )
                        .await;
                        return Some(ChannelTaskRunControl::Reply(error));
                    }
                };
                let run_id = snapshot.run.run_id;
                let reply = match Self::task_runtime_io(
                    store,
                    "update channel TaskRun Goal",
                    move |store| {
                        store.update_run_goal(
                            &run_id,
                            parsed.expected_goal_revision,
                            &parsed.new_goal,
                            &parsed.reason,
                            crate::tasks::task_runtime::RunGoalActorSource::Channel,
                        )
                    },
                )
                .await
                {
                    Ok(run) => {
                        report_channel_control(&control, ControlEffectOutcome::Applied).await;
                        format!(
                            "TaskRun {} Goal updated to revision {}; update its task graph before resuming.",
                            run.run_id, run.goal_revision
                        )
                    }
                    Err(error) => {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Unknown {
                                reason:
                                    "Task Goal mutation did not confirm its original journal result"
                                        .to_string(),
                            },
                        )
                        .await;
                        format!("Unable to update TaskRun Goal: {error}")
                    }
                };
                return Some(ChannelTaskRunControl::Reply(reply));
            }
            let (action, budget_values, requested_run_id) = match command {
                "/task-run" => {
                    let action = parts.next().unwrap_or("status");
                    if !matches!(action, "status" | "pause" | "resume" | "cancel" | "budget") {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "Task control arguments are incomplete or unsupported"
                                    .to_string(),
                            },
                        )
                        .await;
                        return Some(ChannelTaskRunControl::Reply(
                            "Usage: /task-run [status|pause|resume|cancel] [run-id], or /task-run budget <tokens|none> <seconds|none> [run-id]".to_string(),
                        ));
                    }
                    if action == "budget" {
                        let Some(tokens) = parts.next() else {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::Rejected {
                                    reason: "Task control arguments are incomplete or unsupported"
                                        .to_string(),
                                },
                            )
                            .await;
                            return Some(ChannelTaskRunControl::Reply(
                                "Usage: /task-run budget <tokens|none> <seconds|none> [run-id]"
                                    .to_string(),
                            ));
                        };
                        let Some(time) = parts.next() else {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::Rejected {
                                    reason: "Task control arguments are incomplete or unsupported"
                                        .to_string(),
                                },
                            )
                            .await;
                            return Some(ChannelTaskRunControl::Reply(
                                "Usage: /task-run budget <tokens|none> <seconds|none> [run-id]"
                                    .to_string(),
                            ));
                        };
                        (action, Some((tokens, time)), parts.next())
                    } else {
                        (action, None, parts.next())
                    }
                }
                "/task-status" => ("status", None, parts.next()),
                "/task-pause" => ("pause", None, parts.next()),
                "/task-resume" => ("resume", None, parts.next()),
                "/task-cancel" => ("cancel", None, parts.next()),
                "/task-budget" => {
                    let Some(tokens) = parts.next() else {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "Task control arguments are incomplete or unsupported"
                                    .to_string(),
                            },
                        )
                        .await;
                        return Some(ChannelTaskRunControl::Reply(
                            "Usage: /task-budget <tokens|none> <seconds|none> [run-id]".to_string(),
                        ));
                    };
                    let Some(time) = parts.next() else {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "Task control arguments are incomplete or unsupported"
                                    .to_string(),
                            },
                        )
                        .await;
                        return Some(ChannelTaskRunControl::Reply(
                            "Usage: /task-budget <tokens|none> <seconds|none> [run-id]".to_string(),
                        ));
                    };
                    ("budget", Some((tokens, time)), parts.next())
                }
                _ => return None,
            };
            let (runtime, store, snapshot) =
                match self.current_scoped_task_run(conv, requested_run_id).await {
                    Ok(value) => value,
                    Err(error) => {
                        report_channel_control(
                        &control,
                        ControlEffectOutcome::NotAdmitted {
                            reason:
                                "Task control parsing or target lookup did not admit an operation"
                                    .to_string(),
                        },
                    )
                    .await;
                        return Some(ChannelTaskRunControl::Reply(error));
                    }
                };
            let run_id = snapshot.run.run_id.clone();
            let reply = match action {
                "status" => {
                    report_channel_control(&control, ControlEffectOutcome::Applied).await;
                    format_channel_task_run_status(&snapshot)
                }
                "pause" => {
                    let owned_run_id = run_id.clone();
                    match Self::task_runtime_io(
                        store.clone(),
                        "pause channel TaskRun",
                        move |store| store.request_pause(&owned_run_id),
                    )
                    .await
                    {
                        Ok(true) => {
                            report_channel_control(&control, ControlEffectOutcome::Applied).await;
                            format!("TaskRun {run_id} paused.")
                        }
                        Ok(false) => {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::Rejected {
                                    reason: "The original TaskRun owner found no pausable run"
                                        .to_string(),
                                },
                            )
                            .await;
                            format!("TaskRun {run_id} is not actively pausable.")
                        }
                        Err(error) => {
                            report_channel_control(&control, ControlEffectOutcome::Unknown { reason: "TaskRun pause request did not confirm its original journal result".to_string() }).await;
                            format!("Unable to pause TaskRun {run_id}: {error}")
                        }
                    }
                }
                "cancel" => {
                    let owned_run_id = run_id.clone();
                    match Self::task_runtime_io(
                        store.clone(),
                        "cancel channel TaskRun",
                        move |store| store.request_cancel(&owned_run_id),
                    )
                    .await
                    {
                        Ok(true) => {
                            report_channel_control(&control, ControlEffectOutcome::Applied).await;
                            format!("TaskRun {run_id} cancelled.")
                        }
                        Ok(false) => {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::Rejected {
                                    reason: "The original TaskRun is already terminal".to_string(),
                                },
                            )
                            .await;
                            format!("TaskRun {run_id} is already terminal.")
                        }
                        Err(error) => {
                            report_channel_control(&control, ControlEffectOutcome::Unknown { reason: "TaskRun cancel request did not confirm its original journal result".to_string() }).await;
                            format!("Unable to cancel TaskRun {run_id}: {error}")
                        }
                    }
                }
                "resume" => {
                    if snapshot.run.status != crate::tasks::task_runtime::TaskRunStatus::Paused {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "The original TaskRun is not paused and cannot resume"
                                    .to_string(),
                            },
                        )
                        .await;
                        format!(
                            "TaskRun {run_id} is {}; resume requires paused.",
                            snapshot.run.status.as_str()
                        )
                    } else {
                        return Some(ChannelTaskRunControl::Resume {
                            expected: crate::tasks::task_runtime::TaskRunResumeIdentity::capture(
                                &snapshot,
                            ),
                            continuation_enabled: snapshot
                                .continuation
                                .as_ref()
                                .is_some_and(|continuation| continuation.enabled),
                            runtime: Box::new(runtime),
                        });
                    }
                }
                "budget" => {
                    let Some((token_value, time_value)) = budget_values else {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "Task control arguments are incomplete or unsupported"
                                    .to_string(),
                            },
                        )
                        .await;
                        return Some(ChannelTaskRunControl::Reply(
                            "Usage: /task-budget <tokens|none> <seconds|none> [run-id]".to_string(),
                        ));
                    };
                    let budgets = parse_channel_budget(token_value, "token").and_then(|tokens| {
                        parse_channel_budget(time_value, "time").map(|time| (tokens, time))
                    });
                    let budget_input_valid = budgets.is_ok();
                    let result = match budgets {
                        Ok((tokens, time)) => {
                            let owned_run_id = run_id.clone();
                            Self::task_runtime_io(
                                store,
                                "update channel TaskRun budgets",
                                move |store| {
                                    store.update_run_continuation_budgets(
                                        &owned_run_id,
                                        tokens,
                                        time,
                                    )
                                },
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    match result {
                        Ok(_) => {
                            report_channel_control(&control, ControlEffectOutcome::Applied).await;
                            format!("TaskRun {run_id} budgets updated.")
                        }
                        Err(error) => {
                            report_channel_control(&control, if budget_input_valid {
                                ControlEffectOutcome::Unknown { reason: "TaskRun budget mutation did not confirm its original journal result".to_string() }
                            } else { ControlEffectOutcome::Rejected { reason: "TaskRun budget arguments are invalid".to_string() } }).await;
                            format!("Unable to update TaskRun {run_id} budgets: {error}")
                        }
                    }
                }
                _ => {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Rejected {
                            reason: "The TaskRun action is unsupported".to_string(),
                        },
                    )
                    .await;
                    "Unsupported TaskRun command.".to_string()
                }
            };
            Some(ChannelTaskRunControl::Reply(reply))
        })
    }

    pub(super) fn control_command_response<'a>(
        &'a self,
        message: &'a str,
        conv: &'a str,
        agent_conv: &'a str,
        cache_id: &'a str,
        active_surface_id: &'a ChannelSurfaceIdentity,
        control: Option<ControlEffectObserver>,
    ) -> futures::future::BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let mut parts = message.trim().splitn(2, char::is_whitespace);
            let command = parts.next()?;
            let argument = parts.next().map(str::trim).unwrap_or_default();
            match command {
                "/tools" => {
                    let runtime = match self.control_runtime().await {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::NotAdmitted {
                                    reason: "Tool control runtime was unavailable before dispatch"
                                        .to_string(),
                                },
                            )
                            .await;
                            return Some(format!("Workspace runtime is unavailable: {error}"));
                        }
                    };
                    let result = crate::tool_control::execute_tool_control_command_result(
                        &self.admission.app_state,
                        &runtime.primary_agent(),
                        argument,
                    )
                    .await;
                    Some(match result {
                        Ok(text) => {
                            report_channel_control(&control, ControlEffectOutcome::Applied).await;
                            text
                        }
                        Err(error) => {
                            let effect = match &error {
                                crate::tool_control::ToolControlCommandError::InvalidInput(_) => ControlEffectOutcome::Rejected { reason: "Tool control syntax was rejected before policy dispatch".to_string() },
                                crate::tool_control::ToolControlCommandError::Unavailable(_) => ControlEffectOutcome::NotAdmitted { reason: "The read-only tool control owner did not produce a result".to_string() },
                                crate::tool_control::ToolControlCommandError::Operation(_) => ControlEffectOutcome::Unknown { reason: "The original tool policy owner returned an error without a no-effect proof".to_string() },
                            };
                            report_channel_control(&control, effect).await;
                            error.to_string()
                        }
                    })
                }
                "/workflow" => {
                    // Keep the original control identity and durable rejection;
                    // retired graph commands never enter an execution owner.
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Rejected {
                            reason: "Echo does not support application workflows".into(),
                        },
                    )
                    .await;
                    Some("Echo 不支持应用工作流；请使用主 Agent、Todo 或按需委派。".into())
                }
                "/compact" | "/compress" => {
                    let focus = (!argument.is_empty()).then(|| argument.to_string());
                    let runtime = match self.control_runtime().await {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::NotAdmitted {
                                    reason: "Compression runtime was unavailable before admission"
                                        .to_string(),
                                },
                            )
                            .await;
                            return Some(format!("Workspace runtime is unavailable: {error}"));
                        }
                    };
                    if let Err(error) = self
                        .settle_pending_retirement_for_runtime(
                            &runtime,
                            conv,
                            agent_conv,
                            active_surface_id,
                        )
                        .await
                    {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Unknown {
                                reason:
                                    "Compression retirement/preparation did not settle conclusively"
                                        .to_string(),
                            },
                        )
                        .await;
                        return Some(error);
                    }
                    let turn_id = format!("channel-compression:{}", uuid::Uuid::new_v4());
                    let lease = match runtime
                        .begin_turn(
                            &self.admission.foreground_turns,
                            ForegroundTurnSurface::Channel,
                            conv,
                            turn_id.clone(),
                        )
                        .await
                    {
                        Ok(lease) => lease,
                        Err(error) => {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::NotAdmitted {
                                    reason:
                                        "The original foreground owner did not admit compression"
                                            .to_string(),
                                },
                            )
                            .await;
                            return Some(format!("Unable to admit compression: {error}"));
                        }
                    };
                    if let Err(message) = self.publish_active_turn(
                        active_surface_id,
                        conv,
                        agent_conv,
                        &runtime,
                        &turn_id,
                    ) {
                        let settlement = settle_channel_turn_after_input_observers(
                            lease,
                            crate::chat_driver::TurnOutcome::Cancelled,
                        )
                        .await;
                        let typed = if settlement.is_ok() {
                            ControlEffectOutcome::NotAdmitted {
                                reason: "Compression never reached its business operation"
                                    .to_string(),
                            }
                        } else {
                            ControlEffectOutcome::Unknown {
                                reason: "Compression preparation foreground settlement is unknown"
                                    .to_string(),
                            }
                        };
                        report_channel_control(&control, typed).await;
                        return Some(match settlement {
                            Ok(_) => message,
                            Err(error) => {
                                format!("{message}; foreground settlement failed: {error}")
                            }
                        });
                    }
                    let active_owner = ChannelActiveTurnOwner::new(
                        Arc::clone(&self.active_turns),
                        active_surface_id.clone(),
                        turn_id.clone(),
                    );
                    let receipts = match Self::generation_receipts(&runtime) {
                        Ok(receipts) => receipts,
                        Err(message) => {
                            let settlement = settle_channel_turn_after_input_observers(
                                lease,
                                crate::chat_driver::TurnOutcome::Failed(
                                    echo_agent::error::AgentFailure::message(
                                        "workspace_generation",
                                        message.clone(),
                                    ),
                                ),
                            )
                            .await;
                            drop(active_owner);
                            report_channel_control(&control, if settlement.is_ok() {
                                ControlEffectOutcome::NotAdmitted { reason: "Compression preparation did not enter the business operation".to_string() }
                            } else { ControlEffectOutcome::Unknown { reason: "Compression preparation settlement is unknown".to_string() } }).await;
                            return Some(match settlement {
                                Ok(_) => message,
                                Err(error) => {
                                    format!("{message}; foreground settlement failed: {error}")
                                }
                            });
                        }
                    };
                    self.record_runtime_owner(&runtime, conv, agent_conv);
                    let execution = match runtime.agent_for(agent_conv).await {
                        Ok(execution) => execution,
                        Err(error) => {
                            receipts.release_lifo();
                            let message = format!("AgentPool admission failed: {error}");
                            let settlement = settle_channel_turn_after_input_observers(
                                lease,
                                crate::chat_driver::TurnOutcome::Failed(
                                    echo_agent::error::AgentFailure::message(
                                        "agent_pool",
                                        error.to_string(),
                                    ),
                                ),
                            )
                            .await;
                            drop(active_owner);
                            report_channel_control(&control, if settlement.is_ok() {
                                ControlEffectOutcome::NotAdmitted { reason: "Compression preparation did not enter the business operation".to_string() }
                            } else { ControlEffectOutcome::Unknown { reason: "Compression preparation settlement is unknown".to_string() } }).await;
                            return Some(match settlement {
                                Ok(_) => message,
                                Err(error) => {
                                    format!("{message}; foreground settlement failed: {error}")
                                }
                            });
                        }
                    };
                    let agent = execution.agent();
                    let compression_hitl = self.human_loop_for_runtime(&runtime);
                    configure_channel_agent(&agent, cache_id, &compression_hitl, &runtime).await;
                    let workspace_io_receipt = runtime.workspace_io_receipt();
                    let app_state = Arc::clone(&self.admission.app_state);
                    let workspace_id = runtime.execution_scope().workspace_id().to_string();
                    let conversation_id = conv.to_string();
                    let agent_conversation_id = agent_conv.to_string();
                    let compression_turn_id = turn_id.clone();
                    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
                    let owner_control = control.clone();
                    if let Err(error) =
                        self.admission.foreground_turns
                            .supervise(lease, move |lease| async move {
                                let _request_provider=compression_hitl;
                                if let Some(observer) = owner_control.as_ref() { observer.defer_response(); }
                                let compression = app_state
                                    .conversations().compress_conversation_with_agent(
                                        &workspace_id,
                                        &conversation_id,
                                        &agent_conversation_id,
                                        &compression_turn_id,
                                        &agent,
                                        focus,
                                        workspace_io_receipt,
                                        Some(lease.cancellation_token()),
                                    )
                                    .await;
                                drop(execution);
                                receipts.release_lifo();
                                let compression_completed = compression.is_ok();
                                let (outcome, message) = match compression {
                                    Err(
                                        crate::manual_compression::ManualCompressionError::Cancelled,
                                    ) => (
                                        crate::chat_driver::TurnOutcome::Cancelled,
                                        "Context compression was cancelled.".to_string(),
                                    ),
                                    Ok(receipt) => (
                                        crate::chat_driver::TurnOutcome::Completed,
                                        format!(
                                            "Context compressed: {} -> {} messages, {} tokens saved.",
                                            receipt.messages_before,
                                            receipt.messages_after,
                                            receipt.tokens_saved()
                                        ),
                                    ),
                                    Err(error) => (
                                        crate::chat_driver::TurnOutcome::Failed(
                                            echo_agent::error::AgentFailure::message(
                                                error.code(),
                                                error.to_string(),
                                            ),
                                        ),
                                        format!("Context compression failed: {error}"),
                                    ),
                                };
                                let settlement = settle_channel_turn_after_input_observers(lease, outcome).await;
                                report_channel_control(&owner_control, settled_control_outcome(
                                    compression_completed,
                                    settlement.as_ref().is_ok_and(|outcome| matches!(outcome, crate::chat_driver::TurnOutcome::Completed)),
                                    "The compression operation or its original foreground settlement did not complete conclusively",
                                )).await;
                                let message = match settlement { Ok(_) => message, Err(error) => format!("{message}; foreground settlement failed: {error}") };
                                if let Some(observer) = owner_control.as_ref() { observer.send_response(message.clone()).await; }
                                drop(active_owner);
                                let _delivered = result_tx.send(message);
                            })
                    {
                        Self::clear_active_turn(&self.active_turns, active_surface_id, &turn_id);
                        report_channel_control(&control, ControlEffectOutcome::Unknown { reason: "Original compression supervision did not produce a confirmed owner".to_string() }).await;
                        return Some(format!("Unable to supervise compression: {error}"));
                    }
                    if control
                        .as_ref()
                        .is_some_and(ControlEffectObserver::is_durable_ingress)
                    {
                        if let Some(observer) = control.as_ref() {
                            observer.defer_response();
                        }
                        return Some(
                            "The original control owner is settling this operation.".to_string(),
                        );
                    }
                    Some(result_rx.await.unwrap_or_else(|_| {
                        "Compression owner ended without publishing its terminal result."
                            .to_string()
                    }))
                }
                "/stop" => {
                    let active = match self
                        .resolve_active_turn(active_surface_id, conv, agent_conv)
                        .await
                    {
                        Ok(active) => active,
                        Err(error) => {
                            report_channel_control(&control, ControlEffectOutcome::NotAdmitted { reason: "Stop could not inspect an original active turn before cancellation".to_string() }).await;
                            return Some(format!("Unable to inspect the active turn: {error}"));
                        }
                    };
                    let Some(active) = active else {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "There is no original channel turn to stop".to_string(),
                            },
                        )
                        .await;
                        return Some("No active channel turn to stop.".to_string());
                    };
                    let workspace_id = active.runtime.execution_scope().workspace_id();
                    let result = channel_cancel_root(
                        &self.admission.foreground_turns,
                        workspace_id,
                        &active.conversation_id,
                        &active.turn_id,
                    )
                    .await;
                    let barrier_complete = channel_cancel_barrier_complete(
                        &self.admission.foreground_turns,
                        workspace_id,
                        &active.conversation_id,
                        &active.turn_id,
                        &result,
                    );
                    if barrier_complete {
                        Self::clear_active_turn(
                            &self.active_turns,
                            active_surface_id,
                            &active.turn_id,
                        );
                    }
                    let effect = match (&result, barrier_complete) {
                        (Ok(_), true) => ControlEffectOutcome::Applied,
                        (Err(ForegroundTurnError::NoActiveTurn { .. }), true) => ControlEffectOutcome::Rejected {
                            reason: "The original channel turn was already physically settled".to_string(),
                        },
                        _ => ControlEffectOutcome::Unknown { reason: "Original stop cancellation/settlement did not prove the physical barrier".to_string() },
                    };
                    report_channel_control(&control, effect).await;
                    Some(match result {
                        Ok(settlement) => format!(
                            "Turn {} settled as {}.",
                            settlement.turn_id,
                            settlement.outcome.status()
                        ),
                        Err(ForegroundTurnError::NoActiveTurn { .. }) if barrier_complete => {
                            "The channel turn already settled.".to_string()
                        }
                        Err(ForegroundTurnError::NoActiveTurn { .. }) => {
                            "The channel turn is still active; retry /stop.".to_string()
                        }
                        Err(error) => format!("Unable to stop the active turn: {error}"),
                    })
                }
                "/cancel" => {
                    let message = match self.hitl.try_resolve_message("/cancel") {
                        ChannelHumanLoopResolution::NoPending => {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::Rejected {
                                    reason: "No pending HITL request exists".to_string(),
                                },
                            )
                            .await;
                            "No pending approval or input request to cancel.".to_string()
                        }
                        ChannelHumanLoopResolution::Resolved(message) => {
                            report_channel_control(&control, ControlEffectOutcome::Applied).await;
                            message
                        }
                        ChannelHumanLoopResolution::Rejected(message) => {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::Rejected {
                                    reason:
                                        "The original HITL provider rejected the cancel request"
                                            .to_string(),
                                },
                            )
                            .await;
                            message
                        }
                    };
                    Some(message)
                }
                "/reset" => {
                    let active = match self
                        .resolve_active_turn(active_surface_id, conv, agent_conv)
                        .await
                    {
                        Ok(active) => active,
                        Err(error) => {
                            report_channel_control(&control, ControlEffectOutcome::NotAdmitted { reason: "Reset could not inspect its original turn before any cancellation".to_string() }).await;
                            return Some(format!("Unable to inspect the active turn: {error}"));
                        }
                    };
                    let runtime = match active.as_ref() {
                        Some(active) => active.runtime.clone(),
                        None => match self.control_runtime().await {
                            Ok(runtime) => runtime,
                            Err(error) => {
                                report_channel_control(
                                    &control,
                                    ControlEffectOutcome::NotAdmitted {
                                        reason:
                                            "Reset runtime was unavailable before any cancellation"
                                                .to_string(),
                                    },
                                )
                                .await;
                                return Some(format!("Workspace runtime is unavailable: {error}"));
                            }
                        },
                    };
                    self.record_runtime_owner(&runtime, conv, agent_conv);
                    ChannelSessionCoordinator::mark_incarnation_pending(
                        &self.pending_retirement,
                        &self.session_instance.incarnation_id(),
                    );
                    let reset_obligations = self.pending_runtime_obligations();
                    let cancellation_attempted = active.is_some();
                    if let Some(active) = active.as_ref() {
                        let result = channel_cancel_root(
                            &self.admission.foreground_turns,
                            active.runtime.execution_scope().workspace_id(),
                            &active.conversation_id,
                            &active.turn_id,
                        )
                        .await;
                        let barrier_complete = channel_cancel_barrier_complete(
                            &self.admission.foreground_turns,
                            active.runtime.execution_scope().workspace_id(),
                            &active.conversation_id,
                            &active.turn_id,
                            &result,
                        );
                        if barrier_complete {
                            Self::clear_active_turn(
                                &self.active_turns,
                                active_surface_id,
                                &active.turn_id,
                            );
                        }
                        if let Err(error) = result
                            && !matches!(error, ForegroundTurnError::NoActiveTurn { .. })
                        {
                            report_channel_control(&control, ControlEffectOutcome::Unknown { reason: "Reset attempted to cancel the original turn but its settlement failed".to_string() }).await;
                            return Some(format!(
                                "Unable to reset before the active turn settles: {error}"
                            ));
                        }
                        if !barrier_complete {
                            report_channel_control(&control, ControlEffectOutcome::Unknown { reason: "Reset attempted cancellation without a confirmed physical barrier".to_string() }).await;
                            return Some(
                                "Unable to reset before the active turn settles; retry /reset."
                                    .to_string(),
                            );
                        }
                    }
                    let reset_turn_id = uuid::Uuid::new_v4().to_string();
                    let reset_lease = match runtime
                        .begin_turn(
                            &self.admission.foreground_turns,
                            ForegroundTurnSurface::Channel,
                            conv,
                            reset_turn_id.clone(),
                        )
                        .await
                    {
                        Ok(lease) => lease,
                        Err(
                            crate::conversation_deletion::ConversationDeletionError::Foreground(
                                ForegroundTurnError::Busy { active_turn_id, .. },
                            ),
                        ) => {
                            report_channel_control(
                                &control,
                                reset_pre_effect_outcome(
                                    cancellation_attempted,
                                    "The original foreground owner did not admit reset",
                                ),
                            )
                            .await;
                            return Some(format!(
                                "Turn {active_turn_id} started before reset admission; stop it and retry."
                            ));
                        }
                        Err(error) => {
                            report_channel_control(
                                &control,
                                reset_pre_effect_outcome(
                                    cancellation_attempted,
                                    "The original foreground owner did not admit reset",
                                ),
                            )
                            .await;
                            return Some(format!("Unable to admit reset: {error}"));
                        }
                    };
                    if let Err(message) = self.publish_active_turn(
                        active_surface_id,
                        conv,
                        agent_conv,
                        &runtime,
                        &reset_turn_id,
                    ) {
                        let settlement = settle_channel_turn_after_input_observers(
                            reset_lease,
                            crate::chat_driver::TurnOutcome::Cancelled,
                        )
                        .await;
                        report_channel_control(
                            &control,
                            if settlement.is_ok() {
                                reset_pre_effect_outcome(
                                    cancellation_attempted,
                                    "Reset did not reach the retirement/rotation operation",
                                )
                            } else {
                                ControlEffectOutcome::Unknown {
                                    reason: "Reset preparation foreground settlement is unknown"
                                        .to_string(),
                                }
                            },
                        )
                        .await;
                        return Some(match settlement {
                            Ok(_) => message,
                            Err(error) => {
                                format!("{message}; foreground settlement failed: {error}")
                            }
                        });
                    }
                    let generation_receipts = match Self::generation_receipts(&runtime) {
                        Ok(receipts) => receipts,
                        Err(message) => {
                            let settlement = settle_channel_turn_after_input_observers(
                                reset_lease,
                                crate::chat_driver::TurnOutcome::Failed(
                                    echo_agent::error::AgentFailure::message(
                                        "workspace_generation",
                                        message.clone(),
                                    ),
                                ),
                            )
                            .await;
                            Self::clear_active_turn(
                                &self.active_turns,
                                active_surface_id,
                                &reset_turn_id,
                            );
                            report_channel_control(&control, if settlement.is_ok() {
                                reset_pre_effect_outcome(cancellation_attempted, "Reset generation admission did not reach the retirement/rotation operation")
                            } else { ControlEffectOutcome::Unknown { reason: "Reset generation foreground settlement is unknown".to_string() } }).await;
                            return Some(match settlement {
                                Ok(_) => message,
                                Err(error) => {
                                    format!("{message}; foreground settlement failed: {error}")
                                }
                            });
                        }
                    };
                    let hitl = Arc::clone(&self.hitl);
                    let session_instance = self.session_instance.clone();
                    let session_coordinator = Arc::clone(&self.session_coordinator);
                    let incarnation_fault = Arc::clone(&self.incarnation_fault);
                    let pending_retirement = Arc::clone(&self.pending_retirement);
                    let active_turns = Arc::clone(&self.active_turns);
                    let reset_turn_id_for_owner = reset_turn_id.clone();
                    let active_surface_id_for_owner = active_surface_id.clone();
                    let active_owner = ChannelActiveTurnOwner::new(
                        Arc::clone(&active_turns),
                        active_surface_id_for_owner.clone(),
                        reset_turn_id_for_owner.clone(),
                    );
                    let app_state = Arc::clone(&self.admission.app_state);
                    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
                    let owner_control = control.clone();
                    if let Err(error) =
                        self.admission.foreground_turns
                            .supervise(reset_lease, move |reset_lease| async move {
                                if let Some(observer) = owner_control.as_ref() { observer.defer_response(); }
                                let _active_owner = active_owner;
                                hitl.reject_all("Conversation reset by user").await;
                                let retirement_obligations = reset_obligations.clone();
                                let retirement_gate = Arc::clone(&pending_retirement);
                                let retirement = await_channel_retirement(
                                    reset_lease.cancellation_token(),
                                    async move {
                                        let mut retirement_holds =
                                            Vec::with_capacity(retirement_obligations.len());
                                        for obligation in &retirement_obligations {
                                            let runtime = app_state
                                                .workspace_access().chat_runtime_for_scope(
                                                    &obligation.key.workspace_id,
                                                )
                                                .await
                                                .map_err(|error| error.to_string())?;
                                            let workspace = runtime.workspace_io_receipt();
                                            if workspace.host_generation()
                                                != obligation.key.workspace_generation
                                            {
                                                return Err(format!(
                                                    "workspace {} generation changed before reset cleanup",
                                                    obligation.key.workspace_id
                                                ));
                                            }
                                            let pool = runtime.pool().ok_or_else(|| {
                                                "The recorded workspace has no AgentPool.".to_string()
                                            })?;
                                            let retirement = pool
                                                .begin_conversation_retirement(
                                                    &obligation.key.runtime_state_id,
                                                )
                                                .map_err(|error| error.to_string())?;
                                            pool.drain_conversation_retirement(&retirement)
                                                .await
                                                .map_err(|error| error.to_string())?;
                                            if let Some(recorded) = retirement_gate
                                                .lock()
                                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                                .get_mut(&obligation.key)
                                            {
                                                recorded.phase = ChannelRetirementPhase::GcPending;
                                            }
                                            Self::clear_runtime_incarnation(
                                                &runtime,
                                                &obligation.product_conversation_id,
                                                &obligation.key.runtime_state_id,
                                            )
                                            .await?;
                                            retirement_holds.push((pool, retirement));
                                        }
                                        Ok(retirement_holds)
                                    },
                                )
                                .await;
                                let (outcome, message) = match retirement {
                                    Ok(retirement_holds) => {
                                        match session_coordinator.rotate(
                                            &active_surface_id_for_owner,
                                            &session_instance,
                                        ) {
                                            Ok(_) => {
                                                {
                                                    let mut pending = pending_retirement
                                                        .lock()
                                                        .unwrap_or_else(|poisoned| {
                                                            poisoned.into_inner()
                                                        });
                                                    for obligation in &reset_obligations {
                                                        pending.remove(&obligation.key);
                                                    }
                                                }
                                                drop(retirement_holds);
                                                (
                                                    crate::chat_driver::TurnOutcome::Completed,
                                                    "Conversation reset with a clean model context; product history remains available."
                                                        .to_string(),
                                                )
                                            }
                                            Err(error) => (
                                                {
                                                    *incarnation_fault
                                                        .lock()
                                                        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                                        Some(error.clone());
                                                    crate::chat_driver::TurnOutcome::Failed(
                                                        echo_agent::error::AgentFailure::message(
                                                            "channel_session_incarnation",
                                                            error.clone(),
                                                        ),
                                                    )
                                                },
                                                format!("Conversation reset failed closed after coordinator rejection: {error}"),
                                            ),
                                        }
                                    }
                                    Err(error) => channel_retirement_terminal(error),
                                };
                                generation_receipts.release_lifo();
                                let rotation_completed = matches!(outcome, crate::chat_driver::TurnOutcome::Completed);
                                let settlement = settle_channel_turn_after_input_observers(reset_lease, outcome).await;
                                // Only this supervised original reset owner knows
                                // rotation AND physical foreground settlement.
                                report_channel_control(&owner_control, settled_control_outcome(
                                    rotation_completed,
                                    settlement.as_ref().is_ok_and(|outcome| matches!(outcome, crate::chat_driver::TurnOutcome::Completed)),
                                    "Reset retirement/rotation or its original foreground settlement did not complete conclusively",
                                )).await;
                                let message = match settlement { Ok(_) => message, Err(error) => format!("{message}; foreground settlement failed: {error}") };
                                if let Some(observer) = owner_control.as_ref() { observer.send_response(message.clone()).await; }
                                Self::clear_active_turn(
                                    &active_turns,
                                    &active_surface_id_for_owner,
                                    &reset_turn_id_for_owner,
                                );
                                let _delivered = result_tx.send(message);
                            })
                    {
                        Self::clear_active_turn(&self.active_turns, active_surface_id, &reset_turn_id);
                        report_channel_control(&control, ControlEffectOutcome::Unknown { reason: "The original reset supervision did not produce a confirmed owner".to_string() }).await;
                        return Some(format!("Unable to supervise reset settlement: {error}"));
                    }
                    if control
                        .as_ref()
                        .is_some_and(ControlEffectObserver::is_durable_ingress)
                    {
                        if let Some(observer) = control.as_ref() {
                            observer.defer_response();
                        }
                        return Some(
                            "The original control owner is settling this operation.".to_string(),
                        );
                    }
                    Some(result_rx.await.unwrap_or_else(|_| {
                        "Reset owner ended without publishing its terminal result.".to_string()
                    }))
                }
                _ => None,
            }
        })
    }

    pub(super) fn dispatch_channel_extension<'a>(
        &'a self,
        msg: echo_agent::channels::InboundMessage,
        control: Option<ControlEffectObserver>,
        identity: ChannelDispatchIdentity,
        extension_input: ChannelExtensionInput,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<ChannelHandlerResponse<'a>>> {
        Box::pin(async move {
            let (conv, incarnation_id, agent_conv, active_surface_id, _cache_id) = identity;
            let retirement_runtime = match self.control_runtime().await {
                Ok(runtime) => runtime,
                Err(error) => {
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Workspace runtime is unavailable: {error}"),
                    ));
                }
            };
            if let Err(error) = self
                .settle_pending_retirement_for_runtime(
                    &retirement_runtime,
                    &conv,
                    &agent_conv,
                    &active_surface_id,
                )
                .await
            {
                return Ok(channel_immediate_response(&msg, error));
            }
            let turn_id = format!("channel-extension-turn:{}", msg.message_id);
            let (runtime, lease) = match self
                .begin_channel_turn(ForegroundTurnSurface::Channel, &conv, turn_id.clone())
                .await
            {
                Ok(lease) => lease,
                Err(crate::state::ScopedChatTurnError::Conversation(
                    crate::conversation_deletion::ConversationDeletionError::Foreground(
                        ForegroundTurnError::Busy { active_turn_id, .. },
                    ),
                )) => {
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Turn {active_turn_id} is still running; command was not applied."),
                    ));
                }
                Err(error) => {
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Unable to admit the Extension command: {error}"),
                    ));
                }
            };
            if let Err(message) =
                self.publish_active_turn(&active_surface_id, &conv, &agent_conv, &runtime, &turn_id)
            {
                let message = match settle_channel_turn_after_input_observers(
                    lease,
                    crate::chat_driver::TurnOutcome::Cancelled,
                )
                .await
                {
                    Ok(_) => message,
                    Err(error) => format!("{message}; foreground settlement failed: {error}"),
                };
                return Ok(channel_immediate_response(&msg, message));
            }
            let active_owner = ChannelActiveTurnOwner::new(
                Arc::clone(&self.active_turns),
                active_surface_id.clone(),
                turn_id.clone(),
            );
            self.record_runtime_owner(&runtime, &conv, &agent_conv);
            let app_state = self.admission.app_state.clone();
            let owner_control = control.clone();
            let operation_message = msg.clone();
            let operation = move |lease: crate::foreground_turn::ForegroundTurnLease| async move {
                let _active_owner = active_owner;
                let control = owner_control;
                let msg = operation_message;
                let scope = runtime.execution_scope().workspace_id().to_string();
                let receipt = match extension_input {
                    ChannelExtensionInput::Request(mut request) if msg.attachments.is_empty() => {
                        match channel_extension_scope_for_runtime(
                            app_state.as_ref(),
                            &runtime,
                            &msg.sender_id,
                            &incarnation_id,
                        )
                        .await
                        {
                            Ok(request_scope) => {
                                request.scope = Some(request_scope);
                                crate::extension_commands::ExtensionCommandDispatcher::new(
                                    app_state.clone(),
                                )
                                .dispatch(request, Some(runtime.clone()), conv.clone())
                                .await
                            }
                            Err(error) => {
                                crate::extension_commands::ExtensionCommandReceipt::failed(
                                    request.kind(),
                                    request.identity(),
                                    scope.clone(),
                                    error.to_string(),
                                )
                            }
                        }
                    }
                    ChannelExtensionInput::Request(request) => {
                        crate::extension_commands::ExtensionCommandReceipt::failed(
                            request.kind(),
                            request.identity(),
                            scope.clone(),
                            "Channel Extension management commands do not accept attachments",
                        )
                    }
                    ChannelExtensionInput::ParseFailure {
                        kind,
                        identity,
                        error,
                    } => crate::extension_commands::ExtensionCommandReceipt::failed(
                        kind,
                        identity,
                        scope.clone(),
                        error,
                    ),
                };
                let extension_settled = matches!(
                    receipt.status(),
                    crate::extension_commands::ExtensionCommandStatus::Settled
                );
                let message = receipt.display_message();
                let outcome = crate::text_commands::extension_receipt_terminal(&receipt);
                let sink = crate::chat_event_log::bind_surface_chat_sink(
                    crate::chat_event_log::ChatSurface::Channel,
                    Arc::new(ChannelManagementJournalSink),
                    runtime.chat_events(),
                    runtime.tool_executions(),
                    scope,
                    Some(conv.clone()),
                    turn_id,
                );
                if !sink.on_event(crate::chat_driver::ChatDriverEvent::ExtensionReceipt(
                    Box::new(receipt),
                )) {
                    let failure = crate::chat_driver::TurnOutcome::Failed(
                        echo_agent::error::AgentFailure::message(
                            "channel_journal",
                            "Channel journal rejected the Extension receipt",
                        ),
                    );
                    let settlement =
                        settle_channel_turn_after_input_observers(lease, failure).await;
                    let message = settlement.err().map_or_else(
                    || "Channel journal rejected the Extension receipt.".to_string(),
                    |error| format!("Channel journal rejected the Extension receipt; foreground settlement failed: {error}"),
                );
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Unknown {
                            reason:
                                "The original extension receipt/journal safe point did not settle"
                                    .to_string(),
                        },
                    )
                    .await;
                    return message;
                }
                let terminal_delivered =
                    sink.on_event(crate::chat_driver::ChatDriverEvent::TurnStatus {
                        status: outcome.status().to_string(),
                    });
                if !terminal_delivered {
                    let failure = crate::chat_driver::TurnOutcome::Failed(
                        echo_agent::error::AgentFailure::message(
                            "channel_journal",
                            "Channel journal rejected the Extension terminal",
                        ),
                    );
                    let settlement =
                        settle_channel_turn_after_input_observers(lease, failure).await;
                    let message = settlement.err().map_or_else(
                    || "Channel journal rejected the Extension terminal.".to_string(),
                    |error| format!("Channel journal rejected the Extension terminal; foreground settlement failed: {error}"),
                );
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Unknown {
                            reason:
                                "The original extension receipt/journal safe point did not settle"
                                    .to_string(),
                        },
                    )
                    .await;
                    return message;
                }
                let settlement = settle_channel_turn_after_input_observers(lease, outcome).await;
                report_channel_control(&control, settled_control_outcome(extension_settled,
                settlement.as_ref().is_ok_and(|outcome| matches!(outcome, crate::chat_driver::TurnOutcome::Completed)),
                "The original extension did not produce both a Settled receipt and completed foreground settlement",
            )).await;
                match settlement {
                    Ok(_) => message,
                    Err(error) => format!("{message}; foreground settlement failed: {error}"),
                }
            };
            if let Some(observer) = control
                .as_ref()
                .filter(|observer| observer.is_durable_ingress())
            {
                let owner_response = observer.clone();
                match self
                    .admission
                    .foreground_turns
                    .supervise(lease, move |lease| async move {
                        owner_response.defer_response();
                        let message = operation(lease).await;
                        owner_response.send_response(message).await;
                    }) {
                    Ok(()) => {
                        observer.defer_response();
                        return Ok(channel_immediate_response(
                            &msg,
                            "The original Extension owner is running.",
                        ));
                    }
                    Err(error) => {
                        observer
                            .report(ControlEffectOutcome::Unknown {
                                reason: format!(
                                    "Original Extension supervision was not confirmed: {error}"
                                ),
                            })
                            .await;
                        return Ok(channel_immediate_response(
                            &msg,
                            format!("Unable to supervise Extension: {error}"),
                        ));
                    }
                }
            }
            let message = operation(lease).await;
            Ok(channel_immediate_response(&msg, message))
        })
    }

    pub(super) fn dispatch_channel_reflection<'a>(
        &'a self,
        msg: echo_agent::channels::InboundMessage,
        control: Option<ControlEffectObserver>,
        identity: ChannelDispatchIdentity,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<ChannelHandlerResponse<'a>>> {
        Box::pin(async move {
            let (conv, _incarnation_id, agent_conv, _active_surface_id, _cache_id) = identity;
            if !msg.attachments.is_empty() {
                report_channel_control(
                    &control,
                    ControlEffectOutcome::Rejected {
                        reason: "Reflection controls do not accept attachments".to_string(),
                    },
                )
                .await;
                return Ok(channel_immediate_response(
                    &msg,
                    "/reflect does not accept attachments",
                ));
            }
            let runtime = match self.control_runtime().await {
                Ok(runtime) => runtime,
                Err(error) => {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::NotAdmitted {
                            reason: "The original reflection operation was not admitted"
                                .to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Reflection unavailable: {error}"),
                    ));
                }
            };
            let owner_control = control.clone();
            // 同一反思操作仍由原服务 owner 执行并结算；这里只固定堆上存放，
            // 防止控制分发的嵌套 future 耗尽正常线程栈。
            let operation = Box::pin(async move {
                let execution = match runtime.agent_for(&agent_conv).await {
                    Ok(execution) => execution,
                    Err(error) => {
                        report_channel_control(
                            &owner_control,
                            ControlEffectOutcome::NotAdmitted {
                                reason: "The original reflection operation was not admitted"
                                    .to_string(),
                            },
                        )
                        .await;
                        return format!("Reflection unavailable: {error}");
                    }
                };
                let agent = execution.agent();
                let message = match crate::reflection::reflect_session(
                    &runtime,
                    &agent,
                    Some(&conv),
                )
                .await
                {
                    Ok(receipt) => {
                        report_channel_control(&owner_control, ControlEffectOutcome::Applied).await;
                        render_channel_reflection_receipt(&receipt)
                    }
                    Err(error) => {
                        report_channel_control(&owner_control, ControlEffectOutcome::Unknown {
                        reason: "The original reflection operation returned an error without a no-effect proof".to_string(),
                    }).await;
                        format!("Reflection failed: {error}")
                    }
                };
                drop(execution);
                message
            });
            let message = if let Some(observer) = control
                .as_ref()
                .filter(|observer| observer.is_durable_ingress())
            {
                match self
                    .session_coordinator
                    .start_control_task(observer.clone(), operation)
                {
                    Ok(()) => {
                        observer.defer_response();
                        "The original reflection owner is running.".to_string()
                    }
                    Err(error) => {
                        observer
                            .report(ControlEffectOutcome::NotAdmitted {
                                reason: error.clone(),
                            })
                            .await;
                        format!("Reflection was not admitted: {error}")
                    }
                }
            } else {
                operation.await
            };
            Ok(channel_immediate_response(&msg, message))
        })
    }

    pub(super) fn dispatch_channel_developer<'a>(
        &'a self,
        msg: echo_agent::channels::InboundMessage,
        control: Option<ControlEffectObserver>,
        command: String,
        args: Vec<String>,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<ChannelHandlerResponse<'a>>> {
        Box::pin(async move {
            // Subscribe before dispatch so a fast shell cannot exit before
            // this channel starts observing its output.
            let terminal_events = self.admission.app_state.terminal.subscribe();
            let arg_refs = args.iter().map(String::as_str).collect::<Vec<_>>();
            let registry = crate::developer_commands::DeveloperCommandRegistry::new(
                self.admission.app_state.terminal.clone(),
            );
            return match registry.execute(&command, &arg_refs).await {
                Ok(output) => {
                    // This receipt is the registry's actual registered operation
                    // result, independent of any attached terminal/render stream.
                    report_channel_control(&control, ControlEffectOutcome::Applied).await;
                    if control
                        .as_ref()
                        .is_some_and(ControlEffectObserver::is_durable_ingress)
                    {
                        return Ok(channel_immediate_response(&msg, output.message));
                    }
                    match output.attached_terminal {
                        Some(terminal_id) => {
                            Ok(ChannelHandlerResponse::Stream(channel_terminal_stream(
                                &msg,
                                output.message,
                                terminal_events,
                                terminal_id,
                            )))
                        }
                        None => Ok(channel_immediate_response(&msg, output.message)),
                    }
                }
                Err(error) => {
                    // The registry error does not prove no child/operation was
                    // admitted. Never infer retry safety from its display text.
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Unknown {
                            reason:
                                "Developer registry returned an error without a no-admission proof"
                                    .to_string(),
                        },
                    )
                    .await;
                    Ok(channel_immediate_response(
                        &msg,
                        format!("/{command} failed: {error}"),
                    ))
                }
            };
        })
    }

    pub(super) fn dispatch_channel_extraction<'a>(
        &'a self,
        msg: echo_agent::channels::InboundMessage,
        control: Option<ControlEffectObserver>,
        identity: ChannelDispatchIdentity,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<ChannelHandlerResponse<'a>>> {
        Box::pin(async move {
            let (conv, _incarnation_id, agent_conv, active_surface_id, cache_id) = identity;
            use crate::structured_extraction::PreparedStructuredExtractionCommand;

            let command = msg
                .text
                .trim()
                .strip_prefix("/extract")
                .map(str::trim)
                .unwrap_or_default();
            let prepared = match self
                .admission
                .app_state
                .history
                .structured_extraction
                .parse_command(command)
            {
                Ok(prepared) => prepared,
                Err(error) => {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Rejected {
                            reason: "Structured extraction syntax is invalid".to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Structured extraction command failed: {error}"),
                    ));
                }
            };
            match prepared {
                PreparedStructuredExtractionCommand::Examples => {
                    let value = serde_json::to_value(
                        self.admission
                            .app_state
                            .history
                            .structured_extraction
                            .examples(),
                    )
                    .and_then(|value| serde_json::to_string_pretty(&value));
                    report_channel_control(
                        &control,
                        if value.is_ok() {
                            ControlEffectOutcome::Applied
                        } else {
                            ControlEffectOutcome::Rejected {
                                reason:
                                    "The read-only extraction control could not produce a result"
                                        .to_string(),
                            }
                        },
                    )
                    .await;
                    Ok(channel_immediate_response(
                        &msg,
                        value.unwrap_or_else(|error| {
                            format!("Structured extraction serialization failed: {error}")
                        }),
                    ))
                }
                PreparedStructuredExtractionCommand::Validate(schema) => {
                    let value = serde_json::to_value(
                        self.admission
                            .app_state
                            .history
                            .structured_extraction
                            .validate_schema(&schema),
                    )
                    .and_then(|value| serde_json::to_string_pretty(&value));
                    report_channel_control(
                        &control,
                        if value.is_ok() {
                            ControlEffectOutcome::Applied
                        } else {
                            ControlEffectOutcome::Rejected {
                                reason:
                                    "The read-only extraction control could not produce a result"
                                        .to_string(),
                            }
                        },
                    )
                    .await;
                    Ok(channel_immediate_response(
                        &msg,
                        value.unwrap_or_else(|error| {
                            format!("Structured extraction serialization failed: {error}")
                        }),
                    ))
                }
                PreparedStructuredExtractionCommand::Extract(request) => {
                    let runtime = match self.control_runtime().await {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            return Ok(channel_immediate_response(
                                &msg,
                                format!("Workspace runtime is unavailable: {error}"),
                            ));
                        }
                    };
                    if let Err(error) = self
                        .settle_pending_retirement_for_runtime(
                            &runtime,
                            &conv,
                            &agent_conv,
                            &active_surface_id,
                        )
                        .await
                    {
                        return Ok(channel_immediate_response(&msg, error));
                    }
                    let turn_id = format!("channel-extraction:{}", uuid::Uuid::new_v4());
                    let lease = match runtime
                        .begin_turn(
                            &self.admission.foreground_turns,
                            ForegroundTurnSurface::Channel,
                            &conv,
                            turn_id.clone(),
                        )
                        .await
                    {
                        Ok(lease) => lease,
                        Err(error) => {
                            return Ok(channel_immediate_response(
                                &msg,
                                format!("Unable to admit structured extraction: {error}"),
                            ));
                        }
                    };
                    if let Err(message) = self.publish_active_turn(
                        &active_surface_id,
                        &conv,
                        &agent_conv,
                        &runtime,
                        &turn_id,
                    ) {
                        let message = match settle_channel_turn_after_input_observers(
                            lease,
                            crate::chat_driver::TurnOutcome::Cancelled,
                        )
                        .await
                        {
                            Ok(_) => message,
                            Err(error) => {
                                format!("{message}; foreground settlement failed: {error}")
                            }
                        };
                        return Ok(channel_immediate_response(&msg, message));
                    }
                    let active_owner = ChannelActiveTurnOwner::new(
                        Arc::clone(&self.active_turns),
                        active_surface_id.clone(),
                        turn_id,
                    );
                    let receipts = match Self::generation_receipts(&runtime) {
                        Ok(receipts) => receipts,
                        Err(message) => {
                            let settlement = settle_channel_turn_after_input_observers(
                                lease,
                                crate::chat_driver::TurnOutcome::Failed(
                                    echo_agent::error::AgentFailure::message(
                                        "workspace_generation",
                                        message.clone(),
                                    ),
                                ),
                            )
                            .await;
                            let message = match settlement {
                                Ok(_) => message,
                                Err(error) => {
                                    format!("{message}; foreground settlement failed: {error}")
                                }
                            };
                            return Ok(channel_immediate_response(&msg, message));
                        }
                    };
                    self.record_runtime_owner(&runtime, &conv, &agent_conv);
                    let app_state = self.admission.app_state.clone();
                    let human_loop_provider = self.human_loop_for_runtime(&runtime);
                    let owner_control = control.clone();
                    let agent_conv = agent_conv.clone();
                    let cache_id = cache_id.clone();
                    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
                    let durable_control = control
                        .as_ref()
                        .is_some_and(ControlEffectObserver::is_durable_ingress);
                    let operation = move |lease: crate::foreground_turn::ForegroundTurnLease| async move {
                        if let Some(observer) = owner_control.as_ref() {
                            observer.defer_response();
                        }
                        let execution = match runtime.agent_for(&agent_conv).await {
                            Ok(execution) => execution,
                            Err(error) => {
                                receipts.release_lifo();
                                let message = format!("AgentPool admission failed: {error}");
                                let settlement = settle_channel_turn_after_input_observers(
                                    lease,
                                    crate::chat_driver::TurnOutcome::Failed(
                                        echo_agent::error::AgentFailure::message(
                                            "agent_pool",
                                            error.to_string(),
                                        ),
                                    ),
                                )
                                .await;
                                drop(active_owner);
                                let message = match settlement {
                                    Ok(_) => message,
                                    Err(error) => {
                                        format!("{message}; foreground settlement failed: {error}")
                                    }
                                };
                                if let Some(observer) = owner_control.as_ref() {
                                    observer.send_response(message.clone()).await;
                                }
                                let _ = result_tx.send(message);
                                return;
                            }
                        };
                        let agent = execution.agent();
                        configure_channel_agent(&agent, &cache_id, &human_loop_provider, &runtime)
                            .await;
                        let cancel = lease.cancellation_token();
                        let extraction = await_channel_operation(
                            cancel,
                            app_state
                                .history
                                .structured_extraction
                                .extract(&agent, request),
                        )
                        .await;
                        drop(execution);
                        receipts.release_lifo();
                        let extraction_completed = matches!(&extraction, Some(Ok(_)));
                        let (outcome, message) = match extraction {
                            None => (
                                crate::chat_driver::TurnOutcome::Cancelled,
                                "Structured extraction was cancelled.".to_string(),
                            ),
                            Some(Ok(extracted)) => (
                                crate::chat_driver::TurnOutcome::Completed,
                                serde_json::to_string_pretty(&extracted).unwrap_or_else(|error| {
                                    format!("Structured extraction serialization failed: {error}")
                                }),
                            ),
                            Some(Err(error)) => (
                                crate::chat_driver::TurnOutcome::Failed(
                                    echo_agent::error::AgentFailure::message(
                                        error.code(),
                                        error.to_string(),
                                    ),
                                ),
                                format!("Structured extraction failed: {error}"),
                            ),
                        };
                        let settlement =
                            settle_channel_turn_after_input_observers(lease, outcome).await;
                        report_channel_control(&owner_control, settled_control_outcome(extraction_completed,
                    settlement.as_ref().is_ok_and(|outcome| matches!(outcome, crate::chat_driver::TurnOutcome::Completed)),
                    "The original extraction or its foreground settlement did not complete conclusively",
                )).await;
                        let message = match settlement {
                            Ok(_) => message,
                            Err(error) => {
                                format!("{message}; foreground settlement failed: {error}")
                            }
                        };
                        if let Some(observer) = owner_control.as_ref() {
                            observer.send_response(message.clone()).await;
                        }
                        drop(active_owner);
                        let _ = result_tx.send(message);
                    };
                    if durable_control {
                        if let Err(error) =
                            self.admission.foreground_turns.supervise(lease, operation)
                        {
                            report_channel_control(
                                &control,
                                ControlEffectOutcome::Unknown {
                                    reason: "Original extraction supervision was not confirmed"
                                        .to_string(),
                                },
                            )
                            .await;
                            return Ok(channel_immediate_response(
                                &msg,
                                format!("Unable to supervise extraction: {error}"),
                            ));
                        }
                        if let Some(observer) = control.as_ref() {
                            observer.defer_response();
                        }
                        return Ok(channel_immediate_response(
                            &msg,
                            "The original extraction owner is running.",
                        ));
                    }
                    operation(lease).await;
                    let message = result_rx.await.unwrap_or_else(|_| {
                        "Original extraction owner ended without a terminal result.".to_string()
                    });
                    Ok(channel_immediate_response(&msg, message))
                }
            }
        })
    }

    pub(super) fn dispatch_channel_management<'a>(
        &'a self,
        msg: echo_agent::channels::InboundMessage,
        control: Option<ControlEffectObserver>,
        identity: ChannelDispatchIdentity,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<ChannelHandlerResponse<'a>>> {
        Box::pin(async move {
            let (conv, _incarnation_id, agent_conv, active_surface_id, cache_id) = identity;
            let retirement_runtime = match self.control_runtime().await {
                Ok(runtime) => runtime,
                Err(error) => {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::NotAdmitted {
                            reason: "Management workspace lookup refused before business dispatch"
                                .to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Workspace runtime is unavailable: {error}"),
                    ));
                }
            };
            if let Err(error) = self
                .settle_pending_retirement_for_runtime(
                    &retirement_runtime,
                    &conv,
                    &agent_conv,
                    &active_surface_id,
                )
                .await
            {
                report_channel_control(&control, ControlEffectOutcome::Unknown {
                    reason: "Original retirement owner did not confirm settlement before management dispatch".to_string(),
                }).await;
                return Ok(channel_immediate_response(&msg, error));
            }
            let command_id = uuid::Uuid::new_v4().to_string();
            let (runtime, lease) = match self
                .begin_channel_turn(ForegroundTurnSurface::Channel, &conv, command_id.clone())
                .await
            {
                Ok(lease) => lease,
                Err(crate::state::ScopedChatTurnError::Conversation(
                    crate::conversation_deletion::ConversationDeletionError::Foreground(
                        ForegroundTurnError::Busy { active_turn_id, .. },
                    ),
                )) => {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::NotAdmitted {
                            reason:
                                "Original management foreground was busy before command dispatch"
                                    .to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Turn {active_turn_id} is still running; command was not applied."),
                    ));
                }
                Err(error) => {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::NotAdmitted {
                            reason: "Original management foreground refused command admission"
                                .to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Unable to admit the command: {error}"),
                    ));
                }
            };
            if let Err(message) = self.publish_active_turn(
                &active_surface_id,
                &conv,
                &agent_conv,
                &runtime,
                &command_id,
            ) {
                let settlement = settle_channel_turn_after_input_observers(
                    lease,
                    crate::chat_driver::TurnOutcome::Cancelled,
                )
                .await;
                report_channel_control(
                    &control,
                    if settlement.is_ok() {
                        ControlEffectOutcome::NotAdmitted {
                            reason: "Management surface publication failed before dispatch"
                                .to_string(),
                        }
                    } else {
                        ControlEffectOutcome::Unknown {
                            reason: "Management publication failed with unsettled foreground"
                                .to_string(),
                        }
                    },
                )
                .await;
                let message = match settlement {
                    Ok(_) => message,
                    Err(error) => format!("{message}; foreground settlement failed: {error}"),
                };
                return Ok(channel_immediate_response(&msg, message));
            }
            let active_owner = ChannelActiveTurnOwner::new(
                Arc::clone(&self.active_turns),
                active_surface_id.clone(),
                command_id,
            );
            let generation_receipts = match Self::generation_receipts(&runtime) {
                Ok(receipts) => receipts,
                Err(message) => {
                    let settlement = settle_channel_turn_after_input_observers(
                        lease,
                        crate::chat_driver::TurnOutcome::Failed(
                            echo_agent::error::AgentFailure::message(
                                "workspace_generation",
                                message.clone(),
                            ),
                        ),
                    )
                    .await;
                    report_channel_control(
                        &control,
                        if settlement.is_ok() {
                            ControlEffectOutcome::NotAdmitted {
                                reason: "Management resource admission failed before dispatch"
                                    .to_string(),
                            }
                        } else {
                            ControlEffectOutcome::Unknown {
                                reason:
                                    "Management resource admission failed with unsettled foreground"
                                        .to_string(),
                            }
                        },
                    )
                    .await;
                    let message = match settlement {
                        Ok(_) => message,
                        Err(error) => {
                            format!("{message}; foreground settlement failed: {error}")
                        }
                    };
                    return Ok(channel_immediate_response(&msg, message));
                }
            };
            self.record_runtime_owner(&runtime, &conv, &agent_conv);
            let app_state = self.admission.app_state.clone();
            let human_loop_provider = self.human_loop_for_runtime(&runtime);
            let owner_control = control.clone();
            let command_text = msg.text.clone();
            let agent_conv = agent_conv.clone();
            let cache_id = cache_id.clone();
            let (result_tx, result_rx) = tokio::sync::oneshot::channel();
            let durable_control = control
                .as_ref()
                .is_some_and(ControlEffectObserver::is_durable_ingress);
            let operation = move |lease: crate::foreground_turn::ForegroundTurnLease| async move {
                if let Some(observer) = owner_control.as_ref() {
                    observer.defer_response();
                }
                let _active_owner = active_owner;
                let pool_execution = match runtime.agent_for(&agent_conv).await {
                    Ok(execution) => execution,
                    Err(error) => {
                        generation_receipts.release_lifo();
                        let message = format!("AgentPool admission failed: {error}");
                        let settlement = settle_channel_turn_after_input_observers(
                            lease,
                            crate::chat_driver::TurnOutcome::Failed(
                                echo_agent::error::AgentFailure::message(
                                    "agent_pool",
                                    message.clone(),
                                ),
                            ),
                        )
                        .await;
                        report_channel_control(
                            &owner_control,
                            if settlement.is_ok() {
                                ControlEffectOutcome::NotAdmitted {
                                    reason: "Management resource admission failed before dispatch"
                                        .to_string(),
                                }
                            } else {
                                ControlEffectOutcome::Unknown {
                                reason:
                                    "Management resource admission failed with unsettled foreground"
                                        .to_string(),
                            }
                            },
                        )
                        .await;
                        let message = match settlement {
                            Ok(_) => message,
                            Err(error) => {
                                format!("{message}; foreground settlement failed: {error}")
                            }
                        };
                        if let Some(observer) = owner_control.as_ref() {
                            observer.send_response(message.clone()).await;
                        }
                        let _ = result_tx.send(message);
                        return;
                    }
                };
                let agent = pool_execution.agent();
                configure_channel_agent(&agent, &cache_id, &human_loop_provider, &runtime).await;
                let product_data = app_state
                    .workspace_access()
                    .product_data_for_runtime(&runtime)
                    .await
                    .ok();
                let result =
                    if let Some(result) = channel_trace_response(&agent, &command_text).await {
                        result
                    } else if let Some(result) =
                        channel_analysis_response(product_data.as_ref(), &command_text).await
                    {
                        result
                    } else if let Some(result) =
                        channel_papers_response(product_data.as_ref(), &command_text).await
                    {
                        result
                    } else {
                        Err(crate::text_commands::ManagementCommandError::InvalidInput(
                            "Unsupported channel management command.".to_string(),
                        ))
                    };
                let response = ChannelManagementResponse::from_result(result);
                drop(pool_execution);
                generation_receipts.release_lifo();
                let ChannelManagementResponse {
                    message,
                    terminal,
                    effect,
                } = response;
                let settlement = settle_channel_turn_after_input_observers(lease, terminal).await;
                // A settled foreground only confirms physical ownership. The
                // command's original typed result supplies its business outcome.
                let effect = match (&settlement, effect) {
                (Err(_), _) => ControlEffectOutcome::Unknown {
                    reason: "The original management foreground did not settle physically".to_string(),
                },
                (Ok(crate::chat_driver::TurnOutcome::Completed), effect) => effect,
                (Ok(_), ControlEffectOutcome::Applied) => ControlEffectOutcome::Unknown {
                    reason: "The original management effect completed but foreground completion is uncertain".to_string(),
                },
                (Ok(_), effect) => effect,
            };
                report_channel_control(&owner_control, effect).await;
                let message = match settlement {
                    Ok(_) => message,
                    Err(error) => format!("{message}; foreground settlement failed: {error}"),
                };
                if let Some(observer) = owner_control.as_ref() {
                    observer.send_response(message.clone()).await;
                }
                let _ = result_tx.send(message);
            };
            if durable_control {
                if let Err(error) = self.admission.foreground_turns.supervise(lease, operation) {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Unknown {
                            reason: "Original management supervision was not confirmed".to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Unable to supervise management: {error}"),
                    ));
                }
                if let Some(observer) = control.as_ref() {
                    observer.defer_response();
                }
                return Ok(channel_immediate_response(
                    &msg,
                    "The original management owner is running.",
                ));
            }
            operation(lease).await;
            let message = result_rx.await.unwrap_or_else(|_| {
                "Original management owner ended without a terminal result.".to_string()
            });
            Ok(channel_immediate_response(&msg, message))
        })
    }
}

#[cfg(feature = "channels")]
pub(super) fn format_channel_task_run_status(
    snapshot: &crate::tasks::task_runtime::RunStateSnapshot,
) -> String {
    let mut lines = vec![
        format!(
            "TaskRun {}: {}",
            snapshot.run.run_id,
            snapshot.run.status.as_str()
        ),
        format!(
            "Goal r{}: {}",
            snapshot.run.goal_revision, snapshot.run.goal
        ),
    ];
    if let Some(continuation) = snapshot.continuation.as_ref() {
        let token_budget = continuation
            .token_budget
            .map(|budget| budget.to_string())
            .unwrap_or_else(|| "unbounded".to_string());
        let tokens_remaining = continuation
            .token_budget
            .map(|budget| budget.saturating_sub(continuation.tokens_used).to_string())
            .unwrap_or_else(|| "unbounded".to_string());
        let time_budget = continuation
            .time_budget_seconds
            .map(|budget| budget.to_string())
            .unwrap_or_else(|| "unbounded".to_string());
        let time_remaining = continuation
            .time_budget_seconds
            .map(|budget| {
                budget
                    .saturating_sub(continuation.time_used_seconds)
                    .to_string()
            })
            .unwrap_or_else(|| "unbounded".to_string());
        lines.push(format!(
            "Turn: {}; compactions: {}; deferred: {}",
            continuation
                .active_turn
                .as_ref()
                .or(continuation.last_turn.as_ref())
                .map(|turn| turn.ordinal.to_string())
                .unwrap_or_else(|| "none".to_string()),
            continuation.compaction_count,
            continuation.deferred
        ));
        lines.push(format!(
            "Tokens: used {}, budget {token_budget}, remaining {tokens_remaining}",
            continuation.tokens_used
        ));
        lines.push(format!(
            "Time seconds: used {}, budget {time_budget}, remaining {time_remaining}",
            continuation.time_used_seconds
        ));
        if let Some(pause) = continuation.pause.as_ref() {
            lines.push(format!(
                "Pause: {}{}",
                pause.reason.as_str(),
                pause
                    .detail
                    .as_ref()
                    .map(|detail| format!(" ({detail})"))
                    .unwrap_or_default()
            ));
        }
    }
    lines.join("\n")
}

#[cfg(feature = "channels")]
pub(super) fn is_agent_management_command(message: &str) -> bool {
    matches!(
        message.split_whitespace().next(),
        Some("/trace" | "/analysis" | "/papers")
    )
}

#[cfg(feature = "channels")]
pub(super) fn channel_extension_scope_from_product_data(
    workspace_id: &str,
    workspace_generation: String,
    sender_id: &str,
    sender_incarnation: &str,
) -> Result<crate::extension_commands::ExtensionRequestScope, String> {
    crate::extension_commands::ExtensionRequestScope::new(
        workspace_id,
        workspace_generation,
        Some(sender_id.to_string()),
        Some(sender_incarnation.to_string()),
    )
    .map_err(|error| error.to_string())
}

#[cfg(feature = "channels")]
pub(super) async fn channel_extension_scope_for_runtime(
    state: &crate::state::AppState,
    runtime: &crate::state::ScopedChatRuntime,
    sender_id: &str,
    sender_incarnation: &str,
) -> Result<crate::extension_commands::ExtensionRequestScope, String> {
    let product_data = state
        .workspace_access()
        .product_data_for_runtime(runtime)
        .await
        .map_err(|error| error.to_string())?;
    channel_extension_scope_from_product_data(
        product_data.workspace_id(),
        product_data.generation(),
        sender_id,
        sender_incarnation,
    )
}

#[cfg(feature = "channels")]
pub(super) fn parse_channel_extension_input(
    message: &str,
    request_id: &str,
    operation_id: &str,
) -> Result<Option<ChannelExtensionInput>, String> {
    let identity = crate::extension_commands::ExtensionCommandIdentity {
        request_id: request_id.to_string(),
        operation_id: operation_id.to_string(),
    };
    match crate::extension_commands::parse_extension_command(message, identity.clone()) {
        Ok(Some(request)) => Ok(Some(ChannelExtensionInput::Request(request))),
        Ok(None) => Ok(None),
        Err(error) => match error.extension {
            Some(kind) => Ok(Some(ChannelExtensionInput::ParseFailure {
                kind,
                identity,
                error: error.message,
            })),
            None => Err(error.message),
        },
    }
}

#[cfg(feature = "channels")]
pub(super) struct ChannelManagementJournalSink;

#[cfg(feature = "channels")]
impl crate::chat_driver::ChatSink for ChannelManagementJournalSink {
    fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
        true
    }
}

#[cfg(feature = "channels")]
pub(super) fn parse_developer_command(
    message: &str,
) -> Result<Option<(String, Vec<String>)>, String> {
    let command_token = message.split_whitespace().next().unwrap_or_default();
    let requested = command_token.trim_start_matches('/');
    let command = if requested == "term" {
        "terminal"
    } else {
        requested
    };
    if !crate::developer_commands::DeveloperCommandRegistry::commands()
        .iter()
        .any(|descriptor| descriptor.name == command)
    {
        return Ok(None);
    }
    let mut parts = shell_words::split(message)
        .map_err(|error| format!("Invalid /{command} arguments: {error}"))?
        .into_iter();
    let _command_token = parts
        .next()
        .ok_or_else(|| "Developer command is missing its slash prefix".to_string())?;
    Ok(Some((command.to_string(), parts.collect())))
}

#[cfg(feature = "channels")]
pub(super) fn render_channel_reflection_receipt(
    receipt: &crate::reflection::ReflectionReceipt,
) -> String {
    receipt.display_message()
}

#[cfg(feature = "channels")]
pub(super) async fn configure_channel_agent(
    agent: &crate::agent_handle::AgentHandle,
    cache_id: &str,
    hitl: &Arc<dyn echo_agent::human_loop::HumanLoopProvider>,
    runtime: &crate::state::ScopedChatRuntime,
) {
    let artifacts = runtime.artifact_config();
    let traces = runtime.trace_store();
    let weak_hitl = crate::hitl::turn_owned_human_loop_provider(hitl);
    agent
        .write(|agent| {
            agent.config_mut().set_cache_user_id(cache_id);
            agent.set_tool_output_artifacts(Some(artifacts));
            agent.set_run_store(traces);
        })
        .await;
    agent
        .write_async(|agent| {
            Box::pin(async move {
                agent.set_human_loop_provider_preserving_approvals(weak_hitl);
            })
        })
        .await;
}

#[cfg(feature = "channels")]
pub(super) async fn channel_trace_response(
    agent: &crate::agent_handle::AgentHandle,
    message: &str,
) -> Option<Result<String, crate::text_commands::ManagementCommandError>> {
    use crate::text_commands::ManagementCommandError;
    let mut parts = message.split_whitespace();
    if parts.next()? != "/trace" {
        return None;
    }
    let store = agent.read(|agent| agent.run_store.clone()).await;
    let Some(store) = store else {
        return Some(Err(ManagementCommandError::NotAdmitted(
            "Run diagnostics are not configured.".to_string(),
        )));
    };
    let diagnostic_id = match parts.next() {
        Some(value) => value.to_string(),
        None => match crate::observability::list_diagnostic_runs(store.as_ref()).await {
            Ok(runs) => match runs.first() {
                Some(run) => run.diagnostic_id.clone(),
                None => return Some(Ok("No durable run diagnostics available.".to_string())),
            },
            Err(error) => {
                return Some(Err(ManagementCommandError::ReadFailed(format!(
                    "Unable to list run diagnostics: {error}"
                ))));
            }
        },
    };
    Some(
        match crate::observability::load_run_diagnostics(store.as_ref(), &diagnostic_id, None).await
        {
            Ok(Some(diagnostics)) => Ok(crate::observability::format_run_diagnostics(&diagnostics)),
            Ok(None) => Err(ManagementCommandError::InvalidInput(format!(
                "Run diagnostics not found: {diagnostic_id}"
            ))),
            Err(error) => Err(ManagementCommandError::ReadFailed(format!(
                "Unable to load run diagnostics: {error}"
            ))),
        },
    )
}

#[cfg(feature = "channels")]
pub(super) async fn channel_analysis_response(
    product_data: Option<&crate::product_data_io::ScopedProductData>,
    message: &str,
) -> Option<Result<String, crate::text_commands::ManagementCommandError>> {
    let mut parts = message.split_whitespace();
    if parts.next()? != "/analysis" {
        return None;
    }
    let args: Vec<&str> = parts.collect();
    Some(match product_data {
        Some(product_data) => {
            crate::text_commands::analysis::execute_analysis_command_result(product_data, &args)
                .await
        }
        None => Err(crate::text_commands::ManagementCommandError::NotAdmitted(
            "Analysis workspace is unavailable.".to_string(),
        )),
    })
}

#[cfg(feature = "channels")]
pub(super) async fn channel_papers_response(
    product_data: Option<&crate::product_data_io::ScopedProductData>,
    message: &str,
) -> Option<Result<String, crate::text_commands::ManagementCommandError>> {
    let mut parts = message.split_whitespace();
    if parts.next()? != "/papers" {
        return None;
    }
    let args: Vec<&str> = parts.collect();
    Some(match product_data {
        Some(product_data) => {
            crate::text_commands::research::execute_papers_command_result(product_data, &args).await
        }
        None => Err(crate::text_commands::ManagementCommandError::NotAdmitted(
            "Research workspace is unavailable.".to_string(),
        )),
    })
}

#[cfg(feature = "channels")]
impl ChannelManagementResponse {
    pub(super) fn from_result(
        result: Result<String, crate::text_commands::ManagementCommandError>,
    ) -> Self {
        use crate::text_commands::ManagementCommandError;
        match result {
            Ok(message) => Self {
                message,
                terminal: crate::chat_driver::TurnOutcome::Completed,
                effect: ControlEffectOutcome::Applied,
            },
            Err(error) => {
                let effect = match &error {
                    ManagementCommandError::InvalidInput(_) => ControlEffectOutcome::Rejected {
                        reason:
                            "Original management request was rejected without a business mutation"
                                .to_string(),
                    },
                    ManagementCommandError::ReadFailed(_) => ControlEffectOutcome::Rejected {
                        reason: "Original read-only management request failed without mutation"
                            .to_string(),
                    },
                    ManagementCommandError::NotAdmitted(_) => ControlEffectOutcome::NotAdmitted {
                        reason:
                            "Original management owner confirmed no business operation admission"
                                .to_string(),
                    },
                    ManagementCommandError::Unknown(_) => ControlEffectOutcome::Unknown {
                        reason: "Original management mutation returned no confirmed effect result"
                            .to_string(),
                    },
                };
                let message = error.to_string();
                Self {
                    terminal: crate::chat_driver::TurnOutcome::Failed(
                        echo_agent::error::AgentFailure::message(
                            "management_command",
                            message.clone(),
                        ),
                    ),
                    message,
                    effect,
                }
            }
        }
    }
}
