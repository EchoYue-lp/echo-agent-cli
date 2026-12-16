//! Memory bridge — sinks TaskRuntime completion events into long-term memory.
//!
//! Per the plan (§984-1017): all long-term memory writes must go through the
//! single chokepoint `MemoryLayerManager::write_memory`. This module turns
//! run lifecycle events into memory candidates and writes them through
//! that API. The retained `ReviewGenerationLease` returns the generation's
//! shared manager and settles its hot-memory projection after each successful
//! mutation batch, so no caller can pair a manager with the wrong generation.
//!
//! What gets written:
//! - 完成的Run及原结果来源 → 待审的完成记忆候选
//! - run cancelled by user → a preference memory (what the user rejected)
//!
//! Writes are best-effort: a memory failure must never break a run. Every
//! call logs and swallows the error.

use std::sync::Arc;

use echo_agent::prelude::{MemoryMeta, MemorySource, MemoryType};

use super::executor::TaskRuntimeOperation;
use super::store::TaskRuntimeStore;

/// 运行终态候选的写入策略；内存失败不改业务终态，也不创建游离后台写任务。
/// `None`由入口明确禁用；`BestEffortSettled`在原generation lease下等候写入结算。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MemoryPolicy {
    /// Never write a memory candidate for this run.
    None,
    /// (Default) Await best-effort memory IO before the driver settles.
    #[default]
    BestEffortSettled,
}

impl MemoryPolicy {
    /// True when this policy actually writes anything (i.e. not `None`).
    pub fn writes(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// The set of events that may produce a memory candidate. Modeled as a small
/// enum rather than reusing `RuntimeEventKind` because only a few kinds are
/// memory-worthy and we want explicit, reviewable rules.
#[derive(Debug, Clone)]
pub enum MemoryEvent {
    /// A run finished successfully — record what was accomplished.
    RunCompleted { run_id: String, goal: String },
    /// The user cancelled a run — record their rejection as a preference.
    RunCancelledByUser { run_id: String, goal: String },
}

/// Await a memory candidate through the canonical `MemoryLayerManager` while
/// the caller's generation receipt remains alive. This is best-effort: write
/// failures are logged and swallowed, so memory cannot replace the TaskRun's
/// business terminal outcome.
pub async fn write_memory_candidate_settled(
    memory_generation: Option<&crate::evolution::ReviewGenerationLease>,
    store: &Arc<TaskRuntimeStore>,
    event: MemoryEvent,
) {
    let Some(memory_generation) = memory_generation else {
        tracing::debug!(event = ?event, "memory generation unavailable; skipping settled memory write");
        return;
    };
    let layer_manager = match memory_generation.layer_manager() {
        Ok(manager) => manager,
        Err(error) => {
            tracing::warn!(%error, "generation-bound memory manager unavailable");
            return;
        }
    };
    write_memory_candidate_inner(&layer_manager, memory_generation, store, event).await;
}

/// Dispatch a memory candidate write according to [`MemoryPolicy`] (B5.1).
/// Used by the original run driver's terminal branches so each caller's delivery
/// guarantee is honored from one place:
/// - `None` → no write (return immediately).
/// - `BestEffortSettled` → await IO, while swallowing/logging memory errors.
///
/// A missing generation lease short-circuits to a no-op regardless of policy.
/// The manager is always resolved from that lease.
pub async fn write_memory_candidate_dispatch(
    policy: MemoryPolicy,
    memory_generation: Option<&crate::evolution::ReviewGenerationLease>,
    store: &Arc<TaskRuntimeStore>,
    event: MemoryEvent,
) {
    match policy {
        MemoryPolicy::None => {}
        MemoryPolicy::BestEffortSettled => {
            write_memory_candidate_settled(memory_generation, store, event).await;
        }
    }
}

async fn write_memory_candidate_inner(
    layer_manager: &echo_agent::evolution::MemoryLayerManager,
    memory_generation: &crate::evolution::ReviewGenerationLease,
    store: &Arc<TaskRuntimeStore>,
    event: MemoryEvent,
) {
    let candidates = match build_candidates(store, &event).await {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(%error, "TaskRuntime memory candidate context unavailable");
            return;
        }
    };
    let mut mutated = false;
    for candidate in candidates {
        let category = candidate.category.clone();
        let meta = MemoryMeta::new(candidate.memory_type, candidate.source, candidate.category)
            .with_confidence(candidate.confidence);

        match layer_manager
            .write_memory(&candidate.key, &candidate.content, meta)
            .await
        {
            Ok(_) => {
                mutated = true;
                tracing::info!(
                    key = %candidate.key,
                    category = %category,
                    "memory candidate written from TaskRuntime event"
                );
            }
            Err(e) => {
                tracing::warn!(
                    key = %candidate.key,
                    error = %e,
                    "memory write failed (non-fatal); skipping"
                );
            }
        }
    }
    if mutated {
        let receipt = memory_generation.settle_hot_memory_projection().await;
        if matches!(
            receipt.status,
            crate::evolution::review_integration::MemoryProjectionSettlementStatus::Degraded
        ) {
            tracing::warn!(
                authority_scope = %receipt.authority_scope,
                workspace_generation = %receipt.workspace_generation,
                revision = receipt.revision,
                status = ?receipt.status,
                pending_revision = ?receipt.pending_revision,
                error = ?receipt.error,
                "hot-memory projection settlement degraded"
            );
        }
    }
}

struct MemoryCandidate {
    key: String,
    content: String,
    memory_type: MemoryType,
    source: MemorySource,
    category: String,
    confidence: f32,
}

/// Build one or more memory candidates from an event. Pulls extra context
/// 从原SQL当前Run和直接结果构建候选，不从Todo或事件文字推导运行成功。
async fn build_candidates(
    store: &Arc<TaskRuntimeStore>,
    event: &MemoryEvent,
) -> Result<Vec<MemoryCandidate>, String> {
    let (run_id, expected_goal, completed) = match event {
        MemoryEvent::RunCompleted { run_id, goal } => (run_id.clone(), goal.clone(), true),
        MemoryEvent::RunCancelledByUser { run_id, goal } => (run_id.clone(), goal.clone(), false),
    };
    let snapshot = TaskRuntimeOperation::new(store.clone())
        .run_store("load actual run memory provenance", move |store| {
            let run = store.get_run(&run_id)?.ok_or_else(|| super::store::StoreError::RunNotFound(run_id.clone()))?;
            if run.goal != expected_goal || run.goal_sha256 != super::types::task_goal_sha256(&run.goal) {
                return Err(super::store::StoreError::InvalidPlan("memory candidate belongs to another current Goal revision".into()));
            }
            let expected = if completed {super::types::TaskRunStatus::Completed} else {super::types::TaskRunStatus::Cancelled};
            if run.status != expected {
                return Err(super::store::StoreError::InvalidPlan("memory candidate event does not match the actual Run terminal".into()));
            }
            let database = store.sqlite_database().ok_or_else(|| super::store::StoreError::InvalidPlan("memory source lost its original SQL owner".into()))?;
            let source = serde_json::json!({"database_id":database.database_id(),
                "scope_id":run.workspace_id,"product_data_generation":database.product_data_generation(),
                "run_id":run.run_id,"goal_revision":run.goal_revision,"goal_sha256":run.goal_sha256});
            let result = if completed {
                let result = store.direct_run_result(&run_id)?.ok_or_else(|| super::store::StoreError::InvalidPlan("completed run memory has no original result source".into()))?;
                if result.run_id != run_id || result.status != super::types::RunTurnStatus::Ended {
                    return Err(super::store::StoreError::InvalidPlan("completed run memory has an unsuccessful result source".into()));
                }
                Some(result)
            } else {None};
            Ok((run,source,result))
        }).await.map_err(|error|error.to_string())?;
    let (run, source, result) = snapshot;
    let (category, memory_type, source_type, body, confidence) = match result {
        Some(result) => {
            let Some(answer) = result
                .final_answer
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            else {
                return Ok(Vec::new());
            };
            let excerpt = answer.chars().take(2_600).collect::<String>();
            (
                "task_completion",
                MemoryType::ArchitectureDecision,
                MemorySource::AutoExtracted,
                format!(
                    "Run由主Agent判定完成。\nGoal: {}\nSource: {}\nRole: coordinator\nTurn: {}\nMessage: {:?}\nAgent result excerpt{}:\n{}",
                    run.goal,
                    source,
                    result.turn_id,
                    result.final_message_id,
                    if answer.chars().count() > 2_600 {
                        " (bounded; original result remains authoritative)"
                    } else {
                        ""
                    },
                    excerpt
                ),
                0.8,
            )
        }
        None => (
            "user_rejection",
            MemoryType::UserPreference,
            MemorySource::UserCorrection,
            format!(
                "Run已取消。\nGoal: {}\nSource: {}\nRole: coordinator\n取消事实仅供候选审核，不单独证明长期用户偏好，也不表示Goal完成。",
                run.goal, source
            ),
            0.6,
        ),
    };
    Ok(vec![MemoryCandidate {
        key: format!(
            "taskrun:{}:{}:g{}",
            if completed { "completed" } else { "cancelled" },
            run.run_id,
            run.goal_revision
        ),
        content: body,
        memory_type,
        source: source_type,
        category: category.into(),
        confidence,
    }])
}

#[cfg(test)]
mod tests {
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
        let pending =
            Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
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
}
