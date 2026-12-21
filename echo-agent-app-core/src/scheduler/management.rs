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
mod tests {
    use super::*;
    use echo_agent::scheduler::SchedulerStoreFailure;

    #[test]
    fn preview_uses_standard_weekday_and_explicit_timezone() -> anyhow::Result<()> {
        let now = DateTime::parse_from_rfc3339("2026-12-14T00:00:00Z")
            .map_err(|error| anyhow::anyhow!(error.to_string()))?
            .with_timezone(&Utc);
        let monday = preview_schedule("0 9 * * 1", Some("UTC"), now);
        assert!(monday.valid);
        assert_eq!(monday.next_run.as_deref(), Some("2026-12-14T09:00:00Z"));
        assert_eq!(monday.timezone_label, "UTC");

        let sunday = preview_schedule("0 9 * * 0", Some("UTC"), now);
        assert_eq!(sunday.next_run.as_deref(), Some("2026-12-20T09:00:00Z"));
        let sunday_seven = preview_schedule("0 9 * * 7", Some("UTC"), now);
        assert_eq!(
            sunday_seven.next_run.as_deref(),
            Some("2026-12-20T09:00:00Z")
        );

        let offset = preview_schedule("0 9 * * 1", Some("+08:00"), now);
        assert_eq!(offset.next_run.as_deref(), Some("2026-12-14T01:00:00Z"));
        assert_eq!(
            offset.next_run_local.as_deref(),
            Some("2026-12-14T09:00:00+08:00")
        );

        let invalid = preview_schedule("0 9 * * 1", Some("Asia/Shanghai"), now);
        assert!(!invalid.valid);
        Ok(())
    }

    #[test]
    fn manual_projection_keeps_unknown_commit_and_opaque_callback_result() -> anyhow::Result<()> {
        for outcome in [
            SchedulerCommitOutcome::NotCommitted,
            SchedulerCommitOutcome::Committed,
            SchedulerCommitOutcome::Unknown,
        ] {
            let view = manual_receipt_view(Err(SchedulerManualError {
                occurrence: None,
                attempt_id: Some("original-attempt".into()),
                attempt: Some(2),
                callback_result: Some("TaskRun: looks-like-a-run-id".into()),
                callback_error: None,
                projection_error: None,
                terminal_receipt: None,
                cause: Box::new(SchedulerManualCause::Store(SchedulerStoreFailure {
                    outcome,
                    retry_safe: false,
                    cause: Box::new(std::io::Error::other("original store failure")),
                })),
            }));
            assert_eq!(view.get("success").and_then(Value::as_bool), Some(false));
            assert_eq!(
                view.get("cause").and_then(Value::as_str),
                Some("store_failed")
            );
            assert_eq!(
                view.get("outcome_unknown").and_then(Value::as_bool),
                Some(outcome == SchedulerCommitOutcome::Unknown)
            );
            assert_eq!(
                view.pointer("/store_failure/outcome")
                    .and_then(Value::as_str),
                Some(commit_name(outcome))
            );
            assert_eq!(
                view.pointer("/store_failure/retry_safe")
                    .and_then(Value::as_bool),
                Some(false)
            );
            assert_eq!(
                view.get("result").and_then(Value::as_str),
                Some("TaskRun: looks-like-a-run-id")
            );
            assert!(view.get("run_id").is_none());
        }
        Ok(())
    }

    #[test]
    fn settlement_view_keeps_store_identity_attempt_and_status() -> anyhow::Result<()> {
        let view = settlement_view(&SchedulerSettlementRecord {
            occurrence_id: "cron-scheduled:abc".into(),
            attempt_id: "attempt-7".into(),
            attempt: 7,
            status: echo_agent::scheduler::ScheduleOccurrenceStatus::Settled,
            store_identity: "schedule-store:user".into(),
        });
        assert_eq!(
            view.get("occurrence_id").and_then(Value::as_str),
            Some("cron-scheduled:abc")
        );
        assert_eq!(view.get("status").and_then(Value::as_str), Some("settled"));
        assert_eq!(
            view.get("store_identity").and_then(Value::as_str),
            Some("schedule-store:user")
        );
        Ok(())
    }

    #[test]
    fn history_cursor_retains_u64_identity_without_javascript_rounding() -> anyhow::Result<()> {
        use echo_agent::scheduler::SchedulerHistoryCursor;
        let cursor = SchedulerHistoryCursor {
            store_identity: "schedule-store:user".into(),
            retained_floor: 0,
            snapshot_end_sequence: u64::MAX,
            after_sequence: u64::MAX.saturating_sub(1),
        };
        let value = history_page_view(
            SchedulerHistoryPage {
                store_identity: "schedule-store:user".into(),
                retained_floor: 0,
                snapshot_end_sequence: u64::MAX,
                events: Vec::new(),
                next_cursor: Some(cursor.clone()),
            },
            Default::default(),
        );
        let token = value
            .pointer("/page/next_cursor")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("opaque cursor missing"))?;
        let restored: SchedulerHistoryCursor = serde_json::from_str(token)?;
        assert_eq!(restored, cursor);
        assert_eq!(
            value
                .pointer("/page/snapshot_end_sequence")
                .and_then(Value::as_str),
            Some(u64::MAX.to_string().as_str())
        );
        Ok(())
    }

    #[test]
    fn occurrence_candidates_preserve_lookup_and_original_conversation() -> anyhow::Result<()> {
        use crate::tasks::task_runtime::{AttendedMode, DomainProfile, TaskRuntimeStore};
        let store = TaskRuntimeStore::new_in_memory()?;
        let occurrence = SchedulerOccurrenceRef {
            task_id: "report".into(),
            occurrence_id: "slot-a".into(),
            definition_id: "def-1".into(),
            scheduled_at: Utc::now(),
            trigger: echo_agent::scheduler::SchedulerTrigger::Manual,
        };
        let add = |id: &str, conversation: &str| {
            store.create_run_for_active_workspace(
                id,
                conversation,
                id,
                DomainProfile::General,
                "summary",
                "cron",
                AttendedMode::Unattended,
            )
        };
        let view = || occurrence_run_view(Some(&store), &occurrence);
        assert_eq!(
            occurrence_run_view(None, &occurrence)["lookup"],
            "store_unavailable"
        );
        add("other", "cron:report:slot-b")?;
        assert_eq!(view(), json!({"lookup":"not_created","run":null}));
        let conversation =
            crate::scheduler::cron_conversation_id(&occurrence.task_id, &occurrence.occurrence_id);
        add("one", &conversation)?;
        assert_eq!(view()["lookup"], "found");
        assert_eq!(view()["run"]["run_id"], "one");
        for id in ["two", "three"] {
            add(id, &conversation)?;
            assert_eq!(view(), json!({"lookup":"ambiguous","run":null}));
        }
        assert_eq!(store.list_runs_for_conversation(&conversation)?.len(), 3);
        Ok(())
    }
}
