//! ConversationStore entry points for the application-owned transcript.

use echo_agent::{
    llm::types::MessageContent,
    memory::{
        Conversation, ConversationFilter, ConversationMeta, ConversationProjectionAuthority,
        ConversationProjectionCapability, ConversationProjectionEpochReceipt,
        ConversationProjectionEpochStatus, ConversationProjectionLifecycle, ConversationStore,
        EnsureConversationProjectionRequest, ManagedConversationDelete,
        ManagedConversationDeleteReceipt, ManagedConversationDeleteStatus,
        ManagedConversationImport, ManagedConversationImportLocator,
        ManagedConversationMetadataUpdate, ManagedConversationMetadataUpdateReceipt,
        ManagedConversationMetadataUpdateStatus, NewConversation, PersistenceCallCapability,
        StoreHistoryContentChunk, StoreHistoryContentRequest, StoreHistoryMetadataNodes,
        StoreHistoryMetadataNodesRequest, StoreHistoryMetadataPage,
        StoreHistoryMetadataPageRequest, StoreHistoryPage, StoreHistoryPageRequest,
        StoreHistoryPartPage, StoreHistoryPartPageRequest, StoreHistorySnapshot,
        StoreHistoryToolCallPage, StoreHistoryToolCallPageRequest,
        TranscriptProjectionApplyReceipt, TranscriptProjectionApplyStatus,
        TranscriptProjectionBatch, TranscriptProjectionConflictKind,
        managed_import_projection_digests,
    },
    sqlite::{CODEC_TEXT, rusqlite},
};
use futures::future::BoxFuture;
use serde::Deserialize;

use super::{
    Connection, MESSAGE_CODEC, MemoryError, OptionalExtension, PersistenceCallContext,
    PreparedMessage, StorageResult, StoredMessage, Transaction, TranscriptStore, params,
    read_payload, read_record_columns, serialization_error, sql_error,
};

const DETAILS: &str = "SELECT id, conversation_id, user_id, agent_type, title, summary,
    compressed_before_id, created_at, updated_at FROM echo_agent_conversation";

const SEARCH_BODY_VISIBLE: &str = "
    m.internal_display = 0
    AND (m.body_requires_confirmation = 0 OR m.final_body_confirmed = 1)";

const SEARCH_UNPROJECTED_BODY: &str = "
    m.stored_envelope = 0
    AND m.inline_text IS NULL AND m.text_content_id IS NULL";

#[path = "history.rs"]
mod history;
pub(super) use history::prepare_native_history_header;

impl TranscriptStore {
    pub(crate) async fn history_activity_bundle_holder(
        &self,
        context: PersistenceCallContext,
        conversation: &str,
        snapshot: &str,
        bundle_digest: &str,
    ) -> StorageResult<Option<String>> {
        history::activity_bundle_holder(
            self,
            context,
            conversation.into(),
            snapshot.into(),
            bundle_digest.into(),
        )
        .await
    }

    pub(crate) async fn history_has_owned_resource(
        &self,
        context: PersistenceCallContext,
        conversation: &str,
        snapshot: &str,
        id: &str,
    ) -> StorageResult<bool> {
        history::has_owned_resource(
            self,
            context,
            conversation.into(),
            snapshot.into(),
            id.into(),
        )
        .await
    }

    pub(crate) async fn history_part_predecessor(
        &self,
        context: PersistenceCallContext,
        request: StoreHistoryPartPageRequest,
        position: u64,
        eligible: Option<Vec<(echo_agent::agent::AssistantPhase, bool)>>,
    ) -> StorageResult<Option<echo_agent::memory::StoreHistoryPartHeader>> {
        history::part_predecessor(self, context, request, position, eligible).await
    }
}

fn read_conversation(connection: &Connection, id: &str) -> StorageResult<Option<Conversation>> {
    let sql = format!("{DETAILS} WHERE conversation_id = ?1 AND deleted = 0");
    Ok(connection
        .query_row(&sql, [id], |row| {
            Ok(Conversation {
                id: row.get(0)?,
                conversation_id: row.get(1)?,
                user_id: row.get(2)?,
                agent_type: row.get(3)?,
                title: row.get(4)?,
                summary: row.get(5)?,
                compressed_before_id: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })
        .optional()
        .map_err(sql_error)?)
}

fn create(
    transaction: &Transaction<'_>,
    conversation: &NewConversation,
) -> StorageResult<Conversation> {
    if conversation.conversation_id.trim().is_empty() {
        return Err(MemoryError::Unsupported("conversation id is empty".into()).into());
    }
    transaction.execute(
        "INSERT INTO echo_agent_conversation(conversation_id, epoch, user_id, agent_type, title)
         VALUES (?1, 1, ?2, ?3, ?4)",
        params![conversation.conversation_id, conversation.user_id, conversation.agent_type, conversation.title],
    ).map_err(sql_error)?;
    read_conversation(transaction, &conversation.conversation_id)?
        .ok_or_else(|| MemoryError::NotFound(conversation.conversation_id.clone()).into())
}

fn list(
    connection: &Connection,
    filter: ConversationFilter,
    include_counts: bool,
) -> StorageResult<Vec<ConversationMeta>> {
    let limit = i64::try_from(filter.limit.unwrap_or(100))
        .map_err(|_| invalid("invalid conversation limit"))?;
    let offset = i64::try_from(filter.offset.unwrap_or(0))
        .map_err(|_| invalid("invalid conversation offset"))?;
    let mut statement = connection
        .prepare_cached(
            "SELECT id, conversation_id, user_id, title, created_at, updated_at,
                CASE WHEN ?5 THEN head + 1 ELSE 0 END
         FROM echo_agent_conversation
         WHERE deleted = 0 AND (?1 IS NULL OR user_id = ?1) AND (?2 IS NULL OR agent_type = ?2)
         ORDER BY updated_at DESC, conversation_id DESC LIMIT ?3 OFFSET ?4",
        )
        .map_err(sql_error)?;
    let rows = statement
        .query_map(
            params![
                filter.user_id,
                filter.agent_type,
                limit,
                offset,
                include_counts
            ],
            read_meta,
        )
        .map_err(sql_error)?;
    Ok(rows.collect::<Result<Vec<_>, _>>().map_err(sql_error)?)
}

fn read_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConversationMeta> {
    Ok(ConversationMeta {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        user_id: row.get(2)?,
        title: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        message_count: read_count(row, 6)?,
    })
}

fn search(
    connection: &Connection,
    query: &str,
    limit: usize,
    include_counts: bool,
) -> StorageResult<Vec<ConversationMeta>> {
    i64::try_from(limit).map_err(|_| invalid("invalid conversation search limit"))?;
    if limit == 0 {
        return Ok(Vec::new());
    }
    let pattern = format!("%{query}%");
    // Keep the body match and its fallback on the same read snapshot.
    // Visibility receipts store unsigned epochs as eight big-endian bytes.
    let snapshot = connection.unchecked_transaction().map_err(sql_error)?;
    let sql = format!(
        "SELECT id, conversation_id, user_id, title, created_at, updated_at, message_count,
                epoch, direct_match
         FROM (
             SELECT c.id, c.conversation_id, c.user_id, c.title, c.created_at, c.updated_at,
                    CASE WHEN ?3 THEN c.head + 1 ELSE 0 END AS message_count, c.epoch,
                    CASE
                        WHEN c.title LIKE ?1 THEN 1
                        WHEN v.transfer_content_id IS NOT NULL OR EXISTS (
                            SELECT 1 FROM echo_agent_internal_turn_receipt p
                            WHERE p.conversation_id = c.conversation_id
                              AND p.epoch = unhex(printf('%016x', c.epoch)) AND p.settled = 0
                        ) THEN NULL
                        WHEN EXISTS (
                            SELECT 1 FROM echo_agent_message m
                            LEFT JOIN echo_agent_content_blob b
                              ON b.content_id = m.text_content_id AND b.codec = ?2
                            WHERE m.conversation_id = c.conversation_id AND m.epoch = c.epoch
                              AND {SEARCH_BODY_VISIBLE}
                              AND (m.inline_text LIKE ?1 OR CAST(b.payload AS TEXT) LIKE ?1)
                        ) THEN 1
                        WHEN EXISTS (
                            SELECT 1 FROM echo_agent_message m
                            WHERE m.conversation_id = c.conversation_id AND m.epoch = c.epoch
                              AND {SEARCH_BODY_VISIBLE} AND {SEARCH_UNPROJECTED_BODY}
                        ) THEN 0
                    END AS direct_match
             FROM echo_agent_conversation c
             LEFT JOIN echo_agent_conversation_visibility v USING (conversation_id)
             WHERE c.deleted = 0
         )
         WHERE direct_match IS NOT NULL
         ORDER BY updated_at DESC, conversation_id DESC"
    );
    let mut candidates = snapshot.prepare_cached(&sql).map_err(sql_error)?;
    let rows = candidates
        .query_map(params![pattern, CODEC_TEXT, include_counts], |row| {
            Ok((
                read_meta(row)?,
                row.get::<_, i64>(7)?,
                row.get::<_, bool>(8)?,
            ))
        })
        .map_err(sql_error)?;
    let mut results = Vec::new();
    for row in rows {
        let (meta, epoch, direct_match) = row.map_err(sql_error)?;
        if direct_match
            || search_unprojected_bodies(&snapshot, &meta.conversation_id, epoch, &pattern)?
        {
            results.push(meta);
            if results.len() == limit {
                break;
            }
        }
    }
    Ok(results)
}

fn search_unprojected_bodies(
    connection: &Connection,
    conversation: &str,
    epoch: i64,
    pattern: &str,
) -> StorageResult<bool> {
    // Stored transcript rows keep the original text projection, including
    // an explicit absence. Directly appended typed Parts can need projection.
    #[derive(Deserialize)]
    struct PackedBody {
        message: SearchBody,
    }
    #[derive(Deserialize)]
    struct SearchBody {
        content: Option<MessageContent>,
    }
    let sql = format!(
        "SELECT m.inline_payload, m.content_id FROM echo_agent_message m
         WHERE m.conversation_id = ?1 AND m.epoch = ?2
           AND {SEARCH_BODY_VISIBLE} AND {SEARCH_UNPROJECTED_BODY}"
    );
    let mut statement = connection.prepare_cached(&sql).map_err(sql_error)?;
    let mut rows = statement
        .query(params![conversation, epoch])
        .map_err(sql_error)?;
    let mut like = connection
        .prepare_cached("SELECT ?1 LIKE ?2")
        .map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        let payload = read_payload(
            connection,
            row.get(0).map_err(sql_error)?,
            row.get(1).map_err(sql_error)?,
            MESSAGE_CODEC,
        )?;
        let body: PackedBody = serde_json::from_slice(&payload).map_err(serialization_error)?;
        if let Some(text) = body.message.content.and_then(|content| content.as_text())
            && like
                .query_row(params![text, pattern], |row| row.get::<_, bool>(0))
                .map_err(sql_error)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_count(
    row: &echo_agent::sqlite::rusqlite::Row<'_>,
    column: usize,
) -> echo_agent::sqlite::rusqlite::Result<usize> {
    let count: i64 = row.get(column)?;
    usize::try_from(count)
        .map_err(|_| echo_agent::sqlite::rusqlite::Error::IntegralValueOutOfRange(column, count))
}

fn authority(
    connection: &Connection,
    id: &str,
) -> StorageResult<Option<ConversationProjectionAuthority>> {
    Ok(connection
        .query_row(
            "SELECT epoch, projection_revision, deleted, COALESCE(last_deleted_epoch - 1, 0)
             FROM echo_agent_conversation
         WHERE conversation_id = ?1 AND projection_revision > 0",
            [id],
            |row| {
                let deleted: bool = row.get(2)?;
                let epoch: i64 = row.get(0)?;
                let revision: i64 = row.get(1)?;
                Ok(ConversationProjectionAuthority {
                    conversation_id: id.to_owned(),
                    epoch: epoch as u64,
                    revision: revision as u64,
                    lifecycle: if deleted {
                        ConversationProjectionLifecycle::Deleted
                    } else {
                        ConversationProjectionLifecycle::Live
                    },
                    delete_receipt_retention_floor_epoch: row.get::<_, i64>(3)? as u64,
                })
            },
        )
        .optional()
        .map_err(sql_error)?)
}

fn invalid(message: &str) -> MemoryError {
    MemoryError::SerializationError(message.into())
}

pub(super) fn retire(tx: &Transaction<'_>, id: &str, epoch: i64) -> StorageResult<bool> {
    let revision: Option<i64> = tx
        .query_row(
            "SELECT projection_revision FROM echo_agent_conversation
         WHERE conversation_id = ?1 AND epoch = ?2 AND deleted = 0",
            params![id, epoch],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    let Some(revision) = revision else {
        return Ok(false);
    };
    let revision = revision
        .checked_add(1)
        .ok_or_else(|| invalid("conversation revision exhausted"))?;
    tx.execute(
        "UPDATE echo_agent_conversation SET deleted = 1, head = -1, current_operation = NULL,
             import_locator = NULL,
             projection_revision = ?3, last_deleted_epoch = epoch, summary = NULL,
             compressed_before_id = NULL, updated_at = datetime('now', 'localtime')
         WHERE conversation_id = ?1 AND epoch = ?2",
        params![id, epoch, revision],
    )
    .map_err(sql_error)?;
    super::runtime::evict_conversation_checkpoints(tx, id, epoch)?;
    tx.execute(
        "DELETE FROM echo_agent_message WHERE conversation_id = ?1 AND epoch = ?2",
        params![id, epoch],
    )
    .map_err(sql_error)?;
    Ok(true)
}

fn delete_managed(
    tx: &Transaction<'_>,
    request: ManagedConversationDelete,
) -> StorageResult<ManagedConversationDeleteReceipt> {
    use ManagedConversationDeleteStatus as Status;
    request.validate()?;
    let id = &request.conversation_id;
    let mut state = authority(tx, id)?.ok_or_else(|| MemoryError::NotFound(id.clone()))?;
    let last_deleted: Option<i64> = tx
        .query_row(
            "SELECT last_deleted_epoch FROM echo_agent_conversation WHERE conversation_id = ?1",
            [id],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let epoch =
        i64::try_from(request.expected_epoch).map_err(|_| invalid("invalid delete epoch"))?;
    let status = if last_deleted == Some(epoch) {
        Status::AlreadyDeleted
    } else if request.expected_epoch <= state.delete_receipt_retention_floor_epoch {
        Status::ReceiptExpired
    } else if retire(tx, id, epoch)? {
        state = authority(tx, id)?.ok_or_else(|| invalid("missing conversation tombstone"))?;
        Status::Deleted
    } else {
        Status::EpochConflict
    };
    Ok(ManagedConversationDeleteReceipt {
        operation_id: request.operation_id,
        payload_digest: request.payload_digest,
        deleted_epoch: request.expected_epoch,
        retention_floor_epoch: state.delete_receipt_retention_floor_epoch,
        status,
    })
}

fn update_managed(
    tx: &Transaction<'_>,
    request: ManagedConversationMetadataUpdate,
) -> StorageResult<ManagedConversationMetadataUpdateReceipt> {
    use ManagedConversationMetadataUpdateStatus as Status;
    request.validate()?;
    let id = &request.conversation_id;
    let mut state = authority(tx, id)?.ok_or_else(|| MemoryError::NotFound(id.clone()))?;
    let current: Option<String> = tx
        .query_row(
            "SELECT current_operation FROM echo_agent_conversation WHERE conversation_id = ?1",
            [id],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let status = if state.epoch != request.expected_epoch
        || state.lifecycle != ConversationProjectionLifecycle::Live
    {
        Status::EpochConflict
    } else if current.as_deref() == Some(request.operation_id.as_str()) {
        Status::AlreadyUpdated
    } else if state.revision != request.expected_revision {
        Status::RevisionConflict
    } else {
        if let Some(boundary) = request.compressed_before_id {
            let belongs: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM echo_agent_message WHERE conversation_id = ?1 AND id = ?2)",
                params![id, boundary], |row| row.get(0),
            ).map_err(sql_error)?;
            if !belongs {
                return Err(MemoryError::NotFound(format!(
                    "conversation compression boundary: {boundary}"
                ))
                .into());
            }
        }
        let revision = i64::try_from(state.revision)
            .ok()
            .and_then(|revision| revision.checked_add(1))
            .ok_or_else(|| invalid("conversation revision exhausted"))?;
        tx.execute(
            "UPDATE echo_agent_conversation SET title = COALESCE(?2, title), summary = COALESCE(?3, summary),
                 compressed_before_id = COALESCE(?4, compressed_before_id), projection_revision = ?5,
                 current_operation = ?6, updated_at = datetime('now', 'localtime')
             WHERE conversation_id = ?1",
            params![id, request.title, request.summary, request.compressed_before_id, revision, request.operation_id],
        ).map_err(sql_error)?;
        state.revision = revision as u64;
        Status::Updated
    };
    Ok(ManagedConversationMetadataUpdateReceipt {
        operation_id: request.operation_id,
        payload_digest: request.payload_digest,
        authority: state,
        status,
    })
}

use TranscriptProjectionApplyStatus as ApplyStatus;
use TranscriptProjectionConflictKind as ConflictKind;

fn import_locator(
    connection: &Connection,
    id: &str,
) -> StorageResult<Option<ManagedConversationImportLocator>> {
    let raw: Option<String> = connection
        .query_row(
            "SELECT import_locator FROM echo_agent_conversation
         WHERE conversation_id = ?1 AND deleted = 0",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?
        .flatten();
    raw.map(|raw| {
        let locator: ManagedConversationImportLocator =
            serde_json::from_str(&raw).map_err(super::serialization_error)?;
        if locator.conversation_id != id {
            return Err(invalid("managed import locator belongs to another conversation").into());
        }
        Ok(locator)
    })
    .transpose()
}

fn import_managed(
    tx: &Transaction<'_>,
    request: ManagedConversationImport,
) -> StorageResult<TranscriptProjectionApplyReceipt> {
    request.validate()?;
    let id = request.conversation_id.as_str();
    let mut state = authority(tx, id)?.ok_or_else(|| MemoryError::NotFound(id.into()))?;
    let receipt = |authority, status| TranscriptProjectionApplyReceipt {
        operation_id: request.operation_id.clone(),
        payload_digest: request.payload_digest.clone(),
        authority,
        status,
    };
    if let Some(locator) = import_locator(tx, id)?
        && locator.matches(&request)
        && state.epoch == locator.applied_epoch
    {
        state.revision = locator.applied_revision;
        return Ok(receipt(state, ApplyStatus::AlreadyApplied));
    }
    if request.generation_id.is_none()
        && state.lifecycle == ConversationProjectionLifecycle::Live
        && request.expected_epoch.checked_add(1) == Some(state.epoch)
    {
        let operation: Option<String> = tx
            .query_row(
                "SELECT current_operation FROM echo_agent_conversation WHERE conversation_id = ?1",
                [id],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        if operation.as_deref() == Some(request.operation_id.as_str()) {
            return Ok(receipt(state, ApplyStatus::AlreadyApplied));
        }
    }
    if state.epoch != request.expected_epoch
        || state.lifecycle != ConversationProjectionLifecycle::Live
    {
        let status = ApplyStatus::Fenced {
            current_epoch: state.epoch,
            lifecycle: state.lifecycle,
        };
        return Ok(receipt(state, status));
    }
    if state.revision != request.expected_revision {
        let status = ApplyStatus::Conflict {
            current_epoch: state.epoch,
            current_revision: state.revision,
            kind: ConflictKind::Revision,
        };
        return Ok(receipt(state, status));
    }

    let next_epoch = i64::try_from(state.epoch)
        .ok()
        .and_then(|epoch| epoch.checked_add(1))
        .ok_or_else(|| invalid("conversation epoch exhausted"))?;
    let next_revision = i64::try_from(state.revision)
        .ok()
        .and_then(|revision| revision.checked_add(1))
        .ok_or_else(|| invalid("conversation revision exhausted"))?;
    let digests = if request.generation_id.is_some() {
        managed_import_projection_digests(id, &request.messages)?;
        request.ordinal_digests()?
    } else {
        Vec::new()
    };
    let old_epoch = state.epoch as i64;
    state.epoch = next_epoch as u64;
    state.revision = next_revision as u64;
    let locator = ManagedConversationImportLocator::from_applied(&request, &state)?
        .map(|locator| serde_json::to_string(&locator))
        .transpose()
        .map_err(super::serialization_error)?;
    super::runtime::detach_import_checkpoint_messages(tx, id, old_epoch, super::load_message)?;
    tx.execute(
        "DELETE FROM echo_agent_message WHERE conversation_id = ?1 AND epoch = ?2",
        params![id, old_epoch],
    )
    .map_err(sql_error)?;
    tx.execute(
        "UPDATE echo_agent_conversation SET epoch = ?2, projection_revision = ?3,
             current_operation = ?4, import_locator = ?5, head = -1, summary = NULL,
             compressed_before_id = NULL, history_generation = lower(hex(randomblob(16))),
             updated_at = datetime('now', 'localtime')
         WHERE conversation_id = ?1",
        params![id, next_epoch, next_revision, request.operation_id, locator],
    )
    .map_err(sql_error)?;
    for (ordinal, message) in request.messages.iter().enumerate() {
        let ordinal = i64::try_from(ordinal).map_err(|_| invalid("import ordinal exhausted"))?;
        let key = request.generation_id.as_ref().map_or_else(
            || format!("import:{ordinal}"),
            |generation| super::projection_message_key(generation, ordinal as u64),
        );
        let row = PreparedMessage::stored(message)?.append(tx, id, next_epoch, &key)?;
        if let Some(generation) = &request.generation_id {
            tx.execute(
                "UPDATE echo_agent_message
                 SET generation_id = ?2, generation_ordinal = ?3, projection_digest = ?4
                 WHERE id = ?1",
                params![row, generation, ordinal, digests[ordinal as usize]],
            )
            .map_err(sql_error)?;
        }
    }
    Ok(receipt(state, ApplyStatus::Applied))
}

fn receipt(
    batch: &TranscriptProjectionBatch,
    authority: ConversationProjectionAuthority,
    status: ApplyStatus,
) -> TranscriptProjectionApplyReceipt {
    TranscriptProjectionApplyReceipt {
        operation_id: batch.operation_id.clone(),
        payload_digest: batch.payload_digest.clone(),
        authority,
        status,
    }
}

pub(super) fn lookup_projection(
    transaction: &Transaction<'_>,
    batch: &TranscriptProjectionBatch,
) -> StorageResult<Option<TranscriptProjectionApplyReceipt>> {
    batch.validate()?;
    let Some(state) = authority(transaction, &batch.conversation_id)? else {
        return Ok(None);
    };
    if state.epoch != batch.conversation_epoch
        || state.lifecycle != ConversationProjectionLifecycle::Live
    {
        return Ok(None);
    }
    let operation: Option<String> = transaction
        .query_row(
            "SELECT current_operation FROM echo_agent_conversation WHERE conversation_id = ?1",
            [&batch.conversation_id],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if operation.as_deref() != Some(batch.operation_id.as_str()) {
        return Ok(None);
    }
    for item in &batch.items {
        let digest: Option<String> = transaction.query_row(
            "SELECT projection_digest FROM echo_agent_message
             WHERE conversation_id = ?1 AND epoch = ?2 AND generation_id = ?3 AND generation_ordinal = ?4",
            params![batch.conversation_id, state.epoch as i64, batch.generation_id, item.ordinal as i64],
            |row| row.get(0),
        ).optional().map_err(sql_error)?.flatten();
        if digest.as_deref() != Some(item.digest.as_str()) {
            return Err(
                invalid("committed projection digest disagrees with its transcript").into(),
            );
        }
    }
    Ok(Some(receipt(batch, state, ApplyStatus::AlreadyApplied)))
}

pub(super) fn append_projection(
    transaction: &Transaction<'_>,
    batch: TranscriptProjectionBatch,
    context: Option<PersistenceCallContext>,
) -> StorageResult<TranscriptProjectionApplyReceipt> {
    batch.validate()?;
    if let Some(context) = context {
        context.ensure_not_expired()?;
    }
    let mut state = authority(transaction, &batch.conversation_id)?
        .ok_or_else(|| MemoryError::NotFound(batch.conversation_id.clone()))?;
    if state.epoch != batch.conversation_epoch
        || state.lifecycle != ConversationProjectionLifecycle::Live
    {
        let status = ApplyStatus::Fenced {
            current_epoch: state.epoch,
            lifecycle: state.lifecycle,
        };
        return Ok(receipt(&batch, state, status));
    }
    if let Some(already) = lookup_projection(transaction, &batch)? {
        return Ok(already);
    }
    let epoch = state.epoch as i64;
    let frontier: i64 = transaction
        .query_row(
            "SELECT COALESCE(MAX(generation_ordinal) + 1, 0) FROM echo_agent_message
         WHERE conversation_id = ?1 AND epoch = ?2 AND generation_id = ?3",
            params![batch.conversation_id, epoch, batch.generation_id],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if batch
        .items
        .first()
        .is_none_or(|item| item.ordinal != frontier as u64)
    {
        let status = ApplyStatus::Conflict {
            current_epoch: state.epoch,
            current_revision: state.revision,
            kind: ConflictKind::OrdinalDigest,
        };
        return Ok(receipt(&batch, state, status));
    }
    let revision = i64::try_from(state.revision)
        .ok()
        .and_then(|rev| rev.checked_add(1))
        .ok_or_else(|| invalid("conversation revision exhausted"))?;
    for item in &batch.items {
        let key = super::projection_message_key(&batch.generation_id, item.ordinal);
        let id = PreparedMessage::stored(&item.message)?.append(
            transaction,
            &batch.conversation_id,
            epoch,
            &key,
        )?;
        transaction.execute(
            "UPDATE echo_agent_message SET generation_id = ?2, generation_ordinal = ?3, projection_digest = ?4
             WHERE id = ?1",
            params![id, batch.generation_id, item.ordinal as i64, item.digest],
        ).map_err(sql_error)?;
    }
    transaction
        .execute(
            "UPDATE echo_agent_conversation SET projection_revision = ?2, current_operation = ?3
         WHERE conversation_id = ?1",
            params![batch.conversation_id, revision, batch.operation_id],
        )
        .map_err(sql_error)?;
    state.revision = revision as u64;
    Ok(receipt(&batch, state, ApplyStatus::Applied))
}

fn ensure_epoch(
    transaction: &Transaction<'_>,
    request: EnsureConversationProjectionRequest,
) -> StorageResult<ConversationProjectionEpochReceipt> {
    use ConversationProjectionEpochStatus as Status;
    let id = &request.conversation.conversation_id;
    let expected = request.expected_tombstone_epoch;
    let before = authority(transaction, id)?;
    let (state, status) = if let Some(state) = before {
        let status = match (state.lifecycle, expected) {
            (ConversationProjectionLifecycle::Live, None) => Status::Existing,
            (ConversationProjectionLifecycle::Deleted, None) => Status::Tombstoned,
            (ConversationProjectionLifecycle::Deleted, Some(epoch)) if epoch == state.epoch => {
                let epoch = i64::try_from(epoch)
                    .ok()
                    .and_then(|value| value.checked_add(1))
                    .ok_or_else(|| invalid("conversation epoch exhausted"))?;
                transaction.execute(
                    "UPDATE echo_agent_conversation SET deleted = 0, epoch = ?2,
                         projection_revision = projection_revision + 1, current_operation = NULL,
                         history_generation = lower(hex(randomblob(16))), user_id = ?3, agent_type = ?4,
                         title = ?5, summary = NULL, compressed_before_id = NULL,
                         created_at = datetime('now', 'localtime'), updated_at = datetime('now', 'localtime')
                     WHERE conversation_id = ?1",
                    params![id, epoch, request.conversation.user_id, request.conversation.agent_type, request.conversation.title],
                ).map_err(sql_error)?;
                Status::Recreated
            }
            _ => Status::EpochConflict,
        };
        (
            authority(transaction, id)?
                .ok_or_else(|| invalid("conversation authority disappeared"))?,
            status,
        )
    } else {
        let existing = read_conversation(transaction, id)?.is_some();
        if expected.is_some() {
            return Ok(ConversationProjectionEpochReceipt {
                authority: ConversationProjectionAuthority {
                    conversation_id: id.clone(),
                    epoch: 1,
                    revision: 1,
                    lifecycle: ConversationProjectionLifecycle::Live,
                    delete_receipt_retention_floor_epoch: 0,
                },
                status: Status::EpochConflict,
            });
        }
        if !existing {
            create(transaction, &request.conversation)?;
        }
        transaction.execute("UPDATE echo_agent_conversation SET projection_revision = 1 WHERE conversation_id = ?1", [id]).map_err(sql_error)?;
        (
            authority(transaction, id)?
                .ok_or_else(|| invalid("conversation authority disappeared"))?,
            if existing {
                Status::AdoptedLegacy
            } else {
                Status::Created
            },
        )
    };
    Ok(ConversationProjectionEpochReceipt {
        authority: state,
        status,
    })
}

impl ConversationStore for TranscriptStore {
    fn merge_assistant_deltas(&self) -> bool {
        true
    }

    fn projection_capability(&self) -> ConversationProjectionCapability {
        ConversationProjectionCapability::AtomicV1
    }

    fn persistence_call_capability(&self) -> PersistenceCallCapability {
        PersistenceCallCapability::AbsoluteDeadlineV1
    }

    fn transaction_participant(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        Some(&self.1)
    }

    fn get_history_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryPageRequest,
    ) -> BoxFuture<'a, StorageResult<StoreHistoryPage>> {
        history::page(self, context, request, history::Selection::Full)
    }

    fn get_dialogue_history_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryPageRequest,
        include_internal: bool,
    ) -> BoxFuture<'a, StorageResult<StoreHistoryPage>> {
        let selection = if include_internal {
            history::Selection::InternalDialogue
        } else {
            history::Selection::Dialogue
        };
        history::page(self, context, request, selection)
    }

    fn get_history_message<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryPageRequest,
        message_id: i64,
    ) -> BoxFuture<'a, StorageResult<StoreHistoryPage>> {
        history::page(
            self,
            context,
            request,
            history::Selection::Message(message_id),
        )
    }

    fn get_history_part_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryPartPageRequest,
    ) -> BoxFuture<'a, StorageResult<StoreHistoryPartPage>> {
        history::part_page(self, context, request)
    }

    fn get_history_tool_call_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryToolCallPageRequest,
    ) -> BoxFuture<'a, StorageResult<StoreHistoryToolCallPage>> {
        history::tool_page(self, context, request)
    }

    fn get_history_metadata_nodes<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryMetadataNodesRequest,
    ) -> BoxFuture<'a, StorageResult<StoreHistoryMetadataNodes>> {
        history::metadata_nodes(self, context, request)
    }

    fn get_history_metadata_page<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryMetadataPageRequest,
    ) -> BoxFuture<'a, StorageResult<StoreHistoryMetadataPage>> {
        history::metadata_page(self, context, request)
    }

    fn validate_history_snapshot<'a>(
        &'a self,
        context: PersistenceCallContext,
        conversation_id: &'a str,
        snapshot: &'a str,
    ) -> BoxFuture<'a, StorageResult<StoreHistorySnapshot>> {
        history::validate(self, context, conversation_id, snapshot)
    }

    fn read_history_content<'a>(
        &'a self,
        context: PersistenceCallContext,
        request: StoreHistoryContentRequest,
    ) -> BoxFuture<'a, StorageResult<StoreHistoryContentChunk>> {
        history::content(self, context, request)
    }

    fn create_conversation(
        &self,
        conversation: NewConversation,
    ) -> BoxFuture<'_, StorageResult<Conversation>> {
        Box::pin(
            self.0
                .transaction(None, move |tx| create(tx, &conversation)),
        )
    }

    fn ensure_conversation(
        &self,
        conversation: NewConversation,
    ) -> BoxFuture<'_, StorageResult<Conversation>> {
        Box::pin(self.0.transaction(None, move |tx| {
            match read_conversation(tx, &conversation.conversation_id)? {
                Some(current) => Ok(current),
                None => create(tx, &conversation),
            }
        }))
    }

    fn get_conversation<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, StorageResult<Option<Conversation>>> {
        let id = id.to_owned();
        Box::pin(
            self.0
                .read(None, move |connection| read_conversation(connection, &id)),
        )
    }

    fn list_conversations(
        &self,
        filter: ConversationFilter,
    ) -> BoxFuture<'_, StorageResult<Vec<ConversationMeta>>> {
        Box::pin(
            self.0
                .read(None, move |connection| list(connection, filter, true)),
        )
    }

    fn list_conversation_summaries(
        &self,
        filter: ConversationFilter,
    ) -> BoxFuture<'_, StorageResult<Vec<ConversationMeta>>> {
        Box::pin(
            self.0
                .read(None, move |connection| list(connection, filter, false)),
        )
    }

    fn search_conversation_summaries<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, StorageResult<Vec<ConversationMeta>>> {
        let query = query.to_owned();
        Box::pin(self.0.read(None, move |connection| {
            search(connection, &query, limit, false)
        }))
    }

    fn search_conversations<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, StorageResult<Vec<ConversationMeta>>> {
        let query = query.to_owned();
        Box::pin(self.0.read(None, move |connection| {
            search(connection, &query, limit, true)
        }))
    }

    fn update_conversation<'a>(
        &'a self,
        id: &'a str,
        title: Option<&'a str>,
        summary: Option<&'a str>,
        before: Option<i64>,
    ) -> BoxFuture<'a, StorageResult<()>> {
        let (id, title, summary) = (
            id.to_owned(),
            title.map(str::to_owned),
            summary.map(str::to_owned),
        );
        Box::pin(self.0.transaction(None, move |tx| {
            require_unmanaged(tx, &id)?;
            tx.execute(
                "UPDATE echo_agent_conversation SET title = COALESCE(?2, title),
                     summary = COALESCE(?3, summary), compressed_before_id = COALESCE(?4, compressed_before_id),
                     updated_at = datetime('now', 'localtime')
                 WHERE conversation_id = ?1 AND deleted = 0",
                params![id, title, summary, before],
            ).map_err(sql_error)?;
            Ok(())
        }))
    }

    fn delete_conversation<'a>(&'a self, id: &'a str) -> BoxFuture<'a, StorageResult<()>> {
        let id = id.to_owned();
        Box::pin(self.0.transaction(None, move |tx| {
            require_unmanaged(tx, &id)?;
            tx.execute(
                "DELETE FROM echo_agent_im_output WHERE conversation_id = ?1",
                [&id],
            )
            .map_err(sql_error)?;
            tx.execute(
                "DELETE FROM echo_agent_conversation WHERE conversation_id = ?1",
                [&id],
            )
            .map_err(sql_error)?;
            Ok(())
        }))
    }

    fn save_messages<'a>(
        &'a self,
        id: &'a str,
        messages: &'a [StoredMessage],
    ) -> BoxFuture<'a, StorageResult<()>> {
        Box::pin(async move {
            let records = messages
                .iter()
                .map(|message| {
                    if message.conversation_id != id {
                        return Err(
                            invalid("transcript message belongs to another conversation").into(),
                        );
                    }
                    PreparedMessage::stored(message)
                })
                .collect::<StorageResult<Vec<_>>>()?;
            let id = id.to_owned();
            self.0.transaction(None, move |tx| {
                require_unmanaged(tx, &id)?;
                let epoch: i64 = tx.query_row(
                    "SELECT epoch FROM echo_agent_conversation WHERE conversation_id = ?1 AND deleted = 0",
                    [&id], |row| row.get(0),
                ).map_err(sql_error)?;
                tx.execute("DELETE FROM echo_agent_message WHERE conversation_id = ?1 AND epoch = ?2", params![id, epoch]).map_err(sql_error)?;
                tx.execute(
                    "UPDATE echo_agent_conversation SET head = -1, compressed_before_id = NULL,
                         history_generation = lower(hex(randomblob(16))), updated_at = datetime('now', 'localtime')
                     WHERE conversation_id = ?1",
                    [&id],
                ).map_err(sql_error)?;
                for (index, record) in records.iter().enumerate() {
                    record.append(tx, &id, epoch, &format!("replacement:{index}"))?;
                }
                Ok(())
            }).await
        })
    }

    fn get_messages<'a>(&'a self, id: &'a str) -> BoxFuture<'a, StorageResult<Vec<StoredMessage>>> {
        let id = id.to_owned();
        Box::pin(self.0.read(None, move |connection| {
            let snapshot = connection.unchecked_transaction().map_err(sql_error)?;
            let mut statement = snapshot.prepare(
                "SELECT m.id, m.inline_text, m.text_content_id, m.inline_payload, m.content_id,
                        m.stored_envelope, m.conversation_id, m.role, m.created_at
                 FROM echo_agent_message m JOIN echo_agent_conversation c USING (conversation_id, epoch)
                 WHERE m.conversation_id = ?1 AND c.deleted = 0 ORDER BY m.canonical_ordinal",
            ).map_err(sql_error)?;
            let rows = statement.query_map([id], read_record_columns).map_err(sql_error)?;
            rows.map(|row| row.map_err(sql_error)?.into_stored(&snapshot)).collect()
        }))
    }

    fn count_messages<'a>(&'a self, id: &'a str) -> BoxFuture<'a, StorageResult<usize>> {
        let id = id.to_owned();
        Box::pin(self.0.read(None, move |connection| {
            Ok(connection.query_row(
                "SELECT head + 1 FROM echo_agent_conversation WHERE conversation_id = ?1 AND deleted = 0",
                [id], |row| read_count(row, 0),
            ).optional().map_err(sql_error)?.unwrap_or(0))
        }))
    }

    fn ensure_projection_epoch(
        &self,
        request: EnsureConversationProjectionRequest,
    ) -> BoxFuture<'_, StorageResult<ConversationProjectionEpochReceipt>> {
        self.ensure_projection_epoch_inner(None, request)
    }

    fn ensure_projection_epoch_with_context(
        &self,
        context: PersistenceCallContext,
        request: EnsureConversationProjectionRequest,
    ) -> BoxFuture<'_, StorageResult<ConversationProjectionEpochReceipt>> {
        self.ensure_projection_epoch_inner(Some(context), request)
    }

    fn get_projection_authority<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, StorageResult<Option<ConversationProjectionAuthority>>> {
        self.projection_authority_inner(None, id)
    }

    fn get_projection_authority_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        id: &'a str,
    ) -> BoxFuture<'a, StorageResult<Option<ConversationProjectionAuthority>>> {
        self.projection_authority_inner(Some(context), id)
    }

    fn apply_transcript_projection(
        &self,
        batch: TranscriptProjectionBatch,
    ) -> BoxFuture<'_, StorageResult<TranscriptProjectionApplyReceipt>> {
        self.apply_projection_inner(None, batch)
    }

    fn apply_transcript_projection_with_context(
        &self,
        context: PersistenceCallContext,
        batch: TranscriptProjectionBatch,
    ) -> BoxFuture<'_, StorageResult<TranscriptProjectionApplyReceipt>> {
        self.apply_projection_inner(Some(context), batch)
    }

    fn delete_managed_conversation(
        &self,
        request: ManagedConversationDelete,
    ) -> BoxFuture<'_, StorageResult<ManagedConversationDeleteReceipt>> {
        Box::pin(
            self.0
                .transaction(None, move |tx| delete_managed(tx, request)),
        )
    }

    fn import_managed_messages(
        &self,
        request: ManagedConversationImport,
    ) -> BoxFuture<'_, StorageResult<TranscriptProjectionApplyReceipt>> {
        Box::pin(
            self.0
                .transaction(None, move |tx| import_managed(tx, request)),
        )
    }

    fn import_managed_messages_with_context(
        &self,
        context: PersistenceCallContext,
        request: ManagedConversationImport,
    ) -> BoxFuture<'_, StorageResult<TranscriptProjectionApplyReceipt>> {
        Box::pin(
            self.0
                .transaction(Some(context), move |tx| import_managed(tx, request)),
        )
    }

    fn get_latest_managed_import<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, StorageResult<Option<ManagedConversationImportLocator>>> {
        let id = id.to_owned();
        Box::pin(
            self.0
                .read(None, move |connection| import_locator(connection, &id)),
        )
    }

    fn get_latest_managed_import_with_context<'a>(
        &'a self,
        context: PersistenceCallContext,
        id: &'a str,
    ) -> BoxFuture<'a, StorageResult<Option<ManagedConversationImportLocator>>> {
        let id = id.to_owned();
        Box::pin(self.0.read(Some(context), move |connection| {
            import_locator(connection, &id)
        }))
    }

    fn delete_managed_conversation_with_context(
        &self,
        context: PersistenceCallContext,
        request: ManagedConversationDelete,
    ) -> BoxFuture<'_, StorageResult<ManagedConversationDeleteReceipt>> {
        Box::pin(
            self.0
                .transaction(Some(context), move |tx| delete_managed(tx, request)),
        )
    }

    fn update_managed_conversation(
        &self,
        request: ManagedConversationMetadataUpdate,
    ) -> BoxFuture<'_, StorageResult<ManagedConversationMetadataUpdateReceipt>> {
        Box::pin(
            self.0
                .transaction(None, move |tx| update_managed(tx, request)),
        )
    }

    fn update_managed_conversation_with_context(
        &self,
        context: PersistenceCallContext,
        request: ManagedConversationMetadataUpdate,
    ) -> BoxFuture<'_, StorageResult<ManagedConversationMetadataUpdateReceipt>> {
        Box::pin(
            self.0
                .transaction(Some(context), move |tx| update_managed(tx, request)),
        )
    }
}

fn require_unmanaged(connection: &Connection, id: &str) -> StorageResult<()> {
    if authority(connection, id)?.is_some() {
        return Err(MemoryError::Unsupported(
            "managed conversation requires an epoch-fenced operation".into(),
        )
        .into());
    }
    Ok(())
}

impl TranscriptStore {
    fn ensure_projection_epoch_inner(
        &self,
        context: Option<PersistenceCallContext>,
        request: EnsureConversationProjectionRequest,
    ) -> BoxFuture<'_, StorageResult<ConversationProjectionEpochReceipt>> {
        Box::pin(
            self.0
                .transaction(context, move |tx| ensure_epoch(tx, request)),
        )
    }

    fn projection_authority_inner<'a>(
        &'a self,
        context: Option<PersistenceCallContext>,
        id: &'a str,
    ) -> BoxFuture<'a, StorageResult<Option<ConversationProjectionAuthority>>> {
        let id = id.to_owned();
        Box::pin(
            self.0
                .read(context, move |connection| authority(connection, &id)),
        )
    }

    fn apply_projection_inner(
        &self,
        context: Option<PersistenceCallContext>,
        batch: TranscriptProjectionBatch,
    ) -> BoxFuture<'_, StorageResult<TranscriptProjectionApplyReceipt>> {
        Box::pin(
            self.0
                .transaction(context, move |tx| append_projection(tx, batch, context)),
        )
    }
}

#[cfg(test)]
mod search_tests {
    use std::collections::BTreeSet;

    use anyhow::Result;
    use echo_agent::{
        agent::{AgentPhase, ExecutionStatus, ExecutionStatusKind},
        llm::types::{ContentPart, ImageUrl, LinkedResource, Message},
        memory::project_message,
    };

    use super::*;

    async fn create_chat(store: &TranscriptStore, id: &str, title: Option<&str>) -> Result<()> {
        ConversationStore::create_conversation(
            store,
            NewConversation {
                conversation_id: id.into(),
                user_id: "local".into(),
                agent_type: None,
                title: title.map(str::to_owned),
            },
        )
        .await?;
        Ok(())
    }

    async fn matching_ids(store: &TranscriptStore, query: &str) -> Result<Vec<String>> {
        Ok(store
            .search_conversation_summaries(query, 20)
            .await?
            .into_iter()
            .map(|meta| meta.conversation_id)
            .collect())
    }

    #[tokio::test]
    async fn compact_search_orders_real_matches_and_preserves_structured_like_semantics()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let store =
            TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
        for id in [
            "parts",
            "native-parts",
            "overflow",
            "override",
            "no-projection",
        ] {
            create_chat(&store, id, None).await?;
        }
        let mut parts = Message::user("unused".into());
        parts.content = MessageContent::Parts(vec![
            ContentPart::Text {
                text: "hello".into(),
            },
            ContentPart::ImageUrl {
                image_url: ImageUrl {
                    url: "image-only-secret".into(),
                    detail: None,
                },
            },
            ContentPart::Text {
                text: "world".into(),
            },
            ContentPart::ResourceLink {
                resource: Box::new(LinkedResource {
                    annotations: None,
                    description: None,
                    mime_type: None,
                    name: "resource searchable".into(),
                    size: Some(i64::MAX),
                    title: None,
                    uri: "resource://example".into(),
                    meta: None,
                }),
            },
        ]);
        store
            .save_messages("parts", &[project_message("parts", &parts)?])
            .await?;
        store.append("native-parts", 1, "native", parts.clone())?;
        let large = format!("{}helloworld", "x".repeat(70_000));
        store.append("overflow", 1, "overflow", Message::user(large))?;
        let mut overridden = project_message("override", &parts)?;
        overridden.content = Some("override-text".into());
        store.save_messages("override", &[overridden]).await?;
        let mut absent = project_message("no-projection", &parts)?;
        absent.content = None;
        store.save_messages("no-projection", &[absent]).await?;

        store.database().transaction_blocking(None, |transaction| {
            transaction
                .execute_batch(
                    "UPDATE echo_agent_conversation SET updated_at = CASE conversation_id
                    WHEN 'parts' THEN '2000-01-03'
                    WHEN 'native-parts' THEN '2000-01-02'
                    ELSE '2000-01-01' END;
                 WITH RECURSIVE recent(n) AS (
                     VALUES(1) UNION ALL SELECT n + 1 FROM recent WHERE n < 105
                 )
                 INSERT INTO echo_agent_conversation (conversation_id, epoch, updated_at)
                 SELECT 'recent-' || n, 1, '2000-01-04' FROM recent;",
                )
                .map_err(sql_error)?;
            Ok(())
        })?;
        assert_eq!(
            matching_ids(&store, "HELLO%WORLD").await?,
            ["parts", "native-parts", "overflow"]
        );
        assert_eq!(
            matching_ids(&store, "world[Linked resource]").await?,
            ["parts", "native-parts"]
        );
        assert_eq!(matching_ids(&store, "override-text").await?, ["override"]);
        assert!(matching_ids(&store, "image-only-secret").await?.is_empty());
        assert_eq!(store.search_conversations("HELLO_WORLD", 1).await?.len(), 0);
        let first = store.search_conversations("helloworld", 1).await?;
        assert_eq!(first[0].conversation_id, "parts");
        assert_eq!(first[0].message_count, 1);
        assert_eq!(
            store.search_conversation_summaries("helloworld", 1).await?[0].message_count,
            0
        );
        assert!(
            store
                .search_conversation_summaries("helloworld", 0)
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn compact_search_masks_pending_and_hidden_bodies_in_the_original_epoch() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store =
            TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
        create_chat(&store, "chat", Some("independent-title")).await?;
        let private = "internal-instruction";
        let id = store.append("chat", 1, "private", Message::user(private.into()))?;
        store.append("chat", 1, "public", Message::user("public-message".into()))?;
        let mut candidate = Message::assistant("candidate-answer".into());
        candidate.execution_status = Some(ExecutionStatus {
            adapter_generated: false,
            execution_id: "execution".into(),
            request_id: None,
            sequence: 1,
            phase: AgentPhase::Terminal,
            status: ExecutionStatusKind::Candidate,
            reason: None,
        });
        store.append("chat", 1, "candidate", candidate)?;
        assert!(matching_ids(&store, "candidate-answer").await?.is_empty());
        assert_eq!(matching_ids(&store, private).await?, ["chat"]);

        let archive = crate::conversation_archive::ConversationArchiveStore::from_database(
            store.database().clone(),
        )
        .map_err(anyhow::Error::msg)?;
        archive
            .prepare_internal_turn("workspace", "chat", 1, "delivery", 0, private)
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(matching_ids(&store, private).await?.is_empty());
        assert!(matching_ids(&store, "public-message").await?.is_empty());
        assert_eq!(matching_ids(&store, "independent-title").await?, ["chat"]);
        archive
            .settle_internal_turn("workspace", "chat", "delivery", BTreeSet::from([id]))
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(matching_ids(&store, private).await?.is_empty());
        assert_eq!(matching_ids(&store, "public-message").await?, ["chat"]);
        archive
            .prepare_internal_turn("workspace", "chat", 1, "old-intent", 3, "old")
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(store.retire_conversation("chat", 1)?);
        store.create_conversation("chat", 2)?;
        store.append("chat", 2, "current", Message::user("current-body".into()))?;
        assert_eq!(matching_ids(&store, "current-body").await?, ["chat"]);
        assert!(matching_ids(&store, "public-message").await?.is_empty());
        Ok(())
    }
}

#[cfg(test)]
mod slice_tests {
    use anyhow::Result;
    use echo_agent::{
        agent::{AssistantMessageBlock, AssistantPhase},
        llm::types::Message,
        memory::ConversationStore,
    };

    use super::*;

    fn split_chunks(text: &str, parts: usize) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        let mut chunks = Vec::with_capacity(parts);
        let mut start = 0_usize;
        for index in 0..parts {
            let remaining = chars.len() - start;
            let take = if index + 1 == parts {
                remaining
            } else {
                remaining / (parts - index)
            };
            chunks.push(chars[start..start + take].iter().collect());
            start += take;
        }
        chunks
    }

    fn sliced_blocks(text: &str, thinking: &str, parts: usize) -> Vec<AssistantMessageBlock> {
        let mut blocks = Vec::with_capacity(parts.saturating_mul(2));
        for (index, delta) in split_chunks(text, parts).into_iter().enumerate() {
            blocks.push(AssistantMessageBlock {
                provider_source: None,
                block_id: format!("slice-text-{index}"),
                request_id: "slice-request".to_string(),
                sequence: u64::try_from(index).unwrap_or(u64::MAX),
                phase: AssistantPhase::FinalAnswer,
                delta,
                complete: true,
                provider: Some("fixture".to_string()),
                reasoning: None,
            });
        }
        for (index, delta) in split_chunks(thinking, parts).into_iter().enumerate() {
            blocks.push(AssistantMessageBlock {
                provider_source: None,
                block_id: format!("slice-thinking-{index}"),
                request_id: "slice-request".to_string(),
                sequence: u64::try_from(parts.saturating_add(index)).unwrap_or(u64::MAX),
                phase: AssistantPhase::Reasoning,
                delta,
                complete: true,
                provider: Some("fixture".to_string()),
                reasoning: None,
            });
        }
        blocks
    }

    /// V12 slice check at the 07b persistence boundary: the same fixed body and
    /// reasoning text, split into 1/100/1000/10000 native blocks, stores one
    /// canonical message whose reconstructed bytes are identical to the
    /// unsplit input. Slicing changes only the native block facts, never the
    /// visible body bytes or the number of transcript rows.
    #[tokio::test]
    async fn slice_equivalence_keeps_one_body_for_1_100_1000_10000_blocks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store =
            TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
        store.create_conversation("slice", 1)?;
        let body = "正文🙂abc".repeat(2_000);
        let thinking = "思考ok".repeat(2_500);

        for (index, parts) in [1_usize, 100, 1_000, 10_000].into_iter().enumerate() {
            let blocks = sliced_blocks(&body, &thinking, parts);
            let mut message = Message::assistant(body.clone());
            message.assistant_blocks = Some(blocks.clone());
            message.approved_assistant_blocks = Some(blocks);
            let key = format!("slice-{parts}");
            store.append("slice", 1, &key, message.clone())?;

            let restored = store
                .load("slice", 1, &key)?
                .ok_or_else(|| anyhow::anyhow!("sliced message missing after append"))?;
            assert_eq!(
                serde_json::to_value(&restored)?,
                serde_json::to_value(&message)?,
                "{parts} block slices must round-trip to the exact same canonical message"
            );
            let restored_blocks = restored
                .assistant_blocks
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("native blocks missing"))?;
            let text = restored_blocks
                .iter()
                .filter(|block| block.phase == AssistantPhase::FinalAnswer)
                .map(|block| block.delta.as_str())
                .collect::<String>();
            let reasoning = restored_blocks
                .iter()
                .filter(|block| block.phase == AssistantPhase::Reasoning)
                .map(|block| block.delta.as_str())
                .collect::<String>();
            assert_eq!(
                text, body,
                "visible body bytes must equal the unsplit input"
            );
            assert_eq!(
                reasoning, thinking,
                "reasoning bytes must equal the unsplit input"
            );
            assert_eq!(
                restored_blocks
                    .iter()
                    .filter(|block| block.phase == AssistantPhase::FinalAnswer)
                    .count(),
                parts
            );
            assert_eq!(
                restored_blocks
                    .iter()
                    .filter(|block| block.phase == AssistantPhase::Reasoning)
                    .count(),
                parts
            );

            // Slice count must not create extra transcript rows: one canonical
            // message per fixed input (the earlier slice fixtures remain).
            let messages = store.get_messages("slice").await?;
            assert_eq!(messages.len(), index.saturating_add(1));
            assert_eq!(
                messages.last().and_then(|row| row.content.as_deref()),
                Some(body.as_str())
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod confirmation_tests {
    use std::time::Duration;

    use anyhow::Result;
    use echo_agent::{
        agent::{
            AgentEvent, AgentPhase, EventEnvelope, EventIdentity, ExecutionStatus,
            ExecutionStatusKind,
        },
        llm::types::Message,
        memory::{ConversationStore, PersistenceCallContext, StoreHistoryPageRequest},
    };

    use super::*;
    use crate::chat_driver::ChatDriverEvent;
    use crate::chat_event_log::ChatEventLog;

    /// A completed-looking candidate whose turn ends `cancelled` must stay
    /// unconfirmed: its body is withheld from the history page and no
    /// `confirmed_answer` is exposed. This is the 07b "取消与未确认内容不会
    /// 显示成功" persistence-side assertion.
    #[tokio::test]
    async fn cancelled_turn_does_not_confirm_candidate_body_in_history() -> Result<()> {
        let root = tempfile::tempdir()?;
        let store =
            TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
        store.create_conversation("chat", 1)?;
        let log = ChatEventLog::from_database(store.database().clone())?;
        let settled = ExecutionStatus {
            adapter_generated: false,
            execution_id: "cancelled-execution".into(),
            request_id: Some("cancelled-request".into()),
            sequence: 2,
            phase: AgentPhase::Terminal,
            status: ExecutionStatusKind::Settled,
            reason: None,
        };
        let mut candidate = Message::assistant("取消的候选正文".into());
        candidate.execution_status = Some(ExecutionStatus {
            status: ExecutionStatusKind::Candidate,
            ..settled.clone()
        });
        let id = store.append("chat", 1, "assistant", candidate)?;
        let identity = EventIdentity::new("cancelled-source", "turn")?
            .with_conversation_id("chat")?
            .with_message_id("turn")?
            .with_execution_id("cancelled-execution")?;
        let append = |sequence, payload| -> Result<()> {
            let event = EventEnvelope::new(&identity, sequence, None, payload)?;
            log.append(
                "workspace",
                Some("chat"),
                "turn",
                ChatDriverEvent::Agent(Box::new(event)),
            )?;
            Ok(())
        };
        append(1, AgentEvent::FinalAnswer("取消的候选正文".into()))?;
        append(2, AgentEvent::ExecutionStatus(settled))?;
        log.append(
            "workspace",
            Some("chat"),
            "turn",
            ChatDriverEvent::TurnStatus {
                status: "cancelled".into(),
            },
        )?;

        let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
        let request = StoreHistoryPageRequest {
            conversation_id: "chat".into(),
            snapshot: None,
            before: None,
            limit: 10,
            byte_budget: 32 * 1024,
        };
        let full = store.get_history_page(context, request.clone()).await?;
        assert_eq!(full.messages.len(), 1);
        assert_eq!(full.messages[0].id, Some(id));
        assert!(
            full.messages[0].content.is_none(),
            "a cancelled candidate body must not be shown as confirmed content"
        );
        assert!(
            full.message_info
                .values()
                .all(|info| info.confirmed_answer.is_none()),
            "a cancelled turn must not expose confirmed_answer coordinates"
        );
        let dialogue = store
            .get_dialogue_history_page(context, request, false)
            .await?;
        assert!(
            dialogue.messages.is_empty(),
            "a cancelled candidate must not enter the confirmed dialogue view"
        );
        Ok(())
    }
}
