//! 原metadata投影外差异的薄读取入口；缺失与读取完成均不决定来源或呈现批准。
use super::{
    IpcError, ScopedSnapshot, decode_token, encode_token, ensure_response_budget, native,
    page_limit, read_context,
};
use echo_agent::memory::{StoreHistoryMetadataKind as Kind, StoreHistoryMetadataNode as Node};
use serde_json::Value;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetadataSelector {
    pub history_message_id: String,
    pub path: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum MetadataRefKind {
    MetadataView,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MetadataViewRef {
    kind: MetadataRefKind,
    snapshot_id: String,
    history_message_id: String,
    version_id: String,
    path: String,
    reference: String,
}

fn view_reference(
    snapshot: &str,
    message: &str,
    version: &str,
    path: &str,
    reference: &str,
) -> Result<String, IpcError> {
    encode_token(&MetadataViewRef {
        kind: MetadataRefKind::MetadataView,
        snapshot_id: snapshot.into(),
        history_message_id: message.into(),
        version_id: version.into(),
        path: path.into(),
        reference: reference.into(),
    })
}

pub(super) fn root_reference(
    snapshot: &str,
    message: &str,
    version: &str,
    root: &echo_agent::memory::StoreHistoryMetadataRoot,
) -> Result<Value, IpcError> {
    native::decimal(&root.child_count)?;
    Ok(
        serde_json::json!({"reference":{"kind":"metadata_view","view_ref":view_reference(snapshot,message,version,"",&root.reference)?},"child_count":root.child_count,"path":"","scope":"metadata_extensions"}),
    )
}

fn owner(reference: &str, snapshot: &str) -> Result<MetadataViewRef, IpcError> {
    let owner: MetadataViewRef = decode_token(reference)?;
    if owner.snapshot_id != snapshot
        || native::decimal(&owner.history_message_id)? == 0
        || owner.version_id.is_empty()
        || owner.reference.is_empty()
    {
        return Err(IpcError::Validation(
            "metadata视图不属于原快照或消息".into(),
        ));
    }
    Ok(owner)
}

pub(super) fn node(
    snapshot: &str,
    message: &str,
    version: &str,
    node: &Node,
) -> Result<Value, IpcError> {
    native::decimal(&node.position)?;
    if let Some(count) = &node.child_count {
        native::decimal(count)?;
    }
    let container = matches!(node.kind, Kind::Object | Kind::Array);
    let scalar = matches!(node.kind, Kind::Json | Kind::Text);
    let logical = matches!(node.kind, Kind::Native | Kind::Projection);
    if container != node.child_count.is_some()
        || scalar != node.value.is_some()
        || logical != node.logical_pointer.is_some()
    {
        return Err(IpcError::Validation(
            "metadata节点类型与原值presence不一致".into(),
        ));
    }
    let value = node
        .value
        .as_ref()
        .map(|value| {
            native::field(
                snapshot,
                if node.kind == Kind::Text {
                    "metadata_text"
                } else {
                    "metadata_json"
                },
                value,
            )
        })
        .transpose()?;
    Ok(
        serde_json::json!({"kind":node.kind,"path":node.path,"position":node.position,"name":node.name,"child_count":node.child_count,"value":value,
        "logical_pointer":node.logical_pointer,"reference":{"kind":"metadata_view","view_ref":view_reference(snapshot,message,version,&node.path,&node.reference)?}}),
    )
}

fn lookup_items(
    snapshot: &str,
    selectors: &[MetadataSelector],
    items: &[echo_agent::memory::StoreHistoryMetadataLookup],
) -> Result<Vec<Value>, IpcError> {
    if items.len() != selectors.len() {
        return Err(IpcError::Validation(
            "metadata批查没有返回全部原选择器".into(),
        ));
    }
    items.iter().zip(selectors).map(|(item,selector)|{
        if item.message_id!=selector.history_message_id || item.path!=selector.path || item.version_id.is_empty() || item.envelope_id.is_empty() || item.node.as_ref().is_some_and(|node|node.path!=item.path) {
            return Err(IpcError::Validation("metadata批查返回了不同原消息或路径".into()));
        }
        // None由Store证明仅此差异路径缺失；不映射为完整Message的Absent或默认local。
        Ok(serde_json::json!({"history_message_id":item.message_id,"version_id":item.version_id,"envelope_id":item.envelope_id,"path":item.path,"node":item.node.as_ref().map(|value|node(snapshot,&item.message_id,&item.version_id,value)).transpose()?,"missing_scope":"metadata_extensions"}))
    }).collect()
}

pub(in crate::tauri::commands::conversations) struct NodesRequest<'a> {
    pub conversation_id: &'a str,
    pub snapshot_id: &'a str,
    pub selectors: Vec<MetadataSelector>,
}

pub(in crate::tauri::commands::conversations) async fn read_nodes(
    state: &echo_agent_app_core::api::AppState,
    workspace: &str,
    generation: &str,
    request: NodesRequest<'_>,
) -> Result<Value, IpcError> {
    let NodesRequest {
        conversation_id: conversation,
        snapshot_id,
        selectors,
    } = request;
    let snapshot: ScopedSnapshot = decode_token(snapshot_id)?;
    snapshot.validate_scope(workspace, generation, conversation)?;
    if selectors.len() > 100 {
        return Err(IpcError::Validation("metadata批查最多100条路径".into()));
    }
    ensure_response_budget(&selectors)?;
    let control = state
        .workspace_access()
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let store = control
        .runtime()
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".into()))?;
    let context = read_context()?;
    let cancel = &state.tasks.cancel_token;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("metadata读取已取消".into()));
    }
    let result = store
        .get_history_metadata_nodes(
            context,
            echo_agent::memory::StoreHistoryMetadataNodesRequest {
                conversation_id: conversation.into(),
                snapshot: snapshot.store_snapshot.clone(),
                selectors: selectors
                    .iter()
                    .map(
                        |selector| echo_agent::memory::StoreHistoryMetadataSelector {
                            message_id: selector.history_message_id.clone(),
                            path: selector.path.clone(),
                        },
                    )
                    .collect(),
                byte_budget: super::RESPONSE_BYTE_BUDGET / 2,
            },
        )
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if result.snapshot.snapshot_id != snapshot.store_snapshot
        || result.snapshot.conversation_id != conversation
    {
        return Err(IpcError::Validation("metadata批查快照身份发生变化".into()));
    }
    let items = lookup_items(snapshot_id, &selectors, &result.items)?;
    store
        .validate_history_snapshot(context, conversation, &snapshot.store_snapshot)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    state
        .workspace_access()
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("metadata读取已取消".into()));
    }
    let response = serde_json::json!({"workspace_id":workspace,"workspace_generation":generation,"conversation_id":conversation,"snapshot_id":snapshot_id,"scope":"metadata_extensions","items":items,"presentation_complete":false,"provenance_pending":true});
    ensure_response_budget(&response)?;
    Ok(response)
}

pub(in crate::tauri::commands::conversations) struct PageRequest<'a> {
    pub conversation_id: &'a str,
    pub snapshot_id: &'a str,
    pub view_ref: &'a str,
    pub after: Option<String>,
    pub limit: Option<usize>,
}

pub(in crate::tauri::commands::conversations) async fn read_page(
    state: &echo_agent_app_core::api::AppState,
    workspace: &str,
    generation: &str,
    request: PageRequest<'_>,
) -> Result<Value, IpcError> {
    let PageRequest {
        conversation_id: conversation,
        snapshot_id,
        view_ref,
        after,
        limit,
    } = request;
    let snapshot: ScopedSnapshot = decode_token(snapshot_id)?;
    snapshot.validate_scope(workspace, generation, conversation)?;
    let owner = owner(view_ref, snapshot_id)?;
    let take = page_limit(limit)?;
    if after.as_ref().is_some_and(|value| value.is_empty()) {
        return Err(IpcError::Validation("metadata游标不能为空".into()));
    }
    let control = state
        .workspace_access()
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let store = control
        .runtime()
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".into()))?;
    let context = read_context()?;
    let cancel = &state.tasks.cancel_token;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("metadata读取已取消".into()));
    }
    let page = store
        .get_history_metadata_page(
            context,
            echo_agent::memory::StoreHistoryMetadataPageRequest {
                conversation_id: conversation.into(),
                snapshot: snapshot.store_snapshot.clone(),
                reference: owner.reference.clone(),
                after: after.clone(),
                limit: take,
                byte_budget: super::RESPONSE_BYTE_BUDGET / 2,
            },
        )
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if page.snapshot.snapshot_id != snapshot.store_snapshot
        || page.snapshot.conversation_id != conversation
        || page.message_id != owner.history_message_id
        || page.version_id != owner.version_id
        || page.reference != owner.reference
        || page.node.reference != owner.reference
        || page.node.path != owner.path
        || page.items.len() > take
    {
        return Err(IpcError::Validation(
            "metadata子页返回了不同原消息、版本或父节点".into(),
        ));
    }
    native::validate_progress(
        &page
            .items
            .iter()
            .map(|item| item.position.clone())
            .collect::<Vec<_>>(),
        page.has_more,
        page.next_after.as_deref(),
        after.as_deref(),
    )?;
    let parent = node(snapshot_id, &page.message_id, &page.version_id, &page.node)?;
    let items = page
        .items
        .iter()
        .map(|item| node(snapshot_id, &page.message_id, &page.version_id, item))
        .collect::<Result<Vec<_>, _>>()?;
    // logical_pointer只原样传递，绝不在此自动转发到native/projection或推定local。
    store
        .validate_history_snapshot(context, conversation, &snapshot.store_snapshot)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    state
        .workspace_access()
        .workspace_control_for_generation(workspace, generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("metadata读取已取消".into()));
    }
    let response = serde_json::json!({"workspace_id":workspace,"workspace_generation":generation,"conversation_id":conversation,"snapshot_id":snapshot_id,"history_message_id":page.message_id,"version_id":page.version_id,"view_ref":view_ref,"scope":"metadata_extensions","node":parent,"items":items,"has_more":page.has_more,"next_after":page.next_after,"presentation_complete":false,"provenance_pending":true});
    ensure_response_budget(&response)?;
    Ok(response)
}

#[cfg(test)]
#[path = "conversations_history_metadata_tests.rs"]
mod tests;
