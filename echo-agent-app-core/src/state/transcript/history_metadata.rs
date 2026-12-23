//! Scoped JSON Pointer reads from a compact message's original metadata.
use std::collections::BTreeMap;

use echo_agent::{
    llm::types::MessageContent,
    memory::{
        StoreHistoryContentChunk, StoreHistoryContentRef, StoreHistoryContentRequest,
        StoreHistoryField, StoreHistoryMetadataKind as Kind, StoreHistoryMetadataLookup,
        StoreHistoryMetadataNode as Node, StoreHistoryMetadataNodes,
        StoreHistoryMetadataNodesRequest, StoreHistoryMetadataPage,
        StoreHistoryMetadataPageRequest, StoreHistoryMetadataRoot, StoreHistorySnapshot,
    },
};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Connection, ContentRange, HistorySnapshot, OptionalExtension, PersistenceCallContext,
    StorageResult, TranscriptStore, content_chunk, decode, digest, history_token, invalid,
    json_size, native, params, serialization_error, snapshot, sql_error,
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MetadataNodeRef {
    snapshot_digest: String,
    message_id: i64,
    message_digest: String,
    pointer: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MetadataValueRef {
    metadata_value: MetadataNodeRef,
    bytes: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MetadataCursor {
    reference_digest: String,
    position: usize,
}

pub(super) fn root(
    snapshot_digest: &str,
    message_id: i64,
    message_digest: &str,
    count: u64,
) -> StorageResult<StoreHistoryMetadataRoot> {
    Ok(StoreHistoryMetadataRoot {
        reference: history_token(&MetadataNodeRef {
            snapshot_digest: snapshot_digest.into(),
            message_id,
            message_digest: message_digest.into(),
            pointer: String::new(),
        })?,
        child_count: count.to_string(),
    })
}

fn message_id(text: &str) -> StorageResult<i64> {
    text.parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == text)
        .ok_or_else(|| invalid("invalid compact metadata message ID").into())
}

fn validate_pointer(pointer: &str) -> StorageResult<()> {
    if pointer.len() > 2048 || (!pointer.is_empty() && !pointer.starts_with('/')) {
        return Err(invalid("invalid compact metadata JSON Pointer").into());
    }
    let mut chars = pointer.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return Err(invalid("invalid compact metadata JSON Pointer escape").into());
        }
    }
    Ok(())
}

// 只解出元数据所需的原始内容，跳过 parts、raw、approved 和工具参数。
// 原载体的归属和完整字节摘要仍由 read_native_payload 校验。
#[derive(Deserialize)]
struct MetadataMessage {
    message: ContentOnly,
}

#[derive(Deserialize)]
struct ContentOnly {
    // Message 序列化时会省略 Empty，包含正文已拆到消息行的场景。
    #[serde(default)]
    content: MessageContent,
}

fn load(
    connection: &Connection,
    frozen: &HistorySnapshot,
    snapshot_digest: &str,
    id: i64,
) -> StorageResult<(MetadataNodeRef, Value)> {
    let (message_digest, count): (String, i64) = connection
        .query_row(
            "SELECT native_payload_sha256, native_metadata_count FROM echo_product_message
             WHERE conversation_id = ?1 AND epoch = ?2 AND canonical_ordinal <= ?3
               AND id = ?4 AND internal_display = 0 AND native_payload_sha256 IS NOT NULL",
            params![frozen.conversation, frozen.epoch, frozen.head, id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| invalid("compact metadata is outside its frozen source"))?;
    let (message, metadata) = native::read_native_payload::<MetadataMessage>(
        connection,
        frozen,
        id,
        &message_digest,
        None,
    )?;
    let mut values = metadata.values;
    if let MessageContent::Parts(parts) = message.message.content
        && !metadata.content_removed
        && !values.contains_key("content")
    {
        values.insert(
            "content".into(),
            serde_json::to_value(parts).map_err(serialization_error)?,
        );
    }
    if i64::try_from(values.len()) != Ok(count) {
        return Err(invalid("compact metadata count disagrees with its original payload").into());
    }
    let reference = MetadataNodeRef {
        snapshot_digest: snapshot_digest.into(),
        message_id: id,
        message_digest,
        pointer: String::new(),
    };
    Ok((reference, Value::Object(values)))
}

pub(super) fn activity_bundle_holder(
    connection: &Connection,
    frozen: &HistorySnapshot,
    snapshot_digest: &str,
    bundle_digest: &str,
) -> StorageResult<Option<String>> {
    if bundle_digest.len() != 64 {
        return Err(invalid("invalid compact activity bundle digest").into());
    }
    let id: Option<i64> = connection
        .query_row(
            "SELECT id FROM echo_product_message
             WHERE conversation_id = ?1 AND epoch = ?2 AND canonical_ordinal <= ?3
               AND activity_bundle_digest = ?4 AND internal_display = 0
             ORDER BY canonical_ordinal ASC LIMIT 1",
            params![
                frozen.conversation,
                frozen.epoch,
                frozen.head,
                bundle_digest
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    let Some(id) = id else {
        return Ok(None);
    };
    let (_, values) = load(connection, frozen, snapshot_digest, id)?;
    if values
        .pointer("/native_display_activity_import/bundle/digest")
        .and_then(Value::as_str)
        != Some(bundle_digest)
    {
        return Err(invalid("compact activity bundle index differs from its payload").into());
    }
    Ok(Some(id.to_string()))
}

fn load_reference(
    connection: &Connection,
    frozen: &HistorySnapshot,
    public: &StoreHistorySnapshot,
    reference: &MetadataNodeRef,
) -> StorageResult<Value> {
    validate_pointer(&reference.pointer)?;
    if reference.snapshot_digest != digest(&public.snapshot_id) {
        return Err(invalid("compact metadata reference belongs to another snapshot").into());
    }
    let (owner, values) = load(
        connection,
        frozen,
        &reference.snapshot_digest,
        reference.message_id,
    )?;
    if owner.message_digest != reference.message_digest {
        return Err(invalid("compact metadata payload has changed").into());
    }
    Ok(values)
}

fn physical(value: &Value) -> StorageResult<std::borrow::Cow<'_, str>> {
    if let Value::String(text) = value {
        Ok(std::borrow::Cow::Borrowed(text))
    } else {
        Ok(std::borrow::Cow::Owned(
            serde_json::to_string(value).map_err(serialization_error)?,
        ))
    }
}

fn describe(
    reference: &MetadataNodeRef,
    value: &Value,
    position: usize,
    name: Option<&str>,
) -> StorageResult<Node> {
    let (kind, child_count) = match value {
        Value::Object(entries) => (Kind::Object, Some(entries.len().to_string())),
        Value::Array(entries) => (Kind::Array, Some(entries.len().to_string())),
        Value::String(_) => (Kind::Text, None),
        _ => (Kind::Json, None),
    };
    let field = if child_count.is_some() {
        None
    } else {
        let physical = physical(value)?;
        let bytes = physical.len() as u64;
        let sha256 = digest(physical.as_bytes());
        let reference = StoreHistoryContentRef {
            reference: history_token(&MetadataValueRef {
                metadata_value: reference.clone(),
                bytes,
                sha256: sha256.clone(),
            })?,
            bytes: Some(bytes),
            sha256: Some(sha256),
        };
        Some(if bytes > 2048 {
            StoreHistoryField::Deferred { reference }
        } else {
            StoreHistoryField::Loaded {
                value: value.clone(),
                reference,
            }
        })
    };
    Ok(Node {
        reference: history_token(reference)?,
        path: reference.pointer.clone(),
        position: position.to_string(),
        name: name.map(str::to_owned),
        kind,
        child_count,
        value: field,
        logical_pointer: None,
    })
}

fn lookup(reference: &MetadataNodeRef, root: &Value) -> StorageResult<Option<Node>> {
    let Some(value) = root.pointer(&reference.pointer) else {
        return Ok(None);
    };
    let Some((parent, name)) = reference.pointer.rsplit_once('/') else {
        return describe(reference, value, 0, None).map(Some);
    };
    let name = name.replace("~1", "/").replace("~0", "~");
    let (position, name) = match root.pointer(parent) {
        Some(Value::Object(entries)) => (
            entries.keys().position(|key| key == &name),
            Some(name.as_str()),
        ),
        Some(Value::Array(_)) => (name.parse::<usize>().ok(), None),
        _ => (None, None),
    };
    describe(
        reference,
        value,
        position.ok_or_else(|| invalid("compact metadata parent is invalid"))?,
        name,
    )
    .map(Some)
}

fn validate_budget(budget: usize) -> StorageResult<()> {
    if !(1024..=8 * 1024 * 1024).contains(&budget) {
        return Err(invalid("invalid compact metadata byte budget").into());
    }
    Ok(())
}

pub(in super::super) fn metadata_nodes(
    store: &TranscriptStore,
    context: PersistenceCallContext,
    request: StoreHistoryMetadataNodesRequest,
) -> BoxFuture<'_, StorageResult<StoreHistoryMetadataNodes>> {
    let database = store.0.clone();
    let owner = database.clone();
    Box::pin(async move {
        validate_budget(request.byte_budget)?;
        if request.selectors.len() > 100 {
            return Err(invalid("too many compact metadata selectors").into());
        }
        database
            .read(Some(context), move |connection| {
                let tx = connection.unchecked_transaction().map_err(sql_error)?;
                let (frozen, public) = snapshot(
                    &owner,
                    &tx,
                    &request.conversation_id,
                    Some(&request.snapshot),
                )?;
                let identity = digest(&public.snapshot_id);
                let mut response = StoreHistoryMetadataNodes {
                    snapshot: public,
                    items: Vec::new(),
                };
                let mut rows = BTreeMap::new();
                let mut size = json_size(&response)?;
                for selector in request.selectors {
                    validate_pointer(&selector.path)?;
                    let id = message_id(&selector.message_id)?;
                    let (owner, values) = match rows.entry(id) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(load(&tx, &frozen, &identity, id)?)
                        }
                    };
                    let mut reference = owner.clone();
                    reference.pointer = selector.path.clone();
                    let item = StoreHistoryMetadataLookup {
                        message_id: selector.message_id,
                        version_id: native::version(&reference.message_digest),
                        envelope_id: reference.message_digest.clone(),
                        node: lookup(&reference, values)?,
                        path: selector.path,
                    };
                    size += json_size(&item)? + usize::from(!response.items.is_empty());
                    if size > request.byte_budget {
                        return Err(
                            invalid("compact metadata lookup exceeds its byte budget").into()
                        );
                    }
                    response.items.push(item);
                }
                if size > request.byte_budget {
                    return Err(invalid("compact metadata lookup exceeds its byte budget").into());
                }
                Ok(response)
            })
            .await
    })
}

pub(in super::super) fn metadata_page(
    store: &TranscriptStore,
    context: PersistenceCallContext,
    request: StoreHistoryMetadataPageRequest,
) -> BoxFuture<'_, StorageResult<StoreHistoryMetadataPage>> {
    let database = store.0.clone();
    let owner = database.clone();
    Box::pin(async move {
        validate_budget(request.byte_budget)?;
        if !(1..=50).contains(&request.limit) {
            return Err(invalid("invalid compact metadata page size").into());
        }
        database
            .read(Some(context), move |connection| {
                let tx = connection.unchecked_transaction().map_err(sql_error)?;
                let (frozen, public) = snapshot(
                    &owner,
                    &tx,
                    &request.conversation_id,
                    Some(&request.snapshot),
                )?;
                let reference: MetadataNodeRef = decode(&request.reference)?;
                if history_token(&reference)? != request.reference {
                    return Err(invalid("invalid compact metadata parent reference").into());
                }
                let root = load_reference(&tx, &frozen, &public, &reference)?;
                let node = lookup(&reference, &root)?
                    .ok_or_else(|| invalid("compact metadata parent is absent"))?;
                let parent = root
                    .pointer(&reference.pointer)
                    .ok_or_else(|| invalid("compact metadata parent is absent"))?;
                let count = match parent {
                    Value::Object(entries) => entries.len(),
                    Value::Array(entries) => entries.len(),
                    _ => 0,
                };
                let cursor_digest = digest(&request.reference);
                let start = match request.after {
                    Some(cursor) => {
                        let parsed: MetadataCursor = decode(&cursor)?;
                        if parsed.reference_digest != cursor_digest
                            || parsed.position >= count
                            || history_token(&parsed)? != cursor
                        {
                            return Err(invalid(
                                "compact metadata cursor belongs to another parent",
                            )
                            .into());
                        }
                        parsed.position + 1
                    }
                    None => 0,
                };
                let mut page = StoreHistoryMetadataPage {
                    snapshot: public,
                    message_id: reference.message_id.to_string(),
                    version_id: native::version(&reference.message_digest),
                    reference: request.reference,
                    node,
                    items: Vec::new(),
                    has_more: false,
                    next_after: None,
                };
                let children: Box<dyn Iterator<Item = (Option<&str>, &Value)>> = match parent {
                    Value::Object(entries) => Box::new(
                        entries
                            .iter()
                            .map(|(name, value)| (Some(name.as_str()), value)),
                    ),
                    Value::Array(entries) => Box::new(entries.iter().map(|value| (None, value))),
                    _ => Box::new(std::iter::empty()),
                };
                for (position, (name, value)) in
                    children.enumerate().skip(start).take(request.limit)
                {
                    let key = name
                        .map(|key| key.replace('~', "~0").replace('/', "~1"))
                        .unwrap_or_else(|| position.to_string());
                    let child = MetadataNodeRef {
                        pointer: format!("{}/{key}", reference.pointer),
                        ..reference.clone()
                    };
                    validate_pointer(&child.pointer)?;
                    page.items.push(describe(&child, value, position, name)?);
                    let next = (position + 1 < count)
                        .then(|| {
                            history_token(&MetadataCursor {
                                reference_digest: cursor_digest.clone(),
                                position,
                            })
                        })
                        .transpose()?;
                    let previous = std::mem::replace(&mut page.next_after, next);
                    page.has_more = page.next_after.is_some();
                    if json_size(&page)? > request.byte_budget {
                        page.items.pop();
                        page.next_after = previous;
                        page.has_more = page.next_after.is_some();
                        break;
                    }
                }
                if (start < count && page.items.is_empty())
                    || json_size(&page)? > request.byte_budget
                {
                    return Err(invalid("compact metadata child exceeds its page budget").into());
                }
                Ok(page)
            })
            .await
    })
}

pub(super) fn is_content_reference(token: &str) -> bool {
    token.starts_with("{\"metadata_value\":")
}

pub(super) fn read_field(
    connection: &Connection,
    frozen: &HistorySnapshot,
    public: &StoreHistorySnapshot,
    request: StoreHistoryContentRequest,
) -> StorageResult<StoreHistoryContentChunk> {
    let reference: MetadataValueRef = decode(&request.reference)?;
    if history_token(&reference)? != request.reference {
        return Err(invalid("invalid compact metadata value reference").into());
    }
    let values = load_reference(connection, frozen, public, &reference.metadata_value)?;
    let value = values
        .pointer(&reference.metadata_value.pointer)
        .filter(|value| !value.is_array() && !value.is_object())
        .ok_or_else(|| invalid("compact metadata value is absent"))?;
    let body = physical(value)?;
    if body.len() as u64 != reference.bytes || digest(body.as_bytes()) != reference.sha256 {
        return Err(invalid("compact metadata value differs from its reference").into());
    }
    let range = ContentRange::new(&request, reference.bytes)?;
    let chunk = range.slice(&body)?;
    content_chunk(request.reference, range, chunk)
}

pub(in super::super) fn has_owned_resource(
    store: &TranscriptStore,
    context: PersistenceCallContext,
    conversation: String,
    token: String,
    id: String,
) -> BoxFuture<'_, StorageResult<bool>> {
    let database = store.0.clone();
    let owner = database.clone();
    Box::pin(async move {
        database
            .read(Some(context), move |connection| {
                let tx = connection.unchecked_transaction().map_err(sql_error)?;
                let (frozen, public) = snapshot(&owner, &tx, &conversation, Some(&token))?;
                let (_, root) = load(&tx, &frozen, &digest(&public.snapshot_id), message_id(&id)?)?;
                Ok(root
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| {
                        parts.iter().any(|part| {
                            [
                                "/resource/meta/eko_input_resource",
                                "/resource/meta/echo_tool_output_artifact",
                            ]
                            .iter()
                            .any(|path| part.pointer(path).is_some())
                        })
                    }))
            })
            .await
    })
}
