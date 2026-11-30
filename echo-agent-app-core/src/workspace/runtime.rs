//! Workspace-scoped runtime hosts and their immutable file resources.
//!
//! Workspace roots, stores, and execution authorities are immutable per host.
//! `AppState` may change UI focus without rebinding or stopping another host.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use echo_agent::agent::Agent;
use echo_agent::memory::{ConversationStore, SqliteConversationStore, Store};
use echo_agent::state::{RuntimeStateStore, SqliteRuntimeStateStore};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use tokio::sync::{Mutex, OnceCell, RwLock};

use super::layout::WorkspaceLayout;
use super::{Workspace, WorkspaceExecutionScope, WorkspaceId};
use crate::agent_pool::{AgentPool, WorkspaceAgentPoolResources};
use crate::conversation_deletion::ConversationDeletionService;
use crate::evolution::ReviewIntegration;
use crate::tasks::task_runtime::TaskRuntimeStore;

type ProjectIoProviders = (
    PathBuf,
    Arc<dyn echo_agent::tools::filesystem::FileSystem>,
    Arc<dyn echo_agent::sandbox::SandboxExecutor>,
);

type WorkspaceShutdownSettlement = Shared<BoxFuture<'static, Result<(), String>>>;
type WorkspaceLifecycleBinding =
    Arc<std::sync::RwLock<std::sync::Weak<crate::runtime::ApplicationLifecycleRetention>>>;

/// One coherently prepared set of workspace-scoped runtime resources.
///
/// The roots and stores are immutable after construction. Runtime publication
/// consumes these resources through their owning [`WorkspaceRuntimeHost`].
pub(crate) struct WorkspaceRuntimeResources {
    workspace: Workspace,
    state_dir: PathBuf,
    #[cfg(test)]
    tasks_dir: PathBuf,
    conversation_store: Arc<dyn ConversationStore>,
    runtime_state_store: Arc<dyn RuntimeStateStore>,
    memory_store: Arc<dyn Store>,
    tool_executions: Arc<crate::tool_execution::ToolExecutionRepository>,
    chat_events: Arc<crate::chat_event_log::ChatEventLog>,
    trace_store: Arc<dyn echo_agent::trace::RunStore>,
    artifact_config: echo_agent::tools::artifact::ToolOutputArtifactConfig,
    verified_application_files:
        Option<Arc<dyn crate::application_backup::VerifiedApplicationFileResolver>>,
    deletion_service: Arc<ConversationDeletionService>,
    /// One shared owner for every workspace business table (task, chat, tool,
    /// trace, evolution). Stores receive clones of this handle, never a second
    /// connection to the same file.
    business_database: echo_agent::sqlite::SqliteDatabase,
    // 先准入、最后释放；不让另一进程恢复尚在真实 host 中存活的业务 owner。
    _business_runtime_authority: crate::state::business_authority::BusinessRuntimeAuthority,
}

/// Stable application-layer owner for one workspace's file resources.
///
/// The workspace ID and canonical root never change. Display metadata can be
/// refreshed after registry operations such as linking a project without
/// replacing the host or reopening its stores.
pub(crate) struct WorkspaceRuntimeHost {
    execution_root: PathBuf,
    project_file_system: Arc<dyn echo_agent::tools::filesystem::FileSystem>,
    project_executor: Arc<dyn echo_agent::sandbox::SandboxExecutor>,
    subagent_depth_defaults: Arc<crate::subagent_policy::SubagentDepthDefaults>,
    workspace: RwLock<Workspace>,
    resources: WorkspaceRuntimeResources,
    task_runtime: OnceCell<Arc<TaskRuntimeStore>>,
    execution: OnceCell<Arc<WorkspaceExecutionRuntime>>,
    control_lifecycle: Arc<std::sync::Mutex<WorkspaceControlLifecycle>>,
    lifecycle_retention: WorkspaceLifecycleBinding,
    operation_stores: Arc<std::sync::Mutex<Vec<std::sync::Weak<TaskRuntimeStore>>>>,
    operation_admission_open: Arc<std::sync::atomic::AtomicBool>,
    shutdown_settlement: std::sync::Mutex<Option<WorkspaceShutdownSettlement>>,
    #[cfg(test)]
    shutdown_after_operations_barrier: std::sync::Mutex<Option<WorkspaceControlAcquireTestBarrier>>,
}

#[derive(Default)]
struct WorkspaceControlLifecycle {
    active: usize,
    closing: bool,
    lifecycle_binding: Option<WorkspaceLifecycleBinding>,
}

#[derive(Clone)]
pub(crate) struct WorkspaceControlLease {
    _receipt: Arc<WorkspaceControlReceipt>,
    _host: Arc<WorkspaceRuntimeHost>,
}

/// Only the original retirement counter crosses the opaque framework boundary.
#[derive(Clone)]
pub(crate) struct WorkspaceIoLease {
    _receipt: Arc<WorkspaceControlReceipt>,
}

impl WorkspaceControlLease {
    pub(crate) fn io_lifetime(&self) -> WorkspaceIoLease {
        WorkspaceIoLease {
            _receipt: self._receipt.clone(),
        }
    }
}

struct WorkspaceControlReceipt {
    // Invocation guards retain the exact retirement counter, not the Host:
    // Host -> Agent -> ToolManager -> guard must not return strongly to Host.
    lifecycle: Arc<std::sync::Mutex<WorkspaceControlLifecycle>>,
}

struct WorkspaceClosingGuard {
    host: Arc<WorkspaceRuntimeHost>,
    active_controls: usize,
    committed: bool,
}

impl WorkspaceClosingGuard {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for WorkspaceClosingGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.host.abort_closing();
        }
    }
}

impl Drop for WorkspaceControlReceipt {
    fn drop(&mut self) {
        let mut lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lifecycle.active = lifecycle.active.saturating_sub(1);
        let root = lifecycle.lifecycle_binding.as_ref().and_then(|binding| {
            binding
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .upgrade()
        });
        drop(lifecycle);
        // This is only progress: the original close authority must still
        // produce its own real receipt before any dependent teardown.
        if let Some(root) = root {
            root.note_progress();
        }
    }
}

/// Workspace-owned execution authorities used by foreground and background
/// turns after focus has moved elsewhere.
pub(crate) struct WorkspaceExecutionRuntime {
    primary_closed: std::sync::atomic::AtomicBool,
    primary_unsettled: std::sync::atomic::AtomicBool,
    primary_agent: crate::agent_handle::AgentHandle,
    pool: Arc<AgentPool>,
    task_runtime: Arc<TaskRuntimeStore>,
    review_integration: Arc<ReviewIntegration>,
    plugin_runtime: Option<Arc<crate::plugin_runtime::PluginRuntimeService>>,
    /// Non-persistent publication state for this owner's Agent control tools.
    /// It lives exactly as long as the execution generation, so a retired or
    /// rebuilt workspace can never reuse another generation's binding.
    control_binding: crate::agent_control::AgentControlBindingSlot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceRuntimeActivity {
    pub workspace_id: WorkspaceId,
    pub execution_loaded: bool,
    pub active_pool_executions: usize,
    pub active_run_drivers: usize,
    pub active_run_driver_receipts: usize,
    pub active_task_runtime_operations: usize,
    pub active_controls: usize,
}

impl WorkspaceRuntimeActivity {
    pub(crate) fn is_idle(&self) -> bool {
        self.active_pool_executions == 0
            && self.active_run_drivers == 0
            && self.active_run_driver_receipts == 0
            && self.active_task_runtime_operations == 0
            && self.active_controls == 0
    }
}

/// Sole process-level owner for loaded workspace hosts.
///
/// Host creation is serialized so concurrent opens of the same workspace
/// cannot build two independent in-process store owners. Loaded hosts remain
/// resident until application shutdown; eviction requires an explicit idle
/// proof and is intentionally deferred.
pub(crate) struct WorkspaceRuntimeRegistry {
    terminal: Option<Arc<crate::terminal::TerminalService>>,
    subagent_depth_defaults: Arc<crate::subagent_policy::SubagentDepthDefaults>,
    lifecycle_retention: WorkspaceLifecycleBinding,
    hosts: Mutex<HashMap<WorkspaceId, Arc<WorkspaceRuntimeHost>>>,
    product_data_io: crate::product_data_io::ProductDataIoService,
    operation_stores: Arc<std::sync::Mutex<Vec<std::sync::Weak<TaskRuntimeStore>>>>,
    operation_admission_open: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    control_acquire_barrier: std::sync::Mutex<Option<WorkspaceControlAcquireTestBarrier>>,
    #[cfg(test)]
    close_barrier: std::sync::Mutex<Option<WorkspaceControlAcquireTestBarrier>>,
}

#[cfg(test)]
struct WorkspaceControlAcquireTestBarrier {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

impl WorkspaceRuntimeResources {
    /// Validate a workspace root and open every file-backed store needed by a
    /// focused workspace generation before any live Agent binding is changed.
    pub(crate) async fn prepare(
        workspace: Workspace,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> anyhow::Result<Self> {
        let flow = product_data_io
            .begin_owned_flow("prepare workspace runtime resources")
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let prepare_product_data_io = flow.service();
        let resources = flow
            .run("prepare workspace SQLite runtime stores", move || {
                let mut workspace = workspace;
                let root = validated_workspace_root(&workspace.root)?;
                WorkspaceLayout::ensure_dirs(&root).map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to prepare workspace layout at {}: {error}",
                        root.display()
                    )
                })?;
                let state_dir = WorkspaceLayout::state_dir(&root);
                #[cfg(test)]
                let tasks_dir = WorkspaceLayout::tasks(&root);
                let identity = super::WorkspaceIoIdentity::workspace(&workspace);
                let database =
                    crate::state::sqlite::open_workspace_database_in(&state_dir, &identity)?;
                let business_runtime_authority =
                    crate::state::business_authority::BusinessRuntimeAuthority::acquire_for_startup(
                        &database,
                        &crate::state::business_schema::business_scope_id(&database),
                    )?;
                let tool_executions = Arc::new(
                    crate::tool_execution::ToolExecutionRepository::from_database(
                        database.clone(),
                    )?,
                );
                tool_executions.recover_running_after_owner_admission()?;
                let artifact_config =
                    crate::infra::tool_output_artifact_config_at(WorkspaceLayout::artifacts(&root));
                tool_executions.register_artifact_config(artifact_config.clone());
                let chat_events = Arc::new(
                    crate::chat_event_log::ChatEventLog::from_database(database.clone())
                        .map_err(anyhow::Error::msg)?,
                );
                let trace_store: Arc<dyn echo_agent::trace::RunStore> = Arc::new(
                    echo_agent::trace::SqliteRunStore::for_database(database.clone())?,
                );
                let conversation_store: Arc<dyn ConversationStore> =
                    Arc::new(SqliteConversationStore::from_database(database.clone())?);
                let runtime_state_store: Arc<dyn RuntimeStateStore> =
                    Arc::new(SqliteRuntimeStateStore::from_database(database.clone())?);
                // Long-term memory KV is a business table on the same owner, not
                // a JSON/file store: memory writes join the workspace database.
                let memory_scope = crate::state::business_schema::business_scope_id(&database);
                let memory_store: Arc<dyn Store> = Arc::new(
                    echo_agent::memory::SqliteMemoryKv::new(database.clone(), memory_scope)
                        .map_err(|error| {
                            anyhow::anyhow!("Failed to prepare workspace memory KV store: {error}")
                        })?,
                );
                let deletion_service = Arc::new(ConversationDeletionService::from_database(
                    database.clone(),
                    prepare_product_data_io,
                )?);
                workspace.root = root;
                workspace.refresh_product_data_generation();
                let verified_application_files =
                    crate::application_backup::VerifiedApplicationBackup::capture_managed_files(
                        &state_dir, &database,
                    )?
                    .map(
                        |backup| -> anyhow::Result<
                            Arc<dyn crate::application_backup::VerifiedApplicationFileResolver>,
                        > {
                            anyhow::ensure!(
                                backup.matches_database(&database)?,
                                "restored application package belongs to another SQLite database"
                            );
                            anyhow::ensure!(
                                backup.scope_id()? == workspace.id.as_str(),
                                "restored application package belongs to another workspace scope"
                            );
                            Ok(backup)
                        },
                    )
                    .transpose()?;
                Ok::<Self, anyhow::Error>(Self {
                    _business_runtime_authority: business_runtime_authority,
                    workspace,
                    state_dir,
                    #[cfg(test)]
                    tasks_dir,
                    conversation_store,
                    runtime_state_store,
                    memory_store,
                    tool_executions,
                    chat_events,
                    trace_store,
                    artifact_config,
                    verified_application_files,
                    deletion_service,
                    business_database: database,
                })
            })
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))??;
        // Aggregate deletion recovery also owns AgentRouter retirement. That
        // authority belongs to AppState, so boot reconciliation runs it after
        // the scoped resources have been published instead of finalizing only
        // the transcript/runtime-state half here.
        flow.settle(None);
        Ok(resources)
    }

    pub(crate) fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub(crate) fn root(&self) -> &Path {
        &self.workspace.root
    }

    pub(crate) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    #[cfg(test)]
    pub(crate) fn tasks_dir(&self) -> &Path {
        &self.tasks_dir
    }

    pub(crate) fn conversation_store(&self) -> Arc<dyn ConversationStore> {
        self.conversation_store.clone()
    }

    pub(crate) fn runtime_state_store(&self) -> Arc<dyn RuntimeStateStore> {
        self.runtime_state_store.clone()
    }

    pub(crate) fn memory_store(&self) -> Arc<dyn Store> {
        self.memory_store.clone()
    }

    pub(crate) fn tool_executions(&self) -> Arc<crate::tool_execution::ToolExecutionRepository> {
        self.tool_executions.clone()
    }

    pub(crate) fn chat_events(&self) -> Arc<crate::chat_event_log::ChatEventLog> {
        self.chat_events.clone()
    }

    pub(crate) fn trace_store(&self) -> Arc<dyn echo_agent::trace::RunStore> {
        self.trace_store.clone()
    }

    pub(crate) fn artifact_config(&self) -> echo_agent::tools::artifact::ToolOutputArtifactConfig {
        self.artifact_config.clone()
    }

    pub(crate) fn verified_application_file_resolver(
        &self,
    ) -> Option<Arc<dyn crate::application_backup::VerifiedApplicationFileResolver>> {
        self.verified_application_files.clone()
    }

    pub(crate) fn business_database(&self) -> echo_agent::sqlite::SqliteDatabase {
        self.business_database.clone()
    }

    pub(crate) fn deletion_service(&self) -> Arc<ConversationDeletionService> {
        self.deletion_service.clone()
    }
}

impl WorkspaceRuntimeHost {
    async fn open_with_operation_stores(
        workspace: Workspace,
        operation_stores: Arc<std::sync::Mutex<Vec<std::sync::Weak<TaskRuntimeStore>>>>,
        operation_admission_open: Arc<std::sync::atomic::AtomicBool>,
        product_data_io: crate::product_data_io::ProductDataIoService,
        lifecycle_retention: WorkspaceLifecycleBinding,
        subagent_depth_defaults: Arc<crate::subagent_policy::SubagentDepthDefaults>,
        terminal: Option<&Arc<crate::terminal::TerminalService>>,
    ) -> anyhow::Result<Arc<Self>> {
        let (execution_root, project_file_system, project_executor): ProjectIoProviders =
            match workspace.project_location() {
                super::ProjectLocation::Local { path } => {
                    let path = tokio::task::spawn_blocking(move || {
                        let path = path.canonicalize()?;
                        if !path.is_dir() {
                            anyhow::bail!("Project location is not a directory");
                        }
                        Ok::<_, anyhow::Error>(path)
                    })
                    .await??;
                    (
                        path,
                        Arc::new(echo_agent::tools::files::LocalFileSystem),
                        Arc::new(echo_agent::sandbox::SandboxManager::local_sandbox()),
                    )
                }
                super::ProjectLocation::Ssh {
                    host,
                    user,
                    port,
                    path,
                } => {
                    let terminal =
                        terminal.ok_or_else(|| anyhow::anyhow!("SSH 项目连接服务不可用"))?;
                    let connection = terminal
                        .project_ssh(workspace.id.as_str())
                        .map_err(anyhow::Error::msg)?;
                    let actual = connection
                        .verify_target_directory(
                            crate::terminal::TerminalTarget::Ssh { host, user, port },
                            path.clone(),
                        )
                        .await
                        .map_err(anyhow::Error::msg)?;
                    let crate::terminal::TerminalTarget::Ssh { host, user, port } =
                        connection.effective_target().map_err(anyhow::Error::msg)?
                    else {
                        anyhow::bail!("SSH effective target is unavailable");
                    };
                    let actual_location = super::ProjectLocation::Ssh {
                        host: host.clone(),
                        user: user.clone(),
                        port: *port,
                        path: actual.clone(),
                    };
                    if workspace.metadata.project_execution_location.as_ref()
                        != Some(&actual_location)
                    {
                        anyhow::bail!("远程主机或目录身份已变化，请重新关联项目");
                    }
                    let (files, executor) = terminal
                        .project_ssh_adapters(workspace.id.as_str(), actual.clone())
                        .map_err(anyhow::Error::msg)?;
                    (PathBuf::from(&actual), files, executor)
                }
            };
        Self::open_with_verified_project(
            workspace,
            operation_stores,
            operation_admission_open,
            product_data_io,
            lifecycle_retention,
            subagent_depth_defaults,
            (execution_root, project_file_system, project_executor),
        )
        .await
    }

    async fn open_with_verified_project(
        workspace: Workspace,
        operation_stores: Arc<std::sync::Mutex<Vec<std::sync::Weak<TaskRuntimeStore>>>>,
        operation_admission_open: Arc<std::sync::atomic::AtomicBool>,
        product_data_io: crate::product_data_io::ProductDataIoService,
        lifecycle_retention: WorkspaceLifecycleBinding,
        subagent_depth_defaults: Arc<crate::subagent_policy::SubagentDepthDefaults>,
        project: ProjectIoProviders,
    ) -> anyhow::Result<Arc<Self>> {
        let (execution_root, project_file_system, project_executor) = project;
        let resources = WorkspaceRuntimeResources::prepare(workspace, product_data_io).await?;
        let workspace = resources.workspace().clone();
        Ok(Arc::new(Self {
            execution_root,
            project_file_system,
            project_executor,
            subagent_depth_defaults,
            workspace: RwLock::new(workspace),
            resources,
            task_runtime: OnceCell::new(),
            execution: OnceCell::new(),
            lifecycle_retention: lifecycle_retention.clone(),
            control_lifecycle: Arc::new(std::sync::Mutex::new(WorkspaceControlLifecycle {
                lifecycle_binding: Some(lifecycle_retention.clone()),
                ..WorkspaceControlLifecycle::default()
            })),
            operation_stores,
            operation_admission_open,
            shutdown_settlement: std::sync::Mutex::new(None),
            #[cfg(test)]
            shutdown_after_operations_barrier: std::sync::Mutex::new(None),
        }))
    }

    pub(crate) async fn workspace(&self) -> Workspace {
        self.workspace.read().await.clone()
    }

    pub(crate) fn id(&self) -> &WorkspaceId {
        &self.resources.workspace().id
    }

    pub(crate) fn root(&self) -> &Path {
        self.resources.root()
    }

    pub(crate) fn resources(&self) -> &WorkspaceRuntimeResources {
        &self.resources
    }

    pub(crate) fn execution_scope(&self) -> WorkspaceExecutionScope {
        WorkspaceExecutionScope::workspace(self.id(), &self.execution_root)
    }

    pub(crate) fn project_file_system(&self) -> Arc<dyn echo_agent::tools::filesystem::FileSystem> {
        self.project_file_system.clone()
    }

    pub(crate) fn project_executor(&self) -> Arc<dyn echo_agent::sandbox::SandboxExecutor> {
        self.project_executor.clone()
    }

    pub(crate) fn workspace_io_identity(&self) -> super::WorkspaceIoIdentity {
        super::WorkspaceIoIdentity::workspace(self.resources.workspace())
    }

    fn acquire_control_lease(self: &Arc<Self>) -> anyhow::Result<WorkspaceControlLease> {
        let mut lifecycle = self
            .control_lifecycle
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace control lifecycle lock is poisoned"))?;
        if lifecycle.closing {
            anyhow::bail!("workspace '{}' runtime is closing", self.id());
        }
        lifecycle.active = lifecycle
            .active
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("workspace control lease counter exhausted"))?;
        drop(lifecycle);
        Ok(WorkspaceControlLease {
            _host: self.clone(),
            _receipt: Arc::new(WorkspaceControlReceipt {
                lifecycle: Arc::clone(&self.control_lifecycle),
            }),
        })
    }

    fn active_control_count(&self) -> anyhow::Result<usize> {
        self.control_lifecycle
            .lock()
            .map(|lifecycle| lifecycle.active)
            .map_err(|_| anyhow::anyhow!("workspace control lifecycle lock is poisoned"))
    }

    fn ensure_open(&self) -> anyhow::Result<()> {
        let lifecycle = self
            .control_lifecycle
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace control lifecycle lock is poisoned"))?;
        if lifecycle.closing {
            anyhow::bail!("workspace '{}' runtime is closing", self.id());
        }
        Ok(())
    }

    fn begin_closing(self: &Arc<Self>) -> anyhow::Result<WorkspaceClosingGuard> {
        let mut lifecycle = self
            .control_lifecycle
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace control lifecycle lock is poisoned"))?;
        if lifecycle.closing {
            anyhow::bail!("workspace '{}' runtime is already closing", self.id());
        }
        lifecycle.closing = true;
        let active_controls = lifecycle.active;
        drop(lifecycle);
        Ok(WorkspaceClosingGuard {
            host: Arc::clone(self),
            active_controls,
            committed: false,
        })
    }

    fn abort_closing(&self) {
        let mut lifecycle = self
            .control_lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lifecycle.closing = false;
    }

    #[cfg(test)]
    fn park_shutdown_after_operations(
        &self,
    ) -> Result<
        (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ),
        String,
    > {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut barrier = self
            .shutdown_after_operations_barrier
            .lock()
            .map_err(|_| "workspace shutdown test barrier is poisoned".to_string())?;
        if barrier.is_some() {
            return Err("workspace shutdown test barrier is already installed".to_string());
        }
        *barrier = Some(WorkspaceControlAcquireTestBarrier {
            entered: entered_tx,
            release: release_rx,
        });
        Ok((entered_rx, release_tx))
    }

    /// Open the host's TaskRuntime authority without constructing AgentPool,
    /// plugin, MCP, or review generations.
    pub(crate) async fn task_runtime(&self) -> anyhow::Result<Arc<TaskRuntimeStore>> {
        let store = self
            .task_runtime
            .get_or_try_init(|| async {
                if !self
                    .operation_admission_open
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    anyhow::bail!("workspace TaskRuntime operation admission is closed");
                }
                // TaskRuntime current state lives in the workspace business
                // database; the file shadow is no longer a production authority.
                let business_database = self.resources.business_database();
                let store = Arc::new(
                    TaskRuntimeStore::open_for_workspace_sqlite(
                        business_database,
                        self.id().to_string(),
                    )?
                    .with_subagent_depth_defaults(self.subagent_depth_defaults.clone()),
                );
                let workspace = self.workspace().await;
                // Product data retains the original local Workspace identity;
                // the tool invocation cwd may instead be a remote project or
                // an isolated checkout and cannot identify this authority.
                store.bind_workspace_io_identity(self.workspace_io_identity())?;
                let execution_location = match workspace.execution_location() {
                    super::ProjectLocation::Local { .. } => super::ProjectLocation::Local {
                        path: self.execution_root.clone(),
                    },
                    location => location,
                };
                store.bind_project_environment(
                    workspace.id.as_str(),
                    execution_location,
                    workspace.metadata.project_root_revision,
                    self.project_file_system.clone(),
                    self.project_executor.clone(),
                )?;
                if let Some(root) = self
                    .lifecycle_retention
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .upgrade()
                {
                    store.bind_lifecycle_retention(&root);
                }
                self.operation_stores
                    .lock()
                    .map_err(|_| {
                        anyhow::anyhow!("workspace TaskRuntime operation registry lock is poisoned")
                    })?
                    .push(Arc::downgrade(&store));
                if !self
                    .operation_admission_open
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    anyhow::bail!("workspace TaskRuntime operation admission closed during open");
                }
                crate::tasks::task_runtime::TaskRunBootReconciler::for_store(&store)
                    .recover_once()
                    .await
                    .map_err(anyhow::Error::msg)?;
                Ok::<Arc<TaskRuntimeStore>, anyhow::Error>(store)
            })
            .await?;
        if let Some(root) = self
            .lifecycle_retention
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .upgrade()
        {
            store.bind_lifecycle_retention(&root);
        }
        Ok(Arc::clone(store))
    }

    /// Lazily build the one execution generation owned by this host.
    ///
    /// `seed_pool` supplies process-safe model/plugin/tool primitives. All
    /// workspace-bearing stores and task tools are replaced by host resources
    /// before the pool can admit its first conversation.
    pub(crate) async fn get_or_open_execution(
        &self,
        seed_pool: &Arc<AgentPool>,
    ) -> anyhow::Result<Arc<WorkspaceExecutionRuntime>> {
        let runtime = self
            .execution
            .get_or_try_init(|| async {
                let task_runtime = self.task_runtime().await?;
                let workspace = self.workspace().await;
                let project_root = Some(self.execution_root.clone());
                let inherited_review = seed_pool
                    .shared_review_integration()
                    .map(|owner| {
                        let generation = owner
                            .lease_generation()
                            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                        Ok::<_, anyhow::Error>((owner, generation))
                    })
                    .transpose()?;
                let (review_integration, review_generation, recover_reviews) = match inherited_review {
                    Some((owner, generation))
                        if generation.matches_workspace_binding(
                            self.resources.state_dir(),
                            workspace.id.as_str(),
                            &workspace.opaque_product_data_generation(),
                        ).map_err(anyhow::Error::msg)? => (owner, generation, false),
                    _ => {
                        let database = self.resources.business_database();
                        let scope = crate::state::business_schema::business_scope_id(&database);
                        let evolution = Arc::new(
                            crate::evolution::sqlite_ops::EvolutionStore::new(database, scope)
                                .map_err(|error| anyhow::anyhow!(error.to_string()))?,
                        );
                        let owner = Arc::new(
                            ReviewIntegration::new_scoped_with_project_root(
                                echo_agent::evolution::ReviewConfig::default(),
                                self.resources.state_dir().to_path_buf(),
                                self.resources.memory_store(),
                                workspace.id.to_string(),
                                workspace.opaque_product_data_generation(),
                                project_root.clone(),
                            )
                            .with_project_file_system(self.project_file_system.clone())
                            .with_evolution_store(evolution),
                        );
                        let generation = owner
                            .lease_generation()
                            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                        (owner, generation, true)
                    }
                };
                // Replaying a reused owner's pending receipt would interrupt
                // a live Review. Bootstrap already recovered this exact owner;
                // even after Host retirement its closed admission stays closed.
                if recover_reviews {
                    for receipt in review_generation
                        .recover_background_reviews()
                        .await
                        .map_err(anyhow::Error::msg)?
                    {
                        tracing::warn!(
                            operation_id = %receipt.operation_id,
                            run_id = %receipt.identity.run_id,
                            result = ?receipt.result,
                            "recovered unfinished workspace Background Review"
                        );
                    }
                }
                let memory_store = review_generation.memory_store();
                let workspace_io_identity = self.workspace_io_identity();
                let (pool, plugin_runtime, _mcp_ownership) = seed_pool
                    .fork_for_workspace(WorkspaceAgentPoolResources {
                        root: self.root().to_path_buf(),
                        execution_root: self.execution_root.clone(),
                        file_system: self.project_file_system.clone(),
                        executor: self.project_executor.clone(),
                        project_root: project_root.clone(),
                        kind: workspace.kind.clone(),
                        conversation_store: self.resources.conversation_store(),
                        state_store: self.resources.runtime_state_store(),
                        memory_store,
                        // A workspace's diagnostic rows use its own business
                        // owner; inheriting the seed pool would route them to
                        // the global database after a workspace switch.
                        run_store: self.resources.trace_store(),
                        chat_events: self.resources.chat_events(),
                        task_runtime_store: task_runtime.clone(),
                        review_integration: review_integration.clone(),
                        execution_scope: self.execution_scope(),
                        workspace_io_identity,
                    })
                    .await?;
                if let Some(root) = self.lifecycle_retention.read().unwrap_or_else(|error| error.into_inner()).upgrade() {
                    pool.bind_lifecycle_retention(&root);
                }
                let primary_agent = pool.primary_agent().await?;
                review_integration.bind_rule_projection_primary(primary_agent.clone());
                review_integration.initialize_rule_promotions().await?;
                let evolution_observer =
                    crate::evolution::evolution_hook_observer(&primary_agent).await;
                review_integration.set_evolution_observer(evolution_observer);
                review_integration.bind_rule_projection_pool(&pool).await?;
                let memory_projection = review_integration.settle_hot_memory_projection().await;
                let publication_error = if memory_projection.status
                    == crate::evolution::review_integration::MemoryProjectionSettlementStatus::Degraded
                {
                    Some(format!(
                        "workspace hot-memory projection failed: {}",
                        memory_projection
                            .error
                            .unwrap_or_else(|| "unknown projection error".to_string())
                    ))
                } else {
                    match review_generation.matches_workspace_binding(
                        self.resources.state_dir(),
                        workspace.id.as_str(),
                        &workspace.opaque_product_data_generation(),
                    ) {
                        Ok(true) => None,
                        Ok(false) => Some("workspace Review identity changed before publication".to_string()),
                        Err(error) => Some(error),
                    }
                };
                drop(review_generation);
                let execution = Arc::new(
                    WorkspaceExecutionRuntime {
                    primary_closed: std::sync::atomic::AtomicBool::new(false),
                    primary_unsettled: std::sync::atomic::AtomicBool::new(false),
                        primary_agent,
                        pool,
                        task_runtime,
                        review_integration,
                        plugin_runtime,
                        control_binding: crate::agent_control::AgentControlBindingSlot::new(),
                    },
                );
                // Shutdown can close a borrowed owner while the pool is being
                // prepared. Never publish that generation or leave its newly
                // constructed pool running after the publication fence fails.
                if let Some(error) = publication_error {
                    return match execution.shutdown().await {
                        Ok(()) => Err(anyhow::Error::msg(error)),
                        Err(cleanup) => Err(anyhow::anyhow!("{error}; workspace preparation cleanup: {cleanup}")),
                    };
                }
                Ok::<Arc<WorkspaceExecutionRuntime>, anyhow::Error>(execution)
            })
            .await?;
        Ok(Arc::clone(runtime))
    }

    pub(crate) async fn refresh_workspace(&self, mut workspace: Workspace) -> anyhow::Result<()> {
        if workspace.id != *self.id() {
            anyhow::bail!(
                "Workspace host identity mismatch: expected {}, received {}",
                self.id(),
                workspace.id
            );
        }
        let root = validated_workspace_root(&workspace.root)?;
        if root != self.root() {
            anyhow::bail!(
                "Workspace '{}' is already loaded from {}; refusing root change to {}",
                self.id(),
                self.root().display(),
                root.display()
            );
        }
        workspace.root = root;
        let current = self.workspace.read().await;
        if workspace.project_location() != current.project_location()
            || workspace.execution_location() != current.execution_location()
            || workspace.metadata.project_root_revision != current.metadata.project_root_revision
        {
            anyhow::bail!(
                "Workspace project location changed; retire the original host before rebuilding"
            );
        }
        drop(current);
        *self.workspace.write().await = workspace;
        Ok(())
    }

    async fn shutdown_runtime_uncached(&self) -> anyhow::Result<()> {
        if let Some(runtime) = self.execution.get() {
            return runtime.shutdown().await;
        }
        let Some(store) = self.task_runtime.get() else {
            return Ok(());
        };
        let mut errors = Vec::new();
        if let Err(error) = store.shutdown_run_drivers().await {
            errors.push(format!("TaskRun drivers: {error}"));
        }
        if let Err(error) = store.shutdown_operations().await {
            errors.push(format!("TaskRuntime operations: {error}"));
        }
        #[cfg(test)]
        {
            let barrier = self
                .shutdown_after_operations_barrier
                .lock()
                .map_err(|_| anyhow::anyhow!("workspace shutdown test barrier is poisoned"))?
                .take();
            if let Some(barrier) = barrier {
                let _ = barrier.entered.send(());
                barrier.release.await.map_err(|_| {
                    anyhow::anyhow!("workspace shutdown test barrier release was dropped")
                })?;
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(errors.join("; ")))
        }
    }

    async fn shutdown_runtime(self: &Arc<Self>) -> anyhow::Result<()> {
        let settlement = {
            let mut owner = self
                .shutdown_settlement
                .lock()
                .map_err(|_| anyhow::anyhow!("workspace shutdown owner lock is poisoned"))?;
            if let Some(settlement) = owner.as_ref() {
                settlement.clone()
            } else {
                let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
                    anyhow::anyhow!(
                        "Tokio runtime is unavailable during workspace shutdown: {error}"
                    )
                })?;
                let host = Arc::clone(self);
                let settlement = async move {
                    match std::panic::AssertUnwindSafe(host.shutdown_runtime_uncached())
                        .catch_unwind()
                        .await
                    {
                        Ok(result) => result.map_err(|error| error.to_string()),
                        Err(_) => Err("workspace runtime shutdown panicked".to_string()),
                    }
                }
                .boxed()
                .shared();
                drop(runtime.spawn(settlement.clone()));
                *owner = Some(settlement.clone());
                settlement
            }
        };
        let result = settlement.await;
        {
            let mut owner = self
                .shutdown_settlement
                .lock()
                .map_err(|_| anyhow::anyhow!("workspace shutdown owner lock is poisoned"))?;
            // The running shared future captures this host. Retain only its
            // settled result so eviction can release the old file authorities.
            *owner = Some(futures::future::ready(result.clone()).boxed().shared());
        }
        result.map_err(anyhow::Error::msg)
    }
}

impl WorkspaceExecutionRuntime {
    pub(crate) fn primary_agent(&self) -> crate::agent_handle::AgentHandle {
        self.primary_agent.clone()
    }

    /// Publication slot for this owner's Agent control-tool binding.
    pub(crate) fn control_binding(&self) -> &crate::agent_control::AgentControlBindingSlot {
        &self.control_binding
    }

    pub(crate) fn pool(&self) -> Arc<AgentPool> {
        Arc::clone(&self.pool)
    }

    pub(crate) fn task_runtime(&self) -> Arc<TaskRuntimeStore> {
        Arc::clone(&self.task_runtime)
    }

    pub(crate) fn review_integration(&self) -> Arc<ReviewIntegration> {
        Arc::clone(&self.review_integration)
    }

    pub(crate) fn plugin_runtime(
        &self,
    ) -> Option<Arc<crate::plugin_runtime::PluginRuntimeService>> {
        self.plugin_runtime.clone()
    }

    pub(crate) fn activity(
        &self,
        workspace_id: WorkspaceId,
        active_controls: usize,
    ) -> anyhow::Result<WorkspaceRuntimeActivity> {
        Ok(WorkspaceRuntimeActivity {
            workspace_id,
            execution_loaded: true,
            active_pool_executions: self.pool.active_execution_count(),
            active_run_drivers: self
                .task_runtime
                .active_run_driver_count()
                .map_err(anyhow::Error::msg)?,
            active_run_driver_receipts: self
                .task_runtime
                .active_run_driver_receipt_count()
                .map_err(anyhow::Error::msg)?,
            active_task_runtime_operations: self.task_runtime.active_operation_count(),
            active_controls,
        })
    }

    async fn shutdown(&self) -> anyhow::Result<()> {
        let mut errors = Vec::new();
        if let Err(error) = self.task_runtime.shutdown_run_drivers().await {
            errors.push(format!("TaskRun drivers: {error}"));
        }
        if let Err(error) = self.task_runtime.shutdown_operations().await {
            errors.push(format!("TaskRuntime operations: {error}"));
        }
        if let Err(error) = self.review_integration.shutdown_background_reviews().await {
            errors.push(format!("memory review: {error}"));
        }
        if let Err(error) = self.pool.shutdown().await {
            errors.push(format!("AgentPool: {error}"));
        }
        self.primary_agent
            .write_async(|agent| {
                Box::pin(async move {
                    for name in ["remember", "recall", "search_memory", "forget"] {
                        agent.remove_tool(name);
                    }
                    agent.context().lock().await.remove_memory_promoter();
                    agent.set_memory_trigger_sink(None);
                    agent.set_skill_load_policy(None);
                    agent.set_skill_mutation_authority(None);
                })
            })
            .await;
        if let Some(plugin_runtime) = self.plugin_runtime.as_ref()
            && let Err(error) = plugin_runtime.shutdown().await
        {
            errors.push(format!("plugin runtime: {error}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(errors.join("; ")))
        }
    }
}

impl WorkspaceRuntimeRegistry {
    pub(crate) fn bind_lifecycle_retention(
        &self,
        root: &Arc<crate::runtime::ApplicationLifecycleRetention>,
    ) {
        *self
            .lifecycle_retention
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Arc::downgrade(root);
        self.product_data_io.bind_lifecycle_retention(root);
        for store in self
            .operation_stores
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter_map(std::sync::Weak::upgrade)
        {
            store.bind_lifecycle_retention(root);
        }
    }

    pub(crate) async fn has_unsettled_owners(&self) -> bool {
        let hosts = self
            .hosts
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        hosts.iter().any(|host| {
            host.task_runtime
                .get()
                .is_some_and(|store| store.has_unsettled_driver_resources())
                || host.execution.get().is_some_and(|runtime| {
                    runtime.pool.has_unsettled_executions()
                        || runtime
                            .primary_unsettled
                            .load(std::sync::atomic::Ordering::Acquire)
                })
        })
    }

    /// Do not enter Host's cached final teardown while an exact original
    /// owner is retained. Visit every host so one uncertainty cannot suppress
    /// another host's real Task/file/pool drain.
    pub(crate) async fn join_known_shutdown(&self) -> Result<(), String> {
        let hosts = self
            .hosts
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut errors = Vec::new();
        for host in hosts {
            if let Some(store) = host.task_runtime.get() {
                if let Err(error) = store.retry_run_settlement_debts().await {
                    errors.push(format!("workspace {} original cleanup: {error}", host.id()));
                }
                if let Err(error) = store.shutdown_run_drivers().await {
                    errors.push(format!("workspace {} TaskRun: {error}", host.id()));
                }
                if let Err(error) = store.shutdown_operations().await {
                    errors.push(format!("workspace {} operations: {error}", host.id()));
                }
            }
            if let Some(runtime) = host.execution.get() {
                if let Err(error) = runtime.pool.join_known_executions().await {
                    errors.push(format!("workspace {} pool: {error}", host.id()));
                }
                let dependent_uncertainty = runtime.task_runtime.has_unsettled_driver_resources()
                    || runtime.pool.has_unsettled_executions();
                if !dependent_uncertainty
                    && !runtime
                        .primary_closed
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    match runtime
                        .primary_agent
                        .read_async(|agent| Box::pin(async move { agent.close().await }))
                        .await
                    {
                        Ok(()) => {
                            runtime
                                .primary_closed
                                .store(true, std::sync::atomic::Ordering::Release);
                            runtime
                                .primary_unsettled
                                .store(false, std::sync::atomic::Ordering::Release);
                        }
                        Err(error) => {
                            runtime
                                .primary_unsettled
                                .store(true, std::sync::atomic::Ordering::Release);
                            errors.push(format!(
                                "workspace {} original Agent close: {error}",
                                host.id()
                            ));
                        }
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::new_with_product_data_io(crate::product_data_io::ProductDataIoService::new())
    }

    pub(crate) fn new_with_product_data_io(
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> Self {
        Self {
            terminal: None,
            subagent_depth_defaults: Arc::new(
                crate::subagent_policy::SubagentDepthDefaults::default(),
            ),
            lifecycle_retention: Arc::new(std::sync::RwLock::new(std::sync::Weak::new())),
            hosts: Mutex::new(HashMap::new()),
            product_data_io,
            operation_stores: Arc::new(std::sync::Mutex::new(Vec::new())),
            operation_admission_open: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            #[cfg(test)]
            control_acquire_barrier: std::sync::Mutex::new(None),
            #[cfg(test)]
            close_barrier: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn with_subagent_depth_defaults(
        mut self,
        defaults: Arc<crate::subagent_policy::SubagentDepthDefaults>,
    ) -> Self {
        self.subagent_depth_defaults = defaults;
        self
    }

    pub(crate) fn with_terminal_service(
        mut self,
        terminal: Arc<crate::terminal::TerminalService>,
    ) -> Self {
        self.terminal = Some(terminal);
        self
    }

    fn product_data_io(&self) -> crate::product_data_io::ProductDataIoService {
        self.product_data_io.clone()
    }

    /// Return the one loaded host for a workspace, opening it on first use.
    /// Background scans must leave an inactive SSH project dormant. A loaded
    /// host still owns its original recovery/settlement debt after disconnect.
    pub(crate) async fn can_open_in_background(&self, workspace: &Workspace) -> bool {
        matches!(
            workspace.project_location(),
            super::ProjectLocation::Local { .. }
        ) || self.loaded_host(&workspace.id).await.is_some()
            || self
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.project_ssh(workspace.id.as_str()).is_ok())
    }

    /// Return the one loaded host for a workspace, opening it on first use.
    pub(crate) async fn get_or_open(
        &self,
        workspace: Workspace,
    ) -> anyhow::Result<Arc<WorkspaceRuntimeHost>> {
        let workspace_id = workspace.id.clone();
        let mut hosts = self.hosts.lock().await;
        if let Some(host) = hosts.get(&workspace_id) {
            host.ensure_open()?;
            host.refresh_workspace(workspace).await?;
            return Ok(Arc::clone(host));
        }

        let host = WorkspaceRuntimeHost::open_with_operation_stores(
            workspace,
            Arc::clone(&self.operation_stores),
            Arc::clone(&self.operation_admission_open),
            self.product_data_io(),
            self.lifecycle_retention.clone(),
            self.subagent_depth_defaults.clone(),
            self.terminal.as_ref(),
        )
        .await?;
        hosts.insert(workspace_id, Arc::clone(&host));
        Ok(host)
    }

    /// 受控测试在真实认证/目录验证边界提供已验证夹具事实；Host和文件store仍由原构造路径创建。
    #[cfg(test)]
    pub(crate) async fn test_bind_verified_project(
        &self,
        workspace: Workspace,
        project: ProjectIoProviders,
    ) -> anyhow::Result<Arc<WorkspaceRuntimeHost>> {
        let mut hosts = self.hosts.lock().await;
        if hosts.contains_key(&workspace.id) {
            anyhow::bail!("fixture must not replace an existing Host");
        }
        let id = workspace.id.clone();
        let host = WorkspaceRuntimeHost::open_with_verified_project(
            workspace,
            self.operation_stores.clone(),
            self.operation_admission_open.clone(),
            self.product_data_io(),
            self.lifecycle_retention.clone(),
            self.subagent_depth_defaults.clone(),
            project,
        )
        .await?;
        hosts.insert(id, host.clone());
        Ok(host)
    }

    /// Return an already loaded host without creating a second runtime owner.
    pub(crate) async fn loaded_host(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Option<Arc<WorkspaceRuntimeHost>> {
        self.hosts.lock().await.get(workspace_id).cloned()
    }

    /// Resolve and pin one host while the registry membership lock is held.
    /// Eviction cannot mark the host Closing between lookup and lease acquire.
    pub(crate) async fn get_or_open_control(
        &self,
        workspace: Workspace,
    ) -> anyhow::Result<(Arc<WorkspaceRuntimeHost>, WorkspaceControlLease)> {
        let workspace_id = workspace.id.clone();
        let mut hosts = self.hosts.lock().await;
        let host = match hosts.get(&workspace_id) {
            Some(host) => {
                host.ensure_open()?;
                host.refresh_workspace(workspace).await?;
                Arc::clone(host)
            }
            None => {
                let host = WorkspaceRuntimeHost::open_with_operation_stores(
                    workspace,
                    Arc::clone(&self.operation_stores),
                    Arc::clone(&self.operation_admission_open),
                    self.product_data_io(),
                    self.lifecycle_retention.clone(),
                    self.subagent_depth_defaults.clone(),
                    self.terminal.as_ref(),
                )
                .await?;
                hosts.insert(workspace_id, Arc::clone(&host));
                host
            }
        };
        let lease = host.acquire_control_lease()?;
        Ok((host, lease))
    }

    /// Pin a focused host only if it is still the exact registered generation.
    pub(crate) async fn acquire_control_for_host(
        &self,
        host: &Arc<WorkspaceRuntimeHost>,
    ) -> anyhow::Result<WorkspaceControlLease> {
        let hosts = self.hosts.lock().await;
        let registered = hosts.get(host.id()).ok_or_else(|| {
            anyhow::anyhow!("workspace '{}' runtime is no longer registered", host.id())
        })?;
        if !Arc::ptr_eq(registered, host) {
            anyhow::bail!("workspace '{}' runtime generation was replaced", host.id());
        }
        #[cfg(test)]
        {
            let barrier = self
                .control_acquire_barrier
                .lock()
                .map_err(|_| anyhow::anyhow!("control acquire test barrier is poisoned"))?
                .take();
            if let Some(barrier) = barrier {
                let _ = barrier.entered.send(());
                barrier.release.await.map_err(|_| {
                    anyhow::anyhow!("control acquire test barrier release was dropped")
                })?;
            }
        }
        host.acquire_control_lease()
    }

    pub(crate) fn begin_task_runtime_operation_shutdown(&self) -> Result<(), String> {
        self.operation_admission_open
            .store(false, std::sync::atomic::Ordering::Release);
        let mut stores = self
            .operation_stores
            .lock()
            .map_err(|_| "workspace TaskRuntime operation registry lock is poisoned".to_string())?;
        let mut failures = Vec::new();
        stores.retain(|store| {
            let Some(store) = store.upgrade() else {
                return false;
            };
            if let Err(error) = store.begin_operation_shutdown() {
                failures.push(format!(
                    "workspace {}: {error}",
                    store.active_workspace_id()
                ));
            }
            true
        });
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    #[cfg(test)]
    pub(crate) fn park_next_control_acquire(
        &self,
    ) -> Result<
        (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ),
        String,
    > {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut barrier = self
            .control_acquire_barrier
            .lock()
            .map_err(|_| "control acquire test barrier is poisoned".to_string())?;
        if barrier.is_some() {
            return Err("control acquire test barrier is already installed".to_string());
        }
        *barrier = Some(WorkspaceControlAcquireTestBarrier {
            entered: entered_tx,
            release: release_rx,
        });
        Ok((entered_rx, release_tx))
    }

    #[cfg(test)]
    fn park_next_close(
        &self,
    ) -> Result<
        (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ),
        String,
    > {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut barrier = self
            .close_barrier
            .lock()
            .map_err(|_| "workspace close test barrier is poisoned".to_string())?;
        if barrier.is_some() {
            return Err("workspace close test barrier is already installed".to_string());
        }
        *barrier = Some(WorkspaceControlAcquireTestBarrier {
            entered: entered_tx,
            release: release_rx,
        });
        Ok((entered_rx, release_tx))
    }

    /// Stable, sorted snapshot of every initialized host generation. The map
    /// lock is released before callers await any runtime publication.
    pub(crate) async fn loaded_execution_runtimes(
        &self,
    ) -> Vec<(WorkspaceId, Arc<WorkspaceExecutionRuntime>)> {
        let hosts = self.hosts.lock().await;
        let mut runtimes = hosts
            .values()
            .filter_map(|host| {
                host.execution
                    .get()
                    .map(|runtime| (host.id().clone(), Arc::clone(runtime)))
            })
            .collect::<Vec<_>>();
        runtimes.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
        runtimes
    }

    /// Resolve the exact TaskRuntime store that owns `run_id` without using the
    /// currently focused workspace. Old workspace generations may continue a
    /// Subagent after focus has moved elsewhere, so focus is never an identity
    /// input for execution-event projection.
    pub(crate) async fn resolve_run_owner(
        &self,
        global_store: Option<Arc<TaskRuntimeStore>>,
        global_tools: Arc<crate::tool_execution::ToolExecutionRepository>,
        global_chat_events: Arc<crate::chat_event_log::ChatEventLog>,
        run_id: &str,
    ) -> anyhow::Result<
        Option<(
            crate::tool_execution_projection::ToolProjectionOwner,
            crate::tasks::task_runtime::TaskRun,
        )>,
    > {
        use crate::tool_execution_projection::ToolProjectionOwner;
        let mut candidates = Vec::new();
        if let Some(store) = global_store {
            candidates.push((store, global_tools, None));
        }
        {
            let hosts = self.hosts.lock().await;
            for host in hosts.values() {
                if let Some(store) = host.task_runtime.get() {
                    if candidates
                        .iter()
                        .any(|(candidate, _, _)| Arc::ptr_eq(candidate, store))
                    {
                        continue;
                    }
                    // Retain the exact host instance, never just its name. An
                    // unrelated closing host need not admit a new control.
                    candidates.push((
                        store.clone(),
                        host.resources().tool_executions(),
                        Some(host.clone()),
                    ));
                }
            }
        }
        let run_id = run_id.to_owned();
        let selected = tokio::task::spawn_blocking(move || {
            type SelectedRunOwner = (
                Arc<TaskRuntimeStore>,
                crate::tasks::task_runtime::TaskRun,
                Arc<crate::tool_execution::ToolExecutionRepository>,
                Option<Arc<WorkspaceRuntimeHost>>,
            );
            let mut selected: Option<SelectedRunOwner> = None;
            for (store, repository, host) in candidates {
                let Some(run) = store
                    .get_run(&run_id)
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?
                else {
                    continue;
                };
                let actual = store.sqlite_database_id().ok_or_else(|| {
                    anyhow::anyhow!("Task projection requires the actual SQLite owner identity")
                })?;
                anyhow::ensure!(
                    actual == repository.database_id()?,
                    "Task store and tool repository have different original databases"
                );
                if let Some((_, previous, _, _)) = selected.as_ref() {
                    anyhow::bail!(
                        "TaskRun '{}' has multiple runtime owners ('{}' and '{}')",
                        run_id,
                        previous.workspace_id,
                        run.workspace_id
                    );
                }
                selected = Some((store, run, repository, host));
            }
            Ok::<_, anyhow::Error>(selected)
        })
        .await
        .map_err(|error| anyhow::anyhow!("TaskRun owner lookup task failed: {error}"))??;
        let Some((store, run, repository, host)) = selected else {
            return Ok(None);
        };
        let owner = if let Some(host) = host {
            // A and StoreA remain retained across this await. This method
            // validates the same Arc under membership lock; replacement B is
            // rejected rather than looked up as a new owner for A's result.
            let lease = self.acquire_control_for_host(&host).await?;
            ToolProjectionOwner::retained(
                repository,
                Some(store),
                host.resources().chat_events(),
                lease,
            )
        } else {
            ToolProjectionOwner::retained(repository, Some(store), global_chat_events, ())
        };
        Ok(Some((owner, run)))
    }

    /// Re-admit a cached address only in its already captured physical owner.
    /// The registry membership lock and original host control are one cut.
    pub(crate) async fn tool_projection_owner(
        &self,
        workspace_id: &str,
        database_id: &str,
    ) -> anyhow::Result<crate::tool_execution_projection::ToolProjectionOwner> {
        let hosts = self.hosts.lock().await;
        let host = hosts
            .get(&WorkspaceId::from_raw(workspace_id.to_owned()))
            .ok_or_else(|| anyhow::anyhow!("original workspace tool owner is not loaded"))?;
        let lease = host.acquire_control_lease()?;
        let repository = host.resources().tool_executions();
        anyhow::ensure!(
            repository.database_id()? == database_id,
            "original tool projection database was replaced"
        );
        Ok(
            crate::tool_execution_projection::ToolProjectionOwner::retained(
                repository,
                host.task_runtime.get().cloned(),
                host.resources().chat_events(),
                lease,
            ),
        )
    }

    /// Pin every initialized workspace execution generation for one global
    /// control mutation. Acquiring leases while holding registry membership
    /// prevents delete/eviction from racing the returned snapshot.
    pub(crate) async fn loaded_execution_controls(
        &self,
    ) -> anyhow::Result<
        Vec<(
            WorkspaceId,
            String,
            Arc<WorkspaceExecutionRuntime>,
            WorkspaceControlLease,
        )>,
    > {
        let hosts = self.hosts.lock().await;
        let mut controls = Vec::new();
        for host in hosts.values() {
            let Some(runtime) = host.execution.get() else {
                continue;
            };
            controls.push((
                host.id().clone(),
                host.workspace().await.opaque_product_data_generation(),
                Arc::clone(runtime),
                host.acquire_control_lease()?,
            ));
        }
        controls.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
        Ok(controls)
    }

    pub(crate) async fn activity_snapshot(&self) -> anyhow::Result<Vec<WorkspaceRuntimeActivity>> {
        let hosts = self.hosts.lock().await;
        let mut activity = Vec::with_capacity(hosts.len());
        for host in hosts.values() {
            match host.execution.get() {
                Some(runtime) => activity
                    .push(runtime.activity(host.id().clone(), host.active_control_count()?)?),
                None => activity.push(WorkspaceRuntimeActivity {
                    workspace_id: host.id().clone(),
                    execution_loaded: false,
                    active_pool_executions: 0,
                    active_run_drivers: 0,
                    active_run_driver_receipts: 0,
                    active_task_runtime_operations: host
                        .task_runtime
                        .get()
                        .map(|store| store.active_operation_count())
                        .unwrap_or(0),
                    active_controls: host.active_control_count()?,
                }),
            }
        }
        activity.sort_by(|left, right| left.workspace_id.as_str().cmp(right.workspace_id.as_str()));
        Ok(activity)
    }

    /// Shut down and remove one loaded host only after its runtime proves idle.
    /// An unloaded workspace needs no runtime settlement and returns `false`.
    pub(crate) async fn shutdown_and_evict_if_idle(
        &self,
        workspace_id: &WorkspaceId,
    ) -> anyhow::Result<bool> {
        let mut hosts = self.hosts.lock().await;
        let Some(host) = hosts.get(workspace_id).cloned() else {
            return Ok(false);
        };
        let closing = host.begin_closing()?;
        #[cfg(test)]
        {
            let barrier = self
                .close_barrier
                .lock()
                .map_err(|_| anyhow::anyhow!("workspace close test barrier is poisoned"))?
                .take();
            if let Some(barrier) = barrier {
                let _ = barrier.entered.send(());
                barrier.release.await.map_err(|_| {
                    anyhow::anyhow!("workspace close test barrier release was dropped")
                })?;
            }
        }
        let active_controls = closing.active_controls;
        let activity_result = match host.execution.get() {
            Some(runtime) => runtime.activity(workspace_id.clone(), active_controls),
            None => Ok(WorkspaceRuntimeActivity {
                workspace_id: workspace_id.clone(),
                execution_loaded: false,
                active_pool_executions: 0,
                active_run_drivers: 0,
                active_run_driver_receipts: 0,
                active_task_runtime_operations: host
                    .task_runtime
                    .get()
                    .map(|store| store.active_operation_count())
                    .unwrap_or(0),
                active_controls,
            }),
        };
        let activity = match activity_result {
            Ok(activity) => activity,
            Err(error) => return Err(error),
        };
        if !activity.is_idle() {
            anyhow::bail!(
                "workspace '{}' is busy (pool executions: {}, run drivers: {}, driver receipts: {}, TaskRuntime operations: {}, controls: {})",
                workspace_id,
                activity.active_pool_executions,
                activity.active_run_drivers,
                activity.active_run_driver_receipts,
                activity.active_task_runtime_operations,
                activity.active_controls
            );
        }
        // Crossing into the owned shutdown settlement is irreversible. Keep
        // the host sealed even when shutdown reports durable cleanup debt;
        // only cancellation before this safe point may reopen admission.
        closing.commit();
        host.shutdown_runtime().await?;
        hosts.remove(workspace_id);
        Ok(true)
    }

    pub(crate) async fn shutdown(&self) -> anyhow::Result<()> {
        let hosts = self
            .hosts
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut errors = Vec::new();
        for host in hosts {
            if let Err(error) = host.shutdown_runtime().await {
                errors.push(format!("workspace {}: {error}", host.id()));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(errors.join("; ")))
        }
    }

    #[cfg(test)]
    async fn host_count(&self) -> usize {
        self.hosts.lock().await.len()
    }
}

fn validated_workspace_root(root: &Path) -> anyhow::Result<PathBuf> {
    let root = root.canonicalize().map_err(|error| {
        anyhow::anyhow!(
            "Workspace root is missing or cannot be resolved ({}): {error}",
            root.display()
        )
    })?;
    if !root.is_dir() {
        anyhow::bail!("Workspace root is not a directory: {}", root.display());
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use echo_agent::memory::NewConversation;
    use echo_agent::testing::MockLlmClient;

    use super::*;
    use crate::agent_handle::AgentHandle;
    use crate::workspace::{WorkspaceId, WorkspaceKind, WorkspaceMetadata};

    fn seed_fork_services(
        root: &std::path::Path,
    ) -> Result<
        (
            Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
            crate::product_data_io::ProductDataIoService,
        ),
        String,
    > {
        let io = crate::product_data_io::ProductDataIoService::new();
        let events = Arc::new(
            crate::chat_event_log::ChatEventLog::open(
                root.join("seed-chat-events"),
                crate::chat_event_log::ChatEventRetention::default(),
            )
            .map_err(|error| error.to_string())?,
        );
        let cells = crate::tasks::task_runtime::command_cells::CommandCellRuntimeService::new(
            Arc::new(echo_agent::sandbox::SandboxManager::local_sandbox()),
            events,
            io.clone(),
        )?;
        Ok((cells, io))
    }

    fn workspace(name: &str, root: PathBuf) -> Workspace {
        Workspace {
            id: WorkspaceId::from_name(name),
            name: name.to_string(),
            root: root.clone(),
            project_root: None,
            kind: WorkspaceKind::General,
            metadata: WorkspaceMetadata::new(crate::workspace::ProjectLocation::Local {
                path: root.clone(),
            }),
            product_data_generation: String::new(),
            created_at: Utc::now(),
            last_active: Utc::now(),
        }
    }

    #[derive(Default, serde::Serialize)]
    struct WorkspaceToolProjectionObservation {
        events: Vec<serde_json::Value>,
        updates: Vec<crate::tool_execution::ToolExecutionSummary>,
        errors: Vec<String>,
    }

    struct WorkspaceToolProjectionSink {
        projector: crate::tool_execution_projection::ToolExecutionProjector,
        workspace: String,
        observed: Arc<std::sync::Mutex<WorkspaceToolProjectionObservation>>,
    }

    struct WorkspaceToolScopeSink;
    impl crate::chat_driver::ChatSink for WorkspaceToolScopeSink {
        fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
            true
        }
    }

    const WORKSPACE_BACKUP_CHILD: &str =
        "workspace::runtime::tests::workspace_tool_trace_backup_child";
    const WORKSPACE_BACKUP_MODE: &str = "ECHO_WORKSPACE_BACKUP_CHILD_MODE";
    const WORKSPACE_BACKUP_MANIFEST: &str = "ECHO_WORKSPACE_BACKUP_CHILD_MANIFEST";

    #[derive(serde::Serialize, serde::Deserialize)]
    struct WorkspaceBackupManifest {
        source_database: PathBuf,
        source_state_dir: PathBuf,
        backup: PathBuf,
        product_generation: String,
        database_id: String,
        detail_ref: String,
        output_sha256: String,
        result_sha256: String,
        trace_run_id: String,
        trace_event_count: u64,
    }

    fn payload_sha256(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    }

    async fn workspace_backup_child(mode: &str, manifest: &Path) -> anyhow::Result<()> {
        let mode = mode.to_owned();
        let manifest = manifest.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let executable=std::env::current_exe()?;
            let output=std::process::Command::new(&executable)
                .args(["--exact",WORKSPACE_BACKUP_CHILD,"--ignored","--nocapture","--test-threads=1"])
                .env(WORKSPACE_BACKUP_MODE,&mode).env(WORKSPACE_BACKUP_MANIFEST,&manifest)
                .env("EKO_DATA_DIR",manifest.parent().ok_or_else(||anyhow::anyhow!("manifest parent absent"))?.join("child-user-data"))
                .output()?;
            let root=manifest.parent().ok_or_else(||anyhow::anyhow!("manifest parent absent"))?;
            std::fs::write(root.join(format!("{mode}.stdout")),&output.stdout)?;
            std::fs::write(root.join(format!("{mode}.stderr")),&output.stderr)?;
            std::fs::write(root.join(format!("{mode}.receipt.json")),serde_json::to_vec_pretty(&serde_json::json!({
                "executable":executable,"sha256":payload_sha256(&std::fs::read(&executable)?),"selector":WORKSPACE_BACKUP_CHILD,"mode":mode,
                "status_code":output.status.code(),"success":output.status.success(),"child_armed":true,
            }))?)?;
            // Preserve the child's original bytes outside this TempDir through
            // the parent's raw log; each mode remains an independently armed test.
            println!("WORKSPACE_BACKUP_CHILD_ORIGINAL:{}", serde_json::to_string(&serde_json::json!({
                "executable": executable, "sha256": payload_sha256(&std::fs::read(&executable)?),
                "selector": WORKSPACE_BACKUP_CHILD, "mode": mode,
                "status_code": output.status.code(), "success": output.status.success(),
                "stdout_hex": hex::encode(&output.stdout), "stderr_hex": hex::encode(&output.stderr),
                "manifest_hex": hex::encode(std::fs::read(&manifest)?),
            }))?);
            anyhow::ensure!(output.status.success(),"workspace backup child {mode} failed: {}\n{}",String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
            anyhow::ensure!(String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed; 0 failed;"),
                "workspace backup child {mode} did not execute its exact nonzero test");
            Ok::<(),anyhow::Error>(())
        }).await??;
        Ok(())
    }

    /// The normal parent below invokes this exact helper in an isolated process.
    #[tokio::test]
    #[ignore = "由workspace备份父用例显式设置manifest并在独立子进程运行"]
    async fn workspace_tool_trace_backup_child() -> anyhow::Result<()> {
        use echo_agent::trace::{RunStore, SqliteRunStore};
        let mode = std::env::var(WORKSPACE_BACKUP_MODE)?;
        let manifest: WorkspaceBackupManifest = serde_json::from_slice(&std::fs::read(
            std::env::var_os(WORKSPACE_BACKUP_MANIFEST)
                .ok_or_else(|| anyhow::anyhow!("workspace backup manifest is absent"))?,
        )?)?;
        if mode == "live-owner" || mode == "released-owner" {
            let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
                &manifest.source_database,
                &manifest.product_generation,
                "a",
            )?;
            let authority =
                crate::state::business_authority::BusinessRuntimeAuthority::acquire(&database, "a");
            if mode == "live-owner" {
                let error = authority.err().ok_or_else(|| {
                    anyhow::anyhow!("second process acquired the live workspace producer lease")
                })?;
                anyhow::ensure!(
                    error.to_string().contains("already owned"),
                    "unexpected producer admission failure: {error}"
                );
            } else {
                drop(authority?);
            }
            return Ok(());
        }
        anyhow::ensure!(mode == "backup-read", "unknown workspace backup child mode");
        assert!(
            !manifest.source_database.exists(),
            "source A database is still available to the cold reader"
        );
        assert!(
            !manifest.source_state_dir.exists(),
            "source A state root is still available to the cold reader"
        );
        // The first open validates the complete snapshot using a read-only
        // SQLite connection, before any domain reader is constructed.
        let inspection = echo_agent::sqlite::SqliteBackupReceipt::inspect(&manifest.backup)?;
        assert_eq!(inspection.database_id, manifest.database_id);
        assert_eq!(inspection.workspace_id.as_deref(), Some("a"));
        let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
            &manifest.backup,
            &manifest.product_generation,
            "a",
        )?;
        let tools =
            crate::tool_execution::ToolExecutionRepository::from_database(database.clone())?;
        tools.validate_detail_binding(
            "a",
            "owner-conversation",
            &manifest.database_id,
            &manifest.detail_ref,
        )?;
        let display = tools.display_manifest("a", &manifest.detail_ref)?;
        assert!(display.result.is_some());
        let canonical = tools.detail_manifest("a", &manifest.detail_ref)?;
        let result = canonical
            .result
            .ok_or_else(|| anyhow::anyhow!("backup lacks canonical tool result"))?;
        assert!(
            result.artifact.is_none(),
            "this workspace fixture qualifies only inline database payloads"
        );
        assert_eq!(
            payload_sha256(result.output.as_bytes()),
            manifest.output_sha256
        );
        assert_eq!(
            payload_sha256(&echo_agent::utils::canonical_json::canonical_json_bytes(
                &result
            )?),
            manifest.result_sha256
        );
        let mut cursor = None;
        let mut output = String::new();
        loop {
            let page = tools.read_output("a", &manifest.detail_ref, cursor.as_deref(), 4)?;
            assert!(
                page.chunks
                    .iter()
                    .map(|chunk| chunk.text.len())
                    .sum::<usize>()
                    <= 4
            );
            for chunk in page.chunks {
                output.push_str(&chunk.text);
            }
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            cursor = Some(
                page.next_cursor
                    .ok_or_else(|| anyhow::anyhow!("tool page lost continuation"))?,
            );
        }
        assert_eq!(payload_sha256(output.as_bytes()), manifest.output_sha256);
        let traces = SqliteRunStore::for_database(database)?;
        let header = traces
            .load_trace_header(&manifest.trace_run_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("backup lacks selected trace"))?;
        assert_eq!(header.snapshot.event_count, manifest.trace_event_count);
        let mut cursor = None;
        let mut count = 0u64;
        loop {
            let page = traces
                .read_event_page(&header.snapshot, cursor.as_deref(), 1, 1024)
                .await?;
            assert!(page.items.len() <= 1);
            for item in page.items {
                let bytes = if let Some(json) = item.canonical_json {
                    json.into_bytes()
                } else {
                    let mut bytes = Vec::new();
                    let mut offset = 0;
                    loop {
                        let part = traces
                            .read_event_content(&item.content_ref, offset, 1024)
                            .await?;
                        assert!(part.bytes.len() <= 1024);
                        bytes.extend(part.bytes);
                        if part.complete {
                            assert!(part.next_offset.is_none());
                            break;
                        }
                        offset = part
                            .next_offset
                            .ok_or_else(|| anyhow::anyhow!("trace range lost continuation"))?;
                    }
                    bytes
                };
                assert_eq!(payload_sha256(&bytes), item.content_ref.sha256);
                let _: echo_agent::trace::RunEvent = serde_json::from_slice(&bytes)?;
                count += 1;
            }
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            cursor = Some(
                page.next_cursor
                    .ok_or_else(|| anyhow::anyhow!("trace page lost continuation"))?,
            );
        }
        assert_eq!(count, manifest.trace_event_count);
        assert_eq!(
            u64::try_from(
                traces
                    .load(&manifest.trace_run_id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("full trace capability missing"))?
                    .events
                    .len()
            )?,
            count
        );
        Ok(())
    }

    #[async_trait::async_trait]
    impl echo_agent::runtime::EventSink for WorkspaceToolProjectionSink {
        async fn on_event(
            &self,
            event: echo_agent::agent::EventEnvelope,
        ) -> echo_agent::error::Result<echo_agent::runtime::SinkControl> {
            use echo_agent::agent::AgentEvent;
            let safe = |text: &str| echo_agent::utils::retention::redact_secrets(text);
            let payload = match &event.payload {
                AgentEvent::ExecutionStatus(status) => {
                    serde_json::json!({"kind":"execution_status","execution_id":status.execution_id,"sequence":status.sequence.to_string(),"phase":status.phase,"status":status.status,"adapter_generated":status.adapter_generated,"reason":status.reason.as_deref().map(safe)})
                }
                AgentEvent::ToolCall {
                    call_id,
                    invocation,
                } => {
                    serde_json::json!({"kind":"tool_call","call_id":call_id,"requested_name":invocation.requested_name,"name":invocation.name,
                    "requested_path":invocation.requested_args.get("path").and_then(serde_json::Value::as_str),"effective_path":invocation.args.get("path").and_then(serde_json::Value::as_str),
                    "requested_args_sha256":payload_sha256(&echo_agent::utils::canonical_json::canonical_json_bytes(&invocation.requested_args).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?),
                    "args_sha256":payload_sha256(&echo_agent::utils::canonical_json::canonical_json_bytes(&invocation.args).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?)})
                }
                AgentEvent::ToolResult {
                    call_id,
                    name,
                    result,
                } => {
                    serde_json::json!({"kind":"tool_result","call_id":call_id,"name":name,"success":result.success,"failure":result.failure.as_ref().map(|failure|safe(&format!("{failure:?}"))),"error":result.error.as_deref().map(safe),"output_bytes":result.output.len(),"output_sha256":payload_sha256(result.output.as_bytes())})
                }
                AgentEvent::LlmUsage {
                    model,
                    prompt_tokens,
                    completion_tokens,
                    usage_reported,
                    observation,
                    ..
                } => {
                    serde_json::json!({"kind":"llm_usage","model":model,"prompt_tokens":prompt_tokens,"completion_tokens":completion_tokens,"usage_reported":usage_reported,"observation":observation.as_ref().map(|value|safe(&format!("{value:?}")))})
                }
                AgentEvent::Error {
                    source,
                    message,
                    failure,
                } => {
                    serde_json::json!({"kind":"error","source":source,"message":safe(message),"failure":safe(&format!("{failure:?}"))})
                }
                other => {
                    serde_json::json!({"kind":"other","discriminant":format!("{:?}",std::mem::discriminant(other))})
                }
            };
            self.observed.lock().unwrap_or_else(|error|error.into_inner()).events.push(serde_json::json!({"sequence":event.sequence.to_string(),"envelope_execution_id":event.execution_id,"conversation_id":event.conversation_id,"message_id":event.message_id,"turn_id":event.turn_id,"payload":payload}));
            let projected = self.projector.project_agent_event(
                &self.workspace,
                &event.payload,
                Some("owner-conversation"),
                "owner-root",
                "owner-turn",
            );
            match &projected {
                Ok(updates) => self
                    .observed
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .updates
                    .extend(updates.iter().map(|update| update.summary.clone())),
                Err(error) => self
                    .observed
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .errors
                    .push(safe(&error.to_string())),
            }
            projected.map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(echo_agent::runtime::SinkControl::Continue)
        }
    }

    #[tokio::test]
    async fn workspace_agent_tool_and_trace_are_readable_from_only_its_consistent_backup()
    -> anyhow::Result<()> {
        use echo_agent::trace::{RunStore, SqliteRunStore};
        let temp = tempfile::tempdir()?;
        let global_database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
            temp.path().join("global.sqlite"),
            "global-generation",
            "global",
        )?;
        let global_tools =
            crate::tool_execution::ToolExecutionRepository::from_database(global_database.clone())?;
        let primary = echo_agent::agent::ReactAgentBuilder::new()
            .llm_client(Arc::new(MockLlmClient::new()))
            .with_run_store(Arc::new(SqliteRunStore::for_database(
                global_database.clone(),
            )?))
            .system_prompt("workspace tool ownership seed")
            .build()?;
        let seed_io = crate::product_data_io::ProductDataIoService::new();
        let seed_cells = crate::tasks::task_runtime::command_cells::CommandCellRuntimeService::new(
            Arc::new(echo_agent::sandbox::SandboxManager::local_sandbox()),
            Arc::new(crate::chat_event_log::ChatEventLog::from_database(
                global_database.clone(),
            )?),
            seed_io.clone(),
        )
        .map_err(anyhow::Error::msg)?;
        let seed = Arc::new(
            AgentPool::new_for_test(AgentHandle::new(primary), None, None, 4, false)
                .await
                .with_workspace_fork_services_for_test(seed_cells.clone(), seed_io.clone())?,
        );
        let root_a = temp.path().join("a");
        let root_b = temp.path().join("b");
        std::fs::create_dir_all(&root_a)?;
        std::fs::create_dir_all(&root_b)?;
        let input = root_a.join("owned.txt");
        std::fs::write(&input, "原工作区工具正文🙂")?;
        let mock = Arc::new(
            MockLlmClient::new()
                // Pooled Echo Agents classify through this same transport
                // before ReAct. The owned Critic also consumes its JSON reply
                // from this transport after the final answer candidate.
                .with_response(r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#)
                .then_tool_call(
                    "original-call",
                    "read_file",
                    serde_json::json!({"path":input}).to_string(),
                )
                .with_response("done")
                .with_response(
                    r#"{"score":9.0,"passed":true,"feedback":"The requested local file was read.","suggestions":[]}"#,
                ),
        );
        seed.set_llm_client_override_for_test(mock.clone()).await;
        let registry = WorkspaceRuntimeRegistry::new();
        let host_a = registry.get_or_open(workspace("a", root_a)).await?;
        let host_b = registry.get_or_open(workspace("b", root_b)).await?;
        let execution = host_a.get_or_open_execution(&seed).await?;
        let model_after_host =
            serde_json::json!({"calls":mock.call_count(),"remaining":mock.remaining()});
        let lease = execution.pool().acquire("owner-conversation").await?;
        let agent = lease.agent();
        let model_after_acquire =
            serde_json::json!({"calls":mock.call_count(),"remaining":mock.remaining()});
        let expected_client: Arc<dyn echo_agent::llm::LlmClient> = mock.clone();
        let agent_configuration=agent.read(|agent|serde_json::json!({"tool_names":agent.tool_names(),"working_dir":agent.working_dir(),"mock_client_is_exact":agent.llm_client().is_some_and(|client|Arc::ptr_eq(client,&expected_client)),"model":agent.llm_client().map(|client|client.model_name().to_owned())})).await;
        let observed = Arc::new(std::sync::Mutex::new(
            WorkspaceToolProjectionObservation::default(),
        ));
        let sink = WorkspaceToolProjectionSink {
            projector: crate::tool_execution_projection::ToolExecutionProjector::new(
                host_a.resources().tool_executions(),
                None,
            ),
            workspace: "a".into(),
            observed: observed.clone(),
        };
        let task_runtime = host_a.task_runtime().await?;
        let _source_lifetime = task_runtime.test_resource_scope();
        let resources = Arc::new(crate::chat_resources::ChatResources {
            execution_scope: host_a.execution_scope(),
            workspace_io_receipt: None,
            pool: Some(execution.pool()),
            store: Some(task_runtime),
            sink: Arc::new(WorkspaceToolScopeSink),
            webhook_emitter: None,
            conv_id: Some("owner-conversation".into()),
            root_message_id: "owner-root".into(),
            attachments: Vec::new(),
            cancel: echo_agent::agent::CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let resource_guards = {
            let control = registry.acquire_control_for_host(&host_a).await?;
            let project = crate::state::ScopedProjectResources {
                host: host_a.clone(),
                workspace: host_a.workspace().await,
                working_dir: host_a.execution_scope().root().to_path_buf(),
                files: host_a.project_file_system(),
                executor: host_a.project_executor(),
                lifetime: control.io_lifetime(),
            };
            project.resource_guards()
        };
        let driven = agent
            .read_async(move |agent| {
                Box::pin(async move {
                    let identity =
                        echo_agent::agent::EventIdentity::new("owner-stream", "owner-turn")?
                            .with_conversation_id("owner-conversation")?
                            .with_message_id("owner-root")?
                            .with_execution_id("owner-execution")?;
                    let tool_execution_scope =
                        crate::chat_resources::ChatToolExecutionScope::capture_root(
                            resources,
                            identity.clone(),
                        )
                        .map_err(echo_agent::error::ReactError::Other)?;
                    let request =
                        echo_agent::runtime::TurnRequest::new(identity, "read the local fixture")
                            .mode(echo_agent::runtime::TurnMode::Execute)
                            .invocation(echo_agent::agent::AgentInvocationContext {
                                tool_execution_scope: Some(tool_execution_scope),
                                resource_guards,
                                runtime: Some(echo_agent::tools::ExternalRunContext {
                                    conversation_id: Some("owner-conversation".into()),
                                    turn_id: Some("owner-turn".into()),
                                    message_id: Some("owner-root".into()),
                                    execution_id: Some("owner-execution".into()),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            });
                    echo_agent::runtime::AgentTurnDriver
                        .drive(agent, request, &sink)
                        .await
                })
            })
            .await;
        let tools = host_a.resources().tool_executions();
        let small_summaries = tools.checked_summaries_for_conversation("a", "owner-conversation");
        let request_shapes=mock.all_calls().iter().map(|messages|messages.iter().map(|message|serde_json::json!({"role":format!("{:?}",message.role),"content_bytes":message.content.as_text_ref().map(str::len)})).collect::<Vec<_>>()).collect::<Vec<_>>();
        let receipt = driven
            .as_ref()
            .map(|value| echo_agent::utils::retention::redact_secrets(&format!("{value:?}")))
            .map_err(|error| echo_agent::utils::retention::redact_secrets(&format!("{error:?}")));
        let diagnostic = serde_json::json!({"schema":"workspace-tool-projection-diagnostic-v1","after_host":model_after_host,"after_acquire":model_after_acquire,"agent":agent_configuration,
            "model_calls":mock.call_count(),"model_remaining":mock.remaining(),"request_tool_counts":mock.all_tool_counts(),"request_shapes":request_shapes,"receipt":receipt,
            "sink":&*observed.lock().unwrap_or_else(|error|error.into_inner()),"database_id":tools.database_id()?,"query":{"workspace_id":"a","conversation_id":"owner-conversation","owner_message_id":"owner-root","call_id":"original-call"},
            "all_small_summaries":small_summaries.as_ref().map_err(|error|error.to_string())});
        eprintln!(
            "WORKSPACE_TOOL_PROJECTION_DIAGNOSTIC:{}",
            serde_json::to_string(&diagnostic)?
        );
        let receipt = driven?;
        anyhow::ensure!(
            matches!(
                &receipt.outcome,
                echo_agent::runtime::TurnOutcome::Completed
            ),
            "normal Agent turn did not complete: {receipt:?}"
        );
        small_summaries?;

        let summary = tools
            .checked_summary_for(
                "a",
                &crate::tool_execution::ToolExecutionOwner::Chat {
                    message_id: "owner-root".into(),
                },
                "original-call",
            )?
            .ok_or_else(|| {
                anyhow::anyhow!("normal Agent tool did not reach its workspace projection")
            })?;
        assert_eq!(
            summary.database_id,
            host_a.resources().business_database().database_id()
        );
        assert!(summary.status != crate::tool_execution::ToolExecutionStatus::Running);
        assert!(
            global_tools
                .checked_summaries_for_conversation("a", "owner-conversation")?
                .is_empty()
        );
        assert!(
            host_b
                .resources()
                .tool_executions()
                .checked_summaries_for_conversation("a", "owner-conversation")?
                .is_empty()
        );
        let canonical = tools.detail_manifest("a", &summary.detail_ref)?;
        assert!(
            canonical
                .result
                .as_ref()
                .is_some_and(|result| result.success && result.output.contains("原工作区工具正文"))
        );
        let canonical_result = canonical
            .result
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("normal tool result is absent"))?;
        assert!(canonical_result.artifact.is_none());
        let output_sha256 = payload_sha256(canonical_result.output.as_bytes());
        let result_sha256 = payload_sha256(
            &echo_agent::utils::canonical_json::canonical_json_bytes(canonical_result)?,
        );
        let traces = SqliteRunStore::for_database(host_a.resources().business_database())?
            .list_all(10)
            .await?;
        assert!(
            !traces.is_empty(),
            "normal Agent trace missed its workspace owner"
        );
        assert!(
            SqliteRunStore::for_database(global_database)?
                .list_all(10)
                .await?
                .is_empty()
        );
        let path = temp.path().join("only-a-backup.sqlite");
        let database = host_a.resources().business_database();
        tokio::task::spawn_blocking(move || database.backup_to(path)).await??;
        let backup = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
            temp.path().join("only-a-backup.sqlite"),
            host_a.workspace_io_identity().host_generation(),
            "a",
        )?;
        let backup_tools =
            crate::tool_execution::ToolExecutionRepository::from_database(backup.clone())?;
        let restored = backup_tools.detail_manifest("a", &summary.detail_ref)?;
        assert_eq!(
            serde_json::to_value(canonical)?,
            serde_json::to_value(restored)?
        );
        let trace_store = SqliteRunStore::for_database(backup)?;
        let selected = trace_store
            .load_trace_header(&traces[0].run_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("trace absent from workspace backup"))?;
        assert!(
            trace_store
                .read_event_page(&selected.snapshot, None, 1, 1024)
                .await?
                .items
                .len()
                <= 1
        );
        assert!(trace_store.load(&traces[0].run_id).await?.is_some());
        let manifest = WorkspaceBackupManifest {
            source_database: host_a.resources().business_database().path().to_path_buf(),
            source_state_dir: host_a.resources().state_dir().to_path_buf(),
            backup: temp.path().join("only-a-backup.sqlite"),
            product_generation: host_a.workspace_io_identity().host_generation().to_owned(),
            database_id: summary.database_id,
            detail_ref: summary.detail_ref,
            output_sha256,
            result_sha256,
            trace_run_id: traces[0].run_id.clone(),
            trace_event_count: selected.snapshot.event_count,
        };
        let manifest_path = temp.path().join("workspace-backup-manifest.json");
        std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;
        workspace_backup_child("live-owner", &manifest_path).await?;
        drop(agent);
        drop(lease);
        drop(tools);
        drop(execution);
        let workspace_id = host_a.id().clone();
        assert!(registry.shutdown_and_evict_if_idle(&workspace_id).await?);
        drop(host_a);
        workspace_backup_child("released-owner", &manifest_path).await?;
        let preserved = manifest
            .source_state_dir
            .with_file_name("state-source-preserved");
        std::fs::rename(&manifest.source_state_dir, &preserved)?;
        assert!(preserved.exists());
        workspace_backup_child("backup-read", &manifest_path).await?;
        seed_cells.shutdown().await.map_err(anyhow::Error::msg)?;
        seed_io.join_shutdown().await.map_err(anyhow::Error::msg)?;
        Ok(())
    }

    #[tokio::test]
    async fn prepare_rejects_missing_and_non_directory_roots() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let file = temp.path().join("workspace-file");
        std::fs::write(&file, "not a directory").map_err(|error| error.to_string())?;

        assert!(
            WorkspaceRuntimeResources::prepare(
                workspace("missing", temp.path().join("missing")),
                crate::product_data_io::ProductDataIoService::new(),
            )
            .await
            .is_err()
        );
        assert!(
            WorkspaceRuntimeResources::prepare(
                workspace("file", file),
                crate::product_data_io::ProductDataIoService::new(),
            )
            .await
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn prepare_builds_canonical_workspace_layout() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;

        let resources = WorkspaceRuntimeResources::prepare(
            workspace("alpha", root.clone()),
            crate::product_data_io::ProductDataIoService::new(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let canonical_root = root.canonicalize().map_err(|error| error.to_string())?;

        assert_eq!(resources.root(), canonical_root);
        assert_eq!(
            resources.state_dir(),
            WorkspaceLayout::state_dir(&canonical_root)
        );
        assert!(WorkspaceLayout::sessions(&canonical_root).is_dir());
        assert_eq!(
            resources.tasks_dir(),
            WorkspaceLayout::tasks(&canonical_root)
        );
        assert!(WorkspaceLayout::conversations(&canonical_root).is_dir());
        assert!(WorkspaceLayout::memory(&canonical_root).is_dir());
        Ok(())
    }

    #[tokio::test]
    async fn task_runtime_recovery_does_not_eagerly_load_execution_generation() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("lazy-runtime");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let registry = WorkspaceRuntimeRegistry::new();
        let host = registry
            .get_or_open(workspace("lazy", root))
            .await
            .map_err(|error| error.to_string())?;

        let first = host
            .task_runtime()
            .await
            .map_err(|error| error.to_string())?;
        let second = host
            .task_runtime()
            .await
            .map_err(|error| error.to_string())?;
        assert!(Arc::ptr_eq(&first, &second));
        assert!(host.execution.get().is_none());
        assert_eq!(first.active_workspace_id(), "lazy");
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn caller_abort_keeps_workspace_busy_until_taskruntime_operation_settles()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("operation-barrier");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let registry = WorkspaceRuntimeRegistry::new();
        let host = registry
            .get_or_open(workspace("operation-barrier", root))
            .await
            .map_err(|error| error.to_string())?;
        let workspace_id = host.id().clone();
        let store = host
            .task_runtime()
            .await
            .map_err(|error| error.to_string())?;
        let operation = crate::tasks::task_runtime::TaskRuntimeOperation::new(store.clone());
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let caller = tokio::spawn(async move {
            operation
                .run_owned("workspace teardown barrier", move || {
                    let _ = entered_tx.send(());
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .map_err(|error| {
                            crate::tasks::task_runtime::StoreError::InvalidPlan(error.to_string())
                        })?;
                    Ok(())
                })
                .await
        });
        entered_rx
            .await
            .map_err(|_| "TaskRuntime operation did not enter".to_string())?;
        caller.abort();
        let _ = caller.await;

        let error = registry
            .shutdown_and_evict_if_idle(&workspace_id)
            .await
            .err()
            .ok_or_else(|| "workspace teardown crossed an active operation".to_string())?;
        if !error.to_string().contains("TaskRuntime operations: 1") {
            return Err(format!("unexpected workspace busy receipt: {error}"));
        }
        release_tx
            .send(())
            .map_err(|error| format!("failed to release TaskRuntime operation: {error}"))?;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while store.active_operation_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "TaskRuntime operation did not settle".to_string())?;
        if !registry
            .shutdown_and_evict_if_idle(&workspace_id)
            .await
            .map_err(|error| error.to_string())?
        {
            return Err("settled workspace host was not evicted".to_string());
        }
        Ok(())
    }

    #[tokio::test]
    async fn independent_resources_do_not_share_conversations() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root_a = temp.path().join("a");
        let root_b = temp.path().join("b");
        std::fs::create_dir_all(&root_a).map_err(|error| error.to_string())?;
        std::fs::create_dir_all(&root_b).map_err(|error| error.to_string())?;

        let resources_a = WorkspaceRuntimeResources::prepare(
            workspace("a", root_a),
            crate::product_data_io::ProductDataIoService::new(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let resources_b = WorkspaceRuntimeResources::prepare(
            workspace("b", root_b),
            crate::product_data_io::ProductDataIoService::new(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let conversation_id = "shared-conversation-id";
        resources_a
            .conversation_store()
            .ensure_conversation(NewConversation {
                conversation_id: conversation_id.to_string(),
                user_id: "default".to_string(),
                agent_type: None,
                title: Some("Workspace A".to_string()),
            })
            .await
            .map_err(|error| error.to_string())?;

        assert!(
            resources_a
                .conversation_store()
                .get_conversation(conversation_id)
                .await
                .map_err(|error| error.to_string())?
                .is_some()
        );
        assert!(
            resources_b
                .conversation_store()
                .get_conversation(conversation_id)
                .await
                .map_err(|error| error.to_string())?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn two_hosts_own_independent_concurrent_execution_runtimes() -> Result<(), String> {
        let process_cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root_a = temp.path().join("a");
        let root_b = temp.path().join("b");
        std::fs::create_dir_all(&root_a).map_err(|error| error.to_string())?;
        std::fs::create_dir_all(&root_b).map_err(|error| error.to_string())?;
        let canonical_a = root_a.canonicalize().map_err(|error| error.to_string())?;
        let canonical_b = root_b.canonicalize().map_err(|error| error.to_string())?;

        let primary = echo_agent::agent::ReactAgentBuilder::new()
            .llm_client(Arc::new(MockLlmClient::new()))
            .system_prompt("workspace runtime seed")
            .build()
            .map_err(|error| error.to_string())?;
        let (seed_cells, seed_io) = seed_fork_services(temp.path())?;
        let seed = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(
                AgentHandle::new(primary),
                None,
                None,
                4,
                false,
            )
            .await
            .with_workspace_fork_services_for_test(seed_cells.clone(), seed_io.clone())
            .map_err(|error| error.to_string())?,
        );
        let registry = WorkspaceRuntimeRegistry::new();
        let host_a = registry
            .get_or_open(workspace("a", root_a))
            .await
            .map_err(|error| error.to_string())?;
        let host_b = registry
            .get_or_open(workspace("b", root_b))
            .await
            .map_err(|error| error.to_string())?;

        let (runtime_a, runtime_b) = tokio::try_join!(
            host_a.get_or_open_execution(&seed),
            host_b.get_or_open_execution(&seed)
        )
        .map_err(|error| error.to_string())?;
        assert!(!Arc::ptr_eq(&runtime_a, &runtime_b));
        assert!(!Arc::ptr_eq(&runtime_a.pool(), &runtime_b.pool()));
        let review_a = runtime_a.review_integration();
        let review_b = runtime_b.review_integration();
        assert!(
            review_a.hot_memory_projection_source().snapshot().is_some(),
            "workspace A must publish hot memory before execution admission"
        );
        assert!(
            review_b.hot_memory_projection_source().snapshot().is_some(),
            "workspace B must publish hot memory before execution admission"
        );
        assert!(!Arc::ptr_eq(
            &review_a.hot_memory_projection_source(),
            &review_b.hot_memory_projection_source(),
        ));
        assert_eq!(runtime_a.task_runtime().active_workspace_id(), "a");
        assert_eq!(runtime_b.task_runtime().active_workspace_id(), "b");
        assert_eq!(
            runtime_a.task_runtime().active_shadow_root(),
            WorkspaceLayout::tasks(&canonical_a)
        );
        assert_eq!(
            runtime_b.task_runtime().active_shadow_root(),
            WorkspaceLayout::tasks(&canonical_b)
        );

        let pool_a = runtime_a.pool();
        let pool_b = runtime_b.pool();
        let (lease_a, lease_b) = tokio::try_join!(
            pool_a.acquire("same-conversation"),
            pool_b.acquire("same-conversation")
        )
        .map_err(|error| error.to_string())?;
        let agent_a = lease_a.agent();
        let agent_b = lease_b.agent();
        assert!(!Arc::ptr_eq(agent_a.inner(), agent_b.inner()));

        let working_dir_a = agent_a.read(|agent| agent.working_dir()).await;
        let working_dir_b = agent_b.read(|agent| agent.working_dir()).await;
        assert_eq!(working_dir_a.as_deref(), Some(canonical_a.as_path()));
        assert_eq!(working_dir_b.as_deref(), Some(canonical_b.as_path()));

        let tools_a = agent_a.read(|agent| agent.tool_names()).await;
        let tools_b = agent_b.read(|agent| agent.tool_names()).await;
        // 两个真实host装配相同的普通工作/运行/目标能力；Framework默认
        // 内存图工具也必须物理退役，不能只从当前可见列表隐藏。
        for expected in [
            "todo_update",
            "todo_list",
            "agent_tool",
            "check_run_status",
            "cancel_run",
        ] {
            assert!(
                tools_a.iter().any(|name| name == expected),
                "workspace A lost retained tool {expected}"
            );
            assert!(
                tools_b.iter().any(|name| name == expected),
                "workspace B lost retained tool {expected}"
            );
        }
        for retired in [
            "goal_check",
            "goal_complete",
            "task_create",
            "task_update",
            "task_list",
            "task_execute",
            "create_complex_task",
        ] {
            assert!(
                !tools_a.iter().any(|name| name == retired),
                "workspace A retained graph tool {retired}"
            );
            assert!(
                !tools_b.iter().any(|name| name == retired),
                "workspace B retained graph tool {retired}"
            );
        }
        let tool_manager_a = agent_a.read(|agent| agent.tool_manager().clone()).await;
        let tool_manager_b = agent_b.read(|agent| agent.tool_manager().clone()).await;
        assert!(!Arc::ptr_eq(&tool_manager_a, &tool_manager_b));

        let artifacts_a = agent_a
            .read(|agent| agent.tool_output_artifacts())
            .await
            .ok_or_else(|| "workspace A artifact config missing".to_string())?;
        let artifacts_b = agent_b
            .read(|agent| agent.tool_output_artifacts())
            .await
            .ok_or_else(|| "workspace B artifact config missing".to_string())?;
        assert!(artifacts_a.root_dir.starts_with(&canonical_a));
        assert!(artifacts_b.root_dir.starts_with(&canonical_b));
        assert_eq!(
            std::env::current_dir().map_err(|error| error.to_string())?,
            process_cwd
        );
        seed_cells.shutdown().await?;
        seed_io.join_shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn workspace_host_preserves_closed_seed_review_owner_after_retirement()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("shared-review");
        std::fs::create_dir_all(&root)?;
        let root = root.canonicalize()?;
        let workspace = workspace("shared-review", root.clone());
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let review = Arc::new(ReviewIntegration::new_scoped_with_project_root(
            echo_agent::evolution::ReviewConfig::default(),
            WorkspaceLayout::state_dir(&root),
            store.clone(),
            workspace.id.to_string(),
            workspace.opaque_product_data_generation(),
            None,
        ));
        let primary = echo_agent::agent::ReactAgentBuilder::new()
            .llm_client(Arc::new(MockLlmClient::new()))
            .store(store.clone())
            .system_prompt("shared review seed")
            .build()?;
        let (seed_cells, seed_io) = seed_fork_services(temp.path()).map_err(anyhow::Error::msg)?;
        let seed = Arc::new(
            AgentPool::new_for_test(
                AgentHandle::new(primary),
                Some(review.clone()),
                Some(store.clone()),
                2,
                false,
            )
            .await
            .with_workspace_fork_services_for_test(seed_cells.clone(), seed_io.clone())?,
        );
        let registry = WorkspaceRuntimeRegistry::new();
        let host = registry.get_or_open(workspace.clone()).await?;
        let execution = host.get_or_open_execution(&seed).await?;
        assert!(Arc::ptr_eq(&review, &execution.review_integration()));
        let installed = execution
            .primary_agent()
            .read(|agent| agent.store().cloned())
            .await
            .ok_or_else(|| anyhow::anyhow!("workspace memory store is missing"))?;
        assert!(Arc::ptr_eq(&store, &installed));
        assert!(registry.shutdown_and_evict_if_idle(&workspace.id).await?);
        drop(execution);
        drop(host);

        let host = registry.get_or_open(workspace).await?;
        let error = host
            .get_or_open_execution(&seed)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("Host reopening bypassed closed Review admission"))?;
        assert!(error.to_string().contains("Review owner is closed"));
        assert!(
            host.execution.get().is_none(),
            "closed Review owner published an Agent"
        );
        let shared_review = seed
            .shared_review_integration()
            .ok_or_else(|| anyhow::anyhow!("seed lost its shared Review owner"))?;
        assert!(Arc::ptr_eq(&review, &shared_review));
        let reviewer = echo_agent::evolution::BackgroundReviewer::new(
            echo_agent::evolution::BackgroundReviewConfig::default(),
            Arc::new(MockLlmClient::new()),
            None,
            None,
        );
        let result = shared_review
            .lease_generation()
            .map_err(anyhow::Error::from)?
            .track_background_review(reviewer.review_by_run_id("after-retirement"))
            .await;
        assert!(
            result.is_err(),
            "Host reopening must not bypass closed Review admission"
        );
        registry.shutdown().await?;
        seed.shutdown().await.map_err(anyhow::Error::msg)?;
        seed_cells.shutdown().await.map_err(anyhow::Error::msg)?;
        seed_io.join_shutdown().await.map_err(anyhow::Error::msg)?;
        Ok(())
    }

    #[tokio::test]
    async fn workspace_host_evicts_only_after_execution_is_idle() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("evict");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let primary = echo_agent::agent::ReactAgentBuilder::new()
            .llm_client(Arc::new(MockLlmClient::new()))
            .system_prompt("workspace eviction seed")
            .build()
            .map_err(|error| error.to_string())?;
        let (seed_cells, seed_io) = seed_fork_services(temp.path())?;
        let seed = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(
                AgentHandle::new(primary),
                None,
                None,
                2,
                false,
            )
            .await
            .with_workspace_fork_services_for_test(seed_cells.clone(), seed_io.clone())
            .map_err(|error| error.to_string())?,
        );
        let registry = WorkspaceRuntimeRegistry::new();
        let workspace = workspace("evict", root);
        let host = registry
            .get_or_open(workspace.clone())
            .await
            .map_err(|error| error.to_string())?;
        let runtime = host
            .get_or_open_execution(&seed)
            .await
            .map_err(|error| error.to_string())?;
        let lease = runtime
            .pool()
            .acquire("conversation")
            .await
            .map_err(|error| error.to_string())?;

        assert!(
            registry
                .shutdown_and_evict_if_idle(&workspace.id)
                .await
                .is_err()
        );
        assert_eq!(registry.host_count().await, 1);

        drop(lease);
        assert!(
            registry
                .shutdown_and_evict_if_idle(&workspace.id)
                .await
                .map_err(|error| error.to_string())?
        );
        assert_eq!(registry.host_count().await, 0);
        seed_cells.shutdown().await?;
        seed_io.join_shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn degraded_workspace_shutdown_stays_sealed_and_replays_its_debt() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("degraded-eviction");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let registry = WorkspaceRuntimeRegistry::new();
        let workspace = workspace("degraded", root);
        let host = registry
            .get_or_open(workspace.clone())
            .await
            .map_err(|error| error.to_string())?;
        let store = host
            .task_runtime()
            .await
            .map_err(|error| error.to_string())?;
        let operation = crate::tasks::task_runtime::TaskRuntimeOperation::new(store);
        let debt = crate::tasks::task_runtime::StoreError::InvalidPlan(
            "terminal projection debt".to_string(),
        );
        operation.record_lifecycle_debt("degraded workspace fixture", &debt);

        let first = registry
            .shutdown_and_evict_if_idle(&workspace.id)
            .await
            .err()
            .map(|error| error.to_string())
            .ok_or_else(|| "degraded workspace shutdown unexpectedly succeeded".to_string())?;
        assert!(first.contains("terminal projection debt"));
        assert_eq!(registry.host_count().await, 1);
        assert!(registry.get_or_open(workspace.clone()).await.is_err());

        let replay = host
            .shutdown_runtime()
            .await
            .err()
            .map(|error| error.to_string())
            .ok_or_else(|| "cached degraded settlement was lost".to_string())?;
        assert!(replay.contains("terminal projection debt"));
        assert!(
            registry
                .shutdown_and_evict_if_idle(&workspace.id)
                .await
                .is_err()
        );
        assert_eq!(registry.host_count().await, 1);
        Ok(())
    }

    #[tokio::test]
    async fn eviction_caller_drop_cannot_cancel_or_erase_shutdown_debt() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("caller-drop-eviction");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let registry = Arc::new(WorkspaceRuntimeRegistry::new());
        let workspace = workspace("caller-drop", root);
        let host = registry
            .get_or_open(workspace.clone())
            .await
            .map_err(|error| error.to_string())?;
        let store = host
            .task_runtime()
            .await
            .map_err(|error| error.to_string())?;
        let operation = crate::tasks::task_runtime::TaskRuntimeOperation::new(store);
        let debt = crate::tasks::task_runtime::StoreError::InvalidPlan(
            "caller-drop terminal debt".to_string(),
        );
        operation.record_lifecycle_debt("caller-drop workspace fixture", &debt);
        let (entered, release) = host.park_shutdown_after_operations()?;

        let eviction_registry = registry.clone();
        let workspace_id = workspace.id.clone();
        let eviction = tokio::spawn(async move {
            eviction_registry
                .shutdown_and_evict_if_idle(&workspace_id)
                .await
        });
        entered.await.map_err(|_| {
            "workspace shutdown never reached its post-operation barrier".to_string()
        })?;
        eviction.abort();
        let eviction_result = eviction.await;
        if !eviction_result.is_err_and(|error| error.is_cancelled()) {
            return Err("workspace eviction caller was not cancelled".to_string());
        }
        release
            .send(())
            .map_err(|_| "failed to release workspace shutdown owner".to_string())?;

        let replay = host
            .shutdown_runtime()
            .await
            .err()
            .map(|error| error.to_string())
            .ok_or_else(|| "caller-drop shutdown debt was lost".to_string())?;
        assert!(replay.contains("caller-drop terminal debt"));
        assert!(registry.get_or_open(workspace.clone()).await.is_err());
        assert_eq!(registry.host_count().await, 1);
        Ok(())
    }

    #[tokio::test]
    async fn three_hosts_converge_mcp_generations_without_sharing_activity_or_tools()
    -> Result<(), String> {
        let process_cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let primary = echo_agent::agent::ReactAgentBuilder::new()
            .llm_client(Arc::new(MockLlmClient::new()))
            .system_prompt("workspace generation seed")
            .build()
            .map_err(|error| error.to_string())?;
        let (seed_cells, seed_io) = seed_fork_services(temp.path())?;
        let seed = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(
                AgentHandle::new(primary),
                None,
                None,
                4,
                false,
            )
            .await
            .with_workspace_fork_services_for_test(seed_cells.clone(), seed_io.clone())
            .map_err(|error| error.to_string())?,
        );
        let registry = WorkspaceRuntimeRegistry::new();
        let mut runtimes = Vec::new();
        for position in 0..3 {
            let name = format!("workspace-{position}");
            let root = temp.path().join(&name);
            std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
            let host = registry
                .get_or_open(workspace(&name, root))
                .await
                .map_err(|error| error.to_string())?;
            runtimes.push(
                host.get_or_open_execution(&seed)
                    .await
                    .map_err(|error| error.to_string())?,
            );
        }

        let mcp = Arc::new(crate::mcp_config_runtime::McpConfigRuntime::new(
            temp.path().join("mcp.json"),
            Default::default(),
        ));
        let ownerships = runtimes
            .iter()
            .map(|_| crate::mcp_config_runtime::McpNameOwnershipRegistry::new(Vec::<String>::new()))
            .collect::<Vec<_>>();
        let mut final_name = String::new();
        for generation in 1..=24 {
            final_name = format!("fixture-{generation}");
            let mut candidate = echo_agent::mcp::McpConfigFile::default();
            candidate.mcp_servers.insert(
                final_name.clone(),
                echo_agent::mcp::McpServerEntry {
                    command: Some("fixture-command".to_string()),
                    disabled: true,
                    ..Default::default()
                },
            );
            let targets = runtimes
                .iter()
                .zip(ownerships.iter())
                .map(|(runtime, ownership)| {
                    crate::mcp_config_runtime::McpReconcileTarget::new(
                        runtime.primary_agent(),
                        Arc::clone(ownership),
                        Some(runtime.pool()),
                    )
                })
                .collect();
            let committed = mcp
                .replace_and_reconcile(targets, candidate)
                .await
                .map_err(|error| error.to_string())?;
            assert_eq!(committed, generation);
        }

        let expected =
            serde_json::to_value(mcp.snapshot().await).map_err(|error| error.to_string())?;
        let mut tool_managers = Vec::new();
        for (runtime, ownership) in runtimes.iter().zip(&ownerships) {
            let snapshot = runtime
                .pool()
                .mcp_config_snapshot_for_test()
                .await
                .ok_or_else(|| "workspace MCP snapshot missing".to_string())?;
            assert_eq!(
                serde_json::to_value(snapshot).map_err(|error| error.to_string())?,
                expected
            );
            assert!(ownership.is_user_owned(&final_name).await);
            tool_managers.push(
                runtime
                    .primary_agent()
                    .read(|agent| agent.tool_manager().clone())
                    .await,
            );
        }
        for (position, left) in tool_managers.iter().enumerate() {
            for right in tool_managers.iter().skip(position.saturating_add(1)) {
                assert!(!Arc::ptr_eq(left, right));
            }
        }

        let mut leases = Vec::new();
        for (position, runtime) in runtimes.iter().enumerate() {
            leases.push(
                runtime
                    .pool()
                    .acquire(&format!("conversation-{position}"))
                    .await
                    .map_err(|error| error.to_string())?,
            );
        }
        let active = registry
            .activity_snapshot()
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(active.len(), 3);
        assert!(active.iter().all(|activity| {
            activity.execution_loaded
                && activity.active_pool_executions == 1
                && activity.active_run_drivers == 0
                && activity.active_run_driver_receipts == 0
        }));
        drop(leases);
        let idle = registry
            .activity_snapshot()
            .await
            .map_err(|error| error.to_string())?;
        assert!(idle.iter().all(WorkspaceRuntimeActivity::is_idle));
        assert_eq!(
            std::env::current_dir().map_err(|error| error.to_string())?,
            process_cwd
        );
        mcp.shutdown().await;
        seed_cells.shutdown().await?;
        seed_io.join_shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn control_receipt_retains_retirement_counter_without_host_backedge() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("control-no-host-backedge");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let registry = WorkspaceRuntimeRegistry::new();
        let host = registry
            .get_or_open(workspace("control-no-host-backedge", root))
            .await
            .map_err(|error| error.to_string())?;
        let original_host = Arc::downgrade(&host);
        let counter = Arc::clone(&host.control_lifecycle);
        let lease = host
            .acquire_control_lease()
            .map_err(|error| error.to_string())?;
        let opaque = lease.io_lifetime();
        let second_observer = opaque.clone();
        assert_eq!(counter.lock().map_err(|error| error.to_string())?.active, 1);

        // The application root owns the Host; an opaque invocation lifetime
        // must not keep the Host/Agent/ToolManager graph alive in return.
        drop(registry);
        drop(host);
        assert!(
            original_host.upgrade().is_some(),
            "the full caller still owns Host capability"
        );
        drop(lease);
        assert!(original_host.upgrade().is_none());
        assert_eq!(counter.lock().map_err(|error| error.to_string())?.active, 1);
        drop(opaque);
        assert_eq!(counter.lock().map_err(|error| error.to_string())?.active, 1);
        drop(second_observer);
        assert_eq!(counter.lock().map_err(|error| error.to_string())?.active, 0);
        Ok(())
    }

    #[tokio::test]
    async fn control_lease_blocks_host_eviction_until_last_clone_drops() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("control-lease");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let registry = WorkspaceRuntimeRegistry::new();
        let workspace = workspace("control-lease", root);
        let workspace_id = workspace.id.clone();
        let host = registry
            .get_or_open(workspace)
            .await
            .map_err(|error| error.to_string())?;
        let lease = registry
            .acquire_control_for_host(&host)
            .await
            .map_err(|error| error.to_string())?;
        let lease_clone = lease.clone();

        assert!(
            registry
                .shutdown_and_evict_if_idle(&workspace_id)
                .await
                .is_err_and(|error| error.to_string().contains("controls: 1"))
        );
        drop(lease);
        assert!(
            registry
                .shutdown_and_evict_if_idle(&workspace_id)
                .await
                .is_err()
        );
        drop(lease_clone);
        assert!(
            registry
                .shutdown_and_evict_if_idle(&workspace_id)
                .await
                .map_err(|error| error.to_string())?
        );
        assert!(
            registry
                .acquire_control_for_host(&host)
                .await
                .is_err_and(|error| error.to_string().contains("no longer registered"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn registry_serializes_control_pin_before_eviction_closing() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("control-race");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let registry = Arc::new(WorkspaceRuntimeRegistry::new());
        let workspace = workspace("control-race", root);
        let workspace_id = workspace.id.clone();
        let host = registry
            .get_or_open(workspace)
            .await
            .map_err(|error| error.to_string())?;
        let (entered, release) = registry.park_next_control_acquire()?;
        let acquire_registry = Arc::clone(&registry);
        let acquire_host = Arc::clone(&host);
        let acquire = tokio::spawn(async move {
            acquire_registry
                .acquire_control_for_host(&acquire_host)
                .await
        });
        entered
            .await
            .map_err(|_| "control acquire did not reach test barrier".to_string())?;

        let delete_registry = Arc::clone(&registry);
        let delete_workspace_id = workspace_id.clone();
        let delete = tokio::spawn(async move {
            delete_registry
                .shutdown_and_evict_if_idle(&delete_workspace_id)
                .await
        });
        tokio::task::yield_now().await;
        assert!(!delete.is_finished());

        release
            .send(())
            .map_err(|_| "control acquire release receiver was dropped".to_string())?;
        let lease = acquire
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(
            delete
                .await
                .map_err(|error| error.to_string())?
                .is_err_and(|error| error.to_string().contains("controls: 1"))
        );
        drop(lease);
        assert!(
            registry
                .shutdown_and_evict_if_idle(&workspace_id)
                .await
                .map_err(|error| error.to_string())?
        );
        Ok(())
    }

    #[tokio::test]
    async fn aborted_close_future_reopens_host_lifecycle() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("abort-close");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let registry = Arc::new(WorkspaceRuntimeRegistry::new());
        let workspace = workspace("abort-close", root);
        let workspace_id = workspace.id.clone();
        let host = registry
            .get_or_open(workspace)
            .await
            .map_err(|error| error.to_string())?;
        let (entered, release) = registry.park_next_close()?;
        let closing_registry = Arc::clone(&registry);
        let closing_workspace_id = workspace_id.clone();
        let closing = tokio::spawn(async move {
            closing_registry
                .shutdown_and_evict_if_idle(&closing_workspace_id)
                .await
        });
        entered
            .await
            .map_err(|_| "close did not reach test barrier".to_string())?;
        closing.abort();
        let _ = closing.await;
        assert!(release.send(()).is_err());

        let lease = registry
            .acquire_control_for_host(&host)
            .await
            .map_err(|error| error.to_string())?;
        drop(lease);
        assert!(
            registry
                .shutdown_and_evict_if_idle(&workspace_id)
                .await
                .map_err(|error| error.to_string())?
        );
        Ok(())
    }

    #[tokio::test]
    async fn registry_reuses_one_host_and_refreshes_workspace_metadata() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let registry = WorkspaceRuntimeRegistry::new();

        let first = registry
            .get_or_open(workspace("alpha", root.clone()))
            .await
            .map_err(|error| error.to_string())?;
        let mut updated = workspace("alpha", root.clone());
        updated.metadata.description = Some("updated display metadata".to_string());
        let second = registry
            .get_or_open(updated.clone())
            .await
            .map_err(|error| error.to_string())?;

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(registry.host_count().await, 1);
        assert_eq!(
            second.workspace().await.metadata.description,
            updated.metadata.description
        );
        let project = temp.path().join("project");
        updated.project_root = Some(project.clone());
        updated.metadata.project_location =
            crate::workspace::ProjectLocation::Local { path: project };
        assert!(registry.get_or_open(updated).await.is_err());
        assert_eq!(
            second.execution_root,
            root.canonicalize().map_err(|error| error.to_string())?
        );
        Ok(())
    }

    #[tokio::test]
    async fn registry_rejects_a_loaded_identity_at_another_root() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let first_root = temp.path().join("first");
        let second_root = temp.path().join("second");
        std::fs::create_dir_all(&first_root).map_err(|error| error.to_string())?;
        std::fs::create_dir_all(&second_root).map_err(|error| error.to_string())?;
        let registry = WorkspaceRuntimeRegistry::new();

        registry
            .get_or_open(workspace("alpha", first_root))
            .await
            .map_err(|error| error.to_string())?;
        let error = registry
            .get_or_open(workspace("alpha", second_root))
            .await
            .err()
            .ok_or_else(|| "root drift should be rejected".to_string())?;

        assert!(error.to_string().contains("refusing root change"));
        assert_eq!(registry.host_count().await, 1);
        Ok(())
    }

    #[tokio::test]
    async fn preparing_a_workspace_publishes_no_file_business_persistence() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("no-file-workspace");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let workspace = workspace("no-file-workspace", root.clone());
        let resources = WorkspaceRuntimeResources::prepare(
            workspace,
            crate::product_data_io::ProductDataIoService::new(),
        )
        .await
        .map_err(|error| error.to_string())?;

        // The business database is the only durable product authority created by
        // preparing a workspace: memory KV, runtime state and conversation state
        // share it. A reopened data root must not contain a JSONL/journal file.
        let database_path = resources.state_dir().join("state.sqlite");
        assert!(
            database_path.is_file(),
            "workspace business database was not created at {}",
            database_path.display()
        );
        let mut offenders = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(directory) = stack.pop() {
            let entries = std::fs::read_dir(&directory).map_err(|error| error.to_string())?;
            for entry in entries {
                let path = entry.map_err(|error| error.to_string())?.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                if name.ends_with(".jsonl")
                    || name == "store.json"
                    || name == "plan.json"
                    || name == "run-state.json"
                    || name == "history-cursor.json"
                {
                    offenders.push(path);
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "workspace preparation created file business persistence: {offenders:?}"
        );
        Ok(())
    }
}
