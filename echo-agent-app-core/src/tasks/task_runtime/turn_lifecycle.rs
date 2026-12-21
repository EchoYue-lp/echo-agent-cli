//! Canonical EKO lifecycle for one finite primary-Agent RunTurn.
//!
//! Framework `AgentTurnDriver` owns the stream and typed terminal. This module
//! persists that terminal once, then applies EKO continuation, provider retry,
//! budget, cancellation, and physical-work settlement policy for every caller.

use std::sync::Arc;

use echo_agent::runtime::{TurnOutcome, TurnReceipt};

use super::executor::{ExecEvent, ExecSink, TaskRuntimeOperation};
use super::store::{
    ProviderRetryDisposition, RunDriverFailure, RunTurnCompletion, TaskRuntimeStore,
};
use super::types::{RunPauseReason, RunTurnStatus, RuntimeEventKind, TaskRunStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunTurnDecision {
    Stop,
    Continue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreDriverRejection {
    Shutdown,
    Cancelled,
    Admission,
}

pub(crate) struct PersistedRunTurn {
    continuation: super::types::RunContinuationState,
    error_fingerprint: Option<String>,
}

pub(crate) async fn persist_run_turn_terminal(
    blocking: &TaskRuntimeOperation,
    run_id: &str,
    terminal: &TurnReceipt,
) -> Result<PersistedRunTurn, String> {
    persist_run_turn_terminal_inner(blocking, run_id, terminal, true).await
}

async fn persist_run_turn_terminal_inner(
    blocking: &TaskRuntimeOperation,
    run_id: &str,
    terminal: &TurnReceipt,
    observed_result: bool,
) -> Result<PersistedRunTurn, String> {
    let (status, error_fingerprint) = match &terminal.outcome {
        TurnOutcome::Completed => (RunTurnStatus::Ended, None),
        TurnOutcome::Cancelled => (RunTurnStatus::Cancelled, Some("cancelled".to_string())),
        TurnOutcome::Failed(failure) => (
            RunTurnStatus::Failed,
            Some(agent_failure_fingerprint(failure)),
        ),
    };
    let agent_failure = match &terminal.outcome {
        TurnOutcome::Failed(failure) => Some(failure.clone()),
        TurnOutcome::Completed | TurnOutcome::Cancelled => None,
    };
    let run_id = run_id.to_string();
    let turn_id = terminal.turn_id.to_string();
    let elapsed_seconds = terminal
        .elapsed
        .as_secs()
        .saturating_add(u64::from(terminal.elapsed.subsec_nanos() > 0));
    let final_message_id = terminal.final_message_id.as_ref().map(ToString::to_string);
    let final_answer = terminal.final_answer.clone();
    let persisted_fingerprint = error_fingerprint.clone();
    let continuation = blocking
        .run_store("persist RunTurn terminal", move |store| {
            store.finish_run_turn_with_result(
                &run_id,
                RunTurnCompletion {
                    turn_id: &turn_id,
                    status,
                    elapsed_seconds,
                    final_message_id: final_message_id.as_deref(),
                    error_fingerprint: persisted_fingerprint.as_deref(),
                },
                agent_failure.as_ref(),
                observed_result.then_some(final_answer.as_deref()),
            )
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok(PersistedRunTurn {
        continuation,
        error_fingerprint,
    })
}

fn decide_after_persisted_run_turn_sync(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    terminal: &TurnReceipt,
    persisted: PersistedRunTurn,
    trace_sink: Option<&ExecSink>,
) -> Result<RunTurnDecision, String> {
    let run = store
        .get_run(run_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("TaskRun disappeared while finishing RunTurn: {run_id}"))?;
    if run.status == TaskRunStatus::Cancelled && matches!(terminal.outcome, TurnOutcome::Cancelled)
    {
        store
            .stop_owned_command_cells(run_id)
            .map_err(|error| error.to_string())?;
    }
    if persisted.continuation.enabled && !store.is_run_driver_admission_open() {
        if run.status == TaskRunStatus::Running {
            let _paused = store
                .request_pause_with_reason(
                    run_id,
                    RunPauseReason::BootRecovery,
                    Some("application shutdown interrupted an active continuation turn"),
                )
                .map_err(|error| error.to_string())?;
        }
        return Ok(RunTurnDecision::Stop);
    }
    if let TurnOutcome::Failed(failure) = &terminal.outcome
        && failure.retryable
        && failure.category == echo_agent::error::AgentFailureCategory::Llm
    {
        let fingerprint = persisted
            .error_fingerprint
            .as_deref()
            .ok_or_else(|| "typed provider failure lost its stable fingerprint".to_string())?;
        return store
            .schedule_provider_retry(run_id, fingerprint)
            .map(|disposition| match disposition {
                ProviderRetryDisposition::Scheduled(_) => RunTurnDecision::Continue,
                ProviderRetryDisposition::Exhausted(_) => RunTurnDecision::Stop,
            })
            .map_err(|error| error.to_string());
    }
    if run.status == TaskRunStatus::Completed && matches!(terminal.outcome, TurnOutcome::Completed)
    {
        if let Some(trace_sink) = trace_sink {
            trace_sink(ExecEvent::run(
                run.workspace_id,
                run.conversation_id,
                run_id.to_string(),
                RuntimeEventKind::RunCompleted,
                serde_json::json!({ "status": "completed" }),
            ));
        }
        return Ok(RunTurnDecision::Stop);
    }
    if run.status != TaskRunStatus::Running {
        return Ok(RunTurnDecision::Stop);
    }

    match &terminal.outcome {
        TurnOutcome::Cancelled => {
            store
                .transition_run(run_id, TaskRunStatus::Cancelled)
                .map_err(|error| error.to_string())?;
            store
                .stop_owned_command_cells(run_id)
                .map_err(|error| error.to_string())?;
            if let Some(trace_sink) = trace_sink {
                trace_sink(ExecEvent::run(
                    run.workspace_id.clone(),
                    run.conversation_id.clone(),
                    run_id.to_string(),
                    RuntimeEventKind::RunCancelled,
                    serde_json::json!({ "status": "cancelled" }),
                ));
            }
            return Ok(RunTurnDecision::Stop);
        }
        TurnOutcome::Failed(failure) => {
            if failure.retryable || super::compact_context::is_required_context_unavailable(failure)
            {
                let _paused = store
                    .request_pause_with_reason(
                        run_id,
                        RunPauseReason::NeedsInput,
                        Some(&failure.message),
                    )
                    .map_err(|error| error.to_string())?;
            } else {
                store
                    .transition_run(run_id, TaskRunStatus::Failed)
                    .map_err(|error| error.to_string())?;
            }
            return Ok(RunTurnDecision::Stop);
        }
        TurnOutcome::Completed => {}
    }

    if persisted
        .continuation
        .token_budget
        .is_some_and(|budget| persisted.continuation.tokens_used >= budget)
    {
        let _paused = store
            .request_pause_with_reason(
                run_id,
                RunPauseReason::TokenBudget,
                Some("the configured long-horizon token budget was exhausted"),
            )
            .map_err(|error| error.to_string())?;
        return Ok(RunTurnDecision::Stop);
    }
    if persisted
        .continuation
        .time_budget_seconds
        .is_some_and(|budget| persisted.continuation.time_used_seconds >= budget)
    {
        let _paused = store
            .request_pause_with_reason(
                run_id,
                RunPauseReason::TimeBudget,
                Some("the configured long-horizon time budget was exhausted"),
            )
            .map_err(|error| error.to_string())?;
        return Ok(RunTurnDecision::Stop);
    }
    let active_cells = store
        .defer_continuation_for_active_cells(run_id)
        .map_err(|error| error.to_string())?;
    if active_cells > 0 {
        tracing::info!(
            run_id,
            active_cells,
            "long-horizon continuation deferred until background cells settle"
        );
        return Ok(RunTurnDecision::Continue);
    }
    if persisted
        .continuation
        .blocker_audit
        .as_ref()
        .is_some_and(|audit| audit.consecutive_turns >= 3)
    {
        let _paused = store
            .request_pause_with_reason(
                run_id,
                RunPauseReason::RepeatedBlocker,
                Some("three consecutive RunTurns ended without TaskRuntime progress"),
            )
            .map_err(|error| error.to_string())?;
        return Ok(RunTurnDecision::Stop);
    }
    if persisted.continuation.enabled && !persisted.continuation.deferred {
        return Ok(RunTurnDecision::Continue);
    }

    let has_unsettled_work = !store
        .active_invocations_settled(run_id)
        .map_err(|error| error.to_string())?
        || !store
            .active_tool_boundaries(run_id)
            .map_err(|error| error.to_string())?
            .is_empty()
        || store
            .list_background_cells(run_id)
            .map_err(|error| error.to_string())?
            .iter()
            .any(super::types::BackgroundCellState::is_active)
        || !store
            .list_recovery_blockers(run_id)
            .map_err(|error| error.to_string())?
            .is_empty();
    if has_unsettled_work {
        store
            .request_pause_with_reason(
                run_id,
                RunPauseReason::NeedsInput,
                Some("the main Agent turn ended while physical work remains unsettled"),
            )
            .map_err(|error| error.to_string())?;
        return Ok(RunTurnDecision::Stop);
    }
    store
        .request_pause_with_reason(
            run_id,
            RunPauseReason::NeedsInput,
            Some("the main Agent turn ended without an accepted direct result"),
        )
        .map_err(|error| error.to_string())?;
    Ok(RunTurnDecision::Stop)
}

pub(crate) async fn decide_after_persisted_run_turn(
    blocking: &TaskRuntimeOperation,
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    terminal: &TurnReceipt,
    persisted: PersistedRunTurn,
    trace_sink: Option<&ExecSink>,
) -> Result<RunTurnDecision, String> {
    let run_id = run_id.to_string();
    let owned_terminal = terminal.clone();
    let trace_sink = trace_sink.cloned();
    let store = Arc::clone(store);
    blocking
        .run_owned("decide after persisted RunTurn", move || {
            decide_after_persisted_run_turn_sync(
                &store,
                &run_id,
                &owned_terminal,
                persisted,
                trace_sink.as_ref(),
            )
            .map_err(super::store::StoreError::InvalidPlan)
        })
        .await
        .map_err(|error| error.to_string())
}

pub(crate) async fn finalize_run_turn(
    blocking: &TaskRuntimeOperation,
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    terminal: &TurnReceipt,
    trace_sink: Option<&ExecSink>,
) -> Result<RunTurnDecision, String> {
    let persisted = persist_run_turn_terminal(blocking, run_id, terminal).await?;
    decide_after_persisted_run_turn(blocking, store, run_id, terminal, persisted, trace_sink).await
}

/// 三条已主张 Turn 的入口共用的结算结果。`Observation` 不写任何持久事实，
/// 调用方必须原样返回 observation；`Settled` 表示 terminal 已写且 decision 已算。
#[derive(Debug)]
pub(crate) enum TurnSettlementOutcome {
    Settled {
        receipt: Box<TurnReceipt>,
        decision: RunTurnDecision,
    },
    Observation(RunDriverFailure),
}

/// `AgentTurnDriver` 返回值到唯一 `turn_lifecycle` 写入口的适配。
///
/// - `Ok(receipt)`：保留 typed `Completed/Cancelled/Failed`；
/// - `Err(observation)`：`ExecutionNotSettled` 等未知尾流不落 terminal；
/// - non-observation `Err`：只在已主张 RunTurn 上归一为一次 `Failed` receipt，
///   不按取消 token 猜 `Cancelled`（取消请求不是取消终态）。
///
/// 内部只调用既有 `finalize_run_turn`，不复制 pause/retry/continuation 判定。
pub(crate) async fn settle_driver_result(
    blocking: &TaskRuntimeOperation,
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    turn_id: &str,
    result: Result<TurnReceipt, RunDriverFailure>,
    trace_sink: Option<&ExecSink>,
) -> Result<TurnSettlementOutcome, String> {
    let receipt = match result {
        Ok(receipt) => receipt,
        Err(error) if error.is_observation() => {
            return Ok(TurnSettlementOutcome::Observation(error));
        }
        Err(error) => TurnReceipt::failed(
            turn_id,
            echo_agent::error::AgentFailure::message("turn_driver", error.to_string()),
        )
        .map_err(|failure| failure.to_string())?,
    };
    let decision = finalize_run_turn(blocking, store, run_id, &receipt, trace_sink).await?;
    Ok(TurnSettlementOutcome::Settled {
        receipt: Box::new(receipt),
        decision,
    })
}

pub(crate) async fn reject_before_driver_start(
    blocking: &TaskRuntimeOperation,
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    turn_id: &str,
    detail: &str,
    rejection: PreDriverRejection,
) -> Result<(), String> {
    let terminal = match rejection {
        PreDriverRejection::Cancelled => TurnReceipt::cancelled(turn_id),
        PreDriverRejection::Shutdown => TurnReceipt::failed(
            turn_id,
            echo_agent::error::AgentFailure::message("runtime_shutdown", detail),
        ),
        PreDriverRejection::Admission => TurnReceipt::failed(
            turn_id,
            echo_agent::error::AgentFailure::message("continuation_admission", detail),
        ),
    };
    let terminal = terminal.map_err(|error| error.to_string())?;
    // No driver ran: retain the existing shutdown/admission pause contract,
    // without manufacturing a direct result or a failed Goal from rejection.
    persist_run_turn_terminal_inner(blocking, run_id, &terminal, false).await?;

    let run_id = run_id.to_string();
    let cleanup_run_id = run_id.clone();
    let detail = detail.to_string();
    blocking
        .run_store("settle pre-driver rejection", move |store| {
            let run_is_running = store
                .get_run(&run_id)?
                .is_some_and(|run| run.status == TaskRunStatus::Running);
            if !run_is_running {
                return Ok(());
            }
            match rejection {
                PreDriverRejection::Shutdown => store
                    .request_pause_with_reason(
                        &run_id,
                        RunPauseReason::BootRecovery,
                        Some("application shutdown interrupted pre-driver admission"),
                    )
                    .map(|_| ()),
                PreDriverRejection::Cancelled => {
                    store.transition_run(&run_id, TaskRunStatus::Cancelled)?;
                    store.stop_owned_command_cells(&run_id).map(|_| ())
                }
                PreDriverRejection::Admission => store
                    .request_pause_with_reason(&run_id, RunPauseReason::NeedsInput, Some(&detail))
                    .map(|_| ()),
            }
        })
        .await
        .map_err(|error| error.to_string())?;
    if rejection == PreDriverRejection::Cancelled {
        super::continuation::clear_launcher(store, &cleanup_run_id);
    }
    Ok(())
}

pub(crate) fn agent_failure_fingerprint(failure: &echo_agent::error::AgentFailure) -> String {
    let typed_identity = format!(
        "{:?}|{:?}|{}|{}",
        failure.category,
        failure.terminal_kind,
        failure.code,
        failure
            .http_status
            .map(|status| status.to_string())
            .unwrap_or_else(|| "none".to_string())
    );
    super::task_goal_sha256(&typed_identity)
}
