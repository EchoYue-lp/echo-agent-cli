//! [`TaskRuntimeShadow`] adapter over the SQLite current-state authority.
//!
//! This is the production bridge between the existing `TaskRuntimeStore`
//! surface and the business tables: every run-scoped write becomes one
//! [`TaskRuntimeCommand`] folded through the original domain reducer and
//! committed with the original operation receipt in a single SQLite
//! transaction, and every read answers from the current rows.
//!
//! # Identity rules
//!
//! - One `SqliteRunAuthority` per run is opened lazily and cached in-process,
//!   so a read does not re-open the run and replay nothing. Reads compare the
//!   cheap durable row version first and reopen only when another store moved
//!   the run on (or deleted it).
//! - An operation id is `"<kind>#<digest prefix>"`: the request digest of the
//!   exact events. A retry of the same logical command therefore reproduces the
//!   same id *and* digest, so the store returns the receipt that was actually
//!   committed instead of appending the batch twice. A different command gets a
//!   different id, and the revision CAS still rejects it when its author read a
//!   stale head. Nothing generates a fresh id per call.
//! - `settle_event_state`/`ensure_projections_current` reconcile
//!   the in-memory fold with the rows. They never rebuild from event history
//!   because there is none to replay: the rows are the authority.
//! - A process-canonical OS lease fences producers for the physical database
//!   and business scope. Its epoch is stable across handles in this process.
//!   Only an admitted new producer may classify an earlier epoch as interrupted.
//!
//! # Deliberate semantic changes (reported to the integration owner)
//!
//! - `root()` is a read-only diagnostic path under the database's state
//!   directory, not an authority. A workspace generation opens its own SQLite
//!   database; this adapter has no file-root authority to rebind.
//! - `read_events_after*` serves the design's *bounded change history*: every
//!   committed event is one `record_kind = 'event'` row keyed by its journal
//!   position, so the UI event stream, tracing and subscription catch-up page a
//!   real range. The family is history, never authority: recovery, scheduling
//!   and every current-state read stay on the current rows, and no reader folds
//!   this family back into a Run.
//! - `raw_input_history_snapshot` is *not* degraded: the original raw-input
//!   events are stored as per-record rows keyed by their journal position, so a
//!   qualified prefix (including an older cut) is rebuilt from rows with no
//!   replay and identical bytes to the retired segment format.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use echo_agent::sqlite::SqliteDatabase;
use echo_agent::state::journal::{
    ApplyBatchReceipt, ApplyReceipt, CheckpointApplyStatus, JournalBatchCommitStatus,
    JournalDurabilityStatus,
};

use super::super::file_shadow::ShadowError;
use super::super::history_projection::{
    HistoryProjectionApplyStatus, RawInputHistorySnapshot, parse_stored_raw_input_record,
    stored_raw_input_snapshot,
};
use super::super::run_authority::{RunBatchAppendReceipt, RuntimeJournalEvent};
use super::super::store::TaskRuntimeShadow;
use super::super::types::{
    Artifact, RunInputRole, RunStateSnapshot, RuntimeEventKind, RuntimeTaskEvent,
};
#[cfg(test)]
use super::super::types::{GoalRequirement, RequirementEvidence};
use super::authority::{SqliteRunAuthority, TaskRuntimeCommand};
use super::store as rows;

/// Lower-case hex of the first eight digest bytes, for a bounded operation id.
fn hex_prefix(digest: &[u8; 32]) -> String {
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Keep one derived identity safe for a file name.
fn sanitized_identity(value: &str) -> String {
    let bounded: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '-'
            }
        })
        .take(120)
        .collect();
    if bounded.is_empty() {
        "run".to_string()
    } else {
        bounded
    }
}

/// SQLite-backed [`TaskRuntimeShadow`]: the run authority lives in the business
/// rows of one shared database instead of a per-run file journal.
pub(crate) struct SqliteTaskShadow {
    database: SqliteDatabase,
    scope_id: String,
    /// Read-only diagnostic root shaped like the retired `tasks/` layout.
    root: PathBuf,
    runtime_authority: crate::state::business_authority::BusinessRuntimeAuthority,
    #[allow(clippy::type_complexity)]
    event_hook: Arc<OnceLock<Arc<dyn Fn(&RuntimeTaskEvent) + Send + Sync>>>,
    authorities: Mutex<HashMap<String, Arc<SqliteRunAuthority>>>,
}

impl SqliteTaskShadow {
    /// Open the adapter for one workspace database and business scope.
    pub(crate) fn open(
        database: SqliteDatabase,
        scope_id: impl Into<String>,
    ) -> Result<Self, ShadowError> {
        database
            .read_blocking(None, |connection| {
                super::validate_task_runtime_schema(connection)
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
            })
            .map_err(|error| ShadowError::Decode(error.to_string()))?;
        let scope_id = scope_id.into();
        if scope_id.trim().is_empty() {
            return Err(ShadowError::Io(
                "TaskRuntime SQLite authority requires a workspace scope".to_string(),
            ));
        }
        let runtime_authority =
            crate::state::business_authority::BusinessRuntimeAuthority::acquire(
                &database, &scope_id,
            )
            .map_err(|error| ShadowError::Io(error.to_string()))?;
        Ok(Self {
            root: diagnostic_root(&database),
            database,
            scope_id,
            runtime_authority,
            event_hook: Arc::new(OnceLock::new()),
            authorities: Mutex::new(HashMap::new()),
        })
    }

    /// Derived journal identity of one run.
    ///
    /// The retired file journal persisted a per-run identity in its header; the
    /// rows carry no such header, so the identity is derived from the durable
    /// database + run identity. It is stable across restarts and unique per run,
    /// which is what the raw-input reference and its artifact path need.
    fn journal_identity(&self, run_id: &str) -> String {
        format!(
            "sqlite-{}-{}",
            sanitized_identity(self.database.database_id()),
            sanitized_identity(run_id)
        )
    }

    fn authority(&self, run_id: &str) -> Result<Arc<SqliteRunAuthority>, ShadowError> {
        if run_id.trim().is_empty() {
            return Err(ShadowError::Io(
                "TaskRuntime authority requires a run id".to_string(),
            ));
        }
        let mut authorities = self
            .authorities
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = authorities.get(run_id) {
            return Ok(Arc::clone(existing));
        }
        let authority =
            SqliteRunAuthority::open(self.database.clone(), self.scope_id.clone(), run_id)?;
        authorities.insert(run_id.to_string(), Arc::clone(&authority));
        Ok(authority)
    }

    /// Re-read the run when another store advanced or deleted it.
    fn current_authority(&self, run_id: &str) -> Result<Arc<SqliteRunAuthority>, ShadowError> {
        let authority = self.authority(run_id)?;
        let observed = rows::row_version(&self.database, run_id, &self.scope_id)?;
        let current = match observed {
            Some(version) => {
                version.revision == authority.revision()
                    && version.head_sequence == authority.head_sequence()
                    && version.deleted == authority.is_deleted()
            }
            None => authority.revision() == 0 && authority.head_sequence() == 0,
        };
        if current {
            return Ok(authority);
        }
        self.invalidate(run_id, &authority);
        self.authority(run_id)
    }

    fn invalidate(&self, run_id: &str, authority: &Arc<SqliteRunAuthority>) {
        let mut authorities = self
            .authorities
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if authorities
            .get(run_id)
            .is_some_and(|cached| Arc::ptr_eq(cached, authority))
        {
            authorities.remove(run_id);
        }
    }

    fn cached_state(
        &self,
        run_id: &str,
    ) -> Result<super::state::TaskRuntimeCurrentState, ShadowError> {
        Ok(self.current_authority(run_id)?.current_state())
    }

    /// Read-side view of a run: a deleted run reads as absent, matching the
    /// retired file authority where the run directory no longer exists.
    fn readable_state(
        &self,
        run_id: &str,
    ) -> Result<Option<super::state::TaskRuntimeCurrentState>, ShadowError> {
        let state = self.cached_state(run_id)?;
        if state.deletion.is_some() {
            return Ok(None);
        }
        Ok(Some(state))
    }

    fn require_state(
        &self,
        run_id: &str,
    ) -> Result<super::state::TaskRuntimeCurrentState, ShadowError> {
        let state = self.cached_state(run_id)?;
        if state.deletion.is_some() {
            return Err(ShadowError::AuthorityClosed(format!(
                "TaskRuntime run {run_id} was deleted"
            )));
        }
        if state.run().is_none() {
            return Err(ShadowError::Io(format!(
                "TaskRuntime run not found: {run_id}"
            )));
        }
        Ok(state)
    }

    /// Stable operation identity of one command.
    ///
    /// The identity is content addressed: the same logical command (same kind
    /// and byte-identical events) always reproduces the same id *and* digest, so
    /// a retry returns the receipt that was actually committed instead of
    /// appending the batch twice. A different command gets a different id, and
    /// the revision CAS still refuses it when its author read a stale head.
    fn command(
        &self,
        operation_kind: &str,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<TaskRuntimeCommand, ShadowError> {
        let mut command = TaskRuntimeCommand::new(String::new(), operation_kind, events)?;
        command.operation_id = format!(
            "{operation_kind}#{}",
            hex_prefix(&command.request_digest.as_bytes())
        );
        Ok(command)
    }

    fn dispatch(&self, events: &[Arc<RuntimeTaskEvent>]) {
        let Some(hook) = self.event_hook.get() else {
            return;
        };
        for event in events {
            hook(event);
        }
    }

    fn validate_receipt(
        &self,
        authority: &SqliteRunAuthority,
        operation_id: &str,
        receipt: &super::authority::TaskRuntimeCommitReceipt,
    ) -> Result<(), ShadowError> {
        if receipt.operation_id != operation_id
            || receipt.resulting_revision == 0
            || receipt.resulting_revision > authority.revision()
            || (!receipt.replayed && receipt.resulting_revision != authority.revision())
        {
            return Err(ShadowError::Decode(
                "TaskRuntime commit receipt does not match its original operation/revision"
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn batch_receipt(
        &self,
        operation_id: &str,
        events: usize,
        receipt: &super::authority::TaskRuntimeCommitReceipt,
    ) -> RunBatchAppendReceipt {
        let record_count = u64::try_from(events).unwrap_or(u64::MAX);
        let last_sequence = receipt.head_sequence;
        let first_sequence = receipt
            .applied_sequences
            .first()
            .copied()
            .or_else(|| last_sequence.checked_sub(record_count.saturating_sub(1)))
            .unwrap_or(last_sequence);
        RunBatchAppendReceipt {
            apply: ApplyBatchReceipt {
                batch_id: operation_id.to_string(),
                first_sequence,
                last_sequence,
                record_count,
                journal: JournalDurabilityStatus::Confirmed,
                commit: if receipt.replayed {
                    JournalBatchCommitStatus::AlreadyCommitted
                } else {
                    JournalBatchCommitStatus::Committed
                },
                checkpoint: CheckpointApplyStatus::NotDue,
            },
        }
    }
}

/// Diagnostic root for one database.
///
/// The retired layout was `<state_dir>/tasks/<run_id>/…`. The SQLite authority
/// keeps no run directory, but derived views (spilled objective text, raw-input
/// artifacts) still need a bounded, discoverable location under the same state
/// root, so the same shape is derived from the database file.
fn diagnostic_root(database: &SqliteDatabase) -> PathBuf {
    let state_dir = database
        .path()
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!(
                "echo-agent-task-runtime-sqlite-{}",
                sanitized_identity(database.database_id())
            ))
        });
    state_dir.join("tasks")
}

impl TaskRuntimeShadow for SqliteTaskShadow {
    fn root(&self) -> PathBuf {
        self.root.clone()
    }

    fn sqlite_database_id(&self) -> Option<&str> {
        Some(self.database.database_id())
    }

    fn sqlite_database(&self) -> Option<SqliteDatabase> {
        Some(self.database.clone())
    }

    fn owner_process_epoch(&self) -> Result<&'static str, ShadowError> {
        Ok(self.runtime_authority.process_epoch())
    }

    fn frozen_weixin_admission(
        &self,
        run_id: &str,
    ) -> Result<Option<super::super::weixin_delivery::FrozenWeixinAdmission>, ShadowError> {
        rows::read_weixin_admission(&self.database, run_id, &self.scope_id)
    }

    #[cfg(any(feature = "channels", test))]
    fn unsettled_weixin_notification_runs(
        &self,
    ) -> Result<Option<Vec<super::super::types::TaskRun>>, ShadowError> {
        rows::unsettled_weixin_notification_runs(&self.database, &self.scope_id).map(Some)
    }

    #[cfg(test)]
    fn try_attach_event_hook(&self, hook: Arc<dyn Fn(&RuntimeTaskEvent) + Send + Sync>) -> bool {
        self.event_hook.set(hook).is_ok()
    }

    fn current_progress(&self, run_id: &str) -> Result<Option<(String, bool)>, ShadowError> {
        Ok(Some(self.require_state(run_id)?.fold.current_progress()))
    }

    fn current_native_fact(
        &self,
        run_id: &str,
        event_id: &str,
    ) -> Result<Option<RuntimeTaskEvent>, ShadowError> {
        rows::read_terminal_record(
            &self.database,
            &self.scope_id,
            run_id,
            super::state::TaskRecordKind::NativeFact,
            event_id,
        )
    }

    fn current_native_final(
        &self,
        run_id: &str,
        turn_id: &str,
        message_id: Option<&str>,
        answer: &str,
    ) -> Result<Option<RuntimeTaskEvent>, ShadowError> {
        rows::read_native_final(
            &self.database,
            &self.scope_id,
            run_id,
            turn_id,
            message_id,
            answer,
        )
    }

    fn current_direct_result(
        &self,
        run_id: &str,
        turn_id: &str,
    ) -> Result<Option<RuntimeTaskEvent>, ShadowError> {
        rows::read_terminal_record(
            &self.database,
            &self.scope_id,
            run_id,
            super::state::TaskRecordKind::DirectResult,
            turn_id,
        )
    }

    #[cfg(test)]
    fn publish_initial_event_batch(
        &self,
        run_id: &str,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<(), ShadowError> {
        if events.is_empty()
            || events.first().map(RuntimeJournalEvent::event_type)
                != Some(RuntimeEventKind::RunCreated)
        {
            return Err(ShadowError::Encode(
                "initial run publication requires its original RunCreated".to_string(),
            ));
        }
        if events.iter().any(|event| event.run_id() != run_id) {
            return Err(ShadowError::Encode(
                "initial task publication contains an event for another run".to_string(),
            ));
        }
        if rows::run_exists(&self.database, run_id)? {
            return Err(ShadowError::Io(format!(
                "task run already exists: {run_id}"
            )));
        }
        let authority = self.authority(run_id)?;
        let command = self.command("publish_initial", events)?;
        let operation_id = command.operation_id.clone();
        let receipt = authority.apply(command)?;
        self.validate_receipt(&authority, &operation_id, &receipt)?;
        self.dispatch(&receipt.applied_events);
        Ok(())
    }

    fn append_event_batch(
        &self,
        run_id: &str,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<RunBatchAppendReceipt, ShadowError> {
        if events.is_empty() {
            return Err(ShadowError::Encode(
                "TaskRuntime batch must contain at least one event".to_string(),
            ));
        }
        if events.iter().any(|event| event.run_id() != run_id) {
            return Err(ShadowError::Encode(
                "TaskRuntime batch contains an event for another run".to_string(),
            ));
        }
        let count = events.len();
        let authority = self.authority(run_id)?;
        let command = self.command("append_events", events)?;
        let operation_id = command.operation_id.clone();
        let receipt = authority.apply(command)?;
        self.validate_receipt(&authority, &operation_id, &receipt)?;
        self.dispatch(&receipt.applied_events);
        Ok(self.batch_receipt(&operation_id, count, &receipt))
    }

    fn append_event_line_with_receipt(
        &self,
        run_id: &str,
        step_id: Option<&str>,
        event_type: RuntimeEventKind,
        payload: serde_json::Value,
    ) -> Result<
        (
            Arc<RuntimeTaskEvent>,
            ApplyReceipt,
            HistoryProjectionApplyStatus,
        ),
        ShadowError,
    > {
        let event = RuntimeJournalEvent::for_append(run_id, step_id, event_type, payload);
        let authority = self.authority(run_id)?;
        let command = self.command("append_event", vec![event.clone()])?;
        let operation_id = command.operation_id.clone();
        let receipt = authority.apply(command)?;
        self.validate_receipt(&authority, &operation_id, &receipt)?;
        self.dispatch(&receipt.applied_events);
        let sequence = receipt
            .applied_sequences
            .first()
            .copied()
            .unwrap_or(receipt.head_sequence);
        let committed = match receipt.applied_events.first() {
            Some(event) => Arc::clone(event),
            // A replay wrote nothing, so report the original event projected at
            // its committed sequence instead of a fresh timestamp/identity.
            None => Arc::new(event.project(sequence).map_err(|overflow| {
                ShadowError::SequenceCapacityExceeded {
                    next_sequence: overflow,
                }
            })?),
        };
        Ok((
            committed,
            ApplyReceipt {
                batch_id: operation_id,
                sequence,
                journal: JournalDurabilityStatus::Confirmed,
                commit: if receipt.replayed {
                    JournalBatchCommitStatus::AlreadyCommitted
                } else {
                    JournalBatchCommitStatus::Committed
                },
                checkpoint: CheckpointApplyStatus::NotDue,
            },
            HistoryProjectionApplyStatus::Current,
        ))
    }

    fn settle_event_state(
        &self,
        run_id: &str,
    ) -> Result<(JournalDurabilityStatus, HistoryProjectionApplyStatus), ShadowError> {
        // One SQLite transaction already committed the rows and the receipt, so
        // settlement is the in-table reconcile of this run's current rows.
        self.require_state(run_id)?;
        Ok((
            JournalDurabilityStatus::Confirmed,
            HistoryProjectionApplyStatus::Current,
        ))
    }

    fn ensure_projections_current(&self, run_id: &str) -> Result<(), ShadowError> {
        // There are no derived files to refresh; reopening the rows when another
        // store moved the run on is the whole reconcile.
        self.cached_state(run_id)?;
        Ok(())
    }

    fn read_run_state(&self, run_id: &str) -> Result<Option<RunStateSnapshot>, ShadowError> {
        let Some(state) = self.readable_state(run_id)? else {
            return Ok(None);
        };
        if state.run().is_none() {
            return Ok(None);
        }
        state.run_state().map(Some).map_err(ShadowError::Rebuild)
    }

    fn read_artifacts_projection(&self, run_id: &str) -> Result<Vec<Artifact>, ShadowError> {
        if self.readable_state(run_id)?.is_none() {
            return Ok(Vec::new());
        }
        rows::load_artifacts(&self.database, run_id)
    }

    #[cfg(test)]
    fn read_goal_requirements(&self, run_id: &str) -> Result<Vec<GoalRequirement>, ShadowError> {
        self.require_state(run_id)?;
        rows::load_goal_requirements(&self.database, &self.scope_id, run_id)
    }

    #[cfg(test)]
    fn read_goal_evidence(&self, run_id: &str) -> Result<Vec<RequirementEvidence>, ShadowError> {
        self.require_state(run_id)?;
        rows::load_goal_evidence(&self.database, &self.scope_id, run_id)
    }

    fn list_run_ids(&self) -> Result<Vec<String>, ShadowError> {
        rows::list_run_ids(&self.database, &self.scope_id)
    }

    fn list_task_query_run_ids(&self) -> Result<Vec<String>, ShadowError> {
        // A damaged run stays a candidate here; its load error surfaces as a
        // scan issue instead of silently shrinking the task inventory.
        rows::list_run_ids(&self.database, &self.scope_id)
    }

    fn read_events_after(
        &self,
        run_id: &str,
        after_sequence: u64,
    ) -> Result<Vec<RuntimeTaskEvent>, ShadowError> {
        // A deleted run reads as absent, exactly like the retired run directory
        // that no longer existed; history rows stay for evidence but leave the
        // live stream.
        if self.readable_state(run_id)?.is_none() {
            return Ok(Vec::new());
        }
        rows::load_events_after(&self.database, run_id, after_sequence, None)
    }

    fn read_events_after_bounded(
        &self,
        run_id: &str,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<RuntimeTaskEvent>, ShadowError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if self.readable_state(run_id)?.is_none() {
            return Ok(Vec::new());
        }
        rows::load_events_after(&self.database, run_id, after_sequence, Some(limit))
    }

    fn query_run_headers(
        &self,
        query: &super::super::file_store::RunHeaderQuery<'_>,
    ) -> Result<Option<Vec<super::super::types::TaskRun>>, ShadowError> {
        rows::query_run_headers(&self.database, &self.scope_id, query).map(Some)
    }

    fn raw_input_history_snapshot(
        &self,
        run_id: &str,
        requested_cut: Option<u64>,
    ) -> Result<RawInputHistorySnapshot, ShadowError> {
        let state = self.require_state(run_id)?;
        let run = state
            .run()
            .ok_or_else(|| ShadowError::Io(format!("raw input Run not found: {run_id}")))?;
        let through_sequence = requested_cut.unwrap_or(state.head_sequence);
        if through_sequence > state.head_sequence {
            return Err(ShadowError::Io(
                "raw input history is not qualified through this original journal cut".to_string(),
            ));
        }
        let journal_identity = self.journal_identity(run_id);
        let records = rows::load_raw_input_records(&self.database, run_id, through_sequence)?;
        let mut lines = Vec::with_capacity(records.len());
        let mut inline_initial_text = None;
        let mut last_source_sequence = 0_u64;
        for value in &records {
            let (sequence, line, event) =
                parse_stored_raw_input_record(value, run_id).map_err(ShadowError::Decode)?;
            if let Some(input) = stored_raw_input_snapshot(&event) {
                if input.identity.address.workspace_id != run.workspace_id
                    || input.identity.address.conversation_id != run.conversation_id
                {
                    return Err(ShadowError::Decode(
                        "raw input address does not belong to the original Run".to_string(),
                    ));
                }
                let is_initial = event
                    .payload
                    .get("role")
                    .cloned()
                    .and_then(|role| serde_json::from_value::<RunInputRole>(role).ok())
                    == Some(RunInputRole::InitialGoal);
                if is_initial
                    && input.payload.text.chars().count() <= crate::prepared_turn::PREVIEW_CHARS
                {
                    inline_initial_text = Some(input.payload.text.clone());
                }
            }
            last_source_sequence = sequence;
            lines.push(line);
        }
        let source_records = u64::try_from(lines.len())
            .map_err(|_| ShadowError::Encode("raw input source count overflow".to_string()))?;
        let mut text = serde_json::to_string(&serde_json::json!({
            "kind": "original_input_history",
            "run_id": run_id,
            "workspace_id": run.workspace_id,
            "conversation_id": run.conversation_id,
            "journal_identity": journal_identity,
            "last_source_sequence": last_source_sequence,
            "source_records": source_records,
        }))
        .map_err(|error| ShadowError::Encode(format!("raw input header: {error}")))?;
        text.push('\n');
        for line in &lines {
            text.push_str(line);
            text.push('\n');
        }
        Ok(RawInputHistorySnapshot {
            run_id: run_id.to_string(),
            journal_identity,
            observed_through_sequence: through_sequence,
            last_source_sequence,
            source_records,
            inline_initial_text,
            text,
        })
    }

    fn remove_runs(&self, run_ids: &[String]) -> Result<(), ShadowError> {
        let mut run_ids = run_ids.to_vec();
        run_ids.sort();
        run_ids.dedup();
        if run_ids.is_empty() {
            return Ok(());
        }
        for run_id in &run_ids {
            let mut components = std::path::Path::new(run_id).components();
            let valid = matches!(components.next(), Some(std::path::Component::Normal(_)))
                && components.next().is_none();
            if run_id.trim().is_empty() || !valid {
                return Err(ShadowError::Io(format!(
                    "refusing to remove invalid task run id: {run_id}"
                )));
            }
        }
        for run_id in &run_ids {
            if !rows::run_exists(&self.database, run_id)? {
                // The file authority treated a missing run directory as done.
                continue;
            }
            let authority = self.authority(run_id)?;
            if authority.is_deleted() {
                continue;
            }
            let operation_id = format!("delete_run@r{}", authority.revision());
            authority.delete(operation_id, chrono::Utc::now())?;
            self.invalidate(run_id, &authority);
        }
        Ok(())
    }

    fn write_objective_artifact(
        &self,
        run_id: &str,
        goal_revision: u64,
        goal_sha256: &str,
        goal: &str,
    ) -> Result<PathBuf, ShadowError> {
        let directory = self.root.join(sanitized_identity(run_id));
        std::fs::create_dir_all(&directory)
            .map_err(|error| ShadowError::Io(format!("objective artifact dir: {error}")))?;
        let path = directory.join(format!("objective-r{goal_revision}-{goal_sha256}.md"));
        echo_agent::utils::fs::atomic_write(&path, goal.as_bytes())
            .map_err(|error| ShadowError::Io(format!("objective artifact write: {error}")))?;
        Ok(path)
    }

    fn objective_artifact_path(
        &self,
        run_id: &str,
        goal_revision: u64,
        goal_sha256: &str,
    ) -> Option<PathBuf> {
        let path = self
            .root
            .join(sanitized_identity(run_id))
            .join(format!("objective-r{goal_revision}-{goal_sha256}.md"));
        let content = std::fs::read_to_string(&path).ok()?;
        (super::super::types::task_goal_sha256(&content) == goal_sha256).then_some(path)
    }
}
