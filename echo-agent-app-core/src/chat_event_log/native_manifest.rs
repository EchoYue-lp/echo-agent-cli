//! 只读取原 Store 的有界来源头；不访问目标 journal，也不批准 import/publication。

use super::ChatEventLogError;
use echo_agent::agent::CancellationToken;
use echo_agent::memory::{
    ConversationStore, PersistenceCallContext, StoreHistoryField, StoreHistoryMetadataKind,
    StoreHistoryMetadataLookup, StoreHistoryMetadataNode, StoreHistoryMetadataNodesRequest,
    StoreHistoryMetadataSelector, StoreHistoryNativeManifest, StoreHistoryPage,
    StoreHistorySnapshot, StoreHistoryToolCallManifest,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

const IMPORT: &str = "/native_history_import";
const PRESENTATION: &str = "/native_presentation_import";
const IMPORT_FIELDS: &[&str] = &[
    "source_workspace_id",
    "source_conversation_id",
    "source_root_turn_id",
    "source_turn_id",
    "source_message_id",
    "execution_id",
    "message_content_sha256",
    "events",
];
const PRESENTATION_FIELDS: &[&str] = &[
    "source/workspace_id",
    "source/conversation_id",
    "source/root_turn_id",
    "source/turn_id",
    "source/execution_id",
    "journal_identity",
    "through_sequence",
    "first_observed_sequence",
    "prefix_complete",
    "records",
];

/// 调用方持有原 workspace request lease；本类型本身不保留 lease 或 journal pin。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeHistoryManifestScope {
    pub workspace_id: String,
    pub workspace_generation: String,
    pub store_snapshot: StoreHistorySnapshot,
}

/// Missing 仅指已验证差异根；Null 保留显式空值，逻辑引用不折成 local。
/// Present 也只是原头部，字段仍可能 Deferred；不表示原 import 已通过校验。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NativeProvenanceField<T> {
    Missing,
    Null {
        node: StoreHistoryMetadataNode,
    },
    Unloaded {
        node: StoreHistoryMetadataNode,
    },
    Present {
        node: StoreHistoryMetadataNode,
        header: T,
    },
}

/// 原 serde Message SHA 字符串保持原值，绝不替换成 Store canonical digest。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeHistoryImportHeader {
    pub source_workspace_id: StoreHistoryField<String>,
    pub source_conversation_id: StoreHistoryField<String>,
    pub source_root_turn_id: StoreHistoryField<String>,
    pub source_turn_id: StoreHistoryField<String>,
    pub source_message_id: StoreHistoryField<String>,
    pub execution_id: StoreHistoryField<String>,
    pub message_content_sha256: StoreHistoryField<String>,
    /// 目标本地已保全的原数组节点；详情按此引用分页，不去目标 journal 补源。
    pub events: StoreHistoryMetadataNode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativePresentationImportHeader {
    pub workspace_id: StoreHistoryField<String>,
    pub conversation_id: StoreHistoryField<String>,
    pub root_turn_id: StoreHistoryField<String>,
    pub turn_id: StoreHistoryField<String>,
    pub execution_id: StoreHistoryField<String>,
    pub journal_identity: StoreHistoryField<String>,
    pub through_sequence: StoreHistoryField<String>,
    pub first_observed_sequence: StoreHistoryField<String>,
    pub prefix_complete: StoreHistoryField<bool>,
    pub records: StoreHistoryMetadataNode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeHistoryManifestSelector {
    pub message_id: String,
    pub canonical_ordinal: String,
    pub manifest: StoreHistoryNativeManifest,
    pub execution_coordinates:
        StoreHistoryField<echo_agent::memory::StoreHistoryExecutionCoordinates>,
    pub provider_response_coordinates:
        StoreHistoryField<echo_agent::memory::StoreHistoryProviderResponseCoordinates>,
    pub tool_calls: Option<StoreHistoryToolCallManifest>,
    pub import: NativeProvenanceField<NativeHistoryImportHeader>,
    pub presentation_import: NativeProvenanceField<NativePresentationImportHeader>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeHistoryManifestSelection {
    pub scope: NativeHistoryManifestScope,
    /// 仅包含本页 typed-native 行，保持这些行的原顺序和稳定身份。
    pub selectors: Vec<NativeHistoryManifestSelector>,
}

#[derive(Debug, Clone)]
pub struct NativeApprovedPartRequest {
    pub message_id: String,
    pub after: Option<String>,
    pub limit: usize,
    pub byte_budget: usize,
}

/// 原 part 页与按同一顺序对应的查询键；键不授予 publication 资格。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeApprovedPartPage {
    pub page: echo_agent::memory::StoreHistoryPartPage,
    pub publication_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeApprovedPartSelection {
    pub scope: NativeHistoryManifestScope,
    /// 保留 import 未读/原载体，后继不能按目标 conversation 构造源 journal。
    pub selector: NativeHistoryManifestSelector,
    /// None 是原 approved 缺省；Some(empty page) 是原显式空集合。
    pub approved: Option<NativeApprovedPartPage>,
}

type Lookups = BTreeMap<(String, String), StoreHistoryMetadataLookup>;

fn invalid(message: impl Into<String>) -> ChatEventLogError {
    ChatEventLogError::InvalidEvent(message.into())
}

pub(super) fn same_snapshot(left: &StoreHistorySnapshot, right: &StoreHistorySnapshot) -> bool {
    left.snapshot_id == right.snapshot_id
        && left.database_id == right.database_id
        && left.conversation_id == right.conversation_id
        && left.conversation_epoch == right.conversation_epoch
        && left.transcript_generation == right.transcript_generation
        && left.frozen_head == right.frozen_head
        && left.frozen_message_count == right.frozen_message_count
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), ChatEventLogError> {
    if cancel.is_cancelled() {
        Err(ChatEventLogError::NativeHistoryReadCancelled)
    } else {
        Ok(())
    }
}

fn store_error(error: impl std::fmt::Display) -> ChatEventLogError {
    ChatEventLogError::Serialization(error.to_string())
}

fn within_budget<T: Serialize>(value: &T, budget: usize) -> Result<(), ChatEventLogError> {
    if serde_json::to_vec(value).map_err(store_error)?.len() > budget {
        return Err(invalid("native manifest selection exceeds its byte budget"));
    }
    Ok(())
}

fn block_lookup_key(
    digest: &echo_agent::memory::CanonicalBlockPublicationDigest,
) -> Result<String, ChatEventLogError> {
    if digest.encoding != "assistant-block-canonical-v1"
        || digest.algorithm != "sha256"
        || digest.hex.chars().count() != 64
        || !digest
            .hex
            .chars()
            .all(|ch| matches!(ch, '0'..='9' | 'a'..='f'))
    {
        return Err(invalid(
            "unsupported canonical block publication lookup digest",
        ));
    }
    // 与原 native_publication_key("block", original_block) 的键编码相同；
    // 不读正文重算，更不把 Store record_digest 转成此种摘要。
    Ok(format!("block-sha256_{}", digest.hex))
}

/// 从原 approved view 读取有界 part，不读取 body 或 journal、不回退 raw。
/// selector/provenance 随结果保留，完整 import/publication 校验继续归原 verifier。
pub async fn read_native_history_approved_part_selectors(
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    selection: &NativeHistoryManifestSelection,
    request: NativeApprovedPartRequest,
    cancel: &CancellationToken,
) -> Result<NativeApprovedPartSelection, ChatEventLogError> {
    if !(1..=50).contains(&request.limit)
        || !(1024..=8 * 1024 * 1024).contains(&request.byte_budget)
    {
        return Err(invalid("invalid approved part page budget"));
    }
    let mut matches = selection
        .selectors
        .iter()
        .filter(|item| item.message_id == request.message_id);
    let selector = matches
        .next()
        .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
    if matches.next().is_some() {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let snapshot = &selection.scope.store_snapshot;
    check_cancel(cancel)?;
    let verified = store
        .validate_history_snapshot(context, &snapshot.conversation_id, &snapshot.snapshot_id)
        .await
        .map_err(store_error)?;
    if !same_snapshot(snapshot, &verified) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    check_cancel(cancel)?;
    let approved = if let Some(view) = selector.manifest.approved.as_ref() {
        let first_page = request.after.is_none();
        let page = store
            .get_history_part_page(
                context,
                echo_agent::memory::StoreHistoryPartPageRequest {
                    conversation_id: snapshot.conversation_id.clone(),
                    snapshot: snapshot.snapshot_id.clone(),
                    view_reference: view.reference.clone(),
                    after: request.after,
                    limit: request.limit,
                    byte_budget: request.byte_budget,
                },
            )
            .await
            .map_err(store_error)?;
        if !same_snapshot(snapshot, &page.snapshot)
            || page.message_id != selector.message_id
            || page.version_id != selector.manifest.version_id
            || page.message_digest != selector.manifest.message_digest
            || page.view_kind != "approved"
            || page.view_reference != view.reference
            || page.block_count != view.block_count.to_string()
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let mut previous: Option<u64> = None;
        for part in &page.items {
            let position = part.position.parse::<u64>().map_err(store_error)?;
            if position.to_string() != part.position
                || position >= view.block_count
                || previous.is_some_and(|last| last.checked_add(1) != Some(position))
                || (previous.is_none() && first_page && position != 0)
            {
                return Err(invalid(
                    "approved part response lost its original contiguous positions",
                ));
            }
            previous = Some(position);
        }
        if page.items.len() > request.limit
            || page.has_more != page.next_after.is_some()
            || (page.items.is_empty() && view.block_count != 0)
            || (!page.has_more
                && previous.is_some_and(|last| last.checked_add(1) != Some(view.block_count)))
        {
            return Err(invalid(
                "approved part response does not close its original page range",
            ));
        }
        let publication_keys = page
            .items
            .iter()
            .map(|part| block_lookup_key(&part.publication_digest))
            .collect::<Result<Vec<_>, _>>()?;
        Some(NativeApprovedPartPage {
            page,
            publication_keys,
        })
    } else {
        if request.after.is_some() {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        None
    };
    check_cancel(cancel)?;
    let verified = store
        .validate_history_snapshot(context, &snapshot.conversation_id, &snapshot.snapshot_id)
        .await
        .map_err(store_error)?;
    if !same_snapshot(snapshot, &verified) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    check_cancel(cancel)?;
    let result = NativeApprovedPartSelection {
        scope: selection.scope.clone(),
        selector: selector.clone(),
        approved,
    };
    within_budget(&result, request.byte_budget)?;
    Ok(result)
}

fn node<'a>(
    lookups: &'a Lookups,
    id: &str,
    path: &str,
) -> Result<Option<&'a StoreHistoryMetadataNode>, ChatEventLogError> {
    lookups
        .get(&(id.to_owned(), path.to_owned()))
        .map(|lookup| lookup.node.as_ref())
        .ok_or_else(|| invalid("metadata response omitted an original selector"))
}

fn required_node<'a>(
    lookups: &'a Lookups,
    id: &str,
    path: &str,
) -> Result<&'a StoreHistoryMetadataNode, ChatEventLogError> {
    node(lookups, id, path)?
        .ok_or_else(|| invalid(format!("import carrier is missing required field {path}")))
}

fn scalar<T>(
    lookups: &Lookups,
    id: &str,
    path: &str,
    decode: impl FnOnce(&serde_json::Value) -> Option<T>,
) -> Result<StoreHistoryField<T>, ChatEventLogError> {
    let original = required_node(lookups, id, path)?;
    match original.value.as_ref() {
        Some(StoreHistoryField::Loaded { value, reference }) => Ok(StoreHistoryField::Loaded {
            value: decode(value)
                .ok_or_else(|| invalid(format!("invalid import header scalar {path}")))?,
            reference: reference.clone(),
        }),
        Some(StoreHistoryField::Deferred { reference }) => Ok(StoreHistoryField::Deferred {
            reference: reference.clone(),
        }),
        _ => Err(invalid(format!(
            "import header field {path} is not a readable scalar"
        ))),
    }
}

fn string(
    lookups: &Lookups,
    id: &str,
    path: &str,
) -> Result<StoreHistoryField<String>, ChatEventLogError> {
    scalar(lookups, id, path, |value| value.as_str().map(str::to_owned))
}

fn sequence(
    lookups: &Lookups,
    id: &str,
    path: &str,
) -> Result<StoreHistoryField<String>, ChatEventLogError> {
    scalar(lookups, id, path, |value| {
        value.as_u64().map(|n| n.to_string())
    })
}

fn array(
    lookups: &Lookups,
    id: &str,
    path: &str,
) -> Result<StoreHistoryMetadataNode, ChatEventLogError> {
    let original = required_node(lookups, id, path)?;
    if original.kind != StoreHistoryMetadataKind::Array {
        return Err(invalid(format!(
            "import field {path} is not an indexed original array"
        )));
    }
    let count = original
        .child_count
        .as_deref()
        .ok_or_else(|| invalid("import array count missing"))?;
    if count.parse::<u64>().map_err(store_error)?.to_string() != count {
        return Err(invalid("import array count is not canonical"));
    }
    Ok(original.clone())
}

fn provenance<T>(
    lookups: &Lookups,
    id: &str,
    path: &str,
    read_header: impl FnOnce() -> Result<T, ChatEventLogError>,
) -> Result<NativeProvenanceField<T>, ChatEventLogError> {
    let Some(original) = node(lookups, id, path)? else {
        return Ok(NativeProvenanceField::Missing);
    };
    match original.kind {
        StoreHistoryMetadataKind::Native | StoreHistoryMetadataKind::Projection => {
            Ok(NativeProvenanceField::Unloaded {
                node: original.clone(),
            })
        }
        StoreHistoryMetadataKind::Object => Ok(NativeProvenanceField::Present {
            node: original.clone(),
            header: read_header()?,
        }),
        StoreHistoryMetadataKind::Json if matches!(original.value.as_ref(), Some(StoreHistoryField::Loaded { value, .. }) if value.is_null()) => {
            Ok(NativeProvenanceField::Null {
                node: original.clone(),
            })
        }
        _ => Err(invalid(format!(
            "invalid original provenance carrier at {path}"
        ))),
    }
}

async fn read_nodes(
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    snapshot: &StoreHistorySnapshot,
    requests: Vec<StoreHistoryMetadataSelector>,
    budget: usize,
    cancel: &CancellationToken,
) -> Result<Lookups, ChatEventLogError> {
    let mut result = BTreeMap::new();
    for batch in requests.chunks(100) {
        check_cancel(cancel)?;
        let response = store
            .get_history_metadata_nodes(
                context,
                StoreHistoryMetadataNodesRequest {
                    conversation_id: snapshot.conversation_id.clone(),
                    snapshot: snapshot.snapshot_id.clone(),
                    selectors: batch.to_vec(),
                    byte_budget: budget,
                },
            )
            .await
            .map_err(store_error)?;
        check_cancel(cancel)?;
        if !same_snapshot(&response.snapshot, snapshot) || response.items.len() != batch.len() {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        for (expected, actual) in batch.iter().zip(response.items) {
            if actual.message_id != expected.message_id
                || actual.path != expected.path
                || actual
                    .node
                    .as_ref()
                    .is_some_and(|node| node.path != expected.path)
                || actual.envelope_id.is_empty()
            {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            if result
                .insert((actual.message_id.clone(), actual.path.clone()), actual)
                .is_some()
            {
                return Err(invalid("duplicate native metadata selector"));
            }
        }
    }
    Ok(result)
}

/// 只产生原 Store 来源选择输入；不读取整条 Message/events/body，不使用 journal。
/// 调用方仍负责 workspace generation lease；本函数复用 Store 验证原 snapshot。
pub async fn read_native_history_manifest_selectors(
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    scope: &NativeHistoryManifestScope,
    page: &StoreHistoryPage,
    byte_budget: usize,
    cancel: &CancellationToken,
) -> Result<NativeHistoryManifestSelection, ChatEventLogError> {
    if scope.workspace_id.trim().is_empty()
        || scope.workspace_generation.trim().is_empty()
        || !(1024..=8 * 1024 * 1024).contains(&byte_budget)
        || page.messages.len() > 50
    {
        return Err(invalid("invalid native manifest scope or page budget"));
    }
    let snapshot = &scope.store_snapshot;
    if !same_snapshot(snapshot, &page.snapshot) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    check_cancel(cancel)?;
    let verified = store
        .validate_history_snapshot(context, &snapshot.conversation_id, &snapshot.snapshot_id)
        .await
        .map_err(store_error)?;
    if !same_snapshot(snapshot, &verified) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let mut ids = HashSet::new();
    let mut native = Vec::new();
    let mut requests = Vec::new();
    for message in &page.messages {
        let id = message
            .id
            .filter(|id| *id > 0)
            .ok_or_else(|| invalid("native page row has no stable message id"))?
            .to_string();
        if message.conversation_id != snapshot.conversation_id || !ids.insert(id.clone()) {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let info = page
            .message_info
            .get(&id)
            .ok_or_else(|| invalid("native page row metadata is missing"))?;
        if !info.native {
            continue;
        }
        let manifest = info
            .native_manifest
            .as_ref()
            .ok_or_else(|| invalid("native message manifest is missing"))?;
        if info.metadata_extensions.is_none() {
            return Err(invalid("native metadata difference index is unavailable"));
        }
        for path in ["", IMPORT, PRESENTATION] {
            requests.push(StoreHistoryMetadataSelector {
                message_id: id.clone(),
                path: path.into(),
            });
        }
        native.push((id, info, manifest));
    }
    let mut lookups = read_nodes(store, context, snapshot, requests, byte_budget, cancel).await?;
    let mut headers = Vec::new();
    for (id, info, manifest) in &native {
        let root = lookups
            .get(&(id.clone(), String::new()))
            .ok_or_else(|| invalid("metadata root omitted"))?;
        let root_node = root
            .node
            .as_ref()
            .ok_or_else(|| invalid("native metadata root missing"))?;
        let expected = info
            .metadata_extensions
            .as_ref()
            .ok_or_else(|| invalid("metadata index missing"))?;
        if root.version_id != manifest.version_id
            || root_node.reference != expected.reference
            || root_node.kind != StoreHistoryMetadataKind::Object
            || root_node.child_count.as_deref() != Some(expected.child_count.as_str())
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        for (base, fields) in [(IMPORT, IMPORT_FIELDS), (PRESENTATION, PRESENTATION_FIELDS)] {
            if node(&lookups, id, base)?
                .is_some_and(|node| node.kind == StoreHistoryMetadataKind::Object)
            {
                for field in fields {
                    headers.push(StoreHistoryMetadataSelector {
                        message_id: id.clone(),
                        path: format!("{base}/{field}"),
                    });
                }
            }
        }
    }
    let header_nodes = read_nodes(store, context, snapshot, headers, byte_budget, cancel).await?;
    lookups.extend(header_nodes);
    let mut selection = NativeHistoryManifestSelection {
        scope: scope.clone(),
        selectors: Vec::new(),
    };
    for (id, info, manifest) in native {
        let root = lookups
            .get(&(id.clone(), String::new()))
            .ok_or_else(|| invalid("metadata root missing"))?;
        if lookups
            .values()
            .filter(|value| value.message_id == id)
            .any(|value| {
                value.version_id != root.version_id || value.envelope_id != root.envelope_id
            })
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let import = provenance(&lookups, &id, IMPORT, || {
            Ok(NativeHistoryImportHeader {
                source_workspace_id: string(
                    &lookups,
                    &id,
                    &format!("{IMPORT}/source_workspace_id"),
                )?,
                source_conversation_id: string(
                    &lookups,
                    &id,
                    &format!("{IMPORT}/source_conversation_id"),
                )?,
                source_root_turn_id: string(
                    &lookups,
                    &id,
                    &format!("{IMPORT}/source_root_turn_id"),
                )?,
                source_turn_id: string(&lookups, &id, &format!("{IMPORT}/source_turn_id"))?,
                source_message_id: string(&lookups, &id, &format!("{IMPORT}/source_message_id"))?,
                execution_id: string(&lookups, &id, &format!("{IMPORT}/execution_id"))?,
                message_content_sha256: string(
                    &lookups,
                    &id,
                    &format!("{IMPORT}/message_content_sha256"),
                )?,
                events: array(&lookups, &id, &format!("{IMPORT}/events"))?,
            })
        })?;
        let presentation_import = provenance(&lookups, &id, PRESENTATION, || {
            Ok(NativePresentationImportHeader {
                workspace_id: string(
                    &lookups,
                    &id,
                    &format!("{PRESENTATION}/source/workspace_id"),
                )?,
                conversation_id: string(
                    &lookups,
                    &id,
                    &format!("{PRESENTATION}/source/conversation_id"),
                )?,
                root_turn_id: string(
                    &lookups,
                    &id,
                    &format!("{PRESENTATION}/source/root_turn_id"),
                )?,
                turn_id: string(&lookups, &id, &format!("{PRESENTATION}/source/turn_id"))?,
                execution_id: string(
                    &lookups,
                    &id,
                    &format!("{PRESENTATION}/source/execution_id"),
                )?,
                journal_identity: string(
                    &lookups,
                    &id,
                    &format!("{PRESENTATION}/journal_identity"),
                )?,
                through_sequence: sequence(
                    &lookups,
                    &id,
                    &format!("{PRESENTATION}/through_sequence"),
                )?,
                first_observed_sequence: sequence(
                    &lookups,
                    &id,
                    &format!("{PRESENTATION}/first_observed_sequence"),
                )?,
                prefix_complete: scalar(
                    &lookups,
                    &id,
                    &format!("{PRESENTATION}/prefix_complete"),
                    serde_json::Value::as_bool,
                )?,
                records: array(&lookups, &id, &format!("{PRESENTATION}/records"))?,
            })
        })?;
        selection.selectors.push(NativeHistoryManifestSelector {
            message_id: id,
            canonical_ordinal: info.canonical_ordinal.to_string(),
            manifest: manifest.clone(),
            execution_coordinates: info.execution_coordinates.clone(),
            provider_response_coordinates: info.provider_response_coordinates.clone(),
            tool_calls: info.tool_calls.clone(),
            import,
            presentation_import,
        });
        within_budget(&selection, byte_budget)?;
    }
    check_cancel(cancel)?;
    let verified = store
        .validate_history_snapshot(context, &snapshot.conversation_id, &snapshot.snapshot_id)
        .await
        .map_err(store_error)?;
    if !same_snapshot(snapshot, &verified) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    check_cancel(cancel)?;
    within_budget(&selection, byte_budget)?;
    Ok(selection)
}

#[cfg(test)]
#[path = "native_manifest_tests.rs"]
mod tests;
