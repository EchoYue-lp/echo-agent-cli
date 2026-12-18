//! Echo轻量Run、目标、输入及真实执行事实。工作安排与执行结果各自独立。
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ts_rs::TS;

// ── Domain profile ──────────────────────────────────────────────────────

/// Cross-domain profile that customizes plan templates, subagent roles,
/// allowed tools, review checklists, and verification standards.
///
/// Selection order (resolved by the planning runtime, PR 2):
/// 1. User-selected profile in GUI
/// 2. Workspace default profile
/// 3. Intent router inference
/// 4. `General` fallback
///
/// `General` is always first-class because many tasks declare no domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "DomainProfile")]
/// Historical profile projection only. New professional work selects an
/// explicit domain plugin; this discriminator grants no execution policy.
pub enum DomainProfile {
    #[default]
    General,
    AiCoding,
    DataAnalysis,
    AcademicResearch,
    MedicalResearch,
}

impl DomainProfile {
    /// Stable lowercase identifier persisted in TaskRun files.
    pub fn as_str(&self) -> &'static str {
        match self {
            DomainProfile::General => "general",
            DomainProfile::AiCoding => "ai_coding",
            DomainProfile::DataAnalysis => "data_analysis",
            DomainProfile::AcademicResearch => "academic_research",
            DomainProfile::MedicalResearch => "medical_research",
        }
    }

    #[allow(clippy::should_implement_trait)] // inherent helper returning Option; not the FromStr trait
    pub fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "general" => DomainProfile::General,
            "ai_coding" => DomainProfile::AiCoding,
            "data_analysis" => DomainProfile::DataAnalysis,
            "academic_research" => DomainProfile::AcademicResearch,
            "medical_research" => DomainProfile::MedicalResearch,
            _ => return None,
        })
    }
}

/// Result of a run-level pause or cancellation request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "TaskRunControlReceipt")]
pub struct TaskRunControlReceipt {
    /// `true` when this request changed or signalled the run. `false` means
    /// the addressed run was already terminal or otherwise required no action.
    pub success: bool,
    pub run_id: String,
}

/// Which canonical resume path accepted a TaskRun.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "TaskRunResumeKind")]
pub enum TaskRunResumeKind {
    Resumed,
    ContinuationResumed,
}

/// Typed result of resuming a TaskRun.
///
/// `turn_id` is present when the resume launches a foreground continuation
/// turn. Planned DAG resumes have no foreground turn identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "TaskRunResumeReceipt")]
pub struct TaskRunResumeReceipt {
    pub kind: TaskRunResumeKind,
    pub run_id: String,
    pub turn_id: Option<String>,
}

/// Whether a human is present during a run. Unattended runs apply the
/// configured write preflight and fail task errors without waiting for input;
/// both modes can still be explicitly paused through the shared control path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "AttendedMode")]
pub enum AttendedMode {
    /// Chat-triggered run — a human is present and can answer tool HITL.
    #[default]
    Attended,
    /// Cron / IM triggered run — no human, must be self-contained.
    Unattended,
}

impl AttendedMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            AttendedMode::Attended => "attended",
            AttendedMode::Unattended => "unattended",
        }
    }

    #[allow(clippy::should_implement_trait)] // inherent helper returning Option; not the FromStr trait
    pub fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "attended" => AttendedMode::Attended,
            "unattended" => AttendedMode::Unattended,
            _ => return None,
        })
    }
}

/// Lifecycle status of a [`TaskRun`]. The GUI must render from these states
/// and `RuntimeTaskEvent`s, never from local guesses.
///
/// Allowed transitions (see [`TaskRunStatus::can_transition_to`]):
///
/// ```text
/// Pending → Running → Completed
///              │  ↘
///           Paused  Failed → Running (retry)
///              │
///           Cancelled
/// ```
///
/// Paused 仅表达活进程内可继续的暂停；Interrupted 是原执行 owner 已失效的终态。
/// 删去了 Planning/AwaitingPlanApproval/Ready/WaitingApproval/WaitingInput/Suspended/Cancelling
/// —— 这些交互语义由工具/HITL 和事件流承载,不进入 run 状态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "TaskRunStatus")]
pub enum TaskRunStatus {
    #[default]
    Pending,
    Running,
    Paused,
    Cancelled,
    Failed,
    Completed,
    Interrupted,
}

impl TaskRunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskRunStatus::Pending => "pending",
            TaskRunStatus::Running => "running",
            TaskRunStatus::Paused => "paused",
            TaskRunStatus::Cancelled => "cancelled",
            TaskRunStatus::Failed => "failed",
            TaskRunStatus::Completed => "completed",
            TaskRunStatus::Interrupted => "interrupted",
        }
    }

    #[allow(clippy::should_implement_trait)] // inherent helper returning Option; not the FromStr trait
    pub fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => TaskRunStatus::Pending,
            "running" => TaskRunStatus::Running,
            "paused" => TaskRunStatus::Paused,
            "cancelled" => TaskRunStatus::Cancelled,
            "failed" => TaskRunStatus::Failed,
            "completed" => TaskRunStatus::Completed,
            "interrupted" => TaskRunStatus::Interrupted,
            _ => return None,
        })
    }

    /// Whether transitioning from `self` to `next` is allowed by the
    /// state machine defined above.
    pub fn can_transition_to(&self, next: TaskRunStatus) -> bool {
        use TaskRunStatus::*;
        match self {
            Pending => matches!(next, Running | Cancelled | Interrupted),
            Running => matches!(next, Paused | Failed | Completed | Cancelled | Interrupted),
            Paused => matches!(next, Running | Cancelled | Interrupted),
            Failed => matches!(next, Running | Cancelled),
            // 终态
            Cancelled | Completed | Interrupted => false,
        }
    }
}

// ── Review outcome / artifact kind / event type ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "ReviewOutcome")]
pub enum ReviewOutcome {
    Pass,
    NeedsFix,
    Blocked,
}

impl ReviewOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            ReviewOutcome::Pass => "pass",
            ReviewOutcome::NeedsFix => "needs_fix",
            ReviewOutcome::Blocked => "blocked",
        }
    }
    #[allow(clippy::should_implement_trait)] // inherent helper returning Option; not the FromStr trait
    pub fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "pass" => ReviewOutcome::Pass,
            "needs_fix" => ReviewOutcome::NeedsFix,
            "blocked" => ReviewOutcome::Blocked,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "ArtifactKind")]
pub enum ArtifactKind {
    File,
    Report,
    Chart,
    Notebook,
    EvidenceTable,
    Trace,
    Other,
}

impl ArtifactKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ArtifactKind::File => "file",
            ArtifactKind::Report => "report",
            ArtifactKind::Chart => "chart",
            ArtifactKind::Notebook => "notebook",
            ArtifactKind::EvidenceTable => "evidence_table",
            ArtifactKind::Trace => "trace",
            ArtifactKind::Other => "other",
        }
    }
    #[allow(clippy::should_implement_trait)] // inherent helper returning Option; not the FromStr trait
    pub fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "file" => ArtifactKind::File,
            "report" => ArtifactKind::Report,
            "chart" => ArtifactKind::Chart,
            "notebook" => ArtifactKind::Notebook,
            "evidence_table" => ArtifactKind::EvidenceTable,
            "trace" => ArtifactKind::Trace,
            "other" => ArtifactKind::Other,
            _ => return None,
        })
    }
}
/// 有界运行变化与普通调用观察事件；不是工作调度指令。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum RuntimeEventKind {
    RunCreated,
    WeixinDeliveryRecorded,
    RunGoalUpdated,
    RunSteerRecorded,
    RunInputAccepted,
    RequirementEvidenceInvalidated,
    RequirementEvidenceRevalidated,
    RequirementSkipped,
    RunStarted,
    RunCompleted,
    RunFailed,
    RunStatusChanged,
    RunAttachmentsUpdated,
    Started,
    Running,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
    SubagentAssigned,
    SubagentReleased,
    SubagentGuidanceQueued,
    SubagentGuidanceMailboxAccepted,
    SubagentGuidanceDrained,
    SubagentGuidanceSettled,
    SubagentGuidanceRejected,
    SubagentInterruptRequested,
    SubagentInterruptSettled,
    SubagentEscalationRequested,
    SubagentStreamGap,
    IsolationObserved,
    ThinkingStarted,
    ThinkingDelta,
    ThinkingEnded,
    TokenDelta,
    Usage,
    ToolStarted,
    ToolOutput,
    ToolCompleted,
    ToolFailed,
    ArtifactProduced,
    ReviewPassed,
    ReviewNeedsFix,
    ReviewBlocked,
    RecoveryBlocked,
    RecoveryResolved,
    BackgroundCellStarted,
    BackgroundCellFinished,
    RunContinuationConfigured,
    RunTurnStarted,
    RunTurnUsageAccounted,
    RunTurnCompacted,
    RunTurnFinished,
    RunProviderRetryScheduled,
    RunContinuationDeferred,
    RunContinuationResumed,
    RunPauseReasonChanged,
    RunCancelled,
    Note,
    GoalRequirementRecorded,
    GoalEvidenceRecorded,
}
impl RuntimeEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RunCreated => "run_created",
            Self::WeixinDeliveryRecorded => "weixin_delivery_recorded",
            Self::RunGoalUpdated => "run_goal_updated",
            Self::RunSteerRecorded => "run_steer_recorded",
            Self::RunInputAccepted => "run_input_accepted",
            Self::RequirementEvidenceInvalidated => "requirement_evidence_invalidated",
            Self::RequirementEvidenceRevalidated => "requirement_evidence_revalidated",
            Self::RequirementSkipped => "requirement_skipped",
            Self::RunStarted => "run_started",
            Self::RunCompleted => "run_completed",
            Self::RunFailed => "run_failed",
            Self::RunStatusChanged => "run_status_changed",
            Self::RunAttachmentsUpdated => "run_attachments_updated",
            Self::Started => "started",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::SubagentAssigned => "subagent_assigned",
            Self::SubagentReleased => "subagent_released",
            Self::SubagentGuidanceQueued => "subagent_guidance_queued",
            Self::SubagentGuidanceMailboxAccepted => "subagent_guidance_mailbox_accepted",
            Self::SubagentGuidanceDrained => "subagent_guidance_drained",
            Self::SubagentGuidanceSettled => "subagent_guidance_settled",
            Self::SubagentGuidanceRejected => "subagent_guidance_rejected",
            Self::SubagentInterruptRequested => "subagent_interrupt_requested",
            Self::SubagentInterruptSettled => "subagent_interrupt_settled",
            Self::SubagentEscalationRequested => "subagent_escalation_requested",
            Self::SubagentStreamGap => "subagent_stream_gap",
            Self::IsolationObserved => "isolation_observed",
            Self::ThinkingStarted => "thinking_started",
            Self::ThinkingDelta => "thinking_delta",
            Self::ThinkingEnded => "thinking_ended",
            Self::TokenDelta => "token_delta",
            Self::Usage => "usage",
            Self::ToolStarted => "tool_started",
            Self::ToolOutput => "tool_output",
            Self::ToolCompleted => "tool_completed",
            Self::ToolFailed => "tool_failed",
            Self::ArtifactProduced => "artifact_produced",
            Self::ReviewPassed => "review_passed",
            Self::ReviewNeedsFix => "review_needs_fix",
            Self::ReviewBlocked => "review_blocked",
            Self::RecoveryBlocked => "recovery_blocked",
            Self::RecoveryResolved => "recovery_resolved",
            Self::BackgroundCellStarted => "background_cell_started",
            Self::BackgroundCellFinished => "background_cell_finished",
            Self::RunContinuationConfigured => "run_continuation_configured",
            Self::RunTurnStarted => "run_turn_started",
            Self::RunTurnUsageAccounted => "run_turn_usage_accounted",
            Self::RunTurnCompacted => "run_turn_compacted",
            Self::RunTurnFinished => "run_turn_finished",
            Self::RunProviderRetryScheduled => "run_provider_retry_scheduled",
            Self::RunContinuationDeferred => "run_continuation_deferred",
            Self::RunContinuationResumed => "run_continuation_resumed",
            Self::RunPauseReasonChanged => "run_pause_reason_changed",
            Self::RunCancelled => "run_cancelled",
            Self::Note => "note",
            Self::GoalRequirementRecorded => "goal_requirement_recorded",
            Self::GoalEvidenceRecorded => "goal_evidence_recorded",
        }
    }
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(value: &str) -> Option<Self> {
        Some(match value {
            "run_created" => Self::RunCreated,
            "weixin_delivery_recorded" => Self::WeixinDeliveryRecorded,
            "run_goal_updated" => Self::RunGoalUpdated,
            "run_steer_recorded" => Self::RunSteerRecorded,
            "run_input_accepted" => Self::RunInputAccepted,
            "requirement_evidence_invalidated" => Self::RequirementEvidenceInvalidated,
            "requirement_evidence_revalidated" => Self::RequirementEvidenceRevalidated,
            "requirement_skipped" => Self::RequirementSkipped,
            "run_started" => Self::RunStarted,
            "run_completed" => Self::RunCompleted,
            "run_failed" => Self::RunFailed,
            "run_status_changed" => Self::RunStatusChanged,
            "run_attachments_updated" => Self::RunAttachmentsUpdated,
            "started" => Self::Started,
            "running" => Self::Running,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "timed_out" => Self::TimedOut,
            "subagent_assigned" => Self::SubagentAssigned,
            "subagent_released" => Self::SubagentReleased,
            "subagent_guidance_queued" => Self::SubagentGuidanceQueued,
            "subagent_guidance_mailbox_accepted" => Self::SubagentGuidanceMailboxAccepted,
            "subagent_guidance_drained" => Self::SubagentGuidanceDrained,
            "subagent_guidance_settled" => Self::SubagentGuidanceSettled,
            "subagent_guidance_rejected" => Self::SubagentGuidanceRejected,
            "subagent_interrupt_requested" => Self::SubagentInterruptRequested,
            "subagent_interrupt_settled" => Self::SubagentInterruptSettled,
            "subagent_escalation_requested" => Self::SubagentEscalationRequested,
            "subagent_stream_gap" => Self::SubagentStreamGap,
            "isolation_observed" => Self::IsolationObserved,
            "thinking_started" => Self::ThinkingStarted,
            "thinking_delta" => Self::ThinkingDelta,
            "thinking_ended" => Self::ThinkingEnded,
            "token_delta" => Self::TokenDelta,
            "usage" => Self::Usage,
            "tool_started" => Self::ToolStarted,
            "tool_output" => Self::ToolOutput,
            "tool_completed" => Self::ToolCompleted,
            "tool_failed" => Self::ToolFailed,
            "artifact_produced" => Self::ArtifactProduced,
            "review_passed" => Self::ReviewPassed,
            "review_needs_fix" => Self::ReviewNeedsFix,
            "review_blocked" => Self::ReviewBlocked,
            "recovery_blocked" => Self::RecoveryBlocked,
            "recovery_resolved" => Self::RecoveryResolved,
            "background_cell_started" => Self::BackgroundCellStarted,
            "background_cell_finished" => Self::BackgroundCellFinished,
            "run_continuation_configured" => Self::RunContinuationConfigured,
            "run_turn_started" => Self::RunTurnStarted,
            "run_turn_usage_accounted" => Self::RunTurnUsageAccounted,
            "run_turn_compacted" => Self::RunTurnCompacted,
            "run_turn_finished" => Self::RunTurnFinished,
            "run_provider_retry_scheduled" => Self::RunProviderRetryScheduled,
            "run_continuation_deferred" => Self::RunContinuationDeferred,
            "run_continuation_resumed" => Self::RunContinuationResumed,
            "run_pause_reason_changed" => Self::RunPauseReasonChanged,
            "run_cancelled" => Self::RunCancelled,
            "note" => Self::Note,
            "goal_requirement_recorded" => Self::GoalRequirementRecorded,
            "goal_evidence_recorded" => Self::GoalEvidenceRecorded,
            _ => return None,
        })
    }
    pub fn is_attention_event(self) -> bool {
        matches!(
            self,
            Self::RunFailed
                | Self::RunCancelled
                | Self::RecoveryBlocked
                | Self::SubagentEscalationRequested
                | Self::SubagentStreamGap
                | Self::BackgroundCellFinished
                | Self::RunGoalUpdated
        )
    }
}

/// A single complex-task run. One run = one user goal that goes through the
/// plan → approve → execute → review → synthesize lifecycle.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, rename = "TaskRun")]
#[serde(deny_unknown_fields)]
pub struct TaskRun {
    pub run_id: String,
    pub workspace_id: String,
    pub conversation_id: String,
    pub root_message_id: String,
    pub domain_profile: DomainProfile,
    #[serde(default)]
    pub domain_binding: Option<crate::domain_plugin::DomainBindingRef>,
    pub status: TaskRunStatus,
    pub goal: String,
    #[ts(type = "number")]
    pub goal_revision: u64,
    pub goal_sha256: String,
    pub route: String,
    /// Whether a human is present (Attended) or this is a cron/IM trigger
    /// (Unattended). Preserves original attendance policy for
    /// executor.  Default: Attended (chat behaviours unchanged).
    pub attended_mode: AttendedMode,
    /// User-uploaded attachments shared across all subagents in this run (so
    /// ordinary subagents see the same images/files as the main agent).
    /// Empty for text-only runs. `#[serde(default)]` permits absent attachments
    /// in current rows. TS-skipped — this is backend-only state (paths on disk),
    /// not consumed by the frontend.
    #[serde(default)]
    #[ts(skip)]
    pub attachments: Vec<crate::attachments::AttachmentRef>,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    #[ts(as = "String")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    #[ts(as = "String")]
    pub updated_at: DateTime<Utc>,
}

/// One finite, live page of formal task runs. Continuations do not own a snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TaskRunPage {
    pub items: Vec<TaskRun>,
    pub next_continuation: Option<String>,
}

/// A finite journal slice; sequence positions retain the original lossless string wire.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TaskEventPage {
    pub events: Vec<RuntimeTaskEvent>,
    #[serde(
        serialize_with = "serialize_seq_as_string",
        deserialize_with = "deserialize_seq_from_string"
    )]
    #[ts(type = "string")]
    pub next_after_sequence: i64,
    pub has_more: bool,
}

/// Immutable product provenance for a TaskRun. This is deliberately separate
/// from `route`: route is diagnostic text, while provenance controls recovery
/// and surface projection without reviving a string-based interaction mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum TaskRunProvenance {
    ConversationTurn,
    #[default]
    LongRunning,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TaskRunExecutionProfile {
    pub provenance: TaskRunProvenance,
    /// None means a legacy run without trustworthy delegation authorization.
    /// Only a genuinely new RunCreated admission captures the config default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(as = "Option<u8>", optional)]
    pub subagent_depth_limit: Option<crate::subagent_policy::SubagentDepthLimit>,
}

/// Immutable execution location captured by the original RunCreated event.
/// The Workspace manifest owns configuration; this value only fences an
/// accepted run from being resumed against a different machine or checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProjectExecutionBinding {
    pub workspace_id: String,
    /// SHA-256 of the canonical typed Workspace location, including its
    /// endpoint and path. This is an identity fence, not another SSH config.
    pub location_sha256: String,
    #[ts(type = "number")]
    pub revision: u64,
}

impl TaskRunExecutionProfile {
    pub const fn conversation_turn() -> Self {
        Self {
            provenance: TaskRunProvenance::ConversationTurn,
            subagent_depth_limit: None,
        }
    }

    pub const fn long_running() -> Self {
        Self {
            provenance: TaskRunProvenance::LongRunning,
            subagent_depth_limit: None,
        }
    }

    pub const fn is_conversation_turn(self) -> bool {
        matches!(self.provenance, TaskRunProvenance::ConversationTurn)
    }

    pub const fn with_subagent_depth_limit(
        mut self,
        limit: crate::subagent_policy::SubagentDepthLimit,
    ) -> Self {
        self.subagent_depth_limit = Some(limit);
        self
    }

    pub fn require_subagent_depth_limit(
        self,
    ) -> Result<crate::subagent_policy::SubagentDepthLimit, String> {
        self.subagent_depth_limit.ok_or_else(|| {
            "This historical run has no bound Subagent depth policy; new delegation requires explicit confirmation".to_string()
        })
    }
}

/// Immutable TaskRun identity captured when a surface queues a resume turn.
///
/// A later lookup must match every field and remain paused. This prevents a
/// delayed command from driving a deleted-and-recreated run that reused the
/// same external run id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct TaskRunResumeIdentity {
    pub run_id: String,
    pub workspace_id: String,
    pub conversation_id: String,
    pub root_message_id: String,
    pub created_at: DateTime<Utc>,
    #[ts(type = "number")]
    pub goal_revision: u64,
    #[ts(type = "number")]
    pub journal_sequence: u64,
    pub continuation_enabled: bool,
    pub execution_profile: TaskRunExecutionProfile,
    #[serde(default)]
    pub project_binding: Option<ProjectExecutionBinding>,
}

impl TaskRunResumeIdentity {
    pub fn capture(snapshot: &RunStateSnapshot) -> Self {
        let run = &snapshot.run;
        Self {
            run_id: run.run_id.clone(),
            workspace_id: run.workspace_id.clone(),
            conversation_id: run.conversation_id.clone(),
            root_message_id: run.root_message_id.clone(),
            created_at: run.created_at,
            goal_revision: run.goal_revision,
            journal_sequence: snapshot.journal_sequence,
            continuation_enabled: snapshot
                .continuation
                .as_ref()
                .is_some_and(|continuation| continuation.enabled),
            execution_profile: snapshot.execution_profile,
            project_binding: snapshot.project_binding.clone(),
        }
    }

    pub const fn uses_conversation_driver(&self) -> bool {
        self.continuation_enabled
    }

    pub fn validate_resumable(&self, snapshot: &RunStateSnapshot) -> Result<(), String> {
        self.execution_profile.require_subagent_depth_limit()?;
        let run = &snapshot.run;
        let mut changed = Vec::new();
        if run.run_id != self.run_id {
            changed.push("run_id");
        }
        if run.workspace_id != self.workspace_id {
            changed.push("workspace_id");
        }
        if run.conversation_id != self.conversation_id {
            changed.push("conversation_id");
        }
        if run.root_message_id != self.root_message_id {
            changed.push("root_message_id");
        }
        if run.created_at != self.created_at {
            changed.push("created_at");
        }
        if run.goal_revision != self.goal_revision {
            changed.push("goal_revision");
        }
        if snapshot.journal_sequence != self.journal_sequence {
            changed.push("journal_sequence");
        }
        if snapshot
            .continuation
            .as_ref()
            .is_some_and(|continuation| continuation.enabled)
            != self.continuation_enabled
        {
            changed.push("continuation_enabled");
        }
        if snapshot.execution_profile != self.execution_profile {
            changed.push("execution_profile");
        }
        if snapshot.project_binding != self.project_binding {
            changed.push("project_binding");
        }
        if !changed.is_empty() {
            return Err(format!(
                "TaskRun '{}' identity changed after resume was queued (fields: {}; journal sequence expected {}, current {})",
                self.run_id,
                changed.join(","),
                self.journal_sequence,
                snapshot.journal_sequence,
            ));
        }
        if run.status != TaskRunStatus::Paused {
            return Err(format!(
                "TaskRun '{}' is {}; resume requires paused",
                self.run_id,
                run.status.as_str()
            ));
        }
        Ok(())
    }
}

/// Stable digest used to bind Plans and evidence to the authoritative Goal.
pub fn task_goal_sha256(goal: &str) -> String {
    format!("{:x}", Sha256::digest(goal.as_bytes()))
}

/// Product surface that initiated an explicit user Goal update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "RunGoalActorSource")]
pub enum RunGoalActorSource {
    Gui,
    Tui,
    Cli,
    Channel,
}

impl RunGoalActorSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gui => "gui",
            Self::Tui => "tui",
            Self::Cli => "cli",
            Self::Channel => "channel",
        }
    }
}

/// 与当前 Goal 修订绑定的真实完成要求。
///
/// The authoritative Goal remains on TaskRun. This projection only binds a
/// declared work and acceptance evidence to that Goal revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "GoalRequirement")]
pub struct GoalRequirement {
    pub requirement_id: String,
    #[ts(type = "number")]
    pub goal_revision: u64,
    pub title: String,
    pub description: String,
    pub requirement_sha256: String,
    pub required_artifacts: Vec<String>,
    pub execution_checks: Vec<String>,
    pub acceptance_criteria: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "RequirementEvidenceKind")]
pub enum RequirementEvidenceKind {
    Invocation,
    Artifact,
    Test,
    Review,
    Revalidation,
    UserSkip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "RequirementEvidenceStatus")]
pub enum RequirementEvidenceStatus {
    Passed,
    Failed,
    Stale,
}

/// 原接纳路径显式选择的native producer种类；缺普通call不能变成primary。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum NativeAgentSource {
    Primary {
        turn_id: String,
        driver_execution_id: Option<String>,
    },
    Invocation {
        session_id: String,
        execution_id: String,
    },
}

/// 原ToolRepo小来源指针；不复制工具参数、结果或正文权威。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalToolSource {
    pub goal_revision: u64,
    pub source_event_id: String,
    pub source_event_sequence: String,
    pub execution_id: String,
    pub call_id: String,
    pub detail_ref: String,
    pub database_id: String,
    pub conversation_id: String,
    pub owner: crate::tool_execution::ToolExecutionOwner,
}

/// One evidence fact linked back to its source event sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "RequirementEvidence")]
pub struct RequirementEvidence {
    pub evidence_id: String,
    pub requirement_id: String,
    #[ts(type = "number")]
    pub goal_revision: u64,
    pub kind: RequirementEvidenceKind,
    pub source_event_seq: String,
    pub status: RequirementEvidenceStatus,
    pub producer_identity: Option<String>,
    pub subject: String,
    pub sha256: Option<String>,
    pub details: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "RequirementStatus")]
pub enum RequirementStatus {
    Pending,
    Accepted,
    Skipped,
    Stale,
    Failed,
}

impl RequirementStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Skipped => "skipped",
            Self::Stale => "stale",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "RequirementAssessment")]
pub struct RequirementAssessment {
    pub requirement: GoalRequirement,
    pub status: RequirementStatus,
    pub evidence: Vec<RequirementEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "CompletionBlockerCode")]
pub enum CompletionBlockerCode {
    RequirementUncovered,
    RequirementEvidenceMissing,
    ArtifactMissing,
    ArtifactHashMismatch,
    TestFailed,
    ReviewMissing,
    ReviewFailed,
    StaleEvidence,
    ActiveSubagent,
    ActiveCommandCell,
    RecoveryBlocker,
    StoreReadFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "RunCompletionBlocker")]
pub struct RunCompletionBlocker {
    pub code: CompletionBlockerCode,
    pub requirement_id: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "CompletionGateReport")]
pub struct CompletionGateReport {
    pub run_id: String,
    #[ts(type = "number")]
    pub goal_revision: u64,
    pub ready: bool,
    pub requirements: Vec<RequirementAssessment>,
    pub blockers: Vec<RunCompletionBlocker>,
}

/// 原 SQLite 当前行中的轻量 Run/Goal 及真实执行控制快照。
/// 不存应用图、图节点或另一份文件状态权威。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunStateSnapshot {
    pub run: TaskRun,
    /// Event-folded long-horizon control state. Absent for ordinary one-shot runs.
    #[serde(default)]
    pub continuation: Option<RunContinuationState>,
    /// Event-folded background command cells owned by this run.
    #[serde(default)]
    pub background_cells: Vec<BackgroundCellState>,
    /// Event-folded recent user steers (incremental constraints) recorded for
    /// run-bound turns. Bounded to the most recent entries; each entry keeps
    /// its turn id so the capsule can attribute the constraint.
    #[serde(default)]
    pub recent_constraints: Vec<RecordedUserSteer>,
    /// Immutable run provenance and direct-completion policy folded from the
    /// RunCreated event. Missing historical fields default to orchestrated /
    /// require-plan, which is fail-closed for recovery.
    #[serde(default)]
    pub execution_profile: TaskRunExecutionProfile,
    /// Folded from RunCreated, never filled from the currently selected GUI
    /// project during recovery. Missing historical bindings remain unknown.
    #[serde(default)]
    pub project_binding: Option<ProjectExecutionBinding>,
    #[serde(default)]
    pub domain_binding: Option<crate::domain_plugin::DomainBinding>,
    /// Last authoritative journal sequence folded into this snapshot. This is
    /// the optimistic-concurrency epoch for queued resume actions.
    #[serde(default)]
    pub(crate) journal_sequence: u64,
    /// Internal operational/idempotency index carried by the same checkpoint
    /// fold. It is not a second authority and is intentionally not a UI wire.
    #[serde(default)]
    pub(crate) event_index: RunStateEventIndex,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedUserSteer {
    pub turn_id: String,
    pub text: String,
    pub recorded_at: chrono::DateTime<chrono::Utc>,
}

/// 同一 TaskRun 接受的不可变源版本；原输入 journal 仍拥有可编辑队列与投递生命周期。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInputSnapshot {
    pub source: crate::conversation_input::ConversationInputSource,
    pub identity: crate::conversation_input::ConversationInputIdentity,
    pub payload: crate::conversation_input::ConversationInputPayload,
}

impl RunInputSnapshot {
    pub(crate) fn key(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&(
            &self.identity.address,
            &self.identity.input_id,
            self.identity.revision,
        ))
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        use crate::conversation_input::{ConversationInputPayload, ConversationInputSource};
        let identity = &self.identity;
        if identity.input_id.trim().is_empty()
            || identity.revision == 0
            || identity.address.workspace_id.trim().is_empty()
            || identity.address.conversation_id.trim().is_empty()
            || identity.payload_sha256 != self.payload.payload_sha256
            || (self.source != ConversationInputSource::Gui && self.payload.task_mode.is_some())
            || (self.source != ConversationInputSource::Channel
                && self.payload.channel_binding.is_some())
        {
            return Err("原输入身份、来源或修订不匹配".to_string());
        }
        let rebuilt = match self.payload.channel_binding.as_ref() {
            Some(binding) => ConversationInputPayload::new_for_channel(
                &identity.address,
                self.payload.text.clone(),
                self.payload.attachments.clone(),
                self.payload.domain_plugin.clone(),
                binding.clone(),
            ),
            None => ConversationInputPayload::new_with_mode(
                self.payload.text.clone(),
                self.payload.attachments.clone(),
                self.payload.domain_plugin.clone(),
                self.payload.task_mode.clone(),
            ),
        }
        .map_err(|_| "原输入版本无法验证".to_string())?;
        if rebuilt.payload_sha256 != identity.payload_sha256 {
            return Err("原输入正文与已持久摘要不匹配".to_string());
        }
        Ok(())
    }
}

/// 仅区分原输入接受用途，不承担投递或要求生效状态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunInputRole {
    InitialGoal,
    Steer,
}

/// 只证明 TaskRuntime 原 journal 已接受此源版本，不证明 mailbox、Drained 或 Applied。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInputAcceptance {
    pub role: RunInputRole,
    pub run_id: String,
    pub turn_id: String,
    pub source: crate::conversation_input::ConversationInputSource,
    pub identity: crate::conversation_input::ConversationInputIdentity,
    pub journal_sequence: i64,
    pub duplicate: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RunStateEventIndex {
    #[serde(default)]
    pub(crate) accepted_user_inputs: std::collections::BTreeMap<String, RunInputAcceptance>,
    #[serde(default)]
    pub(crate) started_turns: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub(crate) accounted_usage: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub(crate) accounted_compactions: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub(crate) finished_turns: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub(crate) active_tools: Vec<ActiveToolBoundary>,
    #[serde(default)]
    pub(crate) recovery_blockers: Vec<RecoveryBlocker>,
    /// Private admission facts folded from the same FileTaskShadow journal.
    /// A caller's observation cannot clear an original physical owner's intent.
    #[serde(default)]
    pub(crate) physical_owner_intents: Vec<PhysicalOwnerIntent>,
    #[serde(default)]
    pub(crate) physical_owner_intent_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PhysicalOwnerIntent {
    pub(crate) run_id: String,
    pub(crate) owner_id: String,
    pub(crate) execution_id: Option<String>,
    pub(crate) workspace_id: String,
    /// Stamped only by the current producer while it owns the root lease.
    /// Absent on journals written before process-scoped owner fencing.
    #[serde(default)]
    pub(crate) process_epoch: Option<String>,
    #[serde(default)]
    pub(crate) physical_terminal_observed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ActiveToolBoundary {
    pub(crate) execution_id: Option<String>,
    pub(crate) call_id: String,
    pub(crate) tool_name: String,
    pub(crate) replay_safe: bool,
}

/// Source of one finite primary-Agent turn within a long-horizon TaskRun.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "RunTurnOrigin")]
pub enum RunTurnOrigin {
    User,
    Continuation,
    Resume,
    Recovery,
}

impl RunTurnOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Continuation => "continuation",
            Self::Resume => "resume",
            Self::Recovery => "recovery",
        }
    }

    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "continuation" => Some(Self::Continuation),
            "resume" => Some(Self::Resume),
            "recovery" => Some(Self::Recovery),
            _ => None,
        }
    }
}

/// Whether a turn instruction belongs in the user-visible transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "TurnVisibility")]
pub enum TurnVisibility {
    Visible,
    Internal,
}

impl TurnVisibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Internal => "internal",
        }
    }
}

/// Thin identity binding that prevents continuation turns from deriving a new run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTurnBinding {
    /// Explicit selection at initial admission; resumed runs retain RunCreated.
    #[serde(default)]
    pub domain_plugin: Option<String>,
    pub run_id: Option<String>,
    pub turn_id: String,
    pub root_message_id: String,
    pub origin: RunTurnOrigin,
    pub transcript_visibility: TurnVisibility,
    #[serde(default)]
    pub expected_resume: Option<TaskRunResumeIdentity>,
}

impl RunTurnBinding {
    pub fn resume_expected(identity: TaskRunResumeIdentity, turn_id: impl Into<String>) -> Self {
        Self::resume_expected_with_visibility(identity, turn_id, TurnVisibility::Visible)
    }

    pub fn resume_expected_with_visibility(
        identity: TaskRunResumeIdentity,
        turn_id: impl Into<String>,
        transcript_visibility: TurnVisibility,
    ) -> Self {
        let root_message_id = identity.root_message_id.clone();
        Self {
            domain_plugin: None,
            run_id: Some(identity.run_id.clone()),
            turn_id: turn_id.into(),
            root_message_id,
            origin: RunTurnOrigin::Resume,
            transcript_visibility,
            expected_resume: Some(identity),
        }
    }
}

/// Terminal execution state of one finite RunTurn. `Ended` is not Goal completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "RunTurnStatus")]
pub enum RunTurnStatus {
    Running,
    Ended,
    Cancelled,
    Failed,
}

impl RunTurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ended => "ended",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "running" => Some(Self::Running),
            "ended" => Some(Self::Ended),
            "cancelled" => Some(Self::Cancelled),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Why a run is recoverably Paused instead of irreversibly Failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "RunPauseReason")]
pub enum RunPauseReason {
    User,
    NeedsInput,
    Approval,
    BootRecovery,
    UsageLimit,
    TokenBudget,
    TimeBudget,
    RepeatedBlocker,
    IndeterminateSideEffect,
    ProviderUnavailable,
}

impl RunPauseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::NeedsInput => "needs_input",
            Self::Approval => "approval",
            Self::BootRecovery => "boot_recovery",
            Self::UsageLimit => "usage_limit",
            Self::TokenBudget => "token_budget",
            Self::TimeBudget => "time_budget",
            Self::RepeatedBlocker => "repeated_blocker",
            Self::IndeterminateSideEffect => "indeterminate_side_effect",
            Self::ProviderUnavailable => "provider_unavailable",
        }
    }

    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "needs_input" => Some(Self::NeedsInput),
            "approval" => Some(Self::Approval),
            "boot_recovery" => Some(Self::BootRecovery),
            "usage_limit" => Some(Self::UsageLimit),
            "token_budget" => Some(Self::TokenBudget),
            "time_budget" => Some(Self::TimeBudget),
            "repeated_blocker" => Some(Self::RepeatedBlocker),
            "indeterminate_side_effect" => Some(Self::IndeterminateSideEffect),
            "provider_unavailable" => Some(Self::ProviderUnavailable),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "RunPause")]
pub struct RunPause {
    pub reason: RunPauseReason,
    pub detail: Option<String>,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    #[ts(as = "String")]
    pub changed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "BlockerAudit")]
pub struct BlockerAudit {
    pub fingerprint: String,
    pub consecutive_turns: u32,
}

/// Durable retry schedule for transient provider failures between finite
/// primary-Agent turns. The concrete deadline is persisted so event replay
/// never draws a new jitter value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "ProviderRetryState")]
pub struct ProviderRetryState {
    pub attempt_count: u32,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    #[ts(as = "String")]
    pub next_retry_at: DateTime<Utc>,
    pub error_fingerprint: String,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    #[ts(as = "String")]
    pub first_failure_at: DateTime<Utc>,
    pub exhausted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "RunTurnSummary")]
pub struct RunTurnSummary {
    pub turn_id: String,
    #[ts(type = "number")]
    pub ordinal: u64,
    pub origin: RunTurnOrigin,
    pub status: RunTurnStatus,
    pub transcript_visibility: TurnVisibility,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    #[ts(as = "String")]
    pub started_at: DateTime<Utc>,
    #[serde(with = "echo_agent::utils::time::option_local_rfc3339")]
    #[ts(as = "Option<String>")]
    pub ended_at: Option<DateTime<Utc>>,
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
    #[ts(type = "number")]
    pub elapsed_seconds: u64,
    pub compaction_count: u32,
    pub final_message_id: Option<String>,
    pub error_fingerprint: Option<String>,
}

/// Rebuildable control projection for one long-horizon TaskRun.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "RunContinuationState")]
pub struct RunContinuationState {
    pub enabled: bool,
    #[ts(type = "number | null")]
    pub token_budget: Option<u64>,
    #[ts(type = "number | null")]
    pub time_budget_seconds: Option<u64>,
    #[ts(type = "number")]
    pub tokens_used: u64,
    #[ts(type = "number")]
    pub time_used_seconds: u64,
    pub compaction_count: u32,
    #[ts(type = "number")]
    pub next_turn_ordinal: u64,
    pub active_turn: Option<RunTurnSummary>,
    pub last_turn: Option<RunTurnSummary>,
    pub pause: Option<RunPause>,
    pub blocker_audit: Option<BlockerAudit>,
    #[serde(default)]
    pub provider_retry: Option<ProviderRetryState>,
    pub deferred: bool,
    pub deferred_reason: Option<String>,
}

impl Default for RunContinuationState {
    fn default() -> Self {
        Self {
            enabled: false,
            token_budget: None,
            time_budget_seconds: None,
            tokens_used: 0,
            time_used_seconds: 0,
            compaction_count: 0,
            next_turn_ordinal: 1,
            active_turn: None,
            last_turn: None,
            pause: None,
            blocker_audit: None,
            provider_retry: None,
            deferred: false,
            deferred_reason: None,
        }
    }
}

/// Stable application projection of the framework command-cell phase.
/// Stable typed reason for a terminal application cell projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "BackgroundCellPhase")]
pub enum BackgroundCellPhase {
    Prepared,
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    LaunchFailed,
    Unknown,
}

impl BackgroundCellPhase {
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Prepared | Self::Queued | Self::Running)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::LaunchFailed => "launch_failed",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for BackgroundCellPhase {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Stable application projection of complete-output artifact settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "BackgroundCellTerminalCause")]
pub enum BackgroundCellTerminalCause {
    Exited,
    TimedOut,
    Cancelled,
    LaunchFailed,
    WaitFailed,
    OutputDrainFailed,
    ObserverFailed,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "BackgroundCellArtifactStatus")]
pub enum BackgroundCellArtifactStatus {
    NotRequested,
    Writing,
    BelowThreshold,
    Available,
    Failed,
}

/// Durable TaskRuntime projection of one process-scoped command cell.
///
/// The OS handle is never persisted. A started record without `finished_at`
/// means the current process still owns the cell, or that boot recovery must
/// close it as interrupted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "BackgroundCellState")]
pub struct BackgroundCellState {
    pub cell_id: String,
    pub name: String,
    pub command_hash: String,
    pub turn_id: Option<String>,
    pub execution_id: Option<String>,
    pub call_id: Option<String>,
    pub phase: BackgroundCellPhase,
    pub terminal_cause: Option<BackgroundCellTerminalCause>,
    pub terminal_message: Option<String>,
    pub exit_code: Option<i32>,
    pub artifact_status: BackgroundCellArtifactStatus,
    pub artifact_message: Option<String>,
    #[ts(type = "number")]
    pub total_output_bytes: u64,
    pub output_truncated: bool,
    pub output_excerpt: Option<String>,
    pub artifact_path: Option<String>,
    pub artifact_sha256: Option<String>,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    #[ts(as = "String")]
    pub started_at: DateTime<Utc>,
    #[serde(with = "echo_agent::utils::time::option_local_rfc3339")]
    #[ts(as = "Option<String>")]
    pub finished_at: Option<DateTime<Utc>>,
}

impl BackgroundCellState {
    pub fn is_active(&self) -> bool {
        !self.phase.is_terminal()
    }
}

/// A structured runtime event. Appended on every state transition.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, rename = "RuntimeTaskEvent")]
pub struct RuntimeTaskEvent {
    /// Monotonic event sequence. Serialized as a JSON string (not a number)
    /// so it survives Tauri/HTTP transport without JS bigint precision loss
    /// and parses cleanly on the frontend; deserialize accepts a string too.
    #[serde(
        serialize_with = "serialize_seq_as_string",
        deserialize_with = "deserialize_seq_from_string"
    )]
    #[ts(type = "string")]
    pub seq: i64,
    pub run_id: String,
    pub step_id: Option<String>,
    pub event_type: RuntimeEventKind,
    #[ts(type = "unknown")]
    pub payload: serde_json::Value,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    #[ts(as = "String")]
    pub timestamp: DateTime<Utc>,
}

/// User decision for a mutating task whose side effects are indeterminate
/// after a process interruption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "RecoveryDecision")]
pub enum RecoveryDecision {
    /// The user inspected the workspace and accepts re-running the task.
    Retry,
    /// The user chooses not to execute the task again.
    Skip,
}

impl RecoveryDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retry => "retry",
            Self::Skip => "skip",
        }
    }
}

/// Durable recovery barrier for a task whose mutating side effect may have
/// happened even though no terminal Subagent/tool event was persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, rename = "RecoveryBlocker")]
pub struct RecoveryBlocker {
    pub run_id: String,
    pub execution_id: Option<String>,
    pub call_id: Option<String>,
    pub tool_name: Option<String>,
    pub reason: String,
}

fn serialize_seq_as_string<S: serde::Serializer>(seq: &i64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&seq.to_string())
}

fn deserialize_seq_from_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    struct SequenceVisitor;

    impl serde::de::Visitor<'_> for SequenceVisitor {
        type Value = i64;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an i64 event sequence as a decimal string or integer")
        }

        fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
            Ok(value)
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
            i64::try_from(value).map_err(E::custom)
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            value.parse::<i64>().map_err(E::custom)
        }

        fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
            self.visit_str(&value)
        }
    }

    d.deserialize_any(SequenceVisitor)
}

/// A concrete output produced by a task (file, report, chart, trace, …).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, rename = "RuntimeArtifact")]
pub struct Artifact {
    pub execution_id: Option<String>,
    pub id: String,
    pub run_id: String,
    pub kind: ArtifactKind,
    pub title: String,
    pub path: Option<String>,
    pub metadata: serde_json::Value,
}

/// Result of a review gate over one exact task claim. `NeedsFix` blocks the
/// current task until an explicit retry or task revision; it does not create a
/// parallel task graph.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, rename = "ReviewResult")]
pub struct ReviewResult {
    pub execution_id: String,
    pub id: String,
    pub run_id: String,
    pub reviewer_agent: String,
    pub outcome: ReviewOutcome,
    pub issues: Vec<ReviewIssue>,
    pub failure_fingerprint: Option<String>,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    #[ts(as = "String")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, rename = "ReviewIssue")]
pub struct ReviewIssue {
    pub severity: IssueSeverity,
    pub category: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "IssueSeverity")]
pub enum IssueSeverity {
    Info,
    Warning,
    Error,
    Blocker,
}

impl IssueSeverity {
    pub fn as_str(&self) -> &'static str {
        match self {
            IssueSeverity::Info => "info",
            IssueSeverity::Warning => "warning",
            IssueSeverity::Error => "error",
            IssueSeverity::Blocker => "blocker",
        }
    }
    #[allow(clippy::should_implement_trait)] // inherent helper returning Option; not the FromStr trait
    pub fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "info" => IssueSeverity::Info,
            "warning" => IssueSeverity::Warning,
            "error" => IssueSeverity::Error,
            "blocker" => IssueSeverity::Blocker,
            _ => return None,
        })
    }
}

// 普通Agent调用继续使用Framework的真实结果/用量合同，无正式节点关联。
pub use echo_agent::runtime::ExecutionUsage;
pub use echo_agent::subagent::{
    SubagentArtifact, SubagentEvidence, SubagentEvidenceSource, SubagentOutcome, SubagentStatus,
    SubagentTouchedFiles, SubagentVerification, SubagentVerificationStatus,
};
