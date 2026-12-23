//! Echo's compact transcript storage. Product assembly switches once all
//! format 12 business consumers can use the same database owner.

use std::{collections::HashMap, path::Path};

use anyhow::{Context, Result, ensure};
use echo_agent::{
    agent::{AssistantMessageBlock, ExecutionStatusKind},
    error::{MemoryError, Result as StorageResult},
    llm::types::{Message, MessageContent},
    memory::{PersistenceCallContext, SqliteConversationTransaction, StoredMessage},
    sqlite::{
        CODEC_TEXT, DatabaseKind, SqliteApplicationSchema, SqliteDatabase, get_content,
        put_content, read_verified_content_range,
        rusqlite::{Connection, OptionalExtension, Transaction, params},
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::runtime::{self, CheckpointOutcome, CheckpointWrite, RuntimeStore};

#[path = "conversation.rs"]
mod conversation;
pub(in crate::state) mod tool_arguments;

const INLINE_LIMIT: usize = 64 * 1024;
const HISTORY_TOKEN_LIMIT: usize = 4096;
const MESSAGE_CODEC: &str = "echo-compact-message-v1";
pub(crate) const FORMAT_VERSION: i64 = 12;

pub(super) const TRANSCRIPT_DDL: &str = r#"
CREATE TABLE echo_product_conversation (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL DEFAULT 'default',
    agent_type TEXT,
    title TEXT,
    summary TEXT,
    compressed_before_id INTEGER,
    created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    projection_revision INTEGER NOT NULL DEFAULT 0 CHECK (projection_revision >= 0),
    current_operation TEXT,
    import_locator TEXT,
    last_deleted_epoch INTEGER CHECK (last_deleted_epoch > 0 AND last_deleted_epoch <= epoch),
    head INTEGER NOT NULL DEFAULT -1 CHECK (head >= -1),
    history_generation TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    deleted INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1)),
    UNIQUE (conversation_id, epoch)
);
CREATE INDEX idx_compact_conversation_updated
    ON echo_product_conversation(updated_at DESC, conversation_id DESC) WHERE deleted = 0;

CREATE TABLE echo_product_message (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    message_key TEXT NOT NULL,
    role TEXT NOT NULL,
    canonical_ordinal INTEGER NOT NULL CHECK (canonical_ordinal >= 0),
    inline_text TEXT CHECK (length(CAST(inline_text AS BLOB)) <= 65536),
    text_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    inline_payload BLOB CHECK (length(inline_payload) <= 65536),
    content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
    generation_id TEXT,
    generation_ordinal INTEGER CHECK (generation_ordinal >= 0),
    projection_digest TEXT,
    stored_envelope INTEGER NOT NULL DEFAULT 0 CHECK (stored_envelope IN (0, 1)),
    dialogue_visible INTEGER NOT NULL CHECK (dialogue_visible IN (0, 1)),
    internal_display INTEGER NOT NULL CHECK (internal_display IN (0, 1)),
    body_requires_confirmation INTEGER NOT NULL CHECK (body_requires_confirmation IN (0, 1)),
    final_body_confirmed INTEGER NOT NULL DEFAULT 0 CHECK (final_body_confirmed IN (0, 1)),
    text_sha256 TEXT CHECK (length(text_sha256) = 64),
    candidate_execution_id TEXT,
    candidate_status_sha256 TEXT CHECK (length(candidate_status_sha256) = 64),
    published_turn_id TEXT,
    published_root_turn_id TEXT,
    published_stream_id TEXT,
    published_sequence BLOB CHECK (length(published_sequence) = 8),
    native_settled INTEGER NOT NULL DEFAULT 0 CHECK (native_settled IN (0, 1)),
    settled_request_id TEXT,
    settled_sequence BLOB CHECK (length(settled_sequence) = 8),
    confirmed_turn_id TEXT,
    native_payload_sha256 TEXT CHECK (length(native_payload_sha256) = 64),
    native_message_sha256 TEXT CHECK (length(native_message_sha256) = 64),
    native_raw_count INTEGER CHECK (native_raw_count >= 0),
    native_approved_count INTEGER CHECK (native_approved_count >= 0),
    native_tool_call_count INTEGER CHECK (native_tool_call_count >= 0),
    large_tool_arguments INTEGER NOT NULL DEFAULT 0 CHECK (large_tool_arguments IN (0, 1)),
    native_metadata_count INTEGER CHECK (native_metadata_count >= 0),
    native_history_header TEXT,
    activity_bundle_digest TEXT CHECK (length(activity_bundle_digest) = 64),
    CHECK ((native_payload_sha256 IS NULL) = (native_metadata_count IS NULL)),
    CHECK ((native_payload_sha256 IS NULL) = (native_message_sha256 IS NULL)),
    CHECK ((native_payload_sha256 IS NULL) = (native_history_header IS NULL)),
    CHECK (native_payload_sha256 IS NOT NULL OR
        (native_raw_count IS NULL AND native_approved_count IS NULL AND native_tool_call_count IS NULL)),
    CHECK ((candidate_execution_id IS NULL) = (candidate_status_sha256 IS NULL)),
    CHECK ((published_turn_id IS NULL) = (published_stream_id IS NULL)),
    CHECK ((published_turn_id IS NULL) = (published_root_turn_id IS NULL)),
    CHECK ((published_turn_id IS NULL) = (published_sequence IS NULL)),
    CHECK (native_settled = 0 OR published_turn_id IS NOT NULL),
    CHECK ((settled_sequence IS NOT NULL) = native_settled),
    CHECK ((text_sha256 IS NOT NULL) = (inline_text IS NOT NULL OR text_content_id IS NOT NULL)),
    CHECK ((confirmed_turn_id IS NOT NULL) = final_body_confirmed),
    CHECK (final_body_confirmed = 0 OR
        (role = 'assistant' AND body_requires_confirmation = 1
         AND native_settled = 1 AND confirmed_turn_id = published_turn_id
         AND candidate_execution_id IS NOT NULL AND text_sha256 IS NOT NULL)),
    CHECK ((generation_id IS NULL) = (generation_ordinal IS NULL)),
    CHECK ((generation_id IS NULL) = (projection_digest IS NULL)),
    CHECK (inline_text IS NULL OR text_content_id IS NULL),
    CHECK ((inline_payload IS NULL) <> (content_id IS NULL)),
    UNIQUE (conversation_id, epoch, message_key),
    UNIQUE (conversation_id, epoch, canonical_ordinal),
    UNIQUE (id, conversation_id),
    FOREIGN KEY (conversation_id, epoch)
        REFERENCES echo_product_conversation(conversation_id, epoch) ON DELETE CASCADE
);
CREATE UNIQUE INDEX idx_compact_transcript_generation
    ON echo_product_message(conversation_id, epoch, generation_id, generation_ordinal)
    WHERE generation_id IS NOT NULL;
CREATE INDEX idx_compact_dialogue
    ON echo_product_message(conversation_id, epoch, canonical_ordinal DESC)
    WHERE dialogue_visible = 1;
CREATE INDEX idx_compact_candidate
    ON echo_product_message(conversation_id, epoch, candidate_execution_id)
    WHERE candidate_execution_id IS NOT NULL;
CREATE INDEX idx_compact_published_turn
    ON echo_product_message(conversation_id, epoch, published_turn_id)
    WHERE published_turn_id IS NOT NULL;
CREATE INDEX idx_compact_activity_bundle
    ON echo_product_message(conversation_id, epoch, activity_bundle_digest, canonical_ordinal)
    WHERE activity_bundle_digest IS NOT NULL;
"#;

pub(super) const COMPACT_IM_OUTPUT_DDL: &str = r#"
CREATE TABLE echo_product_im_output (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    root_turn_id TEXT NOT NULL,
    generation TEXT NOT NULL,
    body_key TEXT NOT NULL,
    qualification BLOB CHECK (length(qualification) = 8),
    sealed_position BLOB CHECK (length(sealed_position) = 8),
    seal_order BLOB CHECK (length(seal_order) = 8),
    confirmed INTEGER NOT NULL CHECK (confirmed IN (0, 1)),
    pending TEXT,
    body TEXT CHECK (length(CAST(body AS BLOB)) <= 524288),
    PRIMARY KEY (workspace_id, conversation_id, epoch, root_turn_id, generation, body_key),
    CHECK ((sealed_position IS NULL AND seal_order IS NULL AND pending IS NOT NULL AND body IS NULL AND confirmed = 0)
        OR (sealed_position IS NOT NULL AND seal_order IS NOT NULL AND pending IS NULL AND body IS NOT NULL))
);
CREATE UNIQUE INDEX idx_compact_im_output_ready
    ON echo_product_im_output(workspace_id, conversation_id, epoch, root_turn_id,
        generation, sealed_position, seal_order) WHERE sealed_position IS NOT NULL;
CREATE INDEX idx_compact_im_output_pending
    ON echo_product_im_output(workspace_id, conversation_id, epoch, root_turn_id,
        generation, qualification, body_key) WHERE sealed_position IS NULL;
CREATE TRIGGER echo_product_im_output_retire AFTER UPDATE OF epoch, deleted ON echo_product_conversation
WHEN NEW.epoch <> OLD.epoch OR NEW.deleted <> OLD.deleted
BEGIN
    DELETE FROM echo_product_im_output WHERE conversation_id = OLD.conversation_id AND epoch = OLD.epoch;
END;
CREATE TRIGGER echo_product_im_output_remove AFTER DELETE ON echo_product_conversation
BEGIN
    DELETE FROM echo_product_im_output WHERE conversation_id = OLD.conversation_id;
END;
"#;

pub(crate) static TRANSCRIPT_FORMAT: SqliteApplicationSchema =
    SqliteApplicationSchema::new(FORMAT_VERSION, create, validate, validate_snapshot);

fn sql_error(error: echo_agent::sqlite::rusqlite::Error) -> MemoryError {
    MemoryError::IoError(error.to_string())
}

fn terminal_status_digest(status: &echo_agent::agent::ExecutionStatus) -> StorageResult<String> {
    let coordinates = echo_agent::memory::StoreHistoryExecutionCoordinates::from(status);
    let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(&coordinates)
        .map_err(serialization_error)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

/// Fold the terminal facts into the exact compact message before the chat
/// transaction publishes its new position. Changing visibility expires pages
/// that were opened before the product turn completed.
pub(crate) fn commit_final_body(
    transaction: &Transaction<'_>,
    event: &crate::chat_event_log::ChatEventEnvelope,
) -> StorageResult<()> {
    use crate::chat_driver::ChatDriverEvent;
    use echo_agent::agent::AgentEvent;
    let Some(conversation) = event.conversation_id.as_deref() else {
        return Ok(());
    };
    let agent = match &event.payload {
        ChatDriverEvent::Agent(agent)
            if matches!(&agent.payload, AgentEvent::FinalAnswer(_))
                || matches!(&agent.payload, AgentEvent::ExecutionStatus(status)
                    if status.status == ExecutionStatusKind::Settled
                        && !status.adapter_generated) =>
        {
            Some(agent)
        }
        ChatDriverEvent::TurnStatus { status } if status == "completed" => None,
        _ => return Ok(()),
    };
    let (format, workspace): (i64, Option<String>) = transaction
        .query_row(
            "SELECT format_version, workspace_id FROM echo_agent_database_metadata WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(sql_error)?;
    if format != FORMAT_VERSION || workspace.as_deref() != Some(event.workspace_id.as_str()) {
        return Ok(());
    }
    let epoch: Option<i64> = transaction
        .query_row(
            "SELECT epoch FROM echo_product_conversation WHERE conversation_id = ?1 AND deleted = 0",
            [conversation],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    let Some(epoch) = epoch else {
        return Ok(());
    };
    let position = echo_agent::sqlite::encode_sequence(event.sequence);
    if let Some(agent) = agent {
        let Some(execution) = agent.execution_id.as_ref() else {
            return Ok(());
        };
        if agent.conversation_id.as_ref().map(|id| id.as_str()) != Some(conversation)
            || agent.turn_id.as_str() != event.turn_id
            || agent.message_id.as_ref().map(|id| id.as_str()) != Some(event.message_id.as_str())
            || event.message_id != event.root_turn_id
        {
            return Ok(());
        }
        let changed = match &agent.payload {
            AgentEvent::FinalAnswer(text) if !text.trim().is_empty() => transaction.execute(
                "UPDATE echo_product_message
                 SET published_turn_id = ?4, published_stream_id = ?5, published_sequence = ?6,
                     published_root_turn_id = ?8
                 WHERE conversation_id = ?1 AND epoch = ?2 AND candidate_execution_id = ?3
                   AND published_turn_id IS NULL AND text_sha256 = ?7",
                params![
                    conversation,
                    epoch,
                    execution.as_str(),
                    event.turn_id,
                    agent.stream_id.as_str(),
                    position.as_slice(),
                    hex::encode(Sha256::digest(text.as_bytes())),
                    event.root_turn_id
                ],
            ),
            AgentEvent::ExecutionStatus(status) if status.execution_id == execution.as_str() => {
                let digest = terminal_status_digest(status)?;
                let settled_sequence = echo_agent::sqlite::encode_sequence(status.sequence);
                transaction.execute(
                    "UPDATE echo_product_message SET native_settled = 1,
                         settled_request_id = ?8, settled_sequence = ?9
                     WHERE conversation_id = ?1 AND epoch = ?2 AND candidate_execution_id = ?3
                       AND published_turn_id = ?4 AND published_stream_id = ?5
                       AND published_sequence < ?6 AND candidate_status_sha256 = ?7
                       AND native_settled = 0 AND published_root_turn_id = ?10",
                    params![
                        conversation,
                        epoch,
                        execution.as_str(),
                        event.turn_id,
                        agent.stream_id.as_str(),
                        position.as_slice(),
                        digest,
                        status.request_id,
                        settled_sequence.as_slice(),
                        event.root_turn_id
                    ],
                )
            }
            _ => return Ok(()),
        }
        .map_err(sql_error)?;
        if changed > 1 {
            return Err(
                MemoryError::SerializationError("ambiguous compact final message".into()).into(),
            );
        }
        return Ok(());
    }
    let changed = transaction
        .execute(
            "UPDATE echo_product_message SET final_body_confirmed = 1, dialogue_visible = 1,
                                          confirmed_turn_id = ?3
             WHERE conversation_id = ?1 AND epoch = ?2 AND published_turn_id = ?3
               AND native_settled = 1 AND final_body_confirmed = 0
               AND published_root_turn_id = ?5
               AND EXISTS (
                   SELECT 1 FROM echo_product_chat_turn WHERE turn_id = ?3 AND conversation_id = ?1
                     AND workspace_id = ?4 AND root_turn_id = ?5 AND status = 'completed'
               )",
            params![
                conversation,
                epoch,
                event.turn_id,
                event.workspace_id,
                event.root_turn_id
            ],
        )
        .map_err(sql_error)?;
    if changed > 1 {
        return Err(
            MemoryError::SerializationError("ambiguous compact final message".into()).into(),
        );
    }
    if changed == 1 {
        transaction
            .execute(
                "UPDATE echo_product_conversation SET history_generation = lower(hex(randomblob(16)))
             WHERE conversation_id = ?1 AND epoch = ?2",
                params![conversation, epoch],
            )
            .map_err(sql_error)?;
    }
    Ok(())
}

fn create(transaction: &Transaction<'_>, kind: DatabaseKind) -> StorageResult<()> {
    if kind != DatabaseKind::Workspace {
        return Err(
            MemoryError::Unsupported("an Echo transcript requires workspace scope".into()).into(),
        );
    }
    super::business_schema::create_application_schema(transaction)
}

fn validate(connection: &Connection, kind: DatabaseKind) -> StorageResult<()> {
    if kind != DatabaseKind::Workspace {
        return Err(
            MemoryError::Unsupported("an Echo transcript requires workspace scope".into()).into(),
        );
    }
    super::business_schema::validate_application_schema(connection)
}

fn validate_snapshot(connection: &Connection, _: DatabaseKind) -> StorageResult<()> {
    let invalid = connection
        .prepare(
            "SELECT 1 FROM echo_product_conversation c
         LEFT JOIN echo_product_message m
             ON m.conversation_id = c.conversation_id AND m.epoch = c.epoch
         GROUP BY c.conversation_id, c.epoch
         HAVING COUNT(m.id) <> c.head + 1 OR COALESCE(MAX(m.canonical_ordinal), -1) <> c.head
                OR (c.deleted = 1 AND c.head <> -1)
         LIMIT 1",
        )
        .and_then(|mut statement| statement.exists([]))
        .map_err(sql_error)?;
    if invalid {
        return Err(MemoryError::SerializationError(
            "Echo transcript head disagrees with stored messages".into(),
        )
        .into());
    }
    echo_agent::sqlite::execution::validate_execution_snapshot(connection)?;
    crate::tool_execution::validate_snapshot(connection)?;
    let missing_goal = connection
        .prepare(
            "SELECT 1 FROM echo_product_task_run r LEFT JOIN echo_product_task_goal g USING(run_id)
         WHERE g.run_id IS NULL LIMIT 1",
        )
        .and_then(|mut statement| statement.exists([]))
        .map_err(sql_error)?;
    if missing_goal {
        return Err(MemoryError::SerializationError("Run has no current Goal".into()).into());
    }
    visit_transcript_messages(connection, |_| Ok(()))?;
    runtime::validate_snapshot(connection, load_message)
}

fn visit_transcript_messages(
    connection: &Connection,
    mut visit: impl FnMut(&Message) -> StorageResult<()>,
) -> StorageResult<()> {
    let mut statement = connection
        .prepare(
            "SELECT id, inline_text, text_content_id, inline_payload, content_id,
                    stored_envelope, conversation_id, role, created_at
             FROM echo_product_message ORDER BY id",
        )
        .map_err(sql_error)?;
    let mut rows = statement.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        if let Some(message) = read_record_columns(row)
            .map_err(sql_error)?
            .decode(connection)?
        {
            visit(&message)?;
        }
    }
    Ok(())
}

pub(crate) fn visit_snapshot_messages(
    connection: &Connection,
    mut visit: impl FnMut(&Message) -> Result<()>,
) -> Result<()> {
    let mut visit = |message: &Message| {
        visit(message).map_err(|error| echo_agent::error::ReactError::Other(format!("{error:#}")))
    };
    visit_transcript_messages(connection, &mut visit)?;
    runtime::visit_inline_checkpoint_messages(connection, visit)?;
    Ok(())
}

/// App-owned workspace transcript using the format 12 message representation.
pub struct TranscriptStore(SqliteDatabase, SqliteConversationTransaction);

/// Frozen scope of a compact transcript.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistorySnapshot {
    database_id: String,
    product_generation: String,
    conversation: String,
    epoch: i64,
    history_generation: String,
    head: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryCursor {
    snapshot: HistorySnapshot,
    before: i64,
}

#[derive(Serialize)]
pub struct HistoryRow {
    pub id: i64,
    pub key: String,
    pub role: String,
    pub ordinal: i64,
    pub text: Option<String>,
    pub text_bytes: Option<i64>,
}

#[derive(Serialize)]
pub struct HistoryPage {
    pub messages: Vec<HistoryRow>,
    pub next_cursor: Option<String>,
    pub snapshot: String,
}

#[derive(Serialize)]
pub struct TextChunk {
    pub text: String,
    pub bytes: u64,
    pub next_offset: Option<u64>,
}

impl TranscriptStore {
    pub fn open(path: &Path, generation: &str, workspace: &str) -> Result<Self> {
        let database = SqliteDatabase::open_application(
            path,
            DatabaseKind::Workspace,
            generation,
            Some(workspace),
            &TRANSCRIPT_FORMAT,
        )?;
        Ok(Self::for_owner(database))
    }

    pub(super) fn for_owner(database: SqliteDatabase) -> Self {
        let participant = SqliteConversationTransaction::new(
            database.clone(),
            conversation::append_projection,
            conversation::lookup_projection,
        );
        Self(database, participant)
    }

    pub(crate) fn for_store(store: &dyn echo_agent::memory::ConversationStore) -> Option<Self> {
        let transaction = SqliteConversationTransaction::for_store(store)?;
        let database = transaction.database();
        database
            .uses_application_schema(&TRANSCRIPT_FORMAT)
            .then(|| Self(database.clone(), transaction.clone()))
    }

    pub fn database(&self) -> &SqliteDatabase {
        &self.0
    }

    pub fn runtime_store(&self) -> StorageResult<RuntimeStore> {
        RuntimeStore::new(self.0.clone(), load_message)
    }

    pub fn create_conversation(&self, conversation: &str, epoch: i64) -> Result<()> {
        ensure!(
            !conversation.is_empty() && epoch > 0,
            "invalid conversation identity"
        );
        self.0.transaction_blocking(None, |transaction| {
            transaction
                .execute(
                    "INSERT INTO echo_product_conversation(conversation_id, epoch) VALUES (?1, ?2)
                     ON CONFLICT(conversation_id) DO UPDATE SET
                         epoch = excluded.epoch, deleted = 0, projection_revision = 0,
                         current_operation = NULL, import_locator = NULL,
                         history_generation = lower(hex(randomblob(16)))
                     WHERE echo_product_conversation.deleted = 1
                       AND excluded.epoch > echo_product_conversation.epoch",
                    params![conversation, epoch],
                )
                .map_err(sql_error)
                .and_then(|matched| {
                    if matched == 1 {
                        Ok(())
                    } else {
                        Err(MemoryError::Unsupported(
                            "conversation epoch is already owned or retired".into(),
                        ))
                    }
                })?;
            Ok(())
        })?;
        Ok(())
    }

    /// Append one accepted typed message, with idempotence bound to its key
    /// and original epoch. A key reused for different bytes is a conflict.
    pub fn append(
        &self,
        conversation: &str,
        epoch: i64,
        key: &str,
        message: Message,
    ) -> Result<i64> {
        ensure!(!key.is_empty(), "message key is required");
        let message = PreparedMessage::new(message)?;
        Ok(self.0.transaction_blocking(None, |transaction| {
            message.append(transaction, conversation, epoch, key)
        })?)
    }

    pub async fn commit_window_with_messages(
        &self,
        context: Option<PersistenceCallContext>,
        write: CheckpointWrite,
        messages: Vec<(String, Message)>,
    ) -> Result<CheckpointOutcome> {
        let conversation = write.conversation_id.clone();
        let epoch = write.epoch;
        let messages = messages
            .into_iter()
            .map(|(key, message)| {
                ensure!(!key.is_empty(), "message key is required");
                Ok((key, PreparedMessage::new(message)?))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut hasher = Sha256::new();
        for (key, message) in &messages {
            for field in [
                Some(key.as_bytes()),
                message.text.as_deref().map(str::as_bytes),
                Some(message.payload.as_slice()),
            ] {
                match field {
                    Some(bytes) => {
                        hasher.update([1]);
                        hasher.update((bytes.len() as u64).to_be_bytes());
                        hasher.update(bytes);
                    }
                    None => hasher.update([0]),
                }
            }
        }
        let append_digest = Some(hasher.finalize().into());
        Ok(self
            .runtime_store()?
            .commit_with_transcript(context, &self.0, write, append_digest, move |transaction| {
                for (key, message) in messages {
                    message.append(transaction, &conversation, epoch, &key)?;
                }
                Ok(())
            })
            .await?)
    }

    pub fn load(&self, conversation: &str, epoch: i64, key: &str) -> Result<Option<Message>> {
        Ok(self.0.read_blocking(None, |connection| {
            load_message(connection, conversation, epoch, key)
        })?)
    }

    pub fn retire_conversation(&self, conversation: &str, epoch: i64) -> StorageResult<bool> {
        self.0.transaction_blocking(None, |transaction| {
            conversation::retire(transaction, conversation, epoch)
        })
    }

    /// Read an ascending page from the most recent eligible suffix. Blob
    /// lengths can be returned without opening the payload or model window.
    pub fn read_page(
        &self,
        conversation: &str,
        epoch: i64,
        cursor: Option<&str>,
        limit: usize,
        byte_budget: usize,
    ) -> Result<HistoryPage> {
        ensure!((1..=100).contains(&limit), "invalid history page limit");
        ensure!(
            (1024..=512 * 1024).contains(&byte_budget),
            "invalid history byte budget"
        );
        ensure!(
            cursor.is_none_or(|cursor| cursor.len() <= HISTORY_TOKEN_LIMIT),
            "invalid history cursor size"
        );
        let cursor: Option<HistoryCursor> = cursor.map(serde_json::from_str).transpose()?;
        Ok(self.0.read_blocking(None, |connection| {
            let snapshot = connection.unchecked_transaction().map_err(sql_error)?;
            let current = self.history_snapshot(&snapshot, conversation, epoch)?;
            let (frozen, upper) = if let Some(cursor) = cursor {
                cursor.snapshot.validate_against(&current)?;
                if !(1..=cursor.snapshot.head).contains(&cursor.before) {
                    return Err(
                        MemoryError::Unsupported("invalid history cursor position".into()).into(),
                    );
                }
                (cursor.snapshot, cursor.before - 1)
            } else {
                let head = current.head;
                (current, head)
            };
            let mut statement = snapshot
                .prepare(
                    "SELECT m.id, m.message_key, m.role, m.canonical_ordinal,
                        CASE WHEN m.internal_display = 0 AND
                             (m.body_requires_confirmation = 0 OR m.final_body_confirmed = 1)
                             THEN m.inline_text END,
                        CASE WHEN m.internal_display = 0 AND
                             (m.body_requires_confirmation = 0 OR m.final_body_confirmed = 1)
                             THEN COALESCE(length(CAST(m.inline_text AS BLOB)), b.byte_length) END
                 FROM echo_product_message m
                 LEFT JOIN echo_agent_content_blob b ON b.content_id = m.text_content_id
                 WHERE m.conversation_id = ?1 AND m.epoch = ?2
                   AND m.canonical_ordinal <= ?3
                 ORDER BY m.canonical_ordinal DESC LIMIT ?4",
                )
                .map_err(sql_error)?;
            let mut rows = statement
                .query(params![conversation, epoch, upper, limit as i64])
                .map_err(sql_error)?;
            let mut page = HistoryPage {
                messages: Vec::new(),
                next_cursor: None,
                snapshot: history_token(&frozen)?,
            };
            // Account for the cursor slot separately and serialize each row once.
            let envelope_bytes = serde_json::to_vec(&page)
                .map_err(serialization_error)?
                .len()
                - b"null".len();
            let mut entries_bytes = 0;
            while let Some(row) = rows.next().map_err(sql_error)? {
                let mut entry = HistoryRow {
                    id: row.get(0).map_err(sql_error)?,
                    key: row.get(1).map_err(sql_error)?,
                    role: row.get(2).map_err(sql_error)?,
                    ordinal: row.get(3).map_err(sql_error)?,
                    text: row.get(4).map_err(sql_error)?,
                    text_bytes: row.get(5).map_err(sql_error)?,
                };
                let next = (entry.ordinal > 0)
                    .then(|| {
                        history_token(&HistoryCursor {
                            snapshot: frozen.clone(),
                            before: entry.ordinal,
                        })
                    })
                    .transpose()?;
                let separator = usize::from(!page.messages.is_empty());
                let page_bytes = envelope_bytes
                    + entries_bytes
                    + separator
                    + serde_json::to_vec(&next)
                        .map_err(serialization_error)?
                        .len();
                let mut entry_bytes = serde_json::to_vec(&entry)
                    .map_err(serialization_error)?
                    .len();
                if page_bytes + entry_bytes > byte_budget {
                    if !page.messages.is_empty() {
                        break;
                    }
                    entry.text = None;
                    entry_bytes = serde_json::to_vec(&entry)
                        .map_err(serialization_error)?
                        .len();
                    if page_bytes + entry_bytes > byte_budget {
                        return Err(MemoryError::Unsupported(
                            "history row identity exceeds response budget".into(),
                        )
                        .into());
                    }
                }
                entries_bytes += entry_bytes + separator;
                page.messages.push(entry);
                page.next_cursor = next;
            }
            page.messages.reverse();
            Ok(page)
        })?)
    }

    /// Read a text field without decoding its tool or provider data.
    pub fn read_text(
        &self,
        conversation: &str,
        epoch: i64,
        frozen: &str,
        message_id: i64,
        offset: u64,
        limit: usize,
    ) -> StorageResult<Option<TextChunk>> {
        if !(4..=INLINE_LIMIT).contains(&limit) {
            return Err(MemoryError::Unsupported("invalid text range limit".into()).into());
        }
        if frozen.len() > HISTORY_TOKEN_LIMIT {
            return Err(MemoryError::Unsupported("invalid history snapshot size".into()).into());
        }
        let frozen: HistorySnapshot = serde_json::from_str(frozen).map_err(serialization_error)?;
        self.0.read_blocking(None, |connection| {
            let snapshot = connection.unchecked_transaction().map_err(sql_error)?;
            frozen.validate_against(&self.history_snapshot(&snapshot, conversation, epoch)?)?;
            let source = snapshot
                .query_row(
                    "SELECT m.inline_text, m.text_content_id, b.byte_length, b.codec
                 FROM echo_product_message m
                 JOIN echo_product_conversation c USING (conversation_id, epoch)
                 LEFT JOIN echo_agent_content_blob b ON b.content_id = m.text_content_id
                 WHERE m.conversation_id = ?1 AND m.epoch = ?2 AND m.id = ?3
                   AND m.canonical_ordinal <= ?4 AND c.deleted = 0 AND m.internal_display = 0
                   AND (m.body_requires_confirmation = 0 OR m.final_body_confirmed = 1)",
                    params![conversation, epoch, message_id, frozen.head],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(sql_error)?;
            let Some((inline, reference, size, codec)) = source else {
                return Ok(None);
            };
            let (bytes, total) = match (inline, reference, size, codec.as_deref()) {
                (Some(text), None, None, None) => {
                    let total = text.len() as u64;
                    let start = usize::try_from(offset)
                        .ok()
                        .filter(|offset| text.is_char_boundary(*offset))
                        .ok_or_else(|| {
                            MemoryError::Unsupported(
                                "text offset is outside a UTF-8 boundary".into(),
                            )
                        })?;
                    let end = text.floor_char_boundary(start.saturating_add(limit).min(text.len()));
                    (text.as_bytes()[start..end].to_vec(), total)
                }
                (None, Some(reference), Some(total), Some(CODEC_TEXT)) => {
                    let total = u64::try_from(total)
                        .map_err(|error| MemoryError::SerializationError(error.to_string()))?;
                    if offset > total {
                        return Err(MemoryError::Unsupported(
                            "text offset is beyond the body".into(),
                        )
                        .into());
                    }
                    let bytes = read_verified_content_range(&snapshot, &reference, offset, limit)?
                        .ok_or_else(|| {
                            MemoryError::SerializationError("missing text reference".into())
                        })?;
                    (bytes, total)
                }
                (None, None, None, None) => return Ok(None),
                _ => {
                    return Err(
                        MemoryError::SerializationError("invalid text reference".into()).into(),
                    );
                }
            };
            let text = match std::str::from_utf8(&bytes) {
                Ok(text) => text,
                Err(error)
                    if error.error_len().is_none() && offset + (bytes.len() as u64) < total =>
                {
                    std::str::from_utf8(&bytes[..error.valid_up_to()])
                        .map_err(|error| MemoryError::SerializationError(error.to_string()))?
                }
                Err(error) => return Err(MemoryError::SerializationError(error.to_string()).into()),
            };
            let next = offset + text.len() as u64;
            if next == offset && next < total {
                return Err(
                    MemoryError::SerializationError("text range made no progress".into()).into(),
                );
            }
            Ok(Some(TextChunk {
                text: text.to_owned(),
                bytes: total,
                next_offset: (next < total).then_some(next),
            }))
        })
    }

    fn history_snapshot(
        &self,
        connection: &Connection,
        conversation: &str,
        epoch: i64,
    ) -> StorageResult<HistorySnapshot> {
        let (history_generation, head): (String, i64) = connection
            .query_row(
                "SELECT history_generation, head FROM echo_product_conversation
             WHERE conversation_id = ?1 AND epoch = ?2 AND deleted = 0",
                params![conversation, epoch],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(sql_error)?;
        Ok(HistorySnapshot {
            database_id: self.0.database_id().into(),
            product_generation: self.0.product_data_generation().into(),
            conversation: conversation.into(),
            epoch,
            history_generation,
            head,
        })
    }
}

fn history_token(value: &impl Serialize) -> StorageResult<String> {
    let token = serde_json::to_string(value).map_err(serialization_error)?;
    if token.len() > HISTORY_TOKEN_LIMIT {
        return Err(
            MemoryError::Unsupported("history identity exceeds its size limit".into()).into(),
        );
    }
    Ok(token)
}

impl HistorySnapshot {
    fn validate_against(&self, current: &Self) -> StorageResult<()> {
        if self.database_id != current.database_id
            || self.product_generation != current.product_generation
            || self.conversation != current.conversation
            || self.epoch != current.epoch
            || self.history_generation != current.history_generation
            || !(-1..=current.head).contains(&self.head)
        {
            return Err(MemoryError::Unsupported(
                "history snapshot no longer matches the conversation".into(),
            )
            .into());
        }
        Ok(())
    }
}

struct PreparedMessage {
    text: Option<String>,
    role: String,
    payload: Vec<u8>,
    stored_envelope: bool,
    created_at: Option<String>,
    dialogue_visible: bool,
    internal_display: bool,
    body_requires_confirmation: bool,
    candidate_execution_id: Option<String>,
    candidate_status_sha256: Option<String>,
    settled_coordinates: Option<echo_agent::memory::StoreHistoryExecutionCoordinates>,
    native_raw_count: Option<i64>,
    native_approved_count: Option<i64>,
    native_tool_call_count: Option<i64>,
    native_metadata_count: Option<i64>,
    native_message_sha256: Option<String>,
    native_history_header: Option<String>,
    activity_bundle_digest: Option<String>,
}

impl PreparedMessage {
    fn stored(message: &StoredMessage) -> StorageResult<Self> {
        // Framework-native values keep the compact Message representation.
        // Preserve display-only fields and any wire-level differences beside it.
        let native = message
            .attachments_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .is_some_and(|value| value.get("_echo_message_version").is_some());
        let mut envelope: StoredEnvelope = StoredEnvelope {
            native: None,
            native_text: None,
            text_from_row: false,
            restore_original_text: false,
            attachments: message.attachments_json.clone(),
            attachment_overrides: Default::default(),
            attachment_removals: Vec::new(),
            tool_calls: message.tool_calls_json.clone(),
            project_tool_calls: false,
            tool_result: message.tool_result_json.clone(),
        };
        let internal_display = crate::side_conversation::is_internal_agent_message(
            message.attachments_json.as_deref(),
        );
        let display_text = (!native && message.role == "assistant")
            .then_some(message.attachments_json.as_deref())
            .flatten()
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .and_then(|metadata| metadata["display_content"].as_str().map(str::to_owned));
        if display_text.is_some() {
            envelope.native_text = message.content.clone();
            envelope.restore_original_text = true;
        }
        let mut dialogue_visible = message.role == "user"
            || (message.role == "assistant"
                && message.tool_calls_json.is_none()
                && message.tool_result_json.is_none()
                && (message.content.is_some()
                    || message.attachments_json.as_deref().is_some_and(|json| {
                        serde_json::from_str::<serde_json::Value>(json)
                            .ok()
                            .is_some_and(|value| value["display_content"].is_string())
                    })));
        let mut body_requires_confirmation = false;
        let mut candidate_execution_id = None;
        let mut candidate_status_sha256 = None;
        let mut settled_coordinates = None;
        let mut native_raw_count = None;
        let mut native_approved_count = None;
        let mut native_tool_call_count = None;
        let mut native_message_sha256 = None;
        let mut native_history_header = None;
        if native {
            let runtime = echo_agent::memory::restore_message(message)?;
            let standard = echo_agent::memory::project_message(&message.conversation_id, &runtime)?;
            if message.tool_calls_json == standard.tool_calls_json {
                envelope.tool_calls = None;
                envelope.project_tool_calls = true;
            }
            if let (Some(original), Some(standard)) =
                (&message.attachments_json, &standard.attachments_json)
            {
                let original: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(original).map_err(serialization_error)?;
                let standard: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(standard).map_err(serialization_error)?;
                for (key, value) in &original {
                    if standard.get(key) != Some(value) {
                        envelope
                            .attachment_overrides
                            .insert(key.clone(), value.clone());
                    }
                }
                for key in standard.keys() {
                    if !original.contains_key(key) {
                        envelope.attachment_removals.push(key.clone());
                    }
                }
            }
            let packed = Self::new(runtime)
                .map_err(|error| MemoryError::SerializationError(error.to_string()))?;
            dialogue_visible = packed.dialogue_visible;
            body_requires_confirmation = packed.body_requires_confirmation;
            candidate_execution_id = packed.candidate_execution_id;
            candidate_status_sha256 = packed.candidate_status_sha256;
            settled_coordinates = packed.settled_coordinates;
            native_raw_count = packed.native_raw_count;
            native_approved_count = packed.native_approved_count;
            native_tool_call_count = packed.native_tool_call_count;
            native_message_sha256 = packed.native_message_sha256;
            native_history_header = packed.native_history_header;
            envelope.native =
                Some(serde_json::from_slice(&packed.payload).map_err(serialization_error)?);
            envelope.text_from_row = packed.text == message.content;
            if !envelope.text_from_row {
                envelope.native_text = packed.text;
            }
            envelope.attachments = None;
        }
        let native_metadata_count = envelope
            .native
            .as_ref()
            .map(|message| {
                i64::try_from(
                    envelope.attachment_overrides.len()
                        + usize::from(
                            matches!(message.message.content, MessageContent::Parts(_))
                                && !envelope.attachment_overrides.contains_key("content")
                                && !envelope
                                    .attachment_removals
                                    .iter()
                                    .any(|key| key == "content"),
                        ),
                )
                .map_err(|error| MemoryError::SerializationError(error.to_string()))
            })
            .transpose()?;
        let activity_bundle_digest = envelope
            .attachment_overrides
            .get("native_display_activity_import")
            .and_then(|value| value.pointer("/bundle/digest"))
            .and_then(serde_json::Value::as_str)
            .filter(|digest| digest.len() == 64)
            .map(str::to_owned);
        let payload = serde_json::to_vec(&envelope).map_err(serialization_error)?;
        Ok(Self {
            text: display_text.or_else(|| message.content.clone()),
            role: message.role.clone(),
            payload,
            stored_envelope: true,
            created_at: Some(message.created_at.clone()),
            dialogue_visible,
            internal_display,
            body_requires_confirmation,
            candidate_execution_id,
            candidate_status_sha256,
            settled_coordinates,
            native_raw_count,
            native_approved_count,
            native_tool_call_count,
            native_metadata_count,
            native_message_sha256,
            native_history_header,
            activity_bundle_digest,
        })
    }
    fn new(mut message: Message) -> Result<Self> {
        let native_message_sha256 = Some(hex::encode(Sha256::digest(
            echo_agent::utils::canonical_json::canonical_json_bytes(&message)?,
        )));
        let text = match std::mem::take(&mut message.content) {
            MessageContent::Text(text) => Some(text),
            other => {
                message.content = other;
                None
            }
        };
        let role = message.role.as_str().to_owned();
        let status = message.execution_status.as_ref();
        let approved_progress = message
            .approved_assistant_blocks
            .as_ref()
            .is_some_and(|blocks| !blocks.is_empty());
        let tool_calls = message
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty());
        let has_native_parts = message.assistant_blocks.is_some()
            || message.approved_assistant_blocks.is_some()
            || message.tool_calls.is_some();
        let body_requires_confirmation =
            role == "assistant" && (status.is_some() || has_native_parts);
        let dialogue_visible = role == "user"
            || (role == "assistant"
                && match status.map(|status| &status.status) {
                    Some(
                        ExecutionStatusKind::Settled
                        | ExecutionStatusKind::Cancelled
                        | ExecutionStatusKind::Failed,
                    ) => true,
                    Some(_) => false,
                    None => {
                        approved_progress || tool_calls || (!has_native_parts && text.is_some())
                    }
                });
        let candidate = status.filter(|status| {
            role == "assistant"
                && status.status == ExecutionStatusKind::Candidate
                && status.phase == echo_agent::agent::AgentPhase::Terminal
                && !status.adapter_generated
                && !status.execution_id.trim().is_empty()
        });
        let candidate_execution_id = candidate.map(|status| status.execution_id.clone());
        let candidate_status_sha256 = candidate
            .map(|status| {
                let mut settled = status.clone();
                settled.status = ExecutionStatusKind::Settled;
                terminal_status_digest(&settled)
            })
            .transpose()?;
        let settled_coordinates = status
            .filter(|status| {
                role == "assistant"
                    && status.status == ExecutionStatusKind::Settled
                    && status.phase == echo_agent::agent::AgentPhase::Terminal
                    && !status.adapter_generated
            })
            .map(echo_agent::memory::StoreHistoryExecutionCoordinates::from);
        let native_raw_count = message
            .assistant_blocks
            .as_ref()
            .map(|blocks| i64::try_from(blocks.len()))
            .transpose()?;
        let native_approved_count = message
            .approved_assistant_blocks
            .as_ref()
            .map(|blocks| i64::try_from(blocks.len()))
            .transpose()?;
        let native_tool_call_count = message
            .tool_calls
            .as_ref()
            .map(|calls| i64::try_from(calls.len()))
            .transpose()?;
        let native_metadata_count = Some(i64::from(matches!(
            message.content,
            MessageContent::Parts(_)
        )));
        let native_history_header = Some(conversation::prepare_native_history_header(&message)?);
        let payload = PackedMessage::encode(message)?;
        Ok(Self {
            text,
            role,
            payload,
            stored_envelope: false,
            created_at: None,
            dialogue_visible,
            internal_display: false,
            body_requires_confirmation,
            candidate_execution_id,
            candidate_status_sha256,
            settled_coordinates,
            native_raw_count,
            native_approved_count,
            native_tool_call_count,
            native_metadata_count,
            native_message_sha256,
            native_history_header,
            activity_bundle_digest: None,
        })
    }

    fn append(
        &self,
        transaction: &Transaction<'_>,
        conversation: &str,
        epoch: i64,
        key: &str,
    ) -> StorageResult<i64> {
        let (payload, large_tool_arguments) = if self.stored_envelope {
            let mut envelope: StoredEnvelope =
                serde_json::from_slice(&self.payload).map_err(serialization_error)?;
            let spills = envelope
                .native
                .as_mut()
                .map(|native| native.spill_content(transaction))
                .transpose()?
                .unwrap_or(false);
            // Typed source receipts also bind serde Message bytes. Keep the
            // packed projection's nested field order during storage.
            let payload = serde_json::to_vec(&envelope).map_err(serialization_error)?;
            (
                payload,
                spills
                    || envelope
                        .tool_calls
                        .as_ref()
                        .is_some_and(|json| json.len() > INLINE_LIMIT),
            )
        } else {
            let mut message: PackedMessage =
                serde_json::from_slice(&self.payload).map_err(serialization_error)?;
            let spills = message.spill_content(transaction)?;
            (
                serde_json::to_vec(&message).map_err(serialization_error)?,
                spills,
            )
        };
        let head: i64 = transaction.query_row(
            "SELECT head FROM echo_product_conversation WHERE conversation_id = ?1 AND epoch = ?2 AND deleted = 0",
            params![conversation, epoch], |row| row.get(0),
        ).map_err(sql_error)?;
        if let Some(record) = read_record(transaction, conversation, epoch, key)? {
            if record.stored_envelope != self.stored_envelope
                || self
                    .created_at
                    .as_ref()
                    .is_some_and(|timestamp| timestamp != &record.created_at)
                || record.text(transaction)? != self.text
                || read_payload(transaction, record.inline, record.reference, MESSAGE_CODEC)?
                    != payload
            {
                return Err(MemoryError::SerializationError(
                    "message key has different content".into(),
                )
                .into());
            }
            return Ok(record.id);
        }
        let ordinal = head
            .checked_add(1)
            .ok_or_else(|| MemoryError::Unsupported("transcript position exhausted".into()))?;
        let (inline, reference) = if payload.len() <= INLINE_LIMIT {
            (Some(payload.as_slice()), None)
        } else {
            (
                None,
                Some(put_content(transaction, MESSAGE_CODEC, &payload)?),
            )
        };
        let (inline_text, text_reference) = match self.text.as_deref() {
            Some(text)
                if text.len() > INLINE_LIMIT
                    || (self.native_raw_count.is_some_and(|count| count > 0)
                        && text.len() > BLOCK_INLINE_LIMIT) =>
            {
                (
                    None,
                    Some(put_content(transaction, CODEC_TEXT, text.as_bytes())?),
                )
            }
            text => (text, None),
        };
        let native_payload_sha256 = self
            .native_metadata_count
            .map(|_| hex::encode(Sha256::digest(&payload)));
        transaction
            .execute(
                "INSERT INTO echo_product_message(conversation_id, epoch, message_key, role,
                    canonical_ordinal, inline_text, text_content_id, inline_payload, content_id,
                    stored_envelope, created_at, dialogue_visible, internal_display,
                    body_requires_confirmation, text_sha256, candidate_execution_id,
                    candidate_status_sha256, native_payload_sha256, native_raw_count,
                    native_approved_count, native_tool_call_count, native_metadata_count,
                    native_message_sha256, activity_bundle_digest, native_history_header,
                    large_tool_arguments)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                     COALESCE(?11, datetime('now', 'localtime')), ?12, ?13, ?14, ?15, ?16, ?17,
                     ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)",
                params![
                    conversation,
                    epoch,
                    key,
                    self.role,
                    ordinal,
                    inline_text,
                    text_reference,
                    inline,
                    reference,
                    self.stored_envelope,
                    self.created_at,
                    self.dialogue_visible,
                    self.internal_display,
                    self.body_requires_confirmation,
                    self.text
                        .as_deref()
                        .map(|text| hex::encode(Sha256::digest(text.as_bytes()))),
                    self.candidate_execution_id,
                    self.candidate_status_sha256,
                    native_payload_sha256,
                    self.native_raw_count,
                    self.native_approved_count,
                    self.native_tool_call_count,
                    self.native_metadata_count,
                    self.native_message_sha256,
                    self.activity_bundle_digest,
                    self.native_history_header,
                    large_tool_arguments,
                ],
            )
            .map_err(sql_error)?;
        let id = transaction.last_insert_rowid();
        if let (Some(status), Some(text)) = (&self.settled_coordinates, &self.text) {
            let workspace: Option<String> = transaction
                .query_row(
                    "SELECT workspace_id FROM echo_agent_database_metadata WHERE singleton = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(sql_error)?;
            if let Some(workspace) = workspace
                && let Some((source, stream, published)) =
                    crate::chat_event_log::persisted_final_answer(
                        transaction,
                        &workspace,
                        conversation,
                        status,
                        text,
                    )
                    .map_err(|error| MemoryError::IoError(error.to_string()))?
            {
                let settled: u64 =
                    status
                        .sequence
                        .parse()
                        .map_err(|error: std::num::ParseIntError| {
                            MemoryError::SerializationError(error.to_string())
                        })?;
                let credentials = echo_agent::utils::canonical_json::canonical_json_bytes(status)
                    .map_err(serialization_error)?;
                transaction.execute(
                    "UPDATE echo_product_message SET candidate_execution_id = ?2,
                         candidate_status_sha256 = ?3, published_turn_id = ?4, published_root_turn_id = ?5,
                         published_stream_id = ?6, published_sequence = ?7, native_settled = 1,
                         settled_request_id = ?8, settled_sequence = ?9, confirmed_turn_id = ?4,
                         final_body_confirmed = 1, dialogue_visible = 1
                     WHERE id = ?1",
                    params![id, status.execution_id, hex::encode(Sha256::digest(credentials)),
                        source.turn_id, source.root_turn_id, stream, echo_agent::sqlite::encode_sequence(published).as_slice(),
                        status.request_id, echo_agent::sqlite::encode_sequence(settled).as_slice()],
                ).map_err(sql_error)?;
            }
        }
        transaction.execute(
            "UPDATE echo_product_conversation SET head = ?3, updated_at = datetime('now', 'localtime')
             WHERE conversation_id = ?1 AND epoch = ?2",
            params![conversation, epoch, ordinal],
        ).map_err(sql_error)?;
        Ok(id)
    }
}

#[derive(Serialize, Deserialize)]
struct StoredEnvelope<T = PackedMessage> {
    native: Option<T>,
    native_text: Option<String>,
    text_from_row: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    restore_original_text: bool,
    attachments: Option<String>,
    attachment_overrides: serde_json::Map<String, serde_json::Value>,
    attachment_removals: Vec<String>,
    tool_calls: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    project_tool_calls: bool,
    tool_result: Option<String>,
}

fn serialization_error(error: serde_json::Error) -> MemoryError {
    MemoryError::SerializationError(error.to_string())
}

pub(super) fn projection_message_key(generation: &str, ordinal: u64) -> String {
    format!("projection:{ordinal}:{generation}")
}

fn load_message(
    connection: &Connection,
    conversation: &str,
    epoch: i64,
    key: &str,
) -> StorageResult<Option<Message>> {
    read_record(connection, conversation, epoch, key)?
        .map(|record| record.decode(connection))
        .transpose()
        .map(Option::flatten)
}

struct MessageRecord {
    id: i64,
    inline_text: Option<String>,
    text_reference: Option<String>,
    inline: Option<Vec<u8>>,
    reference: Option<String>,
    stored_envelope: bool,
    conversation: String,
    role: String,
    created_at: String,
}

impl MessageRecord {
    fn text(&self, connection: &Connection) -> StorageResult<Option<String>> {
        if let Some(reference) = &self.text_reference {
            let text = read_payload(connection, None, Some(reference.clone()), CODEC_TEXT)?;
            return Ok(Some(String::from_utf8(text).map_err(|error| {
                MemoryError::SerializationError(error.to_string())
            })?));
        }
        Ok(self.inline_text.clone())
    }

    fn decode(self, connection: &Connection) -> StorageResult<Option<Message>> {
        if self.stored_envelope {
            let stored = self.into_stored(connection)?;
            if stored
                .attachments_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
                .is_some_and(|meta| meta.get("_echo_message_version").is_some())
            {
                return echo_agent::memory::restore_message(&stored).map(Some);
            }
            return Ok(None);
        }
        let text = self.text(connection)?;
        let payload = read_payload(connection, self.inline, self.reference, MESSAGE_CODEC)?;
        Ok(Some(decode_message(
            connection,
            serde_json::from_slice(&payload).map_err(serialization_error)?,
            text,
        )?))
    }

    fn into_stored(self, connection: &Connection) -> StorageResult<StoredMessage> {
        self.into_stored_with_text(connection, true)
    }

    fn into_stored_with_text(
        self,
        connection: &Connection,
        restore_original: bool,
    ) -> StorageResult<StoredMessage> {
        let mut text = self.text(connection)?;
        let payload = read_payload(connection, self.inline, self.reference, MESSAGE_CODEC)?;
        let (attachments_json, tool_calls_json, tool_result_json) = if self.stored_envelope {
            let mut stored: StoredEnvelope =
                serde_json::from_slice(&payload).map_err(serialization_error)?;
            let attachments = match stored.native {
                Some(message) => {
                    let native_text = if stored.text_from_row {
                        text.clone()
                    } else {
                        stored.native_text
                    };
                    let native = decode_message(connection, message, native_text)?;
                    let standard =
                        echo_agent::memory::project_message(&self.conversation, &native)?;
                    if stored.project_tool_calls {
                        stored.tool_calls = standard.tool_calls_json;
                    }
                    let mut metadata: serde_json::Map<String, serde_json::Value> =
                        serde_json::from_str(standard.attachments_json.as_deref().unwrap_or("{}"))
                            .map_err(serialization_error)?;
                    for key in stored.attachment_removals {
                        metadata.remove(&key);
                    }
                    metadata.extend(stored.attachment_overrides);
                    Some(serde_json::to_string(&metadata).map_err(serialization_error)?)
                }
                None => {
                    if restore_original && stored.restore_original_text {
                        text = stored.native_text;
                    }
                    stored.attachments
                }
            };
            (attachments, stored.tool_calls, stored.tool_result)
        } else {
            let message = decode_message(
                connection,
                serde_json::from_slice(&payload).map_err(serialization_error)?,
                text.clone(),
            )?;
            let projected = echo_agent::memory::project_message(&self.conversation, &message)?;
            (
                projected.attachments_json,
                projected.tool_calls_json,
                projected.tool_result_json,
            )
        };
        Ok(StoredMessage {
            id: Some(self.id),
            conversation_id: self.conversation,
            role: self.role,
            content: text,
            attachments_json,
            tool_calls_json,
            tool_result_json,
            created_at: self.created_at,
        })
    }
}

fn decode_message(
    connection: &Connection,
    mut packed: PackedMessage,
    text: Option<String>,
) -> StorageResult<Message> {
    packed.restore_content(connection)?;
    let mut message = packed
        .unpack()
        .map_err(|error| MemoryError::SerializationError(error.to_string()))?;
    if let Some(text) = text {
        if !matches!(message.content, MessageContent::Empty) {
            return Err(
                MemoryError::SerializationError("message contains two bodies".into()).into(),
            );
        }
        message.content = MessageContent::Text(text);
    }
    Ok(message)
}

fn read_record_columns(
    row: &echo_agent::sqlite::rusqlite::Row<'_>,
) -> echo_agent::sqlite::rusqlite::Result<MessageRecord> {
    Ok(MessageRecord {
        id: row.get(0)?,
        inline_text: row.get(1)?,
        text_reference: row.get(2)?,
        inline: row.get(3)?,
        reference: row.get(4)?,
        stored_envelope: row.get(5)?,
        conversation: row.get(6)?,
        role: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn read_record(
    connection: &Connection,
    conversation: &str,
    epoch: i64,
    key: &str,
) -> StorageResult<Option<MessageRecord>> {
    Ok(connection
        .query_row(
            "SELECT id, inline_text, text_content_id, inline_payload, content_id,
                    stored_envelope, conversation_id, role, created_at FROM echo_product_message
         WHERE conversation_id = ?1 AND epoch = ?2 AND message_key = ?3",
            params![conversation, epoch, key],
            read_record_columns,
        )
        .optional()
        .map_err(sql_error)?)
}

fn read_payload(
    connection: &Connection,
    inline: Option<Vec<u8>>,
    reference: Option<String>,
    expected_codec: &str,
) -> StorageResult<Vec<u8>> {
    match (inline, reference) {
        (Some(inline), None) => return Ok(inline),
        (None, Some(reference)) => {
            if let Some((codec, bytes)) = get_content(connection, &reference)?
                && codec == expected_codec
            {
                return Ok(bytes);
            }
        }
        _ => {}
    }
    Err(MemoryError::SerializationError("invalid Echo message payload reference".into()).into())
}

#[derive(Serialize, Deserialize)]
pub(super) struct PackedMessage {
    message: Message,
    parts: Vec<AssistantMessageBlock>,
    raw: Option<Vec<usize>>,
    approved: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_argument_refs: Vec<Option<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    block_text_refs: Vec<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_text_ref: Option<String>,
}

// The publication, transcript and model window share the original text codec.
// Small payloads stay inline when a separate reference would cost more.
const BLOCK_INLINE_LIMIT: usize = 1024;

impl PackedMessage {
    fn spill_text(connection: &Connection, text: &mut String) -> StorageResult<Option<String>> {
        if text.len() <= BLOCK_INLINE_LIMIT {
            return Ok(None);
        }
        let id = echo_agent::sqlite::put_text(connection, text)?;
        text.clear();
        Ok(Some(id))
    }

    fn restore_text(connection: &Connection, id: String) -> StorageResult<String> {
        let bytes = read_payload(connection, None, Some(id), CODEC_TEXT)?;
        if bytes.len() <= BLOCK_INLINE_LIMIT {
            return Err(
                MemoryError::SerializationError("invalid native text reference".into()).into(),
            );
        }
        String::from_utf8(bytes)
            .map_err(|err| MemoryError::SerializationError(err.to_string()).into())
    }

    fn restore_blocks(&mut self, connection: &Connection) -> StorageResult<()> {
        if !self.block_text_refs.is_empty() {
            if self.parts.len() != self.block_text_refs.len() {
                return Err(MemoryError::SerializationError(
                    "native text reference count mismatch".into(),
                )
                .into());
            }
            for (block, id) in self
                .parts
                .iter_mut()
                .zip(std::mem::take(&mut self.block_text_refs))
            {
                if let Some(id) = id {
                    if !block.delta.is_empty() {
                        return Err(MemoryError::SerializationError(
                            "two native block bodies".into(),
                        )
                        .into());
                    }
                    block.delta = Self::restore_text(connection, id)?;
                }
            }
        }
        if let Some(id) = self.reasoning_text_ref.take() {
            if self.message.reasoning_content.as_deref() != Some("") {
                return Err(
                    MemoryError::SerializationError("conflicting reasoning bodies".into()).into(),
                );
            }
            self.message.reasoning_content = Some(Self::restore_text(connection, id)?);
        }
        Ok(())
    }

    pub(super) fn spill_content(&mut self, connection: &Connection) -> StorageResult<bool> {
        if self
            .parts
            .iter()
            .any(|part| part.delta.len() > BLOCK_INLINE_LIMIT)
        {
            self.block_text_refs = self
                .parts
                .iter_mut()
                .map(|block| Self::spill_text(connection, &mut block.delta))
                .collect::<StorageResult<_>>()?;
        }
        if let Some(reasoning) = &mut self.message.reasoning_content {
            self.reasoning_text_ref = Self::spill_text(connection, reasoning)?;
        }
        self.tool_argument_refs = tool_arguments::spill(connection, &mut self.message)?;
        Ok(!self.tool_argument_refs.is_empty())
    }

    pub(super) fn restore_content(&mut self, connection: &Connection) -> StorageResult<()> {
        self.restore_blocks(connection)?;
        tool_arguments::restore(
            connection,
            &mut self.message,
            std::mem::take(&mut self.tool_argument_refs),
        )
    }

    fn encode(message: Message) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&Self::pack(message)?)?)
    }

    pub(super) fn pack(mut message: Message) -> Result<Self> {
        let mut parts = Vec::new();
        let mut positions = HashMap::new();
        let mut pack = |view: Option<Vec<AssistantMessageBlock>>| -> Result<Option<Vec<usize>>> {
            view.map(|view| {
                view.into_iter()
                    .map(|part| {
                        let bytes = serde_json::to_vec(&part)?;
                        Ok(*positions.entry(bytes).or_insert_with(|| {
                            let position = parts.len();
                            parts.push(part);
                            position
                        }))
                    })
                    .collect()
            })
            .transpose()
        };
        let raw = pack(message.assistant_blocks.take())?;
        let approved = pack(message.approved_assistant_blocks.take())?;
        Ok(Self {
            message,
            parts,
            raw,
            approved,
            tool_argument_refs: Vec::new(),
            block_text_refs: Vec::new(),
            reasoning_text_ref: None,
        })
    }

    pub(super) fn unpack(self) -> Result<Message> {
        let Self {
            mut message,
            parts,
            raw,
            approved,
            ..
        } = self;
        let expand = |view: Option<Vec<usize>>| -> Result<Option<Vec<AssistantMessageBlock>>> {
            view.map(|view| {
                view.into_iter()
                    .map(|position| {
                        parts
                            .get(position)
                            .cloned()
                            .context("packed native position is invalid")
                    })
                    .collect()
            })
            .transpose()
        };
        message.assistant_blocks = expand(raw)?;
        message.approved_assistant_blocks = expand(approved)?;
        Ok(message)
    }
}
