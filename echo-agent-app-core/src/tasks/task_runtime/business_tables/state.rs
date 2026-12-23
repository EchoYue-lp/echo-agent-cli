//! The recovered current state of one TaskRun and its business-record kinds.

use chrono::{DateTime, Utc};

use super::super::event_rebuild::EventFoldState;
use super::super::types::{RunStateSnapshot, TaskRun, TaskRunExecutionProfile};

/// Stable `echo_product_task_record.record_kind` values owned by this module.
///
/// A record kind names one finite fact family, so a reader can page one family
/// (`artifact`, `review`) without loading unrelated rows and without treating
/// history as a second current-state authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskRecordKind {
    /// The bounded fold residue that is not a column of another row.
    FoldResidual,
    /// Last applied event sequence plus the committed revision bookkeeping.
    Authority,
    /// One produced artifact, keyed by its stable record id.
    Artifact,
    /// One review outcome, keyed by its stable record id.
    Review,
    /// 原目标修订下逐条要求与证据。
    /// One original raw-input event (`RunInputAccepted` / `RunSteerRecorded`)
    /// keyed by its journal sequence, so the raw-input read model can rebuild a
    /// qualified prefix without replaying the journal.
    RawInput,
    /// One committed runtime event, keyed by its journal sequence.
    ///
    /// This family is the *bounded change history* the design allows for
    /// display, tracing and subscription catch-up: it keeps the original event
    /// identity, order and payload so the UI event stream and the command
    /// families can page it by `position`. It is never the authority that
    /// rebuilds a Run — recovery reads the current rows only, and no reader may
    /// fold this family into current state.
    Event,
    /// Frozen notification admission, independent of removable event history.
    Admission,
    /// Original native event identity, retaining the same immutable Note blob.
    NativeFact,
    /// FK pin of original native/attempt source values in the shared content pool.
    NativeBody,
    /// FK pin of receipt-only direct text in the same shared content pool.
    DirectBody,
    /// Original primary-turn terminal/result, retaining its terminal blob.
    DirectResult,
    /// 05e: 终态结算同事务写下的显式通知义务资格。只表示「待登记义务」；
    /// 发送阶段与回执仍唯一归 `echo_product_notification_obligation*` / DeliveryStore。
    ResultNotice,
    /// Run deletion tombstone: the rows stay, every later write fails.
    Deletion,
}

impl TaskRecordKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::FoldResidual => "fold_residual",
            Self::Authority => "authority",
            Self::Artifact => "artifact",
            Self::Review => "review",
            Self::RawInput => "raw_input",
            Self::Event => "event",
            Self::Admission => "admission",
            Self::NativeFact => "native_fact",
            Self::NativeBody => "native_body",
            Self::DirectBody => "direct_body",
            Self::DirectResult => "direct_result",
            Self::ResultNotice => "result_notice_v1",
            Self::Deletion => "deletion",
        }
    }
}

/// Stable record id of one committed event row.
///
/// `echo_product_task_record` is keyed by `(run_id, record_kind, record_id)` and
/// `record_id` is TEXT, so the journal sequence is written as a fixed-width
/// zero-padded decimal: unique per run, identical for the same sequence, and
/// lexicographically ordered exactly like the numeric sequence it encodes (the
/// `position` BLOB stays the primary order key; this is its tiebreaker and the
/// row identity a subscription cursor can name).
/// Encode one committed event sequence as its row id.
pub(crate) fn event_record_id(sequence: u64) -> String {
    format!("{sequence:020}")
}

/// Run deletion tombstone payload.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct TaskRuntimeDeletion {
    pub(crate) operation_id: String,
    #[serde(with = "echo_agent::utils::time::local_rfc3339")]
    pub(crate) deleted_at: DateTime<Utc>,
}

/// Durable bookkeeping kept in the `authority` record row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskRuntimeAuthorityRecord {
    pub(crate) run_id: String,
    pub(crate) conversation_id: String,
    /// Highest journal sequence folded into this state.
    pub(crate) head_sequence: u64,
    /// Committed run revision (the CAS token of `echo_product_task_run`).
    pub(crate) revision: u64,
    /// Scope/workspace that owns the run, so a moved database is detectable.
    pub(crate) scope_id: String,
}

/// Current TaskRuntime state recovered from the business rows.
///
/// `fold` is the same value the reducer keeps in memory, so every command path
/// keeps using the original domain transition rules; everything else here is
/// the durable bookkeeping that the file journal used to provide.
#[derive(Debug, Clone)]
pub(crate) struct TaskRuntimeCurrentState {
    pub(crate) fold: EventFoldState,
    pub(crate) revision: u64,
    pub(crate) head_sequence: u64,
    pub(crate) deletion: Option<TaskRuntimeDeletion>,
}

impl TaskRuntimeCurrentState {
    /// State of a run that has no business rows yet (revision 0, no events).
    pub(crate) fn empty() -> Self {
        Self {
            fold: EventFoldState::default(),
            revision: 0,
            head_sequence: 0,
            deletion: None,
        }
    }

    pub(crate) fn run(&self) -> Option<&TaskRun> {
        self.fold.current_run()
    }

    /// 从当前实体和非图残余直接组装，不读取或重放历史。
    pub(crate) fn run_state(&self) -> Result<RunStateSnapshot, String> {
        self.fold
            .snapshot(self.head_sequence)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn execution_profile(&self) -> TaskRunExecutionProfile {
        self.fold.execution_profile()
    }

    /// The product visibility rule for the run list/task UI.
    pub(crate) fn visible_in_task_ui(&self) -> bool {
        self.run()
            .is_some_and(|run| task_run_ui_visible(run, self.execution_profile()))
    }
}

/// Whether a run belongs in the task UI / conversation list.
///
/// Channel and cron runs are user history in their own right; ordinary
/// conversation turns remain lightweight and do not gain visibility from a graph. This is
/// the single implementation of that rule (the file store delegates here).
pub(crate) fn task_run_ui_visible(run: &TaskRun, profile: TaskRunExecutionProfile) -> bool {
    let external_trigger = run.conversation_id.starts_with("channel:")
        || run
            .conversation_id
            .starts_with(crate::scheduler::CRON_CONVERSATION_PREFIX);
    external_trigger || !profile.is_conversation_turn()
}
