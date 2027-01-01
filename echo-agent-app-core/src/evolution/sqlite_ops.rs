//! SQLite current-state storage for the Echo evolution domain.
//!
//! This module owns the product tables that are the single current-state
//! authority for the Review Inbox and the background review owner:
//! `echo_product_review_candidate` and `echo_product_review_operation`, transcribed
//! column-for-column from
//! `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/chapters/
//! 01-数据库表设计.md` § 记忆、技能与 review. The prepared/completed operation rows
//! and the change audit entry are created by
//! [`echo_agent::evolution::ensure_evolution_schema`] because the change entry has
//! a real foreign key to `echo_agent_mutation_operation`; this module's
//! [`ensure_evolution_schema`] runs both, so callers register one entry point.
//!
//! ## What is "current state" here
//!
//! - one row per evidence candidate: `status`, `revision`, the candidate payload
//!   content reference and `updated_at`. The payload additionally keeps the
//!   candidate's recorded user-interaction events, because the target table has
//!   no interaction table and the original `Review Inbox` derives its `expired`
//!   flag from the latest stale-proposal failure. Storing them inside the
//!   candidate's own current-state row keeps one authority instead of adding a
//!   parallel event log.
//! - one row per background review operation: `status` is `prepared` until the
//!   terminal result is recorded, then `settled`. Restart recovery reads those
//!   rows directly; nothing is replayed from a file journal.
//! - one row per prepared/completed mutation operation, owned by
//!   [`echo_agent::evolution::SqliteMutationOperations`].
//!
//! All writes commit the business row, its content reference and the original
//! operation receipt inside one `SqliteDatabase::transaction_blocking` call.

use std::collections::HashMap;
#[cfg(test)]
use std::collections::HashSet;
use std::sync::Arc;
#[cfg(test)]
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, SecondsFormat, Utc};
use echo_agent::evolution::{
    ChangeLog, SqliteChangeLog, SqliteMutationOperations, ensure_evolution_schema as ensure_audit,
};
use echo_agent::sqlite::SqliteDatabase;
use echo_agent::sqlite::rusqlite::{self, Connection, OptionalExtension, Transaction};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::evidence::{
    EvidenceCandidate, EvidenceCandidateStatus, EvidenceInteractionAction, EvidenceInteractionEvent,
};

/// `echo_product_review_candidate` + inbox index, transcribed from the design
/// chapter.
pub const EVIDENCE_CANDIDATE_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_product_review_candidate (
    scope_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, candidate_id)
);
CREATE INDEX IF NOT EXISTS idx_evidence_inbox ON echo_product_review_candidate(scope_id, status, updated_at, candidate_id);
"#;

/// `echo_product_review_operation` + pending index, transcribed from the design
/// chapter.
pub const REVIEW_OPERATION_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_product_review_operation (
    scope_id TEXT NOT NULL,
    review_id TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, review_id)
);
CREATE INDEX IF NOT EXISTS idx_review_pending ON echo_product_review_operation(scope_id, status, updated_at, review_id);
"#;

/// Evidence candidate rows are `pending`, `applied` or `rejected` current state.
pub const EVIDENCE_STATUS_PENDING: &str = "pending";
pub const EVIDENCE_STATUS_APPLIED: &str = "applied";
pub const EVIDENCE_STATUS_REJECTED: &str = "rejected";

/// Review rows stay `prepared` until the terminal result is durable.
pub const REVIEW_STATUS_PREPARED: &str = "prepared";
pub const REVIEW_STATUS_SETTLED: &str = "settled";

const EVIDENCE_TABLE: &str = "echo_product_review_candidate";
const EVIDENCE_ID: &str = "candidate_id";
const REVIEW_TABLE: &str = "echo_product_review_operation";
const REVIEW_ID: &str = "review_id";

pub(crate) fn evidence_status_str(status: EvidenceCandidateStatus) -> &'static str {
    match status {
        EvidenceCandidateStatus::Pending => EVIDENCE_STATUS_PENDING,
        EvidenceCandidateStatus::Applied => EVIDENCE_STATUS_APPLIED,
        EvidenceCandidateStatus::Rejected => EVIDENCE_STATUS_REJECTED,
    }
}

fn evidence_status_from_str(value: &str) -> Result<EvidenceCandidateStatus, String> {
    match value {
        EVIDENCE_STATUS_PENDING => Ok(EvidenceCandidateStatus::Pending),
        EVIDENCE_STATUS_APPLIED => Ok(EvidenceCandidateStatus::Applied),
        EVIDENCE_STATUS_REJECTED => Ok(EvidenceCandidateStatus::Rejected),
        other => Err(format!("unknown evidence candidate status {other:?}")),
    }
}

fn canonical_timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_timestamp(value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|error| format!("invalid stored evolution timestamp {value:?}: {error}"))
}

fn evolution_error(message: impl Into<String>) -> echo_agent::error::ReactError {
    echo_agent::error::MemoryError::SerializationError(message.into()).into()
}

/// The original candidate plus the interaction events recorded for it.
///
/// This is the value stored behind `payload_content_id`; it is the candidate's
/// current state, not an append-only log file.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredEvidenceCandidate {
    pub candidate: EvidenceCandidate,
    #[serde(default)]
    pub interactions: Vec<EvidenceInteractionEvent>,
}

/// One mutation of a candidate's current state.
pub(crate) enum EvidenceMutation {
    /// Rewrite the candidate row (status, revision, payload) in place.
    ///
    /// Boxed so one mutation value does not carry the whole candidate inline;
    /// the interaction variant is much smaller.
    Candidate(Box<EvidenceCandidate>),
    /// Append one recorded user interaction to an existing candidate row.
    Interaction(EvidenceInteractionEvent),
}

/// Test-only single-shot failures for evidence candidate writes.
///
/// Keyed by the exact candidate content so a case can fail the next inbox write
/// of its own candidate without an unwritable filesystem and without another
/// concurrently running case consuming the injection.
#[cfg(test)]
fn evidence_write_faults() -> &'static Mutex<HashSet<String>> {
    static FAULTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Arm one injected failure for the next evidence write of `content`.
#[cfg(test)]
pub(crate) fn fail_next_evidence_write_for_content(content: &str) {
    evidence_write_faults()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(content.to_string());
}

#[cfg(test)]
fn take_evidence_write_fault(content: &str) -> bool {
    evidence_write_faults()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(content)
}

/// One decoded current-state row.
#[derive(Debug, Clone)]
pub(crate) struct StoredEvolutionRow<T> {
    pub id: String,
    pub status: String,
    pub revision: u64,
    pub updated_at: DateTime<Utc>,
    pub payload: T,
}

/// Shared SQLite owner for the evolution current-state tables.
///
/// Cloning the handle shares one database owner; the store never opens a second
/// connection or a sidecar file. `scope_id` is the workspace/user business scope
/// (`state::business_schema::business_scope_id`) so rows from two workspaces that
/// happen to share a database file can never collide.
#[derive(Clone)]
pub struct EvolutionStore {
    database: SqliteDatabase,
    scope_id: String,
    change_log: Arc<SqliteChangeLog>,
    operations: Arc<SqliteMutationOperations>,
}

/// 原 Framework 准备对象和候选最终写入共享的事务输入。
pub(crate) struct EvidenceAtomicCommit<'a> {
    pub operation_id: &'a str,
    pub action: &'static str,
    pub request_digest: [u8; 32],
    pub expected: &'a EvidenceCandidate,
    pub result: EvidenceCandidate,
    pub committer: &'a echo_agent::evolution::SqliteMemoryMutationCommitter,
    pub prepared: Option<&'a echo_agent::evolution::PreparedMemoryMutation>,
}

pub(crate) struct EvidenceAtomicResult {
    pub candidate: EvidenceCandidate,
    pub newly_committed: bool,
}

const EVIDENCE_ACTION_KIND: &str = "evidence_action";

fn evidence_action_result(
    record: &echo_agent::evolution::MutationOperationRecord,
) -> Result<EvidenceCandidate, String> {
    if record.mutation_kind != EVIDENCE_ACTION_KIND
        || record.phase != echo_agent::evolution::MutationPhase::Settled
    {
        return Err("evidence action receipt is not settled".into());
    }
    let result = record
        .payload
        .get("result_json")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "evidence action receipt has no original result".to_string())?;
    let candidate: EvidenceCandidate = serde_json::from_str(result)
        .map_err(|e| format!("evidence action result is invalid: {e}"))?;
    if candidate.candidate_id != record.target_key {
        return Err("evidence action receipt belongs to another candidate".into());
    }
    Ok(candidate)
}

impl EvolutionStore {
    /// Create/verify every evolution table and bind the store to one scope.
    pub fn new(database: SqliteDatabase, scope_id: impl Into<String>) -> anyhow::Result<Self> {
        let scope_id = scope_id.into();
        if scope_id.is_empty() {
            anyhow::bail!("evolution store scope must not be empty");
        }
        ensure_evolution_schema(&database)?;
        let change_log = SqliteChangeLog::from_database(database.clone(), scope_id.clone())
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let operations =
            SqliteMutationOperations::from_database(database.clone(), scope_id.clone())
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        Ok(Self {
            database,
            scope_id,
            change_log: Arc::new(change_log),
            operations: Arc::new(operations),
        })
    }

    /// The shared database owner behind every evolution row.
    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    /// Business scope key of every row this store writes.
    pub fn scope_id(&self) -> &str {
        &self.scope_id
    }

    /// Change audit log on the same database and scope.
    pub fn change_log(&self) -> Arc<SqliteChangeLog> {
        Arc::clone(&self.change_log)
    }

    /// Change audit log as the framework trait object.
    pub fn change_log_dyn(&self) -> Arc<dyn ChangeLog> {
        self.change_log.clone()
    }

    /// Prepared/completed mutation operation store.
    pub fn operations(&self) -> &SqliteMutationOperations {
        &self.operations
    }

    /// Shared handle for owners (skill authority, candidate detector, rule
    /// promoter) that must bind the same mutation-operation table.
    pub fn operations_arc(&self) -> Arc<SqliteMutationOperations> {
        Arc::clone(&self.operations)
    }

    /// Physical database file, so a GUI watcher can follow the real storage
    /// instead of a retired JSONL file.
    pub fn physical_path(&self) -> &std::path::Path {
        self.database.path()
    }

    // ── Evidence candidates ──────────────────────────────────────────────

    /// Current-state payload of one candidate, including its interactions.
    ///
    /// The row columns are checked against the payload so a tampered or
    /// half-written row fails closed instead of being presented as state.
    pub(crate) fn read_evidence_candidate(
        &self,
        candidate_id: &str,
    ) -> Result<Option<StoredEvidenceCandidate>, String> {
        let scope_id = self.scope_id.clone();
        let candidate_id = candidate_id.to_string();
        let rows = self
            .database
            .read_blocking(None, |connection| {
                collect_rows::<StoredEvidenceCandidate>(
                    connection,
                    &scope_id,
                    EVIDENCE_TABLE,
                    EVIDENCE_ID,
                    None,
                    Some(&candidate_id),
                )
            })
            .map_err(|error| error.to_string())?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        Self::checked_candidate(row).map(Some)
    }

    fn checked_candidate(
        row: StoredEvolutionRow<StoredEvidenceCandidate>,
    ) -> Result<StoredEvidenceCandidate, String> {
        let candidate_id = &row.id;
        if row.payload.candidate.candidate_id != *candidate_id
            || row
                .payload
                .interactions
                .iter()
                .any(|event| event.candidate_id != *candidate_id)
        {
            return Err("evidence row does not belong to the requested candidate".into());
        }
        let stored_status = evidence_status_from_str(&row.status)?;
        if stored_status != row.payload.candidate.status {
            return Err(format!(
                "evidence candidate {candidate_id} row status {} disagrees with payload",
                row.status
            ));
        }
        if row.updated_at != row.payload.candidate.updated_at {
            return Err(format!(
                "evidence candidate {candidate_id} row updated_at disagrees with payload"
            ));
        }
        if row.payload.candidate.revision != row.revision {
            return Err(format!(
                "evidence candidate {candidate_id} row revision {} disagrees with payload revision {}",
                row.revision, row.payload.candidate.revision
            ));
        }
        Ok(row.payload)
    }

    /// 先在格式 12 的收件箱索引定位，再解码本批载荷。额外一行仅判断是否还有下一批。
    pub(crate) fn evidence_window(
        &self,
        status: EvidenceCandidateStatus,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<(Vec<StoredEvidenceCandidate>, bool), String> {
        if !(1..=100).contains(&limit) {
            return Err("invalid evidence page size".into());
        }
        self.database
            .read_blocking(None, |conn| {
                let mut sql =
                    "SELECT candidate_id, status, revision, payload_content_id, updated_at
                  FROM echo_product_review_candidate
                 WHERE scope_id = ?1 AND status = ?2"
                        .to_string();
                if after.is_some() {
                    sql.push_str(" AND (updated_at,candidate_id)<(?4,?5)");
                }
                sql.push_str(" ORDER BY updated_at DESC,candidate_id DESC LIMIT ?3");
                let mut stmt = conn
                    .prepare(&sql)
                    .map_err(|err| evolution_error(err.to_string()))?;
                let count = i64::try_from(limit.saturating_add(1))
                    .map_err(|err| evolution_error(err.to_string()))?;
                let status = evidence_status_str(status);
                let mut rows = match after {
                    Some((at, id)) => {
                        stmt.query(rusqlite::params![self.scope_id, status, count, at, id])
                    }
                    None => stmt.query(rusqlite::params![self.scope_id, status, count]),
                }
                .map_err(|err| evolution_error(err.to_string()))?;
                let mut result = Vec::with_capacity(limit);
                while let Some(row) = rows
                    .next()
                    .map_err(|err| evolution_error(err.to_string()))?
                {
                    if result.len() == limit {
                        return Ok((result, true));
                    }
                    result.push(
                        Self::checked_candidate(decode_row(conn, row)?).map_err(evolution_error)?,
                    );
                }
                Ok((result, false))
            })
            .map_err(|err| err.to_string())
    }

    /// Every current candidate row, oldest `updated_at` first.
    pub(crate) fn read_evidence_candidates(
        &self,
    ) -> Result<Vec<StoredEvolutionRow<StoredEvidenceCandidate>>, String> {
        self.read_rows(EVIDENCE_TABLE, EVIDENCE_ID, None)
    }

    /// Candidates and their recorded interactions in this scope.
    ///
    /// The Review Inbox projection needs both: `expired` is derived from the
    /// latest stale-proposal failure interaction.
    pub(crate) fn read_evidence_state(
        &self,
    ) -> Result<
        (
            HashMap<String, EvidenceCandidate>,
            Vec<EvidenceInteractionEvent>,
        ),
        String,
    > {
        let rows = self.read_evidence_candidates()?;
        let mut candidates = HashMap::new();
        let mut interactions = Vec::new();
        for row in rows {
            interactions.extend(row.payload.interactions.iter().cloned());
            candidates.insert(row.id, row.payload.candidate);
        }
        Ok((candidates, interactions))
    }

    // ── Review operations ────────────────────────────────────────────────

    /// Every review operation row in this scope, oldest `updated_at` first.
    ///
    /// `status = None` returns both prepared and settled rows; the recovery
    /// owner filters on [`REVIEW_STATUS_PREPARED`].
    pub(crate) fn read_review_operations<T: DeserializeOwned>(
        &self,
        status: Option<&str>,
    ) -> Result<Vec<StoredEvolutionRow<T>>, String> {
        self.read_rows(REVIEW_TABLE, REVIEW_ID, status)
    }

    pub(crate) fn read_review_operation<T: DeserializeOwned>(
        &self,
        id: &str,
    ) -> Result<Option<StoredEvolutionRow<T>>, String> {
        self.database
            .read_blocking(None, |connection| {
                Ok(collect_rows(
                    connection,
                    &self.scope_id,
                    REVIEW_TABLE,
                    REVIEW_ID,
                    None,
                    Some(id),
                )?
                .into_iter()
                .next())
            })
            .map_err(|e| e.to_string())
    }

    /// Inspect and mutate one review under the same SQLite transaction. The
    /// callback sees the committed current row and cannot overwrite a terminal
    /// row using a stale read from another owner.
    pub(crate) fn mutate_review_operation<T: DeserializeOwned + Serialize, R>(
        &self,
        id: &str,
        mutate: impl FnOnce(
            Option<StoredEvolutionRow<T>>,
        ) -> Result<(R, Option<(&'static str, T)>), String>,
    ) -> Result<R, String> {
        self.database
            .transaction_blocking(None, |transaction| {
                let current = collect_rows(
                    transaction,
                    &self.scope_id,
                    REVIEW_TABLE,
                    REVIEW_ID,
                    None,
                    Some(id),
                )?
                .into_iter()
                .next();
                let revision = current.as_ref().map_or(Ok(1), |row| {
                    row.revision
                        .checked_add(1)
                        .ok_or_else(|| evolution_error("review revision exhausted"))
                })?;
                let (result, next) = mutate(current).map_err(evolution_error)?;
                if let Some((status, payload)) = next {
                    write_row_in(
                        transaction,
                        &RowKey::new(REVIEW_TABLE, REVIEW_ID, &self.scope_id, id),
                        status,
                        revision,
                        Utc::now(),
                        &payload,
                    )?;
                }
                Ok(result)
            })
            .map_err(|e| e.to_string())
    }

    /// Write one review operation row at the given status/revision.
    #[cfg(test)]
    pub(crate) fn write_review_operation<T: Serialize>(
        &self,
        review_id: &str,
        status: &str,
        revision: u64,
        updated_at: DateTime<Utc>,
        payload: &T,
    ) -> Result<(), String> {
        self.write_row(
            RowKey::new(REVIEW_TABLE, REVIEW_ID, &self.scope_id, review_id),
            status,
            revision,
            updated_at,
            payload,
        )
    }

    pub(crate) fn evidence_action_receipt(
        &self,
        id: &str,
        digest: [u8; 32],
    ) -> Result<Option<EvidenceCandidate>, String> {
        let Some(record) = self.operations.record(id).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        if record.request_digest != digest {
            return Err("evidence action identity reused for a different request".into());
        }
        evidence_action_result(&record).map(Some)
    }

    pub(crate) fn latest_evidence_action_receipt(
        &self,
        candidate_id: &str,
        action: &str,
    ) -> Result<Option<EvidenceCandidate>, String> {
        let Some(record) = self
            .operations
            .latest_by_target(EVIDENCE_ACTION_KIND, candidate_id)
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        if record
            .payload
            .get("action")
            .and_then(serde_json::Value::as_str)
            != Some(action)
        {
            return Ok(None);
        }
        evidence_action_result(&record).map(Some)
    }

    /// 候选 CAS、原领域记忆提交和 action 回执只能作为一个同 owner 单元提交。
    pub(crate) fn commit_evidence_action(
        &self,
        request: EvidenceAtomicCommit<'_>,
    ) -> Result<EvidenceAtomicResult, String> {
        self.database.transaction_blocking(None,|transaction|{
            if let Some(record)=self.operations.record_in_transaction(transaction,request.operation_id)?{
                if record.request_digest!=request.request_digest || record.target_key!=request.expected.candidate_id{return Err(evolution_error("evidence action identity reused for a different request"));}
                return Ok(EvidenceAtomicResult {candidate:evidence_action_result(&record).map_err(evolution_error)?,newly_committed:false});
            }
            if !matches!(request.action,"accept"|"undo") || request.result.candidate_id!=request.expected.candidate_id || request.result.revision!=request.expected.revision.checked_add(1).ok_or_else(||evolution_error("evidence revision exhausted"))? {
                return Err(evolution_error("invalid evidence action result identity"));
            }
            let mut stored=collect_rows::<StoredEvidenceCandidate>(transaction,&self.scope_id,EVIDENCE_TABLE,EVIDENCE_ID,None,Some(&request.expected.candidate_id))?.into_iter().next().ok_or_else(||evolution_error("evidence candidate disappeared before commit"))?.payload;
            if serde_json::to_value(&stored.candidate).map_err(|e|evolution_error(e.to_string()))?!=serde_json::to_value(request.expected).map_err(|e|evolution_error(e.to_string()))?{
                return Err(evolution_error("evidence candidate changed; refresh before applying"));
            }
            if request.result.fingerprint!=request.expected.fingerprint {
                let others=collect_rows::<StoredEvidenceCandidate>(transaction,&self.scope_id,EVIDENCE_TABLE,EVIDENCE_ID,None,None)?;
                if others.iter().any(|row|row.id!=request.expected.candidate_id && row.payload.candidate.fingerprint==request.result.fingerprint){return Err(evolution_error("edited content duplicates another candidate"));}
            }
            if let Some(prepared)=request.prepared {request.committer.commit_prepared_in_transaction(transaction,prepared)?;}
            #[cfg(test)]
            if take_evidence_write_fault(&request.result.content){return Err(evolution_error("injected evidence candidate write failure"));}
            let now=Utc::now();
            let actions=if request.action=="accept" {vec![EvidenceInteractionAction::AcceptAttempt,EvidenceInteractionAction::AcceptSucceeded]}else{vec![EvidenceInteractionAction::UndoAttempt,EvidenceInteractionAction::UndoSucceeded]};
            stored.interactions.extend(actions.into_iter().map(|action|EvidenceInteractionEvent {schema_version:request.result.schema_version,record_type:"interaction".into(),event_id:format!("ei_{}",uuid::Uuid::new_v4().simple()),candidate_id:request.result.candidate_id.clone(),action,timestamp:now}));
            stored.candidate=request.result;
            write_evidence_row(transaction,&self.scope_id,&stored)?;
            let payload=serde_json::json!({"action":request.action,"expected_revision":request.expected.revision,"expected_fingerprint":request.expected.fingerprint,"result_json":serde_json::to_string(&stored.candidate).map_err(|e|evolution_error(e.to_string()))?});
            self.operations.prepare_in_transaction(transaction,request.operation_id,EVIDENCE_ACTION_KIND,&request.expected.candidate_id,request.request_digest,&payload)?;
            self.operations.complete_in_transaction(transaction,request.operation_id)?;
            Ok(EvidenceAtomicResult {candidate:stored.candidate,newly_committed:true})
        }).map_err(|e|e.to_string())
    }

    // ── Shared row helpers ───────────────────────────────────────────────

    /// Atomically read both current-state collections and apply one mutation.
    ///
    /// The read and the write of the candidate row and its content reference
    /// happen inside one `BEGIN IMMEDIATE` transaction, so two concurrent
    /// owners cannot both deduplicate against a stale snapshot.
    pub(crate) fn update_evidence<T, F>(&self, operation: F) -> Result<T, String>
    where
        F: FnOnce(
            &HashMap<String, EvidenceCandidate>,
            &mut Vec<EvidenceInteractionEvent>,
        ) -> Result<(T, Option<EvidenceMutation>), String>,
    {
        let scope_id = self.scope_id.clone();
        self.database
            .transaction_blocking(None, |transaction| {
                let rows = collect_rows::<StoredEvidenceCandidate>(
                    transaction,
                    &scope_id,
                    EVIDENCE_TABLE,
                    EVIDENCE_ID,
                    None,
                    None,
                )?;
                let mut latest = HashMap::new();
                let mut interactions = Vec::new();
                for row in rows {
                    for interaction in &row.payload.interactions {
                        interactions.push(interaction.clone());
                    }
                    latest.insert(row.id, row.payload.candidate);
                }
                let (value, mutation) =
                    operation(&latest, &mut interactions).map_err(evolution_error)?;
                match mutation {
                    None => Ok(value),
                    Some(EvidenceMutation::Candidate(candidate)) => {
                        let candidate = *candidate;
                        #[cfg(test)]
                        if take_evidence_write_fault(&candidate.content) {
                            return Err(evolution_error(
                                "injected evidence candidate write failure",
                            ));
                        }
                        let row_interactions = interactions
                            .into_iter()
                            .filter(|event| event.candidate_id == candidate.candidate_id)
                            .collect();
                        write_evidence_row(
                            transaction,
                            &scope_id,
                            &StoredEvidenceCandidate {
                                candidate,
                                interactions: row_interactions,
                            },
                        )?;
                        Ok(value)
                    }
                    Some(EvidenceMutation::Interaction(event)) => {
                        let candidate =
                            latest.get(&event.candidate_id).cloned().ok_or_else(|| {
                                evolution_error(format!(
                                    "evidence candidate '{}' is not present",
                                    event.candidate_id
                                ))
                            })?;
                        // The mutation *is* the event to append: the candidate row
                        // owns its interaction history, so a new event must be
                        // part of the rewritten payload. Without this the row would
                        // be rewritten with the untouched history and the event
                        // would be silently dropped.
                        interactions.push(event.clone());
                        let row_interactions = interactions
                            .into_iter()
                            .filter(|stored| stored.candidate_id == event.candidate_id)
                            .collect();
                        write_evidence_row(
                            transaction,
                            &scope_id,
                            &StoredEvidenceCandidate {
                                candidate,
                                interactions: row_interactions,
                            },
                        )?;
                        Ok(value)
                    }
                }
            })
            .map_err(|error| error.to_string())
    }

    #[cfg(test)]
    fn write_row<T: Serialize>(
        &self,
        row: RowKey,
        status: &str,
        revision: u64,
        updated_at: DateTime<Utc>,
        payload: &T,
    ) -> Result<(), String> {
        if row.id.is_empty() {
            return Err("evolution row identity must not be empty".to_string());
        }
        let status = status.to_string();
        self.database
            .transaction_blocking(None, |transaction| {
                write_row_in(transaction, &row, &status, revision, updated_at, payload)
            })
            .map_err(|error| error.to_string())
    }

    fn read_rows<T: DeserializeOwned>(
        &self,
        table: &'static str,
        id_column: &'static str,
        status: Option<&str>,
    ) -> Result<Vec<StoredEvolutionRow<T>>, String> {
        let scope_id = self.scope_id.clone();
        self.database
            .read_blocking(None, |connection| {
                collect_rows(connection, &scope_id, table, id_column, status, None)
            })
            .map_err(|error| error.to_string())
    }
}

/// Identity of exactly one current-state row.
///
/// The table and id column are compile-time constants of this module, never
/// caller input; `scope_id` and `id` always travel as bound parameters. Grouped
/// so the write helpers do not grow a long, error-prone positional parameter
/// list.
struct RowKey {
    table: &'static str,
    id_column: &'static str,
    scope_id: String,
    id: String,
}

impl RowKey {
    fn new(table: &'static str, id_column: &'static str, scope_id: &str, id: &str) -> Self {
        Self {
            table,
            id_column,
            scope_id: scope_id.to_string(),
            id: id.to_string(),
        }
    }
}

fn write_row_in<T: Serialize>(
    transaction: &Transaction<'_>,
    row: &RowKey,
    status: &str,
    revision: u64,
    updated_at: DateTime<Utc>,
    payload: &T,
) -> echo_agent::error::Result<()> {
    let table = row.table;
    let id_column = row.id_column;
    let scope_id = row.scope_id.as_str();
    let id = row.id.as_str();
    let sql = format!(
        "INSERT INTO {table} (scope_id, {id_column}, status, revision, payload_content_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(scope_id, {id_column}) DO UPDATE SET
            status = excluded.status,
            revision = excluded.revision,
            payload_content_id = excluded.payload_content_id,
            updated_at = excluded.updated_at"
    );
    let revision_sql =
        format!("SELECT revision FROM {table} WHERE scope_id = ?1 AND {id_column} = ?2");
    let durable_revision: Option<Vec<u8>> = transaction
        .query_row(&revision_sql, rusqlite::params![scope_id, id], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|error| evolution_error(format!("read evolution row revision: {error}")))?;
    if let Some(durable_revision) = durable_revision {
        let durable = echo_agent::sqlite::decode_sequence(&durable_revision)?;
        if revision < durable {
            return Err(evolution_error(format!(
                "evolution row {id} revision {revision} is older than durable {durable}"
            )));
        }
    }
    let content_id =
        echo_agent::sqlite::put_json(transaction, echo_agent::sqlite::CODEC_JSON, payload)?;
    let revision_bytes = echo_agent::sqlite::encode_sequence(revision);
    transaction
        .execute(
            &sql,
            rusqlite::params![
                scope_id,
                id,
                status,
                &revision_bytes[..],
                content_id,
                canonical_timestamp(updated_at)
            ],
        )
        .map_err(|error| evolution_error(format!("write evolution row: {error}")))?;
    Ok(())
}

fn write_evidence_row(
    transaction: &Transaction<'_>,
    scope_id: &str,
    payload: &StoredEvidenceCandidate,
) -> echo_agent::error::Result<()> {
    let row = RowKey::new(
        EVIDENCE_TABLE,
        EVIDENCE_ID,
        scope_id,
        &payload.candidate.candidate_id,
    );
    write_row_in(
        transaction,
        &row,
        evidence_status_str(payload.candidate.status),
        payload.candidate.revision,
        payload.candidate.updated_at,
        payload,
    )
}

fn decode_row<T: DeserializeOwned>(
    connection: &Connection,
    row: &rusqlite::Row<'_>,
) -> echo_agent::error::Result<StoredEvolutionRow<T>> {
    let id: String = row
        .get(0)
        .map_err(|error| evolution_error(format!("read evolution row id: {error}")))?;
    let status: String = row
        .get(1)
        .map_err(|error| evolution_error(format!("read evolution row status: {error}")))?;
    let revision: Vec<u8> = row
        .get(2)
        .map_err(|error| evolution_error(format!("read evolution row revision: {error}")))?;
    let content_id: String = row
        .get(3)
        .map_err(|error| evolution_error(format!("read evolution row content: {error}")))?;
    let updated_at: String = row
        .get(4)
        .map_err(|error| evolution_error(format!("read evolution row timestamp: {error}")))?;
    let revision = echo_agent::sqlite::decode_sequence(&revision)?;
    let (codec, bytes) =
        echo_agent::sqlite::get_content(connection, &content_id)?.ok_or_else(|| {
            evolution_error(format!(
                "evolution row {id} references missing content {content_id}"
            ))
        })?;
    if codec != echo_agent::sqlite::CODEC_JSON {
        return Err(evolution_error(format!(
            "evolution row {id} payload has unexpected codec {codec}"
        )));
    }
    let payload: T = serde_json::from_slice(&bytes)
        .map_err(|error| evolution_error(format!("decode evolution row {id} payload: {error}")))?;
    Ok(StoredEvolutionRow {
        id,
        status,
        revision,
        updated_at: parse_timestamp(&updated_at).map_err(evolution_error)?,
        payload,
    })
}

fn collect_rows<T: DeserializeOwned>(
    connection: &Connection,
    scope_id: &str,
    table: &'static str,
    id_column: &'static str,
    status: Option<&str>,
    id: Option<&str>,
) -> echo_agent::error::Result<Vec<StoredEvolutionRow<T>>> {
    // Placeholder indexes must follow the filters that are actually appended:
    // hard-coding `?2`/`?3` would leave a gap, and SQLite then demands more
    // parameters than are bound. The filters themselves are bound values.
    let mut sql = format!(
        "SELECT {id_column}, status, revision, payload_content_id, updated_at
           FROM {table} WHERE scope_id = ?1"
    );
    // Owned parameter boxes keep the placeholder numbering and the binding
    // list in lockstep; this mirrors the framework change-log reader.
    let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(scope_id.to_string())];
    if let Some(status) = status {
        sql.push_str(&format!(
            " AND status = ?{}",
            values.len().saturating_add(1)
        ));
        values.push(Box::new(status.to_string()));
    }
    if let Some(id) = id {
        sql.push_str(&format!(
            " AND {id_column} = ?{}",
            values.len().saturating_add(1)
        ));
        values.push(Box::new(id.to_string()));
    }
    sql.push_str(&format!(" ORDER BY updated_at ASC, {id_column} ASC"));
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| evolution_error(format!("prepare evolution row read: {error}")))?;
    let parameters = values
        .iter()
        .map(|value| value.as_ref() as &dyn rusqlite::ToSql)
        .collect::<Vec<_>>();
    let mut rows = statement
        .query(parameters.as_slice())
        .map_err(|error| evolution_error(format!("query evolution rows: {error}")))?;
    let mut collected = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| evolution_error(format!("read evolution row: {error}")))?
    {
        collected.push(decode_row(connection, row)?);
    }
    Ok(collected)
}

/// Create every evolution table in an already opened database.
///
/// Idempotent; the integration owner registers this one function from
/// `state/business_schema.rs`.
pub fn ensure_evolution_schema(database: &SqliteDatabase) -> anyhow::Result<()> {
    ensure_audit(database).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    database
        .transaction_blocking(None, |transaction| {
            transaction
                .execute_batch(EVIDENCE_CANDIDATE_DDL)
                .map_err(|error| {
                    evolution_error(format!("create echo_product_review_candidate: {error}"))
                })?;
            transaction
                .execute_batch(REVIEW_OPERATION_DDL)
                .map_err(|error| {
                    evolution_error(format!("create echo_product_review_operation: {error}"))
                })?;
            Ok(())
        })
        .map_err(|error| anyhow::anyhow!(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::evolution::{ChangeEntryBuilder, ChangeFilter, ChangeType, EntityType};
    use echo_agent::sqlite::DatabaseKind;
    use serde_json::json;

    fn memory_database() -> SqliteDatabase {
        SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "test-generation",
            Some("workspace-test"),
        )
        .expect("open in-memory workspace database")
    }

    fn file_database(root: &std::path::Path) -> SqliteDatabase {
        SqliteDatabase::open_workspace(
            root.join("workspace.db"),
            "test-generation",
            "workspace-test",
        )
        .expect("open workspace database")
    }

    fn store(database: SqliteDatabase) -> EvolutionStore {
        EvolutionStore::new(database, "workspace-test").expect("bind evolution store")
    }

    fn candidate(revision: u64) -> EvidenceCandidate {
        use super::super::evidence::{
            EvidenceAction, EvidenceKind, EvidenceRef, EvidenceScope, EvidenceSource,
        };
        EvidenceCandidate {
            schema_version: 4,
            candidate_id: "candidate-1".to_string(),
            fingerprint: "fingerprint".to_string(),
            kind: EvidenceKind::ProjectFact,
            scope: EvidenceScope::Workspace("/workspace".to_string()),
            content: "workspace uses Rust".to_string(),
            evidence: vec![EvidenceRef {
                source: EvidenceSource::BackgroundReviewer,
                source_run_id: Some("run-1".to_string()),
                source_role: None,
                source_turn: None,
                source_memory_key: None,
                quote: "Cargo.toml declares Rust crates".to_string(),
            }],
            memory_source: None,
            topic: None,
            action: EvidenceAction::SaveMemory,
            confidence: 0.9,
            status: EvidenceCandidateStatus::Pending,
            target: None,
            revision,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn write_candidate(store: &EvolutionStore, candidate: EvidenceCandidate) {
        store
            .update_evidence(|_, _| {
                Ok((
                    (),
                    Some(EvidenceMutation::Candidate(Box::new(candidate.clone()))),
                ))
            })
            .expect("write evidence candidate");
    }

    #[test]
    fn evidence_current_state_survives_reopen_without_replay() {
        let root =
            std::env::temp_dir().join(format!("echo-evolution-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp dir");
        {
            let store = store(file_database(&root));
            let mut candidate = candidate(1);
            write_candidate(&store, candidate.clone());
            candidate.status = EvidenceCandidateStatus::Applied;
            candidate.revision = 2;
            candidate.updated_at = Utc::now();
            write_candidate(&store, candidate);
        }
        let reopened = store(file_database(&root));
        let row = reopened
            .read_evidence_candidate("candidate-1")
            .expect("read candidate")
            .expect("candidate row");
        assert_eq!(row.candidate.status, EvidenceCandidateStatus::Applied);
        assert_eq!(row.candidate.revision, 2);
        assert_eq!(row.candidate.content, "workspace uses Rust");
        assert!(
            reopened
                .read_evidence_candidate("absent")
                .expect("missing read")
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recorded_interaction_is_appended_to_the_candidate_row() {
        use super::super::evidence::{EvidenceInteractionAction, EvidenceInteractionFailureKind};

        let store = store(memory_database());
        write_candidate(&store, candidate(1));
        store
            .update_evidence(|_, _| {
                Ok((
                    (),
                    Some(EvidenceMutation::Interaction(EvidenceInteractionEvent {
                        schema_version: 4,
                        record_type: "interaction".to_string(),
                        event_id: "event-1".to_string(),
                        candidate_id: "candidate-1".to_string(),
                        action: EvidenceInteractionAction::AcceptFailed(
                            EvidenceInteractionFailureKind::StaleProposal,
                        ),
                        timestamp: Utc::now(),
                    })),
                ))
            })
            .expect("append interaction");
        let row = store
            .read_evidence_candidate("candidate-1")
            .expect("read candidate")
            .expect("candidate row");
        assert_eq!(row.interactions.len(), 1);
        assert_eq!(
            row.interactions
                .first()
                .map(|event| event.event_id.as_str()),
            Some("event-1")
        );
    }

    #[test]
    fn memory_merge_candidate_payload_round_trips_through_the_row() {
        use super::super::evidence::{EvidenceAction, EvidenceKind};
        use echo_agent::evolution::{MemoryConflictMember, MemoryConflictProposal};
        use echo_agent::memory::{MemoryStatus, MemoryType};

        let store = store(memory_database());
        let proposal = MemoryConflictProposal {
            topic: "build".to_string(),
            memory_type: MemoryType::ProjectFact,
            recommended_primary_key: "cargo".to_string(),
            members: vec![
                MemoryConflictMember {
                    key: "cargo".to_string(),
                    content: "Build uses cargo".to_string(),
                    confidence: 0.9,
                    status: MemoryStatus::Draft,
                    recall_count: 0,
                    updated_at: 1,
                },
                MemoryConflictMember {
                    key: "make".to_string(),
                    content: "Build uses make".to_string(),
                    confidence: 0.5,
                    status: MemoryStatus::Draft,
                    recall_count: 0,
                    updated_at: 1,
                },
            ],
        };
        let mut merge_candidate = candidate(1);
        merge_candidate.kind = EvidenceKind::MemoryConflict;
        merge_candidate.action = EvidenceAction::MergeMemories { proposal };
        let stored = StoredEvidenceCandidate {
            candidate: merge_candidate.clone(),
            interactions: Vec::new(),
        };
        let encoded = serde_json::to_vec(&stored).expect("serialize stored merge candidate");
        let decoded = serde_json::from_slice::<StoredEvidenceCandidate>(&encoded);
        assert!(
            decoded.is_ok(),
            "stored merge payload must decode into its own type; payload={} error={:?}",
            String::from_utf8_lossy(&encoded),
            decoded.err()
        );
        write_candidate(&store, merge_candidate.clone());

        let row = store
            .read_evidence_candidate("candidate-1")
            .expect("read merge candidate")
            .expect("merge candidate row");
        assert_eq!(row.candidate.action, merge_candidate.action);
        assert_eq!(row.candidate.confidence, merge_candidate.confidence);
    }

    #[test]
    fn stale_evidence_revision_is_rejected() {
        let store = store(memory_database());
        let mut candidate = candidate(2);
        write_candidate(&store, candidate.clone());
        candidate.revision = 1;
        assert!(
            store
                .update_evidence(|_, _| {
                    Ok((
                        (),
                        Some(EvidenceMutation::Candidate(Box::new(candidate.clone()))),
                    ))
                })
                .is_err(),
            "an older revision must not roll the row back"
        );
    }

    #[test]
    fn review_operation_prepared_state_is_directly_recovered() {
        let root =
            std::env::temp_dir().join(format!("echo-evolution-review-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create temp dir");
        {
            let store = store(file_database(&root));
            store
                .write_review_operation(
                    "operation-a",
                    REVIEW_STATUS_PREPARED,
                    1,
                    Utc::now(),
                    &json!({"identity": {"run_id": "review-1"}, "outcome": null}),
                )
                .expect("write prepared review");
            store
                .write_review_operation(
                    "operation-b",
                    REVIEW_STATUS_SETTLED,
                    3,
                    Utc::now(),
                    &json!({"identity": {"run_id": "review-2"}, "outcome": {"ok": true}}),
                )
                .expect("write settled review");
        }
        let reopened = store(file_database(&root));
        let prepared = reopened
            .read_review_operations::<serde_json::Value>(Some(REVIEW_STATUS_PREPARED))
            .expect("read prepared reviews");
        assert_eq!(prepared.len(), 1);
        assert_eq!(
            prepared.first().map(|row| row.id.as_str()),
            Some("operation-a")
        );
        assert_eq!(
            prepared.first().map(|row| row.status.as_str()),
            Some("prepared")
        );
        assert_eq!(prepared.first().map(|row| row.revision), Some(1));
        let all = reopened
            .read_review_operations::<serde_json::Value>(None)
            .expect("read all reviews");
        assert_eq!(all.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn change_entries_and_mutation_operations_share_the_same_database() {
        let store = store(memory_database());
        store
            .operations()
            .prepare(
                "operation-1",
                "skill",
                "skills/a/SKILL.md",
                [3u8; 32],
                &json!({"files": [{"path": "skills/a/SKILL.md", "before": "a", "after": "b"}]}),
            )
            .expect("prepare mutation operation");
        let change =
            ChangeEntryBuilder::new(EntityType::Skill, "skills/a/SKILL.md", ChangeType::Update)
                .reason("skill file mutation")
                .trigger("review")
                .build_with("chg-skill-1", Utc::now());
        store
            .change_log()
            .record(change.clone())
            .expect("record change entry");
        assert_eq!(store.change_log().len(), 1);
        assert_eq!(
            store
                .change_log()
                .query(&ChangeFilter::new().with_key_prefix("skills/"))
                .expect("query change entries"),
            vec![change]
        );
        let pending = store
            .operations()
            .pending(Some("skill"))
            .expect("read pending mutation operations");
        assert_eq!(pending.len(), 1);
        store
            .operations()
            .complete("operation-1")
            .expect("complete mutation operation");
        assert!(
            store
                .operations()
                .pending(None)
                .expect("read pending after completion")
                .is_empty()
        );
    }

    #[test]
    fn ensure_schema_is_idempotent_and_keeps_only_prefixed_tables() {
        let store = store(memory_database());
        ensure_evolution_schema(store.database()).expect("ensure schema twice");
        let tables = store
            .database()
            .read_blocking(None, |connection| {
                let mut statement = connection
                    .prepare("SELECT name FROM sqlite_schema WHERE type='table'")
                    .map_err(|error| evolution_error(format!("prepare table list: {error}")))?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(|error| evolution_error(format!("query table list: {error}")))?;
                let mut names = Vec::new();
                for row in rows {
                    names.push(
                        row.map_err(|error| evolution_error(format!("read table name: {error}")))?,
                    );
                }
                Ok(names)
            })
            .expect("list tables");
        for expected in [
            "echo_product_review_candidate",
            "echo_product_review_operation",
            "echo_agent_mutation_operation",
            "echo_agent_change_entry",
        ] {
            assert!(tables.iter().any(|name| name == expected), "{expected}");
        }
        assert!(
            tables.iter().all(|name| name.starts_with("echo_agent_")
                || name.starts_with("echo_product_")
                || name.starts_with("sqlite_")),
            "only echo_agent_ prefixed tables may exist"
        );
    }

    #[test]
    fn evidence_status_strings_round_trip() {
        for status in [
            EvidenceCandidateStatus::Pending,
            EvidenceCandidateStatus::Applied,
            EvidenceCandidateStatus::Rejected,
        ] {
            assert_eq!(
                evidence_status_from_str(evidence_status_str(status)).expect("round trip"),
                status
            );
        }
        assert!(evidence_status_from_str("unknown").is_err());
    }
}
