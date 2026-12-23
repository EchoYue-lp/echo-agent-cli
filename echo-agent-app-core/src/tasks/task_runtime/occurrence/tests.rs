use super::super::types::TaskRunStatus;
use super::*;
use chrono::TimeZone;

fn identity(scheduled_at: DateTime<Utc>) -> OccurrenceIdentity {
    OccurrenceIdentity {
        workspace_id: "ws".to_string(),
        occurrence_id: "cron-scheduled:abc".to_string(),
        scheduler_task_id: "task-1".to_string(),
        scheduled_at,
    }
}

fn slot() -> DateTime<Utc> {
    match Utc.with_ymd_and_hms(2026, 10, 22, 3, 0, 0) {
        chrono::LocalResult::Single(value) => value,
        _ => Utc::now(),
    }
}

#[test]
fn run_id_is_stable_for_one_slot_and_filesystem_safe() {
    let first = identity(slot());
    let second = first.clone();
    assert_eq!(first.run_id(), second.run_id());
    assert!(first.run_id().starts_with("occ-"));
    let run_id = first.run_id();
    assert!(!run_id.contains('/'));
    assert!(!run_id.contains('.'));
    assert_eq!(run_id.len(), "occ-".len().saturating_add(64));
}

#[test]
fn delivery_attempt_fields_do_not_change_the_slot_identity()
-> Result<(), Box<dyn std::error::Error>> {
    // The identity has no attempt/delivery fields at all: reconstructing
    // it from the same slot always yields the same run id.
    let identity = identity(slot());
    let json = serde_json::to_value(&identity)?;
    let restored: OccurrenceIdentity = serde_json::from_value(json.clone())?;
    assert_eq!(restored, identity);
    assert_eq!(restored.run_id(), identity.run_id());
    assert!(json.get("attempt_id").is_none());
    assert!(json.get("occurrence_id").is_some());
    Ok(())
}

#[test]
fn different_slots_produce_different_runs() {
    let base = identity(slot());
    let other_slot = identity(slot() + chrono::Duration::minutes(1));
    let other_task = OccurrenceIdentity {
        scheduler_task_id: "task-2".to_string(),
        ..base.clone()
    };
    let other_workspace = OccurrenceIdentity {
        workspace_id: "ws-2".to_string(),
        ..base.clone()
    };
    assert_ne!(base.run_id(), other_slot.run_id());
    assert_ne!(base.run_id(), other_task.run_id());
    assert_ne!(base.run_id(), other_workspace.run_id());
}

#[test]
fn identity_rejects_blank_slot_fields() {
    let blank = OccurrenceIdentity {
        occurrence_id: "  ".to_string(),
        ..identity(slot())
    };
    assert!(blank.validate().is_err());
}

fn request() -> OccurrenceRunRequest {
    OccurrenceRunRequest {
        identity: identity(slot()),
        conversation_id: "cron:task-1".to_string(),
        root_message_id: String::new(),
        domain_profile: DomainProfile::General,
        goal: "summarize the inbox".to_string(),
        route: "scheduled".to_string(),
        attended_mode: AttendedMode::Unattended,
        execution_profile: TaskRunExecutionProfile::long_running(),
    }
}

#[test]
fn duplicate_delivery_admits_exactly_one_run() -> Result<(), Box<dyn std::error::Error>> {
    let store = TaskRuntimeStore::new_in_memory()?;
    let mut request = request();
    request.identity.workspace_id = store.active_workspace_id();
    let (first, created) = store.get_or_create_occurrence_run(&request)?;
    assert!(created, "first delivery must create the run");
    assert_eq!(first.run_id, request.run_id());
    assert_eq!(first.status, TaskRunStatus::Pending);

    let (second, created_again) = store.get_or_create_occurrence_run(&request)?;
    assert!(!created_again, "re-delivery must reuse the run");
    assert_eq!(second.run_id, first.run_id);
    assert_eq!(second.status, TaskRunStatus::Pending);

    let runs = store.list_runs_in(&[TaskRunStatus::Pending])?;
    assert_eq!(runs.len(), 1, "exactly one run for one occurrence slot");
    Ok(())
}

#[test]
fn re_delivery_does_not_mutate_status_or_resume() -> Result<(), Box<dyn std::error::Error>> {
    let store = TaskRuntimeStore::new_in_memory()?;
    let mut request = request();
    request.identity.workspace_id = store.active_workspace_id();
    store.get_or_create_occurrence_run(&request)?;
    let run_id = request.run_id();
    store.transition_run(&run_id, TaskRunStatus::Running)?;
    assert!(store.request_pause(&run_id)?);
    let before = store
        .get_run_state(&run_id)?
        .ok_or("run state missing after pause")?;
    assert_eq!(before.run.status, TaskRunStatus::Paused);

    let (delivered, created) = store.get_or_create_occurrence_run(&request)?;
    assert!(!created);
    assert_eq!(delivered.status, TaskRunStatus::Paused);
    let after = store
        .get_run_state(&run_id)?
        .ok_or("run state missing after re-delivery")?;
    assert_eq!(
        after.journal_sequence, before.journal_sequence,
        "re-delivery must not append journal facts"
    );
    assert_eq!(
        store
            .find_occurrence_run(&request.identity)?
            .map(|run| run.status),
        Some(TaskRunStatus::Paused),
        "read-only lookup must not resume the run"
    );
    Ok(())
}

#[test]
fn immutable_identity_mismatch_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
    let store = TaskRuntimeStore::new_in_memory()?;
    let mut request = request();
    request.identity.workspace_id = store.active_workspace_id();
    store.get_or_create_occurrence_run(&request)?;
    let conflicting = OccurrenceRunRequest {
        conversation_id: "cron:other".to_string(),
        ..request
    };
    assert!(store.get_or_create_occurrence_run(&conflicting).is_err());
    Ok(())
}
