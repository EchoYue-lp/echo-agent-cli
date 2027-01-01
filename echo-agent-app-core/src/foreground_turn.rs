//! Application-owned foreground turn admission and cancellation.
//!
//! The framework owns execution and same-turn steering. EKO owns the product
//! rule that one `(workspace, surface, conversation)` tuple has at most one foreground
//! turn, and that cancellation never releases that ownership before the
//! existing [`crate::chat_driver::TurnOutcome`] has settled.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use echo_agent::agent::{AgentEvent, AgentHandle, CancellationToken};
use tokio::sync::watch;

use crate::chat_driver::{
    ChatDriverEvent, ChatSink, ChatTurnError, TurnOutcome, drive_chat, drive_chat_turn,
};
use crate::chat_resources::ChatResources;
use crate::prepared_turn::PreparedUserTurn;

const TERMINAL_RETRY_LIMIT: usize = 3;
const TERMINAL_RETRY_BASE_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

pub type ForegroundTerminalProjector = Arc<
    dyn Fn(TurnOutcome) -> futures::future::BoxFuture<'static, Result<(), String>> + Send + Sync,
>;

/// Interactive product surface that owns a foreground turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, rename = "ForegroundTurnSurface")]
pub enum ForegroundTurnSurface {
    Gui,
    Tui,
    Cli,
    Channel,
    /// Application-owned cross-workspace inbox delivery.
    Agent,
}

impl fmt::Display for ForegroundTurnSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Gui => "gui",
            Self::Tui => "tui",
            Self::Cli => "cli",
            Self::Channel => "channel",
            Self::Agent => "agent",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ForegroundTurnKey {
    workspace_id: String,
    surface: ForegroundTurnSurface,
    conversation_id: String,
}

/// Read-only identity and cancellation state for an active foreground turn.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[ts(export, rename = "ForegroundTurnSnapshot")]
pub struct ForegroundTurnSnapshot {
    pub workspace_id: String,
    pub surface: ForegroundTurnSurface,
    pub conversation_id: String,
    /// Stable root identity used by the surface message and its events.
    pub root_turn_id: String,
    /// Current framework turn identity used for exact steer/cancel requests.
    pub active_turn_id: String,
    /// Exact TaskRun currently driven by the active framework turn. Surfaces
    /// use this binding for durable steer facts instead of deriving a run id
    /// from a continuation turn id.
    pub run_id: Option<String>,
    pub cancellation_requested: bool,
}

/// Terminal receipt delivered after the foreground execution future settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundTurnSettlement {
    pub workspace_id: String,
    pub surface: ForegroundTurnSurface,
    pub conversation_id: String,
    pub turn_id: String,
    pub outcome: TurnOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForegroundTurnError {
    #[error("foreground turn workspace id is empty")]
    EmptyWorkspaceId,
    #[error("foreground turn conversation id is empty")]
    EmptyConversationId,
    #[error("foreground turn id is empty")]
    EmptyTurnId,
    #[error(
        "foreground turn is busy for {surface}:{conversation_id}; active turn is {active_turn_id}"
    )]
    Busy {
        surface: ForegroundTurnSurface,
        conversation_id: String,
        active_turn_id: String,
    },
    #[error("no active foreground turn for {surface}:{conversation_id}")]
    NoActiveTurn {
        surface: ForegroundTurnSurface,
        conversation_id: String,
    },
    #[error(
        "foreground turn mismatch for {surface}:{conversation_id}; expected {expected_turn_id}, actual {actual_turn_id}"
    )]
    TurnMismatch {
        surface: ForegroundTurnSurface,
        conversation_id: String,
        expected_turn_id: String,
        actual_turn_id: String,
    },
    #[error("foreground turn admission is suspended for a workspace transition")]
    AdmissionSuspended,
    #[error(
        "foreground turn admission is suspended while conversation {conversation_id} is deleted"
    )]
    ConversationAdmissionSuspended { conversation_id: String },
    #[error("foreground turn control is shutting down")]
    ShuttingDown,
    #[error("a foreground turn is active; workspace transition admission cannot be suspended")]
    ActiveTurns,
    #[error("conversation {conversation_id} has an active foreground turn")]
    ActiveConversationTurns { conversation_id: String },
    #[error("foreground turn control state is unavailable")]
    StateUnavailable,
    #[error("foreground driver supervision requires an active Tokio runtime: {0}")]
    RuntimeUnavailable(String),
    #[error("foreground driver lease belongs to another control")]
    LeaseOwnerMismatch,
    #[error("foreground driver settlement failed: {0}")]
    DriverSettlement(String),
    #[error("execution for run {run_id} is not physically settled")]
    Observation {
        run_id: String,
        execution_id: Option<String>,
    },
}

enum ForegroundRetainedResource {
    Ordinary(Box<dyn Send>),
    Execution(Arc<Mutex<Box<dyn crate::tasks::task_runtime::store::RunDriverExecutionReceipt>>>),
}

impl ForegroundRetainedResource {
    fn release(self) {
        match self {
            Self::Ordinary(receipt) => drop(receipt),
            Self::Execution(receipt) => drop(receipt),
        }
    }
}

struct ActiveForegroundTurn {
    key: ForegroundTurnKey,
    root_turn_id: String,
    active_agent_turn_id: Mutex<String>,
    active_run_id: Mutex<Option<String>>,
    /// Bounded activity summary copied from the original TaskRun owner for
    /// cross-surface read-only status views. It is never used for admission,
    /// cancellation or settlement.
    activity_goal: Mutex<Option<String>>,
    // 原受控续接返回的前台呈现值；不持久化、不参与准入，也不改写有限回合receipt。
    continuation_outcome: Mutex<Option<(String, TurnOutcome)>>,
    cancel: CancellationToken,
    settlement_tx: watch::Sender<Option<ForegroundTurnSettlement>>,
    terminal_debt_tx: watch::Sender<Option<ForegroundTerminalDebt>>,
    observation_tx: watch::Sender<Option<ChatTurnError>>,
    retained_resources: Mutex<Vec<ForegroundRetainedResource>>,
    projection_owner: Mutex<Option<crate::tool_execution_projection::ToolProjectionOwner>>,
    preview: Mutex<Option<Arc<crate::chat_preview::ChatPreviewHub>>>,
    driver_started: AtomicBool,
    physical_result_observed: AtomicBool,
    settlement_owner_started: AtomicBool,
    input_observers: Mutex<ForegroundInputObservers>,
}

#[derive(Debug, Clone)]
struct ForegroundTerminalDebt {
    outcome: TurnOutcome,
    failures: Vec<String>,
}

impl ForegroundTerminalDebt {
    fn error(&self) -> ForegroundTurnError {
        ForegroundTurnError::DriverSettlement(format!(
            "foreground durable terminal debt for {:?}: {}",
            self.outcome,
            self.failures.join("; ")
        ))
    }
}

struct ForegroundInputObservers {
    admission_open: bool,
    tasks: tokio::task::JoinSet<Result<(), String>>,
    terminal_projectors: Vec<ForegroundTerminalProjector>,
}

impl Default for ForegroundInputObservers {
    fn default() -> Self {
        Self {
            admission_open: true,
            tasks: tokio::task::JoinSet::new(),
            terminal_projectors: Vec::new(),
        }
    }
}

impl ActiveForegroundTurn {
    fn retain_observation(&self, error: ChatTurnError) {
        let hooks = {
            let resources = self
                .retained_resources
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.observation_tx.send_replace(Some(error.clone()));
            resources
                .iter()
                .filter_map(|receipt| match receipt {
                    ForegroundRetainedResource::Execution(receipt) => Some(receipt.clone()),
                    ForegroundRetainedResource::Ordinary(_) => None,
                })
                .collect::<Vec<_>>()
        };
        let (run, execution) = match &error {
            ChatTurnError::Observation {
                run_id,
                execution_id,
            } => (run_id.clone(), execution_id.clone()),
            _ => (
                self.active_run_id
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
                    .unwrap_or_else(|| self.root_turn_id.clone()),
                None,
            ),
        };
        // Exact original lease hooks, outside the foreground resource monitor.
        for hook in hooks {
            hook.lock()
                .unwrap_or_else(|error| error.into_inner())
                .observe_unsettled(&run, execution.as_deref());
        }
    }

    fn active_agent_turn_id(&self) -> String {
        self.active_agent_turn_id
            .lock()
            .map(|turn_id| turn_id.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    fn activity_goal(&self) -> Option<String> {
        self.activity_goal
            .lock()
            .map(|goal| goal.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    fn snapshot(&self) -> ForegroundTurnSnapshot {
        ForegroundTurnSnapshot {
            workspace_id: self.key.workspace_id.clone(),
            surface: self.key.surface,
            conversation_id: self.key.conversation_id.clone(),
            root_turn_id: self.root_turn_id.clone(),
            active_turn_id: self.active_agent_turn_id(),
            run_id: self
                .active_run_id
                .lock()
                .map(|run_id| run_id.clone())
                .unwrap_or_else(|poisoned| poisoned.into_inner().clone()),
            cancellation_requested: self.cancel.is_cancelled(),
        }
    }

    async fn close_input_lifecycle(&self) -> (Vec<String>, Vec<ForegroundTerminalProjector>) {
        let (mut tasks, terminal_projectors) = {
            let mut observers = self
                .input_observers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            observers.admission_open = false;
            (
                std::mem::take(&mut observers.tasks),
                std::mem::take(&mut observers.terminal_projectors),
            )
        };
        let mut failures = Vec::new();
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failures.push(error),
                Err(error) => failures.push(error.to_string()),
            }
        }
        (failures, terminal_projectors)
    }

    fn record_terminal_debt(&self, outcome: TurnOutcome, failures: Vec<String>) {
        self.cancel.cancel();
        if let Ok(mut observers) = self.input_observers.lock() {
            observers.admission_open = false;
        }
        self.terminal_debt_tx
            .send_replace(Some(ForegroundTerminalDebt { outcome, failures }));
    }
}

tokio::task_local! {
    static CURRENT_FOREGROUND_TURN: Arc<ActiveForegroundTurn>;
}

/// Cloneable reference to the existing foreground turn authority. It carries
/// the exact admitted entry across supervisor task boundaries without creating
/// a second lookup or lifecycle owner.
#[derive(Clone)]
pub(crate) struct ForegroundTurnProgress(Arc<ActiveForegroundTurn>);

impl ForegroundTurnProgress {
    pub(crate) fn record_continuation_outcome(
        &self,
        run_id: &str,
        outcome: TurnOutcome,
    ) -> Result<(), String> {
        if self.0.physical_result_observed.load(Ordering::Acquire)
            || self.0.settlement_owner_started.load(Ordering::Acquire)
            || (outcome == TurnOutcome::Completed && self.0.cancel.is_cancelled())
        {
            return Err(
                "foreground continuation observation arrived after its owner stopped".to_string(),
            );
        }
        let active_run = self
            .0
            .active_run_id
            .lock()
            .map_err(|_| "foreground run binding is unavailable".to_string())?;
        if active_run.as_deref() != Some(run_id) {
            return Err("foreground continuation does not own the bound run".to_string());
        }
        *self
            .0
            .continuation_outcome
            .lock()
            .map_err(|_| "foreground continuation projection is unavailable".to_string())? =
            Some((run_id.to_string(), outcome));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn bind_run_turn(&self, run_id: &str, turn_id: &str) {
        self.bind_run_turn_with_goal(run_id, turn_id, None);
    }

    pub(crate) fn bind_run_turn_with_goal(&self, run_id: &str, turn_id: &str, goal: Option<&str>) {
        if run_id.trim().is_empty() || turn_id.trim().is_empty() {
            return;
        }
        let mut current = self
            .0
            .active_agent_turn_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *current = turn_id.to_string();
        let mut current_run = self
            .0
            .active_run_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if current_run.as_deref() != Some(run_id) {
            *self
                .0
                .continuation_outcome
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        *current_run = Some(run_id.to_string());
        if let Ok(mut activity_goal) = self.0.activity_goal.lock() {
            *activity_goal = goal
                .filter(|goal| !goal.trim().is_empty())
                .map(|goal| goal.chars().take(2_000).collect());
        }
    }

    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.0.cancel.clone()
    }

    /// Run one finite continuation invocation under the original foreground
    /// entry. This restores the task-local identity across supervisor spawns,
    /// but deliberately carries no settlement capability.
    pub(crate) async fn scope_chat<Execute, ExecuteFuture>(
        &self,
        resources: Arc<ChatResources>,
        execute: Execute,
    ) -> Result<crate::chat_driver::RunTurnDriveOutcome, ChatTurnError>
    where
        Execute: FnOnce(Arc<ChatResources>) -> ExecuteFuture,
        ExecuteFuture: std::future::Future<
                Output = Result<crate::chat_driver::RunTurnDriveOutcome, ChatTurnError>,
            >,
    {
        let cancel = self.cancellation_token();
        let delivery = Arc::new(DownstreamDeliveryState::default());
        let sink: Arc<dyn ChatSink> = Arc::new(CancellationAwareChatSink {
            inner: Arc::clone(&resources.sink),
            cancel: cancel.clone(),
            delivery: Arc::clone(&delivery),
        });
        let controlled_resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: resources.execution_scope.clone(),
            workspace_io_receipt: resources.workspace_io_receipt.clone(),
            pool: resources.pool.clone(),
            store: resources.store.clone(),
            sink,
            webhook_emitter: resources.webhook_emitter.clone(),
            conv_id: resources.conv_id.clone(),
            root_message_id: resources.root_message_id.clone(),
            attachments: resources.attachments.clone(),
            cancel,
            review_integration: resources.review_integration.clone(),
            memory_generation: resources.memory_generation.clone(),
            human_loop_provider: resources.human_loop_provider.clone(),
        });
        let memory_generation = resources.memory_generation.clone();
        let result = CURRENT_FOREGROUND_TURN
            .scope(Arc::clone(&self.0), execute(controlled_resources))
            .await;
        if let Some(error) = result.as_ref().err().filter(|error| error.is_observation()) {
            self.0.retain_observation(error.clone());
            return result;
        }
        if let Some(generation) = memory_generation {
            let receipt = generation.settle_hot_memory_projection().await;
            if receipt.status
                == crate::evolution::review_integration::MemoryProjectionSettlementStatus::Degraded
            {
                tracing::warn!(error = ?receipt.error, "foreground hot-memory projection remains pending");
            }
        }
        if !delivery.terminal_delivery_failed() {
            return result;
        }
        result.map(|outcome| match outcome {
            crate::chat_driver::RunTurnDriveOutcome::Driven(mut receipt) => {
                receipt.outcome = TurnOutcome::Failed(delivery.failure());
                crate::chat_driver::RunTurnDriveOutcome::Driven(receipt)
            }
            crate::chat_driver::RunTurnDriveOutcome::Deferred => {
                crate::chat_driver::RunTurnDriveOutcome::Deferred
            }
        })
    }
}

pub(crate) fn current_foreground_progress() -> Option<ForegroundTurnProgress> {
    CURRENT_FOREGROUND_TURN
        .try_with(|entry| ForegroundTurnProgress(Arc::clone(entry)))
        .ok()
}

type ForegroundShutdownResult = Result<(), ForegroundTurnError>;

#[derive(Default)]
enum ForegroundShutdownState {
    #[default]
    Open,
    Running(watch::Receiver<Option<ForegroundShutdownResult>>),
    Settled(ForegroundShutdownResult),
}

impl ForegroundShutdownState {
    fn is_running(&self) -> bool {
        matches!(self, Self::Running(_))
    }
}

#[derive(Default)]
struct ForegroundTurnState {
    active: HashMap<ForegroundTurnKey, Arc<ActiveForegroundTurn>>,
    drivers: tokio::task::JoinSet<()>,
    driver_failures: Vec<String>,
    shutdown: ForegroundShutdownState,
    shutdown_owner: Option<tokio::task::JoinHandle<()>>,
    admission_suspended: bool,
    suspended_conversations: HashSet<(String, String)>,
    shutting_down: bool,
}

#[derive(Default)]
struct ForegroundTurnControlInner {
    state: Mutex<ForegroundTurnState>,
    lifecycle_retention: Mutex<std::sync::Weak<crate::runtime::ApplicationLifecycleRetention>>,
}

/// Single application authority for foreground turn identity and cancellation.
#[derive(Clone, Default)]
pub struct ForegroundTurnControl {
    inner: Arc<ForegroundTurnControlInner>,
}

/// Weak observation of the same control. It owns no admission, settlement or
/// mutable scope, and cannot keep an Agent/provider/control reference cycle alive.
#[derive(Clone)]
pub struct WeakForegroundTurnControl {
    inner: std::sync::Weak<ForegroundTurnControlInner>,
}

impl WeakForegroundTurnControl {
    pub(crate) fn upgrade(&self) -> Option<ForegroundTurnControl> {
        self.inner
            .upgrade()
            .map(|inner| ForegroundTurnControl { inner })
    }
}

/// Ordered generation receipts for one foreground execution. TaskRuntime is
/// retained first; memory evolution is appended by the Memory integration;
/// the pool receipt is held separately and released before this stack.
#[must_use]
pub struct ForegroundExecutionReceipts {
    generations: Vec<Box<dyn Send>>,
}

impl ForegroundExecutionReceipts {
    pub fn new(
        task_runtime: Option<crate::tasks::task_runtime::store::TaskRuntimeGenerationReceipt>,
    ) -> Self {
        let mut receipts = Self {
            generations: Vec::new(),
        };
        if let Some(receipt) = task_runtime {
            receipts.retain(receipt);
        }
        receipts
    }

    pub fn retain<Receipt>(&mut self, receipt: Receipt)
    where
        Receipt: Send + 'static,
    {
        self.generations.push(Box::new(receipt));
    }

    pub fn release_lifo(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        while self.generations.pop().is_some() {}
    }
}

impl Drop for ForegroundExecutionReceipts {
    fn drop(&mut self) {
        self.release_inner();
    }
}

/// Pauses new foreground turns while an application workspace transition is
/// settling. The active-turn check and suspension bit share one mutex, closing
/// the gap where a turn could enter after a read-only idle snapshot.
#[must_use]
pub(crate) struct ForegroundAdmissionSuspension {
    control: ForegroundTurnControl,
    active: bool,
}

impl Drop for ForegroundAdmissionSuspension {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = self
            .control
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.shutting_down {
            state.admission_suspended = false;
        }
        self.active = false;
    }
}

/// Prevents any surface from starting a turn for one conversation while its
/// application-owned resources are being deleted.
#[must_use]
pub(crate) struct ForegroundConversationSuspension {
    control: ForegroundTurnControl,
    workspace_id: String,
    conversation_id: String,
    active: bool,
}

impl Drop for ForegroundConversationSuspension {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = self
            .control
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .suspended_conversations
            .remove(&(self.workspace_id.clone(), self.conversation_id.clone()));
        self.active = false;
    }
}

impl ForegroundTurnControl {
    pub fn downgrade(&self) -> WeakForegroundTurnControl {
        WeakForegroundTurnControl {
            inner: Arc::downgrade(&self.inner),
        }
    }

    pub(crate) fn bind_lifecycle_retention(
        &self,
        root: &Arc<crate::runtime::ApplicationLifecycleRetention>,
    ) {
        *self
            .inner
            .lifecycle_retention
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Arc::downgrade(root);
    }

    pub(crate) fn has_retained_observation(&self) -> bool {
        self.inner
            .state
            .lock()
            .map(|state| {
                state
                    .active
                    .values()
                    .any(|entry| entry.observation_tx.borrow().is_some())
            })
            .unwrap_or(true)
    }

    pub fn supervise_input_lifecycle_scoped<Fut>(
        &self,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_turn_id: &str,
        observer: Fut,
        terminal_projector: ForegroundTerminalProjector,
    ) -> Result<(), ForegroundTurnError>
    where
        Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        let entry =
            self.input_lifecycle_entry(workspace_id, surface, conversation_id, expected_turn_id)?;
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|error| ForegroundTurnError::RuntimeUnavailable(error.to_string()))?;
        let mut observers = entry
            .input_observers
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        if !observers.admission_open {
            return Err(ForegroundTurnError::DriverSettlement(
                "foreground input lifecycle admission is closed".to_string(),
            ));
        }
        observers.terminal_projectors.push(terminal_projector);
        observers.tasks.spawn_on(observer, &runtime);
        Ok(())
    }

    pub fn supervise_input_observer_scoped<Fut>(
        &self,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_turn_id: &str,
        observer: Fut,
    ) -> Result<(), ForegroundTurnError>
    where
        Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        let entry =
            self.input_lifecycle_entry(workspace_id, surface, conversation_id, expected_turn_id)?;
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|error| ForegroundTurnError::RuntimeUnavailable(error.to_string()))?;
        let mut observers = entry
            .input_observers
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        if !observers.admission_open {
            return Err(ForegroundTurnError::DriverSettlement(
                "foreground input observer admission is closed".to_string(),
            ));
        }
        observers.tasks.spawn_on(observer, &runtime);
        Ok(())
    }

    fn input_lifecycle_entry(
        &self,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_turn_id: &str,
    ) -> Result<Arc<ActiveForegroundTurn>, ForegroundTurnError> {
        let key = ForegroundTurnKey {
            workspace_id: workspace_id.to_string(),
            surface,
            conversation_id: conversation_id.to_string(),
        };
        let entry = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?
            .active
            .get(&key)
            .cloned()
            .ok_or_else(|| ForegroundTurnError::NoActiveTurn {
                surface,
                conversation_id: conversation_id.to_string(),
            })?;
        let actual_turn_id = entry.active_agent_turn_id();
        if actual_turn_id != expected_turn_id {
            return Err(ForegroundTurnError::TurnMismatch {
                surface,
                conversation_id: conversation_id.to_string(),
                expected_turn_id: expected_turn_id.to_string(),
                actual_turn_id,
            });
        }
        Ok(entry)
    }

    /// Acquire one exact foreground turn. The returned lease owns its token.
    pub fn begin(
        &self,
        surface: ForegroundTurnSurface,
        conversation_id: impl Into<String>,
        turn_id: impl Into<String>,
    ) -> Result<ForegroundTurnLease, ForegroundTurnError> {
        self.begin_scoped("global", surface, conversation_id, turn_id)
    }

    /// Acquire one exact workspace-qualified foreground turn.
    pub fn begin_scoped(
        &self,
        workspace_id: impl Into<String>,
        surface: ForegroundTurnSurface,
        conversation_id: impl Into<String>,
        turn_id: impl Into<String>,
    ) -> Result<ForegroundTurnLease, ForegroundTurnError> {
        let workspace_id = workspace_id.into();
        if workspace_id.trim().is_empty() {
            return Err(ForegroundTurnError::EmptyWorkspaceId);
        }
        let conversation_id = conversation_id.into();
        if conversation_id.trim().is_empty() {
            return Err(ForegroundTurnError::EmptyConversationId);
        }
        let turn_id = turn_id.into();
        if turn_id.trim().is_empty() {
            return Err(ForegroundTurnError::EmptyTurnId);
        }
        let key = ForegroundTurnKey {
            workspace_id,
            surface,
            conversation_id,
        };
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        if state.shutting_down {
            return Err(ForegroundTurnError::ShuttingDown);
        }
        if state.admission_suspended {
            return Err(ForegroundTurnError::AdmissionSuspended);
        }
        if state
            .suspended_conversations
            .contains(&(key.workspace_id.clone(), key.conversation_id.clone()))
        {
            return Err(ForegroundTurnError::ConversationAdmissionSuspended {
                conversation_id: key.conversation_id,
            });
        }
        let conflict = state.active.values().find(|existing| {
            existing.key.workspace_id == key.workspace_id
                && existing.key.conversation_id == key.conversation_id
        });
        if let Some(existing) = conflict {
            return Err(ForegroundTurnError::Busy {
                surface,
                conversation_id: key.conversation_id.clone(),
                active_turn_id: existing.active_agent_turn_id(),
            });
        }
        let cancel = CancellationToken::new();
        let (settlement_tx, _) = watch::channel(None);
        let (terminal_debt_tx, _) = watch::channel(None);
        let (observation_tx, _) = watch::channel(None);
        let entry = Arc::new(ActiveForegroundTurn {
            key: key.clone(),
            root_turn_id: turn_id.clone(),
            active_agent_turn_id: Mutex::new(turn_id),
            active_run_id: Mutex::new(None),
            activity_goal: Mutex::new(None),
            continuation_outcome: Mutex::new(None),
            cancel,
            settlement_tx,
            terminal_debt_tx,
            observation_tx,
            retained_resources: Mutex::new(Vec::new()),
            projection_owner: Mutex::new(None),
            preview: Mutex::new(None),
            driver_started: AtomicBool::new(false),
            physical_result_observed: AtomicBool::new(false),
            settlement_owner_started: AtomicBool::new(false),
            input_observers: Mutex::new(ForegroundInputObservers::default()),
        });
        state.active.insert(key, Arc::clone(&entry));
        Ok(ForegroundTurnLease {
            control: self.clone(),
            entry,
            settled: false,
        })
    }

    /// Snapshot the active turn for one exact product scope.
    pub fn snapshot(
        &self,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
    ) -> Option<ForegroundTurnSnapshot> {
        self.snapshot_scoped("global", surface, conversation_id)
    }

    pub fn snapshot_scoped(
        &self,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
    ) -> Option<ForegroundTurnSnapshot> {
        let state = self.inner.state.lock().ok()?;
        state
            .active
            .get(&ForegroundTurnKey {
                workspace_id: workspace_id.to_string(),
                surface,
                conversation_id: conversation_id.to_string(),
            })
            .map(|entry| entry.snapshot())
    }

    /// Read the bounded activity summary captured by the original TaskRun
    /// owner for one exact foreground snapshot.
    pub(crate) fn activity_goal_for(&self, snapshot: &ForegroundTurnSnapshot) -> Option<String> {
        let state = self.inner.state.lock().ok()?;
        state
            .active
            .get(&ForegroundTurnKey {
                workspace_id: snapshot.workspace_id.clone(),
                surface: snapshot.surface,
                conversation_id: snapshot.conversation_id.clone(),
            })
            .filter(|entry| entry.root_turn_id == snapshot.root_turn_id)
            .and_then(|entry| entry.activity_goal())
    }

    /// The original GUI turn can supply a read-only snapshot of its current draft.
    pub fn preview_snapshot(
        &self,
        workspace_id: &str,
        workspace_generation: &str,
        conversation_id: &str,
        expected_root_turn_id: &str,
        expected_active_turn_id: &str,
    ) -> Option<crate::chat_preview::ChatPreviewSnapshot> {
        let entry = self
            .inner
            .state
            .lock()
            .ok()?
            .active
            .get(&ForegroundTurnKey {
                workspace_id: workspace_id.to_owned(),
                surface: ForegroundTurnSurface::Gui,
                conversation_id: conversation_id.to_owned(),
            })?
            .clone();
        if entry.root_turn_id != expected_root_turn_id || entry.cancel.is_cancelled() {
            return None;
        }
        if entry.active_agent_turn_id() != expected_active_turn_id {
            return None;
        }
        let preview = entry.preview.lock().ok()?.clone()?;
        let snapshot = preview.snapshot(
            workspace_generation,
            expected_root_turn_id,
            expected_active_turn_id,
        )?;
        (!entry.cancel.is_cancelled() && entry.active_agent_turn_id() == expected_active_turn_id)
            .then_some(snapshot)
    }

    /// Capture original coordinates and their producer/I/O receipt under the
    /// same active-entry lock. A later settlement may release its own copy,
    /// while this observer keeps the original workspace pinned through commit.
    pub(crate) fn projection_sources(
        &self,
        conversation_id: &str,
        message_id: &str,
        turn_id: &str,
    ) -> Result<
        Vec<(
            ForegroundTurnSnapshot,
            crate::tool_execution_projection::ToolProjectionOwner,
        )>,
        ForegroundTurnError,
    > {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        let mut sources = Vec::new();
        for entry in state.active.values() {
            let snapshot = entry.snapshot();
            if snapshot.conversation_id != conversation_id
                || (snapshot.root_turn_id != message_id && snapshot.active_turn_id != turn_id)
            {
                continue;
            }
            let owner = entry
                .projection_owner
                .lock()
                .map_err(|_| ForegroundTurnError::StateUnavailable)?
                .clone()
                .ok_or_else(|| {
                    ForegroundTurnError::DriverSettlement(
                        "original foreground tool owner receipt is unavailable".into(),
                    )
                })?;
            sources.push((snapshot, owner));
        }
        Ok(sources)
    }

    #[cfg(test)]
    pub(crate) fn bind_projection_owner_for_test(
        &self,
        snapshot: &ForegroundTurnSnapshot,
        owner: crate::tool_execution_projection::ToolProjectionOwner,
    ) -> Result<(), ForegroundTurnError> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        let entry = state
            .active
            .get(&ForegroundTurnKey {
                workspace_id: snapshot.workspace_id.clone(),
                surface: snapshot.surface,
                conversation_id: snapshot.conversation_id.clone(),
            })
            .ok_or(ForegroundTurnError::StateUnavailable)?;
        if entry.root_turn_id != snapshot.root_turn_id {
            return Err(ForegroundTurnError::LeaseOwnerMismatch);
        }
        *entry
            .projection_owner
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)? = Some(owner);
        Ok(())
    }

    /// Snapshot every active turn for one surface in deterministic order.
    pub fn snapshots(
        &self,
        surface: ForegroundTurnSurface,
    ) -> Result<Vec<ForegroundTurnSnapshot>, ForegroundTurnError> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        let mut snapshots = state
            .active
            .values()
            .filter(|entry| entry.key.surface == surface)
            .map(|entry| entry.snapshot())
            .collect::<Vec<_>>();
        snapshots.sort_by(|left, right| {
            left.workspace_id
                .cmp(&right.workspace_id)
                .then_with(|| left.conversation_id.cmp(&right.conversation_id))
                .then_with(|| left.root_turn_id.cmp(&right.root_turn_id))
        });
        Ok(snapshots)
    }

    /// Snapshot every active surface for one workspace.
    pub fn snapshots_for_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<ForegroundTurnSnapshot>, ForegroundTurnError> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        let mut snapshots = state
            .active
            .values()
            .filter(|entry| entry.key.workspace_id == workspace_id)
            .map(|entry| entry.snapshot())
            .collect::<Vec<_>>();
        snapshots.sort_by(|left, right| {
            left.conversation_id
                .cmp(&right.conversation_id)
                .then_with(|| left.root_turn_id.cmp(&right.root_turn_id))
        });
        Ok(snapshots)
    }

    /// Snapshot every active surface for one exact workspace conversation.
    pub fn snapshots_for_conversation_scoped(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<Vec<ForegroundTurnSnapshot>, ForegroundTurnError> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        let mut snapshots = state
            .active
            .values()
            .filter(|entry| {
                entry.key.workspace_id == workspace_id
                    && entry.key.conversation_id == conversation_id
            })
            .map(|entry| entry.snapshot())
            .collect::<Vec<_>>();
        snapshots.sort_by(|left, right| {
            left.surface
                .to_string()
                .cmp(&right.surface.to_string())
                .then_with(|| left.root_turn_id.cmp(&right.root_turn_id))
        });
        Ok(snapshots)
    }

    /// Subscribe to settlement without requesting cancellation.
    pub fn settlement_waiter_scoped(
        &self,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_root_turn_id: &str,
    ) -> Result<ForegroundTurnSettlementWaiter, ForegroundTurnError> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        let entry = state
            .active
            .get(&ForegroundTurnKey {
                workspace_id: workspace_id.to_string(),
                surface,
                conversation_id: conversation_id.to_string(),
            })
            .ok_or_else(|| ForegroundTurnError::NoActiveTurn {
                surface,
                conversation_id: conversation_id.to_string(),
            })?;
        if entry.root_turn_id != expected_root_turn_id {
            return Err(ForegroundTurnError::TurnMismatch {
                surface,
                conversation_id: conversation_id.to_string(),
                expected_turn_id: expected_root_turn_id.to_string(),
                actual_turn_id: entry.root_turn_id.clone(),
            });
        }
        Ok(ForegroundTurnSettlementWaiter {
            settlement_rx: entry.settlement_tx.subscribe(),
            terminal_debt_rx: entry.terminal_debt_tx.subscribe(),
            observation_rx: entry.observation_tx.subscribe(),
        })
    }

    /// True when any surface owns a turn for this conversation.
    pub fn has_active_conversation(&self, conversation_id: &str) -> bool {
        match self.inner.state.lock() {
            Ok(state) => state
                .active
                .keys()
                .any(|key| key.conversation_id == conversation_id),
            Err(_) => true,
        }
    }

    pub fn has_active_turns(&self) -> bool {
        match self.inner.state.lock() {
            Ok(mut state) => {
                Self::collect_finished_drivers(&mut state);
                !state.active.is_empty() || !state.drivers.is_empty() || state.shutdown.is_running()
            }
            Err(_) => true,
        }
    }

    /// Close admission for one conversation only when every surface is idle.
    /// The active-turn check and suspension marker share the same mutex as
    /// [`Self::begin`], so no turn can enter between them.
    #[cfg(test)]
    pub(crate) fn suspend_conversation_admission_if_idle(
        &self,
        conversation_id: &str,
    ) -> Result<ForegroundConversationSuspension, ForegroundTurnError> {
        self.suspend_conversation_admission_if_idle_scoped("global", conversation_id)
    }

    /// Close admission for one exact workspace conversation only when every
    /// surface is idle. A same-id conversation in another workspace remains
    /// independent.
    pub(crate) fn suspend_conversation_admission_if_idle_scoped(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<ForegroundConversationSuspension, ForegroundTurnError> {
        if workspace_id.trim().is_empty() {
            return Err(ForegroundTurnError::EmptyWorkspaceId);
        }
        if conversation_id.trim().is_empty() {
            return Err(ForegroundTurnError::EmptyConversationId);
        }
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        if state.shutting_down {
            return Err(ForegroundTurnError::ShuttingDown);
        }
        if state
            .active
            .keys()
            .any(|key| key.workspace_id == workspace_id && key.conversation_id == conversation_id)
        {
            return Err(ForegroundTurnError::ActiveConversationTurns {
                conversation_id: conversation_id.to_string(),
            });
        }
        state
            .suspended_conversations
            .insert((workspace_id.to_string(), conversation_id.to_string()));
        Ok(ForegroundConversationSuspension {
            control: self.clone(),
            workspace_id: workspace_id.to_string(),
            conversation_id: conversation_id.to_string(),
            active: true,
        })
    }

    fn collect_finished_drivers(state: &mut ForegroundTurnState) {
        while let Some(result) = state.drivers.try_join_next() {
            if let Err(error) = result {
                let message = error.to_string();
                tracing::error!(%error, "foreground driver failed to join");
                state.driver_failures.push(message);
            }
        }
    }

    fn register_terminal_projector(
        entry: &Arc<ActiveForegroundTurn>,
        projector: ForegroundTerminalProjector,
    ) -> Result<(), ForegroundTurnError> {
        let mut observers = entry
            .input_observers
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        if !observers.admission_open {
            return Err(ForegroundTurnError::DriverSettlement(
                "foreground terminal projector admission is closed".to_string(),
            ));
        }
        observers.terminal_projectors.push(projector);
        Ok(())
    }

    fn start_settlement_owner(
        &self,
        entry: Arc<ActiveForegroundTurn>,
        outcome: TurnOutcome,
    ) -> Result<ForegroundTurnSettlementWaiter, ForegroundTurnError> {
        if let Some(error) = entry.observation_tx.borrow().as_ref() {
            return Err(ForegroundTurnError::DriverSettlement(error.to_string()));
        }
        let waiter = ForegroundTurnSettlementWaiter {
            settlement_rx: entry.settlement_tx.subscribe(),
            terminal_debt_rx: entry.terminal_debt_tx.subscribe(),
            observation_rx: entry.observation_tx.subscribe(),
        };
        let runtime = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime,
            Err(error) => {
                if entry
                    .settlement_owner_started
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    return Ok(waiter);
                }
                let detail = format!("foreground settlement runtime unavailable: {error}");
                entry.record_terminal_debt(outcome, vec![detail.clone()]);
                if let Ok(mut state) = self.inner.state.lock() {
                    state.driver_failures.push(detail);
                }
                return Ok(waiter);
            }
        };
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        let owns_entry = state
            .active
            .get(&entry.key)
            .is_some_and(|active| Arc::ptr_eq(active, &entry));
        if !owns_entry {
            return Err(ForegroundTurnError::LeaseOwnerMismatch);
        }
        if entry
            .settlement_owner_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(waiter);
        }
        let control = self.clone();
        state.drivers.spawn_on(
            async move {
                control.settle_entry_owned(entry, outcome).await;
            },
            &runtime,
        );
        Ok(waiter)
    }

    async fn settle_entry_owned(&self, entry: Arc<ActiveForegroundTurn>, outcome: TurnOutcome) {
        let (observer_failures, mut projectors) = entry.close_input_lifecycle().await;
        let outcome = observer_failures.first().map_or(outcome, |_| {
            TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                "input_observer",
                observer_failures.join("; "),
            ))
        });
        let mut failures = observer_failures;
        for retry in 0..TERMINAL_RETRY_LIMIT {
            let mut retry_projectors = Vec::new();
            let mut attempt_failures = Vec::new();
            for projector in projectors {
                match projector(outcome.clone()).await {
                    Ok(()) => {}
                    Err(error) => {
                        attempt_failures.push(error);
                        retry_projectors.push(projector);
                    }
                }
            }
            projectors = retry_projectors;
            if projectors.is_empty() {
                self.settle(&entry, outcome);
                return;
            }
            failures = attempt_failures;
            entry.cancel.cancel();
            if retry.saturating_add(1) < TERMINAL_RETRY_LIMIT {
                let multiplier = u32::try_from(retry.saturating_add(1)).unwrap_or(u32::MAX);
                tokio::time::sleep(TERMINAL_RETRY_BASE_DELAY.saturating_mul(multiplier)).await;
            }
        }
        if failures.is_empty() {
            failures.push("foreground terminal projector exhausted retry budget".to_string());
        }
        tracing::error!(errors = %failures.join("; "), "foreground durable terminal debt retained");
        entry.record_terminal_debt(outcome, failures);
    }

    /// Transfer one accepted foreground lease into the canonical application
    /// owner. The operation future may retain pool and memory-generation
    /// receipts; they remain live even if the surface caller drops its stream.
    /// Finished drivers are collected on each admission and shutdown drains the
    /// same `JoinSet`, so no detached cleanup owner is created.
    pub fn supervise<F, Fut>(
        &self,
        lease: ForegroundTurnLease,
        operation: F,
    ) -> Result<(), ForegroundTurnError>
    where
        F: FnOnce(ForegroundTurnLease) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        if !Arc::ptr_eq(&self.inner, &lease.control.inner) {
            return Self::reject_supervision(
                lease,
                operation,
                ForegroundTurnError::LeaseOwnerMismatch,
            );
        }
        let runtime = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime,
            Err(error) => {
                return Self::reject_supervision(
                    lease,
                    operation,
                    ForegroundTurnError::RuntimeUnavailable(error.to_string()),
                );
            }
        };
        let mut state = match self.inner.state.lock() {
            Ok(state) => state,
            Err(_) => {
                return Self::reject_supervision(
                    lease,
                    operation,
                    ForegroundTurnError::StateUnavailable,
                );
            }
        };
        if state.shutting_down {
            drop(state);
            return Self::reject_supervision(lease, operation, ForegroundTurnError::ShuttingDown);
        }
        let owns_active_lease = state
            .active
            .get(&lease.entry.key)
            .is_some_and(|entry| Arc::ptr_eq(entry, &lease.entry));
        if !owns_active_lease {
            drop(state);
            return Self::reject_supervision(
                lease,
                operation,
                ForegroundTurnError::LeaseOwnerMismatch,
            );
        }
        Self::collect_finished_drivers(&mut state);
        state.drivers.spawn_on(operation(lease), &runtime);
        Ok(())
    }

    fn reject_supervision<F>(
        mut lease: ForegroundTurnLease,
        operation: F,
        error: ForegroundTurnError,
    ) -> Result<(), ForegroundTurnError> {
        let message = error.to_string();
        drop(operation);
        let outcome = TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
            "foreground_supervision",
            message,
        ));
        if let Err(settlement_error) = lease
            .control
            .start_settlement_owner(Arc::clone(&lease.entry), outcome.clone())
        {
            lease
                .entry
                .record_terminal_debt(outcome, vec![settlement_error.to_string()]);
        }
        lease.settled = true;
        Err(error)
    }

    /// Atomically verify idleness and suspend new foreground admission.
    pub(crate) fn suspend_admission_if_idle(
        &self,
    ) -> Result<ForegroundAdmissionSuspension, ForegroundTurnError> {
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        if state.shutting_down {
            return Err(ForegroundTurnError::ShuttingDown);
        }
        if state.admission_suspended {
            return Err(ForegroundTurnError::AdmissionSuspended);
        }
        Self::collect_finished_drivers(&mut state);
        if !state.active.is_empty() || !state.drivers.is_empty() {
            return Err(ForegroundTurnError::ActiveTurns);
        }
        state.admission_suspended = true;
        Ok(ForegroundAdmissionSuspension {
            control: self.clone(),
            active: true,
        })
    }

    /// Request cancellation only when the caller's turn id is still current.
    ///
    /// The returned waiter observes settlement; requesting cancellation does
    /// not remove ownership from the registry.
    pub fn request_cancel(
        &self,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_turn_id: &str,
    ) -> Result<ForegroundTurnSettlementWaiter, ForegroundTurnError> {
        self.request_cancel_scoped("global", surface, conversation_id, expected_turn_id)
    }

    pub fn request_cancel_scoped(
        &self,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_turn_id: &str,
    ) -> Result<ForegroundTurnSettlementWaiter, ForegroundTurnError> {
        let key = ForegroundTurnKey {
            workspace_id: workspace_id.to_string(),
            surface,
            conversation_id: conversation_id.to_string(),
        };
        let entry =
            {
                let state = self
                    .inner
                    .state
                    .lock()
                    .map_err(|_| ForegroundTurnError::StateUnavailable)?;
                state.active.get(&key).cloned().ok_or_else(|| {
                    ForegroundTurnError::NoActiveTurn {
                        surface,
                        conversation_id: conversation_id.to_string(),
                    }
                })?
            };
        let active_turn_id = entry.active_agent_turn_id();
        if active_turn_id != expected_turn_id {
            return Err(ForegroundTurnError::TurnMismatch {
                surface,
                conversation_id: conversation_id.to_string(),
                expected_turn_id: expected_turn_id.to_string(),
                actual_turn_id: active_turn_id,
            });
        }
        let settlement_rx = entry.settlement_tx.subscribe();
        entry.cancel.cancel();
        Ok(ForegroundTurnSettlementWaiter {
            settlement_rx,
            terminal_debt_rx: entry.terminal_debt_tx.subscribe(),
            observation_rx: entry.observation_tx.subscribe(),
        })
    }

    /// Request cancellation for one exact root surface operation.
    ///
    /// Product Stop actions target the stable root identity. Internal
    /// continuation turns may advance while the user clicks Stop, but they
    /// share the same cancellation token and must not make that request stale.
    pub fn request_root_cancel(
        &self,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_root_turn_id: &str,
    ) -> Result<ForegroundTurnSettlementWaiter, ForegroundTurnError> {
        self.request_root_cancel_scoped("global", surface, conversation_id, expected_root_turn_id)
    }

    pub fn request_root_cancel_scoped(
        &self,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_root_turn_id: &str,
    ) -> Result<ForegroundTurnSettlementWaiter, ForegroundTurnError> {
        let key = ForegroundTurnKey {
            workspace_id: workspace_id.to_string(),
            surface,
            conversation_id: conversation_id.to_string(),
        };
        let entry =
            {
                let state = self
                    .inner
                    .state
                    .lock()
                    .map_err(|_| ForegroundTurnError::StateUnavailable)?;
                state.active.get(&key).cloned().ok_or_else(|| {
                    ForegroundTurnError::NoActiveTurn {
                        surface,
                        conversation_id: conversation_id.to_string(),
                    }
                })?
            };
        if entry.root_turn_id != expected_root_turn_id {
            return Err(ForegroundTurnError::TurnMismatch {
                surface,
                conversation_id: conversation_id.to_string(),
                expected_turn_id: expected_root_turn_id.to_string(),
                actual_turn_id: entry.root_turn_id.clone(),
            });
        }
        let settlement_rx = entry.settlement_tx.subscribe();
        entry.cancel.cancel();
        Ok(ForegroundTurnSettlementWaiter {
            settlement_rx,
            terminal_debt_rx: entry.terminal_debt_tx.subscribe(),
            observation_rx: entry.observation_tx.subscribe(),
        })
    }

    /// Request exact cancellation and wait for the execution future to settle.
    pub async fn cancel_and_wait(
        &self,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_turn_id: &str,
    ) -> Result<ForegroundTurnSettlement, ForegroundTurnError> {
        self.request_cancel(surface, conversation_id, expected_turn_id)?
            .wait()
            .await
    }

    pub async fn cancel_and_wait_scoped(
        &self,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_turn_id: &str,
    ) -> Result<ForegroundTurnSettlement, ForegroundTurnError> {
        self.request_cancel_scoped(workspace_id, surface, conversation_id, expected_turn_id)?
            .wait()
            .await
    }

    pub async fn root_cancel_and_wait_scoped(
        &self,
        workspace_id: &str,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        expected_root_turn_id: &str,
    ) -> Result<ForegroundTurnSettlement, ForegroundTurnError> {
        self.request_root_cancel_scoped(
            workspace_id,
            surface,
            conversation_id,
            expected_root_turn_id,
        )?
        .wait()
        .await
    }

    /// Permanently close foreground admission, cancel every exact active turn,
    /// and wait for their existing driver leases to publish settlement.
    ///
    /// The first caller starts the state-owned settlement task. Every caller
    /// observes the same typed result, and dropping any caller future cannot
    /// drop the accepted driver `JoinSet` or its receipts.
    pub fn begin_shutdown(&self) -> Result<(), ForegroundTurnError> {
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        state.shutting_down = true;
        state.admission_suspended = true;
        for entry in state.active.values() {
            entry.cancel.cancel();
        }
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<(), ForegroundTurnError> {
        let result_rx = {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ForegroundTurnError::StateUnavailable)?;
            if let ForegroundShutdownState::Running(result_rx) = &state.shutdown {
                result_rx.clone()
            } else if let ForegroundShutdownState::Settled(result) = &state.shutdown {
                let result = result.clone();
                if state
                    .shutdown_owner
                    .as_ref()
                    .is_some_and(tokio::task::JoinHandle::is_finished)
                {
                    state.shutdown_owner.take();
                }
                return result;
            } else {
                state.shutting_down = true;
                state.admission_suspended = true;
                let runtime = match tokio::runtime::Handle::try_current() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let result =
                            Err(ForegroundTurnError::RuntimeUnavailable(error.to_string()));
                        state.shutdown = ForegroundShutdownState::Settled(result.clone());
                        return result;
                    }
                };
                let waiters = state
                    .active
                    .values()
                    .map(|entry| {
                        let settlement_rx = entry.settlement_tx.subscribe();
                        entry.cancel.cancel();
                        ForegroundTurnSettlementWaiter {
                            settlement_rx,
                            terminal_debt_rx: entry.terminal_debt_tx.subscribe(),
                            observation_rx: entry.observation_tx.subscribe(),
                        }
                    })
                    .collect::<Vec<_>>();
                let mut drivers = std::mem::take(&mut state.drivers);
                let mut failures = std::mem::take(&mut state.driver_failures);
                let (result_tx, result_rx) = watch::channel(None);
                let inner = Arc::clone(&self.inner);
                let owner = runtime.spawn(async move {
                    for waiter in waiters {
                        if let Err(error) = waiter.wait().await {
                            failures.push(error.to_string());
                        }
                    }
                    while let Some(result) = drivers.join_next().await {
                        if let Err(error) = result {
                            tracing::error!(%error, "foreground driver failed during shutdown");
                            failures.push(error.to_string());
                        }
                    }
                    let result = if failures.is_empty() {
                        Ok(())
                    } else {
                        Err(ForegroundTurnError::DriverSettlement(failures.join("; ")))
                    };
                    let mut state = inner
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.driver_failures = failures;
                    state.shutdown = ForegroundShutdownState::Settled(result.clone());
                    result_tx.send_replace(Some(result));
                });
                state.shutdown = ForegroundShutdownState::Running(result_rx.clone());
                state.shutdown_owner = Some(owner);
                result_rx
            }
        };
        Self::wait_for_shutdown(result_rx).await
    }

    async fn wait_for_shutdown(
        mut result_rx: watch::Receiver<Option<ForegroundShutdownResult>>,
    ) -> ForegroundShutdownResult {
        loop {
            if let Some(result) = result_rx.borrow().clone() {
                return result;
            }
            result_rx.changed().await.map_err(|_| {
                ForegroundTurnError::DriverSettlement(
                    "foreground shutdown owner ended without publishing settlement".to_string(),
                )
            })?;
        }
    }

    fn settle(&self, entry: &Arc<ActiveForegroundTurn>, outcome: TurnOutcome) {
        if entry.observation_tx.borrow().is_some() {
            return;
        }
        let preview = entry
            .preview
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(preview) = preview {
            preview.close(echo_agent::agent::AssistantPreviewResetReason::Finished);
        }
        let mut receipts = entry
            .retained_resources
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while let Some(receipt) = receipts.pop() {
            receipt.release();
        }
        drop(receipts);
        // Drop only the entry's receipt. Captured projection observers retain
        // their own original receipt until their actual SQL work has ended.
        entry
            .projection_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let settlement = ForegroundTurnSettlement {
            workspace_id: entry.key.workspace_id.clone(),
            surface: entry.key.surface,
            conversation_id: entry.key.conversation_id.clone(),
            turn_id: entry.root_turn_id.clone(),
            outcome,
        };
        if let Ok(mut state) = self.inner.state.lock()
            && state
                .active
                .get(&entry.key)
                .is_some_and(|current| Arc::ptr_eq(current, entry))
        {
            state.active.remove(&entry.key);
        }
        entry.settlement_tx.send_replace(Some(settlement));
        let root = self
            .inner
            .lifecycle_retention
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .upgrade();
        if let Some(root) = root {
            root.note_progress();
        }
    }
}

/// Wait handle returned by an exact-id cancellation request.
pub struct ForegroundTurnSettlementWaiter {
    settlement_rx: watch::Receiver<Option<ForegroundTurnSettlement>>,
    terminal_debt_rx: watch::Receiver<Option<ForegroundTerminalDebt>>,
    observation_rx: watch::Receiver<Option<ChatTurnError>>,
}

impl ForegroundTurnSettlementWaiter {
    pub async fn wait(mut self) -> Result<ForegroundTurnSettlement, ForegroundTurnError> {
        loop {
            if let Some(error) = self.observation_rx.borrow().as_ref() {
                return Err(match error {
                    ChatTurnError::Observation {
                        run_id,
                        execution_id,
                    } => ForegroundTurnError::Observation {
                        run_id: run_id.clone(),
                        execution_id: execution_id.clone(),
                    },
                    other => ForegroundTurnError::DriverSettlement(other.to_string()),
                });
            }
            if let Some(settlement) = self.settlement_rx.borrow().clone() {
                return Ok(settlement);
            }
            if let Some(debt) = self.terminal_debt_rx.borrow().clone() {
                return Err(debt.error());
            }
            tokio::select! {
                changed = self.observation_rx.changed() => {
                    // Removing the settled entry closes all senders. A closed
                    // watch must not hide a fact published by the same owner.
                    if changed.is_err()
                        && self.observation_rx.borrow().is_none()
                        && self.settlement_rx.borrow().is_none()
                        && self.terminal_debt_rx.borrow().is_none()
                    {
                        return Err(ForegroundTurnError::StateUnavailable);
                    }
                }
                changed = self.settlement_rx.changed() => {
                    if changed.is_err()
                        && self.observation_rx.borrow().is_none()
                        && self.settlement_rx.borrow().is_none()
                        && self.terminal_debt_rx.borrow().is_none()
                    {
                        return Err(ForegroundTurnError::StateUnavailable);
                    }
                }
                changed = self.terminal_debt_rx.changed() => {
                    if changed.is_err()
                        && self.observation_rx.borrow().is_none()
                        && self.settlement_rx.borrow().is_none()
                        && self.terminal_debt_rx.borrow().is_none()
                    {
                        return Err(ForegroundTurnError::StateUnavailable);
                    }
                }
            }
        }
    }
}

/// RAII ownership for one foreground turn.
///
/// Normal execution and explicit cancellation call [`Self::settle`] only after
/// the outer driver future returns its existing `TurnOutcome`. Dropping an
/// unfinished lease means that outer future was abandoned. Drop requests token
/// cancellation and transfers the exact entry to the control-owned settlement
/// task; that owner joins accepted input observers and terminal projectors
/// before publishing `Cancelled`. Exhausted durable projection keeps the entry
/// active as debt rather than publishing a false terminal.
pub struct ForegroundTurnLease {
    control: ForegroundTurnControl,
    entry: Arc<ActiveForegroundTurn>,
    settled: bool,
}

impl ForegroundTurnLease {
    pub fn bind_preview(&self, preview: Arc<crate::chat_preview::ChatPreviewHub>) {
        if self.entry.key.surface == ForegroundTurnSurface::Gui {
            self.entry
                .preview
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get_or_insert(preview);
        }
    }

    pub(crate) fn bind_projection_owner(
        &self,
        owner: crate::tool_execution_projection::ToolProjectionOwner,
    ) -> Result<(), ForegroundTurnError> {
        let mut captured = self
            .entry
            .projection_owner
            .lock()
            .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        if self.entry.settlement_tx.borrow().is_some() {
            return Err(ForegroundTurnError::LeaseOwnerMismatch);
        }
        if let Some(original) = captured.as_ref() {
            if original
                .database_id()
                .map_err(|error| ForegroundTurnError::DriverSettlement(error.to_string()))?
                != owner
                    .database_id()
                    .map_err(|error| ForegroundTurnError::DriverSettlement(error.to_string()))?
            {
                return Err(ForegroundTurnError::LeaseOwnerMismatch);
            }
            return Ok(());
        }
        *captured = Some(owner);
        Ok(())
    }

    /// Transfer a pre-existing product receipt to this exact entry. An
    /// observation cannot release it by dropping a surface's wait future.
    pub fn retain<Receipt: Send + 'static>(&self, receipt: Receipt) {
        self.entry
            .retained_resources
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(ForegroundRetainedResource::Ordinary(Box::new(receipt)));
    }

    pub fn retain_execution<
        Receipt: crate::tasks::task_runtime::store::RunDriverExecutionReceipt + 'static,
    >(
        &self,
        receipt: Receipt,
    ) {
        let observed = {
            let mut resources = self
                .entry
                .retained_resources
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            resources.push(ForegroundRetainedResource::Execution(Arc::new(Mutex::new(
                Box::new(receipt),
            ))));
            self.entry.observation_tx.borrow().clone()
        };
        if let Some(error) = observed {
            self.entry.retain_observation(error);
        }
    }

    pub fn retain_observation(&self, error: ChatTurnError) {
        if error.is_observation() {
            self.entry.retain_observation(error);
        }
    }

    pub fn workspace_id(&self) -> &str {
        &self.entry.key.workspace_id
    }

    pub fn surface(&self) -> ForegroundTurnSurface {
        self.entry.key.surface
    }

    pub fn conversation_id(&self) -> &str {
        &self.entry.key.conversation_id
    }

    pub fn turn_id(&self) -> &str {
        &self.entry.root_turn_id
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.entry.cancel.clone()
    }

    #[cfg(test)]
    pub(crate) fn settle(mut self, outcome: TurnOutcome) -> ForegroundTurnSettlement {
        let settlement = ForegroundTurnSettlement {
            workspace_id: self.workspace_id().to_string(),
            surface: self.surface(),
            conversation_id: self.conversation_id().to_string(),
            turn_id: self.turn_id().to_string(),
            outcome: outcome.clone(),
        };
        self.control.settle(&self.entry, outcome);
        self.settled = true;
        settlement
    }

    pub async fn settle_after<F, Fut>(
        mut self,
        outcome: TurnOutcome,
        durable_terminal: F,
    ) -> Result<ForegroundTurnSettlement, ForegroundTurnError>
    where
        F: Fn(TurnOutcome) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        let projector: ForegroundTerminalProjector =
            Arc::new(move |outcome| Box::pin(durable_terminal(outcome)));
        ForegroundTurnControl::register_terminal_projector(&self.entry, projector)?;
        let waiter = self
            .control
            .start_settlement_owner(Arc::clone(&self.entry), outcome)?;
        self.settled = true;
        waiter.wait().await
    }

    pub async fn settle_after_observers(
        mut self,
        outcome: TurnOutcome,
    ) -> Result<ForegroundTurnSettlement, ForegroundTurnError> {
        let waiter = self
            .control
            .start_settlement_owner(Arc::clone(&self.entry), outcome)?;
        self.settled = true;
        waiter.wait().await
    }
}

impl Drop for ForegroundTurnLease {
    fn drop(&mut self) {
        if self.settled || self.entry.observation_tx.borrow().is_some() {
            // The original entry and resource receipts remain in the control.
            // Dropping the observer is not a Cancelled physical receipt.
            return;
        }
        self.entry.cancel.cancel();
        if self.entry.driver_started.load(Ordering::Acquire)
            && !self.entry.physical_result_observed.load(Ordering::Acquire)
        {
            self.entry.retain_observation(ChatTurnError::Error(format!(
                "foreground turn {} lost its wait without a physical settlement receipt",
                self.entry.root_turn_id
            )));
            return;
        }
        if let Err(error) = self
            .control
            .start_settlement_owner(Arc::clone(&self.entry), TurnOutcome::Cancelled)
        {
            self.entry.record_terminal_debt(
                TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                    "foreground_settlement",
                    error.to_string(),
                )),
                vec![error.to_string()],
            );
        }
        self.settled = true;
    }
}

struct CancellationAwareChatSink {
    inner: Arc<dyn ChatSink>,
    cancel: CancellationToken,
    delivery: Arc<DownstreamDeliveryState>,
}

#[derive(Default)]
struct DownstreamDeliveryState {
    failure: std::sync::Mutex<Option<echo_agent::error::AgentFailure>>,
    rejected: AtomicBool,
    terminal_delivered: AtomicBool,
}

impl DownstreamDeliveryState {
    fn failure(&self) -> echo_agent::error::AgentFailure {
        self.failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .unwrap_or_else(|| {
                echo_agent::error::AgentFailure::message(
                    "downstream_disconnect",
                    "chat event consumer closed before terminal delivery",
                )
            })
    }
    fn terminal_was_delivered(&self) -> bool {
        self.terminal_delivered.load(Ordering::Acquire)
    }

    fn terminal_delivery_failed(&self) -> bool {
        self.rejected.load(Ordering::Acquire) && !self.terminal_was_delivered()
    }
}

impl ChatSink for CancellationAwareChatSink {
    fn preview_sink(
        &self,
        identity: &echo_agent::agent::EventIdentity,
    ) -> Option<echo_agent::agent::AssistantPreviewSink> {
        if self.cancel.is_cancelled() || self.delivery.rejected.load(Ordering::Acquire) {
            return None;
        }
        let observer = self.inner.preview_sink(identity)?;
        let cancel = self.cancel.clone();
        let delivery = self.delivery.clone();
        let retired = Arc::new(AtomicBool::new(false));
        Some(Arc::new(move |event| {
            if cancel.is_cancelled() || delivery.rejected.load(Ordering::Acquire) {
                if !retired.swap(true, Ordering::AcqRel) {
                    observer(echo_agent::agent::AssistantPreviewEvent::Reset {
                        request: None,
                        reason: echo_agent::agent::AssistantPreviewResetReason::Cancelled,
                    });
                }
                return;
            }
            if matches!(
                event,
                echo_agent::agent::AssistantPreviewEvent::Reset { request: None, .. }
            ) {
                if !retired.swap(true, Ordering::AcqRel) {
                    observer(event);
                }
            } else if !retired.load(Ordering::Acquire) {
                observer(event);
            }
        }))
    }

    fn rejection_failure(&self) -> Option<echo_agent::error::AgentFailure> {
        self.inner.rejection_failure()
    }

    fn on_events(&self, events: Vec<ChatDriverEvent>) -> bool {
        if self.delivery.rejected.load(Ordering::Acquire) {
            return false;
        }
        if !events.iter().all(|event| {
            matches!(event, ChatDriverEvent::Agent(envelope)
                if matches!(&envelope.payload, AgentEvent::AssistantMessage { block }
                    if !block.complete))
        }) {
            return events.into_iter().all(|event| self.on_event(event));
        }
        let accepted = self.inner.on_events(events);
        if !accepted {
            if let Some(failure) = self.inner.rejection_failure() {
                self.delivery
                    .failure
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get_or_insert(failure);
            }
            self.delivery.rejected.store(true, Ordering::Release);
            self.cancel.cancel();
        }
        accepted
    }

    fn on_event(&self, event: ChatDriverEvent) -> bool {
        if self.delivery.rejected.load(Ordering::Acquire) {
            return false;
        }
        let terminal = matches!(
            &event,
            ChatDriverEvent::Agent(envelope)
                if matches!(
                    &envelope.payload,
                    AgentEvent::FinalAnswer(_) | AgentEvent::Cancelled | AgentEvent::Error { .. }
                )
        );
        let accepted = self.inner.on_event(event);
        if accepted && terminal {
            self.delivery
                .terminal_delivered
                .store(true, Ordering::Release);
        } else if !accepted {
            if let Some(failure) = self.inner.rejection_failure() {
                self.delivery
                    .failure
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get_or_insert(failure);
            }
            self.delivery.rejected.store(true, Ordering::Release);
            self.cancel.cancel();
        }
        accepted
    }

    fn continuation_sink(&self) -> Option<Arc<dyn ChatSink>> {
        Some(Arc::clone(&self.inner))
    }

    fn deferred_continuation_sink(&self) -> Option<Arc<dyn ChatSink>> {
        self.inner.deferred_continuation_sink()
    }
}

fn normalize_downstream_outcome(
    result: Result<TurnOutcome, ChatTurnError>,
    delivery: &DownstreamDeliveryState,
) -> Result<TurnOutcome, ChatTurnError> {
    if result
        .as_ref()
        .err()
        .is_some_and(ChatTurnError::is_observation)
    {
        return result;
    }
    if delivery.terminal_delivery_failed() {
        // Events already accepted by the consumer remain delivered; only the
        // authoritative terminal result is replaced when that consumer closed
        // before accepting a terminal event.
        return Ok(TurnOutcome::Failed(delivery.failure()));
    }
    result
}

/// Run the existing shared chat driver under one application foreground lease.
///
/// This adds no second execution state machine. It binds the driver's existing
/// `TurnOutcome` to the product owner, and wraps the downstream sink so a closed
/// renderer cancels the exact same token before the driver settles.
pub async fn drive_foreground_chat(
    lease: ForegroundTurnLease,
    agent: &AgentHandle,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
) -> Result<TurnOutcome, ChatTurnError> {
    let (result, settlement_outcome) = run_foreground_chat(&lease, agent, turn, resources).await;
    let Some(settlement_outcome) = settlement_outcome else {
        return result;
    };
    let settlement = lease
        .settle_after_observers(settlement_outcome)
        .await
        .map_err(|error| error.to_string())?;
    let _ = result;
    Ok(settlement.outcome)
}

/// Run a foreground turn while one application owner observes the framework's
/// initial-input receipt. The callback is carried through the existing chat
/// driver; foreground settlement remains owned by this function.
pub async fn drive_foreground_chat_with_input_observer(
    lease: ForegroundTurnLease,
    agent: &AgentHandle,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
    input_observer: crate::chat_driver::InputReceiptObserver,
) -> Result<TurnOutcome, ChatTurnError> {
    let (result, settlement_outcome) =
        run_foreground_chat_with(&lease, resources, |controlled_resources| async move {
            crate::chat_driver::drive_chat_turn_with_input_observer(
                agent,
                turn,
                controlled_resources,
                None,
                Some(input_observer),
            )
            .await
            .map(|receipt| receipt.outcome)
        })
        .await;
    let Some(settlement_outcome) = settlement_outcome else {
        return result;
    };
    let settlement = lease
        .settle_after_observers(settlement_outcome)
        .await
        .map_err(|error| error.to_string())?;
    let _ = result;
    Ok(settlement.outcome)
}

pub async fn drive_foreground_chat_with_ingress<Settle, SettleFuture>(
    lease: ForegroundTurnLease,
    agent: &AgentHandle,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
    input_observer: crate::chat_driver::InputReceiptObserver,
    durable_terminal: Settle,
) -> Result<TurnOutcome, ChatTurnError>
where
    Settle: Fn(TurnOutcome) -> SettleFuture + Send + Sync + 'static,
    SettleFuture: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    drive_foreground_chat_with_bound_ingress(
        lease,
        agent,
        turn,
        resources,
        None,
        input_observer,
        durable_terminal,
    )
    .await
}

/// The same foreground/ingress owner with an explicit initial TaskRun selection.
/// The unbound wrapper above keeps every existing surface's default behavior.
pub async fn drive_foreground_chat_with_bound_ingress<Settle, SettleFuture>(
    lease: ForegroundTurnLease,
    agent: &AgentHandle,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
    binding: Option<crate::tasks::task_runtime::types::RunTurnBinding>,
    input_observer: crate::chat_driver::InputReceiptObserver,
    durable_terminal: Settle,
) -> Result<TurnOutcome, ChatTurnError>
where
    Settle: Fn(TurnOutcome) -> SettleFuture + Send + Sync + 'static,
    SettleFuture: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    drive_foreground_chat_with_source_ingress(
        lease,
        agent,
        turn,
        resources,
        binding,
        None,
        input_observer,
        durable_terminal,
    )
    .await
}

/// 保留原foreground owner与终态观察，只增加应用原输入快照的薄参数。
#[allow(clippy::too_many_arguments)]
pub async fn drive_foreground_chat_with_source_ingress<Settle, SettleFuture>(
    lease: ForegroundTurnLease,
    agent: &AgentHandle,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
    binding: Option<crate::tasks::task_runtime::types::RunTurnBinding>,
    input_source: Option<crate::conversation_input::BoundRunInput>,
    input_observer: crate::chat_driver::InputReceiptObserver,
    durable_terminal: Settle,
) -> Result<TurnOutcome, ChatTurnError>
where
    Settle: Fn(TurnOutcome) -> SettleFuture + Send + Sync + 'static,
    SettleFuture: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let (result, settlement_outcome) =
        run_foreground_chat_with(&lease, resources, |controlled_resources| async move {
            crate::chat_driver::drive_chat_turn_with_input_source(
                agent,
                turn,
                controlled_resources,
                binding,
                Some(input_observer),
                input_source,
            )
            .await
            .map(|receipt| receipt.outcome)
        })
        .await;
    let Some(settlement_outcome) = settlement_outcome else {
        return result;
    };
    let settlement = lease
        .settle_after(settlement_outcome, durable_terminal)
        .await
        .map_err(|error| error.to_string())?;
    let _ = result;
    Ok(settlement.outcome)
}

/// Resume or recover an existing TaskRun through the same foreground owner.
pub async fn drive_foreground_chat_turn(
    lease: ForegroundTurnLease,
    agent: &AgentHandle,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
    binding: crate::tasks::task_runtime::types::RunTurnBinding,
) -> Result<TurnOutcome, ChatTurnError> {
    let (result, settlement_outcome) =
        run_foreground_chat_with(&lease, resources, |controlled_resources| async move {
            drive_chat_turn(agent, turn, controlled_resources, Some(binding))
                .await
                .map(|receipt| receipt.outcome)
        })
        .await;
    let Some(settlement_outcome) = settlement_outcome else {
        return result;
    };
    let settlement = lease
        .settle_after_observers(settlement_outcome)
        .await
        .map_err(|error| error.to_string())?;
    let _ = result;
    Ok(settlement.outcome)
}

/// Drive a pooled foreground chat while the existing foreground owner retains
/// every subsystem receipt through outer settlement. The shared chat driver
/// acquires them in `Foreground -> TaskRuntime -> Memory -> pool` order and
/// releases `pool -> Memory -> TaskRuntime` before this function publishes the
/// foreground terminal receipt.
pub async fn drive_foreground_pooled_chat<Configure, ConfigureFuture>(
    lease: ForegroundTurnLease,
    pool: Arc<crate::agent_pool::AgentPool>,
    pool_key: String,
    configure: Configure,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
) -> Result<TurnOutcome, ChatTurnError>
where
    Configure: FnOnce(AgentHandle) -> ConfigureFuture,
    ConfigureFuture: std::future::Future<Output = Result<(), String>>,
{
    drive_foreground_pooled_chat_with_binding(
        lease, pool, pool_key, configure, turn, resources, None,
    )
    .await
}

/// Resume one exact TaskRun through a pooled foreground owner. The explicit
/// binding prevents a conversation with multiple paused runs from selecting a
/// different goal during the prepare/claim transaction.
pub async fn drive_foreground_pooled_chat_turn<Configure, ConfigureFuture>(
    lease: ForegroundTurnLease,
    pool: Arc<crate::agent_pool::AgentPool>,
    pool_key: String,
    configure: Configure,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
    binding: crate::tasks::task_runtime::types::RunTurnBinding,
) -> Result<TurnOutcome, ChatTurnError>
where
    Configure: FnOnce(AgentHandle) -> ConfigureFuture,
    ConfigureFuture: std::future::Future<Output = Result<(), String>>,
{
    drive_foreground_pooled_chat_with_binding(
        lease,
        pool,
        pool_key,
        configure,
        turn,
        resources,
        Some(binding),
    )
    .await
}

async fn drive_foreground_pooled_chat_with_binding<Configure, ConfigureFuture>(
    lease: ForegroundTurnLease,
    pool: Arc<crate::agent_pool::AgentPool>,
    pool_key: String,
    configure: Configure,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
    binding: Option<crate::tasks::task_runtime::types::RunTurnBinding>,
) -> Result<TurnOutcome, ChatTurnError>
where
    Configure: FnOnce(AgentHandle) -> ConfigureFuture,
    ConfigureFuture: std::future::Future<Output = Result<(), String>>,
{
    let (result, settlement_outcome) =
        run_foreground_chat_with(&lease, resources, move |controlled_resources| async move {
            crate::chat_driver::drive_pooled_chat_turn(
                pool,
                &pool_key,
                configure,
                turn,
                controlled_resources,
                binding,
            )
            .await
            .map(|receipt| receipt.outcome)
        })
        .await;
    let Some(settlement_outcome) = settlement_outcome else {
        return result;
    };
    Ok(
        match lease
            .settle_after_observers(settlement_outcome.clone())
            .await
        {
            Ok(_) => settlement_outcome,
            Err(error) => TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                "input_observer",
                error.to_string(),
            )),
        },
    )
}

async fn run_foreground_chat(
    lease: &ForegroundTurnLease,
    agent: &AgentHandle,
    turn: &PreparedUserTurn,
    resources: Arc<ChatResources>,
) -> (Result<TurnOutcome, ChatTurnError>, Option<TurnOutcome>) {
    run_foreground_chat_with(lease, resources, |controlled_resources| {
        drive_chat(agent, turn, controlled_resources)
    })
    .await
}

async fn run_foreground_chat_with<Execute, ExecuteFuture>(
    lease: &ForegroundTurnLease,
    resources: Arc<ChatResources>,
    execute: Execute,
) -> (Result<TurnOutcome, ChatTurnError>, Option<TurnOutcome>)
where
    Execute: FnOnce(Arc<ChatResources>) -> ExecuteFuture,
    ExecuteFuture: std::future::Future<Output = Result<TurnOutcome, ChatTurnError>>,
{
    let identity_error = if resources.conv_id.as_deref() != Some(lease.conversation_id()) {
        Some("foreground conversation id does not match chat resources".to_string())
    } else if resources.root_message_id != lease.turn_id() {
        Some("foreground turn id does not match chat resources".to_string())
    } else {
        None
    };
    if let Some(error) = identity_error {
        let outcome = TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
            "foreground_turn",
            error.clone(),
        ));
        return (Err(error.into()), Some(outcome));
    }

    lease.retain(resources.clone());
    let cancel = lease.cancellation_token();
    let delivery = Arc::new(DownstreamDeliveryState::default());
    let sink: Arc<dyn ChatSink> = Arc::new(CancellationAwareChatSink {
        inner: Arc::clone(&resources.sink),
        cancel: cancel.clone(),
        delivery: Arc::clone(&delivery),
    });
    // Memory merge copies `review_integration` and the exact caller-pinned
    // `memory_generation` into this controlled view. This wrapper must never
    // reacquire a generation while decorating the sink.
    let controlled_resources = Arc::new(ChatResources {
        notification_source: None,
        execution_scope: resources.execution_scope.clone(),
        workspace_io_receipt: resources.workspace_io_receipt.clone(),
        pool: resources.pool.clone(),
        store: resources.store.clone(),
        sink,
        webhook_emitter: resources.webhook_emitter.clone(),
        conv_id: resources.conv_id.clone(),
        root_message_id: resources.root_message_id.clone(),
        attachments: resources.attachments.clone(),
        cancel,
        review_integration: resources.review_integration.clone(),
        memory_generation: resources.memory_generation.clone(),
        human_loop_provider: resources.human_loop_provider.clone(),
    });
    let memory_generation = resources.memory_generation.clone();
    lease.entry.driver_started.store(true, Ordering::Release);
    // 同一原任务继续轮询；将大child future固定到堆，避免多层task-local按值叠加poll栈帧。
    let result = CURRENT_FOREGROUND_TURN
        .scope(
            Arc::clone(&lease.entry),
            Box::pin(execute(controlled_resources)),
        )
        .await
        .and_then(|finite_outcome| {
            let active_run = lease.entry.active_run_id.lock().map_err(|_| {
                ChatTurnError::from("foreground run binding is unavailable".to_string())
            })?;
            lease
                .entry
                .continuation_outcome
                .lock()
                .map(|observed| {
                    observed
                        .as_ref()
                        .filter(|(run_id, outcome)| {
                            active_run.as_deref() == Some(run_id.as_str())
                                && !(outcome == &TurnOutcome::Completed
                                    && lease.entry.cancel.is_cancelled())
                        })
                        .map(|(_, outcome)| outcome.clone())
                        .unwrap_or(finite_outcome)
                })
                .map_err(|_| {
                    ChatTurnError::from(
                        "foreground continuation projection is unavailable".to_string(),
                    )
                })
        });
    let result = normalize_downstream_outcome(result, delivery.as_ref());
    if let Some(error) = result.as_ref().err().filter(|error| error.is_observation()) {
        lease.entry.retain_observation(error.clone());
        return (result, None);
    }
    lease
        .entry
        .physical_result_observed
        .store(true, Ordering::Release);
    if let Some(generation) = memory_generation {
        let receipt = generation.settle_hot_memory_projection().await;
        if receipt.status
            == crate::evolution::review_integration::MemoryProjectionSettlementStatus::Degraded
        {
            tracing::warn!(error = ?receipt.error, "foreground hot-memory projection remains pending");
        }
    }
    let settlement_outcome = result.clone().unwrap_or_else(|error| {
        TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
            "foreground_turn",
            error.to_string(),
        ))
    });
    (result, Some(settlement_outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn continuation_projection_waits_for_owner_and_cannot_reach_a_later_slot()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;
        let control = ForegroundTurnControl::default();
        let lease = control.begin_scoped(
            "global",
            ForegroundTurnSurface::Channel,
            "projection-conversation",
            "projection-root",
        )?;
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: crate::workspace::WorkspaceExecutionScope::global("."),
            workspace_io_receipt: None,
            pool: None,
            store: None,
            sink: Arc::new(ClosedSink),
            webhook_emitter: None,
            conv_id: Some("projection-conversation".into()),
            root_message_id: "projection-root".into(),
            attachments: Vec::new(),
            cancel: lease.cancellation_token(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let driver = tokio::spawn(async move {
            let (result, settlement) =
                run_foreground_chat_with(&lease, resources, |_| async move {
                    let progress = current_foreground_progress()
                        .ok_or_else(|| "original foreground progress missing".to_string())?;
                    progress.bind_run_turn("projection-run", "finite-turn");
                    assert!(
                        progress
                            .record_continuation_outcome("foreign-run", TurnOutcome::Completed)
                            .is_err()
                    );
                    progress
                        .record_continuation_outcome("projection-run", TurnOutcome::Completed)?;
                    ready_tx
                        .send(progress)
                        .map_err(|_| "original projection observer closed".to_string())?;
                    release_rx
                        .await
                        .map_err(|_| "original driver release closed".to_string())?;
                    Ok(TurnOutcome::Failed(
                        echo_agent::error::AgentFailure::message(
                            "first-finite",
                            "原有限失败仍保留",
                        ),
                    ))
                })
                .await;
            let outcome =
                settlement.ok_or_else(|| "physical foreground result missing".to_string())?;
            let receipt = lease
                .settle_after_observers(outcome)
                .await
                .map_err(|error| error.to_string())?;
            assert_eq!(result?, TurnOutcome::Completed);
            Ok::<_, ChatTurnError>(receipt.outcome)
        });
        let old_progress = tokio::time::timeout(Duration::from_secs(30), ready_rx).await??;
        assert!(
            !driver.is_finished(),
            "投影值不能提前结束仍被持有的原driver"
        );
        assert!(
            control
                .snapshot_scoped(
                    "global",
                    ForegroundTurnSurface::Channel,
                    "projection-conversation"
                )
                .is_some()
        );
        release_tx
            .send(())
            .map_err(|_| "driver release receiver closed")?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(30), driver).await???,
            TurnOutcome::Completed
        );
        assert!(
            old_progress
                .record_continuation_outcome("projection-run", TurnOutcome::Completed)
                .is_err()
        );
        let next = control.begin_scoped(
            "global",
            ForegroundTurnSurface::Channel,
            "projection-conversation",
            "next-root",
        )?;
        assert!(
            next.entry
                .continuation_outcome
                .lock()
                .map_err(|_| "projection lock poisoned")?
                .is_none()
        );
        let current = ForegroundTurnProgress(next.entry.clone());
        current.bind_run_turn("next-run", "next-turn");
        next.cancellation_token().cancel();
        assert!(
            current
                .record_continuation_outcome("next-run", TurnOutcome::Completed)
                .is_err()
        );
        next.settle_after_observers(TurnOutcome::Cancelled).await?;
        Ok(())
    }

    #[tokio::test]
    async fn aggregate_foreground_exact_unknown_lease_does_not_hide_same_key_normal_work()
    -> anyhow::Result<()> {
        let client =
            Arc::new(echo_agent::testing::MockLlmClient::new().with_model_name("test-model"));
        let agent = crate::agent_handle::AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("test-model")
                .llm_client(client.clone())
                .build()?,
        );
        let pool =
            Arc::new(crate::agent_pool::AgentPool::new_for_test(agent, None, None, 2, false).await);
        pool.set_llm_client_override_for_test(client).await;
        let unknown = pool.acquire("same-original-key").await?;
        let ordinary = pool.acquire("same-original-key").await?;
        assert_eq!(pool.active_execution_count(), 2);
        let control = ForegroundTurnControl::default();
        let lease = control.begin(
            ForegroundTurnSurface::Channel,
            "same-original-key",
            "foreground-original-turn",
        )?;
        let original_entry = lease.entry.clone();
        // Same Arc cell as the GUI, plus direct surface ownership on the same
        // original Entry; neither projection creates a new Agent or permit.
        let cell = Arc::new(Mutex::new(Some(unknown)));
        lease.retain_execution(cell.clone());
        let (release, held) = tokio::sync::oneshot::channel();
        let backend = tokio::spawn(held);
        lease.retain_observation(ChatTurnError::Observation {
            run_id: "original-run".into(),
            execution_id: Some("original-backend".into()),
        });
        drop(lease);
        let mut owner = crate::runtime::ApplicationLifecycleOwner::new(
            tokio_util::sync::CancellationToken::new(),
        );
        owner.bind_pool(pool.clone());
        let begin_control = control.clone();
        let join_control = control.clone();
        owner.track_external_owner(
            "original foreground",
            move || {
                begin_control
                    .begin_shutdown()
                    .map_err(|error| error.to_string())
            },
            async move {
                join_control
                    .shutdown()
                    .await
                    .map_err(|error| error.to_string())
            },
        );
        let initial =
            owner.begin_shutdown(crate::runtime::ApplicationLifecycleReason::Shutdown, None);
        let settlement = owner.start_join(initial);
        {
            let waiting = settlement.clone().wait();
            tokio::pin!(waiting);
            assert!(futures::poll!(waiting.as_mut()).is_pending());
        }
        assert_eq!(pool.active_execution_count(), 2);
        drop(ordinary);
        let observation =
            tokio::time::timeout(std::time::Duration::from_secs(2), settlement.clone().wait())
                .await?;
        assert!(!observation.is_clean());
        assert_eq!(pool.active_execution_count(), 1);
        assert!(control.has_retained_observation());
        assert!(!backend.is_finished());
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("same original backend vanished"))?;
        backend.await??;
        // Only this test-owned exact backend proof permits the existing Entry's
        // physical result and original resource cleanup, with no second drive.
        original_entry
            .physical_result_observed
            .store(true, Ordering::Release);
        original_entry.observation_tx.send_replace(None);
        control.settle(&original_entry, TurnOutcome::Completed);
        cell.lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        assert_eq!(pool.active_execution_count(), 0);
        tokio::time::timeout(std::time::Duration::from_secs(2), pool.shutdown())
            .await?
            .map_err(anyhow::Error::msg)?;
        drop(observation);
        drop(settlement);
        Ok(())
    }

    struct DropReceipt(Arc<AtomicBool>);

    impl Drop for DropReceipt {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct OrderedReceipt {
        name: &'static str,
        releases: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Drop for OrderedReceipt {
        fn drop(&mut self) {
            self.releases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(self.name);
        }
    }

    #[tokio::test]
    async fn observation_keeps_each_surface_owned_without_drop_terminal() -> Result<(), String> {
        for surface in [
            ForegroundTurnSurface::Gui,
            ForegroundTurnSurface::Tui,
            ForegroundTurnSurface::Cli,
            ForegroundTurnSurface::Channel,
        ] {
            let control = ForegroundTurnControl::default();
            let lease = control
                .begin_scoped("workspace", surface, "conversation", "turn")
                .map_err(|error| error.to_string())?;
            let released = Arc::new(AtomicBool::new(false));
            lease.retain(DropReceipt(released.clone()));
            lease.retain_observation(ChatTurnError::Observation {
                run_id: "original-run".to_string(),
                execution_id: Some("original-execution".to_string()),
            });
            let waiter = control
                .settlement_waiter_scoped("workspace", surface, "conversation", "turn")
                .map_err(|error| error.to_string())?;
            drop(lease);
            assert!(!released.load(Ordering::SeqCst));
            assert!(control.has_active_conversation("conversation"));
            assert!(
                control
                    .begin_scoped("workspace", surface, "conversation", "replacement")
                    .is_err()
            );
            assert!(waiter.wait().await.is_err());
            assert!(control.shutdown().await.is_err());
            assert!(!released.load(Ordering::SeqCst));
            let state = control
                .inner
                .state
                .lock()
                .map_err(|error| error.to_string())?;
            let entry = state
                .active
                .values()
                .next()
                .ok_or("original owner disappeared")?;
            assert!(entry.settlement_tx.borrow().is_none());
        }
        Ok(())
    }

    struct ClosedSink;

    #[tokio::test]
    async fn foreground_settlement_waits_for_observer_and_retries_durable_terminal()
    -> Result<(), String> {
        let control = ForegroundTurnControl::default();
        let lease = control
            .begin_scoped(
                "workspace-observer",
                ForegroundTurnSurface::Cli,
                "conversation-observer",
                "turn-observer",
            )
            .map_err(|error| error.to_string())?;
        let (observer_entered, observer_wait) = tokio::sync::oneshot::channel();
        let (observer_release, observer_released) = tokio::sync::oneshot::channel();
        control
            .supervise_input_observer_scoped(
                "workspace-observer",
                ForegroundTurnSurface::Cli,
                "conversation-observer",
                "turn-observer",
                async move {
                    let _ = observer_entered.send(());
                    observer_released.await.map_err(|error| error.to_string())?;
                    Ok(())
                },
            )
            .map_err(|error| error.to_string())?;
        observer_wait.await.map_err(|error| error.to_string())?;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_settle = Arc::clone(&attempts);
        let settlement = tokio::spawn(async move {
            lease
                .settle_after(TurnOutcome::Completed, move |_| {
                    let attempts = Arc::clone(&attempts_for_settle);
                    async move {
                        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                        (attempt > 0)
                            .then_some(())
                            .ok_or_else(|| "injected durable append failure".to_string())
                    }
                })
                .await
        });
        tokio::task::yield_now().await;
        assert!(!settlement.is_finished());
        observer_release
            .send(())
            .map_err(|_| "observer receiver closed".to_string())?;
        let receipt = settlement
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(receipt.outcome, TurnOutcome::Completed);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(
            control
                .snapshot_scoped(
                    "workspace-observer",
                    ForegroundTurnSurface::Cli,
                    "conversation-observer",
                )
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn supervised_durable_debt_survives_caller_drop_and_shutdown_waits_for_retry()
    -> Result<(), String> {
        let control = ForegroundTurnControl::default();
        let lease = control
            .begin_scoped(
                "workspace-debt",
                ForegroundTurnSurface::Cli,
                "conversation-debt",
                "turn-debt",
            )
            .map_err(|error| error.to_string())?;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_owner = Arc::clone(&attempts);
        control
            .supervise(lease, move |lease| async move {
                let _ = lease
                    .settle_after(TurnOutcome::Completed, move |_| {
                        let attempts = Arc::clone(&attempts_for_owner);
                        async move {
                            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                            (attempt > 0)
                                .then_some(())
                                .ok_or_else(|| "injected append debt".to_string())
                        }
                    })
                    .await;
            })
            .map_err(|error| error.to_string())?;
        control
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn permanent_terminal_projector_retains_exact_debt_and_shutdown_returns_error()
    -> Result<(), String> {
        let control = ForegroundTurnControl::default();
        let lease = control
            .begin_scoped(
                "workspace-permanent-debt",
                ForegroundTurnSurface::Tui,
                "conversation-permanent-debt",
                "turn-permanent-debt",
            )
            .map_err(|error| error.to_string())?;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_projector = Arc::clone(&attempts);
        let projector: ForegroundTerminalProjector = Arc::new(move |_| {
            let attempts = Arc::clone(&attempts_for_projector);
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err("permanent terminal projection failure".to_string())
            })
        });
        control
            .supervise_input_lifecycle_scoped(
                "workspace-permanent-debt",
                ForegroundTurnSurface::Tui,
                "conversation-permanent-debt",
                "turn-permanent-debt",
                async { Ok(()) },
                projector,
            )
            .map_err(|error| error.to_string())?;

        let settlement = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            lease.settle_after_observers(TurnOutcome::Completed),
        )
        .await
        .map_err(|_| "permanent terminal projector exhausted without returning debt".to_string())?;
        assert!(matches!(
            settlement,
            Err(ForegroundTurnError::DriverSettlement(ref message))
                if message.contains("permanent terminal projection failure")
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), TERMINAL_RETRY_LIMIT);
        assert!(matches!(
            control.supervise_input_observer_scoped(
                "workspace-permanent-debt",
                ForegroundTurnSurface::Tui,
                "conversation-permanent-debt",
                "turn-permanent-debt",
                async { Ok(()) },
            ),
            Err(ForegroundTurnError::DriverSettlement(_))
        ));
        assert!(matches!(
            control.begin_scoped(
                "workspace-permanent-debt",
                ForegroundTurnSurface::Tui,
                "conversation-permanent-debt",
                "next-turn",
            ),
            Err(ForegroundTurnError::Busy { .. })
        ));

        let shutdown = tokio::time::timeout(std::time::Duration::from_secs(1), control.shutdown())
            .await
            .map_err(|_| "shutdown waited forever on permanent terminal debt".to_string())?;
        assert!(matches!(
            shutdown,
            Err(ForegroundTurnError::DriverSettlement(ref message))
                if message.contains("permanent terminal projection failure")
        ));
        assert!(control.has_active_turns());
        Ok(())
    }

    #[tokio::test]
    async fn accepted_lease_task_abort_runs_cancelled_terminal_projector_before_release()
    -> Result<(), String> {
        let control = ForegroundTurnControl::default();
        let lease = control
            .begin_scoped(
                "workspace-abort",
                ForegroundTurnSurface::Tui,
                "conversation-abort",
                "turn-abort",
            )
            .map_err(|error| error.to_string())?;
        let waiter = control
            .settlement_waiter_scoped(
                "workspace-abort",
                ForegroundTurnSurface::Tui,
                "conversation-abort",
                "turn-abort",
            )
            .map_err(|error| error.to_string())?;
        let projected = Arc::new(Mutex::new(None));
        let projected_terminal = Arc::clone(&projected);
        let projector: ForegroundTerminalProjector = Arc::new(move |outcome| {
            let projected = Arc::clone(&projected_terminal);
            Box::pin(async move {
                *projected
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
                Ok(())
            })
        });
        control
            .supervise_input_lifecycle_scoped(
                "workspace-abort",
                ForegroundTurnSurface::Tui,
                "conversation-abort",
                "turn-abort",
                async { Ok(()) },
                projector,
            )
            .map_err(|error| error.to_string())?;
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _lease = lease;
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
        });
        accepted_rx
            .await
            .map_err(|_| "abort fixture did not accept the lease".to_string())?;
        task.abort();
        let _ = task.await;

        let settlement = tokio::time::timeout(std::time::Duration::from_secs(1), waiter.wait())
            .await
            .map_err(|_| "aborted lease did not reach control-owned settlement".to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(settlement.outcome, TurnOutcome::Cancelled);
        assert!(matches!(
            projected
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref(),
            Some(TurnOutcome::Cancelled)
        ));
        assert!(!control.has_active_turns());
        Ok(())
    }

    #[tokio::test]
    async fn registered_live_lifecycles_project_before_taskrun_like_lease_release()
    -> Result<(), String> {
        let control = ForegroundTurnControl::default();
        let lease = control
            .begin_scoped(
                "workspace-live",
                ForegroundTurnSurface::Channel,
                "conversation-live",
                "turn-live",
            )
            .map_err(|error| error.to_string())?;
        let waiter = control
            .settlement_waiter_scoped(
                "workspace-live",
                ForegroundTurnSurface::Channel,
                "conversation-live",
                "turn-live",
            )
            .map_err(|error| error.to_string())?;
        let projected = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..2 {
            let projected_for_terminal = Arc::clone(&projected);
            let projector: ForegroundTerminalProjector = Arc::new(move |_| {
                let projected = Arc::clone(&projected_for_terminal);
                Box::pin(async move {
                    projected.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            });
            control
                .supervise_input_lifecycle_scoped(
                    "workspace-live",
                    ForegroundTurnSurface::Channel,
                    "conversation-live",
                    "turn-live",
                    async { Ok(()) },
                    projector,
                )
                .map_err(|error| error.to_string())?;
        }
        lease
            .settle_after_observers(TurnOutcome::Completed)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(projected.load(Ordering::SeqCst), 2);
        let settlement = waiter.wait().await.map_err(|error| error.to_string())?;
        assert_eq!(settlement.outcome, TurnOutcome::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn observer_error_projects_failed_terminal_and_closes_registration_race()
    -> Result<(), String> {
        let control = ForegroundTurnControl::default();
        let lease = control
            .begin_scoped(
                "workspace-error",
                ForegroundTurnSurface::Tui,
                "conversation-error",
                "turn-error",
            )
            .map_err(|error| error.to_string())?;
        let (release, released) = tokio::sync::oneshot::channel();
        let observed_outcome = Arc::new(Mutex::new(None));
        let terminal_outcome = Arc::clone(&observed_outcome);
        let projector: ForegroundTerminalProjector = Arc::new(move |outcome| {
            let observed = Arc::clone(&terminal_outcome);
            Box::pin(async move {
                *observed
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
                Ok(())
            })
        });
        control
            .supervise_input_lifecycle_scoped(
                "workspace-error",
                ForegroundTurnSurface::Tui,
                "conversation-error",
                "turn-error",
                async move {
                    released.await.map_err(|error| error.to_string())?;
                    Err("observer append failed".to_string())
                },
                projector,
            )
            .map_err(|error| error.to_string())?;
        let exact_entry = Arc::clone(&lease.entry);
        let settling =
            tokio::spawn(async move { lease.settle_after_observers(TurnOutcome::Completed).await });
        loop {
            let admission_open = exact_entry
                .input_observers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .admission_open;
            if !admission_open {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            control.supervise_input_observer_scoped(
                "workspace-error",
                ForegroundTurnSurface::Tui,
                "conversation-error",
                "turn-error",
                async { Ok(()) },
            ),
            Err(ForegroundTurnError::DriverSettlement(_))
        ));
        release
            .send(())
            .map_err(|_| "observer release receiver closed".to_string())?;
        let settlement = settling
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(settlement.outcome, TurnOutcome::Failed(_)));
        assert!(matches!(
            observed_outcome
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref(),
            Some(TurnOutcome::Failed(_))
        ));
        Ok(())
    }

    impl ChatSink for ClosedSink {
        fn on_event(&self, _event: ChatDriverEvent) -> bool {
            false
        }
    }

    #[test]
    fn generation_receipts_release_in_reverse_acquisition_order() {
        let releases = Arc::new(Mutex::new(Vec::new()));
        let mut receipts = ForegroundExecutionReceipts::new(None);
        receipts.retain(OrderedReceipt {
            name: "task-runtime",
            releases: Arc::clone(&releases),
        });
        receipts.retain(OrderedReceipt {
            name: "memory",
            releases: Arc::clone(&releases),
        });

        receipts.release_lifo();

        let observed = releases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(observed, ["memory", "task-runtime"]);
    }

    #[test]
    fn generation_receipt_drop_uses_the_same_reverse_order() {
        let releases = Arc::new(Mutex::new(Vec::new()));
        let mut receipts = ForegroundExecutionReceipts::new(None);
        receipts.retain(OrderedReceipt {
            name: "task-runtime",
            releases: Arc::clone(&releases),
        });
        receipts.retain(OrderedReceipt {
            name: "memory",
            releases: Arc::clone(&releases),
        });

        drop(receipts);

        let observed = releases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(observed, ["memory", "task-runtime"]);
    }

    #[test]
    fn supervision_rejection_releases_operation_before_typed_terminal() -> Result<(), String> {
        let control = ForegroundTurnControl::default();
        let lease = control
            .begin(ForegroundTurnSurface::Channel, "conversation", "turn")
            .map_err(|error| error.to_string())?;
        let waiter = control
            .request_cancel(ForegroundTurnSurface::Channel, "conversation", "turn")
            .map_err(|error| error.to_string())?;
        let dropped = Arc::new(AtomicBool::new(false));
        let receipt = DropReceipt(Arc::clone(&dropped));

        let error = control
            .supervise(lease, move |_lease| {
                let _receipt = receipt;
                async move {}
            })
            .err()
            .ok_or_else(|| "supervision unexpectedly succeeded without a runtime".to_string())?;
        assert!(matches!(error, ForegroundTurnError::RuntimeUnavailable(_)));
        assert!(
            dropped.load(Ordering::SeqCst),
            "operation receipts must release before rejection is returned"
        );

        let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
        let settlement = runtime.block_on(waiter.wait());
        assert!(matches!(
            settlement,
            Err(ForegroundTurnError::DriverSettlement(ref detail))
                if detail.contains("runtime unavailable")
        ));
        Ok(())
    }

    #[test]
    fn conversation_admission_is_exclusive_across_surfaces() -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let gui = control.begin(ForegroundTurnSurface::Gui, "conversation", "gui-turn")?;
        let busy = control.begin(ForegroundTurnSurface::Gui, "conversation", "second");
        assert!(matches!(
            busy,
            Err(ForegroundTurnError::Busy {
                active_turn_id,
                ..
            }) if active_turn_id == "gui-turn"
        ));
        assert!(matches!(
            control.begin(ForegroundTurnSurface::Tui, "conversation", "tui-turn"),
            Err(ForegroundTurnError::Busy {
                active_turn_id,
                ..
            }) if active_turn_id == "gui-turn"
        ));
        assert_eq!(
            control.snapshots(ForegroundTurnSurface::Gui)?,
            vec![ForegroundTurnSnapshot {
                workspace_id: "global".to_string(),
                surface: ForegroundTurnSurface::Gui,
                conversation_id: "conversation".to_string(),
                root_turn_id: "gui-turn".to_string(),
                active_turn_id: "gui-turn".to_string(),
                run_id: None,
                cancellation_requested: false,
            }]
        );
        gui.settle(TurnOutcome::Completed);
        assert!(!control.has_active_turns());
        Ok(())
    }

    #[test]
    fn agent_delivery_is_conversation_exclusive_across_surfaces() -> Result<(), ForegroundTurnError>
    {
        let control = ForegroundTurnControl::default();
        let gui = control.begin_scoped(
            "workspace-a",
            ForegroundTurnSurface::Gui,
            "conversation",
            "gui-turn",
        )?;
        assert!(matches!(
            control.begin_scoped(
                "workspace-a",
                ForegroundTurnSurface::Agent,
                "conversation",
                "Agent-turn",
            ),
            Err(ForegroundTurnError::Busy { .. })
        ));
        gui.settle(TurnOutcome::Completed);

        let agent = control.begin_scoped(
            "workspace-a",
            ForegroundTurnSurface::Agent,
            "conversation",
            "Agent-turn",
        )?;
        assert!(matches!(
            control.begin_scoped(
                "workspace-a",
                ForegroundTurnSurface::Tui,
                "conversation",
                "tui-turn",
            ),
            Err(ForegroundTurnError::Busy { .. })
        ));
        agent.settle(TurnOutcome::Completed);
        Ok(())
    }

    #[test]
    fn scopes_same_conversation_identity_by_workspace() -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let workspace_a = control.begin_scoped(
            "workspace-a",
            ForegroundTurnSurface::Gui,
            "conversation",
            "turn-a",
        )?;
        let workspace_b = control.begin_scoped(
            "workspace-b",
            ForegroundTurnSurface::Gui,
            "conversation",
            "turn-b",
        )?;

        assert_eq!(
            control
                .snapshot_scoped("workspace-a", ForegroundTurnSurface::Gui, "conversation")
                .map(|snapshot| snapshot.active_turn_id),
            Some("turn-a".to_string())
        );
        assert_eq!(
            control
                .snapshot_scoped("workspace-b", ForegroundTurnSurface::Gui, "conversation")
                .map(|snapshot| snapshot.active_turn_id),
            Some("turn-b".to_string())
        );
        workspace_a.settle(TurnOutcome::Completed);
        workspace_b.settle(TurnOutcome::Completed);
        Ok(())
    }

    #[test]
    fn workspace_transition_suspension_is_atomic_and_reopens_admission()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let active = control.begin(ForegroundTurnSurface::Gui, "conversation", "active")?;
        assert!(matches!(
            control.suspend_admission_if_idle(),
            Err(ForegroundTurnError::ActiveTurns)
        ));
        active.settle(TurnOutcome::Completed);

        let transition = control.suspend_admission_if_idle()?;
        assert!(matches!(
            control.begin(ForegroundTurnSurface::Tui, "blocked", "turn"),
            Err(ForegroundTurnError::AdmissionSuspended)
        ));
        drop(transition);

        let reopened = control.begin(ForegroundTurnSurface::Tui, "reopened", "turn")?;
        reopened.settle(TurnOutcome::Completed);
        Ok(())
    }

    #[test]
    fn conversation_suspension_blocks_every_surface_and_reopens_only_its_identity()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let suspension = control.suspend_conversation_admission_if_idle("conversation-a")?;

        for surface in [
            ForegroundTurnSurface::Gui,
            ForegroundTurnSurface::Tui,
            ForegroundTurnSurface::Cli,
            ForegroundTurnSurface::Channel,
        ] {
            assert!(matches!(
                control.begin(surface, "conversation-a", "blocked-turn"),
                Err(ForegroundTurnError::ConversationAdmissionSuspended {
                    ref conversation_id
                }) if conversation_id == "conversation-a"
            ));
        }
        let other = control.begin(ForegroundTurnSurface::Gui, "conversation-b", "allowed-turn")?;
        other.settle(TurnOutcome::Completed);

        drop(suspension);
        let reopened = control.begin(
            ForegroundTurnSurface::Channel,
            "conversation-a",
            "reopened-turn",
        )?;
        reopened.settle(TurnOutcome::Completed);
        Ok(())
    }

    #[test]
    fn conversation_suspension_refuses_an_active_identity_without_blocking_others()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let active = control.begin(ForegroundTurnSurface::Tui, "conversation-a", "active-turn")?;

        assert!(matches!(
            control.suspend_conversation_admission_if_idle("conversation-a"),
            Err(ForegroundTurnError::ActiveConversationTurns {
                ref conversation_id
            }) if conversation_id == "conversation-a"
        ));
        let other = control.suspend_conversation_admission_if_idle("conversation-b")?;
        assert!(matches!(
            control.begin(
                ForegroundTurnSurface::Channel,
                "conversation-b",
                "blocked-turn"
            ),
            Err(ForegroundTurnError::ConversationAdmissionSuspended { .. })
        ));

        drop(other);
        active.settle(TurnOutcome::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn exact_cancel_rejects_stale_and_cross_conversation_ids()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Gui, "conversation-a", "turn-a")?;
        assert!(matches!(
            control.request_cancel(ForegroundTurnSurface::Gui, "conversation-b", "turn-a"),
            Err(ForegroundTurnError::NoActiveTurn { .. })
        ));
        assert!(matches!(
            control.request_cancel(ForegroundTurnSurface::Gui, "conversation-a", "stale"),
            Err(ForegroundTurnError::TurnMismatch { .. })
        ));
        assert!(!lease.cancellation_token().is_cancelled());

        let waiter =
            control.request_cancel(ForegroundTurnSurface::Gui, "conversation-a", "turn-a")?;
        assert!(lease.cancellation_token().is_cancelled());
        assert!(
            control
                .snapshot(ForegroundTurnSurface::Gui, "conversation-a")
                .is_some()
        );
        assert!(matches!(
            control.begin(ForegroundTurnSurface::Gui, "conversation-a", "turn-b"),
            Err(ForegroundTurnError::Busy { .. })
        ));
        lease.settle(TurnOutcome::Cancelled);
        let settlement = waiter.wait().await?;
        assert_eq!(settlement.outcome, TurnOutcome::Cancelled);
        assert!(
            control
                .snapshot(ForegroundTurnSurface::Gui, "conversation-a")
                .is_none()
        );
        let next = control.begin(ForegroundTurnSurface::Gui, "conversation-a", "turn-b")?;
        assert!(matches!(
            control.request_cancel(ForegroundTurnSurface::Gui, "conversation-a", "turn-a"),
            Err(ForegroundTurnError::TurnMismatch { .. })
        ));
        assert!(!next.cancellation_token().is_cancelled());
        next.settle(TurnOutcome::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn foreground_control_tracks_the_current_continuation_turn_id()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Gui, "conversation", "root-turn")?;
        CURRENT_FOREGROUND_TURN
            .scope(Arc::clone(&lease.entry), async {
                current_foreground_progress()
                    .ok_or(ForegroundTurnError::StateUnavailable)?
                    .bind_run_turn("continuation-run", "continuation-turn");
                let snapshot = control
                    .snapshot(ForegroundTurnSurface::Gui, "conversation")
                    .ok_or(ForegroundTurnError::StateUnavailable)?;
                assert_eq!(snapshot.root_turn_id, "root-turn");
                assert_eq!(snapshot.active_turn_id, "continuation-turn");
                assert_eq!(snapshot.run_id.as_deref(), Some("continuation-run"));
                assert!(matches!(
                    control
                        .request_cancel(ForegroundTurnSurface::Gui, "conversation", "root-turn",),
                    Err(ForegroundTurnError::TurnMismatch { .. })
                ));
                let waiter = control.request_cancel(
                    ForegroundTurnSurface::Gui,
                    "conversation",
                    "continuation-turn",
                )?;
                assert!(lease.cancellation_token().is_cancelled());
                lease.settle(TurnOutcome::Cancelled);
                assert_eq!(waiter.wait().await?.turn_id, "root-turn");
                Ok::<(), ForegroundTurnError>(())
            })
            .await
    }

    #[tokio::test]
    async fn real_react_hitl_stream_reads_original_owner_across_spawn_and_continuation()
    -> anyhow::Result<()> {
        use crate::hitl::{ChannelHumanLoopProvider, ChannelHumanLoopResolution, HitlRequestScope};
        use echo_agent::agent::{Agent, ReactAgentBuilder};
        use futures::StreamExt;

        for surface in [ForegroundTurnSurface::Gui, ForegroundTurnSurface::Channel] {
            let control = ForegroundTurnControl::default();
            let lease =
                control.begin_scoped("original-workspace", surface, "conversation", "root-turn")?;
            let observer = control.downgrade();
            let base = HitlRequestScope {
                workspace_id: Some("original-workspace".to_string()),
                host_generation: Some("original-host".to_string()),
                conversation_id: Some("conversation".to_string()),
                root_turn_id: Some("root-turn".to_string()),
                turn_id: Some("root-turn".to_string()),
                ..Default::default()
            };
            let observed = Arc::new(Mutex::new(Vec::new()));
            let missing = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let recorded = observed.clone();
            let missing_owner = missing.clone();
            let provider = Arc::new(
                ChannelHumanLoopProvider::new()
                    .with_scope(base.clone())
                    .with_scope_resolver(Arc::new(move || {
                        // This callback runs inside the real framework stream task,
                        // which intentionally does not carry EKO's task-locals.
                        assert!(current_foreground_progress().is_none());
                        assert!(crate::chat_resources::current_chat_resources().is_none());
                        match base.for_foreground_observer(&observer, surface) {
                            Ok(scope) => {
                                recorded
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner())
                                    .push(scope.clone());
                                Ok(scope)
                            }
                            Err(error) => {
                                missing_owner.fetch_add(1, Ordering::SeqCst);
                                Err(error)
                            }
                        }
                    })),
            );
            let mut prompts = provider.subscribe_prompts();
            let llm = Arc::new(
                echo_agent::testing::MockLlmClient::new()
                    .then_tool_call(
                        "hitl-root",
                        "human_in_loop",
                        r#"{"reasoning":"root question","approval_type":"LLM"}"#,
                    )
                    .with_response("root answered")
                    .then_tool_call(
                        "hitl-next",
                        "human_in_loop",
                        r#"{"reasoning":"continuation question","approval_type":"LLM"}"#,
                    )
                    .with_response("continuation answered")
                    .then_tool_call(
                        "hitl-owner-missing",
                        "human_in_loop",
                        r#"{"reasoning":"expired owner","approval_type":"LLM"}"#,
                    )
                    .with_response("expired owner handled"),
            );
            let mut agent = ReactAgentBuilder::new()
                .model("test-model")
                .llm_client(llm)
                .enable_human_in_loop()
                .build()?;
            agent.set_human_loop_provider_preserving_approvals(provider.clone());
            CURRENT_FOREGROUND_TURN
                .scope(lease.entry.clone(), async {
                    for expected_turn in ["root-turn", "continuation-turn"] {
                        let progress = current_foreground_progress()
                            .ok_or_else(|| anyhow::anyhow!("foreground progress missing"))?;
                        progress.bind_run_turn("original-run", expected_turn);
                        let drain = async {
                            let mut stream = agent.chat_stream("ask a question").await?;
                            while let Some(event) = stream.next().await {
                                event?;
                            }
                            Ok::<(), anyhow::Error>(())
                        };
                        let answer = async {
                            let prompt = prompts.recv().await?;
                            let scope = observed
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .last()
                                .cloned()
                                .ok_or_else(|| {
                                    anyhow::anyhow!("HITL did not resolve its original owner")
                                })?;
                            assert_eq!(scope.turn_id.as_deref(), Some(expected_turn));
                            assert_eq!(scope.root_turn_id.as_deref(), Some("root-turn"));
                            assert_eq!(scope.host_generation.as_deref(), Some("original-host"));
                            assert_eq!(scope.run_id.as_deref(), Some("original-run"));
                            assert!(matches!(
                                provider.try_resolve_message("/cancel"),
                                ChannelHumanLoopResolution::Rejected(_)
                            ));
                            let target = prompt
                                .split("Use /reply ")
                                .nth(1)
                                .and_then(|suffix| suffix.split_whitespace().next())
                                .ok_or_else(|| {
                                    anyhow::anyhow!("target-qualified prompt missing")
                                })?;
                            assert!(matches!(
                                provider.try_resolve_message(&format!("/reply {target} 中文\n🙂")),
                                ChannelHumanLoopResolution::Resolved(_)
                            ));
                            Ok::<(), anyhow::Error>(())
                        };
                        tokio::time::timeout(std::time::Duration::from_secs(2), async {
                            tokio::try_join!(drain, answer).map(|_| ())
                        })
                        .await??;
                    }
                    Ok::<(), anyhow::Error>(())
                })
                .await?;
            lease.settle(TurnOutcome::Completed);
            // Same real tool/provider after settlement must fail its original
            // owner lookup, without a new request carrying empty coordinates.
            let mut stream = agent.chat_stream("ask after owner ended").await?;
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while let Some(event) = stream.next().await {
                    event?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await??;
            assert!(missing.load(Ordering::SeqCst) > 0);
            assert!(matches!(
                prompts.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
            drop(control);
        }
        Ok(())
    }

    #[tokio::test]
    async fn foreground_progress_handle_survives_supervisor_spawn()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Channel, "conversation", "root-turn")?;
        let progress = CURRENT_FOREGROUND_TURN
            .scope(Arc::clone(&lease.entry), async {
                current_foreground_progress().ok_or(ForegroundTurnError::StateUnavailable)
            })
            .await?;

        tokio::spawn(async move {
            progress.bind_run_turn("continuation-run", "continuation-turn");
        })
        .await
        .map_err(|error| ForegroundTurnError::DriverSettlement(error.to_string()))?;
        let snapshot = control
            .snapshot(ForegroundTurnSurface::Channel, "conversation")
            .ok_or(ForegroundTurnError::StateUnavailable)?;
        assert_eq!(snapshot.root_turn_id, "root-turn");
        assert_eq!(snapshot.active_turn_id, "continuation-turn");
        assert_eq!(snapshot.run_id.as_deref(), Some("continuation-run"));
        lease.settle(TurnOutcome::Completed);
        Ok(())
    }

    #[tokio::test]
    async fn root_cancel_survives_a_continuation_identity_change() -> Result<(), ForegroundTurnError>
    {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Gui, "conversation", "root-turn")?;
        CURRENT_FOREGROUND_TURN
            .scope(Arc::clone(&lease.entry), async {
                current_foreground_progress()
                    .ok_or(ForegroundTurnError::StateUnavailable)?
                    .bind_run_turn("continuation-run", "continuation-turn");
                assert!(matches!(
                    control.request_root_cancel(
                        ForegroundTurnSurface::Gui,
                        "conversation",
                        "another-root",
                    ),
                    Err(ForegroundTurnError::TurnMismatch { .. })
                ));
                let waiter = control.request_root_cancel(
                    ForegroundTurnSurface::Gui,
                    "conversation",
                    "root-turn",
                )?;
                assert!(lease.cancellation_token().is_cancelled());
                lease.settle(TurnOutcome::Cancelled);
                assert_eq!(waiter.wait().await?.turn_id, "root-turn");
                Ok::<(), ForegroundTurnError>(())
            })
            .await
    }

    #[tokio::test]
    async fn closed_sink_cancels_same_token_and_waiter_blocks_until_settlement()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Channel, "sender", "turn")?;
        let token = lease.cancellation_token();
        let sink = CancellationAwareChatSink {
            inner: Arc::new(ClosedSink),
            cancel: token.clone(),
            delivery: Arc::new(DownstreamDeliveryState::default()),
        };
        assert!(!sink.on_event(ChatDriverEvent::TurnStatus {
            status: "running".to_string(),
        }));
        assert!(token.is_cancelled());

        let waiter = control.request_cancel(ForegroundTurnSurface::Channel, "sender", "turn")?;
        let mut wait_task = tokio::spawn(waiter.wait());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut wait_task)
                .await
                .is_err()
        );
        let outcome =
            normalize_downstream_outcome(Ok(TurnOutcome::Cancelled), sink.delivery.as_ref())
                .map_err(|_| ForegroundTurnError::StateUnavailable)?;
        lease.settle(outcome);
        let settlement = wait_task
            .await
            .map_err(|_| ForegroundTurnError::StateUnavailable)??;
        assert_eq!(settlement.turn_id, "turn");
        assert!(matches!(
            settlement.outcome,
            TurnOutcome::Failed(failure) if failure.code == "downstream_disconnect"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn dropped_lease_cancels_and_settles() -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Cli, "conversation", "turn")?;
        let token = lease.cancellation_token();
        let waiter = control.request_cancel(ForegroundTurnSurface::Cli, "conversation", "turn")?;
        drop(lease);
        assert!(token.is_cancelled());
        let settlement = waiter.wait().await?;
        assert_eq!(settlement.outcome, TurnOutcome::Cancelled);
        assert!(!control.has_active_turns());
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_closes_admission_and_waits_for_exact_settlement()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Gui, "conversation", "turn")?;
        let token = lease.cancellation_token();
        let shutdown = control.shutdown();
        let settlement = async move {
            token.cancelled().await;
            lease.settle(TurnOutcome::Cancelled);
        };
        let (shutdown_result, ()) = tokio::join!(shutdown, settlement);
        shutdown_result?;
        assert!(matches!(
            control.begin(ForegroundTurnSurface::Gui, "conversation", "next"),
            Err(ForegroundTurnError::ShuttingDown)
        ));
        control.shutdown().await
    }

    #[tokio::test]
    async fn pending_waiter_reads_real_settlement_when_owner_closes_senders()
    -> Result<(), ForegroundTurnError> {
        // Poll the real waiter before settlement so its watch branches are
        // armed. Repetition covers the select interleavings without synthetic
        // receiver versions, sleeps, or a second settlement authority.
        for _ in 0..64 {
            let control = ForegroundTurnControl::default();
            let lease = control.begin(ForegroundTurnSurface::Gui, "conversation", "turn")?;
            let waiting = control
                .request_cancel(ForegroundTurnSurface::Gui, "conversation", "turn")?
                .wait();
            tokio::pin!(waiting);
            assert!(futures::poll!(waiting.as_mut()).is_pending());
            lease.settle(TurnOutcome::Cancelled);
            assert_eq!(waiting.await?.outcome, TurnOutcome::Cancelled);
            assert!(!control.has_active_turns());
        }
        Ok(())
    }

    #[tokio::test]
    async fn supervised_driver_owns_receipt_until_outer_settlement() -> Result<(), String> {
        let control = ForegroundTurnControl::default();
        let lease = control
            .begin(ForegroundTurnSurface::Channel, "conversation", "turn")
            .map_err(|error| error.to_string())?;
        let token = lease.cancellation_token();
        let dropped = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let receipt = DropReceipt(Arc::clone(&dropped));
        control
            .supervise(lease, move |lease| async move {
                let _receipt = receipt;
                token.cancelled().await;
                let _released = release_rx.await;
                lease.settle(TurnOutcome::Cancelled);
            })
            .map_err(|error| error.to_string())?;

        let shutdown_control = control.clone();
        let mut shutdown = tokio::spawn(async move { shutdown_control.shutdown().await });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let cancellation_requested = control
                    .snapshot(ForegroundTurnSurface::Channel, "conversation")
                    .is_some_and(|snapshot| snapshot.cancellation_requested);
                if cancellation_requested {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "shutdown did not cancel the supervised driver".to_string())?;
        assert!(!dropped.load(Ordering::SeqCst));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut shutdown)
                .await
                .is_err(),
            "shutdown must await the owner task, not only the foreground watch receipt"
        );

        release_tx
            .send(())
            .map_err(|_| "supervised driver release receiver closed".to_string())?;
        shutdown
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(dropped.load(Ordering::SeqCst));
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_owner_survives_waiter_abort_and_shares_driver_join_error()
    -> Result<(), String> {
        let control = ForegroundTurnControl::default();
        let lease = control
            .begin(ForegroundTurnSurface::Channel, "conversation", "turn")
            .map_err(|error| error.to_string())?;
        let token = lease.cancellation_token();
        let dropped = Arc::new(AtomicBool::new(false));
        let receipt = DropReceipt(Arc::clone(&dropped));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (panic_tx, panic_rx) = tokio::sync::oneshot::channel();
        control
            .supervise(lease, move |lease| async move {
                let _receipt = receipt;
                let _started = started_tx.send(());
                lease.cancellation_token().cancelled().await;
                let trigger = panic_rx.await;
                assert!(
                    trigger.is_err(),
                    "injected foreground driver panic after cancellation"
                );
                lease.settle(TurnOutcome::Cancelled);
            })
            .map_err(|error| error.to_string())?;
        started_rx
            .await
            .map_err(|_| "foreground driver did not start".to_string())?;

        let first_control = control.clone();
        let first = tokio::spawn(async move { first_control.shutdown().await });
        tokio::time::timeout(std::time::Duration::from_secs(1), token.cancelled())
            .await
            .map_err(|_| "shutdown did not cancel the driver".to_string())?;
        let second_control = control.clone();
        let second = tokio::spawn(async move { second_control.shutdown().await });
        let third_control = control.clone();
        let third = tokio::spawn(async move { third_control.shutdown().await });
        first.abort();
        let _first_join = first.await;
        assert!(
            !dropped.load(Ordering::SeqCst),
            "aborting one shutdown waiter must not drop the owned driver receipt"
        );

        panic_tx
            .send(())
            .map_err(|_| "foreground panic trigger receiver closed".to_string())?;
        let second_result = second.await.map_err(|error| error.to_string())?;
        let third_result = third.await.map_err(|error| error.to_string())?;
        assert_eq!(second_result, third_result);
        assert!(matches!(
            &second_result,
            Err(ForegroundTurnError::DriverSettlement(message)) if message.contains("panicked")
        ));
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(control.shutdown().await, second_result);
        Ok(())
    }

    #[tokio::test]
    async fn explicit_cancel_and_wait_remains_cancelled_after_driver_settlement()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Tui, "conversation", "turn")?;
        let cancellation =
            control.cancel_and_wait(ForegroundTurnSurface::Tui, "conversation", "turn");
        let settlement = async move {
            tokio::task::yield_now().await;
            lease.settle(TurnOutcome::Cancelled);
        };
        let (result, _) = tokio::join!(cancellation, settlement);
        assert_eq!(result?.outcome, TurnOutcome::Cancelled);
        Ok(())
    }

    #[tokio::test]
    async fn settlement_publishes_one_existing_failed_outcome_to_every_waiter()
    -> Result<(), ForegroundTurnError> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Gui, "conversation", "turn")?;
        let first = control.request_cancel(ForegroundTurnSurface::Gui, "conversation", "turn")?;
        let second = control.request_cancel(ForegroundTurnSurface::Gui, "conversation", "turn")?;
        let outcome = TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
            "test",
            "terminal failure",
        ));
        let receipt = lease.settle(outcome.clone());
        assert_eq!(receipt.outcome, outcome);
        assert_eq!(first.wait().await?.outcome, outcome);
        assert_eq!(second.wait().await?.outcome, outcome);
        assert!(
            control
                .snapshot(ForegroundTurnSurface::Gui, "conversation")
                .is_none()
        );
        Ok(())
    }
}

#[cfg(test)]
mod preview_cancellation_tests {
    use super::*;
    use echo_agent::agent::{
        AssistantPreviewEvent, AssistantPreviewRequest, AssistantPreviewResetReason,
        AssistantPreviewSink, EventIdentity,
    };
    use std::sync::{Mutex, atomic::AtomicUsize};

    struct PreviewOnlySink {
        events: Arc<Mutex<Vec<AssistantPreviewEvent>>>,
        identities: Arc<Mutex<Vec<EventIdentity>>>,
        canonical: Arc<AtomicUsize>,
    }

    impl ChatSink for PreviewOnlySink {
        fn on_event(&self, _: ChatDriverEvent) -> bool {
            self.canonical.fetch_add(1, Ordering::SeqCst);
            true
        }
        fn preview_sink(&self, identity: &EventIdentity) -> Option<AssistantPreviewSink> {
            self.identities.lock().unwrap().push(identity.clone());
            let events = self.events.clone();
            Some(Arc::new(move |event| events.lock().unwrap().push(event)))
        }
    }

    fn request() -> AssistantPreviewRequest {
        AssistantPreviewRequest {
            request_id: "original-model-request".into(),
            request_index: 1,
        }
    }

    fn text() -> AssistantPreviewEvent {
        AssistantPreviewEvent::Text {
            request: request(),
            source_request_id: "original-source".into(),
            block_id: "original-block".into(),
            piece_index: 0,
            delta: "临时🙂".into(),
        }
    }

    #[test]
    fn actual_foreground_wrapper_forwards_identity_and_retires_cancelled_preview() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let identities = Arc::new(Mutex::new(Vec::new()));
        let canonical = Arc::new(AtomicUsize::new(0));
        let inner: Arc<dyn ChatSink> = Arc::new(PreviewOnlySink {
            events: events.clone(),
            identities: identities.clone(),
            canonical: canonical.clone(),
        });
        let weak = Arc::downgrade(&inner);
        let cancel = CancellationToken::new();
        let delivery = Arc::new(DownstreamDeliveryState::default());
        let wrapper = CancellationAwareChatSink {
            inner,
            cancel: cancel.clone(),
            delivery: delivery.clone(),
        };
        let identity = EventIdentity::new("original-stream", "original-turn").unwrap();
        let preview = wrapper.preview_sink(&identity).unwrap();
        preview(AssistantPreviewEvent::Begin { request: request() });
        cancel.cancel();
        preview(text());
        preview(text());
        assert_eq!(*identities.lock().unwrap(), vec![identity]);
        assert!(matches!(
            events.lock().unwrap().as_slice(),
            [
                AssistantPreviewEvent::Begin { .. },
                AssistantPreviewEvent::Reset {
                    request: None,
                    reason: AssistantPreviewResetReason::Cancelled
                }
            ]
        ));
        assert_eq!(canonical.load(Ordering::SeqCst), 0);
        assert!(!delivery.rejected.load(Ordering::Acquire));
        assert!(!delivery.terminal_was_delivered());
        drop(wrapper);
        assert!(
            weak.upgrade().is_none(),
            "preview retained the durable sink"
        );
        preview(text());
        assert_eq!(events.lock().unwrap().len(), 2);
    }

    #[test]
    fn preview_close_cannot_reopen_or_close_canonical_delivery() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let canonical = Arc::new(AtomicUsize::new(0));
        let wrapper = CancellationAwareChatSink {
            inner: Arc::new(PreviewOnlySink {
                events: events.clone(),
                identities: Arc::new(Mutex::new(Vec::new())),
                canonical: canonical.clone(),
            }),
            cancel: CancellationToken::new(),
            delivery: Arc::new(DownstreamDeliveryState::default()),
        };
        let identity = EventIdentity::new("stream", "turn").unwrap();
        let preview = wrapper.preview_sink(&identity).unwrap();
        preview(AssistantPreviewEvent::Reset {
            request: None,
            reason: AssistantPreviewResetReason::Finished,
        });
        preview(text());
        assert_eq!(events.lock().unwrap().len(), 1);
        assert!(wrapper.on_event(ChatDriverEvent::TurnStatus {
            status: "running".into()
        }));
        assert_eq!(canonical.load(Ordering::SeqCst), 1);
        assert!(!wrapper.cancel.is_cancelled());
    }
}
