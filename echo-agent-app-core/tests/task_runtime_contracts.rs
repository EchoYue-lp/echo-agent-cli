//! Run 的目标修订、独占恢复、取消与原子领取合同。
#[path = "support/runtime_fixture.rs"]
mod runtime_fixture;
use echo_agent_app_core::api::tasks::task_runtime::{
    AttendedMode, DomainProfile, RunGoalActorSource, RunPauseReason, RunTurnOrigin, RunTurnStatus,
    RuntimeEventKind, StoreError, TaskRun, TaskRunResumeIdentity, TaskRunStatus, TaskRuntimeStore,
    TurnVisibility,
    store::{RunTurnClaimOutcome, RunTurnCompletion},
};
use runtime_fixture::{RuntimeRoot, fresh};

fn create_paused_run(store: &TaskRuntimeStore, run_id: &str) -> Result<TaskRun, StoreError> {
    store.create_run(
        run_id,
        &store.active_workspace_id(),
        "conversation",
        "message",
        DomainProfile::General,
        "original goal",
        "",
        AttendedMode::Attended,
    )?;
    store.transition_run(run_id, TaskRunStatus::Running)?;
    store.transition_run(run_id, TaskRunStatus::Paused)
}

fn seed_lightweight_run(store: &TaskRuntimeStore) -> Result<(), StoreError> {
    store.create_run(
        "r1",
        &store.active_workspace_id(),
        "c1",
        "m1",
        DomainProfile::General,
        "g",
        "",
        AttendedMode::Attended,
    )?;
    store.transition_run("r1", TaskRunStatus::Running)?;
    Ok(())
}

fn last_frame_event_types(store: &TaskRuntimeStore, run_id: &str) -> Result<Vec<String>, String> {
    let database = store
        .sqlite_database()
        .ok_or_else(|| "original SQL owner missing".to_string())?;
    use echo_agent::{
        error::ReactError,
        sqlite::{CODEC_JSON, decode_sequence, get_content},
    };
    let applied = database
        .read_blocking(None, |connection| {
            let (revision, content): (Vec<u8>, String) = connection
                .query_row(
                    "SELECT resulting_revision, result_content_id
             FROM echo_product_task_operation_receipt
             WHERE run_id=?1 ORDER BY resulting_revision DESC, operation_id DESC LIMIT 1",
                    [run_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|error| ReactError::Other(error.to_string()))?;
            let (codec, bytes) = get_content(connection, &content)?.ok_or_else(|| {
                ReactError::Other("original operation receipt content missing".into())
            })?;
            if codec != CODEC_JSON {
                return Err(ReactError::Other(
                    "operation receipt has unsupported codec".into(),
                ));
            }
            let receipt: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|error| ReactError::Other(error.to_string()))?;
            if receipt.get("run_id").and_then(serde_json::Value::as_str) != Some(run_id)
                || receipt
                    .get("resulting_revision")
                    .and_then(serde_json::Value::as_u64)
                    != Some(decode_sequence(&revision)?)
            {
                return Err(ReactError::Other(
                    "operation receipt identity/revision differs from the actual SQL row".into(),
                ));
            }
            receipt
                .get("applied_sequences")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| {
                    ReactError::Other("original SQL operation has no applied sequences".into())
                })?
                .iter()
                .map(|value| {
                    value.as_u64().ok_or_else(|| {
                        ReactError::Other("operation sequence lost its exact integer".into())
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|error| error.to_string())?;
    let applied = applied
        .into_iter()
        .map(|sequence| i64::try_from(sequence).map_err(|error| error.to_string()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let events = store
        .list_events(run_id, 0)
        .map_err(|error| error.to_string())?;
    let selected = events
        .iter()
        .filter(|event| applied.contains(&event.seq))
        .collect::<Vec<_>>();
    if selected.iter().map(|event| event.seq).collect::<Vec<_>>() != applied {
        return Err(
            "SQL mutation receipt does not bind the same complete ordered event batch".into(),
        );
    }
    Ok(selected
        .into_iter()
        .map(|event| event.event_type.as_str().to_owned())
        .collect())
}

#[test]
fn transition_run_appends_status_event_atomically() -> Result<(), StoreError> {
    let s = fresh()?;
    s.create_run(
        "r1",
        &s.active_workspace_id(),
        "c1",
        "m1",
        DomainProfile::General,
        "g",
        "",
        AttendedMode::Attended,
    )?;
    let run = s.transition_run("r1", TaskRunStatus::Running)?;
    assert_eq!(run.status, TaskRunStatus::Running);
    let evs = s.list_events("r1", 0)?;
    // RunCreated + RunStatusChanged
    assert_eq!(evs.len(), 2);
    assert_eq!(
        evs.get(1).map(|event| &event.event_type),
        Some(&RuntimeEventKind::RunStatusChanged)
    );
    Ok(())
}

#[test]
fn run_goal_update_rejects_stale_revision_without_an_event() -> Result<(), String> {
    let store = TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?;
    create_paused_run(&store, "goal-conflict").map_err(|error| error.to_string())?;
    let before = store
        .list_events("goal-conflict", 0)
        .map_err(|error| error.to_string())?
        .len();

    let error = store
        .update_run_goal(
            "goal-conflict",
            9,
            "revised goal",
            "explicit correction",
            RunGoalActorSource::Tui,
        )
        .err()
        .ok_or_else(|| "stale goal revision was accepted".to_string())?;
    assert!(matches!(error, StoreError::GoalConflict { .. }));
    assert_eq!(
        store
            .list_events("goal-conflict", 0)
            .map_err(|error| error.to_string())?
            .len(),
        before
    );
    Ok(())
}

#[test]
fn competing_user_resumes_have_one_cas_winner() -> Result<(), String> {
    let store = std::sync::Arc::new(fresh().map_err(|error| error.to_string())?);
    create_paused_run(&store, "race").map_err(|error| error.to_string())?;
    let snapshot = store
        .get_run_state("race")
        .map_err(|error| error.to_string())?
        .ok_or("paused run missing")?;
    let identity = TaskRunResumeIdentity::capture(&snapshot);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let mut threads = Vec::new();
    for _ in 0..2 {
        let store = store.clone();
        let identity = identity.clone();
        let barrier = barrier.clone();
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            store.resume_task_run_expected(&identity)
        }));
    }
    barrier.wait();
    let outcomes = threads
        .into_iter()
        .map(|thread| {
            thread
                .join()
                .map_err(|_| "user resume thread panicked".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
    assert_eq!(
        outcomes.iter().filter(|outcome| outcome.is_err()).count(),
        1
    );
    assert_eq!(
        store
            .get_run("race")
            .map_err(|error| error.to_string())?
            .map(|run| run.status),
        Some(TaskRunStatus::Running)
    );
    Ok(())
}

#[test]
fn resume_task_run_transitions_paused_to_running() -> Result<(), String> {
    let s = fresh().map_err(|error| error.to_string())?;
    seed_lightweight_run(&s).map_err(|error| error.to_string())?;
    // Simulate user interrupt: Running -> Paused.
    s.transition_run("r1", TaskRunStatus::Paused)
        .map_err(|error| error.to_string())?;
    let run = s
        .get_run("r1")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "resumable TaskRun missing".to_string())?;
    assert_eq!(run.status, TaskRunStatus::Paused);

    // Resume: Paused -> Running.
    let paused = s
        .get_run_state("r1")
        .map_err(|error| error.to_string())?
        .ok_or("paused state missing")?;
    let identity = TaskRunResumeIdentity::capture(&paused);
    let run = s
        .resume_task_run_expected(&identity)
        .map_err(|error| error.to_string())?;
    assert!(s.resume_task_run_expected(&identity).is_err());
    assert_eq!(run.status, TaskRunStatus::Running);

    // Event log contains the Paused and Running transitions.
    let evs = s.list_events("r1", 0).map_err(|error| error.to_string())?;
    let status_changes: Vec<_> = evs
        .iter()
        .filter(|e| e.event_type == RuntimeEventKind::RunStatusChanged)
        .collect();
    assert!(status_changes.len() >= 2);
    assert_eq!(
        last_frame_event_types(&s, "r1")?,
        [
            "run_status_changed",
            "run_pause_reason_changed",
            "run_continuation_resumed",
        ]
    );
    Ok(())
}

#[test]
fn expected_resume_and_run_turn_claim_commit_in_one_frame() -> Result<(), StoreError> {
    let store = fresh()?;
    seed_lightweight_run(&store)?;
    store.configure_run_continuation("r1", true, false, None, None)?;
    store.request_pause("r1")?;
    let expected = TaskRunResumeIdentity::capture(
        &store
            .get_run_state("r1")?
            .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?,
    );
    let before_events = store.list_events("r1", 0)?.len();
    assert!(
        store
            .resume_and_claim_run_turn_expected(
                &expected,
                "invalid-origin-turn",
                RunTurnOrigin::Continuation,
                TurnVisibility::Internal,
            )
            .is_err()
    );
    assert_eq!(store.list_events("r1", 0)?.len(), before_events);

    assert!(matches!(
        store.resume_and_claim_run_turn_expected(
            &expected,
            "resume-turn",
            RunTurnOrigin::Resume,
            TurnVisibility::Visible,
        )?,
        RunTurnClaimOutcome::Started(ref turn) if turn.turn_id == "resume-turn"
    ));
    assert_eq!(
        last_frame_event_types(&store, "r1").map_err(StoreError::InvalidPlan)?,
        [
            "run_status_changed",
            "run_pause_reason_changed",
            "run_continuation_resumed",
            "run_turn_started",
        ]
    );
    assert_eq!(
        store
            .get_run("r1")?
            .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?
            .status,
        TaskRunStatus::Running
    );
    Ok(())
}

#[test]
fn idle_long_horizon_run_accepts_pause_resume_and_cancel() -> Result<(), StoreError> {
    let store = fresh()?;
    seed_lightweight_run(&store)?;
    store.configure_run_continuation("r1", true, false, None, None)?;
    for ordinal in 1..=3 {
        let turn_id = format!("turn-{ordinal}");
        assert!(matches!(
            store.claim_run_turn(
                "r1",
                &turn_id,
                RunTurnOrigin::Continuation,
                TurnVisibility::Internal,
            )?,
            RunTurnClaimOutcome::Started(_)
        ));
        store.finish_run_turn(
            "r1",
            RunTurnCompletion {
                turn_id: &turn_id,
                status: RunTurnStatus::Ended,
                elapsed_seconds: 1,
                final_message_id: None,
                error_fingerprint: None,
            },
        )?;
    }
    assert_eq!(
        store
            .get_run_state("r1")?
            .and_then(|state| state.continuation)
            .and_then(|state| state.blocker_audit)
            .map(|audit| audit.consecutive_turns),
        Some(3)
    );

    assert!(store.request_pause("r1")?);
    let paused = store
        .get_run_state("r1")?
        .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?;
    assert_eq!(paused.run.status, TaskRunStatus::Paused);
    assert_eq!(
        paused
            .continuation
            .as_ref()
            .and_then(|state| state.pause.as_ref())
            .map(|pause| pause.reason),
        Some(RunPauseReason::User)
    );

    assert_eq!(
        store
            .resume_task_run_expected(&TaskRunResumeIdentity::capture(&paused))?
            .status,
        TaskRunStatus::Running
    );
    assert!(
        store
            .get_run_state("r1")?
            .and_then(|state| state.continuation)
            .and_then(|state| state.blocker_audit)
            .is_none()
    );
    assert!(store.request_cancel("r1")?);
    assert_eq!(
        store
            .get_run("r1")?
            .ok_or_else(|| StoreError::RunNotFound("r1".to_string()))?
            .status,
        TaskRunStatus::Cancelled
    );
    Ok(())
}

#[test]
fn cancelled_registration_drop_only_releases_in_memory_ownership() -> Result<(), StoreError> {
    let store = std::sync::Arc::new(fresh()?);
    store.create_run(
        "cancelled-driver",
        &store.active_workspace_id(),
        "conversation",
        "message",
        DomainProfile::General,
        "cancel interrupted driver",
        "",
        AttendedMode::Unattended,
    )?;
    store.transition_run("cancelled-driver", TaskRunStatus::Running)?;
    let token = echo_agent::agent::CancellationToken::new();
    let registration = store.register_run_cancellation("cancelled-driver", token.clone())?;

    token.cancel();
    drop(registration);

    let run = store
        .get_run("cancelled-driver")?
        .ok_or_else(|| StoreError::RunNotFound("cancelled-driver".to_string()))?;
    assert_eq!(run.status, TaskRunStatus::Running);
    assert!(!store.is_run_active("cancelled-driver"));
    Ok(())
}

#[test]
fn active_driver_owns_cancellation_until_drop_and_orphan_recovery() -> anyhow::Result<()> {
    use echo_agent::agent::CancellationToken;
    let directory = RuntimeRoot::new()?;
    let store = directory.open()?;
    seed_lightweight_run(&store)?;
    let token = CancellationToken::new();
    let registration = store.register_run_cancellation("r1", token.clone())?;
    assert!(store.request_cancel("r1")?);
    assert!(token.is_cancelled());
    assert!(store.is_run_active("r1"));
    assert_eq!(
        store.get_run("r1")?.map(|run| run.status),
        Some(TaskRunStatus::Running)
    );
    drop(registration);
    assert!(!store.is_run_active("r1"));
    assert_eq!(
        store.get_run("r1")?.map(|run| run.status),
        Some(TaskRunStatus::Running)
    );
    drop(store);
    let reopened = directory.open()?;
    assert_eq!(reopened.recover_incomplete()?, 1);
    assert_eq!(
        reopened.get_run("r1")?.map(|run| run.status),
        Some(TaskRunStatus::Interrupted)
    );
    assert_eq!(reopened.recover_incomplete()?, 0);
    Ok(())
}

#[test]
fn indexed_visible_lookup_preserves_scope_and_rejects_corrupt_goal_or_visibility()
-> anyhow::Result<()> {
    use echo_agent::error::ReactError;
    use echo_agent_app_core::api::tasks::task_runtime::TaskRunExecutionProfile;
    let store = fresh()?;
    let workspace = store.active_workspace_id();
    let db = store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("no database"))?;
    for (id, conversation, profile) in [
        ("visible", "thread", TaskRunExecutionProfile::long_running()),
        (
            "hidden",
            "thread",
            TaskRunExecutionProfile::conversation_turn(),
        ),
        (
            "unrelated",
            "other",
            TaskRunExecutionProfile::long_running(),
        ),
    ] {
        store.create_run_with_profile(
            id,
            &workspace,
            conversation,
            "root",
            DomainProfile::General,
            "original goal",
            "agent_autonomous",
            AttendedMode::Attended,
            profile,
        )?;
    }
    let edit = |sql: &'static str| {
        db.transaction_blocking(None, |tx| {
            let n = tx
                .execute(sql, [])
                .map_err(|e| ReactError::Other(e.to_string()))?;
            assert_eq!(n, 1);
            Ok(())
        })
    };
    edit(
        "UPDATE echo_product_task_run SET payload_content_id=(SELECT payload_content_id FROM echo_product_task_run WHERE run_id='visible') WHERE run_id='unrelated'",
    )?;
    assert!(store.latest_task_ui_run_for_conversation("other").is_err());
    assert_eq!(
        store
            .latest_task_ui_run_for_conversation("thread")?
            .map(|run| run.run_id),
        Some("visible".to_owned())
    );
    edit("UPDATE echo_product_task_run SET visible_in_task_ui=1 WHERE run_id='hidden'")?;
    assert!(store.latest_task_ui_run_for_conversation("thread").is_err());
    edit("UPDATE echo_product_task_run SET visible_in_task_ui=0 WHERE run_id='hidden'")?;
    edit("DELETE FROM echo_product_task_goal WHERE run_id='visible'")?;
    assert!(store.latest_task_ui_run_for_conversation("thread").is_err());
    assert!(
        store
            .query_task_runs_page("current", &[], 20, None)
            .is_err()
    );
    Ok(())
}
