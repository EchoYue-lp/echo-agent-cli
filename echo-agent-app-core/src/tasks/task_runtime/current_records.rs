//! Backend-independent TaskRuntime values and raw-input record encoding.
//!
//! Production uses these values with current SQLite rows. The retired file
//! adapters are compiled only for explicitly isolated mechanism tests.

use super::types::{RunInputSnapshot, RuntimeEventKind, RuntimeTaskEvent};
use chrono::{DateTime, Utc};
use echo_agent::state::journal::ApplyBatchReceipt;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuntimeJournalEvent {
    run_id: String,
    step_id: Option<String>,
    event_type: RuntimeEventKind,
    payload: serde_json::Value,
    timestamp: DateTime<Utc>,
}

impl RuntimeJournalEvent {
    pub(crate) fn new(
        run_id: impl Into<String>,
        step_id: Option<String>,
        event_type: RuntimeEventKind,
        payload: serde_json::Value,
        timestamp: DateTime<Utc>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            step_id,
            event_type,
            payload,
            timestamp,
        }
    }

    pub(crate) fn for_append(
        run_id: &str,
        step_id: Option<&str>,
        event_type: RuntimeEventKind,
        payload: serde_json::Value,
    ) -> Self {
        Self::new(
            run_id,
            step_id.map(str::to_string),
            event_type,
            payload,
            Utc::now(),
        )
    }

    pub(crate) fn project(&self, sequence: u64) -> Result<RuntimeTaskEvent, u64> {
        let seq = i64::try_from(sequence).map_err(|_| sequence)?;
        Ok(RuntimeTaskEvent {
            seq,
            run_id: self.run_id.clone(),
            step_id: self.step_id.clone(),
            event_type: self.event_type,
            payload: self.payload.clone(),
            timestamp: self.timestamp,
        })
    }

    pub(crate) fn run_id(&self) -> &str {
        &self.run_id
    }

    #[cfg(test)]
    pub(crate) fn event_type(&self) -> RuntimeEventKind {
        self.event_type
    }

    pub(crate) fn is_plain_run_update(&self) -> bool {
        matches!(
            self.event_type,
            RuntimeEventKind::RunGoalUpdated | RuntimeEventKind::RunAttachmentsUpdated
        ) || (self.event_type == RuntimeEventKind::RunContinuationConfigured
            && self.payload.get("pause_reason").is_none())
    }
}

#[derive(Debug)]
pub(crate) struct RunBatchAppendReceipt {
    pub(crate) apply: ApplyBatchReceipt,
}

#[derive(Debug, thiserror::Error)]
pub enum ShadowError {
    #[error("shadow I/O: {0}")]
    Io(String),
    #[error("shadow encode: {0}")]
    Encode(String),
    #[error("shadow decode: {0}")]
    Decode(String),
    #[error("shadow rebuild: {0}")]
    Rebuild(String),
    #[error("event {seq} committed but projection refresh degraded: {detail}")]
    CommittedProjectionDegraded { seq: i64, detail: String },
    #[error("TaskRun {run_id} is visible but root publication durability degraded: {detail}")]
    CommittedPublicationDegraded { run_id: String, detail: String },
    #[error(
        "TaskRun {run_id} initial journal batch is hidden because durability degraded: {detail}"
    )]
    InitialBatchDurabilityDegraded { run_id: String, detail: String },
    #[error("TaskRun deletion is staged at {tombstone} but durability degraded: {detail}")]
    CommittedDeletionDegraded { tombstone: String, detail: String },
    #[error("TaskRuntime root generation is transitioning")]
    RootTransition,
    #[error("TaskRuntime authority is closed: {0}")]
    AuthorityClosed(String),
    #[error("next journal sequence {next_sequence} exceeds the EKO i64 cursor domain")]
    SequenceCapacityExceeded { next_sequence: u64 },
    #[error("journal sequence {sequence} exceeds the EKO i64 cursor domain")]
    SequenceOutOfRange { sequence: u64 },
    #[error("TaskRuntime batch {batch_id} was not committed after {attempts} attempts: {detail}")]
    BatchNotCommitted {
        batch_id: String,
        attempts: usize,
        detail: String,
    },
    #[error(
        "TaskRuntime batch {batch_id} ({payload_digest}) has an unknown outcome after verified reopen: {detail}"
    )]
    BatchOutcomeUnknown {
        batch_id: String,
        payload_digest: String,
        detail: String,
    },
    #[error(
        "TaskRuntime batch {batch_id} ({payload_digest}) conflicts with journal authority: {detail}"
    )]
    BatchIdentityConflict {
        batch_id: String,
        payload_digest: String,
        detail: String,
    },
}

/// SQLite writes the bounded history in the same authoritative transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HistoryProjectionApplyStatus {
    Current,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawInputRecord {
    pub(super) source_sequence: u64,
    #[serde(serialize_with = "serialize_raw_source_event")]
    pub(super) event: RuntimeTaskEvent,
}

fn serialize_raw_source_event<S: serde::Serializer>(
    event: &RuntimeTaskEvent,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut value = serde_json::to_value(event).map_err(<S::Error as serde::ser::Error>::custom)?;
    let object = value.as_object_mut().ok_or_else(|| {
        <S::Error as serde::ser::Error>::custom("raw source event is not an object")
    })?;
    // 源时间是事实；不能让主机时区变化重写同一来源的字节/SHA/cursor。
    object.insert(
        "timestamp".to_string(),
        serde_json::Value::String(
            event
                .timestamp
                .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        ),
    );
    value.serialize(serializer)
}

#[derive(Debug)]
pub(crate) struct RawInputHistorySnapshot {
    pub(crate) run_id: String,
    pub(crate) journal_identity: String,
    pub(crate) observed_through_sequence: u64,
    pub(crate) last_source_sequence: u64,
    pub(crate) source_records: u64,
    pub(crate) inline_initial_text: Option<String>,
    pub(crate) text: String,
}

pub(super) fn is_raw_input_event(kind: RuntimeEventKind) -> bool {
    matches!(
        kind,
        RuntimeEventKind::RunInputAccepted | RuntimeEventKind::RunSteerRecorded
    )
}

/// Stable `echo_agent_task_record.record_id` for one stored raw-input record.
///
/// The sequence is zero-padded so the row id keeps journal order even when a
/// reader sorts by `record_id`; `position` still carries the numeric cut.
pub(crate) fn raw_input_record_id(sequence: u64) -> String {
    format!("seq-{sequence:020}")
}

/// Build the stored form of one raw-input record, or `None` for other events.
///
/// The value is the same JSON object the file segment wrote (including the
/// host-timezone-independent source timestamp), so a reader can rebuild the
/// original prefix text byte for byte from the rows.
pub(crate) fn raw_input_record_value(
    sequence: u64,
    event: &RuntimeTaskEvent,
) -> Result<Option<serde_json::Value>, String> {
    if !is_raw_input_event(event.event_type) {
        return Ok(None);
    }
    let record = RawInputRecord {
        source_sequence: sequence,
        event: event.clone(),
    };
    validate_raw_input_record(&record, &event.run_id)?;
    serde_json::to_value(&record)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// Parse one stored raw-input record back into its sequence, JSON line and event.
///
/// This is the bounded row form of the file segment: it validates the same
/// identity as the journal projection did and never touches an event log.
pub(crate) fn parse_stored_raw_input_record(
    value: &serde_json::Value,
    run_id: &str,
) -> Result<(u64, String, RuntimeTaskEvent), String> {
    let record: RawInputRecord =
        serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
    validate_raw_input_record(&record, run_id)?;
    let line = serde_json::to_string(value).map_err(|error| error.to_string())?;
    Ok((record.source_sequence, line, record.event))
}

/// The original input snapshot a stored raw-input record accepted, when it is
/// an `RunInputAccepted` fact.
pub(crate) fn stored_raw_input_snapshot(
    event: &RuntimeTaskEvent,
) -> Option<super::types::RunInputSnapshot> {
    (event.event_type == RuntimeEventKind::RunInputAccepted)
        .then(|| event.payload.get("input_snapshot").cloned())
        .flatten()
        .and_then(|value| serde_json::from_value(value).ok())
}

pub(super) fn validate_raw_input_record(
    record: &RawInputRecord,
    run_id: &str,
) -> Result<(), String> {
    if record.event.run_id != run_id
        || u64::try_from(record.event.seq).ok() != Some(record.source_sequence)
        || !is_raw_input_event(record.event.event_type)
    {
        return Err("raw input history event identity mismatch".to_string());
    }
    match record.event.event_type {
        RuntimeEventKind::RunInputAccepted => {
            let _: super::types::RunInputRole = serde_json::from_value(
                record
                    .event
                    .payload
                    .get("role")
                    .cloned()
                    .ok_or("raw accepted input lacks its original role")?,
            )
            .map_err(|error| error.to_string())?;
            let input: RunInputSnapshot = serde_json::from_value(
                record
                    .event
                    .payload
                    .get("input_snapshot")
                    .cloned()
                    .ok_or("raw accepted input lacks its original snapshot")?,
            )
            .map_err(|error| error.to_string())?;
            input.validate()?;
            if record
                .event
                .payload
                .get("turn_id")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|turn| turn.trim().is_empty())
            {
                return Err("raw accepted input lacks its original turn".to_string());
            }
        }
        RuntimeEventKind::RunSteerRecorded => {
            if record
                .event
                .payload
                .get("text")
                .and_then(serde_json::Value::as_str)
                .is_none()
            {
                return Err("raw legacy steer lacks its original text".to_string());
            }
        }
        _ => return Err("unexpected raw input event kind".to_string()),
    }
    Ok(())
}
