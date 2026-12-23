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
