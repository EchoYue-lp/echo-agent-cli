//! Native读取适配：原Store拥有有界来源与引用，原Chat投影拥有展示批准。
use super::{
    IpcError, ScopedSnapshot, content_reference, decode_token, encode_token,
    ensure_response_budget, page_limit, read_context,
};
use echo_agent::memory::{StoreHistoryField, StoreHistoryMessageInfo, StoreHistoryNativeView};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ViewRef {
    NativeView {
        snapshot_id: String,
        history_message_id: String,
        version_id: String,
        message_digest: String,
        view_kind: String,
        reference: String,
    },
    ToolCallView {
        snapshot_id: String,
        history_message_id: String,
        version_id: String,
        message_digest: String,
        reference: String,
    },
}

pub(super) fn decimal(value: &str) -> Result<u64, IpcError> {
    let parsed = value
        .parse::<u64>()
        .map_err(|_| IpcError::Validation("历史精确整数无效或越界".into()))?;
    if parsed.to_string() != value {
        return Err(IpcError::Validation(
            "历史精确整数不是规范十进制字符串".into(),
        ));
    }
    Ok(parsed)
}

pub(super) fn content_format(field: &str) -> Result<&'static str, IpcError> {
    if let Some(position) = field.strip_prefix("tool_arguments:") {
        decimal(position)?;
        return Ok("utf8");
    }
    match field {
        "content" | "part_delta" | "metadata_text" => Ok("utf8"),
        "attachments_json"
        | "tool_calls_json"
        | "tool_result_json"
        | "part_reasoning"
        | "provider_source"
        | "execution_status"
        | "provider_response"
        | "execution_coordinates"
        | "provider_response_coordinates"
        | "part_source_coordinates"
        | "tool_source_coordinates"
        | "metadata_json" => Ok("json"),
        _ => Err(IpcError::Validation("不支持的历史物理引用用途".into())),
    }
}

// Native读取信息中的整数统一转十进制String，原始物理JSON字节通过引用原样读取。
// 不作用于用户正文、模型参数或opaque字符串，不把数值转换为浮点。
fn native_integers(value: &mut Value) {
    match value {
        Value::Number(number) => {
            let literal = number.to_string();
            let digits = literal.strip_prefix('-').unwrap_or(&literal);
            if !digits.is_empty() && digits.chars().all(|character| character.is_ascii_digit()) {
                *value = Value::String(literal);
            }
        }
        Value::Object(object) => object.values_mut().for_each(native_integers),
        Value::Array(array) => array.iter_mut().for_each(native_integers),
        _ => {}
    }
}

pub(super) fn message_integer_coordinates(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                if matches!(key.as_str(), "spec" | "args" | "arguments" | "agent_input") {
                    continue;
                }
                if matches!(
                    key.as_str(),
                    "sequence"
                        | "through_sequence"
                        | "first_observed_sequence"
                        | "publication_event_sequence"
                        | "settled_event_sequence"
                        | "turn_status_sequence"
                        | "output_index"
                        | "content_index"
                ) && value.is_number()
                {
                    if let Some(number) = value.as_number() {
                        *value = Value::String(number.to_string());
                    }
                } else {
                    message_integer_coordinates(value);
                }
            }
        }
        Value::Array(array) => array.iter_mut().for_each(message_integer_coordinates),
        _ => {}
    }
}

pub(super) fn field<T: Serialize>(
    snapshot: &str,
    purpose: &str,
    input: &StoreHistoryField<T>,
) -> Result<Value, IpcError> {
    match input {
        StoreHistoryField::Absent => Ok(serde_json::json!({"state":"absent"})),
        StoreHistoryField::Loaded { value, reference } => {
            let mut value = serde_json::to_value(value)
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            native_integers(&mut value);
            Ok(
                serde_json::json!({"state":"loaded","value":value,"reference":content_reference(snapshot,purpose,reference)?}),
            )
        }
        StoreHistoryField::Deferred { reference } => Ok(
            serde_json::json!({"state":"deferred","reference":content_reference(snapshot,purpose,reference)?}),
        ),
    }
}

fn native_view(
    snapshot: &str,
    message_id: &str,
    version: &str,
    digest: &str,
    kind: &str,
    input: &StoreHistoryNativeView,
) -> Result<Value, IpcError> {
    let view_ref = encode_token(&ViewRef::NativeView {
        snapshot_id: snapshot.into(),
        history_message_id: message_id.into(),
        version_id: version.into(),
        message_digest: digest.into(),
        view_kind: kind.into(),
        reference: input.reference.clone(),
    })?;
    let sources=input.sources.iter().map(|source|{
        decimal(&source.first_sequence)?;decimal(&source.last_sequence)?;
        Ok(serde_json::json!({"source_id":source.source_id,"request_id":source.request_id,"block_id":source.block_id,"provider":source.provider,"phase":source.phase,"first_sequence":source.first_sequence,"last_sequence":source.last_sequence,"has_complete":source.has_complete,
            "provider_source":field(snapshot,"provider_source",&source.provider_source)?,"provider_coordinates":field(snapshot,"part_source_coordinates",&source.provider_coordinates)?}))
    }).collect::<Result<Vec<_>,IpcError>>()?;
    Ok(
        serde_json::json!({"kind":"native_view","view_ref":view_ref,"view_kind":kind,"block_count":input.block_count.to_string(),"sources":sources,"sources_complete":input.sources_complete}),
    )
}

pub(super) fn message_info(
    snapshot: &str,
    message_id: &str,
    info: &StoreHistoryMessageInfo,
) -> Result<Value, IpcError> {
    let metadata_extensions = info
        .metadata_extensions
        .as_ref()
        .map(|root| {
            let manifest = info
                .native_manifest
                .as_ref()
                .ok_or_else(|| IpcError::Internal("差异metadata根缺少原native版本".into()))?;
            super::metadata::root_reference(snapshot, message_id, &manifest.version_id, root)
        })
        .transpose()?;
    let manifest=info.native_manifest.as_ref().map(|manifest|{
        let raw=manifest.raw.as_ref().map(|view|native_view(snapshot,message_id,&manifest.version_id,&manifest.message_digest,"raw",view)).transpose()?;
        let approved=manifest.approved.as_ref().map(|view|native_view(snapshot,message_id,&manifest.version_id,&manifest.message_digest,"approved",view)).transpose()?;
        // 候选引用也只是原件，不能填入SavedMessage.content或确认最终回答。
        let candidate=manifest.candidate_content.as_ref().map(|reference|content_reference(snapshot,"content",reference)).transpose()?;
        Ok::<_,IpcError>(serde_json::json!({"version_id":manifest.version_id,"message_digest":manifest.message_digest,"candidate_content":candidate,"raw":raw,"approved":approved}))
    }).transpose()?;
    let calls=info.tool_calls.as_ref().map(|calls|{
        decimal(&calls.count)?;
        let manifest=info.native_manifest.as_ref().ok_or_else(||IpcError::Internal("typed工具调用视图缺少原版本身份".into()))?;
        let reference=encode_token(&ViewRef::ToolCallView {snapshot_id:snapshot.into(),history_message_id:message_id.into(),version_id:manifest.version_id.clone(),message_digest:manifest.message_digest.clone(),reference:calls.reference.clone()})?;
        Ok::<_,IpcError>(serde_json::json!({"kind":"tool_call_view","view_ref":reference,"count":calls.count}))
    }).transpose()?;
    Ok(serde_json::json!({
        "native":info.native,"canonical_ordinal":info.canonical_ordinal.to_string(),"metadata_complete":info.metadata_complete,
        "raw_blocks":info.raw_blocks.map(|count|count.to_string()),"approved_blocks":info.approved_blocks.map(|count|count.to_string()),"native_manifest":manifest,"tool_calls":calls,
        "execution_status":field(snapshot,"execution_status",&info.execution_status)?,"provider_response":field(snapshot,"provider_response",&info.provider_response)?,
        "execution_coordinates":field(snapshot,"execution_coordinates",&info.execution_coordinates)?,"provider_response_coordinates":field(snapshot,"provider_response_coordinates",&info.provider_response_coordinates)?,
        "metadata_extensions":metadata_extensions,
        "publication_pending":info.raw_blocks.is_some()||info.approved_blocks.is_some()||!matches!(&info.execution_status,StoreHistoryField::Absent),
        "provenance_pending":!info.metadata_complete||info.metadata_extensions.as_ref().is_some_and(|root|root.child_count!="0"),
    }))
}

struct ViewOwner {
    snapshot_id: String,
    message_id: String,
    version_id: String,
    message_digest: String,
    view_kind: Option<String>,
    reference: String,
}

fn view_owner(token: &str, expected_snapshot: &str, parts: bool) -> Result<ViewOwner, IpcError> {
    let owner = match (parts, decode_token::<ViewRef>(token)?) {
        (
            true,
            ViewRef::NativeView {
                snapshot_id,
                history_message_id,
                version_id,
                message_digest,
                view_kind,
                reference,
            },
        ) if matches!(view_kind.as_str(), "raw" | "approved") => ViewOwner {
            snapshot_id,
            message_id: history_message_id,
            version_id,
            message_digest,
            view_kind: Some(view_kind),
            reference,
        },
        (
            false,
            ViewRef::ToolCallView {
                snapshot_id,
                history_message_id,
                version_id,
                message_digest,
                reference,
            },
        ) => ViewOwner {
            snapshot_id,
            message_id: history_message_id,
            version_id,
            message_digest,
            view_kind: None,
            reference,
        },
        _ => return Err(IpcError::Validation("历史视图引用用途不匹配".into())),
    };
    if owner.snapshot_id != expected_snapshot
        || decimal(&owner.message_id)? == 0
        || owner.version_id.is_empty()
        || owner.reference.is_empty()
    {
        return Err(IpcError::Validation("历史视图不属于当前快照或消息".into()));
    }
    Ok(owner)
}

fn validate_page_identity(
    owner: &ViewOwner,
    identity: (&str, &str, &str, &str, &str, Option<&str>),
) -> Result<(), IpcError> {
    let (snapshot, message, version, digest, reference, kind) = identity;
    let scoped: ScopedSnapshot = decode_token(&owner.snapshot_id)?;
    if scoped.store_snapshot != snapshot
        || owner.message_id != message
        || owner.version_id != version
        || owner.message_digest != digest
        || owner.reference != reference
        || owner.view_kind.as_deref() != kind
    {
        return Err(IpcError::Validation(
            "历史来源页返回了不一致的原身份".into(),
        ));
    }
    Ok(())
}

pub(super) fn validate_progress(
    items: &[String],
    has_more: bool,
    next: Option<&str>,
    after: Option<&str>,
) -> Result<(), IpcError> {
    if has_more != next.is_some()
        || next.is_some_and(|next| next.is_empty() || Some(next) == after)
        || (has_more && items.is_empty())
    {
        return Err(IpcError::Validation(
            "来源页游标重复、零进度或终止状态不一致".into(),
        ));
    }
    let positions = items
        .iter()
        .map(|position| decimal(position))
        .collect::<Result<Vec<_>, _>>()?;
    if !positions.windows(2).all(|pair| {
        pair.first()
            .zip(pair.get(1))
            .is_some_and(|(left, right)| left < right)
    }) {
        return Err(IpcError::Validation("来源页位置重复或顺序错误".into()));
    }
    Ok(())
}

pub(super) fn part_item(
    snapshot: &str,
    item: &echo_agent::memory::StoreHistoryPartHeader,
) -> Result<Value, IpcError> {
    decimal(&item.position)?;
    decimal(&item.sequence)?;
    Ok(
        serde_json::json!({"position":item.position,"source_id":item.source_id,"request_id":item.request_id,"block_id":item.block_id,"provider":item.provider,
        "provider_source":field(snapshot,"provider_source",&item.provider_source)?,"provider_coordinates":field(snapshot,"part_source_coordinates",&item.provider_coordinates)?,
        "phase":item.phase,"sequence":item.sequence,"complete":item.complete,"reasoning_present":item.reasoning_present,"publication_digest":item.publication_digest,
        "delta":content_reference(snapshot,"part_delta",&item.delta)?,"reasoning":item.reasoning.as_ref().map(|reference|content_reference(snapshot,"part_reasoning",reference)).transpose()?}),
    )
}

pub(super) fn call_item(
    snapshot: &str,
    item: &echo_agent::memory::StoreHistoryToolCallHeader,
) -> Result<Value, IpcError> {
    decimal(&item.position)?;
    Ok(
        serde_json::json!({"position":item.position,"call_id":item.call_id,"call_type":item.call_type,"function_name":item.function_name,
        "arguments":field(snapshot,&format!("tool_arguments:{}",item.position),&item.arguments)?,"arguments_canonical_sha256":item.arguments_canonical_sha256,
        "provider_source":field(snapshot,"provider_source",&item.provider_source)?,"provider_coordinates":field(snapshot,"tool_source_coordinates",&item.provider_coordinates)?}),
    )
}

pub(in crate::tauri::commands::conversations) struct ViewPageRequest<'a> {
    pub conversation_id: &'a str,
    pub snapshot_id: &'a str,
    pub view_ref: &'a str,
    pub after: Option<String>,
    pub limit: Option<usize>,
    pub parts: bool,
}

pub(in crate::tauri::commands::conversations) async fn load_view_page(
    state: &echo_agent_app_core::api::AppState,
    workspace: &str,
    generation: &str,
    request: ViewPageRequest<'_>,
) -> Result<Value, IpcError> {
    let ViewPageRequest {
        conversation_id: conversation,
        snapshot_id,
        view_ref,
        after,
        limit,
        parts,
    } = request;
    let take = page_limit(limit)?;
    let snapshot: ScopedSnapshot = decode_token(snapshot_id)?;
    snapshot.validate_scope(workspace, generation, conversation)?;
    let owner = view_owner(view_ref, snapshot_id, parts)?;
    if after.as_ref().is_some_and(|value| value.is_empty()) {
        return Err(IpcError::Validation("来源页游标不能为空".into()));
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
    let cancel = &state.tasks.cancel_token;
    if cancel.is_cancelled() {
        return Err(IpcError::Validation("历史来源页读取已取消".into()));
    }
    let context = read_context()?;
    // Store只读一个有界header页。这里不恢复Message，不取工具参数，不授予原Chat许可。
    let (count, items, has_more, next_after) = if parts {
        let page = store
            .get_history_part_page(
                context,
                echo_agent::memory::StoreHistoryPartPageRequest {
                    conversation_id: conversation.into(),
                    snapshot: snapshot.store_snapshot.clone(),
                    view_reference: owner.reference.clone(),
                    after: after.clone(),
                    limit: take,
                    byte_budget: super::RESPONSE_BYTE_BUDGET / 2,
                },
            )
            .await
            .map_err(|error| IpcError::Validation(error.to_string()))?;
        validate_page_identity(
            &owner,
            (
                &page.snapshot.snapshot_id,
                &page.message_id,
                &page.version_id,
                &page.message_digest,
                &page.view_reference,
                Some(&page.view_kind),
            ),
        )?;
        if page.items.len() > take {
            return Err(IpcError::Validation("来源页超过请求条数".into()));
        }
        let items = page
            .items
            .iter()
            .map(|item| part_item(snapshot_id, item))
            .collect::<Result<Vec<_>, _>>()?;
        validate_progress(
            &page
                .items
                .iter()
                .map(|item| item.position.clone())
                .collect::<Vec<_>>(),
            page.has_more,
            page.next_after.as_deref(),
            after.as_deref(),
        )?;
        (page.block_count, items, page.has_more, page.next_after)
    } else {
        let page = store
            .get_history_tool_call_page(
                context,
                echo_agent::memory::StoreHistoryToolCallPageRequest {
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
        validate_page_identity(
            &owner,
            (
                &page.snapshot.snapshot_id,
                &page.message_id,
                &page.version_id,
                &page.message_digest,
                &page.reference,
                None,
            ),
        )?;
        if page.items.len() > take {
            return Err(IpcError::Validation("来源页超过请求条数".into()));
        }
        let items = page
            .items
            .iter()
            .map(|item| call_item(snapshot_id, item))
            .collect::<Result<Vec<_>, _>>()?;
        validate_progress(
            &page
                .items
                .iter()
                .map(|item| item.position.clone())
                .collect::<Vec<_>>(),
            page.has_more,
            page.next_after.as_deref(),
            after.as_deref(),
        )?;
        (page.count, items, page.has_more, page.next_after)
    };
    decimal(&count)?;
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
        return Err(IpcError::Validation("历史来源页读取已取消".into()));
    }
    let response = serde_json::json!({"workspace_id":workspace,"workspace_generation":generation,"conversation_id":conversation,"snapshot_id":snapshot_id,"history_message_id":owner.message_id,"version_id":owner.version_id,"message_digest":owner.message_digest,"view_kind":owner.view_kind,"view_ref":view_ref,"count":count,"items":items,"has_more":has_more,"next_after":next_after,"presentation_complete":false,"publication_pending":true,"provenance_pending":true});
    ensure_response_budget(&response)?;
    Ok(response)
}

#[cfg(test)]
#[path = "conversations_history_native_tests.rs"]
mod tests;
