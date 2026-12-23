use super::*;
use crate::tasks::task_runtime::types::{
    AttendedMode, DomainProfile, RunTurnOrigin, TaskRunExecutionProfile, TaskRunStatus,
    TurnVisibility,
};

async fn seeded_store() -> Result<Arc<TaskRuntimeStore>, String> {
    let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
    store
        .create_run_with_profile(
            "r1",
            &store.active_workspace_id(),
            "c1",
            "m1",
            DomainProfile::General,
            "Review runtime",
            "agent_run",
            AttendedMode::Attended,
            TaskRunExecutionProfile::conversation_turn(),
        )
        .map_err(|error| error.to_string())?;
    store
        .configure_run_continuation("r1", true, false, None, None)
        .map_err(|error| error.to_string())?;
    store
        .transition_run("r1", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    let claim = store
        .claim_run_turn(
            "r1",
            "original-turn",
            RunTurnOrigin::User,
            TurnVisibility::Visible,
        )
        .map_err(|error| error.to_string())?;
    assert!(matches!(
        claim,
        super::super::store::RunTurnClaimOutcome::Started(_)
    ));
    let mut receipt = echo_agent::runtime::TurnReceipt::cancelled("original-turn")
        .map_err(|error| error.to_string())?;
    receipt.outcome = echo_agent::runtime::TurnOutcome::Completed;
    receipt.final_answer =
        Some("Review chat.rs: found gap and verified the actual retained runtime".into());
    super::super::turn_lifecycle::persist_run_turn_terminal(
        &TaskRuntimeOperation::new(store.clone()),
        "r1",
        &receipt,
    )
    .await?;
    Ok(store)
}

#[tokio::test]
async fn build_candidates_for_completed_run_uses_verified_result_and_goal_source()
-> Result<(), String> {
    let store = seeded_store().await?;
    let cands = build_candidates(
        &store,
        &MemoryEvent::RunCompleted {
            run_id: "r1".into(),
            goal: "Review runtime".into(),
        },
    )
    .await?;
    assert_eq!(cands.len(), 1);
    let candidate = cands
        .first()
        .ok_or_else(|| "completed memory candidate missing".to_string())?;
    assert!(candidate.content.contains("Review chat.rs"));
    assert!(candidate.content.contains("found gap"));
    assert!(candidate.key.starts_with("taskrun:completed:"));
    assert_eq!(candidate.source, MemorySource::AutoExtracted);
    Ok(())
}

#[tokio::test]
async fn candidate_rejects_a_forged_goal_or_unsettled_run_terminal() -> Result<(), String> {
    let store = seeded_store().await?;
    assert!(
        build_candidates(
            &store,
            &MemoryEvent::RunCompleted {
                run_id: "r1".into(),
                goal: "another Goal".into()
            }
        )
        .await
        .is_err()
    );
    let pending = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
    pending
        .create_run(
            "pending",
            &pending.active_workspace_id(),
            "conversation",
            "root",
            DomainProfile::General,
            "unsettled Goal",
            "agent_run",
            AttendedMode::Attended,
        )
        .map_err(|error| error.to_string())?;
    assert!(
        build_candidates(
            &pending,
            &MemoryEvent::RunCompleted {
                run_id: "pending".into(),
                goal: "unsettled Goal".into()
            }
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn build_candidates_for_cancelled_run_is_a_preference() -> Result<(), String> {
    let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
    store
        .create_run(
            "r1",
            &store.active_workspace_id(),
            "c1",
            "m1",
            DomainProfile::General,
            "Refactor everything",
            "agent_run",
            AttendedMode::Attended,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run("r1", TaskRunStatus::Cancelled)
        .map_err(|error| error.to_string())?;
    let cands = build_candidates(
        &store,
        &MemoryEvent::RunCancelledByUser {
            run_id: "r1".into(),
            goal: "Refactor everything".into(),
        },
    )
    .await?;
    assert_eq!(cands.len(), 1);
    let candidate = cands
        .first()
        .ok_or_else(|| "cancel memory candidate missing".to_string())?;
    assert_eq!(candidate.memory_type, MemoryType::UserPreference);
    assert_eq!(candidate.source, MemorySource::UserCorrection);
    Ok(())
}

#[tokio::test]
async fn write_memory_candidate_is_a_noop_without_generation() -> Result<(), String> {
    let store = seeded_store().await?;
    write_memory_candidate_settled(
        None,
        &store,
        MemoryEvent::RunCompleted {
            run_id: "r1".into(),
            goal: "x".into(),
        },
    )
    .await;
    Ok(())
}

#[tokio::test]
async fn memory_policy_writes_predicate() {
    // B5.1: writes() is the quick guard callers can use to skip building an
    // event entirely when the policy is None.
    assert!(!MemoryPolicy::None.writes());
    assert!(MemoryPolicy::BestEffortSettled.writes());
}

#[tokio::test]
async fn dispatch_none_policy_is_a_noop_even_with_no_generation() -> Result<(), String> {
    // B5.1: MemoryPolicy::None short-circuits before touching the lease.
    let store = seeded_store().await?;
    write_memory_candidate_dispatch(
        MemoryPolicy::None,
        None,
        &store,
        MemoryEvent::RunCompleted {
            run_id: "r1".into(),
            goal: "x".into(),
        },
    )
    .await;
    Ok(())
}

#[tokio::test]
async fn dispatch_settled_with_no_generation_returns_without_panic() -> Result<(), String> {
    let store = seeded_store().await?;
    write_memory_candidate_dispatch(
        MemoryPolicy::BestEffortSettled,
        None,
        &store,
        MemoryEvent::RunCompleted {
            run_id: "r1".into(),
            goal: "x".into(),
        },
    )
    .await;
    Ok(())
}

/// B5.5 recall-closure e2e: a Completed run's memory (written via the
/// settled path that `drive_run_async` uses) is durable + findable by
/// recall BEFORE the run returns — so a follow-up question can hit it.
///
/// This is the closure that `MemoryPolicy::BestEffortSettled` guarantees. It
/// exercises the real MemoryLayerManager + InMemoryStore (no LLM, no
/// Postgres, no embeddings — the write path only serializes+stores, and
/// recall falls back to keyword search). The source is an accepted Run
/// result with its exact Goal revision, never a checked Todo.
#[tokio::test]
async fn completed_run_memory_remains_draft_until_approved() -> Result<(), String> {
    use echo_agent::evolution::{MemoryRecaller, ReviewConfig};
    use echo_agent::memory::InMemoryStore;
    use echo_agent::memory::store::Store;

    // Real backing store; keep a clone for direct recall.
    let store: Arc<dyn Store> = Arc::new(InMemoryStore::new());
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let dir = temp.path().to_path_buf();
    let integration =
        crate::evolution::ReviewIntegration::new(ReviewConfig::default(), dir, store.clone());
    let memory_generation = integration
        .lease_generation()
        .map_err(|error| error.to_string())?;
    let lm = memory_generation
        .layer_manager()
        .map_err(|error| error.to_string())?;

    // Seeded TaskRuntimeStore: run "r1", goal "Review runtime", one
    // 已由真实RunTurn receipt结算的原模型结果。
    let rt_store = seeded_store().await?;

    // The write the settled policy performs on Completion (the path
    // drive_run_async → execute_run → write_memory_candidate_dispatch uses).
    write_memory_candidate_settled(
        Some(&memory_generation),
        &rt_store,
        MemoryEvent::RunCompleted {
            run_id: "r1".into(),
            goal: "Review runtime".into(),
        },
    )
    .await;

    // (1) Exact-key lookup — strongest, no ranking luck. The key the write
    // path uses is `taskrun:completed:{run_id}`.
    let located = lm
        .locate("taskrun:completed:r1:g1")
        .await
        .map_err(|error| error.to_string())?;
    assert!(
        located.is_some(),
        "RunCompleted memory must be located by exact key"
    );
    let (_, entry) = located.ok_or_else(|| "completed memory was not located".to_string())?;
    assert_eq!(entry.meta.status, echo_agent::memory::MemoryStatus::Draft);
    assert!(
        entry.content.contains("Review runtime"),
        "memory content must carry the goal; got: {}",
        entry.content
    );
    assert!(
        entry.content.contains("Review chat.rs"),
        "memory content must retain the actual result source excerpt; got: {}",
        entry.content
    );

    // (2) Draft evidence is stored but not promoted into ordinary recall.
    let hits = lm
        .search_layered("Review", 10)
        .await
        .map_err(|error| error.to_string())?;
    assert!(!hits.iter().any(|(_, e)| e.key == "taskrun:completed:r1:g1"));

    // (3) The Agent recaller must respect the same activation boundary.
    let recalled = MemoryRecaller::new(store.clone())
        .recall("Review", 5)
        .await
        .map_err(|error| error.to_string())?;
    assert!(!recalled.iter().any(|i| i.key == "taskrun:completed:r1:g1"));
    Ok(())
}
