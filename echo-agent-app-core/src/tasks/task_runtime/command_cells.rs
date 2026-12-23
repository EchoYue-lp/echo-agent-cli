//! Thin EKO adapter over the framework command-cell registry.
//!
//! Process execution, output retention, waiting, cancellation and sandboxing
//! remain authoritative in `BackgroundCommandManager`. This adapter only
//! projects lifecycle facts into the owning TaskRuntime event stream.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use echo_agent::sandbox::SandboxExecutor;
use echo_agent::tasks::{
    BackgroundCommandManager, BackgroundCommandManagerConfig, CommandCellReservation,
    CommandCellTerminalObservation, CommandCellWatchCancellation, CommandCellWatchConfig,
    CommandCellWatcher,
};
use echo_agent::tools::cell::{
    CommandCellDelta, CommandCellError, CommandCellLaunchReceipt, CommandCellObservationLease,
    CommandCellRegistry, CommandCellRequest, CommandCellSnapshot,
};
use echo_agent::tools::{Tool, ToolContext, ToolParameters, ToolResult};
use futures::future::BoxFuture;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::store::TaskRuntimeStore;
use super::types::{
    BackgroundCellArtifactStatus, BackgroundCellPhase, BackgroundCellState,
    BackgroundCellTerminalCause,
};

const OUTPUT_EXCERPT_CHARS: usize = 1_000;
const MAX_ACTIVE_COMMAND_CELL_WATCHES: usize = 64;
const SETTLED_COMMAND_CELL_WATCH_RETENTION: usize = 256;
const MAX_PROJECTION_REPAIR_ATTEMPTS: u64 = 8;
const OBSERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RunCellScope {
    store_id: uuid::Uuid,
    run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ChatCellScope {
    workspace_id: String,
    conversation_id: String,
    root_turn_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CommandCellWatchKey {
    access_scope: Option<String>,
    run_store_id: Option<uuid::Uuid>,
    workspace_id: String,
    conversation_id: String,
    run_id: Option<String>,
    root_turn_id: String,
    current_turn_id: Option<String>,
    cell_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCellWatchState {
    Started,
    Settled,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommandCellWatchReceipt {
    pub execution_id: String,
    pub watch_generation: u64,
    pub cell_id: String,
    pub workspace_id: String,
    pub conversation_id: String,
    pub run_id: Option<String>,
    pub root_turn_id: String,
    pub state: CommandCellWatchState,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub settled_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommandCellWatchResult {
    pub receipt: CommandCellWatchReceipt,
    pub cell: BackgroundCellState,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCellWatchDeliveryOutcome {
    Drained,
    OutcomeUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommandCellWatchAcknowledgement {
    pub execution_id: String,
    pub watch_generation: u64,
    pub cell_id: String,
    pub workspace_id: String,
    pub conversation_id: String,
    pub root_turn_id: String,
    pub acknowledged_turn_id: String,
    pub outcome: CommandCellWatchDeliveryOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CommandCellWatchSurfaceProjection {
    Ready {
        execution_id: String,
        cell_id: String,
        phase: BackgroundCellPhase,
        terminal_cause: Option<BackgroundCellTerminalCause>,
        exit_code: Option<i32>,
        artifact_status: BackgroundCellArtifactStatus,
    },
    Acknowledged {
        execution_id: String,
        cell_id: String,
        acknowledged_turn_id: String,
        outcome: CommandCellWatchDeliveryOutcome,
    },
}

impl CommandCellWatchSurfaceProjection {
    pub fn display_message(&self) -> String {
        match self {
            Self::Ready {
                execution_id,
                cell_id,
                phase,
                ..
            } => format!("CommandCellWatch {execution_id} ready: cell {cell_id} {phase}"),
            Self::Acknowledged {
                execution_id,
                acknowledged_turn_id,
                outcome,
                ..
            } => match outcome {
                CommandCellWatchDeliveryOutcome::Drained => {
                    format!(
                        "CommandCellWatch {execution_id} delivered to turn {acknowledged_turn_id}"
                    )
                }
                CommandCellWatchDeliveryOutcome::OutcomeUnknown => format!(
                    "CommandCellWatch {execution_id} delivery to turn {acknowledged_turn_id} is indeterminate"
                ),
            },
        }
    }
}

pub fn project_command_cell_watch_surface_event(
    event: &crate::chat_driver::ChatDriverEvent,
) -> Option<CommandCellWatchSurfaceProjection> {
    match event {
        crate::chat_driver::ChatDriverEvent::CommandCellWatchReady { result } => {
            Some(CommandCellWatchSurfaceProjection::Ready {
                execution_id: result.receipt.execution_id.clone(),
                cell_id: result.cell.cell_id.clone(),
                phase: result.cell.phase,
                terminal_cause: result.cell.terminal_cause,
                exit_code: result.cell.exit_code,
                artifact_status: result.cell.artifact_status,
            })
        }
        crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement } => {
            Some(CommandCellWatchSurfaceProjection::Acknowledged {
                execution_id: acknowledgement.execution_id.clone(),
                cell_id: acknowledgement.cell_id.clone(),
                acknowledged_turn_id: acknowledgement.acknowledged_turn_id.clone(),
                outcome: acknowledgement.outcome.clone(),
            })
        }
        _ => None,
    }
}

struct ActiveCommandCellWatch {
    receipt: CommandCellWatchReceipt,
    cancel: echo_agent::agent::CancellationToken,
}

#[derive(Default)]
struct CommandCellWatchRuntimeState {
    closed: bool,
    active: HashMap<CommandCellWatchKey, ActiveCommandCellWatch>,
    latest: HashMap<CommandCellWatchKey, CommandCellWatchReceipt>,
    settled_order: VecDeque<(CommandCellWatchKey, u64)>,
}

#[derive(Default)]
struct CommandCellWatchRecoveryState {
    completed: bool,
    running: Option<tokio::sync::watch::Receiver<Option<Result<(), String>>>>,
}

#[cfg(test)]
struct CommandCellWatchRecoveryTestBarrier {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
struct CommandCellWatchStartedTestBarrier {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
struct CommandCellWatchSnapshotTestBarrier {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
struct CommandCellWatchLeaseTestBarrier {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
struct CommandCellLaunchRegistrationTestBarrier {
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CommandCellDeliveryAgentKey {
    workspace_id: String,
    conversation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCellProjectionDiagnostic {
    pub cell_id: String,
    pub message: String,
}

// 持久化债务同时保有原观察 lease：只有真实修复或服务退出才能释放资源。
struct CommandCellProjectionDebt {
    diagnostic: CommandCellProjectionDiagnostic,
    _observation: Mutex<Option<CommandCellObservationLease>>,
}

type CellLaunchResult = Result<CommandCellLaunchReceipt, CommandCellError>;

// 原调用的回执观察槽，不调度命令；唯一 producer 仍由原 TaskTracker 持有。
// 只按完整调用身份复用，命令相同但 call_id 不同始终是新执行。
struct CommandCellLaunchObservation {
    fingerprint: String,
    result: tokio::sync::watch::Receiver<Option<CellLaunchResult>>,
}

pub struct CommandCellRuntimeService {
    inner: Arc<BackgroundCommandManager>,
    launch_observations: Arc<Mutex<HashMap<String, CommandCellLaunchObservation>>>,
    run_cells: Arc<RwLock<HashMap<RunCellScope, HashSet<String>>>>,
    chat_cells: Arc<RwLock<HashMap<ChatCellScope, HashSet<String>>>>,
    stores_by_workspace: Arc<RwLock<HashMap<String, Weak<TaskRuntimeStore>>>>,
    projection_degraded: Arc<RwLock<HashMap<String, CommandCellProjectionDebt>>>,
    governor: Arc<super::executor::ProcessExecutionGovernor>,
    observers: TaskTracker,
    shutdown: CancellationToken,
    chat_events: Arc<crate::chat_event_log::ChatEventLog>,
    product_data_flow: crate::product_data_io::ProductDataIoFlow,
    command_cell_watches: Arc<Mutex<CommandCellWatchRuntimeState>>,
    command_cell_delivery_agents: Arc<
        RwLock<
            HashMap<
                CommandCellDeliveryAgentKey,
                std::sync::Weak<tokio::sync::RwLock<echo_agent::agent::ReactAgent>>,
            >,
        >,
    >,
    foreground_turns: Arc<RwLock<Option<crate::foreground_turn::ForegroundTurnControl>>>,
    command_cell_watch_recovery: Arc<tokio::sync::Mutex<CommandCellWatchRecoveryState>>,
    projection_bindings: Arc<Mutex<Vec<Weak<CommandCellRuntimeService>>>>,
    #[cfg(test)]
    command_cell_watch_recovery_barrier: Mutex<Option<CommandCellWatchRecoveryTestBarrier>>,
    #[cfg(test)]
    command_cell_watch_recovery_failures: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    command_cell_watch_started_barrier: Arc<Mutex<Option<CommandCellWatchStartedTestBarrier>>>,
    #[cfg(test)]
    command_cell_watch_snapshot_barrier: Arc<Mutex<Option<CommandCellWatchSnapshotTestBarrier>>>,
    #[cfg(test)]
    command_cell_watch_lease_barrier: Arc<Mutex<Option<CommandCellWatchLeaseTestBarrier>>>,
    #[cfg(test)]
    launch_registration_barrier: Arc<Mutex<Option<CommandCellLaunchRegistrationTestBarrier>>>,
    #[cfg(test)]
    shutdown_registration_probe: Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>>,
}

impl CommandCellRuntimeService {
    pub fn new(
        executor: Arc<dyn SandboxExecutor>,
        chat_events: Arc<crate::chat_event_log::ChatEventLog>,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> Result<Arc<Self>, String> {
        let service = Self::compose(
            executor,
            chat_events,
            product_data_io,
            BackgroundCommandManagerConfig::default(),
            super::executor::process_execution_governor(),
        )?;
        service.spawn_started_command_cell_watch_recovery();
        Ok(service)
    }

    fn compose(
        executor: Arc<dyn SandboxExecutor>,
        chat_events: Arc<crate::chat_event_log::ChatEventLog>,
        product_data_io: crate::product_data_io::ProductDataIoService,
        config: BackgroundCommandManagerConfig,
        governor: Arc<super::executor::ProcessExecutionGovernor>,
    ) -> Result<Arc<Self>, String> {
        let product_data_flow = product_data_io
            .begin_owned_flow("command-cell product-data projection")
            .map_err(|error| error.to_string())?;
        Ok(Arc::new(Self {
            inner: Arc::new(BackgroundCommandManager::new_with_sandbox(
                config, executor,
            )?),
            projection_bindings: Arc::new(Mutex::new(Vec::new())),
            launch_observations: Arc::new(Mutex::new(HashMap::new())),
            run_cells: Arc::new(RwLock::new(HashMap::new())),
            chat_cells: Arc::new(RwLock::new(HashMap::new())),
            stores_by_workspace: Arc::new(RwLock::new(HashMap::new())),
            projection_degraded: Arc::new(RwLock::new(HashMap::new())),
            governor,
            observers: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            chat_events,
            product_data_flow,
            command_cell_watches: Arc::new(Mutex::new(CommandCellWatchRuntimeState::default())),
            command_cell_delivery_agents: Arc::new(RwLock::new(HashMap::new())),
            foreground_turns: Arc::new(RwLock::new(None)),
            command_cell_watch_recovery: Arc::new(tokio::sync::Mutex::new(
                CommandCellWatchRecoveryState::default(),
            )),
            #[cfg(test)]
            command_cell_watch_recovery_barrier: Mutex::new(None),
            #[cfg(test)]
            command_cell_watch_recovery_failures: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            command_cell_watch_started_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            command_cell_watch_snapshot_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            command_cell_watch_lease_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            launch_registration_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            shutdown_registration_probe: Arc::new(Mutex::new(None)),
        }))
    }

    /// Bind only product projection to its original scope. The command
    /// manager, physical watches, cancellation and shutdown stay shared.
    pub fn for_chat_events(
        self: &Arc<Self>,
        chat_events: Arc<crate::chat_event_log::ChatEventLog>,
    ) -> Arc<Self> {
        if Arc::ptr_eq(&self.chat_events, &chat_events) {
            return self.clone();
        }
        let database = chat_events.sqlite_database().ok();
        let mut bindings = self
            .projection_bindings
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        bindings.retain(|binding| binding.strong_count() > 0);
        let same_owner = |log: &crate::chat_event_log::ChatEventLog| {
            database.as_ref().is_some_and(|database| {
                log.sqlite_database()
                    .is_ok_and(|other| database.same_owner(&other))
            })
        };
        let mut recovery = if same_owner(&self.chat_events) {
            Some(self.command_cell_watch_recovery.clone())
        } else {
            None
        };
        for existing in bindings.iter().filter_map(Weak::upgrade) {
            if Arc::ptr_eq(&existing.chat_events, &chat_events) {
                return existing;
            }
            if same_owner(&existing.chat_events) {
                recovery = Some(existing.command_cell_watch_recovery.clone());
            }
        }
        let recovery = recovery.unwrap_or_else(|| {
            Arc::new(tokio::sync::Mutex::new(
                CommandCellWatchRecoveryState::default(),
            ))
        });
        let service = Arc::new(Self {
            projection_bindings: self.projection_bindings.clone(),
            inner: self.inner.clone(),
            launch_observations: self.launch_observations.clone(),
            run_cells: self.run_cells.clone(),
            chat_cells: self.chat_cells.clone(),
            stores_by_workspace: self.stores_by_workspace.clone(),
            projection_degraded: self.projection_degraded.clone(),
            command_cell_watches: self.command_cell_watches.clone(),
            command_cell_delivery_agents: self.command_cell_delivery_agents.clone(),
            foreground_turns: self.foreground_turns.clone(),
            #[cfg(test)]
            command_cell_watch_started_barrier: self.command_cell_watch_started_barrier.clone(),
            #[cfg(test)]
            command_cell_watch_snapshot_barrier: self.command_cell_watch_snapshot_barrier.clone(),
            #[cfg(test)]
            command_cell_watch_lease_barrier: self.command_cell_watch_lease_barrier.clone(),
            #[cfg(test)]
            launch_registration_barrier: self.launch_registration_barrier.clone(),
            #[cfg(test)]
            shutdown_registration_probe: self.shutdown_registration_probe.clone(),
            governor: self.governor.clone(),
            observers: self.observers.clone(),
            shutdown: self.shutdown.clone(),
            product_data_flow: self.product_data_flow.clone(),
            chat_events,
            command_cell_watch_recovery: recovery,
            #[cfg(test)]
            command_cell_watch_recovery_barrier: Mutex::new(None),
            #[cfg(test)]
            command_cell_watch_recovery_failures: std::sync::atomic::AtomicUsize::new(0),
        });
        bindings.push(Arc::downgrade(&service));
        drop(bindings);
        service.spawn_started_command_cell_watch_recovery();
        service
    }

    fn spawn_started_command_cell_watch_recovery(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let service = Arc::clone(self);
        let observers = self.observers.clone();
        drop(observers.spawn_on(
            async move {
                if let Err(error) = service.ensure_command_cell_watch_recovery().await {
                    tracing::warn!(%error, "CommandCellWatch DeliveryStarted recovery remains pending");
                }
            },
            &runtime,
        ));
    }

    async fn ensure_command_cell_watch_recovery(self: &Arc<Self>) -> Result<(), String> {
        let mut receipt = {
            let mut recovery = self.command_cell_watch_recovery.lock().await;
            if recovery.completed {
                return Ok(());
            }
            match recovery.running.as_ref() {
                Some(running) => running.clone(),
                None => {
                    if self.shutdown.is_cancelled() {
                        return Err(
                            "CommandCellWatch boot recovery is unavailable during shutdown"
                                .to_string(),
                        );
                    }
                    let (settled, receipt) = tokio::sync::watch::channel(None);
                    recovery.running = Some(receipt.clone());
                    let owner = Arc::downgrade(self);
                    let chat_events = self.chat_events.clone();
                    let observers = self.observers.clone();
                    drop(observers.spawn(async move {
                        #[cfg(test)]
                        if let Some(owner) = owner.upgrade() {
                            let barrier = owner
                                .command_cell_watch_recovery_barrier
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .take();
                            if let Some(barrier) = barrier {
                                let _ = barrier.entered.send(());
                                let _ = barrier.release.await;
                            }
                        }
                        #[cfg(test)]
                        let injected_failure = owner.upgrade().is_some_and(|owner| {
                            owner
                                .command_cell_watch_recovery_failures
                                .try_update(
                                    std::sync::atomic::Ordering::AcqRel,
                                    std::sync::atomic::Ordering::Acquire,
                                    |remaining| remaining.checked_sub(1),
                                )
                                .is_ok()
                        });
                        #[cfg(not(test))]
                        let injected_failure = false;
                        let result = if injected_failure {
                            Err("injected CommandCellWatch boot recovery failure".to_string())
                        } else {
                            chat_events
                                .settle_all_started_command_cell_watch_deliveries_async()
                                .await
                                .map(|_| ())
                                .map_err(|error| error.to_string())
                        };
                        if let Some(owner) = owner.upgrade() {
                            let mut recovery = owner.command_cell_watch_recovery.lock().await;
                            recovery.completed = result.is_ok();
                            recovery.running = None;
                            match &result {
                                Ok(()) => {
                                    owner.clear_projection_degraded("command_cell_watch-recovery")
                                }
                                Err(error) => owner.mark_projection_degraded(
                                    "command_cell_watch-recovery",
                                    error.clone(),
                                ),
                            }
                        }
                        let _ = settled.send(Some(result));
                    }));
                    receipt
                }
            }
        };
        loop {
            if let Some(result) = receipt.borrow().clone() {
                return result;
            }
            receipt.changed().await.map_err(|_| {
                "CommandCellWatch boot recovery owner closed without a typed receipt".to_string()
            })?;
        }
    }

    #[cfg(test)]
    async fn reset_command_cell_watch_recovery_for_test(
        &self,
        barrier: Option<CommandCellWatchRecoveryTestBarrier>,
    ) {
        let mut recovery = self.command_cell_watch_recovery.lock().await;
        recovery.completed = false;
        recovery.running = None;
        *self
            .command_cell_watch_recovery_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = barrier;
    }

    #[cfg(test)]
    fn fail_next_command_cell_watch_recovery_for_test(&self) {
        self.command_cell_watch_recovery_failures
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    async fn wait_after_command_cell_watch_started_for_test(&self) {
        let barrier = self
            .command_cell_watch_started_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(barrier) = barrier {
            let _ = barrier.entered.send(());
            let _ = barrier.release.await;
        }
    }

    #[cfg(test)]
    async fn wait_after_command_cell_watch_snapshot_for_test(&self) {
        let barrier = self
            .command_cell_watch_snapshot_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(barrier) = barrier {
            let _ = barrier.entered.send(());
            let _ = barrier.release.await;
        }
    }

    #[cfg(test)]
    async fn wait_after_command_cell_watch_lease_for_test(&self) {
        let barrier = self
            .command_cell_watch_lease_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(barrier) = barrier {
            let _ = barrier.entered.send(());
            let _ = barrier.release.await;
        }
    }

    pub fn chat_events(&self) -> Arc<crate::chat_event_log::ChatEventLog> {
        self.chat_events.clone()
    }

    pub fn bind_agent(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        agent: &crate::agent_handle::AgentHandle,
    ) {
        if workspace_id.trim().is_empty() || conversation_id.trim().is_empty() {
            return;
        }
        self.command_cell_delivery_agents
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                CommandCellDeliveryAgentKey {
                    workspace_id: workspace_id.to_string(),
                    conversation_id: conversation_id.to_string(),
                },
                Arc::downgrade(agent.inner()),
            );
    }

    pub fn bind_foreground_turns(
        &self,
        foreground_turns: crate::foreground_turn::ForegroundTurnControl,
    ) {
        *self
            .foreground_turns
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(foreground_turns);
    }

    fn agent_for(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Option<crate::agent_handle::AgentHandle> {
        let mut agents = self
            .command_cell_delivery_agents
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let key = CommandCellDeliveryAgentKey {
            workspace_id: workspace_id.to_string(),
            conversation_id: conversation_id.to_string(),
        };
        let agent = agents
            .get(&key)
            .and_then(std::sync::Weak::upgrade)
            .map(crate::agent_handle::AgentHandle::from_arc);
        if agent.is_none() {
            agents.remove(&key);
        }
        agent
    }

    pub fn projection_diagnostics(&self) -> Vec<CommandCellProjectionDiagnostic> {
        self.projection_degraded
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .map(|debt| debt.diagnostic.clone())
            .collect()
    }

    fn mark_projection_degraded(&self, cell_id: &str, message: impl Into<String>) {
        let diagnostic = CommandCellProjectionDiagnostic {
            cell_id: cell_id.to_string(),
            message: message.into(),
        };
        let mut debts = self
            .projection_degraded
            .write()
            .unwrap_or_else(|error| error.into_inner());
        match debts.get_mut(cell_id) {
            Some(debt) => debt.diagnostic = diagnostic,
            None => {
                debts.insert(
                    cell_id.to_string(),
                    CommandCellProjectionDebt {
                        diagnostic,
                        _observation: Mutex::new(None),
                    },
                );
            }
        }
    }

    fn retain_projection_observation(
        &self,
        cell_id: &str,
        observation: CommandCellObservationLease,
    ) {
        let mut debts = self
            .projection_degraded
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let debt = debts
            .entry(cell_id.to_string())
            .or_insert_with(|| CommandCellProjectionDebt {
                diagnostic: CommandCellProjectionDiagnostic {
                    cell_id: cell_id.to_string(),
                    message: "terminal persistence exhausted its repair budget".to_string(),
                },
                _observation: Mutex::new(None),
            });
        *debt
            ._observation
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(observation);
    }

    fn clear_projection_degraded(&self, cell_id: &str) {
        self.projection_degraded
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .remove(cell_id);
    }

    pub fn scoped(
        self: &Arc<Self>,
        execution_scope: crate::workspace::WorkspaceExecutionScope,
        store: Option<Arc<TaskRuntimeStore>>,
    ) -> Arc<dyn CommandCellRegistry> {
        if let Some(store) = store.as_ref() {
            self.bind_store(store);
        }
        Arc::new(ScopedCommandCellRegistry {
            service: self.clone(),
            execution_scope,
            executor: None,
            require_invocation_scope: false,
            store: store.as_ref().map(Arc::downgrade),
        })
    }

    /// Keep the shared registry/observer owner while selecting this immutable
    /// host's actual executor. `working_dir` still comes from each invocation,
    /// including an isolated writer checkout; this never substitutes a root.
    pub fn scoped_with_executor(
        self: &Arc<Self>,
        execution_scope: crate::workspace::WorkspaceExecutionScope,
        store: Option<Arc<TaskRuntimeStore>>,
        executor: Arc<dyn SandboxExecutor>,
    ) -> Arc<dyn CommandCellRegistry> {
        if let Some(store) = store.as_ref() {
            self.bind_store(store);
        }
        Arc::new(ScopedCommandCellRegistry {
            service: self.clone(),
            execution_scope,
            executor: Some(executor),
            require_invocation_scope: false,
            store: store.as_ref().map(Arc::downgrade),
        })
    }

    pub(crate) fn scoped_for_agent(
        self: &Arc<Self>,
        execution_scope: crate::workspace::WorkspaceExecutionScope,
        store: Option<Arc<TaskRuntimeStore>>,
        executor: Arc<dyn SandboxExecutor>,
    ) -> Arc<dyn CommandCellRegistry> {
        if let Some(store) = store.as_ref() {
            self.bind_store(store);
        }
        Arc::new(ScopedCommandCellRegistry {
            service: self.clone(),
            execution_scope,
            executor: Some(executor),
            require_invocation_scope: true,
            store: store.as_ref().map(Arc::downgrade),
        })
    }

    pub fn bind_store(self: &Arc<Self>, store: &Arc<TaskRuntimeStore>) {
        store.bind_command_cell_runtime(Arc::downgrade(self));
        self.stores_by_workspace
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .insert(store.active_workspace_id(), Arc::downgrade(store));
    }

    fn store_for_workspace(&self, workspace_id: &str) -> Option<Arc<TaskRuntimeStore>> {
        let mut stores = self
            .stores_by_workspace
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let store = stores.get(workspace_id).and_then(Weak::upgrade);
        if store.is_none() {
            stores.remove(workspace_id);
        }
        store
    }

    fn track(&self, scope: &RunCellScope, cell_id: &str) {
        self.run_cells
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .entry(scope.clone())
            .or_default()
            .insert(cell_id.to_string());
    }

    fn forget(&self, scope: &RunCellScope, cell_id: &str) {
        let mut run_cells = self
            .run_cells
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let remove_run = run_cells.get_mut(scope).is_some_and(|cells| {
            cells.remove(cell_id);
            cells.is_empty()
        });
        if remove_run {
            run_cells.remove(scope);
        }
    }

    fn track_chat(&self, scope: &ChatCellScope, cell_id: &str) {
        self.chat_cells
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .entry(scope.clone())
            .or_default()
            .insert(cell_id.to_string());
    }

    fn forget_chat(&self, scope: &ChatCellScope, cell_id: &str) {
        let mut chat_cells = self
            .chat_cells
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let remove_scope = chat_cells.get_mut(scope).is_some_and(|cells| {
            cells.remove(cell_id);
            cells.is_empty()
        });
        if remove_scope {
            chat_cells.remove(scope);
        }
    }

    fn append_chat_cell_fact_sync(
        chat_events: &crate::chat_event_log::ChatEventLog,
        scope: &ChatCellScope,
        cell: &BackgroundCellState,
        settled: bool,
    ) -> Result<(), String> {
        let replay = chat_events
            .replay(
                &scope.workspace_id,
                Some(&scope.conversation_id),
                &scope.root_turn_id,
                0,
            )
            .map_err(|error| error.to_string())?;
        if let Some(existing) = find_chat_cell_fact(&replay.events, &cell.cell_id, settled) {
            return if existing == cell {
                Ok(())
            } else {
                Err(format!(
                    "conflicting ordinary-chat command-cell fact for {}",
                    cell.cell_id
                ))
            };
        }
        let event = if settled {
            crate::chat_driver::ChatDriverEvent::CommandCellSettled {
                cell: Box::new(cell.clone()),
            }
        } else {
            crate::chat_driver::ChatDriverEvent::CommandCellStarted {
                cell: Box::new(cell.clone()),
            }
        };
        match chat_events.append(
            &scope.workspace_id,
            Some(&scope.conversation_id),
            &scope.root_turn_id,
            event,
        ) {
            Ok(_) => Ok(()),
            Err(append_error) => {
                let repaired = chat_events
                    .replay(
                        &scope.workspace_id,
                        Some(&scope.conversation_id),
                        &scope.root_turn_id,
                        0,
                    )
                    .map_err(|repair_error| {
                        format!("{append_error}; journal repair failed: {repair_error}")
                    })?;
                match find_chat_cell_fact(&repaired.events, &cell.cell_id, settled) {
                    Some(existing) if existing == cell => Ok(()),
                    Some(_) => Err(format!(
                        "conflicting ordinary-chat command-cell fact after repair for {}",
                        cell.cell_id
                    )),
                    None => Err(append_error.to_string()),
                }
            }
        }
    }

    async fn append_chat_cell_fact(
        &self,
        scope: &ChatCellScope,
        cell: &BackgroundCellState,
        settled: bool,
    ) -> Result<(), String> {
        let chat_events = self.chat_events.clone();
        let scope = scope.clone();
        let cell = cell.clone();
        self.product_data_flow
            .run("persist ordinary-chat command cell", move || {
                Self::append_chat_cell_fact_sync(&chat_events, &scope, &cell, settled)
            })
            .await
            .map_err(|error| error.to_string())?
    }

    async fn cell_state_for_watch(
        &self,
        key: &CommandCellWatchKey,
        store: Option<&Arc<TaskRuntimeStore>>,
    ) -> Result<BackgroundCellState, CommandCellError> {
        if let Some(run_id) = key.run_id.as_deref() {
            let current_turn_id = key
                .current_turn_id
                .as_deref()
                .filter(|turn_id| !turn_id.trim().is_empty())
                .ok_or_else(|| CommandCellError::Validation {
                    message: "watch_cell requires current TaskRun turn identity".to_string(),
                })?;
            let store = store.cloned().ok_or_else(|| CommandCellError::Validation {
                message: "CommandCellWatch requires the exact TaskRuntimeStore".to_string(),
            })?;
            let run_id = run_id.to_string();
            let cell_id = key.cell_id.clone();
            let workspace_id = key.workspace_id.clone();
            let conversation_id = key.conversation_id.clone();
            let current_turn_id = current_turn_id.to_string();
            return super::executor::TaskRuntimeOperation::new(store)
                .run_store("load CommandCellWatch TaskRun cell", move |store| {
                    let exact_owner = store.get_run(&run_id)?.is_some_and(|run| {
                        run.workspace_id == workspace_id && run.conversation_id == conversation_id
                    });
                    if !exact_owner {
                        return Ok(None);
                    }
                    let cell = store
                        .list_background_cells(&run_id)
                        .map(|cells| cells.into_iter().find(|cell| cell.cell_id == cell_id))?;
                    Ok(cell
                        .filter(|cell| cell.turn_id.as_deref() == Some(current_turn_id.as_str())))
                })
                .await
                .map_err(|error| CommandCellError::Runtime {
                    message: error.to_string(),
                })?
                .ok_or_else(|| CommandCellError::Validation {
                    message: "watch_cell cannot cross its exact cell owner scope".to_string(),
                });
        }
        let chat_events = self.chat_events.clone();
        let key = key.clone();
        self.product_data_flow
            .run("load CommandCellWatch ordinary-chat cell", move || {
                let replay = chat_events.replay(
                    &key.workspace_id,
                    Some(&key.conversation_id),
                    &key.root_turn_id,
                    0,
                )?;
                Ok::<Option<BackgroundCellState>, crate::chat_event_log::ChatEventLogError>(
                    find_chat_cell_fact(&replay.events, &key.cell_id, true)
                        .or_else(|| find_chat_cell_fact(&replay.events, &key.cell_id, false))
                        .cloned(),
                )
            })
            .await
            .map_err(|error| CommandCellError::Runtime {
                message: error.to_string(),
            })?
            .map_err(|error| CommandCellError::Runtime {
                message: error.to_string(),
            })?
            .ok_or_else(|| CommandCellError::Validation {
                message: "watch_cell cannot cross its exact cell owner scope".to_string(),
            })
    }

    fn owns_active_cell(&self, key: &CommandCellWatchKey) -> bool {
        match key.run_id.as_deref() {
            Some(run_id) => key.run_store_id.is_some_and(|store_id| {
                self.run_cells
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(&RunCellScope {
                        store_id,
                        run_id: run_id.to_owned(),
                    })
                    .is_some_and(|cells| cells.contains(&key.cell_id))
            }),
            None => self
                .chat_cells
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .get(&ChatCellScope {
                    workspace_id: key.workspace_id.clone(),
                    conversation_id: key.conversation_id.clone(),
                    root_turn_id: key.root_turn_id.clone(),
                })
                .is_some_and(|cells| cells.contains(&key.cell_id)),
        }
    }

    async fn watch_cell(
        self: &Arc<Self>,
        execution_scope: &crate::workspace::WorkspaceExecutionScope,
        context: &ToolContext,
        cell_id: &str,
        new_generation: bool,
    ) -> Result<CommandCellWatchReceipt, CommandCellError> {
        let conversation_id =
            context
                .conversation_id
                .clone()
                .ok_or_else(|| CommandCellError::Validation {
                    message: "watch_cell requires conversation identity".to_string(),
                })?;
        let root_turn_id =
            context
                .message_id
                .clone()
                .ok_or_else(|| CommandCellError::Validation {
                    message: "watch_cell requires root message identity".to_string(),
                })?;
        let current_turn_id = context.run_id.as_ref().and_then(|_| {
            context
                .turn_id
                .as_deref()
                .map(str::trim)
                .filter(|turn_id| !turn_id.is_empty())
                .map(str::to_string)
        });
        let access_scope = crate::chat_resources::current_cell_access_scope();
        let store = if access_scope.is_some() {
            crate::chat_resources::current_chat_resources()
                .and_then(|resources| resources.store.clone())
        } else {
            self.store_for_workspace(execution_scope.workspace_id())
        };
        let key = CommandCellWatchKey {
            access_scope,
            run_store_id: context
                .run_id
                .as_ref()
                .and_then(|_| store.as_ref().map(|store| store.command_cell_owner_id())),
            workspace_id: execution_scope.workspace_id().to_string(),
            conversation_id,
            run_id: context.run_id.clone(),
            root_turn_id,
            current_turn_id,
            cell_id: cell_id.to_string(),
        };
        {
            let state = self
                .command_cell_watches
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if state.closed {
                return Err(CommandCellError::Shutdown);
            }
            if let Some(active) = state.active.get(&key) {
                return Ok(active.receipt.clone());
            }
            if !new_generation && let Some(latest) = state.latest.get(&key) {
                return Ok(latest.clone());
            }
        }

        if let Some(scope) = key.access_scope.as_deref()
            && !self.inner.belongs_to_scope(cell_id, scope)
        {
            return Err(CommandCellError::NotFound {
                cell_id: cell_id.to_owned(),
            });
        }

        // The lease reveals no cell data, but pins any retained framework
        // terminal before disk-backed exact-owner validation begins. A failed
        // durable owner check drops it without creating a receipt or dispatch.
        let watcher = CommandCellWatcher::acquire(
            self.inner.clone(),
            cell_id,
            CommandCellWatchConfig {
                yield_ms: 30_000,
                excerpt_chars: OUTPUT_EXCERPT_CHARS,
                cancellation: CommandCellWatchCancellation::DrainToTerminal { yield_ms: 100 },
            },
        )?;
        #[cfg(test)]
        self.wait_after_command_cell_watch_lease_for_test().await;
        // Durable state owns identity and terminal truth. The live active set
        // only proves that a non-terminal process resource still belongs to
        // this process. Re-read after a failed live check to close the window
        // where terminal persistence and active-owner retirement race watch.
        let mut base_cell = self.cell_state_for_watch(&key, store.as_ref()).await?;
        #[cfg(test)]
        self.wait_after_command_cell_watch_snapshot_for_test().await;
        if base_cell.is_active() && !self.owns_active_cell(&key) {
            base_cell = self.cell_state_for_watch(&key, store.as_ref()).await?;
        }
        if base_cell.is_active() && !self.owns_active_cell(&key) {
            return Err(CommandCellError::Validation {
                message: "watch_cell cannot cross its exact cell owner scope".to_string(),
            });
        }
        // The framework watcher bridges this durable snapshot to a retained,
        // deterministic terminal observation. A retained terminal is
        // retry-readable without model execution.
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|error| CommandCellError::Runtime {
                message: format!("Tokio runtime is unavailable: {error}"),
            })?;
        let cancel = echo_agent::agent::CancellationToken::new();
        let receipt = {
            let mut state = self
                .command_cell_watches
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if state.closed {
                return Err(CommandCellError::Shutdown);
            }
            if let Some(active) = state.active.get(&key) {
                return Ok(active.receipt.clone());
            }
            if !new_generation && let Some(latest) = state.latest.get(&key) {
                return Ok(latest.clone());
            }
            if state.active.len() >= MAX_ACTIVE_COMMAND_CELL_WATCHES {
                return Err(CommandCellError::Runtime {
                    message: "process CommandCellWatch capacity is full".to_string(),
                });
            }
            let watch_generation = state
                .latest
                .get(&key)
                .map(|receipt| receipt.watch_generation.saturating_add(1))
                .unwrap_or(1);
            let receipt = CommandCellWatchReceipt {
                execution_id: format!("command_cell_watch-{}", uuid::Uuid::new_v4()),
                watch_generation,
                cell_id: cell_id.to_string(),
                workspace_id: key.workspace_id.clone(),
                conversation_id: key.conversation_id.clone(),
                run_id: key.run_id.clone(),
                root_turn_id: key.root_turn_id.clone(),
                state: CommandCellWatchState::Started,
                started_at: chrono::Utc::now(),
                settled_at: None,
            };
            state.latest.insert(key.clone(), receipt.clone());
            state.active.insert(
                key.clone(),
                ActiveCommandCellWatch {
                    receipt: receipt.clone(),
                    cancel: cancel.clone(),
                },
            );
            let service = self.clone();
            let observers = self.observers.clone();
            let receipt_for_task = receipt.clone();
            drop(observers.spawn_on(
                async move {
                    match watcher.wait_terminal(&cancel).await {
                        Ok(observation) => {
                            let settled_receipt = service.mark_command_cell_watch_settled(
                                &key,
                                &receipt_for_task,
                                observation.cancellation_observed,
                            );
                            let settled_execution_id = settled_receipt.execution_id.clone();
                            let cell = project_terminal_observation(base_cell, observation);
                            if let Err(error) = service
                                .publish_command_cell_watch(CommandCellWatchResult {
                                    receipt: settled_receipt,
                                    cell,
                                })
                                .await
                            {
                                service
                                    .mark_projection_degraded(&settled_execution_id, error.clone());
                                tracing::error!(%error, "CommandCellWatch result publication remained degraded");
                            }
                        }
                        Err(error) => {
                            let settled = service.mark_command_cell_watch_failed(
                                &key,
                                &receipt_for_task,
                                error.to_string(),
                            );
                            let settled_execution_id = settled.execution_id.clone();
                            service.mark_projection_degraded(
                                &settled_execution_id,
                                error.to_string(),
                            );
                            tracing::warn!(
                                execution_id = settled_execution_id,
                                %error,
                                "CommandCellWatch failed before terminal truth was observed"
                            );
                        }
                    }
                },
                &runtime,
            ));
            receipt
        };
        Ok(receipt)
    }

    fn mark_command_cell_watch_failed(
        &self,
        key: &CommandCellWatchKey,
        receipt: &CommandCellWatchReceipt,
        message: String,
    ) -> CommandCellWatchReceipt {
        let mut state = self
            .command_cell_watches
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.active.remove(key);
        let mut failed = receipt.clone();
        failed.state = CommandCellWatchState::Failed;
        failed.settled_at = Some(chrono::Utc::now());
        state.latest.insert(key.clone(), failed.clone());
        tracing::warn!(execution_id = receipt.execution_id, %message, "CommandCellWatch failed");
        failed
    }

    fn mark_command_cell_watch_settled(
        &self,
        key: &CommandCellWatchKey,
        receipt: &CommandCellWatchReceipt,
        cancellation_observed: bool,
    ) -> CommandCellWatchReceipt {
        let mut settled = receipt.clone();
        settled.state = if cancellation_observed {
            CommandCellWatchState::Cancelled
        } else {
            CommandCellWatchState::Settled
        };
        settled.settled_at = Some(chrono::Utc::now());
        let mut state = self
            .command_cell_watches
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.active.remove(key);
        state.latest.insert(key.clone(), settled.clone());
        state
            .settled_order
            .push_back((key.clone(), settled.watch_generation));
        while state.settled_order.len() > SETTLED_COMMAND_CELL_WATCH_RETENTION {
            let Some((old_key, old_generation)) = state.settled_order.pop_front() else {
                break;
            };
            let remove = state
                .latest
                .get(&old_key)
                .is_some_and(|latest| latest.watch_generation == old_generation)
                && !state.active.contains_key(&old_key);
            if remove {
                state.latest.remove(&old_key);
            }
        }
        settled
    }

    async fn interrupt_command_cell_watch(
        &self,
        execution_scope: &crate::workspace::WorkspaceExecutionScope,
        context: &ToolContext,
        execution_id: &str,
        expected_generation: u64,
    ) -> Result<CommandCellWatchReceipt, String> {
        let (cancel, receipt) = {
            let state = self
                .command_cell_watches
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let access_scope = crate::chat_resources::current_cell_access_scope();
            let active = state
                .active
                .iter()
                .find_map(|(key, active)| {
                    (active.receipt.execution_id == execution_id
                        && key.access_scope == access_scope
                        && key.workspace_id == execution_scope.workspace_id()
                        && Some(key.conversation_id.as_str()) == context.conversation_id.as_deref()
                        && (access_scope.is_some()
                            || (key.run_id == context.run_id
                                && Some(key.root_turn_id.as_str())
                                    == context.message_id.as_deref()
                                && (key.run_id.is_none()
                                    || key.current_turn_id.as_deref()
                                        == context.turn_id.as_deref().map(str::trim)))))
                    .then_some(active)
                })
                .ok_or_else(|| {
                    format!("CommandCellWatch execution '{execution_id}' is not active")
                })?;
            if active.receipt.watch_generation != expected_generation {
                return Err(format!(
                    "CommandCellWatch generation mismatch: expected {expected_generation}, active {}",
                    active.receipt.watch_generation
                ));
            }
            (active.cancel.clone(), active.receipt.clone())
        };
        cancel.cancel();
        Ok(receipt)
    }

    async fn publish_command_cell_watch(
        self: &Arc<Self>,
        result: CommandCellWatchResult,
    ) -> Result<(), String> {
        self.ensure_command_cell_watch_recovery().await?;
        let mut delay = Duration::from_millis(50);
        let mut attempt = 0_u64;
        loop {
            attempt = attempt.saturating_add(1);
            let chat_events = self.chat_events.clone();
            let append_result = result.clone();
            let persisted = self
                .product_data_flow
                .run("persist CommandCellWatch Ready fact", move || {
                    chat_events.append(
                        &append_result.receipt.workspace_id,
                        Some(&append_result.receipt.conversation_id),
                        &append_result.receipt.root_turn_id,
                        crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
                            result: Box::new(append_result.clone()),
                        },
                    )
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map(|_| ()).map_err(|error| error.to_string()));
            match persisted {
                Ok(()) => {
                    self.clear_projection_degraded(&result.receipt.execution_id);
                    break;
                }
                Err(error) => {
                    self.mark_projection_degraded(&result.receipt.execution_id, error.clone());
                    tracing::warn!(
                        execution_id = result.receipt.execution_id,
                        attempt,
                        %error,
                        "retrying CommandCellWatch Ready persistence"
                    );
                    if attempt >= MAX_PROJECTION_REPAIR_ATTEMPTS {
                        return Err(format!(
                            "CommandCellWatch '{}' Ready persistence exhausted its repair budget: {error}",
                            result.receipt.execution_id
                        ));
                    }
                    tokio::time::sleep(delay).await;
                    delay = delay.saturating_mul(2).min(Duration::from_secs(1));
                }
            }
        }

        let instruction = render_command_cell_watch_handoff(&result);
        let foreground_turns = self
            .foreground_turns
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let snapshots = foreground_turns
            .as_ref()
            .and_then(|turns| {
                turns
                    .snapshots_for_conversation_scoped(
                        &result.receipt.workspace_id,
                        &result.receipt.conversation_id,
                    )
                    .ok()
            })
            .unwrap_or_default();
        let snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.root_turn_id == result.receipt.root_turn_id)
            .or_else(|| snapshots.first());
        if let (Some(snapshot), Some(agent)) = (
            snapshot,
            self.agent_for(
                &result.receipt.workspace_id,
                &result.receipt.conversation_id,
            ),
        ) {
            let mut acknowledgement = CommandCellWatchAcknowledgement {
                execution_id: result.receipt.execution_id.clone(),
                watch_generation: result.receipt.watch_generation,
                cell_id: result.receipt.cell_id.clone(),
                workspace_id: result.receipt.workspace_id.clone(),
                conversation_id: result.receipt.conversation_id.clone(),
                root_turn_id: result.receipt.root_turn_id.clone(),
                acknowledged_turn_id: snapshot.active_turn_id.clone(),
                outcome: CommandCellWatchDeliveryOutcome::OutcomeUnknown,
            };
            self.persist_command_cell_watch_delivery_fact(&result, "DeliveryStarted", || {
                crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted {
                    acknowledgement: acknowledgement.clone(),
                }
            })
            .await?;
            #[cfg(test)]
            self.wait_after_command_cell_watch_started_for_test().await;
            let mut steer = match agent
                .steer_input_tracked(
                    Some(&snapshot.active_turn_id),
                    echo_agent::llm::types::Message::user(instruction),
                )
                .await
            {
                Ok(steer) => steer,
                Err(_) => {
                    self.persist_command_cell_watch_delivery_fact(&result, "Acknowledged", || {
                        crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged {
                            acknowledgement: acknowledgement.clone(),
                        }
                    })
                    .await?;
                    return Ok(());
                }
            };
            let state = tokio::select! {
                _ = self.shutdown.cancelled() => None,
                state = steer.wait_for_drained() => Some(state),
            };
            if state.is_some_and(|state| state.was_drained()) {
                acknowledgement.acknowledged_turn_id = steer.turn_id().to_string();
                acknowledgement.outcome = CommandCellWatchDeliveryOutcome::Drained;
            }
            self.persist_command_cell_watch_delivery_fact(&result, "Acknowledged", || {
                crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged {
                    acknowledgement: acknowledgement.clone(),
                }
            })
            .await?;
        }
        Ok(())
    }

    async fn persist_command_cell_watch_delivery_fact<F>(
        &self,
        result: &CommandCellWatchResult,
        fact: &'static str,
        event: F,
    ) -> Result<(), String>
    where
        F: Fn() -> crate::chat_driver::ChatDriverEvent,
    {
        let mut delay = Duration::from_millis(50);
        for attempt in 1..=MAX_PROJECTION_REPAIR_ATTEMPTS {
            let chat_events = self.chat_events.clone();
            let workspace_id = result.receipt.workspace_id.clone();
            let conversation_id = result.receipt.conversation_id.clone();
            let root_turn_id = result.receipt.root_turn_id.clone();
            let durable_event = event();
            let persisted = self
                .product_data_flow
                .run("persist CommandCellWatch delivery fact", move || {
                    chat_events.append(
                        &workspace_id,
                        Some(&conversation_id),
                        &root_turn_id,
                        durable_event,
                    )
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map(|_| ()).map_err(|error| error.to_string()));
            match persisted {
                Ok(()) => {
                    self.clear_projection_degraded(&result.receipt.execution_id);
                    return Ok(());
                }
                Err(error) => {
                    self.mark_projection_degraded(&result.receipt.execution_id, error.clone());
                    tracing::warn!(
                        execution_id = result.receipt.execution_id,
                        attempt,
                        %error,
                        fact,
                        "retrying CommandCellWatch delivery fact persistence"
                    );
                    if attempt >= MAX_PROJECTION_REPAIR_ATTEMPTS {
                        return Err(format!(
                            "CommandCellWatch '{}' {fact} persistence exhausted its repair budget: {error}",
                            result.receipt.execution_id
                        ));
                    }
                    tokio::select! {
                        _ = self.shutdown.cancelled() => {
                            return Err(format!("CommandCellWatch {fact} persistence stopped during shutdown"));
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                    delay = delay.saturating_mul(2).min(Duration::from_secs(1));
                }
            }
        }
        Err(format!(
            "CommandCellWatch {fact} persistence did not settle"
        ))
    }

    pub(crate) async fn project_pending_command_cell_watches(
        self: &Arc<Self>,
        workspace_id: &str,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<Option<String>, String> {
        self.ensure_command_cell_watch_recovery().await?;
        let chat_events = self.chat_events.clone();
        let pending_workspace_id = workspace_id.to_string();
        let pending_conversation_id = conversation_id.to_string();
        let pending = self
            .product_data_flow
            .run("project pending CommandCellWatch results", move || {
                chat_events
                    .pending_command_cell_watches_for_conversation(
                        &pending_workspace_id,
                        &pending_conversation_id,
                    )
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())??;
        if pending.is_empty() {
            return Ok(None);
        }
        let mut rendered = String::from("[pending_command_cell_watches]\n");
        for result in &pending {
            rendered.push_str(&render_command_cell_watch_handoff(result));
            rendered.push('\n');
            let acknowledgement = CommandCellWatchAcknowledgement {
                execution_id: result.receipt.execution_id.clone(),
                watch_generation: result.receipt.watch_generation,
                cell_id: result.receipt.cell_id.clone(),
                workspace_id: result.receipt.workspace_id.clone(),
                conversation_id: result.receipt.conversation_id.clone(),
                root_turn_id: result.receipt.root_turn_id.clone(),
                acknowledged_turn_id: turn_id.to_string(),
                outcome: CommandCellWatchDeliveryOutcome::OutcomeUnknown,
            };
            self.persist_command_cell_watch_delivery_fact(result, "DeliveryStarted", || {
                crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted {
                    acknowledgement: acknowledgement.clone(),
                }
            })
            .await?;
            self.persist_command_cell_watch_delivery_fact(result, "Acknowledged", || {
                crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged {
                    acknowledgement: acknowledgement.clone(),
                }
            })
            .await?;
        }
        rendered.push_str("[/pending_command_cell_watches]");
        Ok(Some(rendered))
    }

    pub(crate) fn stop_run(&self, store_id: uuid::Uuid, run_id: &str) -> usize {
        let scope = RunCellScope {
            store_id,
            run_id: run_id.to_string(),
        };
        let cells = self
            .run_cells
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(&scope)
            .cloned()
            .unwrap_or_default();
        cells
            .into_iter()
            .filter(|cell_id| self.inner.stop(cell_id))
            .count()
    }

    #[cfg(test)]
    fn wait_before_launch_registration_for_test(&self) -> Result<(), CommandCellError> {
        let barrier = self
            .launch_registration_barrier
            .lock()
            .map_err(|error| CommandCellError::Runtime {
                message: error.to_string(),
            })?
            .take();
        if let Some(barrier) = barrier {
            barrier
                .entered
                .send(())
                .map_err(|error| CommandCellError::Runtime {
                    message: error.to_string(),
                })?;
            barrier
                .release
                .recv_timeout(Duration::from_secs(10))
                .map_err(|error| CommandCellError::Runtime {
                    message: format!("launch registration test barrier did not release: {error}"),
                })?;
        }
        Ok(())
    }

    pub fn begin_shutdown(&self) -> Result<(), String> {
        #[cfg(test)]
        if let Some(probe) = self
            .shutdown_registration_probe
            .lock()
            .map_err(|error| error.to_string())?
            .take()
        {
            let _ = probe.send(());
        }
        // 与 launch 共用入口临界区：关闭检查通过的调用必须先登记原 producer，
        // 再关闭 TaskTracker；否则 close 后的晚登记可能逃过 shutdown 的等待。
        let launch_admission = self
            .launch_observations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.shutdown.cancel();
        let active_command_cell_watches = {
            let mut state = self
                .command_cell_watches
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.closed = true;
            state
                .active
                .values()
                .map(|active| active.cancel.clone())
                .collect::<Vec<_>>()
        };
        self.observers.close();
        drop(launch_admission);
        // 物理执行和未开闸的准备任务一并由框架关闭，宿主仅取消产品 watch。
        self.inner.begin_shutdown();
        for cancel in active_command_cell_watches {
            cancel.cancel();
        }
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        let mut failures = Vec::new();
        if let Err(error) = self.begin_shutdown() {
            failures.push(error);
        }
        let settlement = tokio::time::timeout(OBSERVER_SHUTDOWN_TIMEOUT, async {
            let (shutdown, ()) = tokio::join!(self.inner.shutdown(), self.observers.wait());
            shutdown.map_err(|error| error.to_string())
        })
        .await;
        match settlement {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.push(error),
            Err(_) => failures.push(format!(
                "command-cell framework and observer shutdown did not settle within {} seconds",
                OBSERVER_SHUTDOWN_TIMEOUT.as_secs()
            )),
        }
        let degraded = self
            .projection_degraded
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .map(|diagnostic| {
                format!(
                    "{}: {}",
                    diagnostic.diagnostic.cell_id, diagnostic.diagnostic.message
                )
            })
            .collect::<Vec<_>>();
        if !degraded.is_empty() {
            failures.push(format!(
                "command-cell projection debt remained at shutdown: {}",
                degraded.join("; ")
            ));
        }
        let product_data_debt = (!failures.is_empty()).then(|| failures.join("; "));
        self.product_data_flow.settle(product_data_debt);
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
}

enum CellProjection {
    Run(RunCellScope),
    Chat(ChatCellScope),
}

#[derive(Clone)]
struct ScopedCommandCellRegistry {
    service: Arc<CommandCellRuntimeService>,
    execution_scope: crate::workspace::WorkspaceExecutionScope,
    executor: Option<Arc<dyn SandboxExecutor>>,
    require_invocation_scope: bool,
    store: Option<Weak<TaskRuntimeStore>>,
}

impl ScopedCommandCellRegistry {
    fn launch_store(&self) -> Option<Arc<TaskRuntimeStore>> {
        let store = self.store.as_ref().and_then(Weak::upgrade)?;
        if self.require_invocation_scope {
            let resources = crate::chat_resources::current_chat_resources()?;
            if !Arc::ptr_eq(resources.store.as_ref()?, &store) {
                return None;
            }
        }
        (store.active_workspace_id() == self.execution_scope.workspace_id()).then_some(store)
    }

    fn access_scope(&self) -> Option<String> {
        if self.require_invocation_scope {
            return crate::chat_resources::current_cell_access_scope();
        }
        // 受信任的宿主调用无会话 token，仍须限制在原始数据库和代次范围内。
        let database = self.launch_store()?.sqlite_database()?;
        Some(
            serde_json::json!([
                "workspace",
                database.database_id(),
                database.product_data_generation(),
                database.path().as_os_str().as_encoded_bytes(),
                self.execution_scope.workspace_id()
            ])
            .to_string(),
        )
    }

    fn can_access(&self, cell_id: &str) -> bool {
        self.access_scope()
            .is_some_and(|scope| self.service.inner.belongs_to_scope(cell_id, &scope))
    }

    async fn prepare(
        &self,
        request: CommandCellRequest,
        access_scope: Option<String>,
        store: &TaskRuntimeStore,
    ) -> Result<(CommandCellReservation, CommandCellObservationLease), CommandCellError> {
        let database = store
            .sqlite_database()
            .ok_or_else(|| CommandCellError::Validation {
                message: "command-cell launch requires its original SQLite owner".into(),
            })?;
        let execution = echo_agent::sqlite::SqliteExecutionStore::new(database);
        if execution.scope_id() != self.execution_scope.workspace_id() {
            return Err(CommandCellError::Validation {
                message: "command-cell workspace differs from its execution store".into(),
            });
        }
        let reservation = self
            .service
            .inner
            .prepare_persisted(request, access_scope, Arc::new(execution))
            .await?;
        let observation = self.service.inner.observe(&reservation.receipt().cell_id)?;
        Ok((reservation, observation))
    }

    fn spawn_observer(
        &self,
        mut observation: CommandCellObservationLease,
        store: Arc<TaskRuntimeStore>,
        scope: CellProjection,
        started: BackgroundCellState,
        operation_reservation: super::executor::TaskRuntimeSettlementReservation,
    ) {
        let service = self.service.clone();
        let observers = service.observers.clone();
        let operation = super::executor::TaskRuntimeOperation::new(store.clone());
        let debt_owner = operation.clone();
        let label = match &scope {
            CellProjection::Run(_) => "observe command-cell terminal",
            CellProjection::Chat(_) => "observe ordinary-chat command-cell terminal",
        };
        let settlement =
            operation.spawn_reserved_settlement(label, operation_reservation, async move {
                let terminal = CommandCellWatcher::drain_retained(
                    service.inner.as_ref(),
                    &mut observation,
                    CommandCellWatchConfig {
                        excerpt_chars: OUTPUT_EXCERPT_CHARS,
                        ..Default::default()
                    },
                )
                .await;
                let cell = match terminal {
                    Ok(terminal) => project_terminal_observation(started, terminal),
                    Err(error) => BackgroundCellState {
                        phase: BackgroundCellPhase::Unknown,
                        terminal_cause: Some(BackgroundCellTerminalCause::ObserverFailed),
                        terminal_message: Some(error.to_string()),
                        finished_at: Some(chrono::Utc::now()),
                        ..started
                    },
                };
                let persisted = match &scope {
                    CellProjection::Run(scope) => {
                        let saved =
                            persist_terminal_with_retry(&store, &scope.run_id, &cell, &service)
                                .await;
                        service.forget(scope, &cell.cell_id);
                        saved
                    }
                    CellProjection::Chat(scope) => {
                        let saved = persist_chat_terminal_with_retry(&service, scope, &cell).await;
                        service.forget_chat(scope, &cell.cell_id);
                        saved
                    }
                };
                if persisted {
                    Ok(())
                } else {
                    let error = super::store::StoreError::InvalidPlan(format!(
                        "command-cell '{}' terminal persistence exhausted its repair budget",
                        cell.cell_id
                    ));
                    service.retain_projection_observation(&cell.cell_id, observation);
                    debt_owner.record_lifecycle_debt(label, &error);
                    Err(error)
                }
            });
        drop(observers.spawn(async move {
            match settlement.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::error!(%error, label, "command-cell projection failed"),
                Err(error) => {
                    tracing::error!(%error, label, "command-cell projection lost its receipt")
                }
            }
        }));
    }

    async fn launch_chat(
        &self,
        request: CommandCellRequest,
        access_scope: Option<String>,
        store: Arc<TaskRuntimeStore>,
        name: String,
        command_hash: String,
    ) -> Result<CommandCellLaunchReceipt, CommandCellError> {
        let owner = request.owner.clone();
        let conversation_id =
            owner
                .conversation_id
                .clone()
                .ok_or_else(|| CommandCellError::Validation {
                    message: "ordinary Chat cell requires conversation identity".to_string(),
                })?;
        let root_turn_id =
            owner
                .message_id
                .clone()
                .ok_or_else(|| CommandCellError::Validation {
                    message: "ordinary Chat cell requires root message identity".to_string(),
                })?;
        let operation = super::executor::TaskRuntimeOperation::new(store.clone());
        let operation_reservation = operation
            .reserve_settlement("observe ordinary-chat command-cell terminal")
            .map_err(|error| CommandCellError::Runtime {
                message: error.to_string(),
            })?;
        let (reservation, observation) = self.prepare(request, access_scope, &store).await?;
        let receipt = reservation.receipt().clone();
        let cell_id = receipt.cell_id.clone();
        let scope = ChatCellScope {
            workspace_id: self.execution_scope.workspace_id().to_string(),
            conversation_id,
            root_turn_id,
        };
        let started = prepared_projection(&receipt, &owner, name, command_hash);
        if let Err(error) = self
            .service
            .append_chat_cell_fact(&scope, &started, false)
            .await
        {
            let _ = self
                .service
                .inner
                .abort_prepared(reservation, format!("Started persistence failed: {error}"));
            return Err(CommandCellError::Runtime {
                message: format!("ordinary Chat cell start could not be persisted: {error}"),
            });
        }
        self.service.track_chat(&scope, &cell_id);
        let result = self.service.inner.start_prepared(reservation).await;
        self.spawn_observer(
            observation,
            store,
            CellProjection::Chat(scope),
            started,
            operation_reservation,
        );
        result
    }
}

/// Install the Task/Auto-safe deterministic command-cell watch surface.
pub(crate) fn install_watch_cell_tool(
    agent: &mut echo_agent::agent::ReactAgent,
    service: Arc<CommandCellRuntimeService>,
    execution_scope: crate::workspace::WorkspaceExecutionScope,
) {
    agent.add_tool(Box::new(WatchCellTool {
        service: service.clone(),
        execution_scope: execution_scope.clone(),
    }));
    agent.add_tool(Box::new(InterruptCommandCellWatchTool {
        service,
        execution_scope,
    }));
}

struct WatchCellTool {
    service: Arc<CommandCellRuntimeService>,
    execution_scope: crate::workspace::WorkspaceExecutionScope,
}

impl Tool for WatchCellTool {
    fn name(&self) -> &str {
        "watch_cell"
    }

    fn description(&self) -> &str {
        "Start a deterministic retained watch for one background command cell. Returns immediately so the current Agent can continue other work."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "cell_id": {
                    "type": "string",
                    "description": "Running cell ID returned by shell(background=true)"
                },
                "new_generation": {
                    "type": "boolean",
                    "description": "Start a new watch generation after the previous one settled"
                }
            },
            "required": ["cell_id"]
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        context: &'a ToolContext,
    ) -> BoxFuture<'a, echo_agent::error::Result<ToolResult>> {
        let service = self.service.clone();
        let execution_scope = self.execution_scope.clone();
        let operation: BoxFuture<'a, _> = Box::pin(async move {
            if crate::chat_resources::current_cell_access_scope().is_none() {
                return Ok(ToolResult::error(
                    "watch_cell requires its original conversation",
                ));
            }
            let cell_id = parameters
                .get("cell_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    echo_agent::error::ToolError::MissingParameter("cell_id".to_string())
                })?;
            let new_generation = parameters
                .get("new_generation")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            match service
                .watch_cell(&execution_scope, context, cell_id, new_generation)
                .await
            {
                Ok(receipt) => serde_json::to_string(&receipt)
                    .map(ToolResult::success)
                    .map_err(|error| {
                        echo_agent::error::ToolError::ExecutionFailed {
                            tool: "watch_cell".to_string(),
                            message: error.to_string(),
                        }
                        .into()
                    }),
                Err(error) => Ok(ToolResult::error(error.to_string())),
            }
        });
        match context.tool_execution_scope.as_ref() {
            Some(scope) => scope.scope(context, operation),
            None => operation,
        }
    }
}

struct InterruptCommandCellWatchTool {
    service: Arc<CommandCellRuntimeService>,
    execution_scope: crate::workspace::WorkspaceExecutionScope,
}

impl Tool for InterruptCommandCellWatchTool {
    fn name(&self) -> &str {
        "interrupt_command_cell_watch"
    }

    fn description(&self) -> &str {
        "Interrupt one exact command-cell watch generation without stopping its command cell."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "execution_id": { "type": "string" },
                "expected_generation": { "type": "integer", "minimum": 1 }
            },
            "required": ["execution_id", "expected_generation"]
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        parameters: ToolParameters,
        context: &'a ToolContext,
    ) -> BoxFuture<'a, echo_agent::error::Result<ToolResult>> {
        let service = self.service.clone();
        let execution_scope = self.execution_scope.clone();
        let operation: BoxFuture<'a, _> = Box::pin(async move {
            if crate::chat_resources::current_cell_access_scope().is_none() {
                return Ok(ToolResult::error(
                    "interrupt_command_cell_watch requires its original conversation",
                ));
            }
            let execution_id = parameters
                .get("execution_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    echo_agent::error::ToolError::MissingParameter("execution_id".to_string())
                })?;
            let expected_generation = parameters
                .get("expected_generation")
                .and_then(serde_json::Value::as_u64)
                .filter(|generation| *generation > 0)
                .ok_or_else(|| echo_agent::error::ToolError::InvalidParameter {
                    name: "expected_generation".to_string(),
                    message: "must be a positive u64".to_string(),
                })?;
            match service
                .interrupt_command_cell_watch(
                    &execution_scope,
                    context,
                    execution_id,
                    expected_generation,
                )
                .await
            {
                Ok(receipt) => serde_json::to_string(&receipt)
                    .map(ToolResult::success)
                    .map_err(|error| {
                        echo_agent::error::ToolError::ExecutionFailed {
                            tool: "interrupt_command_cell_watch".to_string(),
                            message: error.to_string(),
                        }
                        .into()
                    }),
                Err(error) => Ok(ToolResult::error(error)),
            }
        });
        match context.tool_execution_scope.as_ref() {
            Some(scope) => scope.scope(context, operation),
            None => operation,
        }
    }
}

impl ScopedCommandCellRegistry {
    fn launch_once(
        &self,
        mut request: CommandCellRequest,
        access_scope: Option<String>,
        store: Arc<TaskRuntimeStore>,
    ) -> BoxFuture<'_, Result<CommandCellLaunchReceipt, CommandCellError>> {
        Box::pin(async move {
            if let Some(executor) = self.executor.as_ref() {
                if request
                    .executor
                    .as_ref()
                    .is_some_and(|requested| !Arc::ptr_eq(requested, executor))
                {
                    return Err(CommandCellError::Validation {
                        message: "command-cell executor does not belong to the scoped project host"
                            .to_string(),
                    });
                }
                request.executor = Some(executor.clone());
                request.require_sandbox = true;
            }
            // Scope-local adapters never inherit another host's product
            // resource policy: every Echo cell, ordinary Chat or run-owned,
            // shares the same process-wide shell ceiling.
            request.resource_admission = Some(self.service.governor.shell_admission());
            let owner = request.owner.clone();
            let name = request.command.chars().take(80).collect::<String>();
            let command_hash = format!("{:x}", Sha256::digest(request.command.as_bytes()));
            let Some(run_id) = owner.run_id.clone() else {
                return self
                    .launch_chat(request, access_scope, store, name, command_hash)
                    .await;
            };
            let lookup_run_id = run_id.clone();
            let run = super::executor::TaskRuntimeOperation::new(store.clone())
                .run_store("load command-cell TaskRun", move |store| {
                    store.validate_run_project_binding(&lookup_run_id)?;
                    store.get_run(&lookup_run_id)
                })
                .await
                .map_err(|error| CommandCellError::Runtime {
                    message: error.to_string(),
                })?
                .ok_or_else(|| CommandCellError::Validation {
                    message: format!("run '{run_id}' does not exist in the scoped store"),
                })?;
            if run.workspace_id != self.execution_scope.workspace_id() {
                return Err(CommandCellError::Validation {
                    message: format!(
                        "run workspace '{}' does not match scoped workspace '{}'",
                        run.workspace_id,
                        self.execution_scope.workspace_id()
                    ),
                });
            }
            if owner.conversation_id.as_deref() != Some(run.conversation_id.as_str()) {
                // Ordinary children keep their own conversation/turn while
                // their cells remain effects of the original parent Run.
                // Require the actual admitted invocation before preparation.
                let child_execution =
                    owner
                        .execution_id
                        .clone()
                        .ok_or_else(|| CommandCellError::Validation {
                            message: "child cell has no admitted execution".to_string(),
                        })?;
                let expected_owner = owner.clone();
                let expected_run = run_id.clone();
                let admitted = super::executor::TaskRuntimeOperation::new(store.clone())
                    .run_store("validate child command-cell owner", move |store| {
                        let call =
                            super::agent_invocation_store::AgentInvocationStore::read_execution(
                                &store,
                                &child_execution,
                            )
                            .map_err(|error| {
                                super::store::StoreError::InvalidPlan(error.to_string())
                            })?;
                        let epoch = store.owner_process_epoch()?;
                        Ok(call.is_some_and(|call| {
                            let call = call.invocation;
                            call.parent_run_id == expected_run
                                && call.producer_epoch == epoch
                                && call.execution_id == child_execution
                                && Some(call.conversation_id.as_str())
                                    == expected_owner.conversation_id.as_deref()
                                && Some(call.turn_id.as_str()) == expected_owner.turn_id.as_deref()
                                && call.status
                                    == super::agent_invocation_store::AgentInvocationStatus::Running
                                && call.outcome.is_none()
                                && call.result.is_none()
                        }))
                    })
                    .await
                    .map_err(|error| CommandCellError::Validation {
                        message: error.to_string(),
                    })?;
                if !admitted {
                    return Err(CommandCellError::Validation {
                        message: "cell conversation/turn/execution does not match its admitted parent-Run child".to_string(),
                    });
                }
            }

            let operation = super::executor::TaskRuntimeOperation::new(store.clone());
            let operation_reservation = operation
                .reserve_settlement("observe command-cell terminal")
                .map_err(|error| CommandCellError::Runtime {
                    message: error.to_string(),
                })?;
            let (reservation, observation) = self.prepare(request, access_scope, &store).await?;
            let started = prepared_projection(reservation.receipt(), &owner, name, command_hash);
            let scope = RunCellScope {
                store_id: store.command_cell_owner_id(),
                run_id: run_id.clone(),
            };
            let start = started.clone();
            let start_commit = operation
                .run_store("record command-cell start", move |store| {
                    store.record_background_cell_started(
                        &run_id,
                        &start.cell_id,
                        &start.name,
                        &start.command_hash,
                        start.turn_id.as_deref(),
                        start.execution_id.as_deref(),
                        start.call_id.as_deref(),
                    )
                })
                .await;
            let result = match start_commit {
                Ok(super::store::ProjectionCommitReceipt::Durable { .. }) => {
                    self.service.track(&scope, &started.cell_id);
                    self.service.inner.start_prepared(reservation).await
                }
                Ok(super::store::ProjectionCommitReceipt::CommittedProjectionDegraded {
                    seq,
                    detail,
                }) => {
                    self.service.track(&scope, &started.cell_id);
                    let _ = self.service.inner.abort_prepared(
                        reservation,
                        format!("Started event {seq} projection degraded: {detail}"),
                    );
                    Err(CommandCellError::Runtime {
                        message: format!(
                            "cell start event {seq} committed but projection degraded: {detail}"
                        ),
                    })
                }
                Err(error) => {
                    let _ = self.service.inner.abort_prepared(
                        reservation,
                        format!("Started persistence failed: {error}"),
                    );
                    return Err(CommandCellError::Runtime {
                        message: format!("cell start event could not be persisted: {error}"),
                    });
                }
            };
            self.spawn_observer(
                observation,
                store,
                CellProjection::Run(scope),
                started,
                operation_reservation,
            );
            result
        })
    }
}

impl CommandCellRegistry for ScopedCommandCellRegistry {
    fn launch(&self, request: CommandCellRequest) -> BoxFuture<'_, CellLaunchResult> {
        let access_scope = self.access_scope();
        Box::pin(async move {
            if self.require_invocation_scope && access_scope.is_none() {
                return Err(CommandCellError::Validation {
                    message: "command-cell launch requires its original conversation".into(),
                });
            }
            let store = self
                .launch_store()
                .ok_or_else(|| CommandCellError::Validation {
                    message: "command-cell launch requires its original TaskRuntimeStore".into(),
                })?;
            let canonical = request
                .owner
                .execution_id
                .as_ref()
                .zip(request.owner.call_id.as_ref())
                .filter(|(execution, call)| !execution.is_empty() && !call.is_empty())
                .map(|_| {
                    serde_json::json!([
                        self.execution_scope.workspace_id(),
                        access_scope,
                        request.owner.conversation_id,
                        request.owner.run_id,
                        request.owner.message_id,
                        request.owner.turn_id,
                        request.owner.execution_id,
                        request.owner.call_id
                    ])
                    .to_string()
                });
            let fingerprint = format!(
                "{:x}",
                Sha256::digest(
                    serde_json::json!([
                        request.command,
                        request.working_dir,
                        request.timeout_secs,
                        request.require_sandbox,
                        request
                            .executor
                            .as_ref()
                            .map(|executor| format!("{:p}", Arc::as_ptr(executor)))
                    ])
                    .to_string()
                    .as_bytes()
                )
            );
            let mut result = {
                let mut observations =
                    self.service.launch_observations.lock().map_err(|error| {
                        CommandCellError::Runtime {
                            message: error.to_string(),
                        }
                    })?;
                if let Some(previous) = canonical.as_ref().and_then(|key| observations.get(key)) {
                    if previous.fingerprint != fingerprint {
                        return Err(CommandCellError::Validation { message: "canonical cell call identity was reused with different launch input".to_string() });
                    }
                    previous.result.clone()
                } else {
                    if self.service.shutdown.is_cancelled() {
                        return Err(CommandCellError::Shutdown);
                    }
                    #[cfg(test)]
                    self.service.wait_before_launch_registration_for_test()?;
                    let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
                        CommandCellError::Runtime {
                            message: error.to_string(),
                        }
                    })?;
                    let (send, receive) = tokio::sync::watch::channel(None);
                    if let Some(key) = canonical {
                        observations.insert(
                            key,
                            CommandCellLaunchObservation {
                                fingerprint,
                                result: receive.clone(),
                            },
                        );
                    }
                    let registry = self.clone();
                    // 调用方 Future 被撤回也不能丢弃 prepared/Started/observer 的交接。
                    // admission token 决定交接前是否可执行；交接后保留原回执供重取。
                    drop(self.service.observers.spawn_on(
                        async move {
                            let settled = registry.launch_once(request, access_scope, store).await;
                            let _ = send.send(Some(settled));
                        },
                        &runtime,
                    ));
                    receive
                }
            };
            loop {
                let observed = result.borrow().clone();
                if let Some(settled) = observed {
                    return settled;
                }
                result
                    .changed()
                    .await
                    .map_err(|_| CommandCellError::Runtime {
                        message: "original cell launch owner closed without a receipt".to_string(),
                    })?;
            }
        })
    }

    fn wait(
        &self,
        cell_id: &str,
        cursor: u64,
        yield_ms: u64,
    ) -> BoxFuture<'_, Result<CommandCellDelta, CommandCellError>> {
        if !self.can_access(cell_id) {
            let cell_id = cell_id.to_owned();
            return Box::pin(async move { Err(CommandCellError::NotFound { cell_id }) });
        }
        self.service.inner.wait(cell_id, cursor, yield_ms)
    }

    fn observe(&self, cell_id: &str) -> Result<CommandCellObservationLease, CommandCellError> {
        if !self.can_access(cell_id) {
            return Err(CommandCellError::NotFound {
                cell_id: cell_id.to_owned(),
            });
        }
        self.service.inner.observe(cell_id)
    }

    fn stop(&self, cell_id: &str) -> bool {
        self.access_scope()
            .is_some_and(|scope| self.service.inner.cancel_in_scope(cell_id, &scope).is_ok())
    }

    fn list(&self) -> BoxFuture<'_, Vec<CommandCellSnapshot>> {
        Box::pin(async move {
            let mut cells = self.service.inner.list().await;
            cells.retain(|cell| self.can_access(&cell.cell_id));
            cells
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), CommandCellError>> {
        Box::pin(async { Ok(()) })
    }
}

fn prepared_projection(
    receipt: &CommandCellLaunchReceipt,
    owner: &echo_agent::tools::cell::CommandCellOwner,
    name: String,
    command_hash: String,
) -> BackgroundCellState {
    BackgroundCellState {
        cell_id: receipt.cell_id.clone(),
        name,
        command_hash,
        turn_id: owner.turn_id.clone(),
        execution_id: owner.execution_id.clone(),
        call_id: owner.call_id.clone(),
        phase: BackgroundCellPhase::Prepared,
        terminal_cause: None,
        terminal_message: None,
        exit_code: None,
        artifact_status: BackgroundCellArtifactStatus::NotRequested,
        artifact_message: None,
        total_output_bytes: 0,
        output_truncated: false,
        output_excerpt: None,
        artifact_path: None,
        artifact_sha256: None,
        started_at: receipt.accepted_at,
        finished_at: None,
    }
}

fn project_terminal_observation(
    cell: BackgroundCellState,
    observation: CommandCellTerminalObservation,
) -> BackgroundCellState {
    project_snapshot(cell, observation.snapshot, observation.output_excerpt)
}

fn project_snapshot(
    mut cell: BackgroundCellState,
    snapshot: CommandCellSnapshot,
    output_excerpt: String,
) -> BackgroundCellState {
    cell.phase = if snapshot.effect_unknown() {
        BackgroundCellPhase::Unknown
    } else {
        project_phase(snapshot.phase)
    };
    cell.terminal_cause = snapshot.terminal_cause.map(project_terminal_cause);
    cell.terminal_message = snapshot.terminal_message;
    cell.exit_code = snapshot.exit_code;
    cell.artifact_status = project_artifact_status(&snapshot.artifact_status);
    cell.artifact_message = snapshot.artifact_message;
    cell.total_output_bytes = snapshot.total_output_bytes;
    cell.output_truncated = snapshot.output_truncated;
    cell.output_excerpt = (!output_excerpt.is_empty()).then_some(output_excerpt);
    cell.artifact_path = snapshot
        .output_artifact
        .as_ref()
        .map(|artifact| artifact.path.display().to_string());
    cell.artifact_sha256 = snapshot.output_artifact.map(|artifact| artifact.sha256);
    cell.finished_at = Some(chrono::Utc::now());
    cell
}

/// 仅在持有原业务根的恢复权时调用。已有物理终态时补原投影，仍在运行时拒绝代为收尾。
pub(crate) fn recover_cell_projection(
    database: &echo_agent::sqlite::SqliteDatabase,
    mut cell: BackgroundCellState,
) -> echo_agent::error::Result<Option<BackgroundCellState>> {
    use echo_agent::execution::{CommandCellRecovery, TerminalStatus};
    let kernel = echo_agent::sqlite::SqliteExecutionStore::new(database.clone());
    let receipt = kernel.reconcile_cell(&cell.cell_id, cell.execution_id.as_deref())?;
    match receipt {
        Some(CommandCellRecovery::Active) => return Ok(None),
        Some(CommandCellRecovery::Finished(record)) => {
            return Ok(Some(project_snapshot(
                cell,
                record.snapshot,
                record.output_excerpt,
            )));
        }
        Some(CommandCellRecovery::OwnerLost(TerminalStatus::Unknown)) => {
            cell.phase = BackgroundCellPhase::Unknown;
            cell.terminal_message =
                Some("command owner lost before physical completion was observed".into());
        }
        Some(CommandCellRecovery::OwnerLost(TerminalStatus::Cancelled)) => {
            cell.phase = BackgroundCellPhase::Cancelled;
            cell.terminal_message = Some("command owner lost before process start".into());
        }
        Some(CommandCellRecovery::OwnerLost(TerminalStatus::Settled)) => {
            return Err(echo_agent::error::ReactError::Other(
                "missing settled command receipt".into(),
            ));
        }
        None => {
            // 仅登记在产品层的手动活动没有框架进程，沿用中断记录，不能推断命令退出码。
            cell.phase = BackgroundCellPhase::Failed;
            cell.terminal_message = Some("command cell was interrupted by process restart".into());
        }
    }
    cell.terminal_cause = Some(BackgroundCellTerminalCause::Interrupted);
    cell.exit_code = None;
    if cell.artifact_status == BackgroundCellArtifactStatus::Writing {
        cell.artifact_status = BackgroundCellArtifactStatus::Failed;
        cell.artifact_message =
            Some("artifact finalization was interrupted by process restart".into());
    }
    cell.finished_at = Some(chrono::Utc::now());
    Ok(Some(cell))
}

fn render_command_cell_watch_handoff(result: &CommandCellWatchResult) -> String {
    let encoded = serde_json::to_string(result).unwrap_or_else(|error| {
        format!(
            "{{\"execution_id\":\"{}\",\"serialization_error\":\"{}\"}}",
            result.receipt.execution_id,
            error.to_string().chars().take(200).collect::<String>()
        )
    });
    format!(
        "[command_cell_watch]\n{encoded}\n[/command_cell_watch]\nUse the runtime cell fields as terminal truth."
    )
}

async fn persist_chat_terminal_with_retry(
    service: &CommandCellRuntimeService,
    scope: &ChatCellScope,
    cell: &BackgroundCellState,
) -> bool {
    let mut delay = Duration::from_millis(50);
    let mut attempt = 0_u64;
    loop {
        attempt = attempt.saturating_add(1);
        match service.append_chat_cell_fact(scope, cell, true).await {
            Ok(()) => {
                service.clear_projection_degraded(&cell.cell_id);
                return true;
            }
            Err(error) => {
                service.mark_projection_degraded(&cell.cell_id, error.clone());
                tracing::warn!(
                    workspace_id = scope.workspace_id,
                    conversation_id = scope.conversation_id,
                    root_turn_id = scope.root_turn_id,
                    cell_id = cell.cell_id,
                    attempt,
                    %error,
                    "retrying ordinary-chat command-cell terminal persistence"
                );
                if attempt >= MAX_PROJECTION_REPAIR_ATTEMPTS {
                    return false;
                }
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2).min(Duration::from_secs(1));
            }
        }
    }
}

async fn persist_terminal_with_retry(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    cell: &BackgroundCellState,
    service: &CommandCellRuntimeService,
) -> bool {
    let blocking = super::executor::TaskRuntimeOperation::new(store.clone());
    let mut delay = Duration::from_millis(50);
    let mut attempt = 0_u64;
    loop {
        attempt = attempt.saturating_add(1);
        let operation_run_id = run_id.to_owned();
        let terminal = cell.clone();
        match blocking
            .run_store("record command-cell terminal", move |store| {
                store.record_background_cell_finished(
                    &operation_run_id,
                    &terminal.cell_id,
                    &terminal.name,
                    terminal.phase,
                    terminal.terminal_cause,
                    terminal.terminal_message.as_deref(),
                    terminal.exit_code,
                    terminal.artifact_status,
                    terminal.artifact_message.as_deref(),
                    terminal.total_output_bytes,
                    terminal.output_truncated,
                    terminal.output_excerpt.as_deref(),
                    terminal.artifact_path.as_deref(),
                    terminal.artifact_sha256.as_deref(),
                    terminal.call_id.as_deref(),
                )?;
                super::continuation::wake_deferred_when_runtime_quiet(&store, &operation_run_id);
                Ok(())
            })
            .await
        {
            Ok(()) => {
                service.clear_projection_degraded(&cell.cell_id);
                return true;
            }
            Err(error) => {
                service.mark_projection_degraded(&cell.cell_id, error.to_string());
                tracing::warn!(run_id, cell_id=cell.cell_id, attempt, %error,
                    "retrying terminal command-cell event persistence");
                if attempt >= MAX_PROJECTION_REPAIR_ATTEMPTS {
                    return false;
                }
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2).min(Duration::from_secs(1));
            }
        }
    }
}

fn project_phase(phase: echo_agent::tools::cell::CommandCellPhase) -> BackgroundCellPhase {
    use echo_agent::tools::cell::CommandCellPhase;
    match phase {
        CommandCellPhase::Prepared => BackgroundCellPhase::Prepared,
        CommandCellPhase::Queued => BackgroundCellPhase::Queued,
        CommandCellPhase::Running => BackgroundCellPhase::Running,
        CommandCellPhase::Succeeded => BackgroundCellPhase::Succeeded,
        CommandCellPhase::Failed => BackgroundCellPhase::Failed,
        CommandCellPhase::Cancelled => BackgroundCellPhase::Cancelled,
        CommandCellPhase::LaunchFailed => BackgroundCellPhase::LaunchFailed,
    }
}

fn project_terminal_cause(
    cause: echo_agent::tools::cell::CommandCellTerminalCause,
) -> BackgroundCellTerminalCause {
    use echo_agent::tools::cell::CommandCellTerminalCause;
    match cause {
        CommandCellTerminalCause::Exited => BackgroundCellTerminalCause::Exited,
        CommandCellTerminalCause::TimedOut => BackgroundCellTerminalCause::TimedOut,
        CommandCellTerminalCause::Cancelled => BackgroundCellTerminalCause::Cancelled,
        CommandCellTerminalCause::LaunchFailed => BackgroundCellTerminalCause::LaunchFailed,
        CommandCellTerminalCause::WaitFailed => BackgroundCellTerminalCause::WaitFailed,
        CommandCellTerminalCause::OutputDrainFailed => {
            BackgroundCellTerminalCause::OutputDrainFailed
        }
    }
}

fn project_artifact_status(
    status: &echo_agent::tools::cell::CommandCellArtifactStatus,
) -> BackgroundCellArtifactStatus {
    use echo_agent::tools::cell::CommandCellArtifactStatus;
    match status {
        CommandCellArtifactStatus::NotRequested => BackgroundCellArtifactStatus::NotRequested,
        CommandCellArtifactStatus::Writing => BackgroundCellArtifactStatus::Writing,
        CommandCellArtifactStatus::BelowThreshold => BackgroundCellArtifactStatus::BelowThreshold,
        CommandCellArtifactStatus::Available => BackgroundCellArtifactStatus::Available,
        CommandCellArtifactStatus::Failed => BackgroundCellArtifactStatus::Failed,
    }
}

fn find_chat_cell_fact<'a>(
    events: &'a [crate::chat_event_log::ChatEventEnvelope],
    cell_id: &str,
    settled: bool,
) -> Option<&'a BackgroundCellState> {
    events.iter().find_map(|event| match &event.payload {
        crate::chat_driver::ChatDriverEvent::CommandCellStarted { cell }
            if !settled && cell.cell_id == cell_id =>
        {
            Some(cell.as_ref())
        }
        crate::chat_driver::ChatDriverEvent::CommandCellSettled { cell }
            if settled && cell.cell_id == cell_id =>
        {
            Some(cell.as_ref())
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests;
