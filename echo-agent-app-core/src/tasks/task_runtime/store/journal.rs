// Canonical TaskRuntime owner over current SQLite business rows. Necessary
// event history is written with the same transaction and never rebuilds current
// state. The retired file adapter is compiled only for isolated mechanism tests.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use echo_agent::state::journal::{CheckpointApplyStatus, JournalDurabilityStatus};
use sha2::{Digest, Sha256};

use super::history_projection::HistoryProjectionApplyStatus;
use super::run_authority::RuntimeJournalEvent;
use super::types::*;

/// Error returned by store operations. Kept separate from `anyhow::Error`
/// so callers can distinguish invariant violations (e.g. illegal status
/// transition) from infrastructure failures.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("run not found: {0}")]
    RunNotFound(String),
    #[error("illegal transition {from} -> {to} for run {run_id}")]
    IllegalTransition {
        run_id: String,
        from: String,
        to: String,
    },
    #[error("lock poisoned")]
    LockPoisoned,
    #[error(
        "task runtime workspace transition admission is busy ({active_operations} active operations)"
    )]
    WorkspaceTransitionBusy { active_operations: usize },
    #[error(transparent)]
    React(#[from] echo_agent::error::ReactError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid plan: {0}")]
    InvalidPlan(String),
    #[error("goal revision conflict for run {run_id}: expected {expected}, current {current}")]
    GoalConflict {
        run_id: String,
        expected: u64,
        current: u64,
    },
    #[error("goal update rejected for run {run_id}: {reason}")]
    GoalUpdateRejected { run_id: String, reason: String },
    #[error("requirement skip rejected for run {run_id}: {reason}")]
    RequirementSkipRejected { run_id: String, reason: String },
    #[error("file shadow: {0}")]
    Shadow(#[from] super::file_shadow::ShadowError),
    #[error("run {run_id} has unresolved recovery barriers: {details}")]
    RecoveryBlocked { run_id: String, details: String },
    #[error("exact resume outcome is unknown for run {run_id}: {details}")]
    ResumeOutcomeUnknown { run_id: String, details: String },
    #[error("conversation {conversation_id} still has active task runs: {run_ids:?}")]
    ConversationHasActiveRuns {
        conversation_id: String,
        run_ids: Vec<String>,
    },
}

/// Bounded journal query used by application adapters that must not
/// materialize a TaskRun's complete event history. Empty `event_types` means
/// all event kinds; `execution_id` binds the query to one Subagent attempt.
#[derive(Debug, Clone)]
pub struct RuntimeEventQuery {
    pub after_sequence: i64,
    pub limit: usize,
    pub execution_id: Option<String>,
    pub event_types: Vec<RuntimeEventKind>,
}

impl RuntimeEventQuery {
    pub fn new(after_sequence: i64, limit: usize) -> Self {
        Self {
            after_sequence,
            limit,
            execution_id: None,
            event_types: Vec::new(),
        }
    }

    pub fn for_execution(mut self, execution_id: impl Into<String>) -> Self {
        self.execution_id = Some(execution_id.into());
        self
    }

    pub fn with_event_types(mut self, event_types: Vec<RuntimeEventKind>) -> Self {
        self.event_types = event_types;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectionCommitReceipt {
    Durable { seq: i64 },
    CommittedProjectionDegraded { seq: i64, detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunTurnClaimOutcome {
    Started(RunTurnSummary),
    NotSubmitted(ContinuationNotSubmittedReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationNotSubmittedReason {
    Disabled,
    Deferred,
    AlreadyRunning,
    RunNotRunning,
    TokenBudgetExhausted,
    TimeBudgetExhausted,
    ProviderRetryBackoff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderRetryDisposition {
    Scheduled(ProviderRetryState),
    Exhausted(ProviderRetryState),
}

impl ProviderRetryDisposition {
    pub fn state(&self) -> &ProviderRetryState {
        match self {
            Self::Scheduled(state) | Self::Exhausted(state) => state,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootAutoResumeBlocker {
    RunNotPaused,
    NotBootRecovery,
    ContinuationDisabled,
    AutoResumeDisabled,
    LauncherUnavailable,
    InteractiveOwnerUnavailable,
    WorkspaceMismatch,
    TokenBudgetExhausted,
    TimeBudgetExhausted,
    ActiveRunTurn,
    ActiveSubagent,
    ActiveCommandCell,
    RecoveryBlocker,
}

impl BootAutoResumeBlocker {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RunNotPaused => "run_not_paused",
            Self::NotBootRecovery => "not_boot_recovery",
            Self::ContinuationDisabled => "continuation_disabled",
            Self::AutoResumeDisabled => "auto_resume_disabled",
            Self::LauncherUnavailable => "launcher_unavailable",
            Self::InteractiveOwnerUnavailable => "interactive_owner_unavailable",
            Self::WorkspaceMismatch => "workspace_mismatch",
            Self::TokenBudgetExhausted => "token_budget_exhausted",
            Self::TimeBudgetExhausted => "time_budget_exhausted",
            Self::ActiveRunTurn => "active_run_turn",
            Self::ActiveSubagent => "active_subagent",
            Self::ActiveCommandCell => "active_command_cell",
            Self::RecoveryBlocker => "recovery_blocker",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootAutoResumeDecision {
    Ready {
        retry_not_before: Option<DateTime<Utc>>,
    },
    Blocked(Vec<BootAutoResumeBlocker>),
}

#[derive(Debug, Clone)]
pub enum BootAutoResumeOutcome {
    Resumed(Box<TaskRun>),
    WaitingUntil(DateTime<Utc>),
    Blocked(Vec<BootAutoResumeBlocker>),
}

#[allow(clippy::too_many_arguments)]
fn new_pending_run(
    run_id: &str,
    workspace_id: &str,
    conversation_id: &str,
    root_message_id: &str,
    domain_profile: DomainProfile,
    goal: &str,
    route: &str,
    attended_mode: AttendedMode,
) -> TaskRun {
    let now = Utc::now();
    TaskRun {
        run_id: run_id.to_string(),
        workspace_id: workspace_id.to_string(),
        conversation_id: conversation_id.to_string(),
        root_message_id: root_message_id.to_string(),
        domain_profile,
        domain_binding: None,
        status: TaskRunStatus::Pending,
        goal: goal.to_string(),
        goal_revision: 1,
        goal_sha256: task_goal_sha256(goal),
        route: route.to_string(),
        attended_mode,
        attachments: Vec::new(),
        created_at: now,
        updated_at: now,
    }
}

/// Bounded control-plane facts produced by one finite primary-Agent turn.
pub struct RunTurnCompletion<'a> {
    pub turn_id: &'a str,
    pub status: RunTurnStatus,
    pub elapsed_seconds: u64,
    pub final_message_id: Option<&'a str>,
    pub error_fingerprint: Option<&'a str>,
}

const MAX_PROVIDER_RETRY_ATTEMPTS: u32 = 5;
const PROVIDER_RETRY_BASE_MILLIS: u64 = 1_000;
const PROVIDER_RETRY_MAX_MILLIS: u64 = 60_000;

fn stable_provider_retry_delay_millis(
    run_id: &str,
    error_fingerprint: &str,
    attempt_count: u32,
) -> u64 {
    let exponent = attempt_count.saturating_sub(1).min(20);
    let multiplier = 1_u64.checked_shl(exponent).unwrap_or(u64::MAX);
    let ceiling = PROVIDER_RETRY_BASE_MILLIS
        .saturating_mul(multiplier)
        .min(PROVIDER_RETRY_MAX_MILLIS);
    let seed = format!("{run_id}\0{error_fingerprint}\0{attempt_count}");
    let sample = Sha256::digest(seed.as_bytes())
        .iter()
        .take(8)
        .fold(0_u64, |value, byte| {
            value.wrapping_shl(8) | u64::from(*byte)
        });
    sample % ceiling + 1
}

pub(crate) fn is_run_progress_event(event: &RuntimeTaskEvent) -> bool {
    // Original-owner admission/completion/ack facts are lifecycle bookkeeping,
    // not task progress. Counting them resets every no-progress turn budget.
    // Ordinary task recovery continues to advance the same business frontier.
    if matches!(
        event.event_type,
        RuntimeEventKind::RecoveryBlocked | RuntimeEventKind::RecoveryResolved
    ) && event.payload.get("physical_owner_intent").is_some()
    {
        return false;
    }
    matches!(
        event.event_type,
        RuntimeEventKind::RunGoalUpdated
            | RuntimeEventKind::GoalEvidenceRecorded
            | RuntimeEventKind::GoalRequirementRecorded
            | RuntimeEventKind::ToolCompleted
            | RuntimeEventKind::ArtifactProduced
            | RuntimeEventKind::ReviewPassed
            | RuntimeEventKind::BackgroundCellFinished
            | RuntimeEventKind::SubagentReleased
    )
}

#[cfg(test)]
fn run_progress_fingerprint(events: &[RuntimeTaskEvent]) -> String {
    events
        .iter()
        .rev()
        .find(|event| is_run_progress_event(event))
        .map(|event| format!("{}:{}", event.seq, event.event_type.as_str()))
        .unwrap_or_else(|| "no-task-progress".to_string())
}

#[cfg(test)]
fn run_turn_made_progress(events: &[RuntimeTaskEvent], turn_id: &str) -> bool {
    let Some(start_seq) = events.iter().rev().find_map(|event| {
        (event.event_type == RuntimeEventKind::RunTurnStarted
            && event
                .payload
                .get("turn_id")
                .and_then(serde_json::Value::as_str)
                == Some(turn_id))
        .then_some(event.seq)
    }) else {
        return false;
    };
    events
        .iter()
        .any(|event| event.seq > start_seq && is_run_progress_event(event))
}

fn blocker_fingerprint(error_fingerprint: Option<&str>, progress_fingerprint: &str) -> String {
    error_fingerprint
        .map(str::trim)
        .filter(|fingerprint| !fingerprint.is_empty())
        .map(|fingerprint| {
            let bounded = fingerprint
                .chars()
                .filter(|character| !character.is_control())
                .take(160)
                .collect::<String>();
            format!("error:{}", bounded.to_ascii_lowercase())
        })
        .unwrap_or_else(|| format!("stalled:{progress_fingerprint}"))
}

/// 原主Agent producer的不可变坐标见证，不保存运行状态或工具结果。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NativePrimaryBinding {
    id: String,
    turn_id: String,
    conversation_id: String,
    message_id: Option<String>,
    execution_id: Option<String>,
    process_epoch: String,
}
impl super::work_arrangement::CurrentWorkValue for NativePrimaryBinding {
    fn record_id(&self) -> &str {
        &self.id
    }
    fn status(&self) -> &str {
        "bound"
    }
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.id.is_empty() && !self.turn_id.is_empty() && !self.conversation_id.is_empty(),
            "native primary binding identity is incomplete"
        );
        uuid::Uuid::parse_str(&self.process_epoch)?;
        Ok(())
    }
}
fn native_primary_binding_id(turn_id: &str) -> String {
    hex::encode(Sha256::digest(turn_id.as_bytes()))
}
