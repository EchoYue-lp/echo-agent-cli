//! 会话、侧会话与用户输入。前台租约、工作区和归档使用本次调用捕获的原对象。

use super::*;

pub struct ConversationService<'a> {
    pub(crate) access: WorkspaceAccess<'a>,
    workspace: &'a WorkspaceState,
    config: &'a ConfigState,
    pub(crate) session: &'a SessionState,
    pub(crate) storage: &'a StorageState,
    agent_router: &'a Arc<crate::agent_router::AgentRouter>,
    agent_deliveries: &'a Arc<crate::agent_router::AgentDeliverySupervisor>,
    history: &'a HistoryState,
    #[cfg(test)]
    side_snapshot_barrier: &'a tokio::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}
impl<'a> ConversationService<'a> {
    pub(super) fn new(state: &'a AppState) -> Self {
        Self {
            access: state.workspace_access(),
            workspace: &state.workspace,
            config: &state.config,
            session: &state.session,
            storage: &state.storage,
            agent_router: &state.agent_router,
            agent_deliveries: &state.agent_deliveries,
            history: &state.history,
            #[cfg(test)]
            side_snapshot_barrier: &state.side_snapshot_barrier,
        }
    }

    /// Return archived conversation ids for one workspace projection.
    pub async fn archived_conversation_ids(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<String>, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .conversation_visibility()?
            .archived_ids(workspace_id)
            .await
    }

    pub async fn archived_conversation_ids_for_page(
        &self,
        workspace_id: &str,
        conversation_ids: &[String],
    ) -> Result<Vec<String>, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .conversation_visibility()?
            .archived_ids_for_page(workspace_id, conversation_ids)
            .await
    }

    pub(super) async fn update_side_conversation_status(
        &self,
        runtime: &ScopedChatRuntime,
        workspace_id: &str,
        entries: &mut [crate::side_conversation::SideConversationEntry],
    ) -> Result<(), String> {
        for entry in entries {
            if !entry.degraded
                && !self
                    .session
                    .foreground_turns
                    .snapshots_for_conversation_scoped(workspace_id, &entry.conversation_id)
                    .map_err(|error| error.to_string())?
                    .is_empty()
            {
                entry.status = crate::side_conversation::SideConversationStatus::Running;
                continue;
            }
            let replay = runtime
                .chat_events()
                .replay(workspace_id, Some(&entry.conversation_id), "side-status", 0)
                .map_err(|error| error.to_string())?;
            if let Some((_, status)) = replay
                .events
                .iter()
                .filter_map(|event| match &event.payload {
                    crate::chat_driver::ChatDriverEvent::TurnStatus { status } => {
                        Some((event.sequence, status.as_str()))
                    }
                    _ => None,
                })
                .max_by_key(|(sequence, _)| *sequence)
            {
                entry.status = match status {
                    "idle" => crate::side_conversation::SideConversationStatus::Idle,
                    "running" | "thinking" | "using_tool" | "waiting_approval"
                    | "waiting_input" => crate::side_conversation::SideConversationStatus::Running,
                    "completed" => crate::side_conversation::SideConversationStatus::Completed,
                    "failed" => crate::side_conversation::SideConversationStatus::Failed,
                    "cancelled" => crate::side_conversation::SideConversationStatus::Cancelled,
                    _ => entry.status,
                };
            }
        }
        Ok(())
    }

    /// Page-local visibility lookup. It never runs transcript settlement or
    /// scans the conversation; unresolved provenance stays an explicit error.
    pub async fn internal_message_ids_for_history_page(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        expected_epoch: Option<u64>,
        page_message_ids: &[i64],
    ) -> Result<std::collections::BTreeSet<i64>, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let epoch = store
            .get_projection_authority(conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .map(|authority| authority.epoch);
        if epoch != expected_epoch {
            return Err("history visibility epoch changed before classification".into());
        }
        let ids = runtime
            .conversation_visibility()?
            .internal_message_ids_for_page(
                workspace_id,
                conversation_id,
                expected_epoch,
                page_message_ids,
            )
            .await?;
        let after = store
            .get_projection_authority(conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .map(|authority| authority.epoch);
        if after != expected_epoch {
            return Err("history visibility epoch changed during classification".into());
        }
        Ok(ids)
    }

    pub async fn internal_message_ids_scoped(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<std::collections::BTreeSet<i64>, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let epoch = store
            .get_projection_authority(conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .map(|authority| authority.epoch);
        runtime
            .conversation_visibility()?
            .ensure_internal_epoch(workspace_id, conversation_id, epoch)
            .await?;
        if runtime
            .conversation_visibility()?
            .pending_visibility_transfer(workspace_id, conversation_id)
            .await?
            .is_some()
        {
            let committed_epoch = epoch.ok_or_else(|| {
                "visibility transfer has no committed conversation epoch".to_string()
            })?;
            let rows = store
                .get_messages(conversation_id)
                .await
                .map_err(|error| error.to_string())?;
            runtime
                .conversation_visibility()?
                .settle_visibility_transfer(workspace_id, conversation_id, committed_epoch, &rows)
                .await?;
        }
        let pending = runtime
            .conversation_visibility()?
            .pending_internal_turns(workspace_id, conversation_id)
            .await?;
        if !pending.is_empty() {
            let messages = store
                .get_messages(conversation_id)
                .await
                .map_err(|error| error.to_string())?;
            let target = crate::agent_router::AgentAddress::new(
                crate::workspace::WorkspaceId::from_raw(workspace_id.to_string()),
                conversation_id.to_string(),
            );
            let records = self
                .agent_router
                .records(&target)
                .await
                .map_err(|error| error.to_string())?;
            for (delivery_id, intent) in pending {
                let record = records
                    .iter()
                    .find(|record| record.message_id == delivery_id)
                    .ok_or_else(|| {
                        format!("internal turn {delivery_id} lost its delivery record")
                    })?;
                let instruction = render_agent_delivery_instruction(&record.payload);
                let cutoff = record.turn_settled_at.unwrap_or_else(chrono::Utc::now);
                let committed = crate::conversation_archive::committed_internal_turn_ids(
                    &messages,
                    &intent,
                    &instruction,
                    cutoff,
                )?;
                match (record.drained, committed) {
                    (true, Some(ids)) => {
                        runtime
                            .conversation_visibility()?
                            .settle_internal_turn(workspace_id, conversation_id, &delivery_id, ids)
                            .await?
                    }
                    (false, None) if record.terminal => {
                        runtime
                            .conversation_visibility()?
                            .settle_internal_turn(
                                workspace_id,
                                conversation_id,
                                &delivery_id,
                                std::collections::BTreeSet::new(),
                            )
                            .await?
                    }
                    (_, None) if !record.terminal => continue,
                    _ => {
                        return Err(format!(
                            "internal turn {delivery_id} transcript provenance is ambiguous"
                        ));
                    }
                }
            }
        }
        runtime
            .conversation_visibility()?
            .internal_message_ids(workspace_id, conversation_id)
            .await
    }

    /// Update one conversation's EKO visibility projection.
    pub async fn set_conversation_archived(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        archived: bool,
    ) -> Result<(), String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .conversation_visibility()?
            .set_archived(workspace_id, conversation_id, archived)
            .await
    }

    /// Remove a visibility row without creating a replacement head. This is
    /// used when an archive entry is already stale because its transcript was
    /// deleted by an earlier aggregate cleanup attempt.
    pub async fn remove_conversation_archive_marker(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<(), String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .conversation_visibility()?
            .remove(workspace_id, conversation_id)
            .await
    }

    pub async fn list_side_conversations_scoped(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<crate::side_conversation::SideConversationEntry>, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let mut entries =
            crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router))
                .list_for_workspace(store, workspace_id)
                .await
                .map_err(|error| error.to_string())?;
        self.update_side_conversation_status(&runtime, workspace_id, &mut entries)
            .await?;
        Ok(entries)
    }

    pub async fn list_side_conversations_for_scoped_parents(
        &self,
        workspace_id: &str,
        parent_conversation_ids: &[String],
    ) -> Result<Vec<crate::side_conversation::SideConversationEntry>, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let mut entries =
            crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router))
                .list_for_parents(store, workspace_id, parent_conversation_ids)
                .await
                .map_err(|error| error.to_string())?;
        self.update_side_conversation_status(&runtime, workspace_id, &mut entries)
            .await?;
        Ok(entries)
    }

    pub async fn prepare_side_conversation_model(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<bool, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let relation =
            crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router))
                .relation_for_child(store, workspace_id, conversation_id)
                .await
                .map_err(|error| error.to_string())?;
        let Some(relation) = relation else {
            return Ok(false);
        };
        if let Some(pool) = runtime.pool() {
            pool.configure_side_conversation(conversation_id, relation.model_id.as_deref())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(true)
    }

    pub async fn create_side_conversation_owned(
        &self,
        request: crate::side_conversation::SideConversationCreateRequest,
    ) -> Result<crate::side_conversation::SideConversationLaunchPreparation, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(&request.workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let service =
            crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router));
        let child_id =
            crate::side_conversation::SideConversationService::child_id_for_request(&request)
                .map_err(|error| error.to_string())?;
        let _parent_identity = runtime
            .deletions
            .acquire_identity(&request.parent_conversation_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .deletions
            .ensure_admission_allowed(
                &request.parent_conversation_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await
            .map_err(|error| error.to_string())?;
        let _child_identity = runtime
            .deletions
            .acquire_identity(&child_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .deletions
            .ensure_admission_allowed(&child_id, Some(runtime.workspace_io_receipt()))
            .await
            .map_err(|error| error.to_string())?;
        let mut consistent_snapshot = None;
        for _ in 0..3 {
            let before = store
                .get_projection_authority(&request.parent_conversation_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "parent conversation has no managed projection epoch".to_string())?;
            let hidden_before = self
                .internal_message_ids_scoped(&request.workspace_id, &request.parent_conversation_id)
                .await?;
            let pending_before = runtime
                .conversation_visibility()?
                .pending_internal_turns(&request.workspace_id, &request.parent_conversation_id)
                .await?;
            #[cfg(test)]
            if let Some((entered, release)) = self.side_snapshot_barrier.lock().await.take() {
                let _ = entered.send(());
                let _ = release.await;
            }
            let captured = store
                .get_messages(&request.parent_conversation_id)
                .await
                .map_err(|error| error.to_string())?;
            let hidden_after = self
                .internal_message_ids_scoped(&request.workspace_id, &request.parent_conversation_id)
                .await?;
            let pending_after = runtime
                .conversation_visibility()?
                .pending_internal_turns(&request.workspace_id, &request.parent_conversation_id)
                .await?;
            let after = store
                .get_projection_authority(&request.parent_conversation_id)
                .await
                .map_err(|error| error.to_string())?;
            if after.as_ref() == Some(&before)
                && hidden_before == hidden_after
                && pending_before.is_empty()
                && pending_after.is_empty()
            {
                consistent_snapshot = Some((hidden_after, captured));
                break;
            }
        }
        let (hidden_message_ids, captured_messages) = consistent_snapshot.ok_or_else(|| {
            "parent conversation changed while capturing the Side snapshot".to_string()
        })?;
        let prompt = request.prompt.trim().to_string();
        let creation = service
            .create_with_hidden_messages(
                Arc::clone(&store),
                request,
                &hidden_message_ids,
                Some(captured_messages),
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok(
            crate::side_conversation::SideConversationLaunchPreparation {
                admission: crate::side_conversation::SideConversationLaunchAdmission {
                    workspace_id: creation.entry.workspace_id.clone(),
                    parent_conversation_id: creation.entry.parent_conversation_id.clone(),
                    conversation_id: child_id,
                    _parent_identity,
                    _child_identity,
                },
                creation,
                prompt,
            },
        )
    }

    pub async fn prepare_side_conversation_retry(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<crate::side_conversation::SideConversationLaunchPreparation, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let service =
            crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router));
        let initial_entry = service
            .relation_for_child(Arc::clone(&store), workspace_id, conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "conversation is not a Side Conversation".to_string())?;
        let parent_identity = runtime
            .deletions
            .acquire_identity(&initial_entry.parent_conversation_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .deletions
            .ensure_admission_allowed(
                &initial_entry.parent_conversation_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await
            .map_err(|error| error.to_string())?;
        let child_identity = runtime
            .deletions
            .acquire_identity(conversation_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .deletions
            .ensure_admission_allowed(conversation_id, Some(runtime.workspace_io_receipt()))
            .await
            .map_err(|error| error.to_string())?;
        let entry = service
            .relation_for_child(Arc::clone(&store), workspace_id, conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .filter(|entry| {
                entry.parent_conversation_id == initial_entry.parent_conversation_id
                    && entry.group_id == initial_entry.group_id
            })
            .ok_or_else(|| "Side Conversation relation changed before retry".to_string())?;
        let parent_conversation_id = entry.parent_conversation_id.clone();
        let creation = crate::side_conversation::SideConversationCreateReceipt {
            entry,
            duplicate: true,
        };
        let prompt = service
            .initial_prompt_for_child(workspace_id, conversation_id)
            .await;
        Ok(
            crate::side_conversation::SideConversationLaunchPreparation {
                admission: crate::side_conversation::SideConversationLaunchAdmission {
                    workspace_id: workspace_id.to_string(),
                    parent_conversation_id,
                    conversation_id: conversation_id.to_string(),
                    _parent_identity: parent_identity,
                    _child_identity: child_identity,
                },
                creation,
                prompt: prompt.map_err(|error| error.to_string())?,
            },
        )
    }

    pub async fn begin_side_conversation_gui_turn(
        &self,
        admission: crate::side_conversation::SideConversationLaunchAdmission,
        turn_id: impl Into<String>,
    ) -> Result<
        crate::foreground_turn::ForegroundTurnLease,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let runtime = self
            .access
            .chat_runtime_for_scope(&admission.workspace_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        runtime
            .deletions
            .ensure_admission_allowed(
                &admission.parent_conversation_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await?;
        runtime
            .deletions
            .ensure_admission_allowed(
                &admission.conversation_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await?;
        let store = runtime
            .conversation_store()
            .ok_or(crate::conversation_deletion::ConversationDeletionError::StoreUnavailable)?;
        let relation =
            crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router))
                .relation_for_child(store, &admission.workspace_id, &admission.conversation_id)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        error.to_string(),
                    )
                })?
                .filter(|entry| entry.parent_conversation_id == admission.parent_conversation_id)
                .ok_or_else(|| {
                    crate::conversation_deletion::ConversationDeletionError::NotFound(
                        admission.conversation_id.clone(),
                    )
                })?;
        let lease = self
            .session
            .foreground_turns
            .begin_scoped(
                &relation.workspace_id,
                crate::foreground_turn::ForegroundTurnSurface::Gui,
                &relation.conversation_id,
                turn_id,
            )
            .map_err(crate::conversation_deletion::ConversationDeletionError::Foreground)?;
        runtime.bind_tool_projection_owner(&lease)?;
        Ok(lease)
    }

    pub async fn mark_side_conversation_viewed(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<bool, String> {
        crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router))
            .mark_viewed(workspace_id, conversation_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_side_conversation_launch_error(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        launch_error: Option<String>,
    ) -> Result<crate::side_conversation::SideConversationEntry, String> {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router))
            .set_launch_error(store, workspace_id, conversation_id, launch_error)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn update_side_conversation_model(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        model_id: Option<String>,
    ) -> Result<crate::side_conversation::SideConversationEntry, String> {
        if let Some(selector) = model_id.as_deref() {
            let app_config = self.config.app_config.read().await;
            crate::model_config::resolve_runtime_model(&app_config, Some(selector))
                .map_err(|error| error.to_string())?;
        }
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let entry =
            crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router))
                .update_model(store, workspace_id, conversation_id, model_id)
                .await
                .map_err(|error| error.to_string())?;
        if let Some(pool) = runtime.pool() {
            pool.configure_side_conversation(conversation_id, entry.model_id.as_deref())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(entry)
    }

    pub async fn cancel_conversation_turn_scoped(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<bool, String> {
        self.cancel_conversation_turn_for_delete(workspace_id, conversation_id)
            .await
            .map_err(|error| error.to_string())
    }

    /// Create a conversation under the same identity lock used by aggregate deletion.
    pub async fn create_conversation_owned(
        &self,
        conversation: NewConversation,
    ) -> std::result::Result<Conversation, crate::conversation_deletion::ConversationDeletionError>
    {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self
            .access
            .current_chat_runtime_inner()
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        runtime.create_conversation(conversation).await
    }

    /// Ensure a conversation under the same identity lock used by aggregate deletion.
    pub async fn ensure_conversation_owned(
        &self,
        conversation: NewConversation,
    ) -> std::result::Result<Conversation, crate::conversation_deletion::ConversationDeletionError>
    {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self
            .access
            .current_chat_runtime_inner()
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        runtime.ensure_conversation(conversation).await
    }

    /// Begin a real user turn through the durable conversation admission boundary.
    pub async fn begin_conversation_turn_owned(
        &self,
        surface: crate::foreground_turn::ForegroundTurnSurface,
        conversation_id: &str,
        turn_id: impl Into<String>,
    ) -> std::result::Result<
        crate::foreground_turn::ForegroundTurnLease,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self
            .access
            .current_chat_runtime_inner()
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        let lease = runtime
            .deletions
            .begin_foreground_turn_scoped(
                &self.session.foreground_turns,
                runtime.execution_scope().workspace_id(),
                surface,
                conversation_id,
                turn_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await?;
        runtime.bind_tool_projection_owner(&lease)?;
        Ok(lease)
    }

    /// Delete every application-owned projection before retiring transcript authority.
    pub async fn delete_conversation_owned(
        &self,
        conversation_id: &str,
    ) -> std::result::Result<
        crate::conversation_deletion::ConversationDeletionReceipt,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self
            .access
            .current_chat_runtime_inner()
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        self.delete_conversation_tree_with_runtime(&runtime, conversation_id, None)
            .await
    }

    /// Delete one exact workspace conversation without consulting UI focus.
    pub async fn delete_conversation_scoped(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> std::result::Result<
        crate::conversation_deletion::ConversationDeletionReceipt,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        self.delete_conversation_tree_with_runtime(&runtime, conversation_id, None)
            .await
    }

    pub(super) async fn delete_conversation_tree_with_runtime(
        &self,
        runtime: &ScopedChatRuntime,
        conversation_id: &str,
        admission: Option<crate::managed_conversation::ManagedConversationAdmission>,
    ) -> std::result::Result<
        crate::conversation_deletion::ConversationDeletionReceipt,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let store = runtime
            .conversation_store()
            .ok_or(crate::conversation_deletion::ConversationDeletionError::StoreUnavailable)?;
        let workspace_id = runtime.execution_scope().workspace_id();
        let service =
            crate::side_conversation::SideConversationService::new(Arc::clone(self.agent_router));
        let handoff_owned = admission.is_some();
        let (identity, source_suspension) = match admission {
            Some(admission)
                if admission.matches(runtime.execution_scope().workspace_id(), conversation_id) =>
            {
                let (identity, suspension) = admission.into_parts();
                (identity, Some(suspension))
            }
            Some(_) => {
                return Err(
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        "deletion admission does not match source identity".to_string(),
                    ),
                );
            }
            None => (
                runtime.deletions.acquire_identity(conversation_id).await?,
                None,
            ),
        };
        if !handoff_owned
            && self
                .storage
                .conversation_archive
                .has_pending_handoff_for(workspace_id, conversation_id, runtime.sqlite_database().map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?.database_id()).await
                .map_err(
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore,
                )?
        {
            return Err(
                crate::conversation_deletion::ConversationDeletionError::HandoffPending(
                    conversation_id.to_string(),
                ),
            );
        }
        let relation = service
            .relation_for_child(Arc::clone(&store), workspace_id, conversation_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        if relation.as_ref().is_some_and(|entry| entry.degraded) {
            self.cancel_conversation_turn_for_delete(workspace_id, conversation_id)
                .await?;
            self.delete_degraded_side_relation(runtime, &service, workspace_id, conversation_id)
                .await?;
            return Ok(crate::conversation_deletion::ConversationDeletionReceipt {
                conversation_id: conversation_id.to_string(),
                resumed: false,
                cleanup_pending: false,
            });
        }
        if relation.is_some() {
            self.cancel_conversation_turn_for_delete(workspace_id, conversation_id)
                .await?;
            let receipt = self
                .delete_conversation_with_identity(
                    runtime,
                    conversation_id,
                    identity,
                    source_suspension,
                )
                .await?;
            service
                .remove_relation(workspace_id, conversation_id)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        error.to_string(),
                    )
                })?;
            return Ok(receipt);
        }

        let children = service
            .list_for_parent(Arc::clone(&store), workspace_id, conversation_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        let mut child_cleanup_pending = false;
        for child in children {
            let child_identity = runtime
                .deletions
                .acquire_identity(&child.conversation_id)
                .await?;
            let child_exists = store
                .get_conversation(&child.conversation_id)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        error.to_string(),
                    )
                })?
                .is_some();
            if !child_exists {
                self.delete_degraded_side_relation(
                    runtime,
                    &service,
                    workspace_id,
                    &child.conversation_id,
                )
                .await?;
                drop(child_identity);
                continue;
            }
            self.cancel_conversation_turn_for_delete(workspace_id, &child.conversation_id)
                .await?;
            let child_receipt = self
                .delete_conversation_with_identity(
                    runtime,
                    &child.conversation_id,
                    child_identity,
                    None,
                )
                .await?;
            child_cleanup_pending |= child_receipt.cleanup_pending;
            service
                .remove_relation(workspace_id, &child.conversation_id)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        error.to_string(),
                    )
                })?;
        }
        self.cancel_conversation_turn_for_delete(workspace_id, conversation_id)
            .await?;
        let mut receipt = self
            .delete_conversation_with_identity(
                runtime,
                conversation_id,
                identity,
                source_suspension,
            )
            .await?;
        receipt.cleanup_pending |= child_cleanup_pending;
        Ok(receipt)
    }

    pub(super) async fn delete_degraded_side_relation(
        &self,
        runtime: &ScopedChatRuntime,
        service: &crate::side_conversation::SideConversationService,
        workspace_id: &str,
        conversation_id: &str,
    ) -> std::result::Result<(), crate::conversation_deletion::ConversationDeletionError> {
        let target = crate::agent_router::AgentAddress::new(
            crate::workspace::WorkspaceId::from_raw(workspace_id.to_string()),
            conversation_id.to_string(),
        );
        let router_retirement = self
            .agent_router
            .begin_target_retirement(target.clone())
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::AgentRouter(
                    error.to_string(),
                )
            })?;
        let delivery_retirement =
            self.agent_deliveries
                .retire_target(target)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::AgentRouter(
                        error.to_string(),
                    )
                })?;
        router_retirement.purge().await.map_err(|error| {
            crate::conversation_deletion::ConversationDeletionError::AgentRouter(error.to_string())
        })?;
        service
            .remove_relation(workspace_id, conversation_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        runtime
            .conversation_visibility()
            .map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?
            .remove(workspace_id, conversation_id)
            .await
            .map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?;
        drop(delivery_retirement);
        drop(router_retirement);
        Ok(())
    }

    pub(super) async fn cancel_conversation_turn_for_delete(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> std::result::Result<bool, crate::conversation_deletion::ConversationDeletionError> {
        let snapshots = self
            .session
            .foreground_turns
            .snapshots_for_conversation_scoped(workspace_id, conversation_id)?;
        let Some(snapshot) = snapshots.first() else {
            return Ok(false);
        };
        if snapshots.len() != 1 {
            return Err(
                crate::conversation_deletion::ConversationDeletionError::Foreground(
                    crate::foreground_turn::ForegroundTurnError::ActiveConversationTurns {
                        conversation_id: conversation_id.to_string(),
                    },
                ),
            );
        }
        let waiter = self.session.foreground_turns.request_root_cancel_scoped(
            workspace_id,
            snapshot.surface,
            conversation_id,
            &snapshot.root_turn_id,
        )?;
        waiter.wait().await?;
        Ok(true)
    }

    pub(super) async fn delete_conversation_with_identity(
        &self,
        runtime: &ScopedChatRuntime,
        conversation_id: &str,
        identity: crate::conversation_deletion::ConversationIdentityGuard,
        suspension: Option<crate::foreground_turn::ForegroundConversationSuspension>,
    ) -> std::result::Result<
        crate::conversation_deletion::ConversationDeletionReceipt,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let artifact_config = runtime
            .primary_agent()
            .read(|agent| agent.tool_output_artifacts())
            .await;
        let receipt = runtime
            .deletions
            .delete_with_identity(
                identity,
                suspension,
                runtime.execution_scope().workspace_id(),
                conversation_id,
                runtime.conversation_store(),
                runtime.pool(),
                runtime.task_runtime(),
                runtime.tool_executions(),
                runtime.chat_events(),
                runtime.runtime_state_store(),
                &self.session.foreground_turns,
                Arc::clone(self.agent_router),
                Arc::clone(self.agent_deliveries),
                artifact_config,
                runtime.workspace_io_receipt(),
            )
            .await?;
        runtime
            .conversation_visibility()
            .map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?
            .remove(runtime.execution_scope().workspace_id(), conversation_id)
            .await
            .map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?;
        Ok(receipt)
    }

    /// Resume finalizer cleanup that crossed the transcript commit boundary.
    pub async fn recover_committed_conversation_deletions(
        &self,
    ) -> std::result::Result<
        Vec<crate::conversation_deletion::ConversationDeletionReceipt>,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self
            .access
            .current_chat_runtime_inner()
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        let store = runtime
            .conversation_store()
            .ok_or(crate::conversation_deletion::ConversationDeletionError::StoreUnavailable)?;
        let artifact_config = runtime
            .primary_agent()
            .read(|agent| agent.tool_output_artifacts())
            .await;
        let receipts = runtime
            .deletions
            .recover_committed_deletions(
                crate::conversation_deletion::ConversationDeletionRecoveryContext {
                    workspace_id: runtime.execution_scope().workspace_id().to_string(),
                    conversation_store: store,
                    runtime_state: runtime.runtime_state_store(),
                    agent_pool: runtime.pool(),
                    task_runtime: runtime.task_runtime(),
                    tool_executions: runtime.tool_executions(),
                    chat_events: runtime.chat_events(),
                    foreground_turns: self.session.foreground_turns.clone(),
                    artifact_config,
                    workspace_io_receipt: runtime.workspace_io_receipt(),
                    agent_router: Arc::clone(self.agent_router),
                    agent_deliveries: Arc::clone(self.agent_deliveries),
                },
            )
            .await?;
        for receipt in &receipts {
            runtime
                .conversation_visibility()
                .map_err(
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore,
                )?
                .remove(
                    runtime.execution_scope().workspace_id(),
                    &receipt.conversation_id,
                )
                .await
                .map_err(
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore,
                )?;
        }
        Ok(receipts)
    }

    /// 沿原输入日志固定唯一任务去向；此成功不代表TaskRuntime、mailbox或Applied。
    pub(crate) async fn bind_user_input_target(
        &self,
        runtime: &ScopedChatRuntime,
        source: crate::conversation_input::ConversationInputSource,
        projection: &crate::conversation_input::ConversationInputProjection,
        run_id: &str,
        turn_id: &str,
    ) -> Result<crate::conversation_input::BoundRunInput, String> {
        use crate::conversation_input::ConversationInputPhase;
        let receipt = &projection.receipt;
        let attempt = projection
            .active_attempt
            .as_ref()
            .ok_or_else(|| "原输入投递 attempt 不可用".to_string())?;
        if receipt.phase != ConversationInputPhase::AttemptStarted
            || receipt.identity != attempt.identity
            || receipt.attempt != Some(attempt.attempt)
            || receipt.attempt_id.as_deref() != Some(attempt.attempt_id.as_str())
            || receipt.turn_id.as_deref() != Some(attempt.turn_id.as_str())
            || turn_id != attempt.turn_id
            || run_id.trim().is_empty()
        {
            return Err("原输入 attempt 与准确任务准入不匹配，未投递".to_string());
        }
        if projection.claimed_before_current && projection.task_target.is_none() {
            return Err(
                "旧输入已有claim而任务去向未知，保留RecoveryRequired，禁止改绑新任务".to_string(),
            );
        }
        let input = crate::tasks::task_runtime::RunInputSnapshot {
            source,
            identity: receipt.identity.clone(),
            payload: projection.payload.clone(),
        };
        input.validate()?;
        if runtime.execution_scope().workspace_id() != receipt.identity.address.workspace_id {
            return Err("原输入与捕获的运行上下文不匹配，未投递".to_string());
        }
        runtime
            .conversation_inputs()
            .bind_task_target(attempt.clone(), run_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
        Ok(crate::conversation_input::BoundRunInput {
            target: crate::conversation_input::ConversationInputTaskTarget {
                run_id: run_id.to_string(),
                turn_id: turn_id.to_string(),
                identity: receipt.identity.clone(),
            },
            snapshot: input,
        })
    }

    /// 首轮沿既有RunTurnBinding传递原文；不把PreparedUserTurn引用预览当作完整Goal。
    pub async fn bind_initial_user_input(
        &self,
        runtime: &ScopedChatRuntime,
        source: crate::conversation_input::ConversationInputSource,
        projection: &crate::conversation_input::ConversationInputProjection,
        binding: Option<crate::tasks::task_runtime::RunTurnBinding>,
    ) -> Result<
        (
            crate::tasks::task_runtime::RunTurnBinding,
            crate::conversation_input::BoundRunInput,
        ),
        String,
    > {
        use crate::tasks::task_runtime::{RunTurnBinding, RunTurnOrigin, TurnVisibility};
        let attempt = projection
            .active_attempt
            .as_ref()
            .ok_or_else(|| "原输入attempt不存在".to_string())?;
        let mut binding = binding.unwrap_or_else(|| RunTurnBinding {
            domain_plugin: projection.payload.domain_plugin.clone(),
            run_id: None,
            turn_id: attempt.turn_id.clone(),
            root_message_id: attempt.turn_id.clone(),
            origin: RunTurnOrigin::User,
            transcript_visibility: TurnVisibility::Visible,
            expected_resume: None,
        });
        let run_id = binding.run_id.clone().unwrap_or_else(|| {
            crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(&binding.turn_id)
        });
        binding.run_id = Some(run_id.clone());
        let input = self
            .bind_user_input_target(runtime, source, projection, &run_id, &binding.turn_id)
            .await?;
        Ok((binding, input))
    }

    /// 原输入 attempt 和精确前台 TaskRun 共同授权投递；持久接受失败不触碰mailbox。
    pub async fn accept_user_input_for_active_turn(
        &self,
        foreground: &crate::foreground_turn::ForegroundTurnControl,
        source: crate::conversation_input::ConversationInputSource,
        projection: &crate::conversation_input::ConversationInputProjection,
    ) -> Result<crate::tasks::task_runtime::RunInputAcceptance, String> {
        let attempt = projection
            .active_attempt
            .as_ref()
            .ok_or_else(|| "原输入attempt不存在".to_string())?;
        let address = &projection.receipt.identity.address;
        let snapshots = foreground
            .snapshots_for_conversation_scoped(&address.workspace_id, &address.conversation_id)
            .map_err(|error| error.to_string())?;
        let snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.active_turn_id == attempt.turn_id)
            .ok_or_else(|| "原输入目标turn已变化，未投递".to_string())?;
        let run_id = snapshot
            .run_id
            .clone()
            .ok_or_else(|| "原turn的TaskRun身份尚未发布，输入继续保留".to_string())?;
        let runtime = self
            .access
            .chat_runtime_for_scope(&address.workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .task_runtime()
            .ok_or_else(|| "原输入的TaskRuntime不可用，未投递".to_string())?;
        let input = self
            .bind_user_input_target(&runtime, source, projection, &run_id, &attempt.turn_id)
            .await?;
        let turn_id = attempt.turn_id.clone();
        crate::tasks::task_runtime::TaskRuntimeOperation::new(store)
            .run_store("投递前持久接受原用户输入", move |store| {
                store.accept_run_steer_input(
                    &run_id,
                    &turn_id,
                    input.snapshot.source,
                    &input.snapshot.identity,
                    &input.snapshot.payload,
                )
            })
            .await
            .map_err(|error| error.to_string())
    }

    /// GUI/IM共用原消费顺序：outer错误只代表持久接受/准确目标未准许，inner保原mailbox结果。
    /// 用户输入不受agent自动权限门控；本检查只防应用自身丢输入或投到错误运行。
    pub async fn steer_user_input_for_active_turn(
        &self,
        foreground: &crate::foreground_turn::ForegroundTurnControl,
        source: crate::conversation_input::ConversationInputSource,
        projection: &crate::conversation_input::ConversationInputProjection,
        agent: &crate::agent_handle::AgentHandle,
        message: echo_agent::prelude::Message,
    ) -> Result<
        Result<echo_agent::agent::AgentSteerReceipt, echo_agent::agent::TurnSteerError>,
        String,
    > {
        let accepted = self
            .accept_user_input_for_active_turn(foreground, source, projection)
            .await?;
        let current = foreground
            .snapshots_for_conversation_scoped(
                &accepted.identity.address.workspace_id,
                &accepted.identity.address.conversation_id,
            )
            .map_err(|error| error.to_string())?;
        if !current.iter().any(|turn| {
            turn.active_turn_id == accepted.turn_id
                && turn.run_id.as_deref() == Some(accepted.run_id.as_str())
                && !turn.cancellation_requested
        }) {
            return Err("持久接受后的原目标已结束、取消或切换，输入保留且未投递".to_string());
        }
        #[cfg(test)]
        if let Some(attempt) = projection.active_attempt.as_ref() {
            attempt.observation.mark_mailbox_invocation();
        }
        Ok(agent
            .steer_input_tracked(Some(&accepted.turn_id), message)
            .await)
    }

    /// Record one accepted user-authored steer against the exact foreground
    /// TaskRun binding. The foreground owner is the identity authority for
    /// ordinary, resumed, and internal continuation turns.
    pub async fn record_user_steer_for_active_turn(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        active_turn_id: &str,
        text: &str,
    ) -> Result<bool, String> {
        if text.trim().is_empty() {
            return Ok(false);
        }
        let snapshots = self
            .session
            .foreground_turns
            .snapshots_for_conversation_scoped(workspace_id, conversation_id)
            .map_err(|error| error.to_string())?;
        let run_id = snapshots
            .iter()
            .find(|snapshot| snapshot.active_turn_id == active_turn_id)
            .and_then(|snapshot| snapshot.run_id.clone());
        let Some(run_id) = run_id else {
            return Ok(false);
        };
        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let Some(store) = runtime.task_runtime() else {
            return Ok(false);
        };
        let turn_id = active_turn_id.to_string();
        let text = text.to_string();
        crate::tasks::task_runtime::TaskRuntimeOperation::new(store)
            .run_store("record user steer constraint", move |store| {
                store.record_run_steer(&run_id, &turn_id, &text)
            })
            .await
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Run one structured extraction against the pooled Agent resolved by the
    /// explicit workspace and conversation address supplied by the surface.
    pub async fn extract_structured_for_scope(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        surface: crate::foreground_turn::ForegroundTurnSurface,
        request: crate::structured_extraction::StructuredExtractionRequest,
    ) -> Result<
        crate::structured_extraction::StructuredExtractionOutcome,
        crate::structured_extraction::StructuredExtractionError,
    > {
        use crate::structured_extraction::StructuredExtractionError;

        let runtime = self
            .access
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| StructuredExtractionError::Runtime(error.to_string()))?;
        let turn_id = format!("extract:{}", uuid::Uuid::new_v4());
        let foreground = runtime
            .begin_turn(
                &self.session.foreground_turns,
                surface,
                conversation_id,
                turn_id,
            )
            .await
            .map_err(|error| StructuredExtractionError::Admission(error.to_string()))?;
        let execution = match runtime.agent_for(conversation_id).await {
            Ok(execution) => execution,
            Err(error) => {
                let error = StructuredExtractionError::AgentPool(error.to_string());
                let settlement = foreground
                    .settle_after_observers(crate::chat_driver::TurnOutcome::Failed(
                        echo_agent::error::AgentFailure::message(error.code(), error.to_string()),
                    ))
                    .await;
                if let Err(settlement_error) = settlement {
                    return Err(StructuredExtractionError::Admission(format!(
                        "{error}; foreground settlement failed: {settlement_error}"
                    )));
                }
                return Err(error);
            }
        };
        let result = self
            .history
            .structured_extraction
            .extract(&execution.agent(), request)
            .await;
        drop(execution);
        let outcome = match &result {
            Ok(_) => crate::chat_driver::TurnOutcome::Completed,
            Err(error) => crate::chat_driver::TurnOutcome::Failed(
                echo_agent::error::AgentFailure::message(error.code(), error.to_string()),
            ),
        };
        match foreground.settle_after_observers(outcome).await {
            Ok(_) => result,
            Err(settlement_error) => Err(StructuredExtractionError::Admission(format!(
                "structured extraction foreground settlement failed: {settlement_error}"
            ))),
        }
    }

    /// Parse and execute the shared `/extract` contract for terminal and
    /// channel surfaces while preserving the same typed app-core outcomes.
    pub async fn execute_structured_extraction_command_for_scope(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        surface: crate::foreground_turn::ForegroundTurnSurface,
        command: &str,
    ) -> Result<String, crate::structured_extraction::StructuredExtractionError> {
        use crate::structured_extraction::{
            PreparedStructuredExtractionCommand, StructuredExtractionError,
        };

        let prepared = self.history.structured_extraction.parse_command(command)?;
        let value = match prepared {
            PreparedStructuredExtractionCommand::Examples => {
                serde_json::to_value(self.history.structured_extraction.examples())
            }
            PreparedStructuredExtractionCommand::Validate(schema) => {
                serde_json::to_value(self.history.structured_extraction.validate_schema(&schema))
            }
            PreparedStructuredExtractionCommand::Extract(request) => serde_json::to_value(
                self.extract_structured_for_scope(workspace_id, conversation_id, surface, request)
                    .await?,
            ),
        }
        .map_err(|error| StructuredExtractionError::Serialization(error.to_string()))?;
        serde_json::to_string_pretty(&value)
            .map_err(|error| StructuredExtractionError::Serialization(error.to_string()))
    }

    /// Atomically capture the focused runtime and admit one foreground turn.
    pub async fn begin_scoped_chat_turn_owned(
        &self,
        surface: crate::foreground_turn::ForegroundTurnSurface,
        conversation_id: &str,
        turn_id: impl Into<String>,
    ) -> Result<
        (
            ScopedChatRuntime,
            crate::foreground_turn::ForegroundTurnLease,
        ),
        ScopedChatTurnError,
    > {
        let _lifecycle = self.workspace.transition.read().await;
        let runtime = self
            .access
            .current_chat_runtime_inner()
            .await
            .map_err(|error| ScopedChatTurnError::Runtime(error.to_string()))?;
        let lease = runtime
            .begin_turn(
                &self.session.foreground_turns,
                surface,
                conversation_id,
                turn_id,
            )
            .await?;
        Ok((runtime, lease))
    }
}
