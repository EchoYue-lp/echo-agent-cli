use super::*;

fn draft_for(task: CronTask, at: DateTime<Utc>) -> ScheduleOccurrenceDraft {
    let generation = definition_generation(&task);
    let control_revision = task.control_revision;
    let schedule_id = task.id.clone();
    ScheduleOccurrenceDraft {
        schedule_id,
        generation,
        scheduled_at: at,
        occurrence_id: None,
        payload: serde_json::json!({
            "task": task,
            "control_revision": control_revision,
            "scheduled_at": at,
            "trigger": "scheduled",
        }),
    }
}

#[test]
fn host_snapshot_for_plugin_is_an_explicit_none() {
    let runtime = CronRuntimeBinding::new(echo_agent::agent::CancellationToken::new());
    let mut monitor = CronTask::new("plugin: daily", "0 9 * * *", "plugin work");
    monitor.id = "global:plugin-demo-daily".to_string();
    let draft = draft_for(monitor, Utc::now());
    let snapshot = snapshot_admission(&runtime, &draft).expect("plugin snapshot");
    assert_eq!(
        snapshot["v"].as_u64(),
        Some(u64::from(HOST_SNAPSHOT_VERSION))
    );
    assert_eq!(snapshot["kind"], "none");
}

#[test]
fn host_snapshot_without_owner_fails_closed() {
    let runtime = CronRuntimeBinding::new(echo_agent::agent::CancellationToken::new());
    let task = CronTask::new("daily report", "0 9 * * *", "work");
    let draft = draft_for(task, Utc::now());
    let error = snapshot_admission(&runtime, &draft).expect_err("unbound owner must fail closed");
    assert!(matches!(error, DefinitionError::HostRejected(_)));
}

#[test]
fn host_snapshot_rejects_a_draft_whose_task_identity_differs() {
    let runtime = CronRuntimeBinding::new(echo_agent::agent::CancellationToken::new());
    let task = CronTask::new("daily report", "0 9 * * *", "work");
    let mut draft = draft_for(task, Utc::now());
    draft.generation = "another-generation".to_string();
    let error = snapshot_admission(&runtime, &draft).expect_err("identity mismatch");
    assert!(matches!(error, DefinitionError::Invalid(_)));
}

#[test]
fn host_snapshot_round_trips_and_rejects_unknown_fields() {
    let snapshot = HostBindingSnapshot {
        v: HOST_SNAPSHOT_VERSION,
        kind: "bound".to_string(),
        proof: Some("proof".to_string()),
        task_id: Some("task".to_string()),
        definition_generation: Some("gen".to_string()),
        control_revision: Some(7),
        workspace_id: Some("global".to_string()),
    };
    let value = serde_json::to_value(&snapshot).expect("serialize snapshot");
    let restored: HostBindingSnapshot =
        serde_json::from_value(value.clone()).expect("deserialize snapshot");
    assert_eq!(restored.proof.as_deref(), Some("proof"));
    let mut forged = value;
    forged["forged"] = serde_json::json!(true);
    assert!(serde_json::from_value::<HostBindingSnapshot>(forged).is_err());
}
