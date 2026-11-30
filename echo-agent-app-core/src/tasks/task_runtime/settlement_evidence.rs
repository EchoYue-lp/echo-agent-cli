//! Interruption-first classification of success evidence.
//!
//! Cancellation and pause must win over evidence that was produced by work the
//! user already interrupted. Two different situations can deliver such
//! evidence, and callers must be able to tell them apart:
//!
//! - **Late** evidence belongs to an attempt or run epoch that was already
//!   settled by an interruption (or by a newer attempt). It must be rejected
//!   without rewriting the durable terminal truth.
//! - **Duplicate** evidence repeats an attempt that already committed the same
//!   successful result. Accepting it again is a no-op, not a state change.
//!
//! The classifier is deliberately pure: store mutations pass the durable run
//! status plus the canonical framework execution, so the decision is
//! deterministic and can be unit-tested without timers or background tasks.

use serde::{Deserialize, Serialize};

use super::types::TaskRunStatus;

/// What happened to one attempt to publish successful task evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuccessEvidenceSettlement {
    /// The evidence matched a live claim and was committed.
    Committed,
    /// The exact attempt already committed a successful terminal result.
    Duplicate,
    /// Interruption or a newer attempt settled first; the evidence was
    /// rejected and durable truth was preserved.
    Late(LateSuccessEvidence),
}

impl SuccessEvidenceSettlement {
    pub const fn is_committed(&self) -> bool {
        matches!(self, Self::Committed)
    }

    pub const fn is_duplicate(&self) -> bool {
        matches!(self, Self::Duplicate)
    }

    pub const fn is_late(&self) -> bool {
        matches!(self, Self::Late(_))
    }

    /// Stable wire label for journal payloads and logs.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Duplicate => "duplicate",
            Self::Late(_) => "late",
        }
    }
}

/// 迟到成功不覆盖原取消/暂停/失败终态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LateSuccessEvidence {
    RunInterrupted { run_status: TaskRunStatus },
    RunTerminal { run_status: TaskRunStatus },
}
pub fn classify_run_completion(run_status: TaskRunStatus) -> SuccessEvidenceSettlement {
    match run_status {
        TaskRunStatus::Completed => SuccessEvidenceSettlement::Duplicate,
        TaskRunStatus::Cancelled | TaskRunStatus::Paused | TaskRunStatus::Interrupted => {
            SuccessEvidenceSettlement::Late(LateSuccessEvidence::RunInterrupted { run_status })
        }
        TaskRunStatus::Failed => {
            SuccessEvidenceSettlement::Late(LateSuccessEvidence::RunTerminal { run_status })
        }
        TaskRunStatus::Pending | TaskRunStatus::Running => SuccessEvidenceSettlement::Committed,
    }
}
