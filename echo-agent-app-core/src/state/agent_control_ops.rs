//! Agent 控制工具的原始 spawn、resume、handoff 及恢复。通过弱引用取得已发布的应用代次。

use super::*;

pub(super) struct AppStateAgentControlOps {
    state: std::sync::Weak<AppState>,
}

impl AppStateAgentControlOps {
    pub(super) fn new(state: &Arc<AppState>) -> Self {
        Self {
            state: Arc::downgrade(state),
        }
    }

    pub(super) fn handoff_source_fingerprint(
        conversation: &Conversation,
        messages: &[echo_agent::memory::StoredMessage],
    ) -> Result<String, crate::agent_control::AgentControlError> {
        let bytes = serde_json::to_vec(&(conversation, messages))
            .map_err(|error| crate::agent_control::AgentControlError::Runtime(error.to_string()))?;
        Ok(format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(bytes)
        ))
    }

    fn handoff_result(
        request: &crate::agent_control::AgentHandoffRequest,
        completed: &crate::conversation_archive::CompletedConversationHandoff,
    ) -> serde_json::Value {
        serde_json::json!({
            "workspace_id": request.destination_workspace_id,
            "source_workspace_id": request.workspace_id,
            "conversation_id": request.conversation_id,
            "messages_migrated": completed.message_count,
            "follow_up_delivered": completed.follow_up_delivered,
        })
    }

    async fn finish_handoff(
        state: &Arc<AppState>,
        request: &crate::agent_control::AgentHandoffRequest,
        operation_id: &str,
        message_count: usize,
        catalog: &crate::conversation_archive::ConversationArchiveStore,
    ) -> Result<serde_json::Value, crate::agent_control::AgentControlError> {
        let intent = catalog
            .handoff(operation_id)
            .await
            .map_err(crate::agent_control::AgentControlError::Runtime)?
            .ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "handoff completion lost its durable intent".to_string(),
                )
            })?;
        catalog
            .advance_handoff(
                operation_id,
                crate::conversation_archive::ConversationHandoffPhase::SourceRetired,
            )
            .await
            .map_err(crate::agent_control::AgentControlError::Runtime)?;
        let mut follow_up_delivered = false;
        if let Some(text) = request.follow_up.as_deref() {
            let address = crate::agent_router::AgentAddress::new(
                crate::workspace::WorkspaceId::from_raw(request.destination_workspace_id.clone()),
                request.conversation_id.clone(),
            );
            let mut message =
                crate::agent_router::AgentMessage::agent_text(None, address, text.to_string());
            message.message_id = format!("handoff-followup:{operation_id}");
            state
                .agent_delivery()
                .send_agent_message_owned(message)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            follow_up_delivered = true;
        }
        let completed = crate::conversation_archive::CompletedConversationHandoff {
            operation_id: operation_id.to_string(),
            source_epoch: intent.source_epoch,
            source_database_id: intent.source_database_id,
            destination_database_id: intent.destination_database_id,
            follow_up: request.follow_up.clone(),
            message_count,
            follow_up_delivered,
        };
        catalog
            .finish_handoff(completed.clone())
            .await
            .map_err(crate::agent_control::AgentControlError::Runtime)?;
        Ok(Self::handoff_result(request, &completed))
    }
}

impl crate::agent_control::AgentControlAppOps for AppStateAgentControlOps {
    fn spawn_conversation(
        &self,
        request: crate::agent_control::AgentSpawnRequest,
    ) -> futures::future::BoxFuture<
        'static,
        Result<serde_json::Value, crate::agent_control::AgentControlError>,
    > {
        let weak = self.state.clone();
        Box::pin(async move {
            let state = weak.upgrade().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "app state unavailable".to_string(),
                )
            })?;
            let workspace_id = match request.workspace_id.as_deref() {
                Some(id) if !id.trim().is_empty() => id.to_string(),
                _ => state
                    .workspace_access()
                    .current_chat_runtime_inner()
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?
                    .execution_scope()
                    .workspace_id()
                    .to_string(),
            };
            let runtime = state
                .workspace_access()
                .chat_runtime_for_scope(&workspace_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let conversation_id = format!("spawn-{}", uuid::Uuid::new_v4().as_simple());
            let title = request
                .title
                .clone()
                .unwrap_or_else(|| request.goal.chars().take(80).collect());
            let conversation = runtime
                .create_conversation(echo_agent::memory::NewConversation {
                    conversation_id: conversation_id.clone(),
                    user_id: "eko".to_string(),
                    agent_type: None,
                    title: Some(title),
                })
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let address = crate::agent_router::AgentAddress::new(
                crate::workspace::WorkspaceId::from_raw(workspace_id.clone()),
                conversation.conversation_id.clone(),
            );
            let mut started = false;
            if request.start {
                let text = request
                    .first_message
                    .clone()
                    .unwrap_or_else(|| request.goal.clone());
                let message =
                    crate::agent_router::AgentMessage::agent_text(None, address.clone(), text);
                state
                    .agent_delivery()
                    .send_agent_message_owned(message)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                started = true;
            }
            Ok(serde_json::json!({
                "workspace_id": workspace_id,
                "conversation_id": conversation.conversation_id,
                "started": started,
            }))
        })
    }

    fn resume_target(
        &self,
        request: crate::agent_control::AgentResumeRequest,
    ) -> futures::future::BoxFuture<
        'static,
        Result<serde_json::Value, crate::agent_control::AgentControlError>,
    > {
        let weak = self.state.clone();
        Box::pin(async move {
            let state = weak.upgrade().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "app state unavailable".to_string(),
                )
            })?;
            let address = crate::agent_router::AgentAddress::new(
                crate::workspace::WorkspaceId::from_raw(request.workspace_id.clone()),
                request.conversation_id.clone(),
            );
            match request.resume_policy {
                crate::agent_control::AgentResumePolicy::Followup => {
                    let text = request
                        .text
                        .unwrap_or_else(|| "请继续之前的工作:汇报当前状态并接着推进。".to_string());
                    let message =
                        crate::agent_router::AgentMessage::agent_text(None, address.clone(), text);
                    state
                        .agent_delivery()
                        .send_agent_message_owned(message)
                        .await
                        .map_err(|error| {
                            crate::agent_control::AgentControlError::Runtime(error.to_string())
                        })?;
                    Ok(serde_json::json!({
                        "workspace_id": request.workspace_id,
                        "conversation_id": request.conversation_id,
                        "policy": "followup",
                        "queued": true,
                    }))
                }
                crate::agent_control::AgentResumePolicy::TaskRun => {
                    let run_id = request.run_id.clone().ok_or_else(|| {
                        crate::agent_control::AgentControlError::Invalid(
                            "task_run resume requires run_id".to_string(),
                        )
                    })?;
                    // Resolve the workspace-scoped task runtime and pooled
                    // conversation agent, then relaunch the paused run.
                    let runtime = state
                        .workspace_access()
                        .current_chat_runtime_inner()
                        .await
                        .map_err(|error| {
                            crate::agent_control::AgentControlError::Runtime(error.to_string())
                        })?;
                    if runtime.execution_scope().workspace_id() != request.workspace_id.as_str() {
                        return Err(crate::agent_control::AgentControlError::Invalid(format!(
                            "task_run resume is bound to the current workspace ({}); target {} requires a handoff or direct workspace focus",
                            runtime.execution_scope().workspace_id(),
                            request.workspace_id
                        )));
                    }
                    let store = runtime.task_runtime().ok_or_else(|| {
                        crate::agent_control::AgentControlError::Runtime(
                            "workspace has no TaskRuntimeStore".to_string(),
                        )
                    })?;
                    let probe_run_id = run_id.clone();
                    let run_state =
                        crate::tasks::task_runtime::executor::TaskRuntimeOperation::new(
                            Arc::clone(&store),
                        )
                        .run_store("load resume run state", move |store| {
                            store.get_run_state(&probe_run_id)
                        })
                        .await
                        .map_err(|error| {
                            crate::agent_control::AgentControlError::Runtime(error.to_string())
                        })?
                        .ok_or_else(|| {
                            crate::agent_control::AgentControlError::Invalid(format!(
                                "run {run_id} not found"
                            ))
                        })?;
                    if run_state.run.conversation_id != request.conversation_id {
                        return Err(crate::agent_control::AgentControlError::Invalid(
                            "task_run continuation belongs to another conversation".to_string(),
                        ));
                    }
                    if run_state.run.status
                        == crate::tasks::task_runtime::TaskRunStatus::Interrupted
                    {
                        // The router hydrates the original saved session; no old ToolCall
                        // command or old invocation identity is copied into this input.
                        let text = request.text.unwrap_or_else(|| format!(
                            "先读取本会话已保存的消息、Todo和真实结果，再继续之前的工作：{}。上次运行已中断；效果不明的写操作先检查，不自动重发。",
                            run_state.run.goal,
                        ));
                        let mut message = crate::agent_router::AgentMessage::agent_text(
                            None,
                            address,
                            text.clone(),
                        );
                        message.message_id =
                            crate::agent_control::interrupted_run_resume_message_id(
                                &request.workspace_id,
                                &request.conversation_id,
                                &run_id,
                                &text,
                            );
                        let receipt = state
                            .agent_delivery()
                            .send_agent_message_owned(message)
                            .await
                            .map_err(|error| {
                                crate::agent_control::AgentControlError::Runtime(error.to_string())
                            })?;
                        return Ok(serde_json::json!({
                            "workspace_id": request.workspace_id,
                            "conversation_id": request.conversation_id,
                            "previous_run_id": run_id,
                            "policy": "followup",
                            "queue_receipt": receipt,
                        }));
                    }
                    let pool = runtime.pool().ok_or_else(|| {
                        crate::agent_control::AgentControlError::Runtime(
                            "workspace has no AgentPool".to_string(),
                        )
                    })?;
                    let pool_execution =
                        pool.acquire(&request.conversation_id)
                            .await
                            .map_err(|error| {
                                crate::agent_control::AgentControlError::Runtime(error.to_string())
                            })?;
                    let expected =
                        crate::tasks::task_runtime::types::TaskRunResumeIdentity::capture(
                            &run_state,
                        );
                    let resume_cancel = echo_agent::agent::CancellationToken::new();
                    let delegation_scope = crate::tasks::task_runtime::task_delegation_scope::capture_task_execution_host(
                        &runtime, &run_id, resume_cancel.clone(), None,
                    ).await.map_err(|error| crate::agent_control::AgentControlError::Runtime(error.to_string()))?;
                    let launch = crate::tasks::task_runtime::launch_task_run_resume(
                        store,
                        expected,
                        pool_execution.agent().clone(),
                        Some(pool_execution),
                        runtime.review_integration(),
                        None,
                        resume_cancel,
                        Some(runtime.workspace_io_invocation()),
                        Some(delegation_scope),
                    )
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                    if let Some(text) = request.text {
                        let note =
                            crate::agent_router::AgentMessage::agent_text(None, address, text);
                        let _ = state.agent_delivery().send_agent_message_owned(note).await;
                    }
                    Ok(serde_json::json!({
                        "workspace_id": request.workspace_id,
                        "conversation_id": request.conversation_id,
                        "run_id": run_id,
                        "policy": "task_run",
                        "launched": true,
                        "launch_run_id": launch.run_id,
                    }))
                }
            }
        })
    }

    fn handoff_conversation(
        &self,
        request: crate::agent_control::AgentHandoffRequest,
    ) -> futures::future::BoxFuture<
        'static,
        Result<serde_json::Value, crate::agent_control::AgentControlError>,
    > {
        let weak = self.state.clone();
        Box::pin(async move {
            let state = weak.upgrade().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "app state unavailable".to_string(),
                )
            })?;
            if request.workspace_id == request.destination_workspace_id {
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "destination workspace must differ from the source".to_string(),
                ));
            }
            let handoff_operation_id =
                crate::conversation_archive::ConversationArchiveStore::handoff_operation_id(
                    &request.workspace_id,
                    &request.destination_workspace_id,
                    &request.conversation_id,
                )
                .map_err(crate::agent_control::AgentControlError::Invalid)?;
            let completed_handoff = state
                .storage
                .conversation_archive
                .completed_handoff(&handoff_operation_id)
                .await
                .map_err(crate::agent_control::AgentControlError::Runtime)?;
            if let Some(completed) = completed_handoff.as_ref()
                && completed.follow_up != request.follow_up
            {
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "handoff retry changed its follow-up payload".to_string(),
                ));
            }
            let existing_handoff = state
                .storage
                .conversation_archive
                .handoff(&handoff_operation_id)
                .await
                .map_err(crate::agent_control::AgentControlError::Runtime)?;
            if existing_handoff
                .as_ref()
                .is_some_and(|intent| intent.follow_up != request.follow_up)
            {
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "handoff retry changed its follow-up payload".to_string(),
                ));
            }
            let source_runtime = state
                .workspace_access()
                .chat_runtime_for_scope(&request.workspace_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let source_store = source_runtime.conversation_store().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "source conversation store is unavailable".to_string(),
                )
            })?;
            let destination_runtime = state
                .workspace_access()
                .chat_runtime_for_scope(&request.destination_workspace_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let destination_store = destination_runtime.conversation_store().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "destination conversation store is unavailable".to_string(),
                )
            })?;
            let source_database_id = source_runtime
                .sqlite_database()
                .map_err(crate::agent_control::AgentControlError::Runtime)?
                .database_id()
                .to_string();
            let destination_database_id = destination_runtime
                .sqlite_database()
                .map_err(crate::agent_control::AgentControlError::Runtime)?
                .database_id()
                .to_string();
            if completed_handoff.as_ref().is_some_and(|receipt| {
                receipt.source_database_id != source_database_id
                    || receipt.destination_database_id != destination_database_id
            }) || existing_handoff.as_ref().is_some_and(|intent| {
                intent.source_database_id != source_database_id
                    || intent.destination_database_id != destination_database_id
            }) {
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "handoff database incarnation changed".into(),
                ));
            }
            let catalog = state.storage.conversation_archive.retaining((
                source_runtime.workspace_io_receipt(),
                destination_runtime.workspace_io_receipt(),
            ));
            if let Some(completed) = completed_handoff.as_ref() {
                let _source_identity = source_runtime
                    .deletions
                    .acquire_identity(&request.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                if source_store
                    .get_conversation(&request.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?
                    .is_some()
                {
                    return Err(crate::agent_control::AgentControlError::Invalid(
                        "handoff source identity reappeared after completion; use a new conversation id"
                            .to_string(),
                    ));
                }
                return Ok(Self::handoff_result(&request, completed));
            }
            let (source_admission, destination_admission) =
                if request.workspace_id < request.destination_workspace_id {
                    let source = if existing_handoff.is_some() {
                        source_runtime
                            .begin_handoff_recovery(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    } else {
                        source_runtime
                            .begin_managed_replacement(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    }
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Invalid(error.to_string())
                    })?;
                    let destination = if existing_handoff.is_some() {
                        destination_runtime
                            .begin_handoff_recovery(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    } else {
                        destination_runtime
                            .begin_managed_replacement(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    }
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Invalid(error.to_string())
                    })?;
                    (source, destination)
                } else {
                    let destination = if existing_handoff.is_some() {
                        destination_runtime
                            .begin_handoff_recovery(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    } else {
                        destination_runtime
                            .begin_managed_replacement(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    }
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Invalid(error.to_string())
                    })?;
                    let source = if existing_handoff.is_some() {
                        source_runtime
                            .begin_handoff_recovery(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    } else {
                        source_runtime
                            .begin_managed_replacement(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    }
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Invalid(error.to_string())
                    })?;
                    (source, destination)
                };
            let source_conversation = source_store
                .get_conversation(&request.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let source_authority = source_store
                .get_projection_authority(&request.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let Some(conversation) = source_conversation else {
                let intent = existing_handoff.as_ref().ok_or_else(|| {
                    crate::agent_control::AgentControlError::Invalid(format!(
                        "conversation '{}' does not exist in workspace '{}'",
                        request.conversation_id, request.workspace_id
                    ))
                })?;
                if intent.phase == crate::conversation_archive::ConversationHandoffPhase::Prepared {
                    return Err(crate::agent_control::AgentControlError::Runtime(
                        "handoff source disappeared before destination import was recorded"
                            .to_string(),
                    ));
                }
                let destination = destination_store
                    .get_conversation(&request.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?
                    .ok_or_else(|| {
                        crate::agent_control::AgentControlError::Runtime(
                            "handoff source and destination are both absent".to_string(),
                        )
                    })?;
                let destination_state =
                    destination_runtime.runtime_state_store().ok_or_else(|| {
                        crate::agent_control::AgentControlError::Runtime(
                            "destination runtime state store is unavailable".to_string(),
                        )
                    })?;
                let destination_execution = destination_runtime
                    .agent_for_handoff(&destination.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                crate::managed_conversation::resume_or_import(
                    destination_store.as_ref(),
                    destination_state.as_ref(),
                    &destination_execution.agent(),
                    &destination.conversation_id,
                )
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
                state
                    .conversations()
                    .internal_message_ids_scoped(
                        &request.destination_workspace_id,
                        &destination.conversation_id,
                    )
                    .await
                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
                let message_count = destination_store
                    .count_messages(&destination.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                drop(destination_execution);
                drop(source_admission);
                drop(destination_admission);
                return Self::finish_handoff(
                    &state,
                    &request,
                    &handoff_operation_id,
                    message_count,
                    &catalog,
                )
                .await;
            };
            let source_epoch = source_authority
                .as_ref()
                .filter(|authority| {
                    authority.lifecycle == echo_agent::memory::ConversationProjectionLifecycle::Live
                })
                .map(|authority| authority.epoch)
                .ok_or_else(|| {
                    crate::agent_control::AgentControlError::Runtime(
                        "handoff source has no live managed epoch".to_string(),
                    )
                })?;
            let messages = source_store
                .get_messages(&request.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let source_fingerprint = Self::handoff_source_fingerprint(&conversation, &messages)?;
            if existing_handoff.as_ref().is_some_and(|intent| {
                intent.source_fingerprint != source_fingerprint
                    || intent.source_epoch != source_epoch
            }) {
                return Err(crate::agent_control::AgentControlError::Runtime(
                    "handoff source changed after its durable snapshot was prepared".to_string(),
                ));
            }
            let hidden_ids = state
                .conversations()
                .internal_message_ids_scoped(&request.workspace_id, &request.conversation_id)
                .await
                .map_err(crate::agent_control::AgentControlError::Runtime)?;
            let hidden_rows = messages
                .iter()
                .enumerate()
                .filter(|(_, message)| message.id.is_some_and(|id| hidden_ids.contains(&id)))
                .map(|(index, message)| {
                    echo_agent::memory::transcript_projection_message_digest(message)
                        .map(|digest| (index, digest))
                        .map_err(|error| {
                            crate::agent_control::AgentControlError::Runtime(error.to_string())
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if hidden_rows.len() != hidden_ids.len() {
                return Err(crate::agent_control::AgentControlError::Runtime(
                    "source visibility references missing transcript messages".to_string(),
                ));
            }
            let target_existing = destination_store
                .get_conversation(&conversation.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let target_authority = destination_store
                .get_projection_authority(&conversation.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            if existing_handoff.as_ref().is_some_and(|intent| {
                target_existing.is_none()
                    && target_authority.as_ref().is_some_and(|authority| {
                        authority.lifecycle
                            == echo_agent::memory::ConversationProjectionLifecycle::Deleted
                            && authority.epoch >= intent.target_base_epoch
                    })
            }) {
                catalog
                    .abandon_handoff(&handoff_operation_id)
                    .await
                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "previous handoff attempt rolled back; submit a new request".to_string(),
                ));
            }
            let target_base_epoch = existing_handoff
                .as_ref()
                .map_or(1, |intent| intent.target_base_epoch);
            if target_existing.is_none()
                && crate::managed_runtime_identity::is_reserved_ordinary_runtime_id(
                    &conversation.conversation_id,
                )
            {
                if target_authority.is_none()
                    && existing_handoff.as_ref().is_some_and(|intent| {
                        intent.phase
                            == crate::conversation_archive::ConversationHandoffPhase::Prepared
                    })
                {
                    // Nothing was created. Release the legacy intent's admission fence.
                    catalog
                        .abandon_handoff(&handoff_operation_id)
                        .await
                        .map_err(crate::agent_control::AgentControlError::Runtime)?;
                }
                return Err(crate::agent_control::AgentControlError::Invalid(
                    crate::managed_runtime_identity::RESERVED_CONVERSATION_ID.into(),
                ));
            }
            if existing_handoff.is_none() {
                if target_existing.is_some() || target_authority.is_some() {
                    return Err(crate::agent_control::AgentControlError::Invalid(
                        "handoff destination conversation already exists".to_string(),
                    ));
                }
                catalog
                    .prepare_handoff(crate::conversation_archive::ConversationHandoffIntent {
                        operation_id: handoff_operation_id.clone(),
                        source_workspace_id: request.workspace_id.clone(),
                        destination_workspace_id: request.destination_workspace_id.clone(),
                        conversation_id: request.conversation_id.clone(),
                        source_epoch,
                        source_database_id: source_database_id.clone(),
                        destination_database_id: destination_database_id.clone(),
                        target_base_epoch,
                        source_fingerprint,
                        follow_up: request.follow_up.clone(),
                        phase: crate::conversation_archive::ConversationHandoffPhase::Prepared,
                    })
                    .await
                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
            }
            let target_created_here = target_existing.is_none();
            if let Some(target) = target_existing {
                if target.user_id != conversation.user_id
                    || target.agent_type != conversation.agent_type
                    || target.title != conversation.title
                {
                    return Err(crate::agent_control::AgentControlError::Runtime(
                        "handoff destination does not match its prepared source".to_string(),
                    ));
                }
            } else {
                destination_runtime
                    .create_managed_conversation_under_admission(
                        &destination_admission,
                        echo_agent::memory::NewConversation {
                            conversation_id: conversation.conversation_id.clone(),
                            user_id: conversation.user_id.clone(),
                            agent_type: conversation.agent_type.clone(),
                            title: conversation.title.clone(),
                        },
                    )
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
            }
            // 2. Replay only this operation's exact destination import.
            let imported = async {
                let acquired = destination_store
                    .get_projection_authority(&conversation.conversation_id)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("destination projection authority is missing")
                    })?;
                let destination_rows = destination_store
                    .get_messages(&conversation.conversation_id)
                    .await?;
                let imported_epoch = target_base_epoch
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("handoff destination epoch overflow"))?;
                if acquired.epoch == target_base_epoch {
                    if !destination_rows.is_empty()
                        || existing_handoff.as_ref().is_some_and(|intent| {
                            intent.phase
                                != crate::conversation_archive::ConversationHandoffPhase::Prepared
                        })
                    {
                        anyhow::bail!(
                            "prepared handoff destination has unexpected transcript state"
                        );
                    }
                    destination_runtime
                        .conversation_visibility()
                        .map_err(anyhow::Error::msg)?
                        .prepare_visibility_transfer(
                            &request.destination_workspace_id,
                            &conversation.conversation_id,
                            crate::conversation_archive::VisibilityTransfer {
                                expected_epoch: imported_epoch,
                                hidden_rows: hidden_rows.clone(),
                            },
                        )
                        .await
                        .map_err(anyhow::Error::msg)?;
                } else if acquired.epoch == imported_epoch {
                    let locator = destination_store
                        .get_latest_managed_import(&conversation.conversation_id)
                        .await?
                        .ok_or_else(|| {
                            anyhow::anyhow!("handoff destination has no import receipt")
                        })?;
                    if locator.expected_epoch != target_base_epoch
                        || locator.applied_epoch != imported_epoch
                        || locator.generation_id != conversation.conversation_id
                        || crate::managed_conversation::canonical_rows(
                            &conversation.conversation_id,
                            &destination_rows,
                        ) != crate::managed_conversation::canonical_rows(
                            &conversation.conversation_id,
                            &messages,
                        )
                    {
                        anyhow::bail!(
                            "handoff destination differs from its prepared source snapshot"
                        );
                    }
                } else {
                    anyhow::bail!("handoff destination epoch is not the prepared generation");
                }
                let destination_state =
                    destination_runtime.runtime_state_store().ok_or_else(|| {
                        anyhow::anyhow!("destination runtime state store is unavailable")
                    })?;
                let destination_execution = destination_runtime
                    .agent_for_handoff(&conversation.conversation_id)
                    .await?;
                if acquired.epoch == target_base_epoch {
                    crate::managed_conversation::replace_and_resume(
                        destination_store.as_ref(),
                        destination_state.as_ref(),
                        &destination_execution.agent(),
                        &conversation.conversation_id,
                        &messages,
                    )
                    .await?;
                } else {
                    crate::managed_conversation::resume_or_import(
                        destination_store.as_ref(),
                        destination_state.as_ref(),
                        &destination_execution.agent(),
                        &conversation.conversation_id,
                    )
                    .await?;
                }
                let mapped_ids = state
                    .conversations()
                    .internal_message_ids_scoped(
                        &request.destination_workspace_id,
                        &conversation.conversation_id,
                    )
                    .await
                    .map_err(anyhow::Error::msg)?;
                let imported_rows = destination_store
                    .get_messages(&conversation.conversation_id)
                    .await?;
                let expected_ids = hidden_rows
                    .iter()
                    .map(|(index, digest)| {
                        let row = imported_rows.get(*index).ok_or_else(|| {
                            anyhow::anyhow!("handoff hidden destination row is missing")
                        })?;
                        if echo_agent::memory::transcript_projection_message_digest(row)? != *digest
                        {
                            anyhow::bail!("handoff hidden destination row changed");
                        }
                        row.id.ok_or_else(|| {
                            anyhow::anyhow!("handoff hidden destination row has no ID")
                        })
                    })
                    .collect::<anyhow::Result<std::collections::BTreeSet<_>>>()?;
                if mapped_ids != expected_ids {
                    anyhow::bail!(
                        "handoff destination visibility does not match source hidden rows"
                    );
                }
                Ok::<(), anyhow::Error>(())
            }
            .await;
            if let Err(error) = imported {
                drop(source_admission);
                if target_created_here {
                    let rollback = state
                        .conversations()
                        .delete_conversation_tree_with_runtime(
                            &destination_runtime,
                            &conversation.conversation_id,
                            Some(destination_admission),
                        )
                        .await;
                    return Err(crate::agent_control::AgentControlError::Runtime(
                        match rollback {
                            Ok(_) => {
                                catalog
                                    .abandon_handoff(&handoff_operation_id)
                                    .await
                                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
                                format!("destination import failed: {error}")
                            }
                            Err(rollback_error) => format!(
                                "destination import failed: {error}; rollback failed: {rollback_error}; handoff debt retained"
                            ),
                        },
                    ));
                }
                drop(destination_admission);
                return Err(crate::agent_control::AgentControlError::Runtime(format!(
                    "destination import recovery failed: {error}; handoff debt retained"
                )));
            }
            catalog
                .advance_handoff(
                    &handoff_operation_id,
                    crate::conversation_archive::ConversationHandoffPhase::TargetImported,
                )
                .await
                .map_err(crate::agent_control::AgentControlError::Runtime)?;
            // 3. Aggregate deletion retires the source Agent and transcript.
            if let Err(error) = state
                .conversations()
                .delete_conversation_tree_with_runtime(
                    &source_runtime,
                    &request.conversation_id,
                    Some(source_admission),
                )
                .await
            {
                let source_exists = source_store
                    .get_conversation(&request.conversation_id)
                    .await
                    .map_err(|read_error| {
                        crate::agent_control::AgentControlError::Runtime(format!(
                            "source retirement failed: {error}; source re-read failed: {read_error}; destination retained"
                        ))
                    })?
                    .is_some();
                let source_open = source_runtime
                    .deletions
                    .ensure_admission_allowed(
                        &request.conversation_id,
                        Some(source_runtime.workspace_io_receipt()),
                    )
                    .await
                    .is_ok();
                if source_exists && source_open {
                    let rollback = state
                        .conversations()
                        .delete_conversation_tree_with_runtime(
                            &destination_runtime,
                            &request.conversation_id,
                            Some(destination_admission),
                        )
                        .await;
                    return Err(crate::agent_control::AgentControlError::Runtime(
                        match rollback {
                            Ok(_) => {
                                catalog
                                    .abandon_handoff(&handoff_operation_id)
                                    .await
                                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
                                format!("source conversation retirement failed: {error}")
                            }
                            Err(rollback_error) => format!(
                                "source conversation retirement failed: {error}; destination rollback failed: {rollback_error}; handoff debt retained"
                            ),
                        },
                    ));
                }
                drop(destination_admission);
                return Err(crate::agent_control::AgentControlError::Runtime(format!(
                    "source retirement outcome is ambiguous: {error}; destination retained"
                )));
            }
            drop(destination_admission);
            Self::finish_handoff(
                &state,
                &request,
                &handoff_operation_id,
                messages.len(),
                &catalog,
            )
            .await
        })
    }
}
