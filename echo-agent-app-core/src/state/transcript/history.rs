//! Bounded reads of the compact transcript under one SQLite snapshot.

use std::collections::BTreeMap;

use echo_agent::memory::{
    StoreHistoryConfirmedAnswer, StoreHistoryContentChunk, StoreHistoryContentRef,
    StoreHistoryContentRequest, StoreHistoryField, StoreHistoryMessageInfo, StoreHistoryPage,
    StoreHistoryPageRequest, StoreHistorySnapshot,
};
use echo_agent::sqlite::SqliteDatabase;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};

use super::super::{
    CODEC_TEXT, Connection, Digest, HISTORY_TOKEN_LIMIT, HistorySnapshot, INLINE_LIMIT,
    MemoryError, MessageRecord, OptionalExtension, PersistenceCallContext, Sha256, StorageResult,
    StoredMessage, TranscriptStore, history_token, params, read_verified_content_range,
    serialization_error, sql_error,
};

#[path = "history_metadata.rs"]
mod metadata;
#[path = "history_native.rs"]
mod native;
pub(super) use metadata::{has_owned_resource, metadata_nodes, metadata_page};
pub(in super::super) use native::prepare_native_history_header;
pub(super) use native::{part_page, part_predecessor, tool_page};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Selection {
    Full,
    Dialogue,
    InternalDialogue,
    Message(i64),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Before {
    snapshot_digest: String,
    selection: Selection,
    ordinal: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    snapshot_digest: String,
    message_id: i64,
    bytes: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyCursor {
    reference_digest: String,
    offset: u64,
}

fn invalid(message: &str) -> MemoryError {
    MemoryError::Unsupported(message.into())
}

fn digest(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes.as_ref()))
}

fn decode<T: serde::de::DeserializeOwned>(token: &str) -> StorageResult<T> {
    if token.len() > HISTORY_TOKEN_LIMIT {
        return Err(invalid("compact history identity exceeds its size limit").into());
    }
    let decoded = serde_json::from_str(token).map_err(serialization_error)?;
    Ok(decoded)
}

fn snapshot(
    database: &SqliteDatabase,
    connection: &Connection,
    conversation: &str,
    token: Option<&str>,
) -> StorageResult<(HistorySnapshot, StoreHistorySnapshot)> {
    let (current, managed) = connection
        .query_row(
            "SELECT epoch, history_generation, head, projection_revision > 0 FROM echo_agent_conversation
             WHERE conversation_id = ?1 AND deleted = 0",
            [conversation],
            |row| {
                Ok((HistorySnapshot {
                    database_id: database.database_id().into(),
                    product_generation: database.product_data_generation().into(),
                    conversation: conversation.into(),
                    epoch: row.get(0)?,
                    history_generation: row.get(1)?,
                    head: row.get(2)?,
                }, row.get::<_, bool>(3)?))
            },
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| MemoryError::NotFound(conversation.to_owned()))?;
    let epoch = echo_agent::sqlite::encode_sequence(
        u64::try_from(current.epoch).map_err(|_| invalid("invalid compact history epoch"))?,
    );
    let visibility_pending = connection
        .query_row(
            "SELECT EXISTS (
             SELECT 1 FROM echo_agent_conversation_visibility
             WHERE conversation_id = ?1 AND transfer_content_id IS NOT NULL
             UNION ALL
             SELECT 1 FROM echo_agent_internal_turn_receipt
             WHERE conversation_id = ?1 AND epoch = ?2 AND settled = 0
         )",
            params![conversation, epoch.as_slice()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sql_error)?;
    if visibility_pending {
        return Err(invalid("compact history visibility is pending").into());
    }
    let (frozen, snapshot_id) = if let Some(token) = token {
        let frozen: HistorySnapshot = decode(token)?;
        frozen.validate_against(&current)?;
        if history_token(&frozen)? != token {
            return Err(invalid("compact history snapshot identity is not canonical").into());
        }
        (frozen, token.to_owned())
    } else {
        let token = history_token(&current)?;
        (current, token)
    };
    let frozen_head = if frozen.head < 0 {
        None
    } else {
        Some(
            connection
                .query_row(
                    "SELECT id FROM echo_agent_message
                     WHERE conversation_id = ?1 AND epoch = ?2 AND canonical_ordinal = ?3",
                    params![conversation, frozen.epoch, frozen.head],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(sql_error)?
                .to_string(),
        )
    };
    let public = StoreHistorySnapshot {
        snapshot_id,
        database_id: frozen.database_id.clone(),
        conversation_id: conversation.to_owned(),
        conversation_epoch: managed.then_some(
            u64::try_from(frozen.epoch).map_err(|_| invalid("invalid compact history epoch"))?,
        ),
        transcript_generation: frozen.history_generation.clone(),
        frozen_head,
        frozen_message_count: (i128::from(frozen.head) + 1).to_string(),
    };
    Ok((frozen, public))
}

pub(super) fn validate<'a>(
    store: &'a TranscriptStore,
    context: PersistenceCallContext,
    conversation: &str,
    token: &str,
) -> BoxFuture<'a, StorageResult<StoreHistorySnapshot>> {
    let database = store.0.clone();
    let owner = database.clone();
    let conversation = conversation.to_owned();
    let token = token.to_owned();
    Box::pin(async move {
        database
            .read(Some(context), move |connection| {
                let transaction = connection.unchecked_transaction().map_err(sql_error)?;
                Ok(snapshot(&owner, &transaction, &conversation, Some(&token))?.1)
            })
            .await
    })
}

pub(super) fn page(
    store: &TranscriptStore,
    context: PersistenceCallContext,
    request: StoreHistoryPageRequest,
    selection: Selection,
) -> BoxFuture<'_, StorageResult<StoreHistoryPage>> {
    let database = store.0.clone();
    let owner = database.clone();
    Box::pin(async move {
        database
            .read(Some(context), move |connection| {
                let transaction = connection.unchecked_transaction().map_err(sql_error)?;
                read_page(&owner, &transaction, request, selection)
            })
            .await
    })
}

fn read_page(
    database: &SqliteDatabase,
    connection: &Connection,
    request: StoreHistoryPageRequest,
    selection: Selection,
) -> StorageResult<StoreHistoryPage> {
    if !(1..=50).contains(&request.limit)
        || !(1024..=8 * 1024 * 1024).contains(&request.byte_budget)
        || (request.before.is_some() && request.snapshot.is_none())
    {
        return Err(invalid("invalid compact history page limits or snapshot").into());
    }
    let (frozen, public) = snapshot(
        database,
        connection,
        &request.conversation_id,
        request.snapshot.as_deref(),
    )?;
    let snapshot_digest = digest(&public.snapshot_id);
    let upper = if let Some(token) = &request.before {
        let cursor: Before = decode(token)?;
        if cursor.snapshot_digest != snapshot_digest
            || cursor.selection != selection
            || !(1..=frozen.head).contains(&cursor.ordinal)
            || matches!(selection, Selection::Message(_))
        {
            return Err(invalid("compact history cursor does not match its page").into());
        }
        cursor.ordinal - 1
    } else {
        frozen.head
    };
    let (condition, exact_id) = match selection {
        Selection::Full => ("AND ?6 IS NULL AND m.internal_display = 0", None),
        Selection::Dialogue => (
            "AND ?6 IS NULL AND m.dialogue_visible = 1 AND m.internal_display = 0",
            None,
        ),
        Selection::InternalDialogue => ("AND ?6 IS NULL AND m.dialogue_visible = 1", None),
        Selection::Message(id) if id > 0 => ("AND m.id = ?6 AND m.internal_display = 0", Some(id)),
        Selection::Message(_) => return Err(invalid("invalid compact history message ID").into()),
    };
    let include_internal = selection == Selection::InternalDialogue;
    let sql = format!(
        "SELECT m.id, m.canonical_ordinal, m.role, m.created_at, m.internal_display,
                m.body_requires_confirmation,
                CASE WHEN (?5 OR m.internal_display = 0)
                    AND (m.body_requires_confirmation = 0 OR m.final_body_confirmed = 1)
                    THEN m.inline_text END,
                CASE WHEN (?5 OR m.internal_display = 0)
                    AND (m.body_requires_confirmation = 0 OR m.final_body_confirmed = 1)
                    THEN m.text_sha256 END,
                b.byte_length, lower(hex(b.sha256)), b.codec,
                CASE WHEN (?5 OR m.internal_display = 0)
                    AND (m.body_requires_confirmation = 0
                         OR (?7 AND m.large_tool_arguments = 0 AND (
                             m.native_tool_call_count > 0
                             OR (m.native_raw_count IS NULL AND m.native_approved_count IS NULL
                                 AND json_extract(m.native_history_header,
                                     '$.execution_status.value.status') = 'tool_pending')
                         )))
                    THEN m.inline_payload END,
                m.content_id, m.stored_envelope,
                m.confirmed_turn_id, m.published_root_turn_id, m.candidate_execution_id,
                m.settled_request_id, m.settled_sequence,
                CASE WHEN m.internal_display = 0 THEN m.native_payload_sha256 END,
                m.native_raw_count, m.native_approved_count, m.native_tool_call_count,
                m.native_metadata_count,
                CASE WHEN m.internal_display = 0 THEN m.native_message_sha256 END,
                CASE WHEN m.internal_display = 0 THEN m.native_history_header END,
                CASE WHEN ?7 AND m.internal_display = 0 AND m.native_tool_call_count > 0
                    AND m.large_tool_arguments = 0 THEN m.inline_text END
         FROM echo_agent_message m
         LEFT JOIN echo_agent_content_blob b ON b.content_id = m.text_content_id
         WHERE m.conversation_id = ?1 AND m.epoch = ?2 AND m.canonical_ordinal <= ?3
           {condition}
         ORDER BY m.canonical_ordinal DESC LIMIT ?4"
    );
    let mut statement = connection.prepare_cached(&sql).map_err(sql_error)?;
    let mut rows = statement
        .query(params![
            frozen.conversation,
            frozen.epoch,
            upper,
            request.limit as i64 + 1,
            include_internal,
            exact_id,
            matches!(selection, Selection::Full | Selection::Message(_))
        ])
        .map_err(sql_error)?;
    let mut page = StoreHistoryPage {
        snapshot: public,
        messages: Vec::new(),
        content_refs: BTreeMap::new(),
        deferred_fields: BTreeMap::new(),
        message_info: BTreeMap::new(),
        has_more: false,
        next_before_id: None,
    };
    // The empty arrays and objects are included in this size. Reserve the
    // cursor slot for each accepted suffix so the actual wire page stays bounded.
    let mut page_bytes = json_size(&page)? - b"null".len();
    while let Some(row) = rows.next().map_err(sql_error)? {
        if page.messages.len() == request.limit {
            page.has_more = true;
            break;
        }
        let mut item = read_item(
            connection,
            row,
            &frozen.conversation,
            &snapshot_digest,
            selection,
        )?;
        let cursor =
            if item.info.canonical_ordinal == 0 || matches!(selection, Selection::Message(_)) {
                None
            } else {
                Some(history_token(&Before {
                    snapshot_digest: snapshot_digest.clone(),
                    selection,
                    ordinal: item.info.canonical_ordinal as i64,
                })?)
            };
        let cursor_bytes = json_size(&cursor)?;
        let available = request
            .byte_budget
            .saturating_sub(page_bytes + cursor_bytes);
        let mut size = item.json_size(&page)?;
        if size > available && page.messages.is_empty() {
            item.defer_body();
            size = item.json_size(&page)?;
        }
        if size > available && page.messages.is_empty() {
            item.defer_metadata();
            size = item.json_size(&page)?;
        }
        if size > available {
            if page.messages.is_empty() {
                return Err(invalid("compact history budget cannot fit one row").into());
            }
            page.has_more = true;
            break;
        }
        page_bytes += size;
        page.next_before_id = cursor;
        page.messages.push(item.message);
        if let Some(reference) = item.reference {
            page.content_refs.insert(item.key.clone(), reference);
        }
        page.message_info.insert(item.key, item.info);
    }
    if !page.has_more {
        page.next_before_id = None;
    }
    page.messages.reverse();
    if json_size(&page)? > request.byte_budget {
        return Err(invalid("compact history page exceeds its byte budget").into());
    }
    Ok(page)
}

fn json_size(value: &impl Serialize) -> StorageResult<usize> {
    Ok(serde_json::to_vec(value)
        .map_err(serialization_error)?
        .len())
}

struct Item {
    key: String,
    message: StoredMessage,
    info: StoreHistoryMessageInfo,
    reference: Option<StoreHistoryContentRef>,
    inline_reference: Option<StoreHistoryContentRef>,
}

impl Item {
    fn json_size(&self, page: &StoreHistoryPage) -> StorageResult<usize> {
        let key_bytes = json_size(&self.key)? + 1;
        let mut size = json_size(&self.message)?
            + usize::from(!page.messages.is_empty())
            + key_bytes
            + json_size(&self.info)?
            + usize::from(!page.message_info.is_empty());
        if let Some(reference) = &self.reference {
            size += key_bytes + json_size(reference)? + usize::from(!page.content_refs.is_empty());
        }
        Ok(size)
    }

    fn defer_body(&mut self) {
        self.message.content = None;
        if self.reference.is_none() {
            self.reference = self.inline_reference.take();
        }
    }

    fn defer_metadata(&mut self) {
        self.message.attachments_json = None;
        self.message.tool_calls_json = None;
        self.message.tool_result_json = None;
        self.info.metadata_complete = false;
        fn defer<T>(field: &mut StoreHistoryField<T>) {
            if let StoreHistoryField::Loaded { reference, .. } = field {
                *field = StoreHistoryField::Deferred {
                    reference: reference.clone(),
                };
            }
        }
        defer(&mut self.info.execution_status);
        defer(&mut self.info.execution_coordinates);
        defer(&mut self.info.provider_response);
        defer(&mut self.info.provider_response_coordinates);
    }
}

fn read_item(
    connection: &Connection,
    row: &echo_agent::sqlite::rusqlite::Row<'_>,
    conversation: &str,
    snapshot_digest: &str,
    selection: Selection,
) -> StorageResult<Item> {
    let id: i64 = row.get(0).map_err(sql_error)?;
    let ordinal: i64 = row.get(1).map_err(sql_error)?;
    let role: String = row.get(2).map_err(sql_error)?;
    let created_at: String = row.get(3).map_err(sql_error)?;
    let internal: bool = row.get(4).map_err(sql_error)?;
    let restricted: bool = row.get(5).map_err(sql_error)?;
    let text: Option<String> = row.get(6).map_err(sql_error)?;
    let text_sha256: Option<String> = row.get(7).map_err(sql_error)?;
    let blob_bytes = row
        .get::<_, Option<i64>>(8)
        .map_err(sql_error)?
        .map(u64::try_from)
        .transpose()
        .map_err(|_| invalid("compact history body length is negative"))?;
    let blob_sha256: String = row.get(9).map_err(sql_error)?;
    let blob_codec: Option<String> = row.get(10).map_err(sql_error)?;
    let inline_payload: Option<Vec<u8>> = row.get(11).map_err(sql_error)?;
    let payload_id: Option<String> = row.get(12).map_err(sql_error)?;
    let stored_envelope: bool = row.get(13).map_err(sql_error)?;
    let confirmed_turn_id: Option<String> = row.get(14).map_err(sql_error)?;
    let confirmed_answer = if let Some(turn_id) = confirmed_turn_id {
        let sequence: Vec<u8> = row.get(18).map_err(sql_error)?;
        Some(StoreHistoryConfirmedAnswer {
            root_turn_id: row.get(15).map_err(sql_error)?,
            turn_id,
            execution_id: row.get(16).map_err(sql_error)?,
            request_id: row.get(17).map_err(sql_error)?,
            sequence: echo_agent::sqlite::decode_sequence(&sequence)?.to_string(),
        })
    } else {
        None
    };
    let (mut native_manifest, metadata_extensions, raw_blocks, approved_blocks, tool_calls) =
        if let Some(payload_sha256) = row.get::<_, Option<String>>(19).map_err(sql_error)? {
            let count = |index: usize| {
                row.get::<_, Option<i64>>(index)
                    .map_err(sql_error)?
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| invalid("compact native view count is negative"))
            };
            let raw = count(20)?;
            let approved = count(21)?;
            let tools = count(22)?;
            let extensions = metadata::root(
                snapshot_digest,
                id,
                &payload_sha256,
                count(23)?.ok_or_else(|| invalid("compact native metadata count is absent"))?,
            )?;
            let message_sha256: String = row.get(24).map_err(sql_error)?;
            let (manifest, tool_calls) = native::manifest(
                snapshot_digest,
                id,
                message_sha256,
                payload_sha256,
                raw,
                approved,
                tools,
            )?;
            (Some(manifest), Some(extensions), raw, approved, tool_calls)
        } else {
            (None, None, None, None, None)
        };
    let mut message = StoredMessage {
        id: Some(id),
        conversation_id: conversation.to_owned(),
        role,
        content: text,
        attachments_json: None,
        tool_calls_json: None,
        tool_result_json: None,
        created_at,
    };
    let reference_for =
        |bytes: u64, sha256: &str| -> StorageResult<Option<StoreHistoryContentRef>> {
            // The chunk request has no trusted include-internal input.
            if internal {
                return Ok(None);
            }
            let reference = history_token(&Body {
                snapshot_digest: snapshot_digest.to_owned(),
                message_id: id,
                bytes,
                sha256: sha256.to_owned(),
            })?;
            Ok(Some(StoreHistoryContentRef {
                reference,
                bytes: Some(bytes),
                sha256: Some(sha256.to_owned()),
            }))
        };
    let (reference, inline_reference) = match (
        message.content.as_deref(),
        text_sha256.as_deref(),
        blob_bytes,
        blob_codec.as_deref(),
    ) {
        (Some(text), Some(sha256), None, None) => (None, reference_for(text.len() as u64, sha256)?),
        (None, Some(sha256), Some(bytes), Some(CODEC_TEXT)) if sha256 == blob_sha256 => {
            (reference_for(bytes, sha256)?, None)
        }
        (None, None, _, _) => (None, None),
        _ => return Err(invalid("compact history body identity is inconsistent").into()),
    };
    if let Some(manifest) = &mut native_manifest
        && (matches!(message.role.as_str(), "user" | "tool") || confirmed_answer.is_some())
    {
        manifest.candidate_content = reference.clone().or_else(|| inline_reference.clone());
    }
    let mut metadata_complete = false;
    let mut native = restricted || native_manifest.is_some();
    // An oversized value remains untouched during a page read. Reconstruct
    // structured metadata only when the full inline carrier is available.
    if let Some(inline) = inline_payload
        && payload_id.is_none()
        && blob_bytes.is_none()
    {
        let record = MessageRecord {
            id,
            inline_text: if restricted {
                row.get(26).map_err(sql_error)?
            } else {
                message.content.take()
            },
            text_reference: None,
            inline: Some(inline),
            reference: None,
            stored_envelope,
            conversation: conversation.to_owned(),
            role: message.role.clone(),
            created_at: message.created_at.clone(),
        };
        message = record.to_stored_with_text(connection, false)?;
        metadata_complete = true;
        native |= !stored_envelope
            || message
                .attachments_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .is_some_and(|value| value.get("_echo_message_version").is_some());
    }
    let mut item = Item {
        key: id.to_string(),
        message,
        info: StoreHistoryMessageInfo {
            confirmed_answer,
            canonical_ordinal: u64::try_from(ordinal)
                .map_err(|_| invalid("invalid compact history message ordinal"))?,
            metadata_complete,
            native,
            metadata_extensions,
            native_manifest,
            raw_blocks,
            approved_blocks,
            execution_status: StoreHistoryField::Absent,
            execution_coordinates: StoreHistoryField::Absent,
            provider_response: StoreHistoryField::Absent,
            provider_response_coordinates: StoreHistoryField::Absent,
            tool_calls,
        },
        reference,
        inline_reference,
    };
    if item.info.native_manifest.is_some() {
        let header: String = row.get(25).map_err(sql_error)?;
        let payload_digest: String = row.get(19).map_err(sql_error)?;
        let header: native::NativeHistoryHeader =
            serde_json::from_str(&header).map_err(serialization_error)?;
        header.fill(
            &mut item.info,
            snapshot_digest,
            id,
            payload_digest,
            matches!(selection, Selection::Dialogue | Selection::InternalDialogue),
        )?;
    }
    Ok(item)
}

pub(super) async fn activity_bundle_holder(
    store: &TranscriptStore,
    context: PersistenceCallContext,
    conversation: String,
    token: String,
    bundle_digest: String,
) -> StorageResult<Option<String>> {
    let database = store.0.clone();
    let owner = database.clone();
    database
        .read(Some(context), move |connection| {
            let transaction = connection.unchecked_transaction().map_err(sql_error)?;
            let (frozen, _) = snapshot(&owner, &transaction, &conversation, Some(&token))?;
            metadata::activity_bundle_holder(&transaction, &frozen, &digest(&token), &bundle_digest)
        })
        .await
}

pub(super) fn content(
    store: &TranscriptStore,
    context: PersistenceCallContext,
    request: StoreHistoryContentRequest,
) -> BoxFuture<'_, StorageResult<StoreHistoryContentChunk>> {
    let database = store.0.clone();
    let owner = database.clone();
    Box::pin(async move {
        database
            .read(Some(context), move |connection| {
                let transaction = connection.unchecked_transaction().map_err(sql_error)?;
                read_content(&owner, &transaction, request)
            })
            .await
    })
}

fn read_content(
    database: &SqliteDatabase,
    connection: &Connection,
    request: StoreHistoryContentRequest,
) -> StorageResult<StoreHistoryContentChunk> {
    if !(4..=INLINE_LIMIT).contains(&request.limit) {
        return Err(invalid("invalid compact history body chunk size").into());
    }
    let (frozen, public) = snapshot(
        database,
        connection,
        &request.conversation_id,
        Some(&request.snapshot),
    )?;
    let Ok(body) = decode::<Body>(&request.reference) else {
        if metadata::is_content_reference(&request.reference) {
            return metadata::read_field(connection, &frozen, &public, request);
        }
        return native::read_field(connection, &frozen, &public, request);
    };
    if body.message_id <= 0
        || body.snapshot_digest != digest(&request.snapshot)
        || body.sha256.len() != 64
        || history_token(&body)? != request.reference
    {
        return Err(invalid("compact history body reference does not match its snapshot").into());
    }
    let range = ContentRange::new(&request, body.bytes)?;
    let body_source = connection
        .query_row(
            "SELECT m.inline_text, m.text_content_id, b.byte_length, lower(hex(b.sha256)), b.codec
             FROM echo_agent_message m
             LEFT JOIN echo_agent_content_blob b ON b.content_id = m.text_content_id
             WHERE m.conversation_id = ?1 AND m.epoch = ?2 AND m.id = ?3
               AND m.canonical_ordinal <= ?4 AND m.text_sha256 = ?5 AND m.internal_display = 0
               AND (m.body_requires_confirmation = 0 OR m.final_body_confirmed = 1)",
            params![
                frozen.conversation,
                frozen.epoch,
                body.message_id,
                frozen.head,
                body.sha256
            ],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| invalid("compact history body is unavailable in its frozen source"))?;
    let chunk = match body_source {
        (Some(text), None, None, _, None)
            if body.bytes == text.len() as u64 && body.sha256 == digest(&text) =>
        {
            range.slice(&text)?
        }
        (None, Some(content_id), Some(bytes), sha256, Some(codec))
            if u64::try_from(bytes) == Ok(body.bytes)
                && sha256 == body.sha256
                && codec == CODEC_TEXT =>
        {
            read_text_blob_range(connection, &content_id, &range)?
        }
        _ => return Err(invalid("compact history body length or digest changed").into()),
    };
    content_chunk(request.reference, range, chunk)
}

fn read_text_blob_range(
    connection: &Connection,
    content_id: &str,
    range: &ContentRange,
) -> StorageResult<String> {
    let bytes = read_verified_content_range(connection, content_id, range.offset, range.limit)?
        .ok_or_else(|| invalid("history content disappeared during its snapshot"))?;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error)
            if error.error_len().is_none() && range.offset + (bytes.len() as u64) < range.bytes =>
        {
            std::str::from_utf8(&bytes[..error.valid_up_to()])
                .map_err(|_| invalid("history range is invalid UTF-8"))?
        }
        Err(_) => return Err(invalid("history range is invalid UTF-8").into()),
    };
    Ok(text.to_owned())
}

struct ContentRange {
    bytes: u64,
    offset: u64,
    limit: usize,
}

impl ContentRange {
    fn new(request: &StoreHistoryContentRequest, bytes: u64) -> StorageResult<Self> {
        let offset = if let Some(token) = &request.cursor {
            let cursor: BodyCursor = decode(token)?;
            if cursor.reference_digest != digest(&request.reference)
                || !(1..bytes).contains(&cursor.offset)
                || history_token(&cursor)? != *token
            {
                return Err(
                    invalid("compact history body cursor does not match its reference").into(),
                );
            }
            cursor.offset
        } else {
            0
        };
        Ok(Self {
            bytes,
            offset,
            limit: request.limit,
        })
    }

    fn slice(&self, text: &str) -> StorageResult<String> {
        let start = usize::try_from(self.offset)
            .ok()
            .filter(|offset| text.is_char_boundary(*offset))
            .ok_or_else(|| invalid("compact history offset is outside a UTF-8 boundary"))?;
        let end = text.floor_char_boundary(start.saturating_add(self.limit).min(text.len()));
        Ok(text[start..end].to_owned())
    }
}

fn content_chunk(
    reference: String,
    range: ContentRange,
    chunk: String,
) -> StorageResult<StoreHistoryContentChunk> {
    let next_offset = range.offset + chunk.len() as u64;
    let complete = next_offset == range.bytes;
    if next_offset > range.bytes || (!complete && next_offset == range.offset) {
        return Err(invalid("compact history body range made no progress").into());
    }
    let next_cursor = if complete {
        None
    } else {
        Some(history_token(&BodyCursor {
            reference_digest: digest(&reference),
            offset: next_offset,
        })?)
    };
    Ok(StoreHistoryContentChunk {
        reference,
        content: chunk,
        bytes: range.bytes,
        complete,
        next_cursor,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::{Context, Result};
    use echo_agent::{
        agent::{AgentPhase, ExecutionStatus, ExecutionStatusKind},
        llm::types::Message,
        memory::ConversationStore,
    };

    use super::*;

    fn request(limit: usize) -> StoreHistoryPageRequest {
        StoreHistoryPageRequest {
            conversation_id: "chat".into(),
            snapshot: None,
            before: None,
            limit,
            byte_budget: 4096,
        }
    }

    #[tokio::test]
    async fn compact_history_freezes_prefix_and_reads_verified_utf8() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = TranscriptStore::open(
            &directory.path().join("state.sqlite"),
            "product",
            "workspace",
        )?;
        store.create_conversation("chat", 1)?;
        store.create_conversation("other", 1)?;
        let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
        let oldest = store.append("chat", 1, "oldest", Message::user("oldest".into()))?;
        let large = "a你🧪".repeat(9_000);
        let large_id = store.append("chat", 1, "large", Message::user(large.clone()))?;
        let latest = store.append("chat", 1, "latest", Message::assistant("latest".into()))?;
        let first = store
            .get_dialogue_history_page(context, request(1), false)
            .await?;
        assert_eq!(first.messages[0].id, Some(latest));
        assert_eq!(first.messages[0].content.as_deref(), Some("latest"));
        assert_eq!(first.snapshot.frozen_head, Some(latest.to_string()));
        assert_eq!(first.snapshot.frozen_message_count, "3");

        let late = store.append("chat", 1, "late", Message::user("late".into()))?;
        let next = StoreHistoryPageRequest {
            snapshot: Some(first.snapshot.snapshot_id.clone()),
            before: first.next_before_id.clone(),
            ..request(5)
        };
        assert!(store.get_history_page(context, next.clone()).await.is_err());
        let older = store
            .get_dialogue_history_page(context, next, false)
            .await?;
        assert_eq!(
            older.messages.iter().map(|row| row.id).collect::<Vec<_>>(),
            [Some(oldest), Some(large_id)]
        );
        assert!(!older.has_more);
        let reference = older
            .content_refs
            .get(&large_id.to_string())
            .context("large body reference")?;
        assert_eq!(reference.bytes, Some(large.len() as u64));
        assert_eq!(reference.sha256.as_deref(), Some(digest(&large).as_str()));
        let exact = store
            .get_history_message(
                context,
                StoreHistoryPageRequest {
                    snapshot: Some(first.snapshot.snapshot_id.clone()),
                    ..request(1)
                },
                late,
            )
            .await?;
        assert!(exact.messages.is_empty());
        let mut body = StoreHistoryContentRequest {
            conversation_id: "chat".into(),
            snapshot: first.snapshot.snapshot_id,
            reference: reference.reference.clone(),
            cursor: None,
            limit: 5,
        };
        let first = store.read_history_content(context, body.clone()).await?;
        assert_eq!(first.content, "a你");
        assert_eq!(first.bytes, large.len() as u64);
        body.cursor = first.next_cursor;
        let second = store.read_history_content(context, body.clone()).await?;
        assert_eq!(second.content, "🧪a");
        assert!(!second.complete);
        body.conversation_id = "other".into();
        assert!(store.read_history_content(context, body).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn compact_history_internal_delivery_expires_issued_body_reference() -> Result<()> {
        use std::collections::BTreeSet;

        let directory = tempfile::tempdir()?;
        let store = TranscriptStore::open(
            &directory.path().join("state.sqlite"),
            "product",
            "workspace",
        )?;
        let archive = crate::conversation_archive::ConversationArchiveStore::from_database(
            store.database().clone(),
        )
        .map_err(anyhow::Error::msg)?;
        store.create_conversation("chat", 1)?;
        let body = "internal instruction 🧪".repeat(5_000);
        let id = store.append("chat", 1, "instruction", Message::user(body.clone().into()))?;
        let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
        let page = store.get_history_page(context, request(10)).await?;
        let reference = page
            .content_refs
            .get(&id.to_string())
            .context("oversized body should have a reference")?;
        let content = StoreHistoryContentRequest {
            conversation_id: "chat".into(),
            snapshot: page.snapshot.snapshot_id.clone(),
            reference: reference.reference.clone(),
            cursor: None,
            limit: 64,
        };
        let before = store.read_history_content(context, content.clone()).await?;
        assert!(body.starts_with(&before.content));
        assert!(!before.content.is_empty());

        archive
            .prepare_internal_turn("workspace", "chat", 1, "delivery", 0, &body)
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(store.get_history_page(context, request(10)).await.is_err());
        assert!(
            store
                .read_history_content(context, content.clone())
                .await
                .is_err()
        );

        archive
            .settle_internal_turn("workspace", "chat", "delivery", BTreeSet::from([id]))
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(store.read_history_content(context, content).await.is_err());
        assert!(
            store
                .validate_history_snapshot(context, "chat", &page.snapshot.snapshot_id)
                .await
                .is_err()
        );
        let after = store.get_history_page(context, request(10)).await?;
        assert!(after.messages.is_empty());
        assert!(after.content_refs.is_empty());
        assert_ne!(after.snapshot.snapshot_id, page.snapshot.snapshot_id);
        Ok(())
    }

    #[tokio::test]
    async fn compact_history_checks_visibility_again_for_body_reads() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = TranscriptStore::open(
            &directory.path().join("state.sqlite"),
            "product",
            "workspace",
        )?;
        store.create_conversation("chat", 1)?;
        let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
        let mut message = Message::assistant("candidate".into());
        message.execution_status = Some(ExecutionStatus {
            adapter_generated: false,
            execution_id: "execution-1".into(),
            request_id: Some("response-1".into()),
            sequence: 2,
            phase: AgentPhase::Terminal,
            status: ExecutionStatusKind::Candidate,
            reason: None,
        });
        let pending_id = store.append("chat", 1, "assistant", message)?;
        let internal_id = store.append("chat", 1, "internal", Message::user("internal".into()))?;
        store.database().transaction_blocking(None, |transaction| {
            transaction
                .execute(
                    "UPDATE echo_agent_message SET internal_display = 1 WHERE id = ?1",
                    [internal_id],
                )
                .map_err(sql_error)?;
            Ok(())
        })?;
        let full = store.get_history_page(context, request(10)).await?;
        assert_eq!(full.messages.len(), 1);
        assert_eq!(full.messages[0].id, Some(pending_id));
        assert!(full.messages[0].content.is_none());
        assert!(full.messages[0].attachments_json.is_none());
        assert!(full.content_refs.is_empty());
        let visible = store
            .get_dialogue_history_page(context, request(10), false)
            .await?;
        assert!(visible.messages.is_empty());
        let side = store
            .get_dialogue_history_page(context, request(10), true)
            .await?;
        assert_eq!(side.messages[0].content.as_deref(), Some("internal"));

        let candidate_ref = StoreHistoryContentRequest {
            conversation_id: "chat".into(),
            snapshot: full.snapshot.snapshot_id.clone(),
            reference: history_token(&Body {
                snapshot_digest: digest(&full.snapshot.snapshot_id),
                message_id: pending_id,
                bytes: 9,
                sha256: digest("candidate"),
            })?,
            cursor: None,
            limit: 16,
        };
        assert!(
            store
                .read_history_content(context, candidate_ref.clone())
                .await
                .is_err()
        );
        let internal_ref = StoreHistoryContentRequest {
            reference: history_token(&Body {
                snapshot_digest: digest(&full.snapshot.snapshot_id),
                message_id: internal_id,
                bytes: 8,
                sha256: digest("internal"),
            })?,
            ..candidate_ref.clone()
        };
        assert!(
            store
                .read_history_content(context, internal_ref)
                .await
                .is_err()
        );

        store.database().transaction_blocking(None, |transaction| {
            // Mirror the persisted final-body transition to test the store's
            // read contract independent of the product terminal writer.
            transaction
                .execute(
                    "UPDATE echo_agent_message
                     SET published_turn_id = 'turn', published_root_turn_id = 'root',
                         published_stream_id = 'stream', published_sequence = ?2,
                         native_settled = 1, settled_sequence = ?3, final_body_confirmed = 1,
                         confirmed_turn_id = 'turn', dialogue_visible = 1 WHERE id = ?1",
                    params![
                        pending_id,
                        echo_agent::sqlite::encode_sequence(1).as_slice(),
                        echo_agent::sqlite::encode_sequence(2).as_slice()
                    ],
                )
                .map_err(sql_error)?;
            transaction
                .execute(
                    "UPDATE echo_agent_conversation SET history_generation = 'revised'
                     WHERE conversation_id = 'chat'",
                    [],
                )
                .map_err(sql_error)?;
            Ok(())
        })?;
        assert!(
            store
                .read_history_content(context, candidate_ref)
                .await
                .is_err()
        );
        let visible = store
            .get_dialogue_history_page(context, request(10), false)
            .await?;
        assert_eq!(visible.messages[0].content.as_deref(), Some("candidate"));
        Ok(())
    }
}
