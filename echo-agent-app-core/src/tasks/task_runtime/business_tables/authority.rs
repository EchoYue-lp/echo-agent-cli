//! SQLite-backed current-state authority for one TaskRun.
//!
//! This is the production injection point that replaces the per-run
//! `FileEventJournal` + `FileCheckpointStore` authority: opening reads the
//! business rows, appending folds events through the original domain reducer and
//! commits the resulting current state in one transaction with the original
//! operation receipt.

use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use echo_agent::sqlite::SqliteDatabase;

use super::super::file_shadow::ShadowError;
use super::super::run_authority::RuntimeJournalEvent;
#[cfg(test)]
use super::super::types::RunStateSnapshot;
use super::super::types::{RuntimeEventKind, RuntimeTaskEvent};
use super::state::TaskRuntimeCurrentState;
use super::store::{self as rows, TaskRuntimeCommitRequest, TaskRuntimePendingRecord};

/// Canonical digest of one operation's request value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunOperationDigest([u8; 32]);

impl RunOperationDigest {
    /// Digest the exact event batch that the operation will commit.
    ///
    /// The digest is taken over the repository's canonical JSON encoding of the
    /// ordered events, so a retry of the same logical command reproduces it and
    /// a different command for the same operation id cannot.
    pub(crate) fn of_events(
        operation_kind: &str,
        events: &[RuntimeJournalEvent],
    ) -> Result<Self, ShadowError> {
        let canonical = echo_agent::utils::canonical_json::canonical_json_bytes(
            &serde_json::json!({ "operation_kind": operation_kind, "events": events }),
        )
        .map_err(|error| ShadowError::Encode(format!("TaskRuntime request digest: {error}")))?;
        Ok(Self(Sha256::digest(&canonical).into()))
    }

    pub(crate) const fn as_bytes(self) -> [u8; 32] {
        self.0
    }
}

/// One command against a run's current state.
pub(crate) struct TaskRuntimeCommand {
    pub(crate) operation_id: String,
    pub(crate) operation_kind: String,
    pub(crate) request_digest: RunOperationDigest,
    pub(crate) events: Vec<RuntimeJournalEvent>,
}

impl TaskRuntimeCommand {
    /// Build a command whose digest covers exactly the events it carries.
    pub(crate) fn new(
        operation_id: impl Into<String>,
        operation_kind: impl Into<String>,
        events: Vec<RuntimeJournalEvent>,
    ) -> Result<Self, ShadowError> {
        let operation_kind = operation_kind.into();
        let request_digest = RunOperationDigest::of_events(&operation_kind, &events)?;
        Ok(Self {
            operation_id: operation_id.into(),
            operation_kind,
            request_digest,
            events,
        })
    }
}

/// Receipt of a committed TaskRuntime command.
///
/// Not `PartialEq`: it carries the projected events that only exist for this
/// call, and a retry is recognised by [`Self::replayed`], not by value equality.
#[derive(Debug, Clone)]
pub(crate) struct TaskRuntimeCommitReceipt {
    pub(crate) operation_id: String,
    pub(crate) resulting_revision: u64,
    #[cfg(test)]
    pub(crate) result_content_id: String,
    /// Journal head after the command (also returned for a replay).
    pub(crate) head_sequence: u64,
    /// Sequences this operation committed, in order (also returned on replay).
    pub(crate) applied_sequences: Vec<u64>,
    /// True when the same operation id + digest was already committed and its
    /// original receipt was returned without re-applying anything.
    pub(crate) replayed: bool,
    /// The events this *call* folded, projected with their committed sequence.
    /// Empty for a replay, where nothing new was appended and no hook may fire.
    pub(crate) applied_events: Vec<Arc<RuntimeTaskEvent>>,
}

impl From<rows::TaskRuntimeStoredReceipt> for TaskRuntimeCommitReceipt {
    fn from(receipt: rows::TaskRuntimeStoredReceipt) -> Self {
        Self {
            operation_id: receipt.operation_id,
            resulting_revision: receipt.resulting_revision,
            #[cfg(test)]
            result_content_id: receipt.result_content_id,
            head_sequence: receipt.result.head_sequence,
            applied_sequences: receipt.result.applied_sequences.clone(),
            replayed: receipt.replayed,
            applied_events: Vec::new(),
        }
    }
}

/// Current-state TaskRuntime authority for one run, owned by the shared
/// `SqliteDatabase`.
pub(crate) struct SqliteRunAuthority {
    database: SqliteDatabase,
    scope_id: String,
    run_id: String,
    state: Mutex<TaskRuntimeCurrentState>,
}

impl SqliteRunAuthority {
    /// Open (or recover) the authority for `run_id` directly from the business
    /// rows. No journal, file checkpoint or event replay is involved.
    pub(crate) fn open(
        database: SqliteDatabase,
        scope_id: impl Into<String>,
        run_id: impl Into<String>,
    ) -> Result<Arc<Self>, ShadowError> {
        database
            .read_blocking(None, |connection| {
                super::validate_task_runtime_schema(connection)
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
            })
            .map_err(|error| ShadowError::Decode(error.to_string()))?;
        let run_id = run_id.into();
        if run_id.trim().is_empty() {
            return Err(ShadowError::Rebuild(
                "TaskRuntime authority requires a run id".to_string(),
            ));
        }
        let scope_id = scope_id.into();
        let state = rows::load_current(&database, &run_id, &scope_id)?
            .unwrap_or_else(TaskRuntimeCurrentState::empty);
        if state.run().is_some_and(|run| run.workspace_id != scope_id) {
            return Err(ShadowError::Rebuild(format!(
                "TaskRuntime run {run_id} belongs to another workspace scope"
            )));
        }
        Ok(Arc::new(Self {
            database,
            scope_id,
            run_id,
            state: Mutex::new(state),
        }))
    }

    /// Committed revision of the current state (the CAS token).
    pub(crate) fn revision(&self) -> u64 {
        self.lock().revision
    }

    /// Highest event sequence already folded into the current rows.
    pub(crate) fn head_sequence(&self) -> u64 {
        self.lock().head_sequence
    }

    pub(crate) fn is_deleted(&self) -> bool {
        self.lock().deletion.is_some()
    }

    /// The recovered current state, cloned so a caller cannot mutate the
    /// authority without a command.
    pub(crate) fn current_state(&self) -> TaskRuntimeCurrentState {
        self.lock().clone()
    }

    /// Rebuild the original owner value (`RunStateSnapshot`) from the current
    /// rows; `None` before `RunCreated` was committed.
    #[cfg(test)]
    pub(crate) fn run_state(&self) -> Result<Option<RunStateSnapshot>, ShadowError> {
        let state = self.lock();
        if state.run().is_none() {
            return Ok(None);
        }
        state.run_state().map(Some).map_err(ShadowError::Rebuild)
    }

    /// Apply a command: fold its events through the original domain reducer, then
    /// commit the current rows + content + receipt with a revision CAS.
    pub(crate) fn apply(
        &self,
        command: TaskRuntimeCommand,
    ) -> Result<TaskRuntimeCommitReceipt, ShadowError> {
        let mut guard = self.lock();
        let current = guard.clone();
        if let Some(deletion) = current.deletion.as_ref() {
            return Err(ShadowError::AuthorityClosed(format!(
                "TaskRuntime run {} was deleted by operation {}",
                self.run_id, deletion.operation_id
            )));
        }
        // 原操作回执先于重新求值domain输入，避免回应丢失后重做创建/效果。
        if let Some(receipt) = rows::find_original_receipt(
            &self.database,
            &self.scope_id,
            &self.run_id,
            &command.operation_id,
            &command.operation_kind,
            &command.request_digest.as_bytes(),
        )? {
            if receipt.resulting_revision > guard.revision {
                *guard = rows::load_current(&self.database, &self.run_id, &self.scope_id)?
                    .ok_or_else(|| {
                        ShadowError::Decode("original operation lost current Run".into())
                    })?;
            }
            return Ok(receipt.into());
        }
        let next_revision =
            current
                .revision
                .checked_add(1)
                .ok_or(ShadowError::SequenceCapacityExceeded {
                    next_sequence: current.revision,
                })?;
        let mut next = current.clone();
        let mut sequence = current.head_sequence;
        let mut records = Vec::new();
        let mut applied_sequences = Vec::with_capacity(command.events.len());
        let mut applied_events = Vec::with_capacity(command.events.len());
        for event in &command.events {
            sequence = sequence
                .checked_add(1)
                .ok_or(ShadowError::SequenceCapacityExceeded {
                    next_sequence: sequence,
                })?;
            let projected = Arc::new(event.project(sequence).map_err(|overflow| {
                ShadowError::SequenceCapacityExceeded {
                    next_sequence: overflow,
                }
            })?);
            applied_sequences.push(sequence);
            next.fold.apply_committed_event((*projected).clone());
            // The committed event is also stored as one bounded-history row.
            //
            // The design allows "necessary change history" for display,
            // tracing and subscription catch-up, and `record_kind` names the
            // purpose instead of giving every detail the right to rebuild the
            // Run. The row keeps the original event value unchanged (identity,
            // order, payload and timestamp) so the event stream can be paged by
            // `position`; it is written in this same transaction, so a
            // committed event and its history row never disagree. Recovery,
            // scheduling and every current-state read still consult the current
            // rows only.
            records.push(TaskRuntimePendingRecord {
                kind: super::state::TaskRecordKind::Event,
                record_id: super::state::event_record_id(sequence),

                // The column records which fact this row is; the queryable
                // spelling is the event type, matching how artifact/review rows
                // spell their own kind. The payload keeps the complete value.
                status: Some(rows::event_status(&projected)),
                position: sequence,
                payload: serde_json::to_value(&*projected).map_err(|error| {
                    ShadowError::Encode(format!("TaskRuntime event record: {error}"))
                })?,
            });
            if let Some(artifact) = artifact_from_event(&projected)? {
                records.push(TaskRuntimePendingRecord {
                    kind: super::state::TaskRecordKind::Artifact,
                    record_id: artifact.id.clone(),

                    status: enum_wire(&artifact.kind),
                    position: sequence,
                    payload: serde_json::to_value(&artifact).map_err(|error| {
                        ShadowError::Encode(format!("TaskRuntime artifact record: {error}"))
                    })?,
                });
            }
            if let Some(review) = review_from_event(&projected)? {
                records.push(TaskRuntimePendingRecord {
                    kind: super::state::TaskRecordKind::Review,
                    record_id: review.id.clone(),

                    status: enum_wire(&review.outcome),
                    position: sequence,
                    payload: serde_json::to_value(&review).map_err(|error| {
                        ShadowError::Encode(format!("TaskRuntime review record: {error}"))
                    })?,
                });
            }
            // The raw-input source family is unbounded history, so it is stored
            // per record row instead of inside the rewritten run snapshot. The
            // row keeps the same JSON object the retired file segment wrote, so
            // `raw_input_history_snapshot` can rebuild a qualified prefix
            // without replaying any journal.
            //
            // A malformed input fact is *not* turned into a store error here:
            // the domain fold below is the single authority that judges it, and
            // it already marks such an execution invalid. Only a well-formed
            // record is stored.
            match super::super::history_projection::raw_input_record_value(sequence, &projected) {
                Ok(Some(payload)) => records.push(TaskRuntimePendingRecord {
                    kind: super::state::TaskRecordKind::RawInput,
                    record_id: super::super::history_projection::raw_input_record_id(sequence),

                    status: None,
                    position: sequence,
                    payload,
                }),
                Ok(None) => {}
                Err(detail) => {
                    tracing::warn!(
                        run_id = %self.run_id,
                        sequence,
                        %detail,
                        "raw input fact is not a storable source record; the fold decides validity"
                    );
                }
            }
            match projected.event_type {
                RuntimeEventKind::GoalRequirementRecorded => {
                    let value = projected.payload.get("requirement").ok_or_else(|| {
                        ShadowError::Decode(
                            "Goal requirement event has no typed requirement".into(),
                        )
                    })?;
                    let requirement: super::super::types::GoalRequirement =
                        serde_json::from_value(value.clone())
                            .map_err(|error| ShadowError::Decode(error.to_string()))?;
                    records.push(TaskRuntimePendingRecord {
                        kind: super::state::TaskRecordKind::GoalRequirement,
                        record_id: requirement.requirement_id.clone(),
                        status: None,
                        position: sequence,
                        payload: serde_json::to_value(requirement)
                            .map_err(|error| ShadowError::Encode(error.to_string()))?,
                    });
                }
                RuntimeEventKind::GoalEvidenceRecorded => {
                    let value = projected.payload.get("evidence").ok_or_else(|| {
                        ShadowError::Decode("Goal evidence event has no typed evidence".into())
                    })?;
                    let evidence: super::super::types::RequirementEvidence =
                        serde_json::from_value(value.clone())
                            .map_err(|error| ShadowError::Decode(error.to_string()))?;
                    records.push(TaskRuntimePendingRecord {
                        kind: super::state::TaskRecordKind::GoalEvidence,
                        record_id: evidence.evidence_id.clone(),
                        status: None,
                        position: sequence,
                        payload: serde_json::to_value(evidence)
                            .map_err(|error| ShadowError::Encode(error.to_string()))?,
                    });
                }
                _ => {}
            }
            applied_events.push(projected);
        }
        next.revision = next_revision;
        next.head_sequence = sequence;
        if next
            .run()
            .is_some_and(|run| run.workspace_id != self.scope_id)
        {
            return Err(ShadowError::Rebuild(format!(
                "TaskRuntime run {} does not belong to scope {}",
                self.run_id, self.scope_id
            )));
        }

        // 原纯领域转换负责运行/目标合法性；SQL不另建调度或完成判定。
        next.fold
            .snapshot(next.head_sequence)
            .map_err(|error| ShadowError::Rebuild(error.to_string()))?;

        let request = TaskRuntimeCommitRequest {
            operation_id: &command.operation_id,
            operation_kind: &command.operation_kind,
            request_digest: command.request_digest.as_bytes(),
            expected_revision: current.revision,
            next: &next,
            records: &records,
            applied_sequences: &applied_sequences,
        };
        let receipt = rows::commit(&self.database, &self.run_id, &request)?;
        // An idempotent retry returns the receipt that was already committed and
        // must not advance the in-memory revision: nothing was written.
        if !receipt.replayed {
            *guard = next;
        } else if receipt.resulting_revision > guard.revision {
            // Another handle may have committed the same original native fact
            // while this handle held an older snapshot. Refresh current rows,
            // never replay history or regress a newer in-memory authority.
            *guard = rows::load_current(&self.database, &self.run_id, &self.scope_id)?.ok_or_else(
                || ShadowError::Decode("replayed operation lost its current run".into()),
            )?;
        }
        let mut receipt: TaskRuntimeCommitReceipt = receipt.into();
        if !receipt.replayed {
            receipt.applied_events = applied_events;
        }
        Ok(receipt)
    }

    /// Delete the run: keep the evidence rows, write the tombstone and advance
    /// the revision so a stale writer's CAS fails instead of resurrecting it.
    pub(crate) fn delete(
        &self,
        operation_id: impl Into<String>,
        deleted_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<TaskRuntimeCommitReceipt, ShadowError> {
        let operation_id = operation_id.into();
        let mut guard = self.lock();
        let current = guard.clone();
        let operation_kind = "delete_run".to_string();
        let digest = RunOperationDigest::of_events(&operation_kind, &[])?;
        let next_revision =
            current
                .revision
                .checked_add(1)
                .ok_or(ShadowError::SequenceCapacityExceeded {
                    next_sequence: current.revision,
                })?;
        let mut next = current.clone();
        next.revision = next_revision;
        let deletion = super::state::TaskRuntimeDeletion {
            operation_id: operation_id.clone(),
            deleted_at,
        };
        let request = TaskRuntimeCommitRequest {
            operation_id: &operation_id,
            operation_kind: &operation_kind,
            request_digest: digest.as_bytes(),
            expected_revision: current.revision,
            next: &next,
            records: &[],
            applied_sequences: &[],
        };
        let receipt = rows::delete(&self.database, &self.run_id, &request, deleted_at)?;
        if !receipt.replayed {
            next.deletion = Some(deletion);
            *guard = next;
        }
        Ok(receipt.into())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TaskRuntimeCurrentState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

fn enum_wire<T: serde::Serialize>(value: &T) -> Option<String> {
    match serde_json::to_value(value).ok()? {
        serde_json::Value::String(text) => Some(text),
        other => Some(other.to_string()),
    }
}

fn event_text(event: &RuntimeTaskEvent, key: &str) -> Result<String, ShadowError> {
    event
        .payload
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            ShadowError::Decode(format!(
                "{} original {key} is missing",
                event.event_type.as_str()
            ))
        })
}
fn artifact_from_event(
    event: &RuntimeTaskEvent,
) -> Result<Option<super::super::types::Artifact>, ShadowError> {
    use super::super::types::{Artifact, ArtifactKind};
    if event.event_type != RuntimeEventKind::ArtifactProduced {
        return Ok(None);
    }
    let kind = match event.payload.get("kind") {
        None => ArtifactKind::File,
        Some(value) => value
            .as_str()
            .and_then(ArtifactKind::from_str)
            .ok_or_else(|| ShadowError::Decode("artifact kind is invalid".into()))?,
    };
    Ok(Some(Artifact {
        id: event_text(event, "artifact_id")?,
        run_id: event.run_id.clone(),
        execution_id: event.step_id.clone(),
        kind,
        title: event_text(event, "title")?,
        path: event
            .payload
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        metadata: event
            .payload
            .get("metadata")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    }))
}
fn review_from_event(
    event: &RuntimeTaskEvent,
) -> Result<Option<super::super::types::ReviewResult>, ShadowError> {
    use super::super::types::{ReviewOutcome, ReviewResult};
    let outcome = match event.event_type {
        RuntimeEventKind::ReviewPassed => ReviewOutcome::Pass,
        RuntimeEventKind::ReviewNeedsFix => ReviewOutcome::NeedsFix,
        RuntimeEventKind::ReviewBlocked => ReviewOutcome::Blocked,
        _ => return Ok(None),
    };
    let execution_id = event
        .step_id
        .as_ref()
        .filter(|id| !id.trim().is_empty())
        .cloned()
        .ok_or_else(|| ShadowError::Decode("review requires its actual execution source".into()))?;
    let issues = event
        .payload
        .get("issues")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| ShadowError::Decode(error.to_string()))?
        .unwrap_or_default();
    let created_at = event
        .payload
        .get("created_at")
        .and_then(serde_json::Value::as_str)
        .map(chrono::DateTime::parse_from_rfc3339)
        .transpose()
        .map_err(|error| ShadowError::Decode(error.to_string()))?
        .map(|date| date.with_timezone(&chrono::Utc))
        .unwrap_or(event.timestamp);
    Ok(Some(ReviewResult {
        execution_id,
        id: event_text(event, "review_id")?,
        run_id: event.run_id.clone(),
        reviewer_agent: event_text(event, "reviewer")?,
        outcome,
        issues,
        failure_fingerprint: event
            .payload
            .get("failure_fingerprint")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        created_at,
    }))
}
