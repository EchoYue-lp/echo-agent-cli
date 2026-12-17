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
    BackgroundCommandManager, BackgroundCommandManagerConfig, CommandCellTerminalObservation,
    CommandCellWatchCancellation, CommandCellWatchConfig, CommandCellWatcher,
};
use echo_agent::tools::cell::{
    CommandCellDelta, CommandCellError, CommandCellLaunchReceipt, CommandCellObservationLease,
    CommandCellRegistry, CommandCellRequest, CommandCellSnapshot,
};
use echo_agent::tools::{Tool, ToolContext, ToolParameters, ToolResult};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::store::TaskRuntimeStore;
use super::types::{
    BackgroundCellArtifactStatus, BackgroundCellPhase, BackgroundCellState,
    BackgroundCellTerminalCause,
};

const OBSERVER_YIELD_MS: u64 = 30_000;
const OUTPUT_EXCERPT_CHARS: usize = 1_000;
const MAX_ACTIVE_COMMAND_CELL_WATCHES: usize = 64;
const SETTLED_COMMAND_CELL_WATCH_RETENTION: usize = 256;
const MAX_PROJECTION_REPAIR_ATTEMPTS: u64 = 8;
const OBSERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
type FrameworkShutdownSettlement = Shared<BoxFuture<'static, Result<(), String>>>;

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
    cell_deadlines: Arc<RwLock<HashMap<String, chrono::DateTime<chrono::Utc>>>>,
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
    framework_shutdown: Arc<Mutex<Option<FrameworkShutdownSettlement>>>,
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
        let product_data_flow = product_data_io
            .begin_owned_flow("command-cell product-data projection")
            .map_err(|error| error.to_string())?;
        let service = Arc::new(Self {
            inner: Arc::new(BackgroundCommandManager::new_with_sandbox(
                BackgroundCommandManagerConfig::default(),
                executor,
            )?),
            projection_bindings: Arc::new(Mutex::new(Vec::new())),
            launch_observations: Arc::new(Mutex::new(HashMap::new())),
            run_cells: Arc::new(RwLock::new(HashMap::new())),
            chat_cells: Arc::new(RwLock::new(HashMap::new())),
            cell_deadlines: Arc::new(RwLock::new(HashMap::new())),
            stores_by_workspace: Arc::new(RwLock::new(HashMap::new())),
            projection_degraded: Arc::new(RwLock::new(HashMap::new())),
            governor: super::executor::process_execution_governor(),
            observers: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            chat_events,
            product_data_flow,
            command_cell_watches: Arc::new(Mutex::new(CommandCellWatchRuntimeState::default())),
            command_cell_delivery_agents: Arc::new(RwLock::new(HashMap::new())),
            foreground_turns: Arc::new(RwLock::new(None)),
            framework_shutdown: Arc::new(Mutex::new(None)),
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
        });
        service.spawn_started_command_cell_watch_recovery();
        Ok(service)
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
            cell_deadlines: self.cell_deadlines.clone(),
            stores_by_workspace: self.stores_by_workspace.clone(),
            projection_degraded: self.projection_degraded.clone(),
            command_cell_watches: self.command_cell_watches.clone(),
            command_cell_delivery_agents: self.command_cell_delivery_agents.clone(),
            foreground_turns: self.foreground_turns.clone(),
            framework_shutdown: self.framework_shutdown.clone(),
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

    fn track(&self, scope: &RunCellScope, cell_id: &str, deadline: chrono::DateTime<chrono::Utc>) {
        self.run_cells
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .entry(scope.clone())
            .or_default()
            .insert(cell_id.to_string());
        self.cell_deadlines
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .insert(cell_id.to_string(), deadline);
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
        self.cell_deadlines
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .remove(cell_id);
    }

    fn track_chat(
        &self,
        scope: &ChatCellScope,
        cell_id: &str,
        deadline: chrono::DateTime<chrono::Utc>,
    ) {
        self.chat_cells
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .entry(scope.clone())
            .or_default()
            .insert(cell_id.to_string());
        self.cell_deadlines
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .insert(cell_id.to_string(), deadline);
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
        self.cell_deadlines
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .remove(cell_id);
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
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&scope)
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
        let active_cells = {
            let run_cells = self
                .run_cells
                .read()
                .unwrap_or_else(|error| error.into_inner());
            let chat_cells = self
                .chat_cells
                .read()
                .unwrap_or_else(|error| error.into_inner());
            run_cells
                .values()
                .chain(chat_cells.values())
                .flat_map(|cells| cells.iter().cloned())
                .collect::<HashSet<_>>()
        };
        for cell_id in active_cells {
            let _ = self.inner.stop(&cell_id);
        }
        for cancel in active_command_cell_watches {
            cancel.cancel();
        }
        let mut owner = self
            .framework_shutdown
            .lock()
            .map_err(|_| "command-cell framework shutdown owner lock is poisoned".to_string())?;
        if owner.is_none() {
            let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
                format!("Tokio runtime is unavailable during command-cell shutdown: {error}")
            })?;
            let inner = self.inner.clone();
            let shutdown = async move {
                match std::panic::AssertUnwindSafe(inner.shutdown())
                    .catch_unwind()
                    .await
                {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(_) => Err("command-cell framework shutdown panicked".to_string()),
                }
            }
            .boxed()
            .shared();
            drop(runtime.spawn(shutdown.clone()));
            *owner = Some(shutdown);
        }
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        let mut failures = Vec::new();
        if let Err(error) = self.begin_shutdown() {
            failures.push(error);
        }
        let owned_shutdown = self
            .framework_shutdown
            .lock()
            .map_err(|_| "command-cell framework shutdown owner lock is poisoned".to_string())?
            .clone();
        let settlement = tokio::time::timeout(OBSERVER_SHUTDOWN_TIMEOUT, async {
            let shutdown_result = match owned_shutdown {
                Some(shutdown) => shutdown.await,
                None => Err("command-cell framework shutdown owner is unavailable".to_string()),
            };
            self.observers.wait().await;
            shutdown_result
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

    fn can_access(&self, cell_id: &str) -> bool {
        !self.require_invocation_scope
            || crate::chat_resources::current_cell_access_scope()
                .is_some_and(|scope| self.service.inner.belongs_to_scope(cell_id, &scope))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_observer(
        &self,
        observation: CommandCellObservationLease,
        store: Arc<TaskRuntimeStore>,
        scope: RunCellScope,
        cell_id: String,
        name: String,
        call_id: Option<String>,
        operation_reservation: super::executor::TaskRuntimeSettlementReservation,
    ) -> Result<(), CommandCellError> {
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|error| CommandCellError::Runtime {
                message: format!("Tokio runtime is unavailable: {error}"),
            })?;
        let service = self.service.clone();
        let registry = service.inner.clone();
        let observers = service.observers.clone();
        let operation_store = store.clone();
        let operation = super::executor::TaskRuntimeOperation::new(store);
        let debt_owner = operation.clone();
        let operation = operation.spawn_reserved_settlement(
            "observe command-cell terminal",
            operation_reservation,
            async move {
                let persisted = observe_terminal_cell(
                    registry,
                    operation_store,
                    scope.run_id.clone(),
                    cell_id.clone(),
                    name,
                    call_id,
                    service.clone(),
                )
                .await;
                service.forget(&scope, &cell_id);
                if persisted {
                    Ok(())
                } else {
                    let error = super::store::StoreError::InvalidPlan(format!(
                        "command-cell '{cell_id}' terminal persistence exhausted its repair budget"
                    ));
                    service.retain_projection_observation(&cell_id, observation);
                    debt_owner.record_lifecycle_debt("observe command-cell terminal", &error);
                    Err(error)
                }
            },
        );
        drop(observers.spawn_on(
            async move {
                match operation.await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::error!(%error, "command-cell observer ownership failed");
                    }
                    Err(error) => {
                        tracing::error!(%error, "command-cell observer receipt was lost");
                    }
                }
            },
            &runtime,
        ));
        Ok(())
    }

    fn spawn_chat_observer(
        &self,
        observation: CommandCellObservationLease,
        store: Arc<TaskRuntimeStore>,
        scope: ChatCellScope,
        started: BackgroundCellState,
        operation_reservation: super::executor::TaskRuntimeSettlementReservation,
    ) -> Result<(), CommandCellError> {
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|error| CommandCellError::Runtime {
                message: format!("Tokio runtime is unavailable: {error}"),
            })?;
        let service = self.service.clone();
        let registry = service.inner.clone();
        let observers = service.observers.clone();
        let operation = super::executor::TaskRuntimeOperation::new(store);
        let debt_owner = operation.clone();
        let operation = operation.spawn_reserved_settlement(
                "observe ordinary-chat command-cell terminal",
                operation_reservation,
                async move {
                        let cell_id = started.cell_id.clone();
                    let persisted = observe_chat_terminal_cell(
                        registry,
                        service.clone(),
                        scope.clone(),
                        started,
                    )
                    .await;
                    service.forget_chat(&scope, &cell_id);
                    if persisted {
                        Ok(())
                    } else {
                        let error = super::store::StoreError::InvalidPlan(format!(
                            "ordinary-chat command-cell '{cell_id}' terminal persistence exhausted its repair budget"
                        ));
                        service.retain_projection_observation(&cell_id, observation);
                        debt_owner.record_lifecycle_debt(
                            "observe ordinary-chat command-cell terminal",
                            &error,
                        );
                        Err(error)
                    }
                },
            );
        drop(observers.spawn_on(
            async move {
                match operation.await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::error!(%error, "ordinary-chat command-cell observer failed");
                    }
                    Err(error) => {
                        tracing::error!(%error, "ordinary-chat command-cell receipt was lost");
                    }
                }
            },
            &runtime,
        ));
        Ok(())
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
        let reservation = self
            .service
            .inner
            .prepare_launch_in_scope(request, access_scope)
            .await?;
        let receipt = reservation.receipt().clone();
        let cell_id = receipt.cell_id.clone();
        let observation = self.service.inner.observe(&cell_id)?;
        let scope = ChatCellScope {
            workspace_id: self.execution_scope.workspace_id().to_string(),
            conversation_id,
            root_turn_id,
        };
        let started = BackgroundCellState {
            cell_id: cell_id.clone(),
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
        };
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
        self.service.track_chat(&scope, &cell_id, receipt.deadline);

        // The process-wide shell ceiling is enforced by the framework cell
        // runner through `resource_admission`, after the cell was accepted and
        // queued. Waiting for the slot here would let an unrelated long-running
        // command consume this call's tool budget and downgrade an accepted
        // cell into a lost receipt.
        let start_result = self.service.inner.start_prepared(reservation).await;
        if let Err(error) = start_result {
            self.spawn_chat_observer(observation, store, scope, started, operation_reservation)?;
            return Err(error);
        }
        self.spawn_chat_observer(observation, store, scope, started, operation_reservation)?;
        Ok(receipt)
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
            let reservation = self
                .service
                .inner
                .prepare_launch_in_scope(request, access_scope)
                .await?;
            let receipt = reservation.receipt().clone();
            let cell_id = receipt.cell_id.clone();
            let observation = self.service.inner.observe(&cell_id)?;
            let scope = RunCellScope {
                store_id: store.command_cell_owner_id(),
                run_id: run_id.clone(),
            };
            let start_run_id = run_id.clone();
            let start_cell_id = cell_id.clone();
            let start_name = name.clone();
            let start_command_hash = command_hash.clone();
            let start_turn_id = owner.turn_id.clone();
            let start_execution_id = owner.execution_id.clone();
            let start_call_id = owner.call_id.clone();
            let start_commit = super::executor::TaskRuntimeOperation::new(store.clone())
                .run_store("record command-cell start", move |store| {
                    store.record_background_cell_started(
                        &start_run_id,
                        &start_cell_id,
                        &start_name,
                        &start_command_hash,
                        start_turn_id.as_deref(),
                        start_execution_id.as_deref(),
                        start_call_id.as_deref(),
                    )
                })
                .await;
            match start_commit {
                Ok(super::store::ProjectionCommitReceipt::Durable { .. }) => {
                    self.service.track(&scope, &cell_id, receipt.deadline);
                }
                Ok(super::store::ProjectionCommitReceipt::CommittedProjectionDegraded {
                    seq,
                    detail,
                }) => {
                    self.service.track(&scope, &cell_id, receipt.deadline);
                    let _ = self.service.inner.abort_prepared(
                        reservation,
                        format!("Started event {seq} projection degraded: {detail}"),
                    );
                    self.spawn_observer(
                        observation,
                        store,
                        scope,
                        cell_id,
                        name,
                        owner.call_id,
                        operation_reservation,
                    )?;
                    return Err(CommandCellError::Runtime {
                        message: format!(
                            "cell start event {seq} committed but projection degraded: {detail}"
                        ),
                    });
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
            }

            // The process-wide shell ceiling is enforced by the framework cell
            // runner through `resource_admission`, after this cell was accepted
            // and queued; the receipt below therefore returns immediately. See
            // `launch_chat` for the same contract.
            let start_result = self.service.inner.start_prepared(reservation).await;
            if let Err(error) = start_result {
                self.spawn_observer(
                    observation,
                    store,
                    scope,
                    cell_id,
                    name,
                    owner.call_id,
                    operation_reservation,
                )?;
                return Err(error);
            }
            self.spawn_observer(
                observation,
                store,
                scope,
                cell_id,
                name,
                owner.call_id,
                operation_reservation,
            )?;

            Ok(receipt)
        })
    }
}

impl CommandCellRegistry for ScopedCommandCellRegistry {
    fn launch(&self, request: CommandCellRequest) -> BoxFuture<'_, CellLaunchResult> {
        let access_scope = crate::chat_resources::current_cell_access_scope();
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
        self.can_access(cell_id) && self.service.inner.stop(cell_id)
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

fn project_terminal_observation(
    mut cell: BackgroundCellState,
    observation: CommandCellTerminalObservation,
) -> BackgroundCellState {
    let snapshot = observation.snapshot;
    cell.phase = project_phase(snapshot.phase);
    cell.terminal_cause = snapshot.terminal_cause.map(project_terminal_cause);
    cell.terminal_message = snapshot.terminal_message;
    cell.exit_code = snapshot.exit_code;
    cell.artifact_status = project_artifact_status(&snapshot.artifact_status);
    cell.artifact_message = snapshot.artifact_message;
    cell.total_output_bytes = snapshot.total_output_bytes;
    cell.output_truncated = snapshot.output_truncated;
    cell.output_excerpt =
        (!observation.output_excerpt.is_empty()).then_some(observation.output_excerpt);
    cell.artifact_path = snapshot
        .output_artifact
        .as_ref()
        .map(|artifact| artifact.path.display().to_string());
    cell.artifact_sha256 = snapshot.output_artifact.map(|artifact| artifact.sha256);
    cell.finished_at = Some(chrono::Utc::now());
    cell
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

async fn observe_terminal_cell(
    registry: Arc<BackgroundCommandManager>,
    store: Arc<TaskRuntimeStore>,
    run_id: String,
    cell_id: String,
    name: String,
    call_id: Option<String>,
    service: Arc<CommandCellRuntimeService>,
) -> bool {
    let mut cursor = 0_u64;
    let mut excerpt = String::new();
    loop {
        let delta = match registry.wait(&cell_id, cursor, OBSERVER_YIELD_MS).await {
            Ok(delta) => delta,
            Err(error) => {
                let error_message = error.to_string();
                let persisted = persist_terminal_with_retry(
                    &store,
                    &run_id,
                    &cell_id,
                    &name,
                    BackgroundCellPhase::Failed,
                    Some(BackgroundCellTerminalCause::ObserverFailed),
                    Some(&error_message),
                    None,
                    BackgroundCellArtifactStatus::NotRequested,
                    None,
                    0,
                    false,
                    None,
                    None,
                    None,
                    call_id.as_deref(),
                    &service,
                )
                .await;
                return persisted;
            }
        };
        push_tail(&mut excerpt, &delta.new_output, OUTPUT_EXCERPT_CHARS);
        cursor = delta.next_cursor;
        if !delta.snapshot.phase.is_terminal() || cursor < delta.snapshot.total_output_bytes {
            continue;
        }
        let artifact_path = delta
            .snapshot
            .output_artifact
            .as_ref()
            .map(|artifact| artifact.path.display().to_string());
        let artifact_sha256 = delta
            .snapshot
            .output_artifact
            .as_ref()
            .map(|artifact| artifact.sha256.clone());
        let persisted = persist_terminal_with_retry(
            &store,
            &run_id,
            &cell_id,
            &name,
            project_phase(delta.snapshot.phase),
            delta.snapshot.terminal_cause.map(project_terminal_cause),
            delta.snapshot.terminal_message.as_deref(),
            delta.snapshot.exit_code,
            project_artifact_status(&delta.snapshot.artifact_status),
            delta.snapshot.artifact_message.as_deref(),
            delta.snapshot.total_output_bytes,
            delta.snapshot.output_truncated,
            (!excerpt.is_empty()).then_some(excerpt.as_str()),
            artifact_path.as_deref(),
            artifact_sha256.as_deref(),
            call_id.as_deref(),
            &service,
        )
        .await;
        return persisted;
    }
}

async fn observe_chat_terminal_cell(
    registry: Arc<BackgroundCommandManager>,
    service: Arc<CommandCellRuntimeService>,
    scope: ChatCellScope,
    mut cell: BackgroundCellState,
) -> bool {
    let mut cursor = 0_u64;
    let mut excerpt = String::new();
    loop {
        let delta = match registry
            .wait(&cell.cell_id, cursor, OBSERVER_YIELD_MS)
            .await
        {
            Ok(delta) => delta,
            Err(error) => {
                cell.phase = BackgroundCellPhase::Failed;
                cell.terminal_cause = Some(BackgroundCellTerminalCause::ObserverFailed);
                cell.terminal_message = Some(error.to_string());
                cell.finished_at = Some(chrono::Utc::now());
                return persist_chat_terminal_with_retry(&service, &scope, &cell).await;
            }
        };
        push_tail(&mut excerpt, &delta.new_output, OUTPUT_EXCERPT_CHARS);
        cursor = delta.next_cursor;
        if !delta.snapshot.phase.is_terminal() || cursor < delta.snapshot.total_output_bytes {
            continue;
        }
        cell.phase = project_phase(delta.snapshot.phase);
        cell.terminal_cause = delta.snapshot.terminal_cause.map(project_terminal_cause);
        cell.terminal_message = delta.snapshot.terminal_message;
        cell.exit_code = delta.snapshot.exit_code;
        cell.artifact_status = project_artifact_status(&delta.snapshot.artifact_status);
        cell.artifact_message = delta.snapshot.artifact_message;
        cell.total_output_bytes = delta.snapshot.total_output_bytes;
        cell.output_truncated = delta.snapshot.output_truncated;
        cell.output_excerpt = (!excerpt.is_empty()).then_some(excerpt);
        cell.artifact_path = delta
            .snapshot
            .output_artifact
            .as_ref()
            .map(|artifact| artifact.path.display().to_string());
        cell.artifact_sha256 = delta
            .snapshot
            .output_artifact
            .map(|artifact| artifact.sha256);
        cell.finished_at = Some(chrono::Utc::now());
        return persist_chat_terminal_with_retry(&service, &scope, &cell).await;
    }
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

#[allow(clippy::too_many_arguments)]
async fn persist_terminal_with_retry(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    cell_id: &str,
    name: &str,
    phase: BackgroundCellPhase,
    terminal_cause: Option<BackgroundCellTerminalCause>,
    terminal_message: Option<&str>,
    exit_code: Option<i32>,
    artifact_status: BackgroundCellArtifactStatus,
    artifact_message: Option<&str>,
    total_output_bytes: u64,
    output_truncated: bool,
    output_excerpt: Option<&str>,
    artifact_path: Option<&str>,
    artifact_sha256: Option<&str>,
    call_id: Option<&str>,
    service: &CommandCellRuntimeService,
) -> bool {
    let run_id = run_id.to_string();
    let cell_id = cell_id.to_string();
    let name = name.to_string();
    let terminal_message = terminal_message.map(str::to_string);
    let artifact_message = artifact_message.map(str::to_string);
    let output_excerpt = output_excerpt.map(str::to_string);
    let artifact_path = artifact_path.map(str::to_string);
    let artifact_sha256 = artifact_sha256.map(str::to_string);
    let call_id = call_id.map(str::to_string);
    let blocking = super::executor::TaskRuntimeOperation::new(store.clone());
    let mut delay = Duration::from_millis(50);
    let mut attempt = 0_u64;
    loop {
        attempt = attempt.saturating_add(1);
        let operation_run_id = run_id.clone();
        let operation_cell_id = cell_id.clone();
        let operation_name = name.clone();
        let operation_terminal_message = terminal_message.clone();
        let operation_artifact_message = artifact_message.clone();
        let operation_output_excerpt = output_excerpt.clone();
        let operation_artifact_path = artifact_path.clone();
        let operation_artifact_sha256 = artifact_sha256.clone();
        let operation_call_id = call_id.clone();
        match blocking
            .run_store("record command-cell terminal", move |store| {
                store.record_background_cell_finished(
                    &operation_run_id,
                    &operation_cell_id,
                    &operation_name,
                    phase,
                    terminal_cause,
                    operation_terminal_message.as_deref(),
                    exit_code,
                    artifact_status,
                    operation_artifact_message.as_deref(),
                    total_output_bytes,
                    output_truncated,
                    operation_output_excerpt.as_deref(),
                    operation_artifact_path.as_deref(),
                    operation_artifact_sha256.as_deref(),
                    operation_call_id.as_deref(),
                )?;
                super::continuation::wake_deferred_when_runtime_quiet(&store, &operation_run_id);
                Ok(())
            })
            .await
        {
            Ok(()) => {
                service.clear_projection_degraded(&cell_id);
                return true;
            }
            Err(error) => {
                service.mark_projection_degraded(&cell_id, error.to_string());
                tracing::warn!(
                    run_id,
                    cell_id,
                    attempt,
                    %error,
                    "retrying terminal command-cell event persistence"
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

fn push_tail(target: &mut String, chunk: &str, max_chars: usize) {
    target.push_str(chunk);
    if target.chars().count() <= max_chars {
        return;
    }
    let mut tail = target.chars().rev().take(max_chars).collect::<Vec<_>>();
    tail.reverse();
    *target = tail.into_iter().collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::tools::cell::CommandCellOwner;

    use crate::tasks::task_runtime::compact_context::build_runtime_recovery_capsule;
    use crate::tasks::task_runtime::types::{
        AttendedMode, DomainProfile, RuntimeEventKind, TaskRunStatus,
    };

    /// 仅在原断言失败后采样；不取得 observation lease、不等待新的生命周期边界。
    fn fixture_cell_failure_metadata(
        service: &CommandCellRuntimeService,
        store: &TaskRuntimeStore,
        run_id: Option<&str>,
    ) -> String {
        let snapshots = futures::FutureExt::now_or_never(service.inner.list()).map(|cells| {
            cells
                .into_iter()
                .map(|cell| {
                    serde_json::json!({
                        "phase": cell.phase,
                        "exit_code": cell.exit_code,
                        "terminal": cell.phase.is_terminal(),
                    })
                })
                .collect::<Vec<_>>()
        });
        let persisted = run_id.map(|run_id| {
            store
                .list_background_cells(run_id)
                .map(|cells| {
                    serde_json::json!({
                        "total": cells.len(),
                        "active": cells.iter().filter(|cell| cell.is_active()).count(),
                    })
                })
                .map_err(|error| error.to_string())
        });
        serde_json::json!({
            "service_shell_available": service.governor.shell_semaphore().available_permits(),
            "uses_process_governor": Arc::ptr_eq(&service.governor, &super::super::executor::process_execution_governor()),
            "own_cells": snapshots,
            "run_owner_count": service.run_cells.try_read().ok().map(|cells| cells.values().map(HashSet::len).sum::<usize>()),
            "chat_owner_count": service.chat_cells.try_read().ok().map(|cells| cells.values().map(HashSet::len).sum::<usize>()),
            "projection_debt_count": service.projection_degraded.try_read().ok().map(|debts| debts.len()),
            "persisted": persisted,
        }).to_string()
    }

    fn test_service(root: &std::path::Path) -> Result<Arc<CommandCellRuntimeService>, String> {
        test_service_with_retention(root, crate::chat_event_log::ChatEventRetention::default())
    }

    fn test_service_with_retention(
        root: &std::path::Path,
        retention: crate::chat_event_log::ChatEventRetention,
    ) -> Result<Arc<CommandCellRuntimeService>, String> {
        test_service_with_config(root, retention, BackgroundCommandManagerConfig::default())
    }

    fn test_service_with_command_history(
        root: &std::path::Path,
        max_terminal_history: usize,
    ) -> Result<Arc<CommandCellRuntimeService>, String> {
        test_service_with_config(
            root,
            crate::chat_event_log::ChatEventRetention::default(),
            BackgroundCommandManagerConfig {
                max_terminal_history,
                ..BackgroundCommandManagerConfig::default()
            },
        )
    }

    fn test_service_with_config(
        root: &std::path::Path,
        retention: crate::chat_event_log::ChatEventRetention,
        manager_config: BackgroundCommandManagerConfig,
    ) -> Result<Arc<CommandCellRuntimeService>, String> {
        let chat_events =
            crate::chat_event_log::ChatEventLog::open(root.join("chat-events"), retention)
                .map_err(|error| error.to_string())?;
        let product_data_flow = crate::product_data_io::ProductDataIoService::new()
            .begin_owned_flow("command-cell test projection")
            .map_err(|error| error.to_string())?;
        Ok(Arc::new(CommandCellRuntimeService {
            inner: Arc::new(BackgroundCommandManager::new_with_sandbox(
                manager_config,
                Arc::new(echo_agent::sandbox::LocalSandbox::new(
                    echo_agent::sandbox::LocalConfig {
                        enable_os_sandbox: false,
                        ..Default::default()
                    },
                )),
            )?),
            projection_bindings: Arc::new(Mutex::new(Vec::new())),
            launch_observations: Arc::new(Mutex::new(HashMap::new())),
            run_cells: Arc::new(RwLock::new(HashMap::new())),
            chat_cells: Arc::new(RwLock::new(HashMap::new())),
            cell_deadlines: Arc::new(RwLock::new(HashMap::new())),
            stores_by_workspace: Arc::new(RwLock::new(HashMap::new())),
            projection_degraded: Arc::new(RwLock::new(HashMap::new())),
            // 每个夹具代表独立产品实例，使用同一真实 governor 实现与默认容量。
            // 生产全局共享由下方真实构造器整合控制单独验证。
            governor: super::super::executor::ProcessExecutionGovernor::isolated_for_test(),
            observers: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            chat_events: Arc::new(chat_events),
            product_data_flow,
            command_cell_watches: Arc::new(Mutex::new(CommandCellWatchRuntimeState::default())),
            command_cell_delivery_agents: Arc::new(RwLock::new(HashMap::new())),
            foreground_turns: Arc::new(RwLock::new(None)),
            framework_shutdown: Arc::new(Mutex::new(None)),
            command_cell_watch_recovery: Arc::new(tokio::sync::Mutex::new(
                CommandCellWatchRecoveryState::default(),
            )),
            command_cell_watch_recovery_barrier: Mutex::new(None),
            command_cell_watch_recovery_failures: std::sync::atomic::AtomicUsize::new(0),
            command_cell_watch_started_barrier: Arc::new(Mutex::new(None)),
            command_cell_watch_snapshot_barrier: Arc::new(Mutex::new(None)),
            command_cell_watch_lease_barrier: Arc::new(Mutex::new(None)),
            launch_registration_barrier: Arc::new(Mutex::new(None)),
            shutdown_registration_probe: Arc::new(Mutex::new(None)),
        }))
    }

    fn terminal_cell(cell_id: &str) -> BackgroundCellState {
        BackgroundCellState {
            cell_id: cell_id.to_string(),
            name: "test cell".to_string(),
            command_hash: "sha256:test".to_string(),
            turn_id: Some("turn".to_string()),
            execution_id: Some("cell-execution".to_string()),
            call_id: Some("call".to_string()),
            phase: BackgroundCellPhase::Succeeded,
            terminal_cause: Some(BackgroundCellTerminalCause::Exited),
            terminal_message: None,
            exit_code: Some(0),
            artifact_status: BackgroundCellArtifactStatus::BelowThreshold,
            artifact_message: None,
            total_output_bytes: 2,
            output_truncated: false,
            output_excerpt: Some("ok".to_string()),
            artifact_path: None,
            artifact_sha256: None,
            started_at: chrono::Utc::now(),
            finished_at: Some(chrono::Utc::now()),
        }
    }

    #[test]
    fn command_cells_and_task_runtime_share_the_process_execution_governor() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        // 直接进入生产构造器，不注入被断言的 governor，避免验证夹具自身。
        let service = CommandCellRuntimeService::new(
            Arc::new(echo_agent::sandbox::LocalSandbox::new(
                echo_agent::sandbox::LocalConfig {
                    enable_os_sandbox: false,
                    ..Default::default()
                },
            )),
            Arc::new(
                crate::chat_event_log::ChatEventLog::open(
                    temp.path().join("chat-events"),
                    crate::chat_event_log::ChatEventRetention::default(),
                )
                .map_err(|error| error.to_string())?,
            ),
            crate::product_data_io::ProductDataIoService::new(),
        )?;
        let process_governor = super::super::executor::process_execution_governor();
        assert!(Arc::ptr_eq(&service.governor, &process_governor));
        assert!(Arc::ptr_eq(
            &service.governor.shell_semaphore(),
            &process_governor.shell_semaphore()
        ));
        Ok(())
    }

    fn command_cell_watch(execution_id: &str, cell_id: &str) -> CommandCellWatchResult {
        CommandCellWatchResult {
            receipt: CommandCellWatchReceipt {
                execution_id: execution_id.to_string(),
                watch_generation: 1,
                cell_id: cell_id.to_string(),
                workspace_id: "global".to_string(),
                conversation_id: "conversation".to_string(),
                run_id: None,
                root_turn_id: "root-message".to_string(),
                state: CommandCellWatchState::Settled,
                started_at: chrono::Utc::now(),
                settled_at: Some(chrono::Utc::now()),
            },
            cell: terminal_cell(cell_id),
        }
    }

    async fn wait_for_chat_cell_terminal(
        service: &CommandCellRuntimeService,
        conversation_id: &str,
        root_turn_id: &str,
        cell_id: &str,
    ) -> Result<BackgroundCellState, String> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let replay = service
                    .chat_events
                    .replay("global", Some(conversation_id), root_turn_id, 0)
                    .map_err(|error| error.to_string())?;
                if let Some(cell) = find_chat_cell_fact(&replay.events, cell_id, true) {
                    return Ok::<BackgroundCellState, String>(cell.clone());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| format!("cell {cell_id} did not reach durable terminal"))?
    }

    async fn wait_for_command_cell_watch_ready(
        service: &CommandCellRuntimeService,
        workspace_id: &str,
        conversation_id: &str,
        root_turn_id: &str,
        cell_id: &str,
    ) -> Result<CommandCellWatchResult, String> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let pending = service
                    .chat_events
                    .pending_command_cell_watches(workspace_id, conversation_id, root_turn_id)
                    .map_err(|error| error.to_string())?;
                if let Some(result) = pending
                    .into_iter()
                    .find(|result| result.cell.cell_id == cell_id)
                {
                    return Ok::<CommandCellWatchResult, String>(result);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| format!("cell {cell_id} did not publish CommandCellWatch Ready"))?
    }

    async fn wait_for_live_cell_owner_retired(
        service: &CommandCellRuntimeService,
        key: &CommandCellWatchKey,
    ) -> Result<(), String> {
        tokio::time::timeout(Duration::from_secs(10), async {
            while service.owns_active_cell(key) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| format!("live owner for cell {} was not retired", key.cell_id))
    }

    fn recovery_barrier() -> (
        CommandCellWatchRecoveryTestBarrier,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        (
            CommandCellWatchRecoveryTestBarrier {
                entered: entered_tx,
                release: release_rx,
            },
            entered_rx,
            release_tx,
        )
    }

    fn started_barrier() -> (
        CommandCellWatchStartedTestBarrier,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        (
            CommandCellWatchStartedTestBarrier {
                entered: entered_tx,
                release: release_rx,
            },
            entered_rx,
            release_tx,
        )
    }

    fn watch_snapshot_barrier() -> (
        CommandCellWatchSnapshotTestBarrier,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        (
            CommandCellWatchSnapshotTestBarrier {
                entered: entered_tx,
                release: release_rx,
            },
            entered_rx,
            release_tx,
        )
    }

    fn watch_lease_barrier() -> (
        CommandCellWatchLeaseTestBarrier,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        (
            CommandCellWatchLeaseTestBarrier {
                entered: entered_tx,
                release: release_rx,
            },
            entered_rx,
            release_tx,
        )
    }

    #[tokio::test]
    async fn shutdown_closes_watch_admission_after_lease_before_active_insert() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(scope.clone(), Some(store.clone()));
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "sleep 30".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        let (barrier, entered, release) = watch_lease_barrier();
        *service
            .command_cell_watch_lease_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(barrier);
        let watching_service = service.clone();
        let watching_scope = scope.clone();
        let watching_cell_id = cell_id.clone();
        let watching = tokio::spawn(async move {
            watching_service
                .watch_cell(
                    &watching_scope,
                    &ToolContext {
                        conversation_id: Some("conversation".to_string()),
                        message_id: Some("root-message".to_string()),
                        turn_id: Some("turn".to_string()),
                        ..ToolContext::default()
                    },
                    &watching_cell_id,
                    false,
                )
                .await
        });
        entered
            .await
            .map_err(|_| "watch did not reach its lease barrier".to_string())?;
        service.begin_shutdown()?;
        release
            .send(())
            .map_err(|_| "watch lease barrier receiver was dropped".to_string())?;
        let result = watching.await.map_err(|error| error.to_string())?;
        assert_eq!(result, Err(CommandCellError::Shutdown));
        service.shutdown().await?;
        Ok(())
    }

    async fn accepted_command_cell_watch_fixture(
        root: &std::path::Path,
    ) -> Result<
        (
            Arc<CommandCellRuntimeService>,
            CommandCellWatchReceipt,
            Arc<TaskRuntimeStore>,
        ),
        String,
    > {
        let service = test_service(root)?;
        service.ensure_command_cell_watch_recovery().await?;
        let scope = crate::workspace::WorkspaceExecutionScope::global(root);
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(root.join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(scope.clone(), Some(store.clone()));
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "sleep 30".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        let receipt = service
            .watch_cell(
                &scope,
                &ToolContext {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    turn_id: Some("turn".to_string()),
                    ..ToolContext::default()
                },
                &cell_id,
                false,
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok((service, receipt, store))
    }

    #[tokio::test]
    async fn boot_recovery_settles_only_the_preexisting_started_command_cell_watch()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let result = command_cell_watch("boot-orphan", "boot-cell");
        let acknowledgement = CommandCellWatchAcknowledgement {
            execution_id: result.receipt.execution_id.clone(),
            watch_generation: result.receipt.watch_generation,
            cell_id: result.receipt.cell_id.clone(),
            workspace_id: result.receipt.workspace_id.clone(),
            conversation_id: result.receipt.conversation_id.clone(),
            root_turn_id: result.receipt.root_turn_id.clone(),
            acknowledged_turn_id: "orphan-turn".to_string(),
            outcome: CommandCellWatchDeliveryOutcome::OutcomeUnknown,
        };
        service
            .chat_events
            .append(
                "global",
                Some("conversation"),
                "root-message",
                crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
                    result: Box::new(result),
                },
            )
            .map_err(|error| error.to_string())?;
        service
            .chat_events
            .append(
                "global",
                Some("conversation"),
                "root-message",
                crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted {
                    acknowledgement: acknowledgement.clone(),
                },
            )
            .map_err(|error| error.to_string())?;

        service.ensure_command_cell_watch_recovery().await?;
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        assert!(replay.events.iter().any(|event| matches!(
            &event.payload,
            crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement: ack }
                if ack == &acknowledgement
        )));
        Ok(())
    }

    #[tokio::test]
    async fn publish_waits_for_boot_recovery_readiness() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        service.ensure_command_cell_watch_recovery().await?;
        let (barrier, entered, release) = recovery_barrier();
        service
            .reset_command_cell_watch_recovery_for_test(Some(barrier))
            .await;
        let publisher = service.clone();
        let publishing = tokio::spawn(async move {
            publisher
                .publish_command_cell_watch(command_cell_watch("blocked-publish", "blocked-cell"))
                .await
        });
        entered
            .await
            .map_err(|_| "CommandCellWatch recovery did not reach its barrier".to_string())?;
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        assert!(replay.events.is_empty());
        release
            .send(())
            .map_err(|_| "CommandCellWatch recovery release was dropped".to_string())?;
        publishing.await.map_err(|error| error.to_string())??;
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        assert!(replay.events.iter().any(|event| matches!(
            event.payload,
            crate::chat_driver::ChatDriverEvent::CommandCellWatchReady { .. }
        )));
        Ok(())
    }

    #[tokio::test]
    async fn per_turn_projection_never_acknowledges_a_live_started_delivery() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        service.ensure_command_cell_watch_recovery().await?;
        let result = command_cell_watch("live-started", "live-cell");
        let mut acknowledgement = CommandCellWatchAcknowledgement {
            execution_id: result.receipt.execution_id.clone(),
            watch_generation: result.receipt.watch_generation,
            cell_id: result.receipt.cell_id.clone(),
            workspace_id: result.receipt.workspace_id.clone(),
            conversation_id: result.receipt.conversation_id.clone(),
            root_turn_id: result.receipt.root_turn_id.clone(),
            acknowledged_turn_id: "live-turn".to_string(),
            outcome: CommandCellWatchDeliveryOutcome::OutcomeUnknown,
        };
        for event in [
            crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
                result: Box::new(result),
            },
            crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted {
                acknowledgement: acknowledgement.clone(),
            },
        ] {
            service
                .chat_events
                .append("global", Some("conversation"), "root-message", event)
                .map_err(|error| error.to_string())?;
        }
        assert!(
            service
                .project_pending_command_cell_watches("global", "conversation", "another-turn")
                .await?
                .is_none()
        );
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        assert!(!replay.events.iter().any(|event| matches!(
            event.payload,
            crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { .. }
        )));

        acknowledgement.outcome = CommandCellWatchDeliveryOutcome::Drained;
        service
            .chat_events
            .append(
                "global",
                Some("conversation"),
                "root-message",
                crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged {
                    acknowledgement: acknowledgement.clone(),
                },
            )
            .map_err(|error| error.to_string())?;
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            replay
                .events
                .iter()
                .filter(|event| matches!(
                    &event.payload,
                    crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement: ack }
                        if ack == &acknowledgement
                ))
                .count(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_after_delivery_started_is_acknowledged_by_the_publish_owner()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        service.ensure_command_cell_watch_recovery().await?;
        let turns = crate::foreground_turn::ForegroundTurnControl::default();
        let lease = turns
            .begin(
                crate::foreground_turn::ForegroundTurnSurface::Gui,
                "conversation",
                "root-message",
            )
            .map_err(|error| error.to_string())?;
        service.bind_foreground_turns(turns);
        let agent = crate::agent_handle::AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("command_cell_watch-shutdown-test")
                .build()
                .map_err(|error| error.to_string())?,
        );
        service.bind_agent("global", "conversation", &agent);
        let (barrier, entered, release) = started_barrier();
        *service
            .command_cell_watch_started_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(barrier);
        let publisher = service.clone();
        let publishing = tokio::spawn(async move {
            publisher
                .publish_command_cell_watch(command_cell_watch("shutdown-started", "shutdown-cell"))
                .await
        });
        entered
            .await
            .map_err(|_| "publish owner did not persist DeliveryStarted".to_string())?;
        service.begin_shutdown()?;
        release
            .send(())
            .map_err(|_| "publish owner Started barrier was dropped".to_string())?;
        publishing.await.map_err(|error| error.to_string())??;
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        assert!(replay.events.iter().any(|event| matches!(
            &event.payload,
            crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement }
                if acknowledgement.execution_id == "shutdown-started"
                    && acknowledgement.outcome == CommandCellWatchDeliveryOutcome::OutcomeUnknown
        )));
        lease.settle(crate::chat_driver::TurnOutcome::Cancelled);
        service.shutdown().await
    }

    #[tokio::test]
    async fn accepted_command_cell_watch_drains_framework_terminal_and_persists_ready_during_shutdown()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let (service, receipt, _store) = accepted_command_cell_watch_fixture(temp.path()).await?;
        service.begin_shutdown()?;
        service.shutdown().await?;
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        assert!(replay.events.iter().any(|event| matches!(
            &event.payload,
            crate::chat_driver::ChatDriverEvent::CommandCellWatchReady { result }
                if result.receipt.execution_id == receipt.execution_id
                    && result.cell.phase.is_terminal()
                    && result.cell.terminal_cause.is_some()
        )));
        Ok(())
    }

    #[tokio::test]
    async fn accepted_command_cell_watch_publication_failure_becomes_shutdown_debt()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let (service, receipt, _store) = accepted_command_cell_watch_fixture(temp.path()).await?;
        service
            .reset_command_cell_watch_recovery_for_test(None)
            .await;
        service.begin_shutdown()?;
        let error =
            service.shutdown().await.err().ok_or_else(|| {
                "CommandCellWatch publication debt was silently accepted".to_string()
            })?;
        assert!(error.contains("command-cell projection debt"));
        assert!(
            service
                .projection_diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.cell_id == receipt.execution_id)
        );
        Ok(())
    }

    #[tokio::test]
    async fn recovery_failure_retries_and_shutdown_joins_the_owned_recovery() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        service.ensure_command_cell_watch_recovery().await?;
        service
            .reset_command_cell_watch_recovery_for_test(None)
            .await;
        service.fail_next_command_cell_watch_recovery_for_test();
        assert!(service.ensure_command_cell_watch_recovery().await.is_err());
        service.ensure_command_cell_watch_recovery().await?;

        let (barrier, entered, release) = recovery_barrier();
        service
            .reset_command_cell_watch_recovery_for_test(Some(barrier))
            .await;
        let recovering_service = service.clone();
        let recovering = tokio::spawn(async move {
            recovering_service
                .ensure_command_cell_watch_recovery()
                .await
        });
        entered
            .await
            .map_err(|_| "shutdown recovery did not reach its barrier".to_string())?;
        service.begin_shutdown()?;
        let shutdown_service = service.clone();
        let shutdown = tokio::spawn(async move { shutdown_service.shutdown().await });
        tokio::task::yield_now().await;
        assert!(!shutdown.is_finished());
        release
            .send(())
            .map_err(|_| "shutdown recovery release was dropped".to_string())?;
        recovering.await.map_err(|error| error.to_string())??;
        shutdown.await.map_err(|error| error.to_string())?
    }

    #[tokio::test]
    async fn command_cell_watch_ready_is_idempotent_and_acknowledgement_clears_pending()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let result = command_cell_watch("command_cell_watch-execution", "cell-ready");
        let event = || crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
            result: Box::new(result.clone()),
        };
        let first = service
            .chat_events
            .append("global", Some("conversation"), "root-message", event())
            .map_err(|error| error.to_string())?;
        let duplicate = service
            .chat_events
            .append("global", Some("conversation"), "root-message", event())
            .map_err(|error| error.to_string())?;
        assert_eq!(first.event_id, duplicate.event_id);
        let pending = service
            .chat_events
            .pending_command_cell_watches("global", "conversation", "root-message")
            .map_err(|error| error.to_string())?;
        assert_eq!(pending, vec![result.clone()]);
        assert_eq!(
            pending.first().map(|result| result.cell.phase),
            Some(BackgroundCellPhase::Succeeded)
        );

        let acknowledgement = CommandCellWatchAcknowledgement {
            execution_id: result.receipt.execution_id.clone(),
            watch_generation: result.receipt.watch_generation,
            cell_id: result.receipt.cell_id.clone(),
            workspace_id: result.receipt.workspace_id.clone(),
            conversation_id: result.receipt.conversation_id.clone(),
            root_turn_id: result.receipt.root_turn_id.clone(),
            acknowledged_turn_id: "next-turn".to_string(),
            outcome: CommandCellWatchDeliveryOutcome::Drained,
        };
        service
            .chat_events
            .append(
                "global",
                Some("conversation"),
                "root-message",
                crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted {
                    acknowledgement: acknowledgement.clone(),
                },
            )
            .map_err(|error| error.to_string())?;
        service
            .chat_events
            .append(
                "global",
                Some("conversation"),
                "root-message",
                crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged {
                    acknowledgement,
                },
            )
            .map_err(|error| error.to_string())?;
        let pending = service
            .chat_events
            .pending_command_cell_watches("global", "conversation", "root-message")
            .map_err(|error| error.to_string())?;
        assert!(pending.is_empty());
        Ok(())
    }

    #[test]
    fn dedicated_surface_projection_preserves_typed_runtime_truth() {
        let result = command_cell_watch("command_cell_watch-surface", "cell-surface");
        let ready = crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
            result: Box::new(result.clone()),
        };
        assert_eq!(
            project_command_cell_watch_surface_event(&ready),
            Some(CommandCellWatchSurfaceProjection::Ready {
                execution_id: "command_cell_watch-surface".to_string(),
                cell_id: "cell-surface".to_string(),
                phase: BackgroundCellPhase::Succeeded,
                terminal_cause: Some(BackgroundCellTerminalCause::Exited),
                exit_code: Some(0),
                artifact_status: BackgroundCellArtifactStatus::BelowThreshold,
            })
        );
        let acknowledgement = crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged {
            acknowledgement: CommandCellWatchAcknowledgement {
                execution_id: result.receipt.execution_id,
                watch_generation: 1,
                cell_id: result.cell.cell_id,
                workspace_id: "global".to_string(),
                conversation_id: "conversation".to_string(),
                root_turn_id: "root-message".to_string(),
                acknowledged_turn_id: "safe-turn".to_string(),
                outcome: CommandCellWatchDeliveryOutcome::Drained,
            },
        };
        assert_eq!(
            project_command_cell_watch_surface_event(&acknowledgement),
            Some(CommandCellWatchSurfaceProjection::Acknowledged {
                execution_id: "command_cell_watch-surface".to_string(),
                cell_id: "cell-surface".to_string(),
                acknowledged_turn_id: "safe-turn".to_string(),
                outcome: CommandCellWatchDeliveryOutcome::Drained,
            })
        );
    }

    #[test]
    fn unacknowledged_command_cell_watch_ready_pins_its_retained_segment() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service_with_retention(
            temp.path(),
            crate::chat_event_log::ChatEventRetention {
                segment_rollover_bytes: 1,
                max_segments: 2,
                max_replay_events: 128,
            },
        )?;
        let result = command_cell_watch("command_cell_watch-pinned", "cell-pinned");
        service
            .chat_events
            .append(
                "global",
                Some("conversation"),
                "root-message",
                crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
                    result: Box::new(result.clone()),
                },
            )
            .map_err(|error| error.to_string())?;
        for index in 0..12 {
            service
                .chat_events
                .append(
                    "global",
                    Some("conversation"),
                    "root-message",
                    crate::chat_driver::ChatDriverEvent::ExecutionPath {
                        observed_path: format!("chat-{index}"),
                    },
                )
                .map_err(|error| error.to_string())?;
        }
        let pending = service
            .chat_events
            .pending_command_cell_watches("global", "conversation", "root-message")
            .map_err(|error| error.to_string())?;
        assert_eq!(pending, vec![result]);
        Ok(())
    }

    #[tokio::test]
    async fn next_turn_projection_delivers_and_acknowledges_pending_results() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let result = command_cell_watch("command_cell_watch-next-turn", "cell-next-turn");
        service
            .chat_events
            .append(
                "global",
                Some("conversation"),
                "root-message",
                crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
                    result: Box::new(result.clone()),
                },
            )
            .map_err(|error| error.to_string())?;

        let projection = service
            .project_pending_command_cell_watches("global", "conversation", "next-turn")
            .await?
            .ok_or_else(|| "pending CommandCellWatch result was not projected".to_string())?;
        assert!(projection.contains("command_cell_watch-next-turn"));
        assert!(projection.contains("\"phase\":\"succeeded\""));
        let pending = service
            .chat_events
            .pending_command_cell_watches_for_conversation("global", "conversation")
            .map_err(|error| error.to_string())?;
        assert!(pending.is_empty());
        assert!(
            service
                .project_pending_command_cell_watches("global", "conversation", "later-turn")
                .await?
                .is_none()
        );
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        assert!(replay.events.iter().any(|event| matches!(
            &event.payload,
            crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted { .. }
        )));
        assert!(replay.events.iter().any(|event| matches!(
            &event.payload,
            crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement }
                if acknowledgement.outcome == CommandCellWatchDeliveryOutcome::OutcomeUnknown
        )));
        Ok(())
    }

    #[tokio::test]
    async fn exact_command_cell_watch_interrupt_does_not_stop_its_cell() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::global(temp.path()),
            Some(store.clone()),
        );
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "sleep 30".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        let key = CommandCellWatchKey {
            access_scope: None,
            run_store_id: None,
            workspace_id: "global".to_string(),
            conversation_id: "conversation".to_string(),
            run_id: None,
            root_turn_id: "root-message".to_string(),
            current_turn_id: None,
            cell_id: cell_id.clone(),
        };
        let receipt = CommandCellWatchReceipt {
            execution_id: "command_cell_watch-interrupt".to_string(),
            watch_generation: 1,
            cell_id: cell_id.clone(),
            workspace_id: "global".to_string(),
            conversation_id: "conversation".to_string(),
            run_id: None,
            root_turn_id: "root-message".to_string(),
            state: CommandCellWatchState::Started,
            started_at: chrono::Utc::now(),
            settled_at: None,
        };
        let cancel = echo_agent::agent::CancellationToken::new();
        service
            .command_cell_watches
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .insert(
                key,
                ActiveCommandCellWatch {
                    receipt: receipt.clone(),
                    cancel: cancel.clone(),
                },
            );

        let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
        let context = ToolContext {
            conversation_id: Some("conversation".into()),
            message_id: Some("root-message".into()),
            ..ToolContext::default()
        };
        assert!(
            service
                .interrupt_command_cell_watch(&scope, &context, &receipt.execution_id, 2)
                .await
                .is_err()
        );
        assert!(!cancel.is_cancelled());
        service
            .interrupt_command_cell_watch(&scope, &context, &receipt.execution_id, 1)
            .await?;
        assert!(cancel.is_cancelled());
        let cell = registry
            .wait(&cell_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        assert!(!cell.snapshot.phase.is_terminal());
        registry.stop(&cell_id);
        Ok(())
    }

    #[tokio::test]
    async fn agent_command_cells_require_the_original_session() -> anyhow::Result<()> {
        use crate::chat_resources::{ChatResources, ChatToolExecutionScope};
        use crate::workspace::WorkspaceExecutionScope;
        use echo_agent::agent::EventIdentity;
        use echo_agent::memory::{
            ConversationStore, EnsureConversationProjectionRequest, NewConversation,
            SqliteConversationStore,
        };

        struct SilentSink;
        impl crate::chat_driver::ChatSink for SilentSink {
            fn on_event(&self, _: crate::chat_driver::ChatDriverEvent) -> bool {
                true
            }
        }

        let root = tempfile::tempdir()?;
        let service = test_service(root.path()).map_err(anyhow::Error::msg)?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace(
            root.path().join("task"),
            "global",
        )?);
        let lifetime = store.test_resource_scope();
        let execution_scope = WorkspaceExecutionScope::global(root.path());
        let sandbox = Arc::new(echo_agent::sandbox::LocalSandbox::new(
            echo_agent::sandbox::LocalConfig {
                enable_os_sandbox: false,
                ..Default::default()
            },
        ));
        let registry =
            service.scoped_for_agent(execution_scope.clone(), Some(store.clone()), sandbox);
        let database = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("missing database"))?;
        let conversations = SqliteConversationStore::from_database(database)?;
        let context = async |conversation: &str, turn: &str| {
            let authority = conversations
                .ensure_projection_epoch(EnsureConversationProjectionRequest {
                    conversation: NewConversation {
                        conversation_id: conversation.into(),
                        user_id: "fixture".into(),
                        agent_type: None,
                        title: None,
                    },
                    expected_tombstone_epoch: None,
                })
                .await?
                .authority;
            let scope = ChatToolExecutionScope::capture_root(
                Arc::new(ChatResources {
                    notification_source: None,
                    execution_scope: execution_scope.clone(),
                    workspace_io_receipt: None,
                    pool: None,
                    store: Some(store.clone()),
                    sink: Arc::new(SilentSink),
                    webhook_emitter: None,
                    conv_id: Some(conversation.into()),
                    root_message_id: turn.into(),
                    attachments: Vec::new(),
                    cancel: echo_agent::agent::CancellationToken::new(),
                    review_integration: None,
                    memory_generation: None,
                    human_loop_provider: None,
                }),
                EventIdentity::for_chat(Some(conversation.into()), turn, turn, None)?,
            )
            .map_err(anyhow::Error::msg)?;
            scope.pin_conversation_authority(&authority)?;
            Ok::<_, anyhow::Error>(ToolContext {
                tool_execution_scope: Some(scope),
                conversation_id: Some(conversation.into()),
                turn_id: Some(turn.into()),
                message_id: Some(turn.into()),
                ..Default::default()
            })
        };
        let result = async {
            let owner = context("owner", "original-turn").await?;
            let next = context("owner", "next-turn").await?;
            let other = context("other", "other-turn").await?;
            let cell = owner
                .tool_execution_scope
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("no owner scope"))?
                .scope(
                    &owner,
                    Box::pin(async {
                        let launch = registry
                            .launch(CommandCellRequest {
                                command: "sleep 30".into(),
                                owner: CommandCellOwner {
                                    conversation_id: owner.conversation_id.clone(),
                                    message_id: owner.message_id.clone(),
                                    ..Default::default()
                                },
                                ..Default::default()
                            })
                            .await
                            .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?;
                        Ok(ToolResult::success(launch.cell_id))
                    }),
                )
                .await?
                .output;
            let mut agent = echo_agent::agent::ReactAgentBuilder::new()
                .model("cell-isolation-fixture")
                .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
                .command_cells(registry.clone())
                .build()
                .map_err(anyhow::Error::msg)?;
            install_watch_cell_tool(&mut agent, service.clone(), execution_scope.clone());
            let manager = agent.tool_manager();
            let call = async |tool: &str, args: serde_json::Value, source: &ToolContext| {
                let mut context = source.clone();
                context.call_id = Some(uuid::Uuid::new_v4().to_string());
                context.canonical_invocation = Some(Arc::new(echo_agent::agent::ToolInvocation {
                    requested_name: tool.into(),
                    requested_args: args.clone(),
                    name: tool.into(),
                    args: args.clone(),
                    rewrites: Vec::new(),
                }));
                manager
                    .execute_tool_with_context(tool, serde_json::from_value(args)?, &context)
                    .await
            };
            let cell_args = json!({"cell_id": cell});
            let watch = call("watch_cell", cell_args.clone(), &owner).await?;
            assert!(watch.success, "{watch:?}");
            let watch: CommandCellWatchReceipt = serde_json::from_str(&watch.output)?;
            let interrupt = json!({
                "execution_id": watch.execution_id,
                "expected_generation": watch.watch_generation
            });
            let wait = json!({"cell_id": cell, "yield_time_ms": 0});
            let listed = call("list_cells", json!({}), &other).await?;
            assert!(listed.success && !listed.output.contains(&cell));
            for (tool, arguments) in [
                ("wait", wait.clone()),
                ("stop_cell", cell_args.clone()),
                ("watch_cell", cell_args.clone()),
                ("interrupt_command_cell_watch", interrupt.clone()),
            ] {
                let denied = call(tool, arguments, &other).await?;
                assert!(
                    !denied.success,
                    "{tool} returned success for a different session"
                );
            }
            let listed = call("list_cells", json!({}), &next).await?;
            assert!(listed.success && listed.output.contains(&cell));
            assert!(
                call("interrupt_command_cell_watch", interrupt, &next)
                    .await?
                    .success
            );
            let waited = call("wait", wait, &next).await?;
            let delta: CommandCellDelta = serde_json::from_value(
                waited
                    .data
                    .ok_or_else(|| anyhow::anyhow!("missing own cell result"))?,
            )?;
            assert!(!delta.snapshot.phase.is_terminal());
            assert!(call("stop_cell", cell_args, &next).await?.success);
            let ready = wait_for_command_cell_watch_ready(
                &service,
                "global",
                "owner",
                "original-turn",
                &cell,
            )
            .await
            .map_err(anyhow::Error::msg)?;
            assert_eq!(ready.receipt.state, CommandCellWatchState::Cancelled);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let shutdown = service.shutdown().await;
        drop(lifetime);
        result?;
        shutdown.map_err(anyhow::Error::msg)?;
        Ok(())
    }

    #[tokio::test]
    async fn completed_before_watch_dispatches_once_and_reuses_stable_receipt() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(scope.clone(), Some(store.clone()));
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "printf completed-before-watch".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        let terminal =
            wait_for_chat_cell_terminal(&service, "conversation", "root-message", &cell_id).await?;
        assert_eq!(terminal.phase, BackgroundCellPhase::Succeeded);
        let key = CommandCellWatchKey {
            access_scope: None,
            run_store_id: None,
            workspace_id: "global".to_string(),
            conversation_id: "conversation".to_string(),
            run_id: None,
            root_turn_id: "root-message".to_string(),
            current_turn_id: Some("turn".to_string()),
            cell_id: cell_id.clone(),
        };
        wait_for_live_cell_owner_retired(&service, &key).await?;
        assert!(!service.owns_active_cell(&key));

        let context = ToolContext {
            conversation_id: Some("conversation".to_string()),
            message_id: Some("root-message".to_string()),
            turn_id: Some("turn".to_string()),
            ..ToolContext::default()
        };
        let receipt = service
            .watch_cell(&scope, &context, &cell_id, false)
            .await
            .map_err(|error| error.to_string())?;
        let ready = wait_for_command_cell_watch_ready(
            &service,
            "global",
            "conversation",
            "root-message",
            &cell_id,
        )
        .await?;
        assert_eq!(ready.receipt.execution_id, receipt.execution_id);
        assert_eq!(ready.cell.cell_id, terminal.cell_id);
        assert_eq!(ready.cell.phase, terminal.phase);
        assert_eq!(ready.cell.terminal_cause, terminal.terminal_cause);
        assert_eq!(ready.cell.exit_code, terminal.exit_code);
        assert_eq!(ready.cell.output_excerpt, terminal.output_excerpt);

        let repeated = service
            .watch_cell(&scope, &context, &cell_id, false)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(repeated.execution_id, receipt.execution_id);
        assert_eq!(repeated.watch_generation, receipt.watch_generation);
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            replay
                .events
                .iter()
                .filter(|event| matches!(
                    &event.payload,
                    crate::chat_driver::ChatDriverEvent::CommandCellWatchReady { result }
                        if result.cell.cell_id == cell_id
                ))
                .count(),
            1
        );
        assert_eq!(
            replay
                .events
                .iter()
                .filter(|event| matches!(
                    &event.payload,
                    crate::chat_driver::ChatDriverEvent::CommandCellSettled { cell }
                        if cell.cell_id == cell_id
                ))
                .count(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn completed_cell_cross_owner_rejects_without_dispatch_or_ready() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(scope.clone(), Some(store.clone()));
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "printf exact-owner".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("owner-conversation".to_string()),
                    message_id: Some("owner-root".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        wait_for_chat_cell_terminal(&service, "owner-conversation", "owner-root", &cell_id).await?;
        wait_for_live_cell_owner_retired(
            &service,
            &CommandCellWatchKey {
                access_scope: None,
                run_store_id: None,
                workspace_id: "global".to_string(),
                conversation_id: "owner-conversation".to_string(),
                run_id: None,
                root_turn_id: "owner-root".to_string(),
                current_turn_id: None,
                cell_id: cell_id.clone(),
            },
        )
        .await?;
        let error = service
            .watch_cell(
                &scope,
                &ToolContext {
                    conversation_id: Some("other-conversation".to_string()),
                    message_id: Some("other-root".to_string()),
                    turn_id: Some("other-turn".to_string()),
                    ..ToolContext::default()
                },
                &cell_id,
                false,
            )
            .await
            .err()
            .ok_or_else(|| "cross-owner watch unexpectedly succeeded".to_string())?;
        assert!(error.to_string().contains("exact cell owner scope"));
        let replay = service
            .chat_events
            .replay("global", Some("other-conversation"), "other-root", 0)
            .map_err(|error| error.to_string())?;
        assert!(!replay.events.iter().any(|event| matches!(
            event.payload,
            crate::chat_driver::ChatDriverEvent::CommandCellWatchReady { .. }
        )));
        Ok(())
    }

    #[tokio::test]
    async fn task_run_watch_owner_uses_full_durable_identity() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
                .map_err(|error| error.to_string())?,
        );
        store
            .create_run(
                "run",
                "workspace",
                "conversation",
                "original-root",
                DomainProfile::AiCoding,
                "goal",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("run", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
        let scope =
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path());
        let registry = service.scoped(scope.clone(), Some(store.clone()));
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "printf resumed-run-cell".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    run_id: Some("run".to_string()),
                    turn_id: Some("owned-turn".to_string()),
                    message_id: Some("original-root".to_string()),
                    execution_id: Some("execution".to_string()),
                    call_id: Some("call".to_string()),
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let cells = store
                    .list_background_cells("run")
                    .map_err(|error| error.to_string())?;
                if cells
                    .iter()
                    .any(|cell| cell.cell_id == cell_id && !cell.is_active())
                {
                    return Ok::<(), String>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "TaskRun cell did not reach durable terminal".to_string())??;

        let context = ToolContext {
            conversation_id: Some("conversation".to_string()),
            run_id: Some("run".to_string()),
            message_id: Some("original-root".to_string()),
            turn_id: Some("owned-turn".to_string()),
            ..ToolContext::default()
        };
        let wrong_turn = ToolContext {
            turn_id: Some("other-current-turn".to_string()),
            ..context.clone()
        };
        let error = service
            .watch_cell(&scope, &wrong_turn, &cell_id, false)
            .await
            .err()
            .ok_or_else(|| "mismatched TaskRun turn unexpectedly resolved".to_string())?;
        assert!(error.to_string().contains("exact cell owner scope"));
        let receipt = service
            .watch_cell(&scope, &context, &cell_id, false)
            .await
            .map_err(|error| error.to_string())?;
        let error = service
            .watch_cell(&scope, &wrong_turn, &cell_id, false)
            .await
            .err()
            .ok_or_else(|| "mismatched turn reused the active receipt".to_string())?;
        assert!(error.to_string().contains("exact cell owner scope"));
        let duplicate = service
            .watch_cell(&scope, &context, &cell_id, false)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(duplicate.execution_id, receipt.execution_id);
        assert_eq!(duplicate.watch_generation, receipt.watch_generation);
        let ready = wait_for_command_cell_watch_ready(
            &service,
            scope.workspace_id(),
            "conversation",
            "original-root",
            &cell_id,
        )
        .await?;
        assert_eq!(ready.receipt.execution_id, receipt.execution_id);
        assert_eq!(ready.cell.turn_id.as_deref(), Some("owned-turn"));
        Ok(())
    }

    #[tokio::test]
    async fn watch_rechecks_durable_terminal_after_live_owner_retires() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(scope.clone(), Some(store.clone()));
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "sleep 0.2; printf snapshot-watch-race".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        let key = CommandCellWatchKey {
            access_scope: None,
            run_store_id: None,
            workspace_id: "global".to_string(),
            conversation_id: "conversation".to_string(),
            run_id: None,
            root_turn_id: "root-message".to_string(),
            current_turn_id: None,
            cell_id: cell_id.clone(),
        };
        assert!(service.owns_active_cell(&key));
        let (barrier, entered, release) = watch_snapshot_barrier();
        *service
            .command_cell_watch_snapshot_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(barrier);
        let watching_service = service.clone();
        let watching_scope = scope.clone();
        let watching_cell_id = cell_id.clone();
        let watching = tokio::spawn(async move {
            watching_service
                .watch_cell(
                    &watching_scope,
                    &ToolContext {
                        conversation_id: Some("conversation".to_string()),
                        message_id: Some("root-message".to_string()),
                        turn_id: Some("turn".to_string()),
                        ..ToolContext::default()
                    },
                    &watching_cell_id,
                    false,
                )
                .await
        });
        entered
            .await
            .map_err(|_| "watch did not reach its durable snapshot barrier".to_string())?;
        wait_for_chat_cell_terminal(&service, "conversation", "root-message", &cell_id).await?;
        wait_for_live_cell_owner_retired(&service, &key).await?;
        release
            .send(())
            .map_err(|_| "watch snapshot barrier receiver was dropped".to_string())?;
        let receipt = watching
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let ready = wait_for_command_cell_watch_ready(
            &service,
            "global",
            "conversation",
            "root-message",
            &cell_id,
        )
        .await?;
        assert_eq!(ready.receipt.execution_id, receipt.execution_id);
        assert_eq!(ready.cell.phase, BackgroundCellPhase::Succeeded);
        Ok(())
    }

    #[tokio::test]
    async fn watch_observation_pins_terminal_across_history_churn() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service_with_command_history(temp.path(), 1)?;
        let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(scope.clone(), Some(store.clone()));
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "printf retained-before-churn".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        wait_for_chat_cell_terminal(&service, "conversation", "root-message", &cell_id).await?;
        let key = CommandCellWatchKey {
            access_scope: None,
            run_store_id: None,
            workspace_id: "global".to_string(),
            conversation_id: "conversation".to_string(),
            run_id: None,
            root_turn_id: "root-message".to_string(),
            current_turn_id: None,
            cell_id: cell_id.clone(),
        };
        wait_for_live_cell_owner_retired(&service, &key).await?;

        let (barrier, entered, release) = watch_lease_barrier();
        *service
            .command_cell_watch_lease_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(barrier);
        let watching_service = service.clone();
        let watching_scope = scope.clone();
        let watching_cell_id = cell_id.clone();
        let watching = tokio::spawn(async move {
            watching_service
                .watch_cell(
                    &watching_scope,
                    &ToolContext {
                        conversation_id: Some("conversation".to_string()),
                        message_id: Some("root-message".to_string()),
                        turn_id: Some("turn".to_string()),
                        ..ToolContext::default()
                    },
                    &watching_cell_id,
                    false,
                )
                .await
        });
        entered
            .await
            .map_err(|_| "watch did not acquire its observation before the barrier".to_string())?;

        for index in 0..4 {
            let root_turn_id = format!("churn-root-{index}");
            let churn_cell = registry
                .launch(CommandCellRequest {
                    command: format!("printf churn-{index}"),
                    owner: CommandCellOwner {
                        conversation_id: Some("conversation".to_string()),
                        message_id: Some(root_turn_id.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .await
                .map(|receipt| receipt.cell_id)
                .map_err(|error| error.to_string())?;
            wait_for_chat_cell_terminal(&service, "conversation", &root_turn_id, &churn_cell)
                .await?;
            wait_for_live_cell_owner_retired(
                &service,
                &CommandCellWatchKey {
                    access_scope: None,
                    run_store_id: None,
                    workspace_id: "global".to_string(),
                    conversation_id: "conversation".to_string(),
                    run_id: None,
                    root_turn_id,
                    current_turn_id: None,
                    cell_id: churn_cell,
                },
            )
            .await?;
        }
        let retained = registry
            .wait(&cell_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        assert!(retained.snapshot.phase.is_terminal());
        release
            .send(())
            .map_err(|_| "watch snapshot barrier receiver was dropped".to_string())?;
        let receipt = watching
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let ready = wait_for_command_cell_watch_ready(
            &service,
            "global",
            "conversation",
            "root-message",
            &cell_id,
        )
        .await?;
        assert_eq!(ready.receipt.execution_id, receipt.execution_id);
        Ok(())
    }

    #[tokio::test]
    async fn deterministic_command_cell_watch_returns_receipt_and_retains_until_ready()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(scope.clone(), Some(store.clone()));
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "sleep 1; printf owned-command_cell_watch-result".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        let context = ToolContext {
            conversation_id: Some("conversation".to_string()),
            message_id: Some("root-message".to_string()),
            turn_id: Some("turn".to_string()),
            ..ToolContext::default()
        };
        let started = std::time::Instant::now();
        let receipt = service
            .watch_cell(&scope, &context, &cell_id, false)
            .await
            .map_err(|error| error.to_string())?;
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(receipt.state, CommandCellWatchState::Started);
        let duplicate = service
            .watch_cell(&scope, &context, &cell_id, false)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(duplicate.execution_id, receipt.execution_id);
        assert_eq!(duplicate.watch_generation, receipt.watch_generation);

        let pending = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let pending = service
                    .chat_events
                    .pending_command_cell_watches("global", "conversation", "root-message")
                    .map_err(|error| error.to_string())?;
                if let Some(result) = pending.into_iter().next() {
                    return Ok::<CommandCellWatchResult, String>(result);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| "owned CommandCellWatch did not publish Ready".to_string())??;
        assert_eq!(pending.receipt.execution_id, receipt.execution_id);
        assert_eq!(pending.cell.phase, BackgroundCellPhase::Succeeded);
        assert!(
            service
                .command_cell_watches
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .active
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn task_runtime_store_fallback_records_one_start_and_one_finish() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
                .map_err(|error| error.to_string())?,
        );
        store
            .create_run(
                "cell-run",
                "workspace",
                "conversation",
                "message",
                DomainProfile::AiCoding,
                "run a background check",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("cell-run", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
            Some(store.clone()),
        );
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "sleep 0.2; echo projected-cell-result".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    run_id: Some("cell-run".to_string()),
                    turn_id: Some("turn-1".to_string()),
                    message_id: Some("message".to_string()),
                    execution_id: Some("execution-1".to_string()),
                    call_id: Some("call-1".to_string()),
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        if store.active_operation_count() == 0 {
            return Err(
                "command-cell observer did not retain TaskRuntime operation ownership".to_string(),
            );
        }
        store.begin_operation_shutdown()?;
        let rejected = super::super::executor::TaskRuntimeOperation::new(store.clone())
            .run_owned("late command-cell operation", || Ok(()))
            .await;
        if !rejected.is_err_and(|error| error.to_string().contains("admission is closed")) {
            return Err("command-cell phase-one fixture accepted a late operation".to_string());
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let cells = store.list_background_cells("cell-run").unwrap_or_default();
                if cells
                    .iter()
                    .any(|cell| cell.cell_id == cell_id && !cell.is_active())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            format!(
                "cell projection did not reach terminal state; {}",
                fixture_cell_failure_metadata(&service, &store, Some("cell-run"))
            )
        })?;

        let events = store
            .list_events("cell-run", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == RuntimeEventKind::BackgroundCellStarted)
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == RuntimeEventKind::BackgroundCellFinished)
                .count(),
            1
        );
        let capsule = build_runtime_recovery_capsule(&store, "cell-run")
            .ok_or_else(|| "cell result missing from recovery capsule".to_string())?;
        assert!(capsule.contains("projected-cell-result"));
        assert!(capsule.contains(&cell_id));
        store.shutdown_operations().await?;
        Ok(())
    }

    #[tokio::test]
    async fn explicit_run_cancel_stops_owned_cells_without_turn_token_coupling()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
                .map_err(|error| error.to_string())?,
        );
        store
            .create_run(
                "cancel-owned-cells",
                "workspace",
                "conversation",
                "message",
                DomainProfile::AiCoding,
                "cancel a background cell",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("cancel-owned-cells", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
            Some(store.clone()),
        );
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "sleep 30".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    run_id: Some("cancel-owned-cells".to_string()),
                    message_id: Some("message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;

        assert_eq!(
            service.stop_run(store.command_cell_owner_id(), "cancel-owned-cells"),
            1
        );
        // CI runner 高负载时,取消传播可能超过单轮 wait 的预算,拿到 Running
        // 快照后直接断言会误报;轮询到 terminal 再断言,总预算 30s。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let phase = loop {
            let delta = service
                .inner
                .wait(&cell_id, 0, 1_000)
                .await
                .map_err(|error| error.to_string())?;
            if delta.snapshot.phase.is_terminal() {
                break delta.snapshot.phase;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "owned cell never reached a terminal phase after run cancel"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(phase, echo_agent::tools::cell::CommandCellPhase::Cancelled);
        Ok(())
    }

    #[tokio::test]
    async fn occupied_product_slot_returns_recoverable_receipts_for_chat_and_run()
    -> Result<(), String> {
        for run_owned in [false, true] {
            let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
            let service = test_service(temp.path())?;
            let store = Arc::new(
                TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                    .map_err(|e| e.to_string())?,
            );
            if run_owned {
                store
                    .create_run(
                        "receipt-run",
                        "global",
                        "conversation",
                        "root",
                        DomainProfile::AiCoding,
                        "receipt",
                        "task",
                        AttendedMode::Attended,
                    )
                    .map_err(|e| e.to_string())?;
                store
                    .transition_run("receipt-run", TaskRunStatus::Running)
                    .map_err(|e| e.to_string())?;
            }
            let registry = service.scoped(
                crate::workspace::WorkspaceExecutionScope::global(temp.path()),
                Some(store.clone()),
            );
            let held = service
                .governor
                .shell_semaphore()
                .acquire_owned()
                .await
                .map_err(|e| e.to_string())?;
            let cancel = Arc::new(CancellationToken::new());
            let request = CommandCellRequest {
                command: "exit 101".to_string(),
                admission: echo_agent::tools::cell::CommandCellAdmission {
                    cancel: Some(cancel.clone()),
                    deadline: None,
                },
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root".to_string()),
                    turn_id: Some("turn".to_string()),
                    execution_id: Some("execution".to_string()),
                    call_id: Some("call".to_string()),
                    run_id: run_owned.then(|| "receipt-run".to_string()),
                },
                ..Default::default()
            };
            let receipt =
                tokio::time::timeout(Duration::from_secs(2), registry.launch(request.clone()))
                    .await
                    .map_err(|_| "receipt waited for product slot".to_string())?
                    .map_err(|e| e.to_string())?;
            let queued = registry
                .wait(&receipt.cell_id, 0, 0)
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(
                queued.snapshot.phase,
                echo_agent::tools::cell::CommandCellPhase::Queued
            );
            cancel.cancel(); // 已交接后的前台调用撤回不影响 cell 的 lifetime。
            let recovered = registry
                .launch(request.clone())
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(receipt, recovered);
            let mut wrong = request.clone();
            wrong.command = "printf wrong".to_string();
            assert!(matches!(
                registry.launch(wrong).await,
                Err(CommandCellError::Validation { .. })
            ));
            let mut intentional = request;
            intentional.owner.call_id = Some("new-call".to_string());
            intentional.admission = Default::default();
            let second = registry
                .launch(intentional)
                .await
                .map_err(|e| e.to_string())?;
            assert_ne!(second.cell_id, receipt.cell_id);
            drop(held);
            for id in [&receipt.cell_id, &second.cell_id] {
                let terminal = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let value = registry.wait(id, 0, 500).await.map_err(|e| e.to_string())?;
                        if value.snapshot.phase.is_terminal() {
                            return Ok::<_, String>(value);
                        }
                    }
                })
                .await
                .map_err(|e| e.to_string())??;
                assert_eq!(terminal.snapshot.exit_code, Some(101));
            }
            service.shutdown().await?;
            let available = service.governor.shell_semaphore().available_permits();
            if available != 1 {
                eprintln!(
                    "occupied slot failure metadata: {}",
                    fixture_cell_failure_metadata(
                        &service,
                        &store,
                        run_owned.then_some("receipt-run"),
                    )
                );
            }
            assert_eq!(available, 1);
            store.shutdown_operations().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn started_io_withdrawal_and_lost_observer_keep_the_original_launch_owner()
    -> Result<(), String> {
        for withdraw in [true, false] {
            let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
            let service = test_service(temp.path())?;
            let store = Arc::new(
                TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                    .map_err(|e| e.to_string())?,
            );
            let registry = service.scoped(
                crate::workspace::WorkspaceExecutionScope::global(temp.path()),
                Some(store.clone()),
            );
            let (entered_send, entered) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            service.product_data_flow.service().install_test_barrier(
                "persist ordinary-chat command cell",
                entered_send,
                released,
            );
            let cancel = Arc::new(CancellationToken::new());
            let request = CommandCellRequest {
                command: "printf once >> effect".to_string(),
                working_dir: Some(temp.path().display().to_string()),
                admission: echo_agent::tools::cell::CommandCellAdmission {
                    cancel: Some(cancel.clone()),
                    deadline: None,
                },
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root".to_string()),
                    execution_id: Some("execution".to_string()),
                    call_id: Some("call".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let observer = tokio::spawn({
                let registry = registry.clone();
                let request = request.clone();
                async move { registry.launch(request).await }
            });
            tokio::time::timeout(Duration::from_secs(2), entered)
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            assert!(!temp.path().join("effect").exists());
            if withdraw {
                cancel.cancel();
            }
            observer.abort();
            assert!(observer.await.is_err_and(|error| error.is_cancelled()));
            release
                .send(())
                .map_err(|_| "Started I/O owner was lost".to_string())?;
            let result =
                tokio::time::timeout(Duration::from_secs(3), registry.launch(request.clone()))
                    .await
                    .map_err(|e| e.to_string())?;
            if withdraw {
                assert_eq!(result.err(), Some(CommandCellError::Cancelled));
                assert!(!temp.path().join("effect").exists());
            } else {
                let receipt = result.map_err(|e| e.to_string())?;
                let terminal =
                    wait_for_chat_cell_terminal(&service, "conversation", "root", &receipt.cell_id)
                        .await?;
                assert_eq!(terminal.exit_code, Some(0));
                assert_eq!(
                    std::fs::read_to_string(temp.path().join("effect"))
                        .map_err(|e| e.to_string())?,
                    "once"
                );
                assert_eq!(
                    registry.launch(request).await.map_err(|e| e.to_string())?,
                    receipt
                );
            }
            service.shutdown().await?;
            store.shutdown_operations().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_chat_terminal_debt_keeps_original_cell_and_shell_resource()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let service = test_service(temp.path())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|e| e.to_string())?,
        );
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::global(temp.path()),
            Some(store.clone()),
        );
        let held = service
            .governor
            .shell_semaphore()
            .acquire_owned()
            .await
            .map_err(|e| e.to_string())?;
        let receipt = registry
            .launch(CommandCellRequest {
                command: "printf chat-debt".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map_err(|e| e.to_string())?;
        // Started 已持久化；关闭原产品 I/O flow，迫使后续 Finished 真实失败。
        service.product_data_flow.settle(None);
        drop(held);
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let retained = service
                    .projection_degraded
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&receipt.cell_id)
                    .is_some_and(|debt| {
                        debt._observation
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .is_some()
                    });
                if retained {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|e| e.to_string())?;
        assert_eq!(service.governor.shell_semaphore().available_permits(), 0);
        let terminal = registry
            .wait(&receipt.cell_id, 0, 0)
            .await
            .map_err(|e| e.to_string())?;
        assert!(terminal.snapshot.phase.is_terminal());
        assert_eq!(terminal.snapshot.exit_code, Some(0));
        assert!(terminal.new_output.contains("chat-debt"));
        let error = service
            .shutdown()
            .await
            .err()
            .ok_or_else(|| "shutdown lost terminal debt".to_string())?;
        assert!(error.contains("command-cell projection debt"));
        assert!(store.shutdown_operations().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_chat_cell_uses_exact_conversation_and_root_message_journal()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::global(temp.path()),
            Some(store.clone()),
        );
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "printf ordinary-chat-result".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation-a".to_string()),
                    turn_id: Some("turn-a".to_string()),
                    message_id: Some("root-message-a".to_string()),
                    call_id: Some("call-a".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;

        let settled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let replay = service
                    .chat_events
                    .replay("global", Some("conversation-a"), "root-message-a", 0)
                    .map_err(|error| error.to_string())?;
                if let Some(cell) = find_chat_cell_fact(&replay.events, &cell_id, true) {
                    return Ok::<BackgroundCellState, String>(cell.clone());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "ordinary Chat cell did not settle in its journal".to_string())??;
        assert_eq!(settled.phase, BackgroundCellPhase::Succeeded);
        assert_eq!(
            settled.terminal_cause,
            Some(BackgroundCellTerminalCause::Exited)
        );
        assert_eq!(
            settled.artifact_status,
            BackgroundCellArtifactStatus::NotRequested
        );
        assert!(
            settled
                .output_excerpt
                .as_deref()
                .is_some_and(|output| output.contains("ordinary-chat-result"))
        );
        let wrong_conversation = service
            .chat_events
            .replay("global", Some("conversation-b"), "root-message-a", 0)
            .map_err(|error| error.to_string())?;
        assert!(wrong_conversation.events.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_chat_rejects_missing_owner_identity_before_process_start()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
                .map_err(|error| error.to_string())?,
        );
        let service = test_service(temp.path())?;
        let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
            Some(store.clone()),
        );

        for (label, owner) in [
            (
                "conversation",
                CommandCellOwner {
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
            ),
            (
                "root message",
                CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    ..Default::default()
                },
            ),
        ] {
            let side_effect = temp
                .path()
                .join(format!("missing-{}", label.replace(' ', "-")));
            let result = registry
                .launch(CommandCellRequest {
                    command: format!("touch {}", side_effect.display()),
                    owner,
                    ..Default::default()
                })
                .await;
            assert!(matches!(
                result,
                Err(CommandCellError::Validation { message })
                    if message.contains(label)
            ));
            assert!(!side_effect.exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_waits_for_launch_admission_before_producer_registration() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::global(temp.path()),
            Some(store.clone()),
        );
        let held = service
            .governor
            .shell_semaphore()
            .acquire_owned()
            .await
            .map_err(|error| error.to_string())?;
        let (entered_send, entered) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        *service
            .launch_registration_barrier
            .lock()
            .map_err(|error| error.to_string())? = Some(CommandCellLaunchRegistrationTestBarrier {
            entered: entered_send,
            release: released,
        });
        let (closing_send, closing) = std::sync::mpsc::channel();
        *service
            .shutdown_registration_probe
            .lock()
            .map_err(|error| error.to_string())? = Some(closing_send);

        // 阻塞型测试屏障放在 Tokio blocking pool；实际 launch/shutdown 仍走原服务，
        // 不占用 async 执行线程，也不靠休眠猜测是否已越过关闭检查。
        let runtime = tokio::runtime::Handle::current();
        let launch = tokio::task::spawn_blocking(move || {
            runtime.block_on(registry.launch(CommandCellRequest {
                command: "printf must-not-start".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root".to_string()),
                    execution_id: Some("registration-execution".to_string()),
                    call_id: Some("registration-call".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            }))
        });
        tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(2)))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("launch never crossed its admission check: {error}"))?;
        assert!(service.observers.is_empty());
        let runtime = tokio::runtime::Handle::current();
        let closing_service = service.clone();
        let mut shutdown =
            tokio::task::spawn_blocking(move || runtime.block_on(closing_service.shutdown()));
        tokio::task::spawn_blocking(move || closing.recv_timeout(Duration::from_secs(2)))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("shutdown never entered admission closure: {error}"))?;
        let early_shutdown = tokio::time::timeout(Duration::from_millis(100), &mut shutdown).await;
        let returned_before_registration = early_shutdown.is_ok();
        release
            .send(())
            .map_err(|error| format!("launch registration owner was lost: {error}"))?;
        let shutdown_result = match early_shutdown {
            Ok(result) => result,
            Err(_) => shutdown.await,
        };
        shutdown_result.map_err(|error| error.to_string())??;
        let launched = launch.await.map_err(|error| error.to_string())?;
        match launched {
            Ok(receipt) => {
                let terminal = service
                    .inner
                    .wait(&receipt.cell_id, 0, 0)
                    .await
                    .map_err(|error| error.to_string())?;
                assert!(terminal.snapshot.phase.is_terminal());
                assert_eq!(terminal.snapshot.exit_code, None);
            }
            Err(CommandCellError::Shutdown | CommandCellError::Cancelled) => {}
            Err(error) => return Err(format!("launch returned an unexpected failure: {error}")),
        }
        // 负控也先清理晚登记的原 producer，再对先前记录的关机结果作断言。
        service.observers.wait().await;
        assert!(service.observers.is_empty());
        drop(held);
        store.shutdown_operations().await?;
        assert!(
            !returned_before_registration,
            "shutdown returned while an admitted launch had not registered its original producer"
        );
        Ok(())
    }

    #[tokio::test]
    async fn phase_one_cancels_long_cell_before_operation_join() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|error| error.to_string())?,
        );
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::global(temp.path()),
            Some(store.clone()),
        );
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "sleep 30".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;

        store.begin_operation_shutdown()?;
        service.begin_shutdown()?;
        // 杀掉并回收 "sleep 30" 子进程在负载高的 CI runner 上可能超过 5s;
        // 放宽到 30s 只影响等待预算,不放松"必须完成关闭"的断言。
        tokio::time::timeout(Duration::from_secs(30), store.shutdown_operations())
            .await
            .map_err(|_| "operation join waited for the uncancelled long command".to_string())??;
        tokio::time::timeout(Duration::from_secs(30), service.shutdown())
            .await
            .map_err(|_| "command-cell shutdown exceeded its total deadline".to_string())??;
        let replay = service
            .chat_events
            .replay("global", Some("conversation"), "root-message", 0)
            .map_err(|error| error.to_string())?;
        let terminal = find_chat_cell_fact(&replay.events, &cell_id, true).ok_or_else(|| {
            "phase-one cancellation did not persist terminal cell truth".to_string()
        })?;
        assert!(!terminal.is_active());
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_shutdown_callers_share_one_stable_framework_settlement()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let first = service.clone();
        let second = service.clone();
        let (first_begin, second_begin) = tokio::join!(
            tokio::spawn(async move { first.begin_shutdown() }),
            tokio::spawn(async move { second.begin_shutdown() }),
        );
        first_begin
            .map_err(|error| format!("first shutdown broadcast failed to join: {error}"))??;
        second_begin
            .map_err(|error| format!("second shutdown broadcast failed to join: {error}"))??;

        let first = service.clone();
        let second = service.clone();
        let (first_settlement, second_settlement) =
            tokio::join!(first.shutdown(), second.shutdown());
        assert_eq!(first_settlement, second_settlement);
        assert!(first_settlement.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_run_ids_in_two_workspaces_cannot_cross_write() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(temp.path())?;
        let store_a = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks-a"), "workspace-a")
                .map_err(|error| error.to_string())?,
        );
        let store_b = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks-b"), "workspace-b")
                .map_err(|error| error.to_string())?,
        );
        for (store, workspace, conversation) in [
            (&store_a, "workspace-a", "conversation-a"),
            (&store_b, "workspace-b", "conversation-b"),
        ] {
            store
                .create_run(
                    "duplicate-run",
                    workspace,
                    conversation,
                    "root-message",
                    DomainProfile::AiCoding,
                    "verify exact scope",
                    "task",
                    AttendedMode::Attended,
                )
                .map_err(|error| error.to_string())?;
            store
                .transition_run("duplicate-run", TaskRunStatus::Running)
                .map_err(|error| error.to_string())?;
        }
        let workspace_a = crate::workspace::WorkspaceId::from_name("workspace-a");
        let registry_a = service.scoped(
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_a, temp.path()),
            Some(store_a.clone()),
        );
        let workspace_b = crate::workspace::WorkspaceId::from_name("workspace-b");
        let _registry_b = service.scoped(
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_b, temp.path()),
            Some(store_b.clone()),
        );
        let cell_id = registry_a
            .launch(CommandCellRequest {
                command: "printf workspace-a-only".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation-a".to_string()),
                    run_id: Some("duplicate-run".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if store_a
                    .list_background_cells("duplicate-run")
                    .unwrap_or_default()
                    .iter()
                    .any(|cell| cell.cell_id == cell_id && !cell.is_active())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "workspace A cell did not settle".to_string())?;
        assert!(
            store_b
                .list_background_cells("duplicate-run")
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn started_append_failure_executes_no_process_and_leaves_no_active_cell()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
                .map_err(|error| error.to_string())?,
        );
        store
            .create_run(
                "start-failure",
                "workspace",
                "conversation",
                "root-message",
                DomainProfile::AiCoding,
                "prove no side effect before Started",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("start-failure", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store.fail_next_cell_started_for_test();
        let service = test_service(temp.path())?;
        let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
            Some(store.clone()),
        );
        let side_effect = temp.path().join("must-not-exist");
        let result = registry
            .launch(CommandCellRequest {
                command: format!("touch {}", side_effect.display()),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    run_id: Some("start-failure".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await;
        assert!(matches!(result, Err(CommandCellError::Runtime { .. })));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!side_effect.exists());
        assert!(
            store
                .list_background_cells("start-failure")
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn committed_start_with_degraded_projection_aborts_and_repairs_terminal()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
                .map_err(|error| error.to_string())?,
        );
        store
            .create_run(
                "projection-failure",
                "workspace",
                "conversation",
                "root-message",
                DomainProfile::AiCoding,
                "repair committed start projection",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("projection-failure", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store.fail_next_cell_started_projection_for_test();
        let service = test_service(temp.path())?;
        let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
            Some(store.clone()),
        );
        let side_effect = temp.path().join("must-not-exist-after-degraded-projection");
        let result = registry
            .launch(CommandCellRequest {
                command: format!("touch {}", side_effect.display()),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    run_id: Some("projection-failure".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await;
        assert!(matches!(result, Err(CommandCellError::Runtime { .. })));

        let cell = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let cells = store
                    .list_background_cells("projection-failure")
                    .map_err(|error| error.to_string())?;
                if let Some(cell) = cells.into_iter().find(|cell| !cell.is_active()) {
                    return Ok::<BackgroundCellState, String>(cell);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "committed start did not repair to terminal".to_string())??;
        assert!(!side_effect.exists());
        assert_eq!(cell.phase, BackgroundCellPhase::LaunchFailed);
        assert_eq!(
            cell.terminal_cause,
            Some(BackgroundCellTerminalCause::LaunchFailed)
        );
        let events = store
            .list_events("projection-failure", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == RuntimeEventKind::BackgroundCellStarted)
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == RuntimeEventKind::BackgroundCellFinished)
                .count(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn terminal_persistence_failure_retains_owner_until_retry_succeeds() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
                .map_err(|error| error.to_string())?,
        );
        store
            .create_run(
                "terminal-repair",
                "workspace",
                "conversation",
                "root-message",
                DomainProfile::AiCoding,
                "repair terminal persistence",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("terminal-repair", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store.fail_cell_terminal_writes_for_test(5);
        let service = test_service(temp.path())?;
        let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
            Some(store.clone()),
        );
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "printf repaired".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    run_id: Some("terminal-repair".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if service
                    .projection_diagnostics()
                    .iter()
                    .any(|diagnostic| diagnostic.cell_id == cell_id)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            format!(
                "projection degradation was not exposed; {}",
                fixture_cell_failure_metadata(&service, &store, Some("terminal-repair"))
            )
        })?;
        assert_eq!(
            service
                .run_cells
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .values()
                .filter(|cells| cells.contains(&cell_id))
                .count(),
            1
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if store
                    .list_background_cells("terminal-repair")
                    .unwrap_or_default()
                    .iter()
                    .any(|cell| cell.cell_id == cell_id && !cell.is_active())
                    && service
                        .run_cells
                        .read()
                        .unwrap_or_else(|error| error.into_inner())
                        .values()
                        .all(|cells| !cells.contains(&cell_id))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| "terminal repair did not recover after the old retry window".to_string())?;
        assert!(service.projection_diagnostics().is_empty());
        assert!(
            service
                .run_cells
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .values()
                .all(|cells| !cells.contains(&cell_id))
        );
        Ok(())
    }

    #[tokio::test]
    async fn exhausted_terminal_repair_is_bounded_and_reported_as_lifecycle_debt()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
                .map_err(|error| error.to_string())?,
        );
        store
            .create_run(
                "terminal-debt",
                "workspace",
                "conversation",
                "root-message",
                DomainProfile::AiCoding,
                "bound terminal repair",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("terminal-debt", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store.fail_cell_terminal_writes_for_test(MAX_PROJECTION_REPAIR_ATTEMPTS as usize + 1);
        let service = test_service(temp.path())?;
        let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
            Some(store.clone()),
        );
        let cell_id = registry
            .launch(CommandCellRequest {
                command: "printf debt".to_string(),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    run_id: Some("terminal-debt".to_string()),
                    message_id: Some("root-message".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if service
                    .projection_diagnostics()
                    .iter()
                    .any(|diagnostic| diagnostic.cell_id == cell_id)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "terminal debt was not exposed during repair".to_string())?;
        assert!(
            service
                .run_cells
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .values()
                .any(|cells| cells.contains(&cell_id))
        );

        let shutdown_error =
            tokio::time::timeout(Duration::from_secs(8), store.shutdown_operations())
                .await
                .map_err(|_| "terminal repair exceeded its bounded retry window".to_string())?
                .err()
                .ok_or_else(|| {
                    "exhausted terminal repair was not reported as lifecycle debt".to_string()
                })?;
        assert!(shutdown_error.contains("terminal persistence exhausted its repair budget"));
        assert!(
            service
                .run_cells
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .values()
                .all(|cells| !cells.contains(&cell_id))
        );
        assert_eq!(store.active_operation_count(), 0);
        assert_eq!(service.governor.shell_semaphore().available_permits(), 0);
        let terminal = registry
            .wait(&cell_id, 0, 0)
            .await
            .map_err(|error| error.to_string())?;
        assert!(terminal.snapshot.phase.is_terminal());
        assert_eq!(terminal.snapshot.exit_code, Some(0));
        assert!(service.shutdown().await.is_err());
        Ok(())
    }
    #[tokio::test]
    async fn scoped_chat_binding_keeps_one_physical_kernel_and_original_log() -> Result<(), String>
    {
        let global = tempfile::tempdir().map_err(|error| error.to_string())?;
        let workspace = tempfile::tempdir().map_err(|error| error.to_string())?;
        let service = test_service(global.path())?;
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "command-scope-test",
            Some("global"),
        )
        .map_err(|error| error.to_string())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), "global")
                .map_err(|error| error.to_string())?,
        );
        let log = Arc::new(
            crate::chat_event_log::ChatEventLog::from_database(database.clone())
                .map_err(|error| error.to_string())?,
        );
        let scoped = service.for_chat_events(log.clone());
        scoped.ensure_command_cell_watch_recovery().await?;
        let equivalent = service.for_chat_events(Arc::new(
            crate::chat_event_log::ChatEventLog::from_database(database)
                .map_err(|error| error.to_string())?,
        ));
        assert!(
            Arc::ptr_eq(
                &scoped.command_cell_watch_recovery,
                &equivalent.command_cell_watch_recovery
            ),
            "another log handle must not reclassify this live owner's deliveries"
        );
        assert!(Arc::ptr_eq(&service.inner, &scoped.inner));
        assert!(Arc::ptr_eq(
            &service.command_cell_watches,
            &scoped.command_cell_watches
        ));
        let registry = scoped.scoped(
            crate::workspace::WorkspaceExecutionScope::global(workspace.path()),
            Some(store.clone()),
        );
        assert!(store.sqlite_database().is_some_and(|database| {
            log.sqlite_database()
                .is_ok_and(|log| database.same_owner(&log))
        }));
        assert!(
            store
                .original_chat_event_log()
                .is_some_and(|original| Arc::ptr_eq(&original, &log))
        );
        let launched = registry
            .launch(CommandCellRequest {
                command: "sleep 30".into(),
                owner: echo_agent::tools::cell::CommandCellOwner {
                    conversation_id: Some("bound-conversation".into()),
                    message_id: Some("bound-root".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            service.inner.stop(&launched.cell_id),
            "the original kernel must own and cancel the scoped process"
        );
        service.shutdown().await?;
        assert!(
            !log.replay("global", Some("bound-conversation"), "bound-root", 0)
                .map_err(|error| error.to_string())?
                .events
                .is_empty()
        );
        assert!(
            service
                .chat_events
                .replay("global", Some("bound-conversation"), "bound-root", 0)
                .map_err(|error| error.to_string())?
                .events
                .is_empty(),
            "scoped command controls must not be written to the seed global log"
        );
        Ok(())
    }
}
