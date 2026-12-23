// Current SQL waiting state and original GUI responder eligibility.

#[derive(Debug, Clone, serde::Serialize)]
pub struct CurrentGuiHitlItem {
    identity: HitlRequestIdentity,
    status: echo_agent_app_core::api::chat_event_log::HitlRequestStatus,
    outcome: Option<HitlRequestOutcome>,
    revision: String,
    gui_eligible: bool,
}

#[derive(Debug, serde::Serialize)]
pub struct CurrentGuiHitlPage {
    workspace_id: String,
    workspace_generation: String,
    conversation_id: String,
    items: Vec<CurrentGuiHitlItem>,
    next_cursor: Option<String>,
    has_more: bool,
}

#[derive(Debug, serde::Serialize)]
pub struct CurrentGuiHitlRequest {
    workspace_id: String,
    workspace_generation: String,
    conversation_id: String,
    identity: HitlRequestIdentity,
    revision: String,
    event_id: String,
    content_hash: String,
    payload_json: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GuiHitlCursor {
    workspace_id: String,
    workspace_generation: String,
    conversation_id: String,
    phase: String,
    after: Option<String>,
}

fn gui_hitl_sender_is_current(
    runtime: &echo_agent_app_core::api::state::ScopedChatRuntime,
    journal: &ChatEventLog,
    receipt: &HitlRequestReceipt,
) -> Result<bool, IpcError> {
    let candidate = {
        let pending = lock_std(&PENDING_RESPONSES, "pending GUI HITL responses");
        pending
            .get(&receipt.identity.response_target)
            .and_then(|pending| {
                (pending.identity == receipt.identity
                    && !pending.tx.is_closed()
                    && tokio::time::Instant::now() < pending.expires_at)
                    .then(|| {
                        (
                            pending.authority.clone(),
                            pending.expires_at,
                            pending.execution.clone(),
                        )
                    })
            })
    };
    let Some((Some((original, actual)), deadline, execution)) = candidate else {
        return Ok(false);
    };
    if actual != *receipt {
        return Ok(false);
    }
    if let Some(execution) = execution
        && !execution
            .is_current(runtime, &receipt.identity)
            .map_err(|error| IpcError::Internal(error.to_string()))?
    {
        return Ok(false);
    }
    if !original
        .hitl_request_is_pending(&actual)
        .map_err(|error| IpcError::Internal(error.to_string()))?
        || !journal
            .hitl_request_is_pending(receipt)
            .map_err(|error| IpcError::Internal(error.to_string()))?
    {
        return Ok(false);
    }
    Ok(tokio::time::Instant::now() < deadline)
}

fn current_gui_hitl_page(
    runtime: &echo_agent_app_core::api::state::ScopedChatRuntime,
    workspace_generation: &str,
    conversation_id: &str,
    after_cursor: Option<&str>,
    limit: usize,
) -> Result<CurrentGuiHitlPage, IpcError> {
    if !(1..=50).contains(&limit) {
        return Err(IpcError::Validation(
            "HITL page limit must be between 1 and 50".into(),
        ));
    }
    let workspace = runtime.execution_scope().workspace_id();
    let mut cursor = match after_cursor {
        Some(raw) => {
            if raw.len() > 16 * 1024 {
                return Err(IpcError::Validation("HITL cursor is too large".into()));
            }
            serde_json::from_str::<GuiHitlCursor>(raw)
                .map_err(|error| IpcError::Validation(format!("invalid HITL cursor: {error}")))?
        }
        None => GuiHitlCursor {
            workspace_id: workspace.into(),
            workspace_generation: workspace_generation.into(),
            conversation_id: conversation_id.into(),
            phase: "live".into(),
            after: None,
        },
    };
    if cursor.workspace_id != workspace
        || cursor.workspace_generation != workspace_generation
        || cursor.conversation_id != conversation_id
        || !matches!(cursor.phase.as_str(), "live" | "current")
    {
        return Err(IpcError::Validation(
            "HITL cursor belongs to another original scope".into(),
        ));
    }
    let log = runtime.chat_events();
    let mut items = Vec::new();
    let next = if cursor.phase == "live" {
        let generation = runtime.workspace_io_receipt().host_generation().to_owned();
        let candidates = {
            let pending = lock_std(&PENDING_RESPONSES, "pending GUI HITL responses");
            // Select only the next page plus one lookahead. The transport map
            // has no durable state and never authorizes a reply by itself.
            let mut selected = std::collections::BTreeMap::new();
            for request in pending.values().filter(|pending| {
                pending.identity.scope.workspace_id.as_deref() == Some(workspace)
                    && pending.identity.scope.conversation_id.as_deref() == Some(conversation_id)
                    && pending.identity.scope.host_generation.as_deref()
                        == Some(generation.as_str())
                    && !pending.tx.is_closed()
                    && tokio::time::Instant::now() < pending.expires_at
                    && cursor
                        .after
                        .as_ref()
                        .is_none_or(|after| pending.identity.response_target > *after)
            }) {
                let target = &request.identity.response_target;
                if selected.len() < limit.saturating_add(1)
                    || selected
                        .last_key_value()
                        .is_some_and(|(last, _)| target < last)
                {
                    selected.insert(target.clone(), request.identity.clone());
                    if selected.len() > limit.saturating_add(1) {
                        selected.pop_last();
                    }
                }
            }
            selected.into_values().collect::<Vec<_>>()
        };
        let has_live_more = candidates.len() > limit;
        let candidates = candidates.into_iter().take(limit).collect::<Vec<_>>();
        for identity in &candidates {
            if let Some(current) = log
                .current_hitl_request(identity)
                .map_err(|error| IpcError::Internal(error.to_string()))?
                && gui_hitl_sender_is_current(runtime, log.as_ref(), &current.receipt)?
            {
                items.push(CurrentGuiHitlItem {
                    identity: identity.clone(),
                    status: current.status,
                    outcome: current.outcome,
                    revision: current.revision.to_string(),
                    gui_eligible: true,
                });
            }
        }
        if has_live_more {
            cursor.after = candidates
                .last()
                .map(|identity| identity.response_target.clone());
            Some(cursor)
        } else {
            cursor.phase = "current".into();
            cursor.after = None;
            Some(cursor)
        }
    } else {
        let page = log
            .active_hitl_requests(workspace, conversation_id, cursor.after.as_deref(), limit)
            .map_err(|error| IpcError::Internal(error.to_string()))?;
        for current in page.requests {
            let eligible = gui_hitl_sender_is_current(runtime, log.as_ref(), &current.receipt)?;
            items.push(CurrentGuiHitlItem {
                identity: current.receipt.identity,
                status: current.status,
                outcome: current.outcome,
                revision: current.revision.to_string(),
                gui_eligible: eligible,
            });
        }
        if page.has_more {
            cursor.after = page.next_after;
            Some(cursor)
        } else {
            None
        }
    };
    let next_cursor = next
        .map(|cursor| serde_json::to_string(&cursor))
        .transpose()
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    Ok(CurrentGuiHitlPage {
        workspace_id: workspace.into(),
        workspace_generation: workspace_generation.into(),
        conversation_id: conversation_id.into(),
        items,
        has_more: next_cursor.is_some(),
        next_cursor,
    })
}

#[tauri::command]
pub async fn get_current_gui_hitl_requests(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    conversation_id: String,
    after_cursor: Option<String>,
    limit: Option<usize>,
) -> Result<CurrentGuiHitlPage, IpcError> {
    let control = state
        .app_state
        .workspace_access().workspace_control_for_generation(&workspace_id, &workspace_generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    tokio::task::spawn_blocking(move || {
        current_gui_hitl_page(
            control.runtime(),
            &workspace_generation,
            &conversation_id,
            after_cursor.as_deref(),
            limit.unwrap_or(50),
        )
    })
    .await
    .map_err(|error| IpcError::Internal(error.to_string()))?
}

#[tauri::command]
pub async fn get_current_gui_hitl_request(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    conversation_id: String,
    identity: HitlRequestIdentity,
    expected_revision: String,
) -> Result<CurrentGuiHitlRequest, IpcError> {
    let control = state
        .app_state
        .workspace_access().workspace_control_for_generation(&workspace_id, &workspace_generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    tokio::task::spawn_blocking(move || {
        let runtime = control.runtime();
        if identity.scope.workspace_id.as_deref() != Some(workspace_id.as_str())
            || identity.scope.conversation_id.as_deref() != Some(conversation_id.as_str())
            || identity.scope.host_generation.as_deref()
                != Some(runtime.workspace_io_receipt().host_generation())
        {
            return Err(IpcError::Validation(
                "HITL detail belongs to another original scope".into(),
            ));
        }
        let log = runtime.chat_events();
        let current = log
            .current_hitl_request(&identity)
            .map_err(|error| IpcError::Internal(error.to_string()))?
            .ok_or_else(|| IpcError::NotFound("Original HITL request is unavailable".into()))?;
        if current.revision.to_string() != expected_revision
            || !gui_hitl_sender_is_current(runtime, log.as_ref(), &current.receipt)?
        {
            return Err(IpcError::Validation(
                "Original HITL request changed or its GUI responder is unavailable".into(),
            ));
        }
        let source = log
            .hitl_request_source(&current.receipt)
            .map_err(|error| IpcError::Internal(error.to_string()))?;
        if !gui_hitl_sender_is_current(runtime, log.as_ref(), &current.receipt)? {
            return Err(IpcError::Validation(
                "Original HITL responder ended while loading its source".into(),
            ));
        }
        let payload_json = serde_json::to_string(&source.payload)
            .map_err(|error| IpcError::Internal(error.to_string()))?;
        Ok(CurrentGuiHitlRequest {
            workspace_id,
            workspace_generation,
            conversation_id,
            identity,
            revision: current.revision.to_string(),
            event_id: source.event_id,
            content_hash: source.content_hash,
            payload_json,
        })
    })
    .await
    .map_err(|error| IpcError::Internal(error.to_string()))?
}

#[cfg(test)]
mod current_gui_hitl_tests {
    use super::*;

    #[tokio::test]
    async fn current_gui_page_prioritizes_original_responder_and_preserves_unknown_as_readonly()
    -> Result<(), Box<dyn std::error::Error>> {
        use echo_agent_app_core::api as core;
        let directory = tempfile::tempdir()?;
        let store = core::infra::create_conversation_store_in(directory.path())?;
        let runtime_state = core::infra::create_runtime_state_store_in(directory.path())?;
        let agent = core::agent_handle::AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .system_prompt("current GUI HITL test")
                .build()?,
        );
        let state = core::AppState::from_shared(
            agent,
            None,
            Arc::new(core::hitl::HitlDispatcher::new()),
            Some(store),
            Some(runtime_state),
            Default::default(),
            Arc::new(core::mcp_config_runtime::McpConfigRuntime::from_snapshot(
                directory.path().join("mcp.json"),
                Default::default(),
            )),
            core::product_data_io::ProductDataIoService::new(),
        )?;
        let captured = state.workspace_access().chat_runtime_for_scope("global").await?;
        let journal = captured.chat_events();
        let paired = pair_request(
            HumanLoopRequest::input("原确认🙂"),
            HitlRequestScope {
                workspace_id: Some("global".into()),
                host_generation: Some(captured.workspace_io_receipt().host_generation().into()),
                conversation_id: Some("same-conversation".into()),
                root_turn_id: Some("same-root".into()),
                turn_id: Some("same-root".into()),
                ..Default::default()
            },
        )?;
        let admission = journal.admit_hitl_request(&paired.identity, &paired.request)?;
        let (tx, _response) = oneshot::channel();
        let _reservation = PendingResponseReservation::insert(
            PENDING_RESPONSES.clone(),
            paired.identity.response_target.clone(),
            PendingRequest {
                expires_at: paired.deadline,
                message_key: "same-root".into(),
                identity: paired.identity.clone(),
                selection_options: None,
                authority: Some((journal.clone(), admission.receipt.clone())),
                execution: None,
                tx,
            },
            None,
        );
        let page = current_gui_hitl_page(&captured, "global", "same-conversation", None, 1)?;
        assert_eq!(page.items.len(), 1);
        assert!(
            page.items
                .first()
                .is_some_and(|item| item.gui_eligible && item.identity == paired.identity)
        );
        assert!(
            current_gui_hitl_page(
                &captured,
                "foreign-generation",
                "same-conversation",
                page.next_cursor.as_deref(),
                1
            )
            .is_err()
        );
        assert!(
            current_gui_hitl_page(
                &captured,
                "global",
                "other-conversation",
                page.next_cursor.as_deref(),
                1
            )
            .is_err()
        );
        let current = journal
            .current_hitl_request(&paired.identity)?
            .ok_or("current wait missing")?;
        assert!(journal.mark_hitl_request_unknown(&admission.receipt, current.revision)?);
        assert!(!gui_hitl_sender_is_current(
            &captured,
            journal.as_ref(),
            &admission.receipt
        )?);
        let readonly = current_gui_hitl_page(
            &captured,
            "global",
            "same-conversation",
            page.next_cursor.as_deref(),
            1,
        )?;
        assert!(
            readonly
                .items
                .iter()
                .any(|item| item.identity == paired.identity
                    && item.status == core::chat_event_log::HitlRequestStatus::Unknown
                    && !item.gui_eligible)
        );
        assert!(current_gui_hitl_page(&captured, "global", "same-conversation", None, 0).is_err());
        assert!(current_gui_hitl_page(&captured, "global", "same-conversation", None, 51).is_err());
        Ok(())
    }
}
