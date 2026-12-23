//! 有界 native 展示：Store 来源页和 Chat 原见证先批准，正文再沿原物理引用分片。
use super::{
    IpcError, ScopedSnapshot, content_reference, decode_token, encode_token, read_context,
};
use echo_agent::memory::StoreHistoryField;
use echo_agent_app_core::api::chat_event_log as chat;
use echo_agent_app_core::api::conversation_projection::NativeTurnSource;
use serde_json::Value;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeDisplayRef {
    pub snapshot_id: String,
    pub history_message_id: String,
    pub page_before: Option<String>,
    pub page_limit: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dialogue: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case", deny_unknown_fields)]
enum DisplayProgress {
    Part {
        after: Option<String>,
        position: Option<String>,
        body_cursor: Option<String>,
        final_read: bool,
    },
    Final {
        after: Option<String>,
        body_cursor: Option<String>,
        return_parts: bool,
    },
    Tools {
        after: Option<String>,
    },
    Activity {
        source: NativeTurnSource,
        after: Option<String>,
    },
    Resources {
        after: Option<String>,
    },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayCursor {
    display_ref: String,
    progress: DisplayProgress,
}

pub(in crate::tauri::commands::conversations) struct NativeDisplayRequest<'a> {
    pub conversation_id: &'a str,
    pub snapshot_id: &'a str,
    pub history_message_id: &'a str,
    pub display_ref: &'a str,
    pub cursor: Option<String>,
}

fn history_row_id(id: &str) -> Result<i64, IpcError> {
    i64::try_from(super::native::decimal(id)?)
        .map_err(|_| IpcError::Validation("原生展示消息身份越界".into()))
}

pub(in crate::tauri::commands::conversations) async fn read_activity_body(
    state: &echo_agent_app_core::api::AppState,
    workspace: &str,
    generation: &str,
    request: NativeDisplayRequest<'_>,
    reference: &str,
) -> Result<Value, IpcError> {
    let source: NativeDisplayRef = decode_token(request.display_ref)?;
    if source.snapshot_id != request.snapshot_id
        || source.history_message_id != request.history_message_id
        || !(1..=50).contains(&source.page_limit)
    {
        return Err(IpcError::Validation("原生活动引用不属于原冻结消息".into()));
    }
    super::native::decimal(request.history_message_id)?;
    let mut read = super::read_page(
        state,
        (workspace, generation),
        request.conversation_id,
        Some(request.snapshot_id.into()),
        source.page_before,
        Some(source.page_limit),
        if source.dialogue {
            super::HistorySelection::Message(history_row_id(request.history_message_id)?)
        } else {
            super::HistorySelection::Full
        },
    )
    .await?;
    read.page.messages.retain(|row| {
        row.id.map(|id| id.to_string()).as_deref() == Some(request.history_message_id)
    });
    if read.page.messages.len() != 1 {
        return Err(IpcError::Validation("原生活动消息不在原冻结页".into()));
    }
    read.page
        .message_info
        .retain(|id, _| id == request.history_message_id);
    let store = read
        .control
        .runtime()
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".into()))?;
    let scope = chat::NativeHistoryManifestScope {
        workspace_id: workspace.into(),
        workspace_generation: generation.into(),
        store_snapshot: read.page.snapshot.clone(),
    };
    let cancel = &state.tasks.cancel_token;
    let manifest = chat::read_native_history_manifest_selectors(
        store.as_ref(),
        read.context,
        &scope,
        &read.page,
        super::RESPONSE_BYTE_BUDGET / 2,
        cancel,
    )
    .await
    .map_err(|error| IpcError::Validation(error.to_string()))?;
    let selected = chat::read_native_history_approved_part_selectors(
        store.as_ref(),
        read.context,
        &manifest,
        chat::NativeApprovedPartRequest {
            message_id: request.history_message_id.into(),
            after: None,
            limit: 1,
            byte_budget: super::RESPONSE_BYTE_BUDGET / 2,
        },
        cancel,
    )
    .await
    .map_err(|error| IpcError::Validation(error.to_string()))?;
    let chunk = chat::read_native_history_activity_body(
        &read.control.runtime().chat_events(),
        store.as_ref(),
        read.context,
        &selected,
        reference,
        request.cursor,
        16 * 1024,
        cancel,
    )
    .await
    .map_err(|error| IpcError::Validation(error.to_string()))?;
    let chunk_bytes = u64::try_from(chunk.content.len())
        .map_err(|_| IpcError::Validation("原生活动正文分片长度越界".into()))?;
    if chunk.reference != reference
        || chunk.content.len() > 16 * 1024
        || chunk_bytes > chunk.bytes
        || chunk.complete != chunk.next_cursor.is_none()
        || (chunk.content.is_empty() && !(chunk.complete && chunk.bytes == 0))
        || chunk
            .next_cursor
            .as_ref()
            .is_some_and(|next| next.is_empty())
    {
        return Err(IpcError::Validation(
            "原生活动正文分片没有有效进度或身份".into(),
        ));
    }
    store
        .validate_history_snapshot(
            read.context,
            request.conversation_id,
            &read.page.snapshot.snapshot_id,
        )
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    state
        .workspace_access()
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("原生活动正文读取已取消".into()));
    }
    let response = serde_json::json!({"workspace_id":workspace,"workspace_generation":generation,
        "conversation_id":request.conversation_id,"snapshot_id":request.snapshot_id,
        "history_message_id":request.history_message_id,"native_display_ref":request.display_ref,
        "reference":chunk.reference,"format":"json","content":chunk.content,
        "bytes":chunk.bytes.to_string(),"complete":chunk.complete,"next_cursor":chunk.next_cursor});
    super::ensure_response_budget(&response)?;
    Ok(response)
}

/// Batch up to fifty small approved fragments behind one IPC. A large body
/// remains one bounded chunk with an explicit physical continuation; a proven
/// final body takes priority over loading thousands of activity delta parts.
pub(in crate::tauri::commands::conversations) async fn load_display_page(
    state: &echo_agent_app_core::api::AppState,
    workspace: &str,
    generation: &str,
    request: NativeDisplayRequest<'_>,
) -> Result<Value, IpcError> {
    let mut next = request.cursor;
    let mut fragments = Vec::new();
    let mut result = Value::Null;
    for _ in 0..50 {
        let fragment = load_display_fragment(
            state,
            workspace,
            generation,
            NativeDisplayRequest {
                conversation_id: request.conversation_id,
                snapshot_id: request.snapshot_id,
                history_message_id: request.history_message_id,
                display_ref: request.display_ref,
                cursor: next.clone(),
            },
        )
        .await?;
        let mut candidate = fragment.clone();
        let mut candidate_fragments = fragments.clone();
        candidate_fragments.push(serde_json::json!({"message":fragment.get("message"),
            "native_parts":fragment.get("native_parts"),"display_fragment":fragment.get("display_fragment"),
            "approved_tool_calls":fragment.get("approved_tool_calls"),"tool_summaries":fragment.get("tool_summaries"),
            "activity_page":fragment.get("activity_page"),
            "resource_page":fragment.get("resource_page"),
            "pending_detail_count":fragment.get("pending_detail_count")}));
        candidate["fragments"] = serde_json::json!(candidate_fragments);
        candidate["tool_summaries"] = serde_json::json!(
            candidate_fragments
                .iter()
                .flat_map(|item| item
                    .get("tool_summaries")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .cloned())
                .collect::<Vec<_>>()
        );
        let pending = candidate_fragments.iter().fold(0u64, |total, item| {
            total.saturating_add(
                item.get("pending_detail_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            )
        });
        candidate["pending_detail_count"] = pending.into();
        candidate["display_state"] = if pending == 0 { "ready" } else { "pending" }.into();
        candidate["presentation_complete"] = (pending == 0
            && candidate.get("has_more").and_then(Value::as_bool) != Some(true))
        .into();
        if let Err(error) = super::ensure_response_budget(&candidate) {
            if fragments.is_empty() {
                return Err(error);
            }
            break;
        }
        fragments = candidate_fragments;
        result = candidate;
        let more = fragment.get("has_more").and_then(Value::as_bool) == Some(true);
        let body_complete = fragment
            .pointer("/display_fragment/body_complete")
            .and_then(Value::as_bool)
            == Some(true);
        let final_body = fragment
            .pointer("/display_fragment/kind")
            .and_then(Value::as_str)
            == Some("final_content");
        if !more || !body_complete || final_body {
            break;
        }
        next = Some(
            fragment
                .get("next_cursor")
                .and_then(Value::as_str)
                .ok_or_else(|| IpcError::Validation("原生展示页未取得续读进度".into()))?
                .to_string(),
        );
    }
    Ok(result)
}

fn display_message(role: &str, created_at: &str) -> Value {
    serde_json::json!({"role":role,"created_at":created_at,"content":null,
        "final_answer_confirmed":false,"presentation_unavailable":false})
}

fn cursor(reference: &str, progress: DisplayProgress) -> Result<String, IpcError> {
    encode_token(&DisplayCursor {
        display_ref: reference.into(),
        progress,
    })
}

/// Keep the ordinary and deferred paths on the same four import carriers.
/// A container, non-null scalar, deferred value or logical/unloaded node is
/// provenance we have not proved local. None is allowed only after the Store
/// validated this exact extension root/version and proved the path missing.
async fn local_tool_detail_provenance(
    store: &dyn echo_agent::memory::ConversationStore,
    context: echo_agent::memory::PersistenceCallContext,
    selected: &chat::NativeApprovedPartSelection,
    info: &echo_agent::memory::StoreHistoryMessageInfo,
    cancel: &echo_agent::agent::CancellationToken,
) -> Result<bool, IpcError> {
    use echo_agent::memory::{
        StoreHistoryMetadataKind as Kind, StoreHistoryMetadataNodesRequest,
        StoreHistoryMetadataSelector,
    };
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("工具来源读取已取消".into()));
    }
    let snapshot = &selected.scope.store_snapshot;
    let paths = std::iter::once(String::new())
        .chain(
            super::super::TOOL_DETAIL_IMPORT_MARKERS
                .iter()
                .map(|marker| format!("/{marker}")),
        )
        .collect::<Vec<_>>();
    let response = store
        .get_history_metadata_nodes(
            context,
            StoreHistoryMetadataNodesRequest {
                conversation_id: snapshot.conversation_id.clone(),
                snapshot: snapshot.snapshot_id.clone(),
                selectors: paths
                    .iter()
                    .map(|path| StoreHistoryMetadataSelector {
                        message_id: selected.selector.message_id.clone(),
                        path: path.clone(),
                    })
                    .collect(),
                byte_budget: 16 * 1024,
            },
        )
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let actual = &response.snapshot;
    if actual.snapshot_id != snapshot.snapshot_id
        || actual.database_id != snapshot.database_id
        || actual.conversation_id != snapshot.conversation_id
        || actual.conversation_epoch != snapshot.conversation_epoch
        || actual.transcript_generation != snapshot.transcript_generation
        || actual.frozen_head != snapshot.frozen_head
        || actual.frozen_message_count != snapshot.frozen_message_count
        || response.items.len() != paths.len()
    {
        return Err(IpcError::Validation("工具来源节点不属于原冻结快照".into()));
    }
    let expected_root = info
        .metadata_extensions
        .as_ref()
        .ok_or_else(|| IpcError::Validation("工具来源metadata索引不可用".into()))?;
    let first = response
        .items
        .first()
        .ok_or_else(|| IpcError::Validation("工具来源metadata根缺失".into()))?;
    let root = first
        .node
        .as_ref()
        .ok_or_else(|| IpcError::Validation("工具来源metadata根缺失".into()))?;
    if root.kind != Kind::Object
        || root.reference != expected_root.reference
        || root.child_count.as_deref() != Some(expected_root.child_count.as_str())
    {
        return Err(IpcError::Validation(
            "工具来源metadata根与原版本不一致".into(),
        ));
    }
    let mut local = true;
    for (index, (path, item)) in paths.iter().zip(&response.items).enumerate() {
        if item.message_id != selected.selector.message_id
            || item.path != *path
            || item.version_id != selected.selector.manifest.version_id
            || item.envelope_id.is_empty()
            || item.envelope_id != first.envelope_id
            || item.node.as_ref().is_some_and(|node| node.path != *path)
        {
            return Err(IpcError::Validation(
                "工具来源节点与原消息/版本/路径不一致".into(),
            ));
        }
        if index == 0 {
            continue;
        }
        if let Some(node) = item.node.as_ref() {
            let explicit_null = node.kind == Kind::Json
                && matches!(node.value.as_ref(),Some(StoreHistoryField::Loaded {value,..}) if value.is_null());
            if !explicit_null {
                local = false;
            }
        }
    }
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("工具来源读取已取消".into()));
    }
    Ok(local)
}

async fn load_display_fragment(
    state: &echo_agent_app_core::api::AppState,
    workspace: &str,
    generation: &str,
    request: NativeDisplayRequest<'_>,
) -> Result<Value, IpcError> {
    let NativeDisplayRequest {
        conversation_id,
        snapshot_id,
        history_message_id,
        display_ref,
        cursor: next,
    } = request;
    let source: NativeDisplayRef = decode_token(display_ref)?;
    if source.snapshot_id != snapshot_id
        || source.history_message_id != history_message_id
        || !(1..=50).contains(&source.page_limit)
    {
        return Err(IpcError::Validation("原生展示引用不属于本页消息".into()));
    }
    super::native::decimal(history_message_id)?;
    let snapshot: ScopedSnapshot = decode_token(snapshot_id)?;
    snapshot.validate_scope(workspace, generation, conversation_id)?;
    let progress = next
        .as_deref()
        .map(decode_token::<DisplayCursor>)
        .transpose()?;
    if progress
        .as_ref()
        .is_some_and(|progress| progress.display_ref != display_ref)
    {
        return Err(IpcError::Validation("原生展示游标不属于原引用".into()));
    }
    let mut progress = progress
        .map(|value| value.progress)
        .unwrap_or(DisplayProgress::Part {
            after: None,
            position: None,
            body_cursor: None,
            final_read: source.dialogue,
        });
    let after = match &progress {
        DisplayProgress::Part { after, .. } | DisplayProgress::Final { after, .. } => after.clone(),
        DisplayProgress::Tools { .. }
        | DisplayProgress::Activity { .. }
        | DisplayProgress::Resources { .. } => None,
    };
    let control = state
        .workspace_access()
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let tool_database_id = control
        .runtime()
        .tool_executions()
        .database_id()
        .map_err(|error| IpcError::Internal(error.to_string()))?
        .to_owned();
    let store = control
        .runtime()
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".into()))?;
    let context = read_context()?;
    let cancel = &state.tasks.cancel_token;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("原生展示读取已取消".into()));
    }
    // The opaque source names the original bounded header page. Re-read that
    // same frozen page, then select its exact row; no client metadata approves
    // a message, and deep pages never trigger a full transcript scan.
    let request = echo_agent::memory::StoreHistoryPageRequest {
        conversation_id: snapshot.conversation_id.clone(),
        snapshot: Some(snapshot.store_snapshot.clone()),
        before: source.page_before.clone(),
        limit: source.page_limit,
        byte_budget: super::RESPONSE_BYTE_BUDGET / 2,
    };
    let mut page = if source.dialogue {
        store
            .get_history_message(context, request, history_row_id(history_message_id)?)
            .await
    } else {
        store.get_history_page(context, request).await
    }
    .map_err(|error| IpcError::Validation(error.to_string()))?;
    page.messages.retain(|message| {
        message.id.map(|id| id.to_string()).as_deref() == Some(history_message_id)
    });
    if page.messages.len() != 1 {
        return Err(IpcError::Validation("原生展示消息不在原冻结页".into()));
    }
    page.message_info.retain(|id, _| id == history_message_id);
    let row = page
        .messages
        .first()
        .cloned()
        .ok_or_else(|| IpcError::Validation("原消息缺失".into()))?;
    let scope = chat::NativeHistoryManifestScope {
        workspace_id: workspace.into(),
        workspace_generation: generation.into(),
        store_snapshot: page.snapshot.clone(),
    };
    if matches!(row.role.as_str(), "user" | "tool") {
        if source.dialogue {
            let id = history_row_id(history_message_id)?;
            let hidden = state
                .conversations()
                .internal_message_ids_for_history_page(
                    workspace,
                    conversation_id,
                    page.snapshot.conversation_epoch,
                    &[id],
                )
                .await
                .map_err(IpcError::Internal)?;
            if hidden.contains(&id) {
                let side =
                    echo_agent_app_core::api::side_conversation::SideConversationService::new(
                        std::sync::Arc::clone(&state.agent_router),
                    )
                    .relation_for_child(std::sync::Arc::clone(&store), workspace, conversation_id)
                    .await
                    .map_err(|error| IpcError::Internal(error.to_string()))?;
                if side.is_none() {
                    return Err(IpcError::Validation("资源消息不在可见会话历史中".into()));
                }
            }
        }
        let resource_after = match progress {
            DisplayProgress::Resources { after } => after,
            DisplayProgress::Part {
                after: None,
                position: None,
                body_cursor: None,
                ..
            } if next.is_none() => None,
            _ => return Err(IpcError::Validation("资源展示游标不属于原消息类型".into())),
        };
        let info = page
            .message_info
            .get(history_message_id)
            .ok_or_else(|| IpcError::Internal("资源消息缺少原版本信息".into()))?;
        let resource = echo_agent_app_core::api::conversation_projection::read_non_assistant_history_display_page(
            store.as_ref(), context, &scope, &row, info, resource_after, 20, 64 * 1024, cancel,
        ).await.map_err(|error| IpcError::Validation(error.to_string()))?;
        let field_map = |fields: &std::collections::BTreeMap<String, StoreHistoryField<Value>>| -> Result<Value, IpcError> {
            let values = fields.iter().map(|(name, field)| {
                let purpose = if matches!(name.as_str(), "size" | "resource/size" | "resource/annotations" | "resource/meta") {
                    "metadata_json"
                } else { "metadata_text" };
                Ok((name.clone(), super::native::field(snapshot_id, purpose, field)?))
            }).collect::<Result<serde_json::Map<_, _>, IpcError>>()?;
            Ok(Value::Object(values))
        };
        let parts = resource.parts.iter().map(|part| {
            Ok(serde_json::json!({"position":part.position,"kind":part.kind,
                "original_node":super::metadata::node(snapshot_id, history_message_id, &resource.version_id, &part.original_node)?,
                "fields":field_map(&part.fields)?,"owned_resource":part.owned_resource,"complete":part.complete}))
        }).collect::<Result<Vec<_>, IpcError>>()?;
        let attachments = resource.attachments.iter().map(|attachment| {
            Ok(serde_json::json!({"position":attachment.position,
                "original_node":super::metadata::node(snapshot_id, history_message_id, &resource.version_id, &attachment.original_node)?,
                "fields":field_map(&attachment.fields)?}))
        }).collect::<Result<Vec<_>, IpcError>>()?;
        let content_ref = resource
            .content_ref
            .as_ref()
            .map(|reference| content_reference(snapshot_id, "metadata_text", reference))
            .transpose()?;
        let mut message = display_message(&row.role, &row.created_at);
        message["canonical_detail_available"] = false.into();
        message["history_message_id"] = history_message_id.into();
        message["content"] = serde_json::to_value(&resource.display_content)
            .map_err(|error| IpcError::Internal(error.to_string()))?;
        if let Some(reference) = &content_ref {
            message["content_ref"] = reference.clone();
        }
        let following = if resource.has_more {
            Some(cursor(
                display_ref,
                DisplayProgress::Resources {
                    after: resource.next_after.clone(),
                },
            )?)
        } else {
            None
        };
        let resource_page = serde_json::json!({"history_message_id":history_message_id,"version_id":resource.version_id,
            "display_content":resource.display_content,"display_content_kind":resource.display_content_kind,"text_joiner":resource.text_joiner,
            "content_ref":content_ref,"parts":parts,"attachments":attachments,
            "has_more":resource.has_more,"next_after":resource.next_after,"complete":resource.complete,
            "pending_detail_count":resource.pending_detail_count});
        store
            .validate_history_snapshot(context, conversation_id, &snapshot.store_snapshot)
            .await
            .map_err(|error| IpcError::Validation(error.to_string()))?;
        state
            .workspace_access()
            .workspace_control_for_generation(workspace, generation)
            .await
            .map_err(|error| IpcError::Validation(error.to_string()))?;
        if cancel.is_cancelled() {
            return Err(IpcError::Validation("资源展示读取已取消".into()));
        }
        let response = serde_json::json!({"workspace_id":workspace,"workspace_generation":generation,
            "database_id":tool_database_id,"conversation_id":conversation_id,"snapshot_id":snapshot_id,"history_message_id":history_message_id,
            "native_display_ref":display_ref,"message":message,"native_parts":[],"approved_tool_calls":[],"tool_summaries":[],
            "activity_page":null,"resource_page":resource_page,
            "display_fragment":{"kind":"resources","body_complete":true,"body_ref":null},
            "has_more":following.is_some(),"next_cursor":following,"pending_detail_count":resource.pending_detail_count,
            "display_state":if resource.pending_detail_count == 0 {"ready"} else {"pending"}});
        super::ensure_response_budget(&response)?;
        return Ok(response);
    }
    let manifest = chat::read_native_history_manifest_selectors(
        store.as_ref(),
        context,
        &scope,
        &page,
        super::RESPONSE_BYTE_BUDGET / 2,
        cancel,
    )
    .await
    .map_err(|error| IpcError::Validation(error.to_string()))?;
    let selected = chat::read_native_history_approved_part_selectors(
        store.as_ref(),
        context,
        &manifest,
        chat::NativeApprovedPartRequest {
            message_id: history_message_id.into(),
            after: after.clone(),
            limit: 1,
            byte_budget: super::RESPONSE_BYTE_BUDGET / 2,
        },
        cancel,
    )
    .await
    .map_err(|error| IpcError::Validation(error.to_string()))?;
    let approval = chat::approve_native_history_display_page(
        &control.runtime().chat_events(),
        store.as_ref(),
        context,
        &selected,
        cancel,
    )
    .await
    .map_err(|error| IpcError::Validation(error.to_string()))?;
    // An independently witnessed final body is readable immediately, without
    // forcing thousands of original activity deltas through IPC first.
    if next.is_none()
        && !source.dialogue
        && approval.final_answer_confirmed
        && approval.approved_content.is_some()
    {
        progress = DisplayProgress::Final {
            after: after.clone(),
            body_cursor: None,
            return_parts: selected
                .approved
                .as_ref()
                .is_some_and(|page| !page.page.items.is_empty() || page.page.has_more),
        };
    }
    let metadata_info = page
        .message_info
        .get(history_message_id)
        .ok_or_else(|| IpcError::Internal("原消息缺少metadata来源索引".into()))?;
    let local_owner_provenance =
        local_tool_detail_provenance(store.as_ref(), context, &selected, metadata_info, cancel)
            .await?;
    let mut message = display_message(&row.role, &row.created_at);
    message["canonical_detail_available"] = local_owner_provenance.into();
    message["history_message_id"] = history_message_id.into();
    message["turn_source"] = serde_json::to_value(&approval.turn_source)
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let mut native_parts = Vec::new();
    let mut fragment = serde_json::json!({"kind":"empty","body_complete":true,"body_ref":null});
    let mut following = None;
    let mut tool_summaries = Vec::new();
    let mut approved_tool_calls = Vec::new();
    let mut activity_page = Value::Null;
    let mut activity_source = approval.turn_source.clone();
    let reading_tools = matches!(&progress, DisplayProgress::Tools { .. });
    let reading_activity = matches!(&progress, DisplayProgress::Activity { .. });
    let source_ref_is_dialogue = source.dialogue;
    let has_tools = selected
        .selector
        .tool_calls
        .as_ref()
        .is_some_and(|calls| calls.count != "0");
    let mut pending = approval.pending_detail_count;
    if !approval.complete {
        pending = pending.max(1);
    }
    match progress {
        DisplayProgress::Part {
            position,
            body_cursor,
            final_read,
            ..
        } => {
            if let Some(part) = approval.parts.first() {
                if approval.parts.len() != 1
                    || position
                        .as_ref()
                        .is_some_and(|position| position != &part.part.position)
                {
                    return Err(IpcError::Validation("原生展示part游标发生漂移".into()));
                }
                let reference = content_reference(snapshot_id, "part_delta", &part.part.delta)?;
                let reference_token = reference
                    .get("ref")
                    .and_then(Value::as_str)
                    .ok_or_else(|| IpcError::Internal("已批准正文引用缺少身份".into()))?;
                let chunk = super::content::read_content_bounded(
                    state,
                    workspace,
                    generation,
                    &snapshot.conversation_id,
                    reference_token,
                    body_cursor,
                    16 * 1024,
                )
                .await?;
                let complete = chunk.get("complete").and_then(Value::as_bool) == Some(true);
                let text = chunk
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| IpcError::Internal("正文分片缺少文字".into()))?;
                let provider_source = match &part.part.provider_source {
                    StoreHistoryField::Loaded { value, .. } => serde_json::to_value(value)
                        .map_err(|error| IpcError::Internal(error.to_string()))?,
                    StoreHistoryField::Absent | StoreHistoryField::Deferred { .. } => Value::Null,
                };
                let reasoning = if let Some(reasoning) = part
                    .part
                    .reasoning
                    .as_ref()
                    .filter(|reference| reference.bytes.is_some_and(|bytes| bytes <= 2048))
                {
                    let reference = content_reference(snapshot_id, "part_reasoning", reasoning)?;
                    let token = reference
                        .get("ref")
                        .and_then(Value::as_str)
                        .ok_or_else(|| IpcError::Internal("已批准推理引用缺少身份".into()))?;
                    let chunk = super::content::read_content_bounded(
                        state,
                        workspace,
                        generation,
                        &snapshot.conversation_id,
                        token,
                        None,
                        16 * 1024,
                    )
                    .await?;
                    if chunk.get("complete").and_then(Value::as_bool) != Some(true) {
                        return Err(IpcError::Validation("小推理原件未取得完整正文".into()));
                    }
                    serde_json::from_str(
                        chunk
                            .get("content")
                            .and_then(Value::as_str)
                            .ok_or_else(|| IpcError::Internal("推理正文缺失".into()))?,
                    )
                    .map_err(|error| IpcError::Validation(format!("推理原件格式无效: {error}")))?
                } else {
                    Value::Null
                };
                let block = serde_json::json!({"execution_id":part.source.execution_id,
                    "publication_event_id":part.publication_event_id,"journal_source":part.journal_source,
                    "content":text,"block":{"provider_source":provider_source,"request_id":part.part.request_id,
                        "block_id":part.part.block_id,"sequence":part.part.sequence,"provider":part.part.provider,
                        "phase":part.part.phase,"delta":text,"complete":part.part.complete && complete,"reasoning":reasoning}});
                message["assistant_blocks"] = serde_json::json!([block]);
                let mut original = super::native::part_item(snapshot_id, &part.part)?;
                original["source"] = serde_json::to_value(&part.source)
                    .map_err(|error| IpcError::Internal(error.to_string()))?;
                original["publication_event_id"] = part.publication_event_id.clone().into();
                original["journal_source"] = serde_json::to_value(&part.journal_source)
                    .map_err(|error| IpcError::Internal(error.to_string()))?;
                super::native::message_integer_coordinates(&mut original["journal_source"]);
                native_parts.push(original);
                fragment = serde_json::json!({"kind":"approved_part","position":part.part.position,
                    "publication_event_id":part.publication_event_id,"body_complete":complete,"body_ref":reference});
                if !complete {
                    let body_cursor = chunk
                        .get("next_cursor")
                        .and_then(Value::as_str)
                        .ok_or_else(|| IpcError::Validation("原生正文分片未取得进度".into()))?;
                    following = Some(cursor(
                        display_ref,
                        DisplayProgress::Part {
                            after: after.clone(),
                            position: Some(part.part.position.clone()),
                            body_cursor: Some(body_cursor.into()),
                            final_read,
                        },
                    )?);
                    pending = pending.saturating_add(1);
                } else if approval.has_more {
                    following = Some(cursor(
                        display_ref,
                        DisplayProgress::Part {
                            after: approval.next_after.clone(),
                            position: None,
                            body_cursor: None,
                            final_read,
                        },
                    )?);
                } else if !final_read && approval.approved_content.is_some() {
                    following = Some(cursor(
                        display_ref,
                        DisplayProgress::Final {
                            after: after.clone(),
                            body_cursor: None,
                            return_parts: false,
                        },
                    )?);
                }
            } else {
                // Preserve None versus Some(empty), and never substitute raw.
                if selected.approved.is_some() {
                    message["assistant_blocks"] = serde_json::json!([]);
                }
                if !final_read && approval.approved_content.is_some() {
                    following = Some(cursor(
                        display_ref,
                        DisplayProgress::Final {
                            after: after.clone(),
                            body_cursor: None,
                            return_parts: false,
                        },
                    )?);
                }
            }
        }
        DisplayProgress::Final {
            body_cursor,
            return_parts,
            ..
        } => {
            if !approval.final_answer_confirmed {
                return Err(IpcError::Validation("原最终正文见证尚未闭合".into()));
            }
            let reference = approval
                .approved_content
                .as_ref()
                .ok_or_else(|| IpcError::Validation("原最终正文没有批准引用".into()))?;
            let reference = content_reference(snapshot_id, "content", reference)?;
            let reference_token = reference
                .get("ref")
                .and_then(Value::as_str)
                .ok_or_else(|| IpcError::Internal("原最终正文引用缺少身份".into()))?;
            let chunk = super::content::read_content_bounded(
                state,
                workspace,
                generation,
                &snapshot.conversation_id,
                reference_token,
                body_cursor,
                16 * 1024,
            )
            .await?;
            let complete = chunk.get("complete").and_then(Value::as_bool) == Some(true);
            message["content"] = chunk.get("content").cloned().unwrap_or(Value::Null);
            message["final_answer_confirmed"] =
                (complete && approval.final_answer_confirmed).into();
            message["final_answer_source"] = serde_json::to_value(&approval.final_answer_source)
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            if complete && approval.final_answer_confirmed {
                let info = page
                    .message_info
                    .get(history_message_id)
                    .ok_or_else(|| IpcError::Internal("原执行状态头缺失".into()))?;
                match &info.execution_status {
                    StoreHistoryField::Loaded { value, .. } => {
                        message["execution_status"] = serde_json::to_value(value)
                            .map_err(|error| IpcError::Internal(error.to_string()))?;
                    }
                    StoreHistoryField::Deferred { reference } => {
                        message["execution_status_ref"] =
                            content_reference(snapshot_id, "execution_status", reference)?;
                        pending = pending.saturating_add(1);
                    }
                    StoreHistoryField::Absent => {}
                }
            }
            fragment = serde_json::json!({"kind":"final_content","body_complete":complete,"body_ref":reference});
            if !complete {
                let body_cursor = chunk
                    .get("next_cursor")
                    .and_then(Value::as_str)
                    .ok_or_else(|| IpcError::Validation("原最终正文分片未取得进度".into()))?;
                following = Some(cursor(
                    display_ref,
                    DisplayProgress::Final {
                        after,
                        body_cursor: Some(body_cursor.into()),
                        return_parts,
                    },
                )?);
                pending = pending.saturating_add(1);
            } else if return_parts {
                following = Some(cursor(
                    display_ref,
                    DisplayProgress::Part {
                        after: None,
                        position: None,
                        body_cursor: None,
                        final_read: true,
                    },
                )?);
            }
        }
        DisplayProgress::Tools { after: tool_after } => {
            let calls = selected
                .selector
                .tool_calls
                .as_ref()
                .ok_or_else(|| IpcError::Validation("原消息没有工具调用视图".into()))?;
            let tools = chat::approve_native_history_tool_call_page(
                &control.runtime().chat_events(),
                store.as_ref(),
                context,
                &selected,
                echo_agent::memory::StoreHistoryToolCallPageRequest {
                    conversation_id: snapshot.conversation_id.clone(),
                    snapshot: snapshot.store_snapshot.clone(),
                    reference: calls.reference.clone(),
                    after: tool_after,
                    limit: 10,
                    byte_budget: 64 * 1024,
                },
                cancel,
            )
            .await
            .map_err(|error| IpcError::Validation(error.to_string()))?;
            pending = pending.saturating_add(tools.pending_detail_count);
            let mut loaded_calls = Vec::new();
            for call in tools.tool_calls {
                let mut value = super::native::call_item(snapshot_id, &call.header)?;
                value["source"] = serde_json::to_value(&call.source)
                    .map_err(|error| IpcError::Internal(error.to_string()))?;
                value["source_kind"] = serde_json::to_value(&call.source_kind)
                    .map_err(|error| IpcError::Internal(error.to_string()))?;
                value["publication_event_id"] = call.publication_event_id.into();
                value["journal_source"] = serde_json::to_value(&call.journal_source)
                    .map_err(|error| IpcError::Internal(error.to_string()))?;
                super::native::message_integer_coordinates(&mut value["journal_source"]);
                let local_execution = call.source.workspace_id == workspace
                    && call.source.conversation_id == conversation_id
                    && matches!(
                        call.source_kind,
                        chat::NativeDisplayToolSourceKind::Invocation
                    )
                    && local_owner_provenance;
                value["canonical_detail_available"] = local_execution.into();
                approved_tool_calls.push(value);
                message["turn_source"] = serde_json::to_value(&call.source)
                    .map_err(|error| IpcError::Internal(error.to_string()))?;
                activity_source = Some(call.source.clone());
                let lookup = super::super::super::tool_executions::ToolExecutionLookup {
                    owner: echo_agent_app_core::api::tool_execution::ToolExecutionOwner::Chat {
                        message_id: call.source.root_turn_id.clone(),
                    },
                    call_id: call.header.call_id.clone(),
                };
                // Imported declarations retain approved raw provenance, but
                // their source IDs alone do not prove a physical execution DB.
                // Only this exact local snapshot can mint canonical detail.
                let summaries = if local_execution {
                    let tool_control = control.clone();
                    let tool_source = call.source.clone();
                    tokio::task::spawn_blocking(move || {
                        super::super::super::tool_executions::summaries_for_page(
                            &tool_control.runtime().tool_executions(),
                            &tool_source.workspace_id,
                            &tool_source.conversation_id,
                            &[lookup],
                        )
                    })
                    .await
                    .map_err(|error| IpcError::Internal(error.to_string()))??
                } else {
                    super::super::super::tool_executions::PageToolSummaries {
                        summaries: Vec::new(),
                        pending_detail_count: 1,
                    }
                };
                pending = pending.saturating_add(summaries.pending_detail_count);
                tool_summaries.extend(summaries.summaries);
                if let StoreHistoryField::Loaded {
                    value: arguments, ..
                } = &call.header.arguments
                {
                    let provider_source = match &call.header.provider_source {
                        StoreHistoryField::Loaded { value, .. } => serde_json::to_value(value)
                            .map_err(|error| IpcError::Internal(error.to_string()))?,
                        _ => Value::Null,
                    };
                    loaded_calls.push(serde_json::json!({"id":call.header.call_id,"type":call.header.call_type,
                        "provider_source":provider_source,"function":{"name":call.header.function_name,"arguments":arguments}}));
                } else {
                    pending = pending.saturating_add(1);
                }
            }
            if !loaded_calls.is_empty() {
                message["tool_calls"] = serde_json::json!(loaded_calls);
            }
            fragment =
                serde_json::json!({"kind":"tool_calls","body_complete":true,"body_ref":null});
            if tools.has_more {
                following = Some(cursor(
                    display_ref,
                    DisplayProgress::Tools {
                        after: tools.next_after,
                    },
                )?);
            }
        }
        DisplayProgress::Activity {
            source,
            after: activity_after,
        } => {
            let request = chat::NativeDisplayActivityRequest {
                after: activity_after,
                limit: 50,
                byte_budget: 64 * 1024,
            };
            let log = control.runtime().chat_events();
            let activity = if source_ref_is_dialogue {
                chat::approve_native_history_execution_activity_page(
                    &log,
                    store.as_ref(),
                    context,
                    &selected,
                    &source,
                    request,
                    cancel,
                )
                .await
            } else {
                chat::approve_native_history_activity_page(
                    &log,
                    store.as_ref(),
                    context,
                    &selected,
                    &source,
                    request,
                    cancel,
                )
                .await
            }
            .map_err(|error| IpcError::Validation(error.to_string()))?;
            if source_ref_is_dialogue && local_owner_provenance {
                let lookups = activity
                    .items
                    .iter()
                    .filter_map(|item| {
                        let chat::NativeDisplayActivityItem::Inline { record } = item else {
                            return None;
                        };
                        let chat::NativePresentationPayload::ToolCall { call_id, .. } =
                            &record.payload
                        else {
                            return None;
                        };
                        Some(super::super::super::tool_executions::ToolExecutionLookup {
                            owner:
                                echo_agent_app_core::api::tool_execution::ToolExecutionOwner::Chat {
                                    message_id: source.root_turn_id.clone(),
                                },
                            call_id: call_id.clone(),
                        })
                    })
                    .collect::<Vec<_>>();
                let repository = control.runtime().tool_executions();
                let activity_workspace = workspace.to_string();
                let activity_conversation = conversation_id.to_string();
                let summaries = tokio::task::spawn_blocking(move || {
                    super::super::super::tool_executions::summaries_for_page(
                        &repository,
                        &activity_workspace,
                        &activity_conversation,
                        &lookups,
                    )
                })
                .await
                .map_err(|error| IpcError::Internal(error.to_string()))??;
                tool_summaries.extend(summaries.summaries);
                pending = pending.saturating_add(summaries.pending_detail_count);
            }
            pending = pending.saturating_add(activity.pending_detail_count);
            if activity.has_more {
                following = Some(cursor(
                    display_ref,
                    DisplayProgress::Activity {
                        source: source.clone(),
                        after: activity.next_after.clone(),
                    },
                )?);
            }
            activity_page = serde_json::to_value(activity)
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            super::native::message_integer_coordinates(&mut activity_page);
            if let Some(items) = activity_page.get_mut("items").and_then(Value::as_array_mut) {
                for item in items {
                    if let Some(bytes) = item.pointer_mut("/body_ref/bytes")
                        && bytes.is_number()
                    {
                        *bytes = bytes.to_string().into();
                    }
                }
            }
            message["turn_source"] = serde_json::to_value(source)
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            fragment = serde_json::json!({"kind":"activity","body_complete":true,"body_ref":null});
        }
        DisplayProgress::Resources { .. } => {
            return Err(IpcError::Validation(
                "资源游标不能读取assistant原生展示".into(),
            ));
        }
    }
    if following.is_none() && !reading_activity {
        if has_tools && !reading_tools {
            following = Some(cursor(display_ref, DisplayProgress::Tools { after: None })?);
        } else if let Some(source) = activity_source {
            following = Some(cursor(
                display_ref,
                DisplayProgress::Activity {
                    source,
                    after: None,
                },
            )?);
        }
    }
    store
        .validate_history_snapshot(context, &snapshot.conversation_id, &snapshot.store_snapshot)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    state
        .workspace_access()
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("原生展示读取已取消".into()));
    }
    super::native::message_integer_coordinates(&mut message);
    let response = serde_json::json!({"workspace_id":workspace,"workspace_generation":generation,
        "database_id":tool_database_id,"conversation_id":snapshot.conversation_id,"snapshot_id":snapshot_id,"history_message_id":history_message_id,
        "native_display_ref":display_ref,"message":message,"native_parts":native_parts,"display_fragment":fragment,
        "approved_tool_calls":approved_tool_calls,"tool_summaries":tool_summaries,"activity_page":activity_page,
        "has_more":following.is_some(),"next_cursor":following,"pending_detail_count":pending,
        "display_state":if pending == 0 {"ready"} else {"pending"}});
    super::ensure_response_budget(&response)?;
    Ok(response)
}
