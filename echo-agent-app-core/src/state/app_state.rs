/// 全局应用状态
///
/// 按功能域拆分为子状态，通过 `Arc<AppState>` 共享。
pub struct AppState {
    /// 连接管理（Agent 句柄）
    pub connection: ConnectionState,
    /// 配置（应用 / Web / 安全 / 沙箱 / 权限）
    pub config: ConfigState,
    /// 会话状态（工具 / 取消 / 限速）
    pub session: SessionState,
    /// 插件（MCP）
    pub plugins: PluginState,
    /// 持久化存储
    pub storage: StorageState,
    /// 历史记录（审计 / 工作流）
    pub history: HistoryState,
    /// 调度器（定时任务）
    pub scheduler: SchedulerState,
    /// 后台任务系统
    pub tasks: TaskState,
    /// Webhook 事件回调
    pub webhook: WebhookState,
    /// Run diagnostics product projection state.
    pub observability: ObservabilityState,
    /// 工作区管理
    pub workspace: WorkspaceState,
    /// Skills Hub（本地技能市场）
    pub skills_hub: Arc<RwLock<crate::skills_hub::SkillsHub>>,
    /// Sole product authority for extension mutations across every surface.
    pub extension_control: Arc<crate::extension_control::ExtensionControlService>,
    /// Sole EKO authority for direct-user per-tool visibility choices.
    pub tool_control: Arc<crate::tool_control::ToolControlService>,
    /// Shared memory review integration for GUI/IPC paths that write real memory.
    pub review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
    /// Process-level shared plugin runtime (P0-4). `None` until bootstrap
    /// completes the primary agent; populated via
    /// [`Self::with_plugin_runtime`].
    pub(crate) plugin_runtime: Option<Arc<crate::plugin_runtime::PluginRuntimeService>>,
    /// Sole acknowledged hook/config watcher lifecycle handle.
    pub config_watcher: Option<Arc<crate::config_watcher::ConfigWatcherHandle>>,
    /// Application-owned command-cell runtime shared by every Agent surface.
    pub command_cell_runtime:
        Option<Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>>,
    /// Interactive terminal authority shared by GUI, TUI, CLI, and channels.
    pub terminal: Arc<crate::terminal::TerminalService>,
    /// Durable cross-workspace conversation inbox authority.
    pub agent_router: Arc<crate::agent_router::AgentRouter>,
    /// Delivery wake callback shared by global and workspace Agent control
    /// tools after the AppState Arc has been published.
    agent_control_wake: Arc<std::sync::OnceLock<crate::agent_control::DeliveryWake>>,
    /// Application operations (spawn/resume/handoff) for the agent control
    /// plane. Set once on the first Arc-backed registration; the shared
    /// ToolManager then exposes them to every pooled conversation Agent.
    agent_control_ops: Arc<std::sync::OnceLock<Arc<dyn crate::agent_control::AgentControlAppOps>>>,
    /// Publication state for the global Agent's control tools. Workspace
    /// owners keep an equivalent slot inside their execution runtime.
    agent_control_binding: crate::agent_control::AgentControlBindingSlot,
    /// Owned lifetime for asynchronous inbox consumers.
    pub agent_deliveries: Arc<crate::agent_router::AgentDeliverySupervisor>,
    /// Product projections that must be retired before workspace metadata can
    /// be released and the same identity recreated.
    workspace_delete_hook: Option<Arc<dyn WorkspaceDeleteHook>>,
    #[cfg(test)]
    side_snapshot_barrier: tokio::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    // Last to drop: ordinary product stores close before this producer admission.
    _business_runtime_authority: crate::state::business_authority::BusinessRuntimeAuthority,
}

impl AppState {
    pub fn models(self: &Arc<Self>) -> ModelConfigService<'_> {
        ModelConfigService::new(self)
    }
    pub fn conversations(&self) -> ConversationService<'_> {
        ConversationService::new(self)
    }
    pub fn agent_directory(&self) -> AgentDirectory<'_> {
        AgentDirectory::new(self)
    }
    pub fn agent_delivery(self: &Arc<Self>) -> AgentDeliveryService<'_> {
        AgentDeliveryService::new(self)
    }
    pub fn workspace_service(self: &Arc<Self>) -> WorkspaceService<'_> {
        WorkspaceService::new(self)
    }
    pub fn task_runtime_service(&self) -> TaskRuntimeService<'_> {
        TaskRuntimeService::new(self)
    }
    pub fn tool_settings(&self) -> ToolSettings<'_> {
        ToolSettings::new(self)
    }
    pub fn extensions(&self) -> ExtensionAccess<'_> {
        ExtensionAccess::new(self)
    }

    /// 作用域访问的借用切片；只读原持有，不新建状态或注册表。
    pub fn workspace_access(&self) -> WorkspaceAccess<'_> {
        WorkspaceAccess::new(self)
    }

    /// 从共享的 Agent 和 HITL Dispatcher 创建状态（用于双模式）
    #[allow(clippy::too_many_arguments)]
    pub fn from_shared(
        agent: AgentHandle,
        model_consumers: Option<crate::infra::AgentModelConsumers>,
        hitl_dispatcher: Arc<crate::hitl::HitlDispatcher>,
        conversation_store: Option<Arc<dyn ConversationStore>>,
        runtime_state_store: Option<Arc<dyn RuntimeStateStore>>,
        app_config: crate::config::EkoConfig,
        mcp_config_runtime: Arc<crate::mcp_config_runtime::McpConfigRuntime>,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> anyhow::Result<Self> {
        crate::state::composition::AppStateComposition::compose(
            crate::state::composition::AppStateSharedInputs {
                agent,
                model_consumers,
                hitl_dispatcher,
                conversation_store,
                runtime_state_store,
                app_config,
                mcp_config_runtime,
                product_data_io,
            },
        )
    }

    /// Record the non-persistent model generation selected during bootstrap.
    pub fn with_active_model_id(mut self, active_model_id: impl Into<String>) -> Self {
        *self.config.active_model_id.get_mut() = active_model_id.into();
        self
    }

    /// Bind config persistence to the source selected during bootstrap.
    pub fn with_config_path(mut self, path: std::path::PathBuf) -> Self {
        self.config.config_path = path;
        self
    }

    /// Attach the shared review integration created during runtime bootstrap.
    pub fn with_review_integration(
        mut self,
        review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
    ) -> Self {
        self.review_integration = review_integration;
        self
    }

    /// Attach the prompt-module report captured during runtime bootstrap.
    pub fn with_prompt_assembly(
        mut self,
        prompt_assembly: crate::project::prompt::PromptAssembly,
    ) -> Self {
        *self.observability.prompt_assembly.get_mut() = Some(prompt_assembly);
        self
    }

    /// Attach the shared plugin runtime (P0-4).
    ///
    /// Built once bootstrap has created the primary agent (the service derives
    /// its `project_root` from the agent's `working_dir`). Call before wrapping
    /// in `Arc`.
    pub fn with_plugin_runtime(
        mut self,
        plugin_runtime: Option<Arc<crate::plugin_runtime::PluginRuntimeService>>,
    ) -> Self {
        self.plugin_runtime = plugin_runtime;
        self
    }

    pub fn with_extension_control(
        mut self,
        extension_control: Arc<crate::extension_control::ExtensionControlService>,
    ) -> Self {
        self.extension_control = extension_control;
        self
    }

    pub fn with_config_watcher(
        mut self,
        config_watcher: Option<Arc<crate::config_watcher::ConfigWatcherHandle>>,
    ) -> Self {
        self.config_watcher = config_watcher;
        self
    }

    pub fn with_command_cell_runtime(
        mut self,
        runtime: Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
    ) -> anyhow::Result<Self> {
        let log = runtime.chat_events();
        anyhow::ensure!(
            log.sqlite_database()?
                .same_owner(&self.storage.business_database),
            "command cells and application storage have different original SQLite owners"
        );
        self.storage.chat_events = log;
        if let Some(store) = self.tasks.runtime.as_ref() {
            runtime.bind_store(store);
        }
        runtime.bind_foreground_turns(self.session.foreground_turns.clone());
        self.command_cell_runtime = Some(runtime);
        Ok(self)
    }

    pub fn with_workspace_delete_hook(mut self, hook: Arc<dyn WorkspaceDeleteHook>) -> Self {
        self.workspace_delete_hook = Some(hook);
        self
    }

    pub fn with_agent_router(
        mut self,
        agent_router: Arc<crate::agent_router::AgentRouter>,
    ) -> Self {
        self.agent_router = agent_router;
        self
    }

    /// Share one foreground admission authority across concurrently active
    /// headless surfaces such as CLI and channels.
    pub fn with_foreground_turns(
        mut self,
        foreground_turns: crate::foreground_turn::ForegroundTurnControl,
    ) -> Self {
        self.session.foreground_turns = foreground_turns;
        self
    }

    /// Set the agent pool for multi-conversation parallel execution.
    ///
    /// Call this **before** wrapping in `Arc`.
    pub fn set_pool(&mut self, pool: Arc<crate::agent_pool::AgentPool>) {
        self.tool_control = pool.tool_control();
        self.connection.pool = Some(pool);
    }

    /// Register the model-facing scheduled-task tools on the shared Agent
    /// ToolManager. The tools use only the existing scheduler runner,
    /// notification configuration owner and the current invocation resources.
    ///
    /// 06d：返回安装结果。组合根在打开 `cron_runtime` 门之前调用；任何
    /// `None` / `Failed` 都必须让启动失败并 rollback（不得 warn-only 静默过）。
    pub async fn register_scheduler_tools(self: &Arc<Self>) -> Result<(), String> {
        use crate::tool_assembly::PrimaryToolInstallOutcome;
        match crate::tool_assembly::install_scheduler_tools_for_app(self).await {
            Some(receipt)
                if !matches!(receipt.outcome, PrimaryToolInstallOutcome::Failed { .. }) =>
            {
                Ok(())
            }
            Some(receipt) => Err(format!(
                "scheduler tools were not installed before opening the scheduler gate: {:?}",
                receipt.outcome
            )),
            None => Err(
                "scheduler tools were not installed before opening the scheduler gate: scheduler runner or AgentPool is unavailable"
                    .to_string(),
            ),
        }
    }

    /// Sole startup entry for the scheduler and TaskRun recovery.
    ///
    /// The fallible scheduler starts before TaskRun recovery is admitted, then
    /// the background task service and pool monitor start only after both
    /// owners exist. Cron delivery retains its original occurrence owner;
    /// boot reconciliation marks ownerless active runs interrupted and never
    /// resumes their old calls. This entry keeps its internal order unchanged;
    /// `ApplicationServices::compose` opens the cron gate only after the
    /// capability installs that follow it (06d).
    ///
    /// TaskRun recovery converges on `TaskRuntimeService::reconcile_task_runs_at_boot`,
    /// which delegates to the per-store [`TaskRunBootReconciler`] singleflight —
    /// the same implementation used by lazy workspace open and by
    /// `BackgroundTaskService`. No second recovery path may be added here.
    pub async fn start_scheduler_and_task_service(&mut self) -> echo_agent::error::Result<()> {
        let database = self
            .workspace_access()
            .global_chat_runtime()
            .business_database();
        self.scheduler
            .start(database, self.webhook.emitter.clone())
            .await?;
        let report = self
            .task_runtime_service()
            .reconcile_task_runs_at_boot()
            .await;
        // `recovered` counts runs the recovery scan settled; it is never a
        // success gauge on its own (a fence-rejected run is not counted — R1).
        // Only a report with no blocked runs and no failed scopes is settled.
        if report.is_settled() {
            tracing::info!(
                recovered = report.recovered,
                resumed = report.resumed,
                "TaskRun boot reconciliation settled"
            );
        } else {
            tracing::warn!(
                recovered = report.recovered,
                resumed = report.resumed,
                blocked = report.blocked,
                failed_scopes = report.failed_scopes.len(),
                "TaskRun boot reconciliation incomplete — unsettled TaskRuns remain"
            );
        }
        for failure in &report.failed_scopes {
            tracing::warn!(%failure, "TaskRun boot scope remains unreconciled");
        }
        let runtime = self.workspace_access().global_chat_runtime();
        self.tasks
            .start(
                &self.connection,
                runtime,
                &self.scheduler,
                self.review_integration.clone(),
            )
            .await;
        if let Some(pool) = self.connection.pool.as_ref() {
            pool.spawn_cleanup_monitor().await;
        }
        Ok(())
    }

    pub async fn shutdown_agent_deliveries(&self) -> Result<(), AgentMessageSendError> {
        self.agent_deliveries.shutdown().await.map_err(Into::into)
    }

    pub fn begin_analysis_run_shutdown(&self) {
        self.session.analysis_runs.begin_shutdown();
    }

    pub async fn join_analysis_run_shutdown(
        &self,
    ) -> Vec<crate::product_data_io::AnalysisCancelReceipt> {
        self.session.analysis_runs.join_shutdown().await
    }

    /// Phase-one application shutdown broadcast. This method never joins: it
    /// closes durable delivery admission and cancels process-scoped producers so
    /// the lifecycle owner can safely await dependent subsystem receipts later.
    pub fn broadcast_application_shutdown(&self) -> Result<(), AgentMessageSendError> {
        let mut failures = Vec::new();
        self.config
            .model_mutation_admission_open
            .store(false, std::sync::atomic::Ordering::Release);
        self.scheduler.cancel_token.cancel();
        self.tasks.cancel_token.cancel();
        self.begin_analysis_run_shutdown();
        if let Err(error) = self.session.product_data_io.begin_shutdown() {
            failures.push(format!("product-data I/O: {error}"));
        }
        if let Err(error) = self.session.foreground_turns.begin_shutdown() {
            failures.push(format!("foreground turns: {error}"));
        }
        if let Some(store) = self.tasks.runtime.as_ref()
            && let Err(error) = store.begin_run_driver_shutdown()
        {
            failures.push(format!("TaskRun drivers: {error}"));
        }
        if let Some(store) = self.tasks.runtime.as_ref()
            && let Err(error) = store.begin_operation_shutdown()
        {
            failures.push(format!("TaskRuntime operations: {error}"));
        }
        if let Err(error) = self
            .workspace
            .runtimes
            .begin_task_runtime_operation_shutdown()
        {
            failures.push(format!("workspace TaskRuntime operations: {error}"));
        }
        if let Some(pool) = self.connection.pool.as_ref() {
            pool.begin_shutdown();
        }
        if let Some(integration) = self.review_integration.as_ref() {
            integration.begin_background_review_shutdown();
        }
        if let Some(runtime) = self.command_cell_runtime.as_ref()
            && let Err(error) = runtime.begin_shutdown()
        {
            failures.push(format!("command cells: {error}"));
        }
        if let Err(error) = self.close_agent_delivery_admission() {
            failures.push(format!("Agent deliveries: {error}"));
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(AgentMessageSendError::Workspace(failures.join("; ")))
        }
    }

    /// First phase of process shutdown: stop accepting Agent deliveries and
    /// broadcast cancellation before any subsystem join is awaited.
    pub fn close_agent_delivery_admission(&self) -> Result<(), AgentMessageSendError> {
        self.agent_deliveries
            .close_admission_and_cancel()
            .map_err(Into::into)
    }
}
