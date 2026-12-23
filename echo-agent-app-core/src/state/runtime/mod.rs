//! Typed model windows stored on the same SQLite owner as the transcript.

use echo_agent::{
    error::{Result, RuntimeStateError},
    llm::types::Message,
    memory::PersistenceCallContext,
    sqlite::{
        DatabaseKind, SqliteDatabase,
        rusqlite::{Connection, OptionalExtension, Transaction, params},
    },
    state::AgentCheckpoint,
    utils::canonical_json::canonical_json_bytes,
};
use sha2::{Digest, Sha256};

use super::transcript::PackedMessage;

#[path = "managed.rs"]
mod managed;

pub(super) const CHECKPOINT_DDL: &str = r#"
CREATE TABLE echo_product_runtime_scope (
    conversation_id TEXT PRIMARY KEY,
    state BLOB NOT NULL
);

CREATE TABLE echo_product_runtime_checkpoint (
    runtime_state_id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK (epoch >= 0),
    revision INTEGER NOT NULL CHECK (revision > 0),
    operation_id TEXT NOT NULL,
    append_digest BLOB CHECK (length(append_digest) = 32),
    envelope BLOB,
    message_count INTEGER NOT NULL CHECK (message_count >= 0),
    retired_by TEXT,
    unmanaged_digest TEXT,
    CHECK (envelope IS NOT NULL OR message_count = 0),
    CHECK (retired_by IS NULL OR (envelope IS NULL AND unmanaged_digest IS NULL)),
    UNIQUE (runtime_state_id, conversation_id, epoch)
);
CREATE INDEX idx_echo_runtime_checkpoint_conversation
    ON echo_product_runtime_checkpoint(conversation_id, epoch);

CREATE TABLE echo_product_runtime_checkpoint_message (
    runtime_state_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    position INTEGER NOT NULL CHECK (position >= 0),
    message_key TEXT,
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    inline_message BLOB,
    CHECK ((message_key IS NULL) <> (inline_message IS NULL)),
    PRIMARY KEY (runtime_state_id, position),
    FOREIGN KEY (runtime_state_id, conversation_id, epoch)
        REFERENCES echo_product_runtime_checkpoint(runtime_state_id, conversation_id, epoch)
        ON DELETE CASCADE,
    FOREIGN KEY (conversation_id, epoch, message_key)
        REFERENCES echo_product_message(conversation_id, epoch, message_key)
);
CREATE INDEX idx_echo_checkpoint_message_target
    ON echo_product_runtime_checkpoint_message(conversation_id, epoch, message_key)
    WHERE message_key IS NOT NULL;
"#;

type LoadMessage = fn(&Connection, &str, i64, &str) -> Result<Option<Message>>;

fn pack_window_message(connection: &Connection, message: Message) -> Result<Vec<u8>> {
    let mut packed = PackedMessage::pack(message).map_err(|error| invalid(error.to_string()))?;
    packed.spill_content(connection)?;
    to_json(&packed)
}

fn unpack_window_message(connection: &Connection, bytes: &[u8]) -> Result<Message> {
    let mut packed: PackedMessage =
        serde_json::from_slice(bytes).map_err(|error| invalid(error.to_string()))?;
    packed.restore_content(connection)?;
    packed.unpack().map_err(|error| invalid(error.to_string()))
}

pub(super) fn validate_snapshot(connection: &Connection, load_message: LoadMessage) -> Result<()> {
    managed::validate_scopes(connection)?;
    let mut checkpoints = connection
        .prepare(
            "SELECT runtime_state_id FROM echo_product_runtime_checkpoint WHERE envelope IS NOT NULL",
        )
        .map_err(sqlite_error)?;
    let mut rows = checkpoints.query([]).map_err(sqlite_error)?;
    while let Some(row) = rows.next().map_err(sqlite_error)? {
        let state_id: String = row.get(0).map_err(sqlite_error)?;
        let record = checkpoint_record(connection, &state_id)?
            .ok_or_else(|| invalid("checkpoint disappeared during validation"))?;
        hydrate(connection, &state_id, record, load_message)?;
    }
    Ok(())
}

/// The original conversation epoch and model window revision captured by a producer.
pub struct CheckpointWrite {
    pub conversation_id: String,
    pub epoch: i64,
    pub expected_revision: i64,
    pub operation_id: String,
    pub checkpoint: AgentCheckpoint,
    /// One entry per model window occurrence. Context-only messages have no transcript key.
    pub transcript_keys: Vec<Option<String>>,
}

pub struct Checkpoint {
    pub revision: i64,
    pub checkpoint: AgentCheckpoint,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CheckpointOutcome {
    Updated(i64),
    AlreadyCurrent(i64),
    RevisionConflict(i64),
    StaleConversation,
}

/// Persistence used by a captured workspace owner. Callers supply the transcript
/// loader used for the same application format and the producer's scoped IDs.
#[derive(Clone)]
pub struct RuntimeStore {
    database: SqliteDatabase,
    load_message: LoadMessage,
}

impl RuntimeStore {
    #[cfg(test)]
    pub(crate) fn database_for_test(&self) -> &SqliteDatabase {
        &self.database
    }

    pub(super) fn new(database: SqliteDatabase, load_message: LoadMessage) -> Result<Self> {
        if database.kind() != DatabaseKind::Workspace {
            return Err(invalid("a model window requires a workspace database"));
        }
        Ok(Self {
            database,
            load_message,
        })
    }

    pub async fn load(
        &self,
        context: Option<PersistenceCallContext>,
        conversation_id: &str,
        epoch: i64,
        runtime_state_id: &str,
    ) -> Result<Option<Checkpoint>> {
        let conversation_id = conversation_id.to_owned();
        let runtime_state_id = runtime_state_id.to_owned();
        let load_message = self.load_message;
        self.database
            .read(context, move |connection| {
                let snapshot = connection.unchecked_transaction().map_err(sqlite_error)?;
                if !current_conversation(&snapshot, &conversation_id, epoch)? {
                    return Ok(None);
                }
                let Some(record) = checkpoint_record(&snapshot, &runtime_state_id)? else {
                    return Ok(None);
                };
                if !record.belongs_to(&conversation_id, epoch) || record.envelope.is_none() {
                    return Ok(None);
                }
                hydrate(&snapshot, &runtime_state_id, record, load_message).map(Some)
            })
            .await
    }

    pub async fn compare_and_save(
        &self,
        context: Option<PersistenceCallContext>,
        write: CheckpointWrite,
    ) -> Result<CheckpointOutcome> {
        self.commit_with_transcript(context, &self.database, write, None, |_| Ok(()))
            .await
    }

    /// Check the epoch and revision before publishing transcript messages. The
    /// append and window both roll back if either write returns an error.
    pub async fn commit_with_transcript(
        &self,
        context: Option<PersistenceCallContext>,
        transcript_owner: &SqliteDatabase,
        write: CheckpointWrite,
        append_digest: Option<[u8; 32]>,
        append: impl FnOnce(&Transaction<'_>) -> Result<()> + Send + 'static,
    ) -> Result<CheckpointOutcome> {
        if !self.database.same_owner(transcript_owner) {
            return Err(invalid("model window and transcript owners differ"));
        }
        let write = PreparedWrite::new(write, append_digest)?;
        let load_message = self.load_message;
        self.database
            .transaction(context, move |transaction| {
                write.commit(transaction, load_message, append)
            })
            .await
    }
}

struct PreparedWrite {
    conversation_id: String,
    epoch: i64,
    expected_revision: i64,
    next_revision: i64,
    operation_id: String,
    append_digest: Option<[u8; 32]>,
    runtime_state_id: String,
    envelope: Vec<u8>,
    messages: Vec<PreparedMessage>,
    message_count: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct PreparedMessage {
    key: Option<String>,
    digest: Vec<u8>,
    inline: Option<Vec<u8>>,
}

impl PreparedWrite {
    fn new(write: CheckpointWrite, append_digest: Option<[u8; 32]>) -> Result<Self> {
        let CheckpointWrite {
            conversation_id,
            epoch,
            expected_revision,
            operation_id,
            mut checkpoint,
            transcript_keys,
        } = write;
        if conversation_id.trim().is_empty()
            || checkpoint.conversation_id.trim().is_empty()
            || epoch < 0
            || expected_revision < 0
            || operation_id.trim().is_empty()
            || transcript_keys
                .iter()
                .flatten()
                .any(|key| key.trim().is_empty())
        {
            return Err(invalid("invalid model window identity or revision"));
        }
        checkpoint.restore_managed_runtime_payload()?;
        if checkpoint.payload.pending_transcript_projection.is_some() {
            return Err(invalid("model window has an unsettled transcript append"));
        }
        if checkpoint.payload.messages.len() != transcript_keys.len() {
            return Err(invalid(
                "model window occurrence count does not match its message keys",
            ));
        }
        let messages = std::mem::take(&mut checkpoint.payload.messages)
            .into_iter()
            .zip(transcript_keys)
            .map(|(message, key)| {
                let bytes = to_json(&message)?;
                let digest = Sha256::digest(&bytes).to_vec();
                let inline = key.is_none().then_some(bytes);
                Ok(PreparedMessage {
                    key,
                    digest,
                    inline,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let message_count =
            i64::try_from(messages.len()).map_err(|_| invalid("too many model window messages"))?;
        let next_revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| invalid("model window revision exhausted"))?;
        let envelope = to_json(&checkpoint)?;
        Ok(Self {
            conversation_id,
            epoch,
            expected_revision,
            next_revision,
            operation_id,
            append_digest,
            runtime_state_id: checkpoint.conversation_id,
            envelope,
            messages,
            message_count,
        })
    }

    fn commit(
        self,
        transaction: &Transaction<'_>,
        load_message: LoadMessage,
        append: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<CheckpointOutcome> {
        use CheckpointOutcome::*;
        if !current_conversation(transaction, &self.conversation_id, self.epoch)? {
            return Ok(StaleConversation);
        }
        let record = checkpoint_record(transaction, &self.runtime_state_id)?;
        if record
            .as_ref()
            .is_some_and(|row| !row.belongs_to(&self.conversation_id, self.epoch))
        {
            return Err(invalid(
                "runtime state id already belongs to another conversation epoch",
            ));
        }
        let current = record.as_ref().map_or(0, |row| row.revision);
        if let Some(record) =
            record.filter(|row| row.operation_id == self.operation_id && row.envelope.is_some())
        {
            let messages =
                checkpoint_messages(transaction, &self.runtime_state_id, record.message_count)?;
            if current != self.next_revision
                || record.envelope.as_deref() != Some(self.envelope.as_slice())
                || messages.len() != self.messages.len()
                || messages
                    .iter()
                    .zip(&self.messages)
                    .any(|(stored, next)| stored.key != next.key || stored.digest != next.digest)
                || record.append_digest.as_deref()
                    != self.append_digest.as_ref().map(|digest| digest.as_slice())
            {
                return Err(invalid(
                    "checkpoint operation id was reused for a different write",
                ));
            }
            hydrate_messages(transaction, &record, messages, load_message)?;
            return Ok(AlreadyCurrent(current));
        }
        if current != self.expected_revision {
            return Ok(RevisionConflict(current));
        }
        append(transaction)?;
        self.save(transaction, load_message)?;
        Ok(Updated(current + 1))
    }

    fn save(self, transaction: &Transaction<'_>, load_message: LoadMessage) -> Result<()> {
        transaction
            .execute(
                "INSERT INTO echo_product_runtime_checkpoint(
                     runtime_state_id, conversation_id, epoch, revision, operation_id, append_digest,
                     envelope, message_count
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(runtime_state_id) DO UPDATE SET
                     epoch = excluded.epoch, revision = excluded.revision,
                     operation_id = excluded.operation_id,
                     append_digest = excluded.append_digest,
                     envelope = excluded.envelope, message_count = excluded.message_count,
                     unmanaged_digest = NULL",
                params![
                    self.runtime_state_id, self.conversation_id, self.epoch, self.next_revision,
                    self.operation_id, self.append_digest.as_ref().map(|digest| digest.as_slice()),
                    self.envelope, self.message_count
                ],
            )
            .map_err(sqlite_error)?;
        let mut upsert = transaction
            .prepare_cached(
                "INSERT INTO echo_product_runtime_checkpoint_message(
                     runtime_state_id, conversation_id, epoch, position, message_key, digest, inline_message
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(runtime_state_id, position) DO UPDATE SET
                     message_key = excluded.message_key, digest = excluded.digest, inline_message = excluded.inline_message
                 WHERE message_key IS NOT excluded.message_key
                    OR digest IS NOT excluded.digest OR inline_message IS NOT excluded.inline_message",
            )
            .map_err(sqlite_error)?;
        for (position, message) in (0i64..self.message_count).zip(self.messages) {
            let inline = message
                .inline
                .as_deref()
                .map(|bytes| {
                    let value = serde_json::from_slice(bytes)
                        .map_err(|error| invalid(error.to_string()))?;
                    pack_window_message(transaction, value)
                })
                .transpose()?;
            let affected = upsert
                .execute(params![
                    self.runtime_state_id,
                    self.conversation_id,
                    self.epoch,
                    position,
                    message.key,
                    message.digest,
                    inline,
                ])
                .map_err(sqlite_error)?;
            // A reference already validated for the same immutable transcript
            // row and window position retains that proof.
            if let Some(key) = message.key.as_deref()
                && affected != 0
            {
                let value = load_message(transaction, &self.conversation_id, self.epoch, key)?
                    .ok_or_else(|| invalid("checkpoint transcript message is missing"))?;
                if Sha256::digest(to_json(&value)?)[..] != message.digest {
                    return Err(invalid(
                        "checkpoint transcript message does not match model window",
                    ));
                }
            }
        }
        transaction
            .execute(
                "DELETE FROM echo_product_runtime_checkpoint_message WHERE runtime_state_id = ?1 AND position >= ?2",
                params![self.runtime_state_id, self.message_count],
            )
            .map_err(sqlite_error)?;
        Ok(())
    }
}

struct CheckpointRecord {
    conversation_id: String,
    epoch: i64,
    revision: i64,
    operation_id: String,
    append_digest: Option<Vec<u8>>,
    envelope: Option<Vec<u8>>,
    message_count: i64,
    retired_by: Option<String>,
    unmanaged_digest: Option<String>,
}

impl CheckpointRecord {
    fn belongs_to(&self, conversation_id: &str, epoch: i64) -> bool {
        self.conversation_id == conversation_id && self.epoch == epoch
    }
}

fn checkpoint_record(
    connection: &Connection,
    runtime_state_id: &str,
) -> Result<Option<CheckpointRecord>> {
    connection
        .query_row(
            "SELECT conversation_id, epoch, revision, operation_id, append_digest, envelope,
                    message_count, retired_by, unmanaged_digest
             FROM echo_product_runtime_checkpoint WHERE runtime_state_id = ?1",
            params![runtime_state_id],
            |row| {
                Ok(CheckpointRecord {
                    conversation_id: row.get(0)?,
                    epoch: row.get(1)?,
                    revision: row.get(2)?,
                    operation_id: row.get(3)?,
                    append_digest: row.get(4)?,
                    envelope: row.get(5)?,
                    message_count: row.get(6)?,
                    retired_by: row.get(7)?,
                    unmanaged_digest: row.get(8)?,
                })
            },
        )
        .optional()
        .map_err(|error| sqlite_error(error).into())
}

fn current_conversation(connection: &Connection, conversation: &str, epoch: i64) -> Result<bool> {
    connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM echo_product_conversation
                 WHERE conversation_id = ?1 AND epoch = ?2 AND deleted = 0
             )",
            params![conversation, epoch],
            |row| row.get(0),
        )
        .map_err(|error| sqlite_error(error).into())
}

fn checkpoint_messages(
    connection: &Connection,
    runtime_state_id: &str,
    message_count: i64,
) -> Result<Vec<PreparedMessage>> {
    let mut statement = connection
        .prepare_cached(
            "SELECT position, message_key, digest, inline_message
             FROM echo_product_runtime_checkpoint_message WHERE runtime_state_id = ?1 ORDER BY position",
        )
        .map_err(sqlite_error)?;
    let mut rows = statement
        .query(params![runtime_state_id])
        .map_err(sqlite_error)?;
    let mut messages = Vec::new();
    let mut next_position = 0i64;
    while let Some(row) = rows.next().map_err(sqlite_error)? {
        let position: i64 = row.get(0).map_err(sqlite_error)?;
        if position != next_position || position >= message_count {
            return Err(invalid("checkpoint contains an invalid message position"));
        }
        messages.push(PreparedMessage {
            key: row.get(1).map_err(sqlite_error)?,
            digest: row.get(2).map_err(sqlite_error)?,
            inline: row.get(3).map_err(sqlite_error)?,
        });
        next_position += 1;
    }
    if next_position != message_count {
        return Err(invalid("checkpoint message window is incomplete"));
    }
    Ok(messages)
}

fn hydrate(
    connection: &Connection,
    runtime_state_id: &str,
    record: CheckpointRecord,
    load_message: LoadMessage,
) -> Result<Checkpoint> {
    let envelope = record
        .envelope
        .as_deref()
        .ok_or_else(|| invalid("checkpoint is missing its model window"))?;
    let mut checkpoint: AgentCheckpoint =
        serde_json::from_slice(envelope).map_err(|error| invalid(error.to_string()))?;
    if checkpoint.conversation_id != runtime_state_id
        || checkpoint.payload.pending_transcript_projection.is_some()
        || !checkpoint.payload.messages.is_empty()
    {
        return Err(invalid("checkpoint envelope has invalid identity or state"));
    }
    let messages = checkpoint_messages(connection, runtime_state_id, record.message_count)?;
    checkpoint.payload.messages = hydrate_messages(connection, &record, messages, load_message)?;
    checkpoint.restore_managed_runtime_payload()?;
    Ok(Checkpoint {
        revision: record.revision,
        checkpoint,
    })
}

fn hydrate_messages(
    connection: &Connection,
    record: &CheckpointRecord,
    messages: Vec<PreparedMessage>,
    load_message: LoadMessage,
) -> Result<Vec<Message>> {
    messages
        .into_iter()
        .map(|message| {
            let (value, bytes) = match (message.key, message.inline) {
                (Some(key), None) => {
                    let value =
                        load_message(connection, &record.conversation_id, record.epoch, &key)?
                            .ok_or_else(|| {
                                invalid("checkpoint refers to a missing transcript message")
                            })?;
                    let bytes = to_json(&value)?;
                    (value, bytes)
                }
                (None, Some(bytes)) => {
                    let value = unpack_window_message(connection, &bytes)?;
                    let bytes = to_json(&value)?;
                    (value, bytes)
                }
                _ => return Err(invalid("checkpoint message has an invalid storage form")),
            };
            if Sha256::digest(bytes)[..] != message.digest {
                return Err(invalid(
                    "checkpoint message digest disagrees with its content",
                ));
            }
            Ok(value)
        })
        .collect()
}

fn to_json(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    canonical_json_bytes(value).map_err(|error| invalid(error.to_string()))
}

pub(super) fn visit_inline_checkpoint_messages(
    connection: &Connection,
    mut visit: impl FnMut(&Message) -> Result<()>,
) -> Result<()> {
    let mut statement = connection
        .prepare(
            "SELECT inline_message, digest
             FROM echo_product_runtime_checkpoint_message WHERE inline_message IS NOT NULL",
        )
        .map_err(sqlite_error)?;
    let mut rows = statement.query([]).map_err(sqlite_error)?;
    while let Some(row) = rows.next().map_err(sqlite_error)? {
        let bytes: Vec<u8> = row.get(0).map_err(sqlite_error)?;
        let digest: Vec<u8> = row.get(1).map_err(sqlite_error)?;
        let message = unpack_window_message(connection, &bytes)?;
        if Sha256::digest(to_json(&message)?)[..] != digest {
            return Err(invalid(
                "checkpoint message digest disagrees with its content",
            ));
        }
        visit(&message)?;
    }
    Ok(())
}

/// Release message references before the transcript owner removes the epoch.
/// During a managed retirement, retain membership until its captured manifest settles.
pub(super) fn evict_conversation_checkpoints(
    transaction: &Transaction<'_>,
    conversation: &str,
    epoch: i64,
) -> Result<()> {
    managed::evict_conversation_checkpoints(transaction, conversation, epoch)
}

/// An import changes the transcript epoch before the runtime commits the new
/// window. Preserve the previous checkpoint as a self-contained recovery input.
pub(super) fn detach_import_checkpoint_messages(
    transaction: &Transaction<'_>,
    conversation: &str,
    epoch: i64,
    load_message: LoadMessage,
) -> Result<()> {
    let mut statement = transaction
        .prepare_cached(
            "SELECT runtime_state_id, position, message_key, digest
         FROM echo_product_runtime_checkpoint_message
         WHERE conversation_id = ?1 AND epoch = ?2 AND message_key IS NOT NULL",
        )
        .map_err(sqlite_error)?;
    let references = statement
        .query_map(params![conversation, epoch], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            ))
        })
        .map_err(sqlite_error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sqlite_error)?;
    for (runtime, position, key, digest) in references {
        let message = load_message(transaction, conversation, epoch, &key)?
            .ok_or_else(|| invalid("import checkpoint references a missing transcript message"))?;
        let bytes = to_json(&message)?;
        if Sha256::digest(&bytes)[..] != digest {
            return Err(invalid(
                "import checkpoint reference disagrees with the model window",
            ));
        }
        transaction
            .execute(
                "UPDATE echo_product_runtime_checkpoint_message
             SET message_key = NULL, inline_message = ?3
             WHERE runtime_state_id = ?1 AND position = ?2",
                params![
                    runtime,
                    position,
                    pack_window_message(transaction, message)?
                ],
            )
            .map_err(sqlite_error)?;
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> echo_agent::error::ReactError {
    RuntimeStateError::SerializationError(message.into()).into()
}

fn sqlite_error(error: echo_agent::sqlite::rusqlite::Error) -> RuntimeStateError {
    RuntimeStateError::Io(error.to_string())
}
