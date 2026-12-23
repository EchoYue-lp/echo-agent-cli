//! Row-level persistence of one TaskRun's current state.
//!
//! Every write in this module happens inside the caller's
//! `SqliteDatabase::transaction_blocking` so the current rows, their content
//! references and the original operation receipt commit or roll back together.

use echo_agent::sqlite::rusqlite::{Connection, OptionalExtension, params};
use echo_agent::sqlite::{
    CODEC_JSON, SqliteDatabase, decode_sequence, encode_sequence, get_content, put_json,
};
use serde::Serialize;

use super::super::event_rebuild::{EventFoldResidual, EventFoldState};
use super::super::types::{BackgroundCellState, RuntimeTaskEvent, TaskRun};
use super::records::ShadowError;
use super::state::{
    TaskRecordKind, TaskRuntimeAuthorityRecord, TaskRuntimeCurrentState, TaskRuntimeDeletion,
};

/// One finite history record that belongs to the commit being written.
pub(super) enum TaskRuntimePendingRecord {
    Event {
        event: std::sync::Arc<RuntimeTaskEvent>,
        position: u64,
    },
    Fact {
        kind: TaskRecordKind,
        record_id: String,
        status: Option<String>,
        position: u64,
        payload: serde_json::Value,
    },
}

/// The result value an operation receipt points at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct TaskRuntimeOperationResult {
    pub(crate) run_id: String,
    pub(crate) operation_id: String,
    pub(crate) operation_kind: String,
    pub(crate) resulting_revision: u64,
    pub(crate) head_sequence: u64,
    pub(crate) applied_sequences: Vec<u64>,
}

/// What a commit asks the store to persist.
pub(super) struct TaskRuntimeCommitRequest<'a> {
    pub(crate) operation_id: &'a str,
    pub(crate) operation_kind: &'a str,
    pub(crate) request_digest: [u8; 32],
    pub(crate) durable_receipt: bool,
    pub(crate) expected_revision: u64,
    pub(crate) next: &'a TaskRuntimeCurrentState,
    pub(crate) records: &'a [TaskRuntimePendingRecord],
    /// Sequences this operation commits, in order. Empty for a delete.
    pub(crate) applied_sequences: &'a [u64],
}

/// The receipt of a committed (or already committed) operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskRuntimeStoredReceipt {
    pub(crate) operation_id: String,
    pub(crate) resulting_revision: u64,
    #[cfg(test)]
    pub(crate) result_content_id: String,
    pub(crate) replayed: bool,
    /// The receipt payload that was actually stored with the operation, so a
    /// replay answers with the original head/sequences instead of guessing.
    pub(crate) result: TaskRuntimeOperationResult,
}

/// Durable form of one run's bookkeeping as the rows currently record it.
///
/// Reads compare this cheap projection with the in-memory authority so a run
/// deleted or advanced by another store is noticed without replaying anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TaskRuntimeRowVersion {
    pub(crate) revision: u64,
    pub(crate) head_sequence: u64,
    pub(crate) deleted: bool,
}

fn sql_error(context: &str, error: echo_agent::sqlite::rusqlite::Error) -> ShadowError {
    ShadowError::Io(format!("{context}: {error}"))
}

fn content<T: Serialize + ?Sized>(
    connection: &Connection,
    value: &T,
) -> Result<String, ShadowError> {
    put_json(connection, CODEC_JSON, value).map_err(|error| ShadowError::Encode(error.to_string()))
}

fn decode_content<T: serde::de::DeserializeOwned>(
    connection: &Connection,
    content_id: &str,
) -> Result<T, ShadowError> {
    let (codec, bytes) = get_content(connection, content_id)
        .map_err(|error| ShadowError::Decode(error.to_string()))?
        .ok_or_else(|| {
            ShadowError::Decode(format!(
                "TaskRuntime content {content_id} is missing from this database"
            ))
        })?;
    if codec == super::super::terminal_records::TASK_TEXT_CODEC {
        let value = super::super::terminal_records::decode_runtime_text(connection, &bytes)?;
        return serde_json::from_value(value)
            .map_err(|error| ShadowError::Decode(error.to_string()));
    }
    if codec != CODEC_JSON {
        return Err(ShadowError::Decode(format!(
            "TaskRuntime content {content_id} has codec '{codec}', expected '{CODEC_JSON}'"
        )));
    }
    decode_json(content_id, &bytes)
}

fn decode_json<T: serde::de::DeserializeOwned>(
    content_id: &str,
    bytes: &[u8],
) -> Result<T, ShadowError> {
    serde_json::from_slice(bytes).map_err(|error| {
        ShadowError::Decode(format!(
            "TaskRuntime content {content_id} is invalid: {error}"
        ))
    })
}

// Bind a decoded current value to the row that selected it. A valid content
// hash alone cannot detect a local bug that attaches another entity's blob.
const RUN_HEADER_COLUMNS: &str = "r.run_id,r.workspace_id,r.conversation_id,r.status,r.revision,goal.goal_revision,r.payload_content_id,r.created_at,r.updated_at";

struct RunHeader {
    run_id: String,
    workspace_id: String,
    conversation_id: String,
    status: String,
    revision: Vec<u8>,
    goal_revision: Vec<u8>,
    payload_content_id: String,
    created_at: String,
    updated_at: String,
}

/// Candidate address of an existing run, without hydrating its goal or state.
/// This is only owner selection: the selected original runtime must validate
/// the complete current TaskRun before executing a control action.
#[cfg(any(feature = "channels", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunOwnerHeader {
    pub(crate) run_id: String,
    pub(crate) workspace_id: String,
    pub(crate) conversation_id: String,
}

// Candidate discovery must not read a damaged, arbitrarily large authority
// blob. Ordinary authority records contain only scope, revision and head.
#[cfg(any(feature = "channels", test))]
const MAX_OWNER_AUTHORITY_BYTES: i64 = 65_536;

/// Point-select the original local owner from an already-open SQL scope.
/// No TaskRuntimeStore, schema, replay, Agent or runtime registry is created.
#[cfg(any(feature = "channels", test))]
pub(crate) fn load_run_owner_header(
    database: &SqliteDatabase,
    logical_scope: &str,
    run_id: &str,
) -> Result<Option<RunOwnerHeader>, super::super::StoreError> {
    if run_id.trim().is_empty() || logical_scope.trim().is_empty() {
        return Err(super::super::StoreError::InvalidPlan(
            "run owner lookup requires an explicit run id and logical scope".into(),
        ));
    }
    read_with(database, |connection| {
        read_run_owner_header_in_connection(connection, logical_scope, run_id)
    })
    .map_err(Into::into)
}

#[cfg(any(feature = "channels", test))]
fn read_run_owner_header_in_connection(
    connection: &Connection,
    logical_scope: &str,
    run_id: &str,
) -> Result<Option<RunOwnerHeader>, ShadowError> {
    let sql = run_owner_point_query();
    let selected = connection
        .query_row(&sql, params![run_id, logical_scope], |row| {
            Ok((
                RunHeader::from_row(row)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, Option<Vec<u8>>>(12)?,
                row.get::<_, bool>(13)?,
            ))
        })
        .optional()
        .map_err(|error| sql_error("point-select TaskRuntime owner", error))?;
    let Some((header, codec, recorded_length, physical_length, sha256, deleted)) = selected else {
        let foreign: Option<String> = connection
            .query_row(
                "SELECT workspace_id FROM echo_product_task_run WHERE run_id=?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| sql_error("check foreign TaskRuntime owner namespace", error))?;
        if foreign.is_some() {
            return Err(ShadowError::Rebuild(format!(
                "TaskRuntime run {run_id} belongs to another workspace scope"
            )));
        }
        return Ok(None);
    };
    if header.run_id != run_id
        || header.workspace_id != logical_scope
        || header.conversation_id.trim().is_empty()
        || header.revision()? == 0
        || header.payload_content_id.trim().is_empty()
        || super::super::types::TaskRunStatus::from_str(&header.status).is_none()
        || chrono::DateTime::parse_from_rfc3339(&header.created_at).is_err()
        || chrono::DateTime::parse_from_rfc3339(&header.updated_at).is_err()
        || codec.as_deref() != Some(CODEC_JSON)
        || recorded_length.is_none_or(|length| length <= 0)
        || recorded_length != physical_length
        || sha256.as_ref().is_none_or(|sha| sha.len() != 32)
    {
        return Err(ShadowError::Decode(format!(
            "TaskRuntime run {run_id} has invalid current owner/content header metadata"
        )));
    }
    // 点查归属仅解析小标量，不读取完整 Goal 或历史正文。
    read_sequence(header.goal_revision.clone())?;
    type AuthorityContentRow = (Option<String>, Option<i64>, Option<i64>, Option<Vec<u8>>);
    let authority: Option<AuthorityContentRow> = connection.query_row(
        "SELECT b.codec,b.byte_length,length(b.payload),b.sha256 FROM echo_product_task_record a LEFT JOIN echo_agent_content_blob b ON b.content_id=a.payload_content_id WHERE a.run_id=?1 AND a.record_kind='authority' AND a.record_id='current'",
        [run_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
    ).optional().map_err(|error|sql_error("point-select TaskRuntime owner authority header",error))?;
    let Some((codec, length, physical, sha)) = authority else {
        return Err(ShadowError::Decode(format!(
            "TaskRuntime run {run_id} has no current owner authority"
        )));
    };
    if codec.as_deref() != Some(CODEC_JSON)
        || length.is_none_or(|length| !(1..=MAX_OWNER_AUTHORITY_BYTES).contains(&length))
        || length != physical
        || sha.as_ref().is_none_or(|sha| sha.len() != 32)
    {
        return Err(ShadowError::Decode(format!(
            "TaskRuntime run {run_id} has invalid current authority content metadata"
        )));
    }
    let extra:bool=connection.query_row("SELECT EXISTS(SELECT 1 FROM echo_product_task_record WHERE run_id=?1 AND record_kind='authority' AND record_id<>'current')",[run_id],|row|row.get(0))
        .map_err(|error|sql_error("check current owner authority cardinality",error))?;
    if extra {
        return Err(ShadowError::Decode(format!(
            "TaskRuntime run {run_id} has conflicting owner authority records"
        )));
    }
    let authority = load_authority_record(connection, &header)?;
    if authority.head_sequence == 0 {
        return Err(ShadowError::Decode(format!(
            "TaskRuntime run {run_id} has no committed current head"
        )));
    }
    if deleted {
        return Ok(None);
    }
    // The large TaskRun payload's full digest and embedded identity are checked
    // only after unique owner selection by the original current-task reader.
    Ok(Some(RunOwnerHeader {
        run_id: header.run_id,
        workspace_id: header.workspace_id,
        conversation_id: header.conversation_id,
    }))
}

#[cfg(any(feature = "channels", test))]
pub(super) fn run_owner_point_query() -> String {
    format!(
        "SELECT {RUN_HEADER_COLUMNS},b.codec,b.byte_length,length(b.payload),b.sha256,EXISTS(SELECT 1 FROM echo_product_task_record d WHERE d.run_id=r.run_id AND d.record_kind='deletion') FROM echo_product_task_run r LEFT JOIN echo_product_task_goal goal ON goal.run_id=r.run_id LEFT JOIN echo_agent_content_blob b ON b.content_id=r.payload_content_id WHERE r.run_id=?1 AND r.workspace_id=?2"
    )
}

impl RunHeader {
    fn from_row(
        row: &echo_agent::sqlite::rusqlite::Row<'_>,
    ) -> echo_agent::sqlite::rusqlite::Result<Self> {
        Ok(Self {
            run_id: row.get(0)?,
            workspace_id: row.get(1)?,
            conversation_id: row.get(2)?,
            status: row.get(3)?,
            revision: row.get(4)?,
            goal_revision: row.get(5)?,
            payload_content_id: row.get(6)?,
            created_at: row.get(7)?,
            updated_at: row.get(8)?,
        })
    }

    fn revision(&self) -> Result<u64, ShadowError> {
        read_sequence(self.revision.clone())
    }

    fn decode_run(&self, connection: &Connection) -> Result<TaskRun, ShadowError> {
        let run: TaskRun = decode_content(connection, &self.payload_content_id)?;
        self.validate_run(&run)?;
        let goal_reference: String = connection
            .query_row(
                "SELECT goal_content_id FROM echo_product_task_run r JOIN echo_product_task_goal USING(run_id) WHERE r.run_id=?1 AND r.workspace_id=?2",
                params![self.run_id, self.workspace_id],
                |row| row.get(0),
            )
            .map_err(|error| sql_error("read current Goal reference", error))?;
        let (codec, bytes) = get_content(connection, &goal_reference)
            .map_err(|error| ShadowError::Decode(error.to_string()))?
            .ok_or_else(|| ShadowError::Decode("current Goal content is missing".into()))?;
        Self::validate_goal(run, &codec, &bytes)
    }

    fn validate_run(&self, run: &TaskRun) -> Result<(), ShadowError> {
        if run.run_id != self.run_id
            || run.workspace_id != self.workspace_id
            || run.conversation_id != self.conversation_id
            || run.status.as_str() != self.status
            || run.goal_revision != read_sequence(self.goal_revision.clone())?
            || run
                .created_at
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
                != self.created_at
            || run
                .updated_at
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
                != self.updated_at
        {
            return Err(ShadowError::Decode(format!(
                "TaskRuntime run {} content disagrees with its current row identity/status",
                self.run_id
            )));
        }
        Ok(())
    }

    fn validate_goal(run: TaskRun, codec: &str, bytes: &[u8]) -> Result<TaskRun, ShadowError> {
        if codec != echo_agent::sqlite::CODEC_TEXT || bytes != run.goal.as_bytes() {
            return Err(ShadowError::Decode(
                "current Goal FK differs from its typed original text".into(),
            ));
        }
        Ok(run)
    }
}

fn read_run_header(
    connection: &Connection,
    run_id: &str,
    scope_id: &str,
) -> Result<Option<RunHeader>, ShadowError> {
    let header = connection
        .query_row(
            &format!("SELECT {RUN_HEADER_COLUMNS} FROM echo_product_task_run r LEFT JOIN echo_product_task_goal goal ON goal.run_id=r.run_id WHERE r.run_id=?1"),
            [run_id],
            RunHeader::from_row,
        )
        .optional()
        .map_err(|error| sql_error("read TaskRuntime run header", error))?;
    // Reject the other logical namespace before decoding any of its content.
    // The physical database owner lease is deliberately shared by these stores.
    if header
        .as_ref()
        .is_some_and(|header| header.workspace_id != scope_id)
    {
        return Err(ShadowError::Rebuild(format!(
            "TaskRuntime run {run_id} belongs to another workspace scope"
        )));
    }
    Ok(header)
}

pub(crate) fn visit_snapshot_attachments(
    connection: &Connection,
    mut visit: impl FnMut(&std::path::Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut statement = connection.prepare(&format!(
        "SELECT {RUN_HEADER_COLUMNS} FROM echo_product_task_run r LEFT JOIN echo_product_task_goal goal ON goal.run_id=r.run_id
         WHERE NOT EXISTS (SELECT 1 FROM echo_product_task_record d
                           WHERE d.run_id = r.run_id AND d.record_kind = ?1)"
    ))?;
    let rows = statement.query_map([TaskRecordKind::Deletion.as_str()], RunHeader::from_row)?;
    for row in rows {
        for attachment in row?.decode_run(connection)?.attachments {
            visit(&attachment.path)?;
        }
    }
    Ok(())
}

pub(crate) fn visit_snapshot_run_command_cells(
    connection: &Connection,
    mut visit: impl FnMut(&BackgroundCellState) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut statement = connection.prepare(
        "SELECT r.run_id, r.workspace_id FROM echo_product_task_run r
         WHERE NOT EXISTS (SELECT 1 FROM echo_product_task_record d
                           WHERE d.run_id = r.run_id AND d.record_kind = ?1)",
    )?;
    let mut rows = statement.query([TaskRecordKind::Deletion.as_str()])?;
    while let Some(row) = rows.next()? {
        let run_id: String = row.get(0)?;
        let scope: String = row.get(1)?;
        let snapshot =
            load_run_state_in_connection(connection, &scope, &run_id)?.ok_or_else(|| {
                anyhow::anyhow!("command cell owner missing from the snapshot: {run_id}")
            })?;
        for cell in &snapshot.background_cells {
            if !cell.is_active() {
                visit(cell)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn visit_snapshot_run_artifact_paths(
    connection: &Connection,
    mut visit: impl FnMut(&std::path::Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use super::super::types::Artifact;

    let mut statement = connection.prepare(
        "SELECT r.run_id FROM echo_product_task_run r
         WHERE NOT EXISTS (SELECT 1 FROM echo_product_task_record d
                           WHERE d.run_id = r.run_id AND d.record_kind = ?1)
           AND EXISTS (SELECT 1 FROM echo_product_task_record a
                       WHERE a.run_id = r.run_id AND a.record_kind = 'artifact')",
    )?;
    let mut rows = statement.query([TaskRecordKind::Deletion.as_str()])?;
    while let Some(row) = rows.next()? {
        let run_id: String = row.get(0)?;
        let artifacts = load_record_family(
            connection,
            &run_id,
            TaskRecordKind::Artifact,
            |artifact: &Artifact, id, status| artifact_matches(artifact, &run_id, id, Some(status)),
        )?;
        for artifact in artifacts {
            if let Some(path) = artifact.path {
                visit(std::path::Path::new(&path))?;
            }
        }
    }
    Ok(())
}

fn load_authority_record(
    connection: &Connection,
    header: &RunHeader,
) -> Result<TaskRuntimeAuthorityRecord, ShadowError> {
    let mut statement = connection.prepare(
        "SELECT record_id,position,payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind='authority' ORDER BY record_id LIMIT 2",
    ).map_err(|error| sql_error("prepare TaskRuntime authority read", error))?;
    let mut rows = statement
        .query([&header.run_id])
        .map_err(|error| sql_error("query TaskRuntime authority", error))?;
    let row = rows
        .next()
        .map_err(|error| sql_error("read TaskRuntime authority", error))?
        .ok_or_else(|| {
            ShadowError::Decode(format!(
                "TaskRuntime run {} is missing its authority record",
                header.run_id
            ))
        })?;
    let id: String = row
        .get(0)
        .map_err(|error| sql_error("read authority identity", error))?;
    let position = read_sequence(
        row.get(1)
            .map_err(|error| sql_error("read authority position", error))?,
    )?;
    let content_id: String = row
        .get(2)
        .map_err(|error| sql_error("read authority content", error))?;
    let authority: TaskRuntimeAuthorityRecord = decode_content(connection, &content_id)?;
    if id != "current"
        || rows
            .next()
            .map_err(|error| sql_error("read authority cardinality", error))?
            .is_some()
    {
        return Err(ShadowError::Decode(format!(
            "TaskRuntime run {} authority disagrees with its current row scope/revision/head",
            header.run_id
        )));
    }
    validate_authority(header, position, &authority)?;
    Ok(authority)
}

fn validate_authority(
    header: &RunHeader,
    position: u64,
    authority: &TaskRuntimeAuthorityRecord,
) -> Result<(), ShadowError> {
    if authority.run_id != header.run_id
        || authority.conversation_id != header.conversation_id
        || authority.revision != header.revision()?
        || authority.scope_id != header.workspace_id
        || authority.head_sequence != position
    {
        return Err(ShadowError::Decode(format!(
            "TaskRuntime run {} authority disagrees with its current row scope/revision/head",
            header.run_id
        )));
    }
    Ok(())
}

fn sequence_blob(value: u64) -> Vec<u8> {
    encode_sequence(value).to_vec()
}

fn read_sequence(value: Vec<u8>) -> Result<u64, ShadowError> {
    decode_sequence(&value).map_err(|error| ShadowError::Decode(error.to_string()))
}

/// Run one closure in a write transaction and surface its typed error.
///
/// The transaction is aborted (`Err`) whenever the closure reports a business
/// conflict, so a rejected CAS/digest can never leave partial rows behind.
fn write_transaction<T>(
    database: &SqliteDatabase,
    operation: impl FnOnce(&Connection) -> Result<T, ShadowError>,
) -> Result<T, ShadowError> {
    let mut committed: Option<T> = None;
    let mut conflict: Option<ShadowError> = None;
    let result = database.transaction_blocking(None, |transaction| match operation(transaction) {
        Ok(value) => {
            committed = Some(value);
            Ok(())
        }
        Err(error) => {
            conflict = Some(error);
            Err(echo_agent::error::ReactError::Other(
                "TaskRuntime business transaction aborted".to_string(),
            ))
        }
    });
    // The closure finishing is not proof of COMMIT. In particular deferred
    // constraints, disk errors or a commit-hook veto can reject this transaction
    // after `committed` was populated. Never publish that value on an error.
    match result {
        Err(error) => Err(conflict.unwrap_or_else(|| {
            ShadowError::Io(format!("TaskRuntime transaction failed: {error}"))
        })),
        Ok(()) => committed.ok_or_else(|| {
            ShadowError::Io("TaskRuntime transaction produced no value".to_string())
        }),
    }
}

/// Run one read against the shared database owner and surface its typed error.
fn read_with<T>(
    database: &SqliteDatabase,
    operation: impl FnOnce(&Connection) -> Result<T, ShadowError>,
) -> Result<T, ShadowError> {
    let mut captured: Option<Result<T, ShadowError>> = None;
    let result = database.read_blocking(None, |connection| {
        let transaction = echo_agent::sqlite::rusqlite::Transaction::new_unchecked(
            connection,
            echo_agent::sqlite::rusqlite::TransactionBehavior::Deferred,
        )
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        captured = Some(operation(&transaction));
        transaction
            .commit()
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    });
    if let Err(error) = result {
        return Err(ShadowError::Io(error.to_string()));
    }
    captured.unwrap_or_else(|| {
        Err(ShadowError::Io(
            "current Run read produced no result".into(),
        ))
    })
}

/// Load the current state of `run_id` from the business rows.
///
/// Returns `None` when no run row exists. No journal, checkpoint or event replay
/// participates: the rows *are* the authority.
pub(crate) fn load_current(
    database: &SqliteDatabase,
    run_id: &str,
    scope_id: &str,
) -> Result<Option<TaskRuntimeCurrentState>, ShadowError> {
    read_with(database, |connection| {
        load_current_in_connection(connection, run_id, scope_id)
    })
}

pub(crate) fn terminal_runs_with_unsettled_owners(
    database: &SqliteDatabase,
    scope_id: &str,
) -> Result<Vec<String>, ShadowError> {
    read_with(database, |connection| {
        let mut statement = connection.prepare(
            "SELECT r.run_id FROM echo_product_task_run r
             LEFT JOIN echo_product_task_record f
               ON f.run_id = r.run_id AND f.record_kind = 'fold_residual' AND f.record_id = 'current'
             WHERE r.workspace_id = ?1 AND r.status IN ('completed','failed','cancelled','interrupted')
               AND NOT EXISTS (SELECT 1 FROM echo_product_task_record d
                               WHERE d.run_id = r.run_id AND d.record_kind = 'deletion')
               AND f.status IS NOT 'settled'",
        ).map_err(|error| sql_error("prepare terminal Run recovery query", error))?;
        statement
            .query_map([scope_id], |row| row.get(0))
            .and_then(Iterator::collect)
            .map_err(|error| sql_error("read terminal Run recovery candidates", error))
    })
}

fn load_current_in_connection(
    connection: &Connection,
    run_id: &str,
    scope_id: &str,
) -> Result<Option<TaskRuntimeCurrentState>, ShadowError> {
    let Some(header) = read_run_header(connection, run_id, scope_id)? else {
        return Ok(None);
    };
    let revision = header.revision()?;
    let run = header.decode_run(connection)?;
    let authority = load_authority_record(connection, &header)?;
    let mut residual = None;
    let mut deletion = None;
    let mut statement=connection.prepare("SELECT record_kind,record_id,position,payload_content_id,status FROM echo_product_task_record WHERE run_id=?1 AND record_kind IN ('fold_residual','deletion') ORDER BY record_kind,record_id LIMIT 3")
            .map_err(|error|sql_error("prepare current runtime detail",error))?;
    let rows = statement
        .query_map([run_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|error| sql_error("read current runtime detail", error))?;
    for row in rows {
        let (kind, id, position, content, status) =
            row.map_err(|error| sql_error("read current runtime detail row", error))?;
        match kind.as_str() {
            "fold_residual" => {
                if id != "current"
                    || residual.is_some()
                    || read_sequence(position)? != authority.head_sequence
                {
                    return Err(ShadowError::Decode(
                        "runtime current residual identity/head is invalid".into(),
                    ));
                }
                let record: RunResidualRecord = decode_content(connection, &content)?;
                if record.run_id != run_id
                    || record.scope_id != scope_id
                    || record.head_sequence != authority.head_sequence
                {
                    return Err(ShadowError::Decode(
                        "runtime residual belongs to another original run/scope/head".into(),
                    ));
                }
                if status.as_deref() != Some(record.owner_status()) {
                    return Err(ShadowError::Decode(
                        "runtime residual status disagrees with its owner obligations".into(),
                    ));
                }
                residual = Some(record.value);
            }
            "deletion" => {
                let value: TaskRuntimeDeletion = decode_content(connection, &content)?;
                if id != "deleted"
                    || deletion.is_some()
                    || read_sequence(position)? > revision
                    || value.operation_id.trim().is_empty()
                {
                    return Err(ShadowError::Decode(
                        "runtime deletion current identity is invalid".into(),
                    ));
                }
                deletion = Some(value);
            }
            _ => {
                return Err(ShadowError::Decode(
                    "unexpected runtime current record".into(),
                ));
            }
        }
    }
    let residual = residual
        .ok_or_else(|| ShadowError::Decode("runtime current residual is missing".into()))?;
    let fold =
        EventFoldState::from_authority(super::super::event_rebuild::EventFoldAuthorityParts {
            run: Some(run),
            residual,
        });
    if !fold.has_current_query_projection_schema() {
        return Err(ShadowError::Decode(
            "unsupported no-graph runtime authority payload schema".into(),
        ));
    }
    fold.validate_current()
        .map_err(|error| ShadowError::Decode(error.to_string()))?;
    Ok(Some(TaskRuntimeCurrentState {
        fold,
        revision,
        head_sequence: authority.head_sequence,
        deletion,
    }))
}

/// 原current loader的同事务只读投影；不fold历史，也不接受已删除owner执行。
pub(crate) fn load_run_state_in_connection(
    connection: &Connection,
    scope_id: &str,
    run_id: &str,
) -> Result<Option<super::super::types::RunStateSnapshot>, ShadowError> {
    let Some(current) = load_current_in_connection(connection, run_id, scope_id)? else {
        return Ok(None);
    };
    if current.deletion.is_some() {
        return Ok(None);
    }
    current.run_state().map(Some).map_err(ShadowError::Rebuild)
}

pub(crate) fn validate_restore_run(
    connection: &Connection,
    expected_database_id: &str,
    expected_generation: &str,
    run_id: &str,
) -> anyhow::Result<super::super::work_arrangement::WorkRecordIdentity> {
    let metadata: (String, String) = connection.query_row(
        "SELECT database_id,product_data_generation FROM echo_agent_database_metadata WHERE singleton=1",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    anyhow::ensure!(
        metadata.0 == expected_database_id && metadata.1 == expected_generation,
        "restored Run database identity/generation differs from the inspected component"
    );
    let scope: String = connection.query_row(
        "SELECT workspace_id FROM echo_product_task_run WHERE run_id=?1",
        [run_id],
        |row| row.get(0),
    )?;
    let current = load_current_in_connection(connection, run_id, &scope)?
        .ok_or_else(|| anyhow::anyhow!("restored Run is missing"))?;
    let run = current
        .run()
        .ok_or_else(|| anyhow::anyhow!("restored current authority has no Run"))?;
    anyhow::ensure!(
        current.revision > 0 && current.head_sequence > 0,
        "restored Run has an empty current authority"
    );
    let visible: bool = connection.query_row(
        "SELECT visible_in_task_ui FROM echo_product_task_run WHERE run_id=?1",
        [run_id],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        visible == current.visible_in_task_ui(),
        "restored Run visibility disagrees with its original execution profile"
    );
    let identity = super::super::work_arrangement::WorkRecordIdentity {
        database_id: expected_database_id.into(),
        product_data_generation: expected_generation.into(),
        scope_id: scope,
        scope_generation: expected_generation.into(),
        owner_run_id: run_id.into(),
        owner_conversation_id: run.conversation_id.clone(),
    };
    super::super::work_arrangement::validate_restore_identity(connection, &identity)?;
    validate_restore_receipts(
        connection,
        &identity,
        current.revision,
        current.head_sequence,
        current.deletion.is_some(),
    )?;
    Ok(identity)
}

fn validate_restore_receipts(
    connection: &Connection,
    owner: &super::super::work_arrangement::WorkRecordIdentity,
    revision: u64,
    head: u64,
    deleted: bool,
) -> anyhow::Result<()> {
    let mut statement = connection.prepare("SELECT operation_id,request_digest,resulting_revision,result_content_id FROM echo_product_task_operation_receipt WHERE run_id=?1 ORDER BY operation_id")?;
    let mut rows = statement.query([&owner.owner_run_id])?;
    let mut has_current = false;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let digest: Vec<u8> = row.get(1)?;
        let row_revision = read_sequence(row.get(2)?)?;
        let reference: String = row.get(3)?;
        let receipt: TaskRuntimeOperationResult = decode_content(connection, &reference)?;
        anyhow::ensure!(
            digest.len() == 32
                && !id.is_empty()
                && receipt.run_id == owner.owner_run_id
                && receipt.operation_id == id
                && !receipt.operation_kind.is_empty()
                && receipt.resulting_revision == row_revision
                && row_revision > 0
                && row_revision <= revision
                && receipt.head_sequence > 0
                && receipt.head_sequence <= head,
            "restored operation receipt changed its original identity/revision/head"
        );
        let mut previous = 0;
        for sequence in &receipt.applied_sequences {
            anyhow::ensure!(
                *sequence > previous && *sequence <= receipt.head_sequence,
                "restored operation receipt has invalid original applied sequences"
            );
            previous = *sequence;
        }
        if let Some(last) = receipt.applied_sequences.last() {
            anyhow::ensure!(
                *last == receipt.head_sequence,
                "restored operation receipt head differs from its original batch"
            );
        }
        if row_revision == revision {
            anyhow::ensure!(
                receipt.head_sequence == head && !has_current,
                "restored Run has conflicting current operation receipts"
            );
            has_current = true;
        }
    }
    anyhow::ensure!(
        !deleted || has_current,
        "restored deleted Run lost its current operation receipt"
    );
    Ok(())
}

/// 逐行恢复检查；历史只核原行，不用于推导/重建当前Run。
#[cfg(test)]
pub(crate) fn validate_restore_record(
    connection: &Connection,
    owner: &super::super::work_arrangement::WorkRecordIdentity,
    kind: &str,
    id: &str,
) -> anyhow::Result<bool> {
    if !matches!(
        kind,
        "authority"
            | "fold_residual"
            | "deletion"
            | "artifact"
            | "review"
            | "raw_input"
            | "event"
            | "admission"
            | "native_fact"
            | "native_body"
            | "direct_body"
            | "direct_result"
            | "result_notice_v1"
    ) {
        return Ok(false);
    }
    super::super::work_arrangement::validate_restore_identity(connection, owner)?;
    let header = read_run_header(connection, &owner.owner_run_id, &owner.scope_id)?
        .ok_or_else(|| anyhow::anyhow!("restored record lost original Run"))?;
    let authority = load_authority_record(connection, &header)?;
    let (status, position, reference): (Option<String>,Vec<u8>,String) = connection.query_row(
        "SELECT status,position,payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind=?2 AND record_id=?3",
        params![owner.owner_run_id,kind,id], |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    )?;
    let position = read_sequence(position)?;
    anyhow::ensure!(
        position > 0 && (kind == "deletion" || position <= authority.head_sequence),
        "restored record position is outside original current head"
    );
    match kind {
        "authority" | "fold_residual" | "deletion" => {
            let state =
                load_current_in_connection(connection, &owner.owner_run_id, &owner.scope_id)?
                    .ok_or_else(|| anyhow::anyhow!("restored current row disappeared"))?;
            anyhow::ensure!(
                kind == "fold_residual" || status.is_none(),
                "restored current authority row changed its status"
            );
            if kind == "deletion" {
                let deletion = state
                    .deletion
                    .ok_or_else(|| anyhow::anyhow!("restored tombstone is missing"))?;
                let receipt =
                    lookup_receipt(connection, &owner.owner_run_id, &deletion.operation_id)?
                        .ok_or_else(|| {
                            anyhow::anyhow!("restored tombstone lost original deletion receipt")
                        })?;
                anyhow::ensure!(
                    id == "deleted" && position == state.revision && receipt.1 == state.revision,
                    "restored tombstone changed its original operation/revision"
                );
            } else {
                anyhow::ensure!(
                    id == "current" && position == state.head_sequence,
                    "restored authority/residual changed its original identity/head"
                );
            }
        }
        "artifact" => {
            let value: super::super::types::Artifact = decode_content(connection, &reference)?;
            anyhow::ensure!(
                artifact_matches(&value, &owner.owner_run_id, id, status.as_deref()),
                "restored artifact changed its original identity/status"
            );
        }
        "review" => {
            let value: super::super::types::ReviewResult = decode_content(connection, &reference)?;
            anyhow::ensure!(
                review_matches(&value, &owner.owner_run_id, id, status.as_deref()),
                "restored review changed its original identity/status"
            );
        }
        "event" => {
            let event: RuntimeTaskEvent = decode_content(connection, &reference)?;
            anyhow::ensure!(
                event.run_id == owner.owner_run_id
                    && u64::try_from(event.seq).ok() == Some(position)
                    && id == super::state::event_record_id(position)
                    && status.as_deref() == Some(event_status(&event).as_str()),
                "restored history event changed its original identity/position/type"
            );
        }
        "raw_input" => {
            let value: serde_json::Value = decode_content(connection, &reference)?;
            let (sequence, _, _) =
                super::records::parse_stored_raw_input_record(&value, &owner.owner_run_id)
                    .map_err(anyhow::Error::msg)?;
            anyhow::ensure!(
                sequence == position
                    && id == super::records::raw_input_record_id(sequence)
                    && status.is_none(),
                "restored raw input changed original row identity/position"
            );
        }
        "admission" => {
            let value: super::super::weixin_delivery::FrozenWeixinAdmission =
                decode_content(connection, &reference)?;
            value.validate(&owner.owner_run_id)?;
            let (expected_id, expected_status) = match &value.notification {
                Some(target) => (
                    super::super::weixin_delivery::notification_id(&owner.owner_run_id, target)?,
                    "notification",
                ),
                None => ("weixin-none".into(), "none"),
            };
            let count:i64=connection.query_row("SELECT count(*) FROM echo_product_task_record WHERE run_id=?1 AND record_kind='admission'",[&owner.owner_run_id],|row|row.get(0))?;
            anyhow::ensure!(
                id == expected_id && status.as_deref() == Some(expected_status) && count == 1,
                "restored frozen admission changed original identity/status"
            );
        }
        "native_fact" => {
            let event = load_terminal_record(
                connection,
                &owner.owner_run_id,
                TaskRecordKind::NativeFact,
                id,
            )?
            .ok_or_else(|| anyhow::anyhow!("restored native fact disappeared"))?;
            super::super::store::validate_restore_native_source(connection, owner, &event)?;
        }
        "direct_result" => {
            let event = load_terminal_record(
                connection,
                &owner.owner_run_id,
                TaskRecordKind::DirectResult,
                id,
            )?
            .ok_or_else(|| anyhow::anyhow!("restored direct result disappeared"))?;
            validate_direct_result_source(connection, owner, id, &event)?;
        }
        "result_notice_v1" => {
            let value: super::result_notice::ResultNoticeObligationV1 =
                decode_content(connection, &reference)?;
            anyhow::ensure!(
                value.v == 1
                    && value.run_id == owner.owner_run_id
                    && value.notification_id == id
                    && value.admission_record_id == id
                    && status.as_deref() == Some(super::result_notice::RESULT_NOTICE_PENDING)
                    && position == value.recorded_head_sequence,
                "restored result notice changed its original identity/status/head"
            );
            let admission: i64 = connection.query_row(
                "SELECT count(*) FROM echo_product_task_record \
                 WHERE run_id=?1 AND record_kind='admission' AND record_id=?2 AND status='notification'",
                params![owner.owner_run_id, id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(
                admission == 1,
                "restored result notice lost its original frozen admission"
            );
        }
        "native_body" | "direct_body" => validate_restore_body_pin(
            connection,
            owner,
            kind,
            id,
            &reference,
            status.as_deref(),
            position,
        )?,
        _ => anyhow::bail!("unsupported Run record family"),
    }
    Ok(true)
}

#[cfg(test)]
fn validate_direct_result_source(
    connection: &Connection,
    owner: &super::super::work_arrangement::WorkRecordIdentity,
    turn_id: &str,
    event: &RuntimeTaskEvent,
) -> anyhow::Result<()> {
    use super::super::terminal_records::DirectResultSource;
    let status = event
        .payload
        .get("status")
        .and_then(serde_json::Value::as_str)
        .and_then(super::super::types::RunTurnStatus::from_wire)
        .ok_or_else(|| anyhow::anyhow!("restored direct result has no typed terminal status"))?;
    anyhow::ensure!(
        status != super::super::types::RunTurnStatus::Running,
        "restored direct result is not terminal"
    );
    let source = event
        .payload
        .get("direct_result")
        .ok_or_else(|| anyhow::anyhow!("restored direct result lost original source"))?;
    if source.get("source").and_then(serde_json::Value::as_str) == Some("receipt") {
        anyhow::ensure!(
            source.get("final_answer").is_some(),
            "restored receipt lost explicit answer presence"
        );
    }
    let source: DirectResultSource = serde_json::from_value(source.clone())?;
    if let DirectResultSource::Native { event_id } = source {
        let native = load_terminal_record(
            connection,
            &owner.owner_run_id,
            TaskRecordKind::NativeFact,
            &event_id,
        )?
        .ok_or_else(|| anyhow::anyhow!("restored direct result lost original native fact"))?;
        let envelope = super::super::terminal_records::native_envelope(&native)?;
        anyhow::ensure!(
            envelope.turn_id.as_str() == turn_id
                && envelope.message_id.as_ref().map(|id| id.as_str())
                    == event
                        .payload
                        .get("final_message_id")
                        .and_then(serde_json::Value::as_str)
                && matches!(
                    envelope.payload,
                    echo_agent::agent::AgentEvent::FinalAnswer(_)
                ),
            "restored direct result changed its original native final identity"
        );
        super::super::store::validate_restore_native_source(connection, owner, &native)?;
    }
    Ok(())
}

fn artifact_matches(
    value: &super::super::types::Artifact,
    run_id: &str,
    id: &str,
    status: Option<&str>,
) -> bool {
    value.run_id == run_id
        && value.id == id
        && serde_json::to_value(value.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .as_deref()
            == status
}
#[cfg(test)]
fn review_matches(
    value: &super::super::types::ReviewResult,
    run_id: &str,
    id: &str,
    status: Option<&str>,
) -> bool {
    value.run_id == run_id
        && value.id == id
        && serde_json::to_value(value.outcome)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .as_deref()
            == status
}

#[cfg(test)]
fn validate_restore_body_pin(
    connection: &Connection,
    owner: &super::super::work_arrangement::WorkRecordIdentity,
    kind: &str,
    id: &str,
    reference: &str,
    status: Option<&str>,
    position: u64,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        status == Some("content"),
        "restored text body pin changed its original status"
    );
    let (source_id, field): (String, String) = serde_json::from_str(id)?;
    anyhow::ensure!(
        serde_json::to_string(&(&source_id, &field))? == id,
        "restored body pin has noncanonical original identity"
    );
    let expected = match field.as_str() {
        "direct_answer" if kind == "direct_body" => "direct_result",
        "assistant_delta" | "reasoning" | "provider_source" | "final_answer"
            if kind == "native_body" =>
        {
            "native_fact"
        }
        "subagent_output" if kind == "native_body" => "event",
        _ => anyhow::bail!("restored text body pin has invalid original field/family"),
    };
    let original_id = if expected == "event" {
        let (_, sequence): (String, i64) = serde_json::from_str(&source_id)?;
        anyhow::ensure!(
            u64::try_from(sequence).ok() == Some(position),
            "retained Subagent body pin changed original source sequence"
        );
        super::state::event_record_id(position)
    } else {
        source_id
    };
    let (source_position,source_reference):(Vec<u8>,String)=connection.query_row("SELECT position,payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind=?2 AND record_id=?3",params![owner.owner_run_id,expected,original_id],|row|Ok((row.get(0)?,row.get(1)?)))?;
    anyhow::ensure!(
        read_sequence(source_position)? == position,
        "restored body pin changed original event position"
    );
    let (codec, bytes) = get_content(connection, &source_reference)?
        .ok_or_else(|| anyhow::anyhow!("restored body pin lost original source metadata"))?;
    anyhow::ensure!(
        codec == super::super::terminal_records::TASK_TEXT_CODEC,
        "restored body pin has no original text reference metadata"
    );
    let metadata: serde_json::Value = serde_json::from_slice(&bytes)?;
    let refs = metadata
        .get("references")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("restored source has no original body references"))?;
    anyhow::ensure!(
        refs.iter()
            .filter(
                |r| r.get("field").and_then(serde_json::Value::as_str) == Some(field.as_str())
                    && r.get("body_content_id").and_then(serde_json::Value::as_str)
                        == Some(reference)
            )
            .count()
            == 1,
        "restored body pin is orphaned or changed its original field/source"
    );
    let _ = super::super::terminal_records::decode_runtime_text(connection, &bytes)?;
    Ok(())
}

fn lookup_receipt(
    connection: &Connection,
    run_id: &str,
    operation_id: &str,
) -> Result<Option<(Vec<u8>, u64, String)>, ShadowError> {
    connection
        .query_row(
            "SELECT request_digest, resulting_revision, result_content_id \
             FROM echo_product_task_operation_receipt WHERE run_id = ?1 AND operation_id = ?2",
            params![run_id, operation_id],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| sql_error("look up TaskRuntime operation receipt", error))?
        .map(|(digest, revision, content_id)| Ok((digest, read_sequence(revision)?, content_id)))
        .transpose()
}

fn receipt_replay(
    connection: &Connection,
    run_id: &str,
    request: &TaskRuntimeCommitRequest<'_>,
) -> Result<Option<TaskRuntimeStoredReceipt>, ShadowError> {
    lookup_replay(
        connection,
        run_id,
        request.operation_id,
        request.operation_kind,
        &request.request_digest,
    )
}

pub(crate) fn find_original_receipt(
    database: &SqliteDatabase,
    scope_id: &str,
    run_id: &str,
    operation_id: &str,
    operation_kind: &str,
    request_digest: &[u8; 32],
) -> Result<Option<TaskRuntimeStoredReceipt>, ShadowError> {
    read_with(database, |connection| {
        let Some(header) = read_run_header(connection, run_id, scope_id)? else {
            return Ok(None);
        };
        header.decode_run(connection)?;
        load_authority_record(connection, &header)?;
        lookup_replay(
            connection,
            run_id,
            operation_id,
            operation_kind,
            request_digest,
        )
    })
}

fn lookup_replay(
    connection: &Connection,
    run_id: &str,
    operation_id: &str,
    operation_kind: &str,
    request_digest: &[u8; 32],
) -> Result<Option<TaskRuntimeStoredReceipt>, ShadowError> {
    let Some((digest, resulting_revision, result_content_id)) =
        lookup_receipt(connection, run_id, operation_id)?
    else {
        return Ok(None);
    };
    if digest.as_slice() != request_digest.as_slice() {
        return Err(ShadowError::BatchIdentityConflict {
            batch_id: operation_id.to_string(),
            payload_digest: request_digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            detail: format!(
                "operation '{}' was already committed with a different request digest",
                operation_id
            ),
        });
    }
    let result: TaskRuntimeOperationResult = decode_content(connection, &result_content_id)?;
    if result.run_id != run_id
        || result.operation_id != operation_id
        || result.operation_kind != operation_kind
        || result.resulting_revision != resulting_revision
        || result
            .applied_sequences
            .windows(2)
            .any(|pair| pair.first() >= pair.get(1))
        || result
            .applied_sequences
            .last()
            .is_some_and(|sequence| *sequence > result.head_sequence)
    {
        return Err(ShadowError::Decode(
            "TaskRuntime original receipt content disagrees with its operation identity/revision"
                .to_string(),
        ));
    }
    Ok(Some(TaskRuntimeStoredReceipt {
        operation_id: operation_id.to_string(),
        resulting_revision,
        #[cfg(test)]
        result_content_id,
        replayed: true,
        result,
    }))
}

fn current_revision(connection: &Connection, run_id: &str) -> Result<Option<u64>, ShadowError> {
    connection
        .query_row(
            "SELECT revision FROM echo_product_task_run WHERE run_id = ?1",
            params![run_id],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()
        .map_err(|error| sql_error("read TaskRuntime run revision", error))?
        .map(read_sequence)
        .transpose()
}

fn assert_not_deleted(connection: &Connection, run_id: &str) -> Result<(), ShadowError> {
    let deleted: Option<String> = connection
        .query_row(
            "SELECT record_id FROM echo_product_task_record WHERE run_id = ?1 AND record_kind = ?2",
            params![run_id, TaskRecordKind::Deletion.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| sql_error("read TaskRuntime deletion tombstone", error))?;
    match deleted {
        Some(_) => Err(ShadowError::AuthorityClosed(format!(
            "TaskRuntime run {run_id} was deleted"
        ))),
        None => Ok(()),
    }
}

/// 与修订一起从原事务取回比较所需的标量，不读取旧正文或凭事件名推测变化。
struct StoredRunColumns {
    header: RunHeader,
    goal_content_id: String,
    visible: i64,
}

/// Persist one committed command: current rows, content references and the
/// original operation receipt, in one transaction, with a revision CAS.
pub(super) fn commit(
    database: &SqliteDatabase,
    run_id: &str,
    request: &TaskRuntimeCommitRequest<'_>,
) -> Result<TaskRuntimeStoredReceipt, ShadowError> {
    write_transaction(database, |connection| {
        if request.durable_receipt
            && let Some(replayed) = receipt_replay(connection, run_id, request)?
        {
            return Ok(replayed);
        }
        assert_not_deleted(connection, run_id)?;
        let previous = connection
            .query_row(
                &format!(
                    "SELECT {RUN_HEADER_COLUMNS},goal.goal_content_id,r.visible_in_task_ui
                          FROM echo_product_task_run r LEFT JOIN echo_product_task_goal goal ON goal.run_id=r.run_id WHERE r.run_id=?1"
                ),
                [run_id],
                |row| {
                    Ok(StoredRunColumns {
                        header: RunHeader::from_row(row)?,
                        goal_content_id: row.get(9)?,
                        visible: row.get(10)?,
                    })
                },
            )
            .optional()
            .map_err(|error| sql_error("read TaskRuntime commit header", error))?;
        let observed = previous
            .as_ref()
            .map(|row| row.header.revision())
            .transpose()?;
        if observed.unwrap_or_default() != request.expected_revision {
            return Err(ShadowError::BatchIdentityConflict {
                batch_id: request.operation_id.to_string(),
                payload_digest: request
                    .request_digest
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
                detail: format!(
                    "TaskRuntime run {run_id} revision is {}, the operation expected {}",
                    observed.unwrap_or_default(),
                    request.expected_revision
                ),
            });
        }
        persist_state(connection, run_id, request, previous.as_ref())
    })
}

fn persist_state(
    connection: &Connection,
    run_id: &str,
    request: &TaskRuntimeCommitRequest<'_>,
    previous: Option<&StoredRunColumns>,
) -> Result<TaskRuntimeStoredReceipt, ShadowError> {
    let next = request.next;
    let run = next
        .run()
        .ok_or_else(|| ShadowError::Rebuild("run operation produced no current Run".into()))?;
    if run.run_id != run_id {
        return Err(ShadowError::Rebuild(
            "run operation changed original identity".into(),
        ));
    }
    let goal_content_id = echo_agent::sqlite::put_text(connection, &run.goal)
        .map_err(|error| ShadowError::Encode(error.to_string()))?;
    let run_content_id = content(connection, run)?;
    let visible = u8::from(next.visible_in_task_ui());
    let created = run
        .created_at
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let updated = run
        .updated_at
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    if let Some(previous) = previous {
        let old = &previous.header;
        if old.run_id != run_id
            || old.workspace_id != run.workspace_id
            || old.conversation_id != run.conversation_id
        {
            return Err(ShadowError::Rebuild(
                "Run commit lost its original scope or conversation".into(),
            ));
        }
        // 先沿原内容池取得真实引用，只有每个非修订列都相同才执行窄更新。
        let same = old.status == run.status.as_str()
            && previous.visible == i64::from(visible)
            && previous.goal_content_id == goal_content_id
            && old.goal_revision == sequence_blob(run.goal_revision)
            && old.payload_content_id == run_content_id
            && old.created_at == created
            && old.updated_at == updated;
        let changed = if same {
            connection.execute(
                "UPDATE echo_product_task_run SET revision=?2 WHERE run_id=?1 AND revision=?3",
                params![
                    run_id,
                    sequence_blob(next.revision),
                    sequence_blob(request.expected_revision)
                ],
            )
        } else {
            connection.execute(
                "UPDATE echo_product_task_run SET status=?2,visible_in_task_ui=?3,revision=?4,
                 payload_content_id=?5,created_at=?6,updated_at=?7
                 WHERE run_id=?1 AND revision=?8",
                params![
                    run_id,
                    run.status.as_str(),
                    visible,
                    sequence_blob(next.revision),
                    run_content_id,
                    created,
                    updated,
                    sequence_blob(request.expected_revision)
                ],
            )
        }
        .map_err(|error| sql_error("update current Run header", error))?;
        if changed != 1 {
            return Err(ShadowError::Decode(
                "current Run revision changed during commit".into(),
            ));
        }
        if previous.goal_content_id != goal_content_id
            || old.goal_revision != sequence_blob(run.goal_revision)
        {
            let changed = connection
                .execute(
                    "UPDATE echo_product_task_goal SET goal_content_id=?2,goal_revision=?3
                 WHERE run_id=?1 AND goal_content_id=?4 AND goal_revision=?5",
                    params![
                        run_id,
                        goal_content_id,
                        sequence_blob(run.goal_revision),
                        previous.goal_content_id,
                        old.goal_revision
                    ],
                )
                .map_err(|error| sql_error("update current Goal", error))?;
            if changed != 1 {
                return Err(ShadowError::Decode(
                    "current Goal changed during commit".into(),
                ));
            }
        }
    } else {
        connection.execute("INSERT INTO echo_product_task_run(run_id,workspace_id,conversation_id,status,visible_in_task_ui,revision,payload_content_id,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![run_id,run.workspace_id,run.conversation_id,run.status.as_str(),visible,sequence_blob(next.revision),run_content_id,created,updated])
            .map_err(|error|sql_error("insert current Run header",error))?;
        connection.execute(
            "INSERT INTO echo_product_task_goal(run_id,goal_content_id,goal_revision) VALUES(?1,?2,?3)",
            params![run_id,goal_content_id,sequence_blob(run.goal_revision)],
        ).map_err(|error|sql_error("insert current Goal",error))?;
    }
    let residual_record = RunResidualRecord {
        run_id: run_id.to_string(),
        scope_id: run.workspace_id.clone(),
        head_sequence: next.head_sequence,
        value: next.fold.residual_ref(),
    };
    let owner_status = residual_owner_status(
        residual_record.value.physical_owner_intents.is_empty()
            && !residual_record
                .value
                .background_cells
                .values()
                .any(BackgroundCellState::is_active),
        residual_record.value.physical_owner_intent_error.is_none(),
    );
    let residual_content = content(connection, &residual_record)?;
    insert_record(
        connection,
        run_id,
        TaskRecordKind::FoldResidual,
        "current",
        Some(owner_status),
        next.head_sequence,
        &residual_content,
    )?;
    let authority = TaskRuntimeAuthorityRecord {
        run_id: run_id.to_string(),
        conversation_id: run.conversation_id.clone(),
        head_sequence: next.head_sequence,
        revision: next.revision,
        scope_id: run.workspace_id.clone(),
    };
    let authority_content = content(connection, &authority)?;
    insert_record(
        connection,
        run_id,
        TaskRecordKind::Authority,
        "current",
        None,
        next.head_sequence,
        &authority_content,
    )?;
    for record in request.records {
        let (event, position) = match record {
            TaskRuntimePendingRecord::Fact {
                kind,
                record_id,
                status,
                position,
                payload,
            } => {
                let id = content(connection, payload)?;
                insert_record(
                    connection,
                    run_id,
                    *kind,
                    record_id,
                    status.as_deref(),
                    *position,
                    &id,
                )?;
                continue;
            }
            TaskRuntimePendingRecord::Event { event, position } => (event.as_ref(), *position),
        };
        if event.run_id != run_id || u64::try_from(event.seq).ok() != Some(position) {
            return Err(ShadowError::Encode(
                "event identity differs from its Run or position".into(),
            ));
        }
        if event.event_type == super::super::types::RuntimeEventKind::RunCreated {
            let admission = super::super::weixin_delivery::FrozenWeixinAdmission::from_run_created(
                run_id,
                &event.payload,
            )
            .map_err(|error| ShadowError::Decode(error.to_string()))?;
            let id = match admission.notification.as_ref() {
                Some(target) => super::super::weixin_delivery::notification_id(run_id, target)
                    .map_err(|error| ShadowError::Decode(error.to_string()))?,
                None => "weixin-none".to_string(),
            };
            let previous: Option<super::super::weixin_delivery::FrozenWeixinAdmission> =
                load_current_record(connection, run_id, TaskRecordKind::Admission, &id)?;
            if previous
                .as_ref()
                .is_some_and(|previous| previous != &admission)
            {
                return Err(ShadowError::Decode(
                    "frozen notification admission changed identity".into(),
                ));
            }
            if previous.is_none() {
                let body = content(connection, &admission)?;
                insert_record(
                    connection,
                    run_id,
                    TaskRecordKind::Admission,
                    &id,
                    Some(if admission.notification.is_some() {
                        "notification"
                    } else {
                        "none"
                    }),
                    position,
                    &body,
                )?;
            }
        }
        let content_id =
            match super::super::terminal_records::encode_runtime_text(connection, event)? {
                Some((metadata, pins)) => {
                    for (id, body, direct) in pins {
                        insert_record(
                            connection,
                            run_id,
                            if direct {
                                TaskRecordKind::DirectBody
                            } else {
                                TaskRecordKind::NativeBody
                            },
                            &id,
                            Some("content"),
                            position,
                            &body,
                        )?;
                    }
                    metadata
                }
                None => {
                    // 保持格式 12 先投影为原事件 JSON 的编码方式。
                    let value = serde_json::to_value(event).map_err(|error| {
                        ShadowError::Encode(format!("TaskRuntime event record: {error}"))
                    })?;
                    content(connection, &value)?
                }
            };
        if event.event_type == super::super::types::RuntimeEventKind::Note
            && event
                .payload
                .get("kind")
                .and_then(serde_json::Value::as_str)
                == Some("native_agent_event")
        {
            let envelope = super::super::terminal_records::native_envelope(event)?;
            let id = envelope.event_id.as_str();
            if load_current_record::<RuntimeTaskEvent>(
                connection,
                run_id,
                TaskRecordKind::NativeFact,
                id,
            )?
            .is_some()
            {
                return Err(ShadowError::Decode(
                    "native identity already has its original committed fact".into(),
                ));
            }
            let status = match &envelope.payload {
                echo_agent::agent::AgentEvent::FinalAnswer(answer) => {
                    Some(super::super::terminal_records::native_final_status(
                        envelope.turn_id.as_str(),
                        envelope.message_id.as_ref().map(|id| id.as_str()),
                        answer,
                    )?)
                }
                _ => None,
            };
            insert_record(
                connection,
                run_id,
                TaskRecordKind::NativeFact,
                id,
                status.as_deref(),
                position,
                &content_id,
            )?;
        }
        if event.event_type == super::super::types::RuntimeEventKind::RunTurnFinished
            && event.payload.get("direct_result").is_some()
        {
            let id = event
                .payload
                .get("turn_id")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| ShadowError::Decode("direct result has no original turn".into()))?;
            if load_current_record::<RuntimeTaskEvent>(
                connection,
                run_id,
                TaskRecordKind::DirectResult,
                id,
            )?
            .is_some()
            {
                return Err(ShadowError::Decode(
                    "direct result already has its original terminal".into(),
                ));
            }
            insert_record(
                connection,
                run_id,
                TaskRecordKind::DirectResult,
                id,
                event
                    .payload
                    .get("status")
                    .and_then(serde_json::Value::as_str),
                position,
                &content_id,
            )?;
        }
        insert_record(
            connection,
            run_id,
            TaskRecordKind::Event,
            &super::state::event_record_id(position),
            Some(&event_status(event)),
            position,
            &content_id,
        )?;
    }
    // 05e：终态结算的同一个短事务里记录「本次明确取得的新通知义务」。
    // 只在首次进入 completed/failed 且存在冻结 notification admission 时写；
    // 只表示待登记资格（不发送、不写回执）。旧 failed 无此行，不会被补发。
    super::result_notice::record_terminal_obligation(
        connection,
        run_id,
        previous.map(|row| row.header.status.as_str()),
        next,
    )?;
    let result = TaskRuntimeOperationResult {
        run_id: run_id.to_string(),
        operation_id: request.operation_id.to_string(),
        operation_kind: request.operation_kind.to_string(),
        resulting_revision: next.revision,
        head_sequence: next.head_sequence,
        applied_sequences: request.applied_sequences.to_vec(),
    };
    let _result_content_id = if request.durable_receipt {
        let id = content(connection, &result)?;
        connection.execute("INSERT INTO echo_product_task_operation_receipt(run_id,operation_id,request_digest,resulting_revision,result_content_id) VALUES(?1,?2,?3,?4,?5)",
            params![run_id,request.operation_id,request.request_digest.as_slice(),sequence_blob(next.revision),id]).map_err(|error|sql_error("insert current Run operation receipt",error))?;
        id
    } else {
        String::new()
    };
    Ok(TaskRuntimeStoredReceipt {
        operation_id: request.operation_id.to_string(),
        resulting_revision: next.revision,
        #[cfg(test)]
        result_content_id: _result_content_id,
        replayed: false,
        result,
    })
}

fn load_current_record<T: serde::de::DeserializeOwned>(
    connection: &Connection,
    run_id: &str,
    kind: TaskRecordKind,
    id: &str,
) -> Result<Option<T>, ShadowError> {
    let content_id: Option<String> = connection.query_row(
        "SELECT payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind=?2 AND record_id=?3",
        params![run_id, kind.as_str(), id], |row| row.get(0),
    ).optional().map_err(|error| sql_error("read current TaskRuntime record", error))?;
    content_id
        .map(|id| decode_content(connection, &id))
        .transpose()
}

pub(crate) fn read_terminal_record(
    database: &SqliteDatabase,
    scope_id: &str,
    run_id: &str,
    kind: TaskRecordKind,
    id: &str,
) -> Result<Option<RuntimeTaskEvent>, ShadowError> {
    read_with(database, |connection| {
        if read_run_header(connection, run_id, scope_id)?.is_none() {
            return Ok(None);
        }
        assert_not_deleted(connection, run_id)?;
        load_terminal_record(connection, run_id, kind, id)
    })
}

fn load_terminal_record(
    connection: &Connection,
    run_id: &str,
    kind: TaskRecordKind,
    id: &str,
) -> Result<Option<RuntimeTaskEvent>, ShadowError> {
    let row=connection.query_row("SELECT status,position,payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind=?2 AND record_id=?3",
        params![run_id,kind.as_str(),id],|row|Ok((row.get::<_,Option<String>>(0)?,row.get::<_,Vec<u8>>(1)?,row.get::<_,String>(2)?)))
        .optional().map_err(|error|sql_error("read current terminal identity",error))?;
    let Some((status, position, content)) = row else {
        return Ok(None);
    };
    let event: RuntimeTaskEvent = decode_content(connection, &content)?;
    if event.run_id != run_id || u64::try_from(event.seq).ok() != Some(read_sequence(position)?) {
        return Err(ShadowError::Decode(
            "terminal current record disagrees with its original row identity/position".into(),
        ));
    }
    let expected_status = match kind {
        TaskRecordKind::NativeFact => {
            let envelope = super::super::terminal_records::native_envelope(&event)?;
            if envelope.event_id.as_str() != id || envelope.timestamp != event.timestamp {
                return Err(ShadowError::Decode(
                    "native current record changed its original event identity/time".into(),
                ));
            }
            match &envelope.payload {
                echo_agent::agent::AgentEvent::FinalAnswer(answer) => {
                    Some(super::super::terminal_records::native_final_status(
                        envelope.turn_id.as_str(),
                        envelope.message_id.as_ref().map(|id| id.as_str()),
                        answer,
                    )?)
                }
                _ => None,
            }
        }
        TaskRecordKind::DirectResult => {
            if event.event_type != super::super::types::RuntimeEventKind::RunTurnFinished
                || event
                    .payload
                    .get("turn_id")
                    .and_then(serde_json::Value::as_str)
                    != Some(id)
            {
                return Err(ShadowError::Decode(
                    "direct result changed its original turn".into(),
                ));
            }
            event
                .payload
                .get("status")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        }
        _ => return Err(ShadowError::Decode("invalid terminal fact family".into())),
    };
    if status != expected_status {
        return Err(ShadowError::Decode(
            "terminal current record status disagrees with its original source".into(),
        ));
    }
    Ok(Some(event))
}

pub(crate) fn read_native_final(
    database: &SqliteDatabase,
    scope_id: &str,
    run_id: &str,
    turn_id: &str,
    message_id: Option<&str>,
    answer: &str,
) -> Result<Option<RuntimeTaskEvent>, ShadowError> {
    read_with(database, |connection| {
        if read_run_header(connection, run_id, scope_id)?.is_none() {
            return Ok(None);
        }
        assert_not_deleted(connection, run_id)?;
        let id:Option<String>=connection.query_row(
            "SELECT record_id FROM echo_product_task_record WHERE record_kind='native_fact' AND status=?1 AND run_id=?2 ORDER BY position DESC,record_id DESC LIMIT 1",
            params![super::super::terminal_records::native_final_status(turn_id,message_id,answer)?,run_id],|row|row.get(0),
        ).optional().map_err(|error|sql_error("read original native final fact",error))?;
        let event = id
            .map(|id| load_terminal_record(connection, run_id, TaskRecordKind::NativeFact, &id))
            .transpose()?
            .flatten();
        if let Some(event) = event.as_ref() {
            let envelope = super::super::terminal_records::native_envelope(event)?;
            if event.run_id != run_id
                || envelope.turn_id.as_str() != turn_id
                || !matches!(
                    envelope.payload,
                    echo_agent::agent::AgentEvent::FinalAnswer(_)
                )
            {
                return Err(ShadowError::Decode(
                    "native final fact changed its original turn".into(),
                ));
            }
        }
        Ok(event)
    })
}

#[cfg(any(feature = "channels", test))]
pub(crate) fn unsettled_weixin_notification_runs(
    database: &SqliteDatabase,
    scope_id: &str,
) -> Result<Vec<TaskRun>, ShadowError> {
    read_with(database, |connection| {
        // Completed runs keep their original obligation even before the
        // delivery record exists (the 05e result_notice_v1 row makes the new
        // runs' eligibility explicit, while legacy completed runs stay
        // eligible through their frozen admission). Failed runs become
        // eligible when the terminal settlement wrote the explicit
        // result_notice_v1 obligation **or** when a delivery row was already
        // admitted for them; a legacy failed run with neither never matches,
        // so an upgrade never backfills historical failures that were never
        // intended to be notified.
        let mut statement=connection.prepare(&format!("SELECT {RUN_HEADER_COLUMNS} FROM echo_product_task_record a
            JOIN echo_product_task_run r ON r.run_id=a.run_id
            LEFT JOIN echo_product_task_goal goal ON goal.run_id=r.run_id
            LEFT JOIN echo_product_notification_obligation d ON d.scope_id=r.workspace_id AND d.delivery_id=a.record_id
            LEFT JOIN echo_product_task_record o ON o.run_id=r.run_id AND o.record_kind='result_notice_v1' AND o.record_id=a.record_id
            WHERE a.record_kind='admission' AND a.status='notification'
              AND r.workspace_id=?1
              AND (r.status='completed' OR (r.status='failed' AND (d.delivery_id IS NOT NULL OR o.record_id IS NOT NULL)))
              AND (d.delivery_id IS NULL OR d.status<>'turn_settled')
              AND NOT EXISTS(SELECT 1 FROM echo_product_task_record t WHERE t.run_id=r.run_id AND t.record_kind='deletion')
            ORDER BY r.created_at,r.run_id")).map_err(|error|sql_error("prepare pending notification inventory",error))?;
        let rows = statement
            .query_map([scope_id], RunHeader::from_row)
            .map_err(|error| sql_error("read pending notification inventory", error))?;
        let mut runs = Vec::new();
        for row in rows {
            let header =
                row.map_err(|error| sql_error("read pending notification content", error))?;
            runs.push(header.decode_run(connection)?);
        }
        Ok(runs)
    })
}

/// 05e：只读某 Run 的终态通知义务资格（`result_notice_v1`）。
///
/// 恢复路径用它判断 failed Run 是否「本次明确取得资格」；无行即无资格。
#[cfg(any(feature = "channels", test))]
pub(crate) fn result_notice_obligation(
    database: &SqliteDatabase,
    run_id: &str,
) -> Result<Option<super::result_notice::ResultNoticeObligationV1>, ShadowError> {
    read_with(database, |connection| {
        super::result_notice::read_result_notice_obligation(connection, run_id)
    })
}

pub(crate) fn read_weixin_admission(
    database: &SqliteDatabase,
    run_id: &str,
    scope_id: &str,
) -> Result<Option<super::super::weixin_delivery::FrozenWeixinAdmission>, ShadowError> {
    read_with(database, |connection| {
        if read_run_header(connection, run_id, scope_id)?.is_none() {
            return Ok(None);
        }
        assert_not_deleted(connection, run_id)?;
        let mut statement = connection.prepare(
            "SELECT record_id,payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind='admission' ORDER BY record_id LIMIT 2",
        ).map_err(|error| sql_error("prepare current frozen admission",error))?;
        let mut rows = statement
            .query([run_id])
            .map_err(|error| sql_error("query current frozen admission", error))?;
        let row = rows
            .next()
            .map_err(|error| sql_error("read current frozen admission", error))?
            .ok_or_else(|| {
                ShadowError::Decode(format!(
                    "TaskRuntime run {run_id} is missing its frozen admission current row"
                ))
            })?;
        let record_id: String = row
            .get(0)
            .map_err(|error| sql_error("read frozen admission identity", error))?;
        let content_id: String = row
            .get(1)
            .map_err(|error| sql_error("read frozen admission reference", error))?;
        if rows
            .next()
            .map_err(|error| sql_error("read frozen admission cardinality", error))?
            .is_some()
        {
            return Err(ShadowError::Decode(
                "TaskRuntime has conflicting frozen admission identities".into(),
            ));
        }
        let admission: super::super::weixin_delivery::FrozenWeixinAdmission =
            decode_content(connection, &content_id)?;
        let expected_id = match admission.notification.as_ref() {
            Some(target) => super::super::weixin_delivery::notification_id(run_id, target)
                .map_err(|error| ShadowError::Decode(error.to_string()))?,
            None => "weixin-none".to_string(),
        };
        if record_id != expected_id {
            return Err(ShadowError::Decode(
                "frozen admission identity no longer matches its original destination".into(),
            ));
        }
        admission
            .validate(run_id)
            .map_err(|error| ShadowError::Decode(error.to_string()))?;
        Ok(Some(admission))
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_record(
    connection: &Connection,
    run_id: &str,
    kind: TaskRecordKind,
    record_id: &str,
    status: Option<&str>,
    position: u64,
    payload_content_id: &str,
) -> Result<(), ShadowError> {
    // 仅三个可变列均相同时跳过更新。NULL 与空状态不同，位置推进仍必须落盘。
    connection.execute(
        "INSERT INTO echo_product_task_record(run_id,record_kind,record_id,status,position,payload_content_id)
         VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT(run_id,record_kind,record_id) DO UPDATE SET
             status=excluded.status,position=excluded.position,payload_content_id=excluded.payload_content_id
         WHERE echo_product_task_record.status IS NOT excluded.status
            OR echo_product_task_record.position IS NOT excluded.position
            OR echo_product_task_record.payload_content_id IS NOT excluded.payload_content_id",
        params![run_id, kind.as_str(), record_id, status, sequence_blob(position), payload_content_id],
    ).map_err(|error|sql_error("upsert current Run record",error))?;
    Ok(())
}

/// Delete one run: keep its evidence rows and write a tombstone that rejects
/// every later write, so a late append cannot resurrect the run.
pub(super) fn delete(
    database: &SqliteDatabase,
    run_id: &str,
    request: &TaskRuntimeCommitRequest<'_>,
    deleted_at: chrono::DateTime<chrono::Utc>,
) -> Result<TaskRuntimeStoredReceipt, ShadowError> {
    write_transaction(database, |connection| {
        if let Some(replayed) = receipt_replay(connection, run_id, request)? {
            return Ok(replayed);
        }
        assert_not_deleted(connection, run_id)?;
        let observed = current_revision(connection, run_id)?;
        if observed.unwrap_or_default() != request.expected_revision {
            return Err(ShadowError::BatchIdentityConflict {
                batch_id: request.operation_id.to_string(),
                payload_digest: request
                    .request_digest
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
                detail: format!(
                    "TaskRuntime run {run_id} revision is {}, the delete expected {}",
                    observed.unwrap_or_default(),
                    request.expected_revision
                ),
            });
        }
        let next = request.next;
        let changed = connection
            .execute(
                "UPDATE echo_product_task_run SET revision = ?2 WHERE run_id = ?1 AND revision = ?3",
                params![
                    run_id,
                    sequence_blob(next.revision),
                    sequence_blob(request.expected_revision),
                ],
            )
            .map_err(|error| sql_error("mark TaskRuntime run deleted", error))?;
        if changed != 1 {
            return Err(ShadowError::BatchIdentityConflict {
                batch_id: request.operation_id.to_string(),
                payload_digest: request
                    .request_digest
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
                detail: format!("TaskRuntime run {run_id} revision changed during the delete"),
            });
        }
        let deletion = TaskRuntimeDeletion {
            operation_id: request.operation_id.to_string(),
            deleted_at,
        };
        let payload = content(connection, &deletion)?;
        insert_record(
            connection,
            run_id,
            TaskRecordKind::Deletion,
            "deleted",
            None,
            request.expected_revision.saturating_add(1),
            &payload,
        )?;
        let authority = TaskRuntimeAuthorityRecord {
            run_id: run_id.to_string(),
            conversation_id: next
                .run()
                .map(|run| run.conversation_id.clone())
                .unwrap_or_default(),
            head_sequence: next.head_sequence,
            revision: next.revision,
            scope_id: next
                .run()
                .map(|run| run.workspace_id.clone())
                .unwrap_or_default(),
        };
        let authority_content_id = content(connection, &authority)?;
        insert_record(
            connection,
            run_id,
            TaskRecordKind::Authority,
            "current",
            None,
            next.head_sequence,
            &authority_content_id,
        )?;
        let result = TaskRuntimeOperationResult {
            run_id: run_id.to_string(),
            operation_id: request.operation_id.to_string(),
            operation_kind: request.operation_kind.to_string(),
            resulting_revision: next.revision,
            head_sequence: next.head_sequence,
            applied_sequences: Vec::new(),
        };
        let result_content_id = content(connection, &result)?;
        connection
            .execute(
                "INSERT INTO echo_product_task_operation_receipt (run_id, operation_id, \
                 request_digest, resulting_revision, result_content_id) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    run_id,
                    request.operation_id,
                    request.request_digest.as_slice(),
                    sequence_blob(next.revision),
                    result_content_id,
                ],
            )
            .map_err(|error| sql_error("insert TaskRuntime delete receipt", error))?;
        Ok(TaskRuntimeStoredReceipt {
            operation_id: request.operation_id.to_string(),
            resulting_revision: next.revision,
            #[cfg(test)]
            result_content_id,
            replayed: false,
            result,
        })
    })
}

// ── Bounded read model ──────────────────────────────────────────────────────
//
// These readers answer from the current rows only. They never open a journal,
// never replay an event log and never rebuild a run from history; a row family
// is paged by `position` so callers stay bounded by what they asked for.

/// Whether a run header row exists (a deleted run still has one).
pub(crate) fn run_exists(database: &SqliteDatabase, run_id: &str) -> Result<bool, ShadowError> {
    read_with(database, |connection| {
        connection
            .query_row(
                "SELECT 1 FROM echo_product_task_run WHERE run_id = ?1",
                params![run_id],
                |_row| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
            .map_err(|error| sql_error("read TaskRuntime run existence", error))
    })
}

/// Current durable bookkeeping of one run, for read-time reconcile.
pub(crate) fn row_version(
    database: &SqliteDatabase,
    run_id: &str,
    scope_id: &str,
) -> Result<Option<TaskRuntimeRowVersion>, ShadowError> {
    read_with(database, |connection| {
        let Some(header) = read_run_header(connection, run_id, scope_id)? else {
            return Ok(None);
        };
        let revision = header.revision()?;
        let authority = load_authority_record(connection, &header)?;
        let deleted: Option<String> = connection
            .query_row(
                "SELECT record_id FROM echo_product_task_record WHERE run_id = ?1 \
                 AND record_kind = ?2",
                params![run_id, TaskRecordKind::Deletion.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| sql_error("read TaskRuntime deletion tombstone", error))?;
        Ok(Some(TaskRuntimeRowVersion {
            revision,
            head_sequence: authority.head_sequence,
            deleted: deleted.is_some(),
        }))
    })
}

/// Inventory of live runs (deleted runs keep their evidence rows but leave the UI).
#[cfg(test)]
pub(crate) fn list_run_ids(
    database: &SqliteDatabase,
    scope_id: &str,
) -> Result<Vec<String>, ShadowError> {
    read_with(database, |connection| {
        let mut statement = connection
            .prepare(
                "SELECT run_id FROM echo_product_task_run AS run \
                 WHERE run.workspace_id=?2 AND NOT EXISTS (SELECT 1 FROM echo_product_task_record AS record \
                 WHERE record.run_id = run.run_id AND record.record_kind = ?1) \
                 ORDER BY created_at, run_id",
            )
            .map_err(|error| sql_error("prepare TaskRuntime inventory read", error))?;
        let rows = statement
            .query_map(
                params![TaskRecordKind::Deletion.as_str(), scope_id],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| sql_error("read TaskRuntime inventory", error))?;
        let mut run_ids = Vec::new();
        for row in rows {
            run_ids.push(row.map_err(|error| sql_error("read TaskRuntime inventory row", error))?);
        }
        Ok(run_ids)
    })
}

fn load_record_family<T: serde::de::DeserializeOwned>(
    connection: &Connection,
    run_id: &str,
    kind: TaskRecordKind,
    validate: impl Fn(&T, &str, &str) -> bool,
) -> Result<Vec<T>, ShadowError> {
    let mut statement=connection.prepare("SELECT record_id,status,position,payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind=?2 ORDER BY position,record_id")
        .map_err(|error|sql_error("prepare current Run record family",error))?;
    let rows = statement
        .query_map(params![run_id, kind.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|error| sql_error("read current Run record family", error))?;
    let mut values = Vec::new();
    for row in rows {
        let (id, status, position, content) =
            row.map_err(|error| sql_error("read current Run record", error))?;
        let value: T = decode_content(connection, &content)?;
        if read_sequence(position)? == 0 || !validate(&value, &id, &status) {
            return Err(ShadowError::Decode(
                "Run record disagrees with its selected identity/status/source".into(),
            ));
        }
        values.push(value);
    }
    Ok(values)
}

pub(crate) fn load_artifacts(
    database: &SqliteDatabase,
    run_id: &str,
) -> Result<Vec<super::super::types::Artifact>, ShadowError> {
    read_with(database, |connection| {
        load_record_family(
            connection,
            run_id,
            TaskRecordKind::Artifact,
            |value: &super::super::types::Artifact, id, status| {
                artifact_matches(value, run_id, id, Some(status))
            },
        )
    })
}

/// Stored raw-input records through one journal cut, in sequence order.
pub(crate) fn load_raw_input_records(
    database: &SqliteDatabase,
    run_id: &str,
    through_sequence: u64,
) -> Result<Vec<serde_json::Value>, ShadowError> {
    read_with(database, |connection| {
        let mut statement = connection
            .prepare(
                "SELECT position, payload_content_id FROM echo_product_task_record \
                 WHERE run_id = ?1 AND record_kind = ?2 ORDER BY position, record_id",
            )
            .map_err(|error| sql_error("prepare raw input record read", error))?;
        let rows = statement
            .query_map(params![run_id, TaskRecordKind::RawInput.as_str()], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| sql_error("read raw input records", error))?;
        let mut values = Vec::new();
        for row in rows {
            let (position, content_id) =
                row.map_err(|error| sql_error("read raw input record row", error))?;
            if read_sequence(position)? > through_sequence {
                continue;
            }
            values.push(decode_content(connection, &content_id)?);
        }
        Ok(values)
    })
}

// ── Committed event history ─────────────────────────────────────────────────
//
// The event family is bounded *history*: it serves display, tracing and
// subscription catch-up, and it is read by `(run_id, record_kind='event',
// position)` keyset so a page never loads the whole tail. It is never folded
// back into current state — `load_current` above stays the only recovery path.

/// Queryable spelling of one committed event's fact, for the `status` column.
///
/// The payload keeps the complete event, so this is only the indexable name of
/// the fact family (the same role `artifact.kind`/`review.outcome` play for
/// their rows). It uses the product's single wire spelling of an event kind, so
/// a SQL filter and a Rust comparison can never disagree.
pub(crate) fn event_status(event: &RuntimeTaskEvent) -> String {
    event.event_type.as_str().to_string()
}

/// One bounded page of committed events, in journal order.
///
/// `limit` is applied by SQLite (`LIMIT -1` means "the qualified suffix"), and
/// the keyset predicate is `position > after_sequence`, so the read cost is a
/// range scan of the covering index followed by at most `limit` content reads.
/// Nothing is replayed and no unrelated record family is touched.
pub(crate) fn load_events_after(
    database: &SqliteDatabase,
    run_id: &str,
    after_sequence: u64,
    limit: Option<usize>,
) -> Result<Vec<RuntimeTaskEvent>, ShadowError> {
    let limit = match limit {
        Some(0) => return Ok(Vec::new()),
        Some(limit) => i64::try_from(limit).unwrap_or(i64::MAX),
        None => -1,
    };
    read_with(database, |connection| {
        let mut statement = connection
            .prepare(
                "SELECT position, payload_content_id FROM echo_product_task_record \
                 WHERE run_id = ?1 AND record_kind = ?2 AND position > ?3 \
                 ORDER BY position, record_id LIMIT ?4",
            )
            .map_err(|error| sql_error("prepare TaskRuntime event page read", error))?;
        let rows = statement
            .query_map(
                params![
                    run_id,
                    TaskRecordKind::Event.as_str(),
                    sequence_blob(after_sequence),
                    limit
                ],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(|error| sql_error("read TaskRuntime event page", error))?;
        let mut events: Vec<RuntimeTaskEvent> = Vec::new();
        let mut previous = after_sequence;
        for row in rows {
            let (position, content_id) =
                row.map_err(|error| sql_error("read TaskRuntime event row", error))?;
            let sequence = read_sequence(position)?;
            let event: RuntimeTaskEvent = decode_content(connection, &content_id)?;
            let stored = u64::try_from(event.seq).map_err(|_| {
                ShadowError::Decode(format!(
                    "TaskRuntime run {run_id} event row {sequence} has a negative sequence"
                ))
            })?;
            if stored != sequence || sequence <= previous || event.run_id != run_id {
                return Err(ShadowError::Decode(format!(
                    "TaskRuntime run {run_id} event history is not ordered: row {sequence} carries \
                     sequence {stored} for run '{}'",
                    event.run_id
                )));
            }
            previous = sequence;
            events.push(event);
        }
        Ok(events)
    })
}

/// 删除不能只相信会话索引。格式 12 没有第二个可按会话查找的归属键，
/// 因而仅在删除前遍历原作用域的存活 Run，核对独立的 authority/current。
/// 同一快照内仅为目标会话读取完整 TaskRun 和 Goal，全部验证后才交给调用者。
pub(crate) fn runs_for_conversation_deletion(
    database: &SqliteDatabase,
    scope_id: &str,
    conversation_id: &str,
) -> Result<Vec<TaskRun>, ShadowError> {
    use echo_agent::sqlite::CONTENT_HASH_WINDOW_BYTES;

    read_with(database, |connection| {
        // 不在 WHERE 过滤归属行。缺行、额外的非 current 行和大块均须由原读者核验。
        let mut statement = connection
            .prepare(&format!(
                "SELECT {RUN_HEADER_COLUMNS},a.position,a.payload_content_id,b.payload,b.sha256
                 FROM echo_product_task_run r LEFT JOIN echo_product_task_goal goal ON goal.run_id=r.run_id
                 LEFT JOIN echo_product_task_record a ON a.run_id=r.run_id AND a.record_kind='authority'
                 LEFT JOIN echo_agent_content_blob b ON a.record_id='current' AND b.content_id=a.payload_content_id
                   AND b.codec=?2 AND b.byte_length<={CONTENT_HASH_WINDOW_BYTES}
                   AND typeof(b.byte_length)='integer' AND b.byte_length=length(b.payload)
                   AND NOT EXISTS (SELECT 1 FROM echo_agent_content_hash_window w WHERE w.content_id=b.content_id)
                 WHERE r.workspace_id=?1 AND NOT EXISTS (
                     SELECT 1 FROM echo_product_task_record d
                     WHERE d.run_id=r.run_id AND d.record_kind='deletion')"
            ))
            .map_err(|error| sql_error("prepare Run deletion inventory", error))?;
        let mut rows = statement
            .query(params![scope_id, CODEC_JSON])
            .map_err(|error| sql_error("query Run deletion inventory", error))?;
        let mut runs = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| sql_error("read Run deletion inventory", error))?
        {
            let header = RunHeader::from_row(row)
                .map_err(|error| sql_error("read deletion header", error))?;
            if let Some(bytes) = checked_short_content(row, 11, 12)? {
                let position = read_sequence(
                    row.get(9)
                        .map_err(|error| sql_error("read authority position", error))?,
                )?;
                let id: String = row
                    .get(10)
                    .map_err(|error| sql_error("read authority content", error))?;
                validate_authority(&header, position, &decode_json(&id, &bytes)?)?;
            } else {
                load_authority_record(connection, &header)?;
            }
            if header.conversation_id == conversation_id {
                runs.push(header.decode_run(connection)?);
            }
        }
        runs.sort_by(|a, b| (b.created_at, &b.run_id).cmp(&(a.created_at, &a.run_id)));
        Ok(runs)
    })
}

/// 会话查询在一条语句里读取短正文和 Goal。只接纳按格式 12 无窗口的块。
/// 大块、缺块、异常元数据和其他 codec 仍交给原读者完整验证，不能过滤掉 Run。
fn conversation_run_select() -> String {
    use echo_agent::sqlite::CONTENT_HASH_WINDOW_BYTES;
    format!(
        "SELECT {RUN_HEADER_COLUMNS},b.payload,b.sha256,g.payload,g.sha256
         FROM echo_product_task_run r LEFT JOIN echo_product_task_goal goal ON goal.run_id=r.run_id
         LEFT JOIN echo_agent_content_blob b ON b.content_id=r.payload_content_id
           AND b.codec=? AND b.byte_length<={CONTENT_HASH_WINDOW_BYTES}
           AND typeof(b.byte_length)='integer' AND b.byte_length=length(b.payload)
           AND NOT EXISTS (SELECT 1 FROM echo_agent_content_hash_window w WHERE w.content_id=b.content_id)
         LEFT JOIN echo_agent_content_blob g ON g.content_id=goal.goal_content_id
           AND g.codec=? AND g.byte_length<={CONTENT_HASH_WINDOW_BYTES}
           AND typeof(g.byte_length)='integer' AND g.byte_length=length(g.payload)
           AND NOT EXISTS (SELECT 1 FROM echo_agent_content_hash_window w WHERE w.content_id=g.content_id)"
    )
}

/// SQL 已限定短块的类型、长度和无窗口条件，摘要异常则交给原内容读者报告原错误。
fn checked_short_content(
    row: &echo_agent::sqlite::rusqlite::Row<'_>,
    payload_column: usize,
    digest_column: usize,
) -> Result<Option<Vec<u8>>, ShadowError> {
    use sha2::{Digest, Sha256};

    let bytes = |column: usize| {
        row.get::<_, Option<Vec<u8>>>(column)
            .map_err(|error| sql_error("read conversation Run content", error))
    };
    let (Some(payload), Some(digest)) = (bytes(payload_column)?, bytes(digest_column)?) else {
        return Ok(None);
    };
    let actual: [u8; 32] = Sha256::digest(&payload).into();
    Ok((digest.as_slice() == actual.as_slice()).then_some(payload))
}

fn decode_conversation_run(
    connection: &Connection,
    header: &RunHeader,
    row: &echo_agent::sqlite::rusqlite::Row<'_>,
) -> Result<TaskRun, ShadowError> {
    let (Some(payload), Some(goal)) = (
        checked_short_content(row, 9, 10)?,
        checked_short_content(row, 11, 12)?,
    ) else {
        return header.decode_run(connection);
    };
    let run = decode_json(&header.payload_content_id, &payload)?;
    header.validate_run(&run)?;
    RunHeader::validate_goal(run, echo_agent::sqlite::CODEC_TEXT, &goal)
}

/// Indexed current-header query, including keyset limits before content
/// decoding. In particular boot's status filter never hydrates completed runs.
pub(crate) fn query_run_headers(
    database: &SqliteDatabase,
    scope_id: &str,
    query: &super::super::store::queries::RunHeaderQuery<'_>,
) -> Result<Vec<TaskRun>, ShadowError> {
    use echo_agent::sqlite::rusqlite::types::Value;
    if query
        .workspace_id
        .is_some_and(|workspace| workspace != scope_id)
    {
        return Err(ShadowError::Rebuild(
            "TaskRuntime query belongs to another workspace scope".into(),
        ));
    }
    let mut parameters: Vec<Value> = Vec::new();
    let mut sql = if query.conversation_id.is_some() {
        parameters.push(CODEC_JSON.to_string().into());
        parameters.push(echo_agent::sqlite::CODEC_TEXT.to_string().into());
        conversation_run_select()
    } else {
        format!(
            "SELECT {RUN_HEADER_COLUMNS} FROM echo_product_task_run r LEFT JOIN echo_product_task_goal goal ON goal.run_id=r.run_id"
        )
    };
    sql.push_str(
        " WHERE r.workspace_id=? AND NOT EXISTS (SELECT 1 FROM echo_product_task_record d WHERE d.run_id=r.run_id AND d.record_kind='deletion')",
    );
    parameters.push(scope_id.to_string().into());
    if let Some(conversation) = query.conversation_id {
        sql.push_str(" AND r.conversation_id=?");
        parameters.push(conversation.to_string().into());
    }
    if query.visible_only {
        sql.push_str(" AND r.visible_in_task_ui=1");
    } else if !query.statuses.is_empty() {
        sql.push_str(" AND r.visible_in_task_ui IN (0,1)");
    }
    if !query.statuses.is_empty() {
        sql.push_str(" AND r.status IN (");
        sql.push_str(&vec!["?"; query.statuses.len()].join(","));
        sql.push(')');
        parameters.extend(
            query
                .statuses
                .iter()
                .map(|status| Value::Text(status.as_str().to_string())),
        );
    }
    for (bound, comparison) in [(query.upper, "<="), (query.after, "<")] {
        if let Some(bound) = bound {
            sql.push_str(&format!(" AND (r.created_at,r.run_id) {comparison} (?,?)"));
            parameters.push(
                bound
                    .created_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
                    .into(),
            );
            parameters.push(bound.run_id.clone().into());
        }
    }
    sql.push_str(" ORDER BY r.created_at DESC,r.run_id DESC LIMIT ?");
    parameters.push(
        query
            .limit
            .map(|limit| i64::try_from(limit).unwrap_or(i64::MAX))
            .unwrap_or(-1)
            .into(),
    );
    read_with(database, |connection| {
        let mut statement = connection
            .prepare(&sql)
            .map_err(|error| sql_error("prepare TaskRuntime header query", error))?;
        let mut rows = statement
            .query(echo_agent::sqlite::rusqlite::params_from_iter(
                parameters.iter(),
            ))
            .map_err(|error| sql_error("query TaskRuntime headers", error))?;
        let mut result = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| sql_error("read TaskRuntime header", error))?
        {
            let header = RunHeader::from_row(row)
                .map_err(|error| sql_error("decode TaskRuntime header", error))?;
            let run = if query.conversation_id.is_some() {
                decode_conversation_run(connection, &header, row)?
            } else {
                header.decode_run(connection)?
            };
            if query.visible_only && query.conversation_id.is_some() {
                let current = load_current_in_connection(connection, &run.run_id, scope_id)?
                    .ok_or_else(|| {
                        ShadowError::Decode("visible Run has no current record".into())
                    })?;
                if !current.visible_in_task_ui() || current.deletion.is_some() {
                    return Err(ShadowError::Decode(
                        "Run visibility differs from its original execution profile".into(),
                    ));
                }
            }
            result.push(run);
        }
        Ok(result)
    })
}

/// The four-field summary keeps the exact header query and every current-row
/// validation: only the already validated full values are projected afterwards.
pub(crate) fn query_run_summaries(
    database: &SqliteDatabase,
    scope_id: &str,
    query: &super::super::store::queries::RunHeaderQuery<'_>,
) -> Result<Vec<super::super::store::RunSummary>, ShadowError> {
    query_run_headers(database, scope_id, query)
        .map(|runs| runs.into_iter().map(Into::into).collect())
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RunResidualRecord<V = EventFoldResidual> {
    run_id: String,
    scope_id: String,
    head_sequence: u64,
    value: V,
}

impl RunResidualRecord {
    fn owner_status(&self) -> &'static str {
        residual_owner_status(
            self.value.physical_owner_intents.is_empty()
                && !self
                    .value
                    .background_cells
                    .values()
                    .any(BackgroundCellState::is_active),
            self.value.physical_owner_intent_error.is_none(),
        )
    }
}

fn residual_owner_status(no_intents: bool, no_error: bool) -> &'static str {
    if no_intents && no_error {
        "settled"
    } else {
        "pending"
    }
}
