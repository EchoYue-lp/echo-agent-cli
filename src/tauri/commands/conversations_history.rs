//! 历史 IPC 的产品边界。持久化、冻结读取点和正文来源仍由 ConversationStore 校验。

use super::super::tool_executions::ToolExecutionLookup;
use super::{AttachmentsPayload, IpcError, StoredMessage, human_message_positions};
use echo_agent_app_core::api::conversation_projection::SavedMessage;
use echo_agent_app_core::api::tool_execution::ToolExecutionOwner;

#[path = "conversations_history_content.rs"]
mod content;
pub(super) use content::read_content;

#[path = "conversations_history_native.rs"]
pub(super) mod native;

#[path = "conversations_history_metadata.rs"]
pub(super) mod metadata;

#[path = "conversations_history_display.rs"]
pub(super) mod display;

pub(super) const RESPONSE_BYTE_BUDGET: usize = 512 * 1024;

fn confirmed_answer_message(
    row: &StoredMessage,
    answer: &echo_agent::memory::StoreHistoryConfirmedAnswer,
    workspace: &str,
) -> serde_json::Value {
    serde_json::json!({
        "role": "assistant",
        "message_id": answer.root_turn_id,
        "created_at": row.created_at,
        "content": row.content,
        "final_answer_confirmed": true,
        "turn_source": {
            "workspace_id": workspace,
            "conversation_id": row.conversation_id,
            "root_turn_id": answer.root_turn_id,
            "turn_id": answer.turn_id,
            "execution_id": answer.execution_id,
        },
        "final_answer_source": {
            "execution_id": answer.execution_id,
            "request_id": answer.request_id.as_deref().unwrap_or_default(),
            "sequence": answer.sequence,
            "blocks": [],
        },
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScopedSnapshot {
    pub workspace_id: String,
    pub workspace_generation: String,
    pub conversation_id: String,
    pub store_snapshot: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScopedContentRef {
    pub kind: BodyRefKind,
    pub snapshot_id: String,
    pub reference: String,
    pub field: String,
    pub bytes: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BodyRefKind {
    Body,
}

pub(super) fn encode_token(value: &impl serde::Serialize) -> Result<String, IpcError> {
    let bytes = serde_json::to_vec(value).map_err(|error| IpcError::Internal(error.to_string()))?;
    Ok(format!("eh1:{}", hex::encode(bytes)))
}

pub(super) fn decode_token<T: serde::de::DeserializeOwned>(token: &str) -> Result<T, IpcError> {
    if token.len() > 64 * 1024 {
        return Err(IpcError::Validation("历史读取身份超过预算".into()));
    }
    let raw = token
        .strip_prefix("eh1:")
        .ok_or_else(|| IpcError::Validation("历史读取身份无效".into()))?;
    let bytes =
        hex::decode(raw).map_err(|_| IpcError::Validation("历史读取身份编码无效".into()))?;
    serde_json::from_slice(&bytes).map_err(|_| IpcError::Validation("历史读取身份格式无效".into()))
}

impl ScopedSnapshot {
    pub fn validate_scope(
        &self,
        workspace: &str,
        generation: &str,
        conversation: &str,
    ) -> Result<(), IpcError> {
        if self.workspace_id != workspace
            || self.workspace_generation != generation
            || self.conversation_id != conversation
        {
            return Err(IpcError::Validation(
                "历史读取身份不属于当前工作区代次或会话".into(),
            ));
        }
        Ok(())
    }
}

pub(super) fn read_context() -> Result<echo_agent::memory::PersistenceCallContext, IpcError> {
    echo_agent::memory::PersistenceCallContext::with_timeout(std::time::Duration::from_secs(30))
        .map_err(|error| IpcError::Validation(error.to_string()))
}

/// 只保存原Store已校验的canonical读取边界，不按消息ID数值推导顺序。
#[derive(Debug, Clone, Copy)]
pub(super) struct FrozenHistoryPrefix {
    pub message_count: usize,
    pub tail_id: Option<i64>,
}

impl FrozenHistoryPrefix {
    fn from_validated(
        snapshot: &echo_agent::memory::StoreHistorySnapshot,
    ) -> Result<Self, IpcError> {
        let message_count = snapshot
            .frozen_message_count
            .parse::<usize>()
            .map_err(|_| IpcError::Validation("冻结历史消息数量无效或超出本机范围".into()))?;
        if message_count.to_string() != snapshot.frozen_message_count {
            return Err(IpcError::Validation(
                "冻结历史消息数量不是规范十进制字符串".into(),
            ));
        }
        let tail_id = snapshot
            .frozen_head
            .as_deref()
            .map(|value| {
                let id = value
                    .parse::<i64>()
                    .map_err(|_| IpcError::Validation("冻结历史尾行身份无效".into()))?;
                if id <= 0 || id.to_string() != value {
                    return Err(IpcError::Validation(
                        "冻结历史尾行身份不是规范字符串".into(),
                    ));
                }
                Ok(id)
            })
            .transpose()?;
        if (message_count == 0) != tail_id.is_none() {
            return Err(IpcError::Validation("冻结历史数量与尾行身份不一致".into()));
        }
        Ok(Self {
            message_count,
            tail_id,
        })
    }
}

pub(super) async fn operation_snapshot_prefix(
    store: &dyn echo_agent::memory::ConversationStore,
    workspace: &str,
    generation: &str,
    conversation: &str,
    anchor: &ConversationOperationAnchor,
) -> Result<Option<FrozenHistoryPrefix>, IpcError> {
    if let ConversationOperationAnchor::History {
        snapshot_id,
        history_message_id,
    } = anchor
    {
        let snapshot: ScopedSnapshot = decode_token(snapshot_id)?;
        snapshot.validate_scope(workspace, generation, conversation)?;
        let validated = store
            .validate_history_snapshot(read_context()?, conversation, &snapshot.store_snapshot)
            .await
            .map_err(|error| IpcError::Validation(error.to_string()))?;
        let id = history_message_id
            .parse::<i64>()
            .map_err(|_| IpcError::Validation("历史消息身份无效".into()))?;
        if id <= 0 || id.to_string() != *history_message_id {
            return Err(IpcError::Validation("历史消息身份不是规范字符串".into()));
        }
        // 真正成员资格在裁好的canonical前缀内查找；tail_id不是最大ID。
        return FrozenHistoryPrefix::from_validated(&validated).map(Some);
    }
    Ok(None)
}

pub(super) async fn validate_operation_snapshot(
    store: &dyn echo_agent::memory::ConversationStore,
    workspace: &str,
    generation: &str,
    conversation: &str,
    anchor: &ConversationOperationAnchor,
) -> Result<(), IpcError> {
    operation_snapshot_prefix(store, workspace, generation, conversation, anchor).await?;
    Ok(())
}

pub(super) fn retain_frozen_rows(
    rows: &mut Vec<StoredMessage>,
    prefix: Option<FrozenHistoryPrefix>,
) -> Result<(), IpcError> {
    if let Some(prefix) = prefix {
        if rows.len() < prefix.message_count {
            return Err(IpcError::Validation("canonical历史短于冻结前缀".into()));
        }
        rows.truncate(prefix.message_count);
        if rows.iter().any(|row| row.id.is_none_or(|id| id <= 0)) {
            return Err(IpcError::Validation("历史操作的canonical行缺少身份".into()));
        }
        if rows.last().and_then(|row| row.id) != prefix.tail_id {
            return Err(IpcError::Validation(
                "冻结历史尾行与canonical前缀不一致".into(),
            ));
        }
    }
    Ok(())
}

pub(super) async fn resolve_current_operation_turn(
    state: &echo_agent_app_core::api::AppState,
    runtime: &super::ScopedChatRuntime,
    generation: &str,
    conversation: &str,
    anchor: &ConversationOperationAnchor,
) -> Result<usize, IpcError> {
    let scope = runtime.execution_scope();
    let workspace = scope.workspace_id();
    let store = super::store_for_runtime(runtime)?;
    validate_operation_snapshot(store.as_ref(), workspace, generation, conversation, anchor)
        .await?;
    // 显式编辑/分叉需要完整前缀；不是历史首屏或翻页的读取兜底。
    let mut rows = store
        .get_messages(conversation)
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let prefix =
        operation_snapshot_prefix(store.as_ref(), workspace, generation, conversation, anchor)
            .await?;
    retain_frozen_rows(&mut rows, prefix)?;
    if rows
        .iter()
        .any(|message| message.conversation_id != conversation)
    {
        return Err(IpcError::Validation("操作锚点的行归属不一致".into()));
    }
    let internal = state
        .internal_message_ids_scoped(workspace, conversation)
        .await
        .map_err(IpcError::Internal)?
        .into_iter()
        .collect();
    super::retain_public_messages(&mut rows, &internal)?;
    let turn = match (anchor, resolve_operation_turn(&rows, anchor)) {
        (_, Ok(turn)) => turn,
        (ConversationOperationAnchor::Live { message_id }, Err(_)) => {
            // 真实运行 transcript 的稳定 turn 坐标可由原 publication 投影提供；
            // 不从正文、时间戳或资源路径推测用户消息身份。
            let projected = super::project_conversation_messages_with_native_history(
                rows.clone(),
                None,
                &internal,
                workspace,
                conversation,
                &runtime.chat_events(),
                &state.tasks.cancel_token,
            )
            .await?;
            let positions = human_message_positions(&rows)?;
            let mut turns = std::collections::HashSet::new();
            for (index, message) in projected.iter().enumerate() {
                if message.message_id.as_deref() == Some(message_id.as_str())
                    || message
                        .turn_source
                        .as_ref()
                        .is_some_and(|source| source.root_turn_id == *message_id)
                {
                    let turn = positions
                        .iter()
                        .rposition(|position| *position <= index)
                        .ok_or_else(|| IpcError::Validation("所选运行消息没有用户回合".into()))?;
                    turns.insert(turn);
                }
            }
            if turns.len() != 1 {
                return Err(IpcError::Validation(
                    "所选运行身份不存在或跨多个用户回合".into(),
                ));
            }
            turns
                .into_iter()
                .next()
                .ok_or_else(|| IpcError::Validation("运行身份没有用户回合".into()))?
        }
        (_, Err(error)) => return Err(error),
    };
    validate_operation_snapshot(store.as_ref(), workspace, generation, conversation, anchor)
        .await?;
    state
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    Ok(turn)
}

pub(super) fn content_reference(
    snapshot_id: &str,
    field: &str,
    value: &echo_agent::memory::StoreHistoryContentRef,
) -> Result<serde_json::Value, IpcError> {
    native::content_format(field)?;
    let bytes = value
        .bytes
        .ok_or_else(|| {
            IpcError::Validation("只支持具有精确字节数的物理正文引用；元数据仍未就绪".into())
        })?
        .to_string();
    let reference = encode_token(&ScopedContentRef {
        kind: BodyRefKind::Body,
        snapshot_id: snapshot_id.into(),
        reference: value.reference.clone(),
        field: field.into(),
        bytes: bytes.clone(),
    })?;
    Ok(
        serde_json::json!({"kind":"body","ref":reference,"field":field,"bytes":bytes,"sha256":value.sha256}),
    )
}

#[cfg(test)]
pub(super) async fn load_page(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    generation: &str,
    conversation_id: &str,
    snapshot_id: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
) -> Result<serde_json::Value, IpcError> {
    load_selected_page(
        state,
        workspace_id,
        generation,
        conversation_id,
        snapshot_id,
        before,
        limit,
        HistorySelection::Full,
    )
    .await
}

pub(super) async fn load_selected_page(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    generation: &str,
    conversation_id: &str,
    snapshot_id: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
    selection: HistorySelection,
) -> Result<serde_json::Value, IpcError> {
    let read = read_page(
        state,
        workspace_id,
        generation,
        conversation_id,
        snapshot_id,
        before,
        limit,
        selection,
    )
    .await?;
    project_page(state, workspace_id, generation, conversation_id, read, Ok).await
}

/// 只携带本次有限读取的结果、原冻结身份和原control；不持有数据库事务。
pub(super) struct HistoryPageRead {
    control: echo_agent_app_core::api::state::ScopedWorkspaceControl,
    context: echo_agent::memory::PersistenceCallContext,
    page: echo_agent::memory::StoreHistoryPage,
    snapshot_id: String,
    page_before: Option<String>,
    page_limit: usize,
    selection: HistorySelection,
    side: Option<echo_agent_app_core::api::side_conversation::SideConversationEntry>,
}

#[derive(Clone, Copy)]
pub(super) enum HistorySelection {
    Full,
    Dialogue,
    Message(i64),
}

pub(super) async fn read_page(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    generation: &str,
    conversation_id: &str,
    snapshot_id: Option<String>,
    before: Option<String>,
    limit: Option<usize>,
    selection: HistorySelection,
) -> Result<HistoryPageRead, IpcError> {
    let control = state
        .workspace_control_for_generation(workspace_id, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let store = control
        .runtime()
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".into()))?;
    let scoped = snapshot_id
        .as_deref()
        .map(decode_token::<ScopedSnapshot>)
        .transpose()?;
    if let Some(snapshot) = &scoped {
        snapshot.validate_scope(workspace_id, generation, conversation_id)?;
    }
    if before.as_ref().is_some_and(|value| value.is_empty()) {
        return Err(IpcError::Validation("历史页游标不能为空".into()));
    }
    let cancel = &state.tasks.cancel_token;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("会话历史读取已取消".into()));
    }
    let context = read_context()?;
    let page_limit = page_limit(limit)?;
    let page_limit = match selection {
        HistorySelection::Dialogue => page_limit.min(40),
        _ => page_limit,
    };
    let page_before = before.clone();
    let request = echo_agent::memory::StoreHistoryPageRequest {
        conversation_id: conversation_id.into(),
        snapshot: scoped.as_ref().map(|value| value.store_snapshot.clone()),
        before,
        limit: page_limit,
        byte_budget: RESPONSE_BYTE_BUDGET / 2,
    };
    let side = if matches!(selection, HistorySelection::Dialogue) {
        echo_agent_app_core::api::side_conversation::SideConversationService::new(
            std::sync::Arc::clone(&state.agent_router),
        )
        .relation_for_child(std::sync::Arc::clone(&store), workspace_id, conversation_id)
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?
    } else {
        None
    };
    let page = match selection {
        HistorySelection::Full => store.get_history_page(context, request).await,
        HistorySelection::Dialogue => {
            store
                .get_dialogue_history_page(context, request, side.is_some())
                .await
        }
        HistorySelection::Message(id) => store.get_history_message(context, request, id).await,
    }
    .map_err(|error| IpcError::Validation(error.to_string()))?;
    if page.snapshot.conversation_id != conversation_id
        || page.has_more != page.next_before_id.is_some()
        || scoped
            .as_ref()
            .is_some_and(|value| value.store_snapshot != page.snapshot.snapshot_id)
    {
        return Err(IpcError::Validation(
            "历史页返回了不一致的快照或游标".into(),
        ));
    }
    let snapshot_id = match snapshot_id {
        Some(snapshot_id) => snapshot_id,
        None => encode_token(&ScopedSnapshot {
            workspace_id: workspace_id.into(),
            workspace_generation: generation.into(),
            conversation_id: conversation_id.into(),
            store_snapshot: page.snapshot.snapshot_id.clone(),
        })?,
    };
    Ok(HistoryPageRead {
        control,
        context,
        page,
        snapshot_id,
        page_before,
        page_limit,
        selection,
        side,
    })
}

pub(super) async fn project_page(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    generation: &str,
    conversation_id: &str,
    mut read: HistoryPageRead,
    response_for_page: impl Fn(serde_json::Value) -> Result<serde_json::Value, IpcError>,
) -> Result<serde_json::Value, IpcError> {
    loop {
        let message_count = read.page.messages.len();
        let selection = read.selection;
        let retry_snapshot = read.snapshot_id.clone();
        let retry_before = read.page_before.clone();
        let (page, is_side) = if matches!(selection, HistorySelection::Dialogue) {
            render_dialogue_page(state, workspace_id, generation, conversation_id, read).await?
        } else {
            render_page(state, workspace_id, generation, conversation_id, read).await?
        };
        let response = response_for_page(page)?;
        if within_response_budget(&response)? {
            if is_side {
                state
                    .mark_side_conversation_viewed(workspace_id, conversation_id)
                    .await
                    .map_err(IpcError::Internal)?;
            }
            return Ok(response);
        }
        if message_count <= 1 {
            return Err(response_budget_error());
        }

        // Native references and tool summaries expand after the Store's byte budget.
        // Read a smaller suffix from the original boundary so the Store issues the next cursor.
        read = read_page(
            state,
            workspace_id,
            generation,
            conversation_id,
            Some(retry_snapshot),
            retry_before,
            Some(message_count / 2),
            selection,
        )
        .await?;
    }
}

pub(super) async fn load_subagent_history(
    state: &echo_agent_app_core::api::AppState,
    workspace: &str,
    generation: &str,
    conversation: &str,
    snapshot_id: &str,
    cursor: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    use echo_agent_app_core::api::chat_event_log as chat;
    let scoped: ScopedSnapshot = decode_token(snapshot_id)?;
    scoped.validate_scope(workspace, generation, conversation)?;
    let control = state
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let store = control
        .runtime()
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".into()))?;
    let context = read_context()?;
    let snapshot = store
        .validate_history_snapshot(context, conversation, &scoped.store_snapshot)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let page = chat::read_subagent_history_page(
        &control.runtime().chat_events(),
        context,
        chat::NativeHistoryManifestScope {
            workspace_id: workspace.into(),
            workspace_generation: generation.into(),
            store_snapshot: snapshot,
        },
        cursor,
    )
    .await
    .map_err(|error| IpcError::Validation(error.to_string()))?;
    store
        .validate_history_snapshot(context, conversation, &scoped.store_snapshot)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    state
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if state.tasks.cancel_token.is_cancelled() {
        return Err(IpcError::Validation("子智能体历史读取已取消".into()));
    }
    let mut response = serde_json::json!({
        "workspace_id":workspace, "workspace_generation":generation,
        "conversation_id":conversation, "snapshot_id":snapshot_id,
        "records":page.records, "next_cursor":page.next_cursor, "incomplete":page.incomplete,
    });
    native::message_integer_coordinates(&mut response["records"]);
    ensure_response_budget(&response)?;
    Ok(response)
}

async fn render_dialogue_page(
    state: &echo_agent_app_core::api::AppState,
    workspace: &str,
    generation: &str,
    conversation: &str,
    read: HistoryPageRead,
) -> Result<(serde_json::Value, bool), IpcError> {
    use echo_agent::memory::{
        StoreHistoryField, StoreHistoryMetadataNodesRequest, StoreHistoryMetadataSelector,
    };
    use echo_agent_app_core::api::chat_event_log as chat;
    use serde_json::json;

    let HistoryPageRead {
        control,
        context,
        page,
        snapshot_id,
        side,
        ..
    } = read;
    let store = control
        .runtime()
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".into()))?;
    let log = control.runtime().chat_events();
    let cancel = &state.tasks.cancel_token;
    let scope = chat::NativeHistoryManifestScope {
        workspace_id: workspace.into(),
        workspace_generation: generation.into(),
        store_snapshot: page.snapshot.clone(),
    };
    let ids = page
        .messages
        .iter()
        .filter_map(|row| row.id)
        .collect::<Vec<_>>();
    let internal = state
        .internal_message_ids_for_history_page(
            workspace,
            conversation,
            page.snapshot.conversation_epoch,
            &ids,
        )
        .await
        .map_err(IpcError::Internal)?;
    let mut assistant_page = page.clone();
    assistant_page.messages.retain(|row| {
        row.role == "assistant"
            && row.id.is_some_and(|id| {
                page.message_info.get(&id.to_string()).is_some_and(|info| {
                    info.native_manifest.is_some() && info.confirmed_answer.is_none()
                })
            })
    });
    let selected = if assistant_page.messages.is_empty() {
        Vec::new()
    } else {
        let rows = std::mem::take(&mut assistant_page.messages);
        let mut batches = vec![0..rows.len()];
        let mut verified = Vec::new();
        while let Some(batch) = batches.pop() {
            if cancel.is_cancelled() {
                return Err(IpcError::Validation("会话历史读取已取消".into()));
            }
            assistant_page.messages.clear();
            assistant_page
                .messages
                .extend_from_slice(&rows[batch.clone()]);
            match chat::read_native_history_manifest_selectors(
                store.as_ref(),
                context,
                &scope,
                &assistant_page,
                RESPONSE_BYTE_BUDGET / 2,
                cancel,
            )
            .await
            {
                Ok(selection) => verified.extend(selection.selectors),
                Err(
                    error @ (chat::ChatEventLogError::NativeHistoryReadChanged
                    | chat::ChatEventLogError::NativeHistoryReadCancelled),
                ) => {
                    return Err(IpcError::Validation(error.to_string()));
                }
                Err(_) if batch.len() > 1 => {
                    // Store errors can wrap stale snapshot failures. Check the
                    // original snapshot before spending more reads on this batch.
                    store
                        .validate_history_snapshot(
                            context,
                            conversation,
                            &page.snapshot.snapshot_id,
                        )
                        .await
                        .map_err(|error| IpcError::Validation(error.to_string()))?;
                    let midpoint = batch.start + batch.len() / 2;
                    batches.push(midpoint..batch.end);
                    batches.push(batch.start..midpoint);
                }
                Err(_) => {}
            }
        }
        verified
    };
    let mut selectors = selected
        .into_iter()
        .map(|selector| (selector.message_id.clone(), selector))
        .collect::<std::collections::HashMap<_, _>>();

    let inputs = page
        .messages
        .iter()
        .filter(|row| {
            row.role == "user"
                || (row.role == "assistant"
                    && row.id.is_some_and(|id| {
                        page.message_info.get(&id.to_string()).is_some_and(|info| {
                            matches!(info.execution_coordinates, StoreHistoryField::Absent)
                        })
                    }))
        })
        .filter_map(|row| {
            let id = row.id?.to_string();
            page.message_info.get(&id).filter(|info| {
                !info.metadata_complete
                    && info
                        .metadata_extensions
                        .as_ref()
                        .is_some_and(|root| root.child_count != "0")
            })?;
            let needs_part_text =
                row.role == "user" && row.content.is_none() && !page.content_refs.contains_key(&id);
            Some((id, needs_part_text))
        })
        .collect::<Vec<_>>();
    let mut input_nodes = std::collections::HashMap::new();
    for batch in inputs.chunks(20) {
        let selectors = batch
            .iter()
            .flat_map(|(id, needs_part_text)| {
                [
                    Some("/eko_visibility"),
                    Some("/display_content"),
                    needs_part_text.then_some("/content/0/text"),
                ]
                .into_iter()
                .flatten()
                .map(|path| StoreHistoryMetadataSelector {
                    message_id: id.clone(),
                    path: path.into(),
                })
            })
            .collect();
        if let Ok(response) = store
            .get_history_metadata_nodes(
                context,
                StoreHistoryMetadataNodesRequest {
                    conversation_id: conversation.into(),
                    snapshot: page.snapshot.snapshot_id.clone(),
                    selectors,
                    byte_budget: RESPONSE_BYTE_BUDGET / 2,
                },
            )
            .await
        {
            for row in response.items {
                input_nodes
                    .entry(row.message_id)
                    .or_insert_with(std::collections::HashMap::new)
                    .insert(row.path, row.node.and_then(|node| node.value));
            }
        }
    }

    let mut messages = Vec::new();
    for row in page.messages {
        let id = row
            .id
            .ok_or_else(|| IpcError::Internal("历史消息缺少身份".into()))?;
        let key = id.to_string();
        let info = page
            .message_info
            .get(&key)
            .ok_or_else(|| IpcError::Internal("历史消息缺少来源头".into()))?;
        if !info.native {
            if side.is_none() && internal.contains(&id) {
                continue;
            }
            let attachments = row
                .attachments_json
                .as_deref()
                .and_then(AttachmentsPayload::parse);
            let display_content = attachments
                .as_ref()
                .and_then(|value| value.display_content.clone());
            let mut value = json!({
                "role":row.role, "history_message_id":key, "created_at":row.created_at,
                "content":display_content.clone().or(row.content), "final_answer_confirmed":false,
                "message_id":attachments.as_ref().and_then(|v| v.message_id.as_ref()),
                "attachments":attachments.as_ref().map(|v| &v.attachments),
            });
            if display_content.is_none() {
                if let Some(reference) = page.content_refs.get(&key) {
                    value["content_ref"] = content_reference(&snapshot_id, "content", reference)?;
                }
            }
            if let Some(reference) = page
                .deferred_fields
                .get(&key)
                .and_then(|fields| fields.get("attachments_json"))
            {
                value["deferred_fields"]["attachments_json"] =
                    content_reference(&snapshot_id, "attachments_json", reference)?;
            }
            messages.push(value);
            continue;
        }
        if row.role == "user" {
            if !info.metadata_complete {
                if side.is_none() && internal.contains(&id) {
                    continue;
                }
                let mut value = json!({
                    "role":"user", "history_message_id":key, "created_at":row.created_at,
                    "content":null, "metadata_complete":false,
                    "internal_agent":internal.contains(&id),
                });
                {
                    let nodes = input_nodes.remove(&key);
                    let visibility = nodes
                        .as_ref()
                        .and_then(|nodes| nodes.get("/eko_visibility"));
                    if side.is_none() && visibility.is_some_and(|field| field.is_some()) {
                        continue;
                    }
                    let display = nodes.as_ref().and_then(|nodes| {
                        nodes
                            .get("/display_content")
                            .and_then(Option::as_ref)
                            .or_else(|| nodes.get("/content/0/text").and_then(Option::as_ref))
                    });
                    match display {
                        Some(StoreHistoryField::Loaded { value: text, .. }) if text.is_string() => {
                            value["content"] = text.clone();
                        }
                        Some(StoreHistoryField::Deferred { reference }) => {
                            value["content_ref"] =
                                content_reference(&snapshot_id, "metadata_text", reference)?;
                        }
                        _ if side.is_some()
                            || visibility.is_some()
                            || info
                                .metadata_extensions
                                .as_ref()
                                .is_some_and(|root| root.child_count == "0") =>
                        {
                            value["content"] = json!(row.content);
                            if let Some(reference) = page.content_refs.get(&key) {
                                value["content_ref"] =
                                    content_reference(&snapshot_id, "content", reference)?;
                            }
                        }
                        _ => value["presentation_unavailable"] = true.into(),
                    }
                    value["native_message_info"] = native::message_info(&snapshot_id, &key, info)?;
                    value["native_display_ref"] = encode_token(&display::NativeDisplayRef {
                        snapshot_id: snapshot_id.clone(),
                        history_message_id: key,
                        page_before: None,
                        page_limit: 1,
                        dialogue: true,
                    })?
                    .into();
                }
                messages.push(value);
                continue;
            }
            let input = super::project_stored_message(row)?;
            if side.is_none()
                && (internal.contains(&id) || input.internal_agent)
                && input.agent_input.is_none()
            {
                continue;
            }
            let mut value = json!({
                "role":"user", "history_message_id":key, "message_id":input.message_id,
                "created_at":input.created_at, "agent_input":input.agent_input,
                "attachments":input.attachments, "content":input.content,
            });
            if let Some(reference) = page.content_refs.get(&key) {
                value["content_ref"] = content_reference(&snapshot_id, "content", reference)?;
            }
            if let Some(branch) = &side
                && page.message_info.get(&key).is_some_and(|info| {
                    u64::try_from(branch.snapshot_message_count).ok()
                        == Some(info.canonical_ordinal)
                })
            {
                value["message_id"] = format!("side-start:{}", branch.group_id).into();
            }
            messages.push(value);
            continue;
        }
        if side.is_none()
            && (internal.contains(&id)
                || echo_agent_app_core::api::side_conversation::is_internal_agent_message(
                    row.attachments_json.as_deref(),
                ))
        {
            continue;
        }
        if let Some(answer) = &info.confirmed_answer {
            let mut value = confirmed_answer_message(&row, answer, workspace);
            value["history_message_id"] = key.as_str().into();
            value["native_display_ref"] = encode_token(&display::NativeDisplayRef {
                snapshot_id: snapshot_id.clone(),
                history_message_id: key.clone(),
                page_before: None,
                page_limit: 1,
                dialogue: true,
            })?
            .into();
            if let Some(reference) = page.content_refs.get(&key) {
                value["content_ref"] = content_reference(&snapshot_id, "content", reference)?;
            }
            messages.push(value);
            continue;
        }
        let progress = matches!(info.execution_coordinates, StoreHistoryField::Absent)
            && (info.raw_blocks.is_some()
                || info.approved_blocks.is_some()
                || info.tool_calls.is_some());
        if matches!(info.execution_coordinates, StoreHistoryField::Absent) && !progress {
            // Plain display rows carry no native final-answer authority.
            let nodes = input_nodes.remove(&key);
            let visibility_read = nodes
                .as_ref()
                .and_then(|nodes| nodes.get("/eko_visibility"));
            if side.is_none() && visibility_read.is_some_and(|field| field.is_some()) {
                continue;
            }
            let mut reference = page
                .content_refs
                .get(&key)
                .map(|reference| ("content", reference));
            let mut content = row.content.clone();
            if let Some(attachments) = row
                .attachments_json
                .as_deref()
                .and_then(AttachmentsPayload::parse)
                && let Some(display) = attachments.display_content
            {
                content = Some(display);
                reference = None;
            }
            if let Some(display) = nodes
                .as_ref()
                .and_then(|nodes| nodes.get("/display_content"))
                .and_then(Option::as_ref)
            {
                match display {
                    StoreHistoryField::Loaded { value, .. } if value.is_string() => {
                        content = value.as_str().map(str::to_owned);
                        reference = None;
                    }
                    StoreHistoryField::Deferred { reference: field } => {
                        content = None;
                        reference = Some(("metadata_text", field));
                    }
                    _ => {}
                }
            }
            let visibility_missing = side.is_none()
                && info.native
                && !info.metadata_complete
                && info
                    .metadata_extensions
                    .as_ref()
                    .is_some_and(|root| root.child_count != "0")
                && visibility_read.is_none();
            let mut value = json!({
                "role":"assistant", "history_message_id":key, "created_at":row.created_at,
                "content":content, "final_answer_confirmed":false,
            });
            if visibility_missing {
                value["content"] = serde_json::Value::Null;
                value["presentation_unavailable"] = true.into();
            } else if let Some((field, reference)) = reference
                && content.is_none()
            {
                value["content_ref"] = content_reference(&snapshot_id, field, reference)?;
            }
            messages.push(value);
            continue;
        }
        let selector = selectors.remove(&key);
        let progress_detail_available = progress && selector.is_some();
        let approval = if let Some(selector) = selector {
            // Derive a progress row's turn grouping from one original approved part.
            // Final text still needs its own terminal publication.
            let selection = if progress && selector.manifest.approved.is_some() {
                let manifest = chat::NativeHistoryManifestSelection {
                    scope: scope.clone(),
                    selectors: vec![selector.clone()],
                };
                chat::read_native_history_approved_part_selectors(
                    store.as_ref(),
                    context,
                    &manifest,
                    chat::NativeApprovedPartRequest {
                        message_id: key.clone(),
                        after: None,
                        limit: 1,
                        byte_budget: 16 * 1024,
                    },
                    cancel,
                )
                .await
                .unwrap_or(chat::NativeApprovedPartSelection {
                    scope: scope.clone(),
                    selector,
                    approved: None,
                })
            } else {
                chat::NativeApprovedPartSelection {
                    scope: scope.clone(),
                    selector,
                    approved: None,
                }
            };
            chat::approve_native_history_display_page(
                &log,
                store.as_ref(),
                context,
                &selection,
                cancel,
            )
            .await
            .ok()
        } else {
            None
        };
        let execution_status = match &info.execution_status {
            echo_agent::memory::StoreHistoryField::Loaded { value, .. } => Some(value),
            _ => None,
        };
        let final_confirmed = approval
            .as_ref()
            .is_some_and(|value| value.final_answer_confirmed);
        let turn_source = approval
            .as_ref()
            .and_then(|value| value.turn_source.as_ref());
        let mut value = json!({
            "role":"assistant", "history_message_id":key, "created_at":row.created_at,
            "content":null, "turn_source":turn_source, "execution_status":execution_status,
            "final_answer_confirmed":final_confirmed,
            "final_answer_source":approval.as_ref().and_then(|value| value.final_answer_source.as_ref()),
            "presentation_unavailable":!final_confirmed && turn_source.is_none() && !progress_detail_available,
            "native_message_info": {"native":true,"canonical_ordinal":info.canonical_ordinal.to_string()},
        });
        if turn_source.is_some() || progress_detail_available {
            value["native_display_ref"] = encode_token(&display::NativeDisplayRef {
                snapshot_id: snapshot_id.clone(),
                history_message_id: key.clone(),
                page_before: None,
                page_limit: 1,
                dialogue: true,
            })?
            .into();
        }
        if let Some(reference) = approval
            .as_ref()
            .filter(|_| final_confirmed)
            .and_then(|value| value.approved_content.as_ref())
        {
            let inline = row.content.as_ref().filter(|text| {
                use sha2::Digest;
                reference.bytes == u64::try_from(text.len()).ok()
                    && reference.sha256.as_deref()
                        == Some(hex::encode(sha2::Sha256::digest(text.as_bytes())).as_str())
            });
            if let Some(text) = inline {
                value["content"] = text.as_str().into();
            } else {
                value["content_ref"] = content_reference(&snapshot_id, "content", reference)?;
            }
        }
        native::message_integer_coordinates(&mut value);
        messages.push(value);
    }
    store
        .validate_history_snapshot(context, conversation, &page.snapshot.snapshot_id)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    state
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("会话历史读取已取消".into()));
    }
    Ok((
        json!({
            "dialogue_only":true, "workspace_id":workspace, "workspace_generation":generation,
            "conversation_id":conversation, "database_id":page.snapshot.database_id, "snapshot_id":snapshot_id,
            "frozen_message_count":page.snapshot.frozen_message_count, "messages":messages,
            "has_more":page.has_more, "next_before_id":page.next_before_id, "tool_summaries":[],
            "presentation_complete":false, "pending_detail_count":0,
        }),
        side.is_some(),
    ))
}

async fn render_page(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    generation: &str,
    conversation_id: &str,
    read: HistoryPageRead,
) -> Result<(serde_json::Value, bool), IpcError> {
    let HistoryPageRead {
        control,
        context,
        page,
        snapshot_id,
        page_before,
        page_limit,
        ..
    } = read;
    let store = control
        .runtime()
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".into()))?;
    let cancel = &state.tasks.cancel_token;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("会话历史读取已取消".into()));
    }
    // 首屏在metadata前冻结S；metadata后的await不能另建新snapshot来接纳新incarnation。
    // 先核原S再访问来源投影，避免把epoch变化误报为缺少工具/可见性元数据。
    store
        .validate_history_snapshot(context, conversation_id, &page.snapshot.snapshot_id)
        .await
        .map_err(|error| {
            IpcError::Validation(format!("历史读取期间会话身份已变更或原快照不可用：{error}"))
        })?;
    let page_message_ids = page
        .messages
        .iter()
        .filter_map(|message| message.id)
        .collect::<Vec<_>>();
    let internal_ids = state
        .internal_message_ids_for_history_page(
            workspace_id,
            conversation_id,
            page.snapshot.conversation_epoch,
            &page_message_ids,
        )
        .await
        .map_err(IpcError::Internal)?
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    let side_service = echo_agent_app_core::api::side_conversation::SideConversationService::new(
        std::sync::Arc::clone(&state.agent_router),
    );
    let side = side_service
        .relation_for_child(std::sync::Arc::clone(&store), workspace_id, conversation_id)
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let mut complete_rows = Vec::new();
    let mut ordered_ids = Vec::new();
    let mut partial = std::collections::BTreeMap::new();
    let mut seen = std::collections::HashSet::new();
    for message in page.messages {
        if message.conversation_id != conversation_id {
            return Err(IpcError::Validation("历史行不属于所选会话".into()));
        }
        let id = message
            .id
            .filter(|id| *id > 0)
            .ok_or_else(|| IpcError::Internal("持久化历史消息缺少稳定身份".into()))?
            .to_string();
        if !seen.insert(id.clone()) {
            return Err(IpcError::Internal("历史页含重复消息身份".into()));
        }
        let info = page
            .message_info
            .get(&id)
            .ok_or_else(|| IpcError::Internal("历史页缺少消息完整性信息".into()))?;
        if side.is_none()
            && info.confirmed_answer.is_some()
            && message.id.is_some_and(|id| internal_ids.contains(&id))
        {
            continue;
        }
        ordered_ids.push(id.clone());
        if let Some(answer) = &info.confirmed_answer {
            partial.insert(id, confirmed_answer_message(&message, answer, workspace_id));
        } else if !info.metadata_complete {
            // 不完整 native 元数据不能送入 restore_message，或降格成普通已批准正文。
            partial.insert(
                id,
                serde_json::json!({
                    "role":message.role,"created_at":message.created_at,"content":null,
                    "metadata_complete":false,"presentation_unavailable":true,"canonical_detail_available":false,
                }),
            );
        } else {
            complete_rows.push(message);
        }
    }
    if side.is_none() {
        super::retain_gui_messages(&mut complete_rows, &internal_ids)?;
    }
    let complete_ids = complete_rows
        .iter()
        .filter_map(|message| message.id.map(|id| id.to_string()))
        .collect::<Vec<_>>();
    // This proof is derived from the original stored rows before projection
    // removes import metadata. Equal display coordinates cannot recreate it.
    let canonical_detail_rows = complete_rows
        .iter()
        .map(super::canonical_tool_detail_available)
        .collect::<Result<Vec<_>, _>>()?;
    let proven_local = canonical_detail_rows
        .iter()
        .enumerate()
        .filter_map(|(index, available)| available.then_some(index))
        .collect::<std::collections::HashSet<_>>();
    let mut projected = super::project_conversation_messages_with_native_history(
        complete_rows,
        None,
        &internal_ids,
        workspace_id,
        conversation_id,
        &control.runtime().chat_events(),
        cancel,
    )
    .await?;
    if let Some(side) = side.as_ref() {
        let initial_ordinal = u64::try_from(side.snapshot_message_count)
            .map_err(|_| IpcError::Internal("Side快照位置越界".into()))?;
        for (id, message) in complete_ids.iter().zip(&mut projected) {
            if message.role == "user"
                && !message.internal_agent
                && page
                    .message_info
                    .get(id)
                    .is_some_and(|info| info.canonical_ordinal == initial_ordinal)
            {
                message.message_id = Some(format!("side-start:{}", side.group_id));
            }
        }
    }
    if complete_ids.len() != projected.len() {
        return Err(IpcError::Internal("历史页投影与消息身份不一致".into()));
    }
    let (lookups, boundary_pending) =
        page_tool_lookups_with_proof(&projected, workspace_id, conversation_id, &proven_local);
    let tool_control = control.clone();
    let tool_workspace = workspace_id.to_owned();
    let tool_conversation = conversation_id.to_owned();
    let tools = tokio::task::spawn_blocking(move || {
        super::super::tool_executions::summaries_for_page(
            &tool_control.runtime().tool_executions(),
            &tool_workspace,
            &tool_conversation,
            &lookups,
        )
    })
    .await
    .map_err(|error| IpcError::Internal(error.to_string()))??;
    // 摘要并不代表工具/子代理的完整日志已经加载。
    let mut pending = boundary_pending
        .saturating_add(tools.pending_detail_count)
        .saturating_add(tools.summaries.len());
    let mut values = partial;
    for (index, (id, message)) in complete_ids.into_iter().zip(projected).enumerate() {
        if message.presentation_unavailable {
            pending = pending.saturating_add(1);
        }
        let mut value =
            serde_json::to_value(message).map_err(|error| IpcError::Internal(error.to_string()))?;
        value["canonical_detail_available"] = proven_local.contains(&index).into();
        values.insert(id, value);
    }
    let mut messages = Vec::new();
    for id in ordered_ids {
        let Some(mut message) = values.remove(&id) else {
            continue;
        };
        let object = message
            .as_object_mut()
            .ok_or_else(|| IpcError::Internal("历史消息投影不是object".into()))?;
        object.insert("history_message_id".into(), id.clone().into());
        let info = page
            .message_info
            .get(&id)
            .ok_or_else(|| IpcError::Internal("历史页缺少消息信息".into()))?;
        object.insert("metadata_complete".into(), info.metadata_complete.into());
        object.insert(
            "canonical_ordinal".into(),
            info.canonical_ordinal.to_string().into(),
        );
        object.insert(
            "native_message_info".into(),
            native::message_info(&snapshot_id, &id, info)?,
        );
        if info.confirmed_answer.is_some() || info.native || !info.metadata_complete {
            object.insert(
                "native_display_ref".into(),
                encode_token(&display::NativeDisplayRef {
                    snapshot_id: snapshot_id.clone(),
                    history_message_id: id.clone(),
                    page_before: page_before.clone(),
                    page_limit,
                    dialogue: false,
                })?
                .into(),
            );
        }
        if !info.metadata_complete {
            pending = pending.saturating_add(1);
        }
        if let Some(reference) = page.content_refs.get(&id) {
            let role = object
                .get("role")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| IpcError::Internal("历史消息缺少role".into()))?;
            let hidden = side.is_none()
                && internal_ids.contains(
                    &id.parse::<i64>()
                        .map_err(|_| IpcError::Internal("历史消息ID无效".into()))?,
                );
            if !hidden
                && (info.confirmed_answer.is_some()
                    || content_ref_allowed(
                        role,
                        info.metadata_complete,
                        info.raw_blocks,
                        info.approved_blocks,
                        hidden,
                    ))
            {
                object.insert("content".into(), serde_json::Value::Null);
                object.insert(
                    "content_ref".into(),
                    content_reference(&snapshot_id, "content", reference)?,
                );
            } else {
                object.insert(
                    "unverified_content_ref".into(),
                    content_reference(&snapshot_id, "content", reference)?,
                );
            }
            pending = pending.saturating_add(1);
        }
        if let Some(fields) = page.deferred_fields.get(&id) {
            let fields = fields
                .iter()
                .filter(|(_, reference)| reference.bytes.is_some())
                .map(|(field, reference)| {
                    Ok((
                        field.clone(),
                        content_reference(&snapshot_id, field, reference)?,
                    ))
                })
                .collect::<Result<serde_json::Map<String, serde_json::Value>, IpcError>>()?;
            pending = pending.saturating_add(
                page.deferred_fields
                    .get(&id)
                    .map_or(0, |fields| fields.len()),
            );
            object.insert("deferred_fields".into(), fields.into());
            let unavailable = page
                .deferred_fields
                .get(&id)
                .into_iter()
                .flat_map(|fields| fields.iter())
                .filter(|(_, reference)| reference.bytes.is_none())
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            if !unavailable.is_empty() {
                object.insert(
                    "pending_metadata_fields".into(),
                    serde_json::json!(unavailable),
                );
            }
        }
        // 原header存在不等于Chat见证；首屏尚未读取的批准正文/详情保持未完成。
        if info.raw_blocks.is_some()
            || info.approved_blocks.is_some()
            || !matches!(
                &info.execution_status,
                echo_agent::memory::StoreHistoryField::Absent
            )
            || info.tool_calls.is_some()
            || info
                .metadata_extensions
                .as_ref()
                .is_some_and(|root| root.child_count != "0")
        {
            pending = pending.saturating_add(1);
        }
        native::message_integer_coordinates(&mut message);
        messages.push(message);
    }
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("会话历史读取已取消".into()));
    }
    store
        .validate_history_snapshot(context, conversation_id, &page.snapshot.snapshot_id)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    state
        .workspace_control_for_generation(workspace_id, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let response = serde_json::json!({
        "workspace_id":workspace_id,"workspace_generation":generation,"conversation_id":conversation_id,
        "database_id":page.snapshot.database_id,"snapshot_id":snapshot_id,"frozen_message_count":page.snapshot.frozen_message_count,"messages":messages,"has_more":page.has_more,"next_before_id":page.next_before_id,
        "presentation_complete":pending == 0,"pending_detail_count":pending,"tool_summaries":tools.summaries,
    });
    Ok((response, side.is_some()))
}

pub(super) fn content_ref_allowed(
    role: &str,
    metadata_complete: bool,
    raw: Option<u64>,
    approved: Option<u64>,
    hidden: bool,
) -> bool {
    if hidden {
        return false;
    }
    match role {
        "user" => true,
        "tool" => metadata_complete,
        "assistant" => metadata_complete && raw.is_none() && approved.is_none(),
        _ => false,
    }
}

/// 只消费本页已经通过原 publication/presentation 校验的坐标。缺少页外配对时
/// 明确计为未加载，不扫描整段 transcript 或整个工具仓库来填补边界。
#[cfg(test)]
pub(super) fn page_tool_lookups(
    messages: &[SavedMessage],
    workspace_id: &str,
    conversation_id: &str,
) -> (Vec<ToolExecutionLookup>, usize) {
    let proven_local = (0..messages.len()).collect();
    page_tool_lookups_with_proof(messages, workspace_id, conversation_id, &proven_local)
}

fn page_tool_lookups_with_proof(
    messages: &[SavedMessage],
    workspace_id: &str,
    conversation_id: &str,
    proven_local: &std::collections::HashSet<usize>,
) -> (Vec<ToolExecutionLookup>, usize) {
    use echo_agent_app_core::api::chat_event_log::NativePresentationPayload;
    let mut lookups = Vec::new();
    let mut boundary_pending = 0_usize;
    let mut page_call_ids = std::collections::HashSet::new();
    let mut pending_subagents = std::collections::HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        if !proven_local.contains(&index) {
            boundary_pending = boundary_pending
                .saturating_add(message.tool_calls.as_ref().map_or(0, Vec::len))
                .saturating_add(
                    message
                        .native_presentation
                        .as_ref()
                        .map_or(0, |value| value.records.len()),
                );
            continue;
        }
        if message.turn_source.as_ref().is_some_and(|source| {
            source.workspace_id != workspace_id || source.conversation_id != conversation_id
        }) {
            boundary_pending =
                boundary_pending.saturating_add(message.tool_calls.as_ref().map_or(0, Vec::len));
            continue;
        }
        let message_id = message.message_id.as_deref().or_else(|| {
            message
                .turn_source
                .as_ref()
                .map(|source| source.root_turn_id.as_str())
        });
        for call in message.tool_calls.iter().flatten() {
            page_call_ids.insert(call.id.clone());
            if let Some(message_id) = message_id {
                lookups.push(ToolExecutionLookup {
                    owner: ToolExecutionOwner::Chat {
                        message_id: message_id.into(),
                    },
                    call_id: call.id.clone(),
                });
            } else {
                boundary_pending = boundary_pending.saturating_add(1);
            }
        }
        for record in message
            .native_presentation
            .iter()
            .flat_map(|value| &value.records)
        {
            if record.scope.workspace_id != workspace_id
                || record.scope.conversation_id.as_deref() != Some(conversation_id)
            {
                boundary_pending = boundary_pending.saturating_add(1);
                continue;
            }
            match &record.payload {
                NativePresentationPayload::ToolCall { call_id, .. } => {
                    page_call_ids.insert(call_id.clone());
                    lookups.push(ToolExecutionLookup {
                        owner: ToolExecutionOwner::Chat {
                            message_id: record.scope.message_id.clone(),
                        },
                        call_id: call_id.clone(),
                    });
                }
                NativePresentationPayload::Subagent { event } => {
                    if let Some(id) = &event.execution_id {
                        pending_subagents.insert(id.clone());
                    } else {
                        boundary_pending = boundary_pending.saturating_add(1);
                    }
                    if let (Some(subagent_run_id), Some(call_id)) = (
                        event.execution_id.as_ref(),
                        event
                            .payload
                            .get("call_id")
                            .and_then(serde_json::Value::as_str),
                    ) {
                        lookups.push(ToolExecutionLookup {
                            owner: ToolExecutionOwner::Subagent {
                                subagent_run_id: subagent_run_id.clone(),
                            },
                            call_id: call_id.into(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    for message in messages.iter().filter(|message| message.role == "tool") {
        let paired = message
            .tool_result
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|value| {
                value
                    .get("tool_call_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|call_id| page_call_ids.contains(&call_id));
        if !paired {
            boundary_pending = boundary_pending.saturating_add(1);
        }
    }
    (
        lookups,
        boundary_pending.saturating_add(pending_subagents.len()),
    )
}

/// 用户选择的是稳定消息身份；可见窗口的相对回合序号不进入 IPC。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConversationOperationAnchor {
    History {
        history_message_id: String,
        snapshot_id: String,
    },
    Live {
        message_id: String,
    },
}

pub(super) fn page_limit(limit: Option<usize>) -> Result<usize, IpcError> {
    match limit.unwrap_or(50) {
        0 => Err(IpcError::Validation("历史页大小必须大于零".into())),
        value => Ok(value.min(50)),
    }
}

pub(super) fn ensure_response_budget(value: &impl serde::Serialize) -> Result<(), IpcError> {
    if !within_response_budget(value)? {
        return Err(response_budget_error());
    }
    Ok(())
}

fn within_response_budget(value: &impl serde::Serialize) -> Result<bool, IpcError> {
    let bytes = serde_json::to_vec(value).map_err(|error| IpcError::Internal(error.to_string()))?;
    Ok(bytes.len() <= RESPONSE_BYTE_BUDGET)
}

fn response_budget_error() -> IpcError {
    IpcError::Validation("历史响应超过512KiB预算，需要按引用读取正文或详情".into())
}

/// 调用者先在原 managed-replacement 准入内验证 snapshot，再传入过滤后的完整
/// canonical transcript。这里仅把稳定消息映射到既有 fork 的 human ordinal。
pub(super) fn resolve_operation_turn(
    stored: &[StoredMessage],
    anchor: &ConversationOperationAnchor,
) -> Result<usize, IpcError> {
    let history_id = match anchor {
        ConversationOperationAnchor::History {
            history_message_id,
            snapshot_id,
        } => {
            if snapshot_id.is_empty() {
                return Err(IpcError::Validation("历史快照身份不能为空".into()));
            }
            let id = history_message_id
                .parse::<i64>()
                .map_err(|_| IpcError::Validation("历史消息身份无效".into()))?;
            if id <= 0 || id.to_string() != *history_message_id {
                return Err(IpcError::Validation("历史消息身份不是规范字符串".into()));
            }
            Some(id)
        }
        ConversationOperationAnchor::Live { message_id } => {
            if message_id.trim().is_empty() {
                return Err(IpcError::Validation("消息身份不能为空".into()));
            }
            None
        }
    };
    let positions = human_message_positions(stored)?;
    let mut selected_turn = None;
    for (index, message) in stored.iter().enumerate() {
        let matches = if let Some(id) = history_id {
            message.id == Some(id)
        } else if let ConversationOperationAnchor::Live { message_id } = anchor {
            message
                .attachments_json
                .as_deref()
                .and_then(AttachmentsPayload::parse)
                .and_then(|payload| payload.message_id)
                .as_deref()
                == Some(message_id.as_str())
        } else {
            false
        };
        if !matches {
            continue;
        }
        let turn = positions
            .iter()
            .rposition(|position| *position <= index)
            .ok_or_else(|| IpcError::Validation("所选消息没有所属用户回合".into()))?;
        if selected_turn.is_some_and(|previous| previous != turn) {
            return Err(IpcError::Validation(
                "消息身份跨多个用户回合，不能分叉".into(),
            ));
        }
        selected_turn = Some(turn);
    }
    selected_turn.ok_or_else(|| IpcError::Validation("所选消息不属于当前会话的可操作历史".into()))
}

#[cfg(test)]
#[path = "conversations_history_tests.rs"]
mod tests;
