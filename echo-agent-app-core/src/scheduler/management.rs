//! Lossless GUI projections of original scheduler receipts. This module never
//! admits/retries occurrences, parses callback result strings, or creates runs.

use chrono::{DateTime, SecondsFormat, Utc};
use echo_agent::scheduler::{
    PreviewError, ScheduleInput, SchedulerCommitOutcome, SchedulerEditError, SchedulerHistoryPage,
    SchedulerHistoryReadError, SchedulerManualCause, SchedulerManualError, SchedulerManualReceipt,
    SchedulerOccurrenceRef, SchedulerSettlementRecord, TaskTimezone, preview,
};
use serde_json::{Value, json};

use super::CronTask;

/// One current task as the GUI and Agent tools see it.
///
/// The flattened `CronTask` keeps the captured edit/revision identity lossless;
/// `next_run` is the framework calculation in UTC, and `next_run_local` is the
/// same instant in the task's own timezone. The frontend must not derive the
/// schedule itself.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SchedulerTaskView {
    #[serde(flatten)]
    pub task: CronTask,
    pub next_run: Option<String>,
    pub next_run_local: Option<String>,
    pub timezone_label: String,
    pub workspace_id: Option<String>,
    /// 05b: the schedule is valid but has no future occurrence (e.g. an expired
    /// one-off). Kept separate from an invalid schedule.
    pub expired: bool,
}

/// Backend-owned preview of a cron expression before creating a task.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SchedulerSchedulePreview {
    pub valid: bool,
    pub error: Option<String>,
    pub next_run: Option<String>,
    pub next_run_local: Option<String>,
    pub timezone_label: String,
    /// 05b: framework preview facts for 05d (kind, normalized expression and
    /// the stored timezone). `None` on rejection.
    pub kind: Option<String>,
    pub cron_expr: Option<String>,
    pub timezone: Option<String>,
    pub offset_seconds: Option<i32>,
}

fn offset_label(offset_seconds: i32) -> String {
    let sign = if offset_seconds < 0 { '-' } else { '+' };
    let minutes = offset_seconds.unsigned_abs() / 60;
    format!("UTC{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

fn timezone_label(zone: TaskTimezone, offset_seconds: i32) -> String {
    match zone {
        TaskTimezone::Local => format!("本机时区（{}）", offset_label(offset_seconds)),
        TaskTimezone::Utc => "UTC".to_string(),
        TaskTimezone::Fixed(_) => offset_label(offset_seconds),
    }
}

fn task_timezone_label(task: &CronTask, now: DateTime<Utc>) -> String {
    match TaskTimezone::parse(&task.timezone) {
        Some(zone) => timezone_label(zone, zone.offset_seconds_at(now)),
        None => task.timezone.clone(),
    }
}

fn preview_error_text(error: PreviewError) -> String {
    match error {
        PreviewError::InvalidCron => "无效的 Cron 表达式".to_string(),
        PreviewError::InvalidTimezone => "无效的时区".to_string(),
        PreviewError::Expired => "该计划没有下一次执行时间".to_string(),
        other => format!("无效的定时设置：{other}"),
    }
}

/// 05b: backend-owned preview of any schedule input using the framework
/// `preview` contract (cron / one-off at / aligned interval).
pub fn preview_input(
    input: ScheduleInput<'_>,
    timezone: &str,
    now: DateTime<Utc>,
) -> SchedulerSchedulePreview {
    match preview(input, timezone, now) {
        Ok(preview) => {
            let zone = TaskTimezone::parse(timezone).unwrap_or(TaskTimezone::Utc);
            SchedulerSchedulePreview {
                valid: true,
                error: None,
                next_run: Some(preview.next_utc.to_rfc3339_opts(SecondsFormat::Secs, true)),
                next_run_local: Some(
                    preview
                        .next_local
                        .to_rfc3339_opts(SecondsFormat::Secs, false),
                ),
                timezone_label: timezone_label(zone, preview.offset_seconds),
                kind: Some(preview.kind.as_str().to_string()),
                cron_expr: Some(preview.cron_expr),
                timezone: Some(preview.timezone),
                offset_seconds: Some(preview.offset_seconds),
            }
        }
        Err(error) => SchedulerSchedulePreview {
            valid: false,
            error: Some(preview_error_text(error)),
            next_run: None,
            next_run_local: None,
            timezone_label: timezone.to_string(),
            kind: None,
            cron_expr: None,
            timezone: None,
            offset_seconds: None,
        },
    }
}

/// Compatibility wrapper kept for the existing Tauri preview command.
pub fn preview_schedule(
    cron_expr: &str,
    timezone: Option<&str>,
    now: DateTime<Utc>,
) -> SchedulerSchedulePreview {
    let timezone = timezone.unwrap_or(echo_agent::scheduler::DEFAULT_TIMEZONE);
    preview_input(ScheduleInput::Cron(cron_expr), timezone, now)
}

fn view_fields(
    task: &CronTask,
    now: DateTime<Utc>,
) -> (
    Option<DateTime<Utc>>,
    Option<String>,
    Option<String>,
    String,
    bool,
) {
    match preview(
        ScheduleInput::Cron(task.cron_expr.as_str()),
        &task.timezone,
        now,
    ) {
        Ok(preview) => {
            let zone = TaskTimezone::parse(&task.timezone).unwrap_or(TaskTimezone::Utc);
            (
                Some(preview.next_utc),
                Some(
                    preview
                        .next_local
                        .to_rfc3339_opts(SecondsFormat::Secs, false),
                ),
                Some(preview.next_utc.to_rfc3339_opts(SecondsFormat::Secs, true)),
                timezone_label(zone, preview.offset_seconds),
                false,
            )
        }
        Err(error) => (
            None,
            None,
            None,
            task_timezone_label(task, now),
            matches!(error, PreviewError::Expired),
        ),
    }
}

/// Project the current task with backend-calculated next execution facts.
pub fn task_view(task: &CronTask, now: DateTime<Utc>) -> SchedulerTaskView {
    let (_next, next_run_local, next_run, timezone_label, expired) = view_fields(task, now);
    SchedulerTaskView {
        task: task.clone(),
        next_run,
        next_run_local,
        timezone_label,
        workspace_id: super::task_workspace_id(task).ok(),
        expired,
    }
}

fn commit_name(commit: SchedulerCommitOutcome) -> &'static str {
    match commit {
        SchedulerCommitOutcome::NotCommitted => "not_committed",
        SchedulerCommitOutcome::Committed => "committed",
        SchedulerCommitOutcome::Unknown => "unknown",
    }
}

/// One terminal scheduler settlement, as the business table now holds it.
///
/// This replaces the journal `ApplyReceipt` projection: there is no batch or
/// checkpoint to report, only the occurrence identity, the exact attempt and the
/// store identity that retained the terminal status.
fn settlement_view(settlement: &SchedulerSettlementRecord) -> Value {
    json!({
        "occurrence_id": settlement.occurrence_id,
        "attempt_id": settlement.attempt_id,
        "attempt": settlement.attempt,
        "status": settlement.status.as_str(),
        "store_identity": settlement.store_identity,
    })
}

pub fn edit_error_view(error: SchedulerEditError) -> Value {
    let cause = match &error {
        SchedulerEditError::InvalidCron => "invalid_cron",
        SchedulerEditError::NotFound => "not_found",
        SchedulerEditError::DefinitionConflict => "definition_conflict",
        SchedulerEditError::RevisionExhausted => "revision_exhausted",
        SchedulerEditError::Closed => "closed",
        SchedulerEditError::AuthorityUnavailable(_) => "authority_unavailable",
        SchedulerEditError::NotCommitted(_) => "not_committed",
        SchedulerEditError::CommitOutcomeUnknown(_) => "commit_outcome_unknown",
        _ => "unknown_failure",
    };
    json!({"success":false,"cause":cause,"error":error.to_string(),
        "outcome_unknown": matches!(error, SchedulerEditError::CommitOutcomeUnknown(_) | SchedulerEditError::AuthorityUnavailable(_)),
        "task":Value::Null})
}

pub fn manual_receipt_view(result: Result<SchedulerManualReceipt, SchedulerManualError>) -> Value {
    match result {
        Ok(receipt) => json!({"success":true,"cause":Value::Null,"outcome_unknown":false,
            "occurrence":receipt.occurrence,"attempt_id":receipt.attempt_id,"attempt":receipt.attempt,
            "result":receipt.result,"error":Value::Null,
            "terminal_receipt":settlement_view(&receipt.terminal_receipt)}),
        Err(error) => {
            let cause = match error.cause.as_ref() {
                SchedulerManualCause::NotFound => "not_found",
                SchedulerManualCause::Disabled => "disabled",
                SchedulerManualCause::Closed => "closed",
                SchedulerManualCause::DefinitionConflict => "definition_conflict",
                SchedulerManualCause::Authority(_) => "authority_unavailable",
                SchedulerManualCause::Callback(_) => "callback_failed",
                SchedulerManualCause::PhysicalSettlement(_) => "physical_settlement_unknown",
                SchedulerManualCause::Projection(_) => "projection_failed",
                SchedulerManualCause::Store(_) => "store_failed",
                SchedulerManualCause::Internal(_) => "internal",
                _ => "unknown_failure",
            };
            let store = match error.cause.as_ref() {
                SchedulerManualCause::Store(failure) => json!({
                    "outcome":commit_name(failure.outcome),
                    "retry_safe":failure.retry_safe,
                    "error":failure.cause.to_string(),
                }),
                _ => Value::Null,
            };
            let unknown = matches!(
                error.cause.as_ref(),
                SchedulerManualCause::PhysicalSettlement(_) | SchedulerManualCause::Authority(_)
            ) || matches!(error.cause.as_ref(), SchedulerManualCause::Store(failure) if failure.outcome == SchedulerCommitOutcome::Unknown);
            json!({"success":false,"cause":cause,"outcome_unknown":unknown,
                "occurrence":error.occurrence,"attempt_id":error.attempt_id,"attempt":error.attempt,
                "result":error.callback_result,"error":error.to_string(),
                "callback_error":error.callback_error.as_ref().map(ToString::to_string),
                "projection_error":error.projection_error.as_ref().map(ToString::to_string),
                "terminal_receipt":error.terminal_receipt.as_deref().map(settlement_view),
                "store_failure":store})
        }
    }
}

pub fn history_error_view(error: SchedulerHistoryReadError) -> Value {
    match error {
        SchedulerHistoryReadError::InvalidLimit { limit } => {
            json!({"success":false,"cause":"invalid_limit","limit":limit})
        }
        SchedulerHistoryReadError::StoreMismatch { current } => {
            json!({"success":false,"cause":"store_mismatch","current_store_identity":current})
        }
        SchedulerHistoryReadError::InvalidCursor => {
            json!({"success":false,"cause":"invalid_cursor"})
        }
        SchedulerHistoryReadError::Store(error) => {
            json!({"success":false,"cause":"store_unavailable","error":error.to_string()})
        }
    }
}

/// Resolve only a run already present in the scheduler's original TaskRuntime
/// store. The callback result is opaque; selected GUI workspace never retargets it.
pub fn occurrence_run_view(
    store: Option<&crate::tasks::task_runtime::TaskRuntimeStore>,
    occurrence: &SchedulerOccurrenceRef,
) -> Value {
    let Some(store) = store else {
        return json!({"run":Value::Null,"lookup":"store_unavailable"});
    };
    let conversation = super::cron_conversation_id(&occurrence.task_id, &occurrence.occurrence_id);
    match store.occurrence_candidates(&conversation) {
        Ok(runs) if runs.len() == 1 => {
            let run = runs.into_iter().next();
            json!({"run":run.map(|run| json!({"run_id":run.run_id,"workspace_id":run.workspace_id,
                "conversation_id":run.conversation_id,"status":run.status})),"lookup":"found"})
        }
        Ok(runs) if runs.is_empty() => json!({"run":Value::Null,"lookup":"not_created"}),
        Ok(_) => json!({"run":Value::Null,"lookup":"ambiguous"}),
        Err(error) => json!({"run":Value::Null,"lookup":"unavailable","error":error.to_string()}),
    }
}

/// Cursor bytes preserve the store's u64 ordering value across JavaScript's
/// number boundary. No cursor store or reinterpretation of rows is introduced.
pub fn history_page_view(
    page: SchedulerHistoryPage,
    runs: std::collections::BTreeMap<String, Value>,
) -> Value {
    let cursor = page
        .next_cursor
        .as_ref()
        .map(serde_json::to_string)
        .transpose();
    match cursor {
        Ok(next_cursor) => json!({"success":true,"runs":runs,"page":{
            "store_identity":page.store_identity,"retained_floor":page.retained_floor.to_string(),
            "snapshot_end_sequence":page.snapshot_end_sequence.to_string(),
            "events":page.events.into_iter().map(|record| json!({"batch_id":record.batch_id,
                "sequence":record.sequence.to_string(),"event":record.event})).collect::<Vec<_>>(),
            "next_cursor":next_cursor}}),
        Err(error) => {
            json!({"success":false,"cause":"cursor_serialization_failed","error":error.to_string()})
        }
    }
}

#[cfg(test)]
mod tests;
