/// Pool of `ReactAgent` instances that share expensive resources while
/// maintaining isolated execution contexts.
///
/// Each agent in the pool has its own `execution_mutex` and `ContextManager`,
/// enabling true parallel execution of multiple conversations.
pub struct AgentPool {
    shared: SharedResources,
    agents: RwLock<HashMap<String, PooledAgent>>,
    /// 仅串行构造/发布；远程准备期间不持有实例表锁。
    creation: tokio::sync::Mutex<()>,
    /// Primary Agent owned by this pool generation. Workspace forks create a
    /// dedicated primary; the bootstrap pool references the process primary.
    primary_agent: RwLock<Option<AgentHandle>>,
    /// Model consumers for a primary that is owned by this pool. The bootstrap
    /// primary remains owned by `AppState`; workspace primary Agents are
    /// published through the same pool transaction as cached conversation Agents.
    primary_model_consumers: RwLock<Option<infra::AgentModelConsumers>>,
    /// Latest durable user MCP snapshot for future Agents and future workspace
    /// forks. Live ToolManagers are reconciled separately by McpConfigRuntime.
    mcp_config_snapshot: RwLock<Option<McpConfigFile>>,
    workspace_transitioning: AtomicBool,
    shutting_down: AtomicBool,
    admission: Arc<AgentPoolAdmission>,
    process_agent_execution: Arc<AgentExecutionGovernor>,
    config: PoolConfig,
    app_config: RwLock<EkoConfig>,
    /// Child-local model selectors projected from AgentRouter Side
    /// Conversation metadata. AgentRouter remains the durable authority.
    conversation_model_overrides: RwLock<HashMap<String, String>>,
    /// Working directory applied to existing and future pooled agents.
    working_dir: RwLock<Option<std::path::PathBuf>>,
    /// Linked repository root used for project `AGENTS.md` and `.echo/skills/`.
    project_root: RwLock<Option<std::path::PathBuf>>,
    permission_mode: RwLock<PermissionMode>,
    /// Workspace-scoped reasoning-depth publication. Mirrors
    /// `permission_mode`: applied to existing and future pooled agents (and
    /// their inheriting Subagents) so `set_thinking` reaches the exact
    /// conversation Agent instead of only the bootstrap primary.
    thinking_override: RwLock<Option<echo_agent::llm::ThinkingConfig>>,
    /// Exact plugin generation projected into existing and future agents.
    agent_generation: Arc<RwLock<AgentPluginGeneration>>,
    /// Cancellation token for the cleanup monitor task.
    cleanup_cancel: CancellationToken,
    /// Sole owned cleanup monitor settlement handle. The monitor holds only a
    /// weak pool reference so a failed bootstrap cannot keep the pool alive.
    cleanup_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Workspace-scoped conversation store used by existing and future agents.
    conversation_store_override: RwLock<Option<Arc<dyn echo_agent::memory::ConversationStore>>>,
    /// Workspace-scoped runtime-state store used by existing and future agents.
    state_store_override: RwLock<Option<Arc<dyn echo_agent::state::RuntimeStateStore>>>,
    /// Product-owned complete tool-output artifact policy for existing and
    /// future pooled agents. Updated together with workspace routing.
    tool_output_artifacts: RwLock<echo_agent::tools::artifact::ToolOutputArtifactConfig>,
    /// Active workspace profile applied to existing and future pooled agents.
    workspace_kind: RwLock<WorkspaceKind>,
    /// Last strictly-read instruction generation. Existing and future pool
    /// agents are always projected from this same snapshot.
    instruction_projection: RwLock<Option<crate::unified_memory::InstructionProjectionSnapshot>>,
    /// Shared EKO user policy for tool visibility. Workspace forks retain the
    /// same service; each pool projects its generation into live/future Agents.
    tool_control: Arc<crate::tool_control::ToolControlService>,
    /// Process-wide scheduler-tool program bound by
    /// `AppState::register_scheduler_tools`; inherited by workspace forks.
    primary_tool_program: RwLock<Option<Arc<crate::tool_assembly::PrimaryToolProgram>>>,
    /// Publication state for the six scheduler tools of this pool's primary
    /// catalog. One slot per pool, never a process-wide "installed" flag.
    primary_tool_binding: crate::tool_assembly::PrimaryToolBindingSlot,
    /// Explicit Mock transport used only by integration tests that must fork
    /// real workspace pools without contacting an external model provider.
    #[cfg(test)]
    llm_client_override: RwLock<Option<Arc<dyn echo_agent::llm::LlmClient>>>,
}

pub(crate) struct AgentPoolWorkspaceTransition<'a> {
    pool: &'a AgentPool,
    #[cfg(test)]
    committed: bool,
}

/// Exact pool-wide receipt prepared before config persistence.
///
/// The agents write guard prevents eviction or creation while every existing
/// agent generation is admitted. Dropping this value rolls back all prepared
/// context receipts without touching live or future pool state.
pub(crate) struct PreparedAgentPoolModelPublication<'a> {
    pool: &'a AgentPool,
    _transition: AgentPoolWorkspaceTransition<'a>,
    _agents: tokio::sync::RwLockWriteGuard<'a, HashMap<String, PooledAgent>>,
    publications: Vec<infra::PreparedAgentModelPublication>,
    retire_overridden_conversations: Vec<String>,
    app_config: EkoConfig,
    runtime: ModelRuntimeConfig,
}

pub(crate) struct PreparedAgentPoolModelDeactivation<'a> {
    pool: &'a AgentPool,
    _transition: AgentPoolWorkspaceTransition<'a>,
    _agents: tokio::sync::RwLockWriteGuard<'a, HashMap<String, PooledAgent>>,
    publications: Vec<infra::PreparedAgentModelDeactivation>,
    app_config: EkoConfig,
}

/// Pool-wide plugin publication. The existing workspace-transition admission
/// guard prevents new leases and waits for current executions to settle while
/// every cached agent is moved to the same candidate generation.
pub(crate) struct PreparedAgentPoolPluginPublication<'a> {
    pool: &'a AgentPool,
    _transition: AgentPoolWorkspaceTransition<'a>,
    agents: tokio::sync::RwLockWriteGuard<'a, HashMap<String, PooledAgent>>,
    previous: AgentPluginGeneration,
    candidate: Option<AgentPluginGeneration>,
    application_skill_repair: Option<ApplicationSkillProjectionRepair>,
}

/// Pool-wide instruction publication under the existing execution admission.
pub(crate) struct PreparedAgentPoolInstructionPublication<'a> {
    pool: &'a AgentPool,
    _transition: AgentPoolWorkspaceTransition<'a>,
    agents: tokio::sync::RwLockWriteGuard<'a, HashMap<String, PooledAgent>>,
    candidate: Option<crate::unified_memory::InstructionProjectionSnapshot>,
}

impl PreparedAgentPoolModelPublication<'_> {
    pub(crate) async fn commit(self) {
        let Self {
            pool,
            _transition,
            mut _agents,
            publications,
            retire_overridden_conversations,
            app_config,
            runtime,
        } = self;
        for publication in publications {
            publication.commit().await;
        }
        for conversation_id in retire_overridden_conversations {
            _agents.remove(&conversation_id);
        }
        *pool.app_config.write().await = app_config;
        tracing::info!(
            provider = %runtime.provider,
            model = %runtime.model,
            pooled_agents = _agents.len(),
            "AgentPool: prepared runtime generation committed"
        );
    }
}

impl PreparedAgentPoolModelDeactivation<'_> {
    pub(crate) async fn commit(self) {
        let Self {
            pool,
            _transition,
            _agents,
            publications,
            app_config,
        } = self;
        for publication in publications {
            publication.commit().await;
        }
        *pool.app_config.write().await = app_config;
        tracing::info!(
            pooled_agents = _agents.len(),
            "AgentPool: active model removed from pooled agents"
        );
    }
}

impl PreparedAgentPoolPluginPublication<'_> {
    pub(crate) async fn retire_failed_candidate(
        &mut self,
        retired: AgentPluginGeneration,
    ) -> Result<(), String> {
        let candidate = self
            .candidate
            .take()
            .ok_or_else(|| "AgentPool has no prepared Plugin candidate to retire".to_string())?;
        let mut errors = Vec::new();
        let mut pooled_agents = self.agents.iter().collect::<Vec<_>>();
        pooled_agents.sort_by(|left, right| left.0.cmp(right.0));
        for (conversation_id, pooled) in pooled_agents {
            if let Err(error) = replace_agent_plugin_generation(
                &pooled.handle,
                &candidate,
                &retired,
                None,
                self.pool.shared.review_integration.clone(),
                self.pool
                    .shared
                    .workspace_data_root
                    .as_deref()
                    .map(crate::workspace::layout::WorkspaceLayout::state_dir),
            )
            .await
            {
                errors.push(format!("{conversation_id}: {error}"));
            }
        }
        if !errors.is_empty() {
            return Err(format!(
                "failed to retire Plugin candidate from pooled Agents: {}",
                errors.join("; ")
            ));
        }
        *self.pool.agent_generation.write().await = retired;
        Ok(())
    }

    pub(crate) async fn prepare(&mut self, candidate: AgentPluginGeneration) -> Result<(), String> {
        self.prepare_inner(candidate, None).await
    }

    pub(crate) async fn prepare_application_skill(
        &mut self,
        candidate: AgentPluginGeneration,
        name: &str,
        source: &str,
    ) -> Result<(), String> {
        self.prepare_inner(
            candidate,
            Some(ApplicationSkillProjectionRepair {
                name: name.to_string(),
                source: source.to_string(),
            }),
        )
        .await
    }

    async fn prepare_inner(
        &mut self,
        candidate: AgentPluginGeneration,
        application_skill_repair: Option<ApplicationSkillProjectionRepair>,
    ) -> Result<(), String> {
        if self.candidate.is_some() {
            return Err("AgentPool plugin publication is already prepared".to_string());
        }
        if let Some(repair) = application_skill_repair.as_ref()
            && candidate.skill_descriptors.iter().any(|descriptor| {
                descriptor.source.as_deref() == Some(repair.source.as_str())
                    && descriptor.name != repair.name
            })
        {
            return Err(format!(
                "application skill source '{}' contains a descriptor other than '{}'",
                repair.source, repair.name
            ));
        }

        let mut applied = Vec::new();
        let mut pooled_agents = self.agents.iter().collect::<Vec<_>>();
        pooled_agents.sort_by(|left, right| left.0.cmp(right.0));
        for (conversation_id, pooled) in pooled_agents {
            if let Err(error) = replace_agent_plugin_generation(
                &pooled.handle,
                &self.previous,
                &candidate,
                application_skill_repair.as_ref(),
                self.pool.shared.review_integration.clone(),
                self.pool
                    .shared
                    .workspace_data_root
                    .as_deref()
                    .map(crate::workspace::layout::WorkspaceLayout::state_dir),
            )
            .await
            {
                let mut errors = vec![format!("{conversation_id}: {error}")];
                for (applied_id, applied_handle) in applied.into_iter().rev() {
                    if let Err(rollback_error) = replace_agent_plugin_generation(
                        &applied_handle,
                        &candidate,
                        &self.previous,
                        application_skill_repair.as_ref(),
                        self.pool.shared.review_integration.clone(),
                        self.pool
                            .shared
                            .workspace_data_root
                            .as_deref()
                            .map(crate::workspace::layout::WorkspaceLayout::state_dir),
                    )
                    .await
                    {
                        errors.push(format!("rollback {applied_id}: {rollback_error}"));
                    }
                }
                return Err(format!(
                    "AgentPool plugin generation preparation failed: {}",
                    errors.join("; ")
                ));
            }
            applied.push((conversation_id.clone(), pooled.handle.clone()));
        }

        self.candidate = Some(candidate);
        self.application_skill_repair = application_skill_repair;
        Ok(())
    }

    pub(crate) async fn commit(&mut self) -> Result<(), String> {
        let candidate = self.candidate.as_ref().ok_or_else(|| {
            "AgentPool plugin publication cannot commit before preparation".to_string()
        })?;
        let revision = candidate.revision;
        *self.pool.agent_generation.write().await = candidate.clone();
        tracing::info!(
            revision,
            pooled_agents = self.agents.len(),
            "AgentPool: plugin generation committed"
        );
        Ok(())
    }

    pub(crate) async fn rollback(&mut self) -> Result<(), String> {
        let Some(candidate) = self.candidate.take() else {
            return Ok(());
        };
        let mut errors = Vec::new();
        let mut pooled_agents = self.agents.iter().collect::<Vec<_>>();
        pooled_agents.sort_by(|left, right| left.0.cmp(right.0));
        for (conversation_id, pooled) in pooled_agents {
            if let Err(error) = replace_agent_plugin_generation(
                &pooled.handle,
                &candidate,
                &self.previous,
                self.application_skill_repair.as_ref(),
                self.pool.shared.review_integration.clone(),
                self.pool
                    .shared
                    .workspace_data_root
                    .as_deref()
                    .map(crate::workspace::layout::WorkspaceLayout::state_dir),
            )
            .await
            {
                errors.push(format!("{conversation_id}: {error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "AgentPool plugin generation rollback failed: {}",
                errors.join("; ")
            ))
        }
    }
}

impl PreparedAgentPoolInstructionPublication<'_> {
    pub(crate) async fn prepare(
        &mut self,
        candidate: crate::unified_memory::InstructionProjectionSnapshot,
    ) -> Result<(), String> {
        if self.candidate.is_some() {
            return Err("AgentPool instruction publication is already prepared".to_string());
        }
        for pooled in self.agents.values() {
            let snapshot = candidate.clone();
            pooled
                .handle
                .write_async(|agent| {
                    Box::pin(async move {
                        crate::unified_memory::apply_instruction_projection_snapshot(
                            agent, &snapshot,
                        )
                        .await;
                    })
                })
                .await;
        }
        self.candidate = Some(candidate);
        Ok(())
    }

    pub(crate) async fn commit(mut self) -> Result<(), String> {
        let candidate = self.candidate.take().ok_or_else(|| {
            "AgentPool instruction publication cannot commit before preparation".to_string()
        })?;
        tracing::info!(
            revision = candidate.revision(),
            pooled_agents = self.agents.len(),
            "AgentPool: instruction projection generation committed"
        );
        *self.pool.instruction_projection.write().await = Some(candidate);
        Ok(())
    }
}

impl AgentPoolWorkspaceTransition<'_> {
    #[cfg(test)]
    pub(crate) async fn commit(&mut self) {
        if self.committed {
            return;
        }
        let mut agents = self.pool.agents.write().await;
        let count = agents.len();
        agents.clear();
        self.committed = true;
        tracing::info!(
            agents_cleared = count,
            "AgentPool: cleared for workspace transition"
        );
    }
}

impl Drop for AgentPoolWorkspaceTransition<'_> {
    fn drop(&mut self) {
        self.pool
            .workspace_transitioning
            .store(false, Ordering::Release);
    }
}

impl AgentPool {
    /// Bootstrap may already own this workspace's Review admission and Store.
    /// Hosts must reuse that owner rather than create another admission lock.
    pub(crate) fn shared_review_integration(
        &self,
    ) -> Option<Arc<crate::evolution::ReviewIntegration>> {
        self.shared.review_integration.clone()
    }

    /// Bind the process-wide scheduler-tool program to this pool generation,
    /// then ensure the global primary has the six scheduler tools once.
    pub(crate) async fn bind_primary_tool_program(
        &self,
        program: Arc<crate::tool_assembly::PrimaryToolProgram>,
    ) -> Option<crate::tool_assembly::PrimaryToolInstallReceipt> {
        *self.primary_tool_program.write().await = Some(program);
        self.ensure_primary_tool_assembly(crate::tool_assembly::PrimaryToolOwner::Global)
            .await
    }

    /// Ensure this pool's own primary catalog has the inherited scheduler tools.
    pub(crate) async fn ensure_primary_tool_assembly(
        &self,
        owner: crate::tool_assembly::PrimaryToolOwner,
    ) -> Option<crate::tool_assembly::PrimaryToolInstallReceipt> {
        let program = self.primary_tool_program.read().await.clone()?;
        self.ensure_primary_tool_assembly_with(owner, program).await
    }

    /// Ensure one primary catalog with an explicit program. Startup catch-up
    /// uses this for workspace executions opened before the global program was
    /// published; the program is stored for this pool as well.
    pub(crate) async fn ensure_primary_tool_assembly_with(
        &self,
        owner: crate::tool_assembly::PrimaryToolOwner,
        program: Arc<crate::tool_assembly::PrimaryToolProgram>,
    ) -> Option<crate::tool_assembly::PrimaryToolInstallReceipt> {
        *self.primary_tool_program.write().await = Some(program.clone());
        let primary = self.primary_agent.read().await.clone()?;
        Some(
            crate::tool_assembly::install_primary_tools(
                &primary,
                owner,
                &program,
                self.shared.task_runtime_store.as_ref(),
                &self.primary_tool_binding,
            )
            .await,
        )
    }

    pub(crate) fn retain_for_supervised_run(
        self: &Arc<Self>,
        key: String,
        execution: AgentPoolExecutionLease,
    ) -> OwnedRunPoolReceipt {
        OwnedRunPoolReceipt {
            pool: Arc::clone(self),
            key,
            execution: Some(execution),
        }
    }

    /// Create a pool from an already-bootstrapped `AgentRuntime`.
    ///
    /// Extracts shared resources from the runtime's primary agent and
    /// optionally pre-creates a background task agent.
    pub async fn from_runtime(
        runtime: &crate::runtime::AgentRuntime,
        config: PoolConfig,
        task_runtime_store: Option<Arc<crate::tasks::task_runtime::TaskRuntimeStore>>,
    ) -> anyhow::Result<Arc<Self>> {
        let shared = SharedResources::extract_from(
            &runtime.agent_handle,
            runtime.review_integration.clone(),
        )
        .await;
        let mut shared = shared;
        shared.subagent_event_bus = runtime.model_consumers.subagent_event_bus();
        shared.task_runtime_store = task_runtime_store;
        shared.command_cell_runtime = Some(runtime.command_cell_runtime.clone());
        shared.product_data_io = Some(runtime.product_data_io.clone());

        // Extract skill descriptors from primary agent (avoids re-reading from disk)
        let skill_descriptors = runtime.agent_handle.read(|a| a.skill_descriptors()).await;
        let tool_output_artifacts = runtime
            .agent_handle
            .read(|agent| agent.tool_output_artifacts())
            .await
            .unwrap_or_else(|| crate::infra::tool_output_artifact_config(None));
        let working_dir = runtime.agent_handle.read(|agent| agent.working_dir()).await;
        shared.execution_scope = Some(runtime.execution_scope.clone());

        let mut pool = Self {
            shared,
            agents: RwLock::new(HashMap::new()),
            creation: tokio::sync::Mutex::new(()),
            primary_agent: RwLock::new(Some(runtime.agent_handle.clone())),
            primary_model_consumers: RwLock::new(Some(runtime.model_consumers.clone())),
            mcp_config_snapshot: RwLock::new(Some(runtime.mcp_config_runtime.snapshot().await)),
            workspace_transitioning: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            admission: Arc::new(AgentPoolAdmission::default()),
            process_agent_execution: PROCESS_AGENT_EXECUTION.clone(),
            config,
            app_config: RwLock::new(runtime.session_app_config.clone()),
            conversation_model_overrides: RwLock::new(HashMap::new()),
            working_dir: RwLock::new(working_dir),
            project_root: RwLock::new(runtime.project_root.clone()),
            permission_mode: RwLock::new(PermissionMode::Default),
            thinking_override: RwLock::new(None),
            agent_generation: Arc::new(RwLock::new(AgentPluginGeneration::new(
                0,
                skill_descriptors,
                Vec::new(),
                None,
            ))),
            cleanup_cancel: CancellationToken::new(),
            cleanup_handle: Mutex::new(None),
            conversation_store_override: RwLock::new(None),
            state_store_override: RwLock::new(None),
            tool_output_artifacts: RwLock::new(tool_output_artifacts),
            workspace_kind: RwLock::new(WorkspaceKind::General),
            instruction_projection: RwLock::new(None),
            tool_control: Arc::new(crate::tool_control::ToolControlService::default()),
            primary_tool_program: RwLock::new(None),
            primary_tool_binding: crate::tool_assembly::PrimaryToolBindingSlot::new(),
            #[cfg(test)]
            llm_client_override: RwLock::new(None),
        };
        if let Some(task_runtime) = pool.shared.task_runtime_store.clone() {
            let execution_scope = pool.shared.execution_scope.clone().ok_or_else(|| {
                anyhow::anyhow!("business pool lost its original execution scope")
            })?;
            pool.bind_business_runtime(
                task_runtime,
                runtime.command_cell_runtime.clone(),
                execution_scope,
                runtime.product_data_io.clone(),
            )?;
        }
        let pool = Arc::new(pool);

        // Bind before creating the background agent so it and every later
        // conversation start from PluginRuntimeService's committed catalog.
        runtime
            .plugin_runtime
            .bind_agent_pool(Arc::downgrade(&pool))
            .await?;
        if let Some(review_integration) = runtime.review_integration.as_ref() {
            review_integration
                .bind_rule_projection_pool_for_project(&pool, runtime.project_root.clone())
                .await?;
        }

        // Pre-create background agent if enabled
        if pool.config.enable_background_agent {
            match pool.create_agent("__background__").await {
                Ok(pooled) => {
                    let mut agents = pool.agents.write().await;
                    agents.insert("__background__".to_string(), pooled);
                    tracing::info!("AgentPool: background agent created");
                }
                Err(e) => {
                    tracing::warn!("AgentPool: failed to create background agent: {e}");
                }
            }
        }

        Ok(pool)
    }

    /// Fork an independently admitted pool for one immutable workspace host.
    ///
    /// Expensive process-safe primitives remain shared, while every resource
    /// whose contents or tool behavior depend on workspace identity is replaced
    /// by the host-owned instance. Agents inside one host share that host's
    /// ToolManager (including its MCP clients); different hosts never share it.
    pub(crate) async fn fork_for_workspace(
        &self,
        resources: WorkspaceAgentPoolResources,
    ) -> anyhow::Result<(
        Arc<Self>,
        Option<Arc<crate::plugin_runtime::PluginRuntimeService>>,
        Arc<crate::mcp_config_runtime::McpNameOwnershipRegistry>,
    )> {
        let WorkspaceAgentPoolResources {
            root,
            execution_root,
            file_system,
            executor,
            project_root,
            kind,
            conversation_store,
            state_store,
            memory_store,
            run_store,
            chat_events,
            task_runtime_store,
            review_integration,
            execution_scope,
            workspace_io_identity,
        } = resources;
        let plugin_target_scope = format!(
            "{}@{}",
            execution_scope.workspace_id(),
            workspace_io_identity.host_generation()
        );
        let authority_plugin_generation = self.agent_generation.read().await.clone();
        let mcp_config_snapshot = self.mcp_config_snapshot.read().await.clone();
        let project_root_for_load = project_root.clone();
        let shared = SharedResources {
            subagent_event_bus: self.shared.subagent_event_bus.clone(),
            tool_manager: None,
            agent_dispatch_registration: None,
            hook_registry: None,
            sandbox_manager: Some(executor),
            local_skill_executor: self.shared.local_skill_executor.clone(),
            file_system: Some(file_system.clone()),
            workspace_data_root: Some(root.clone()),
            store: Some(memory_store),
            conversation_store: Some(conversation_store),
            run_store: Some(run_store),
            token_tracker: self.shared.token_tracker.clone(),
            permission_service: self.shared.permission_service.clone(),
            state_store: Some(state_store),
            tool_execution_pipeline: self.shared.tool_execution_pipeline.clone(),
            review_integration: Some(review_integration),
            task_runtime_store: Some(task_runtime_store.clone()),
            command_cell_runtime: self
                .shared
                .command_cell_runtime
                .as_ref()
                .map(|runtime| runtime.for_chat_events(chat_events.clone())),
            product_data_io: self.shared.product_data_io.clone(),
            execution_scope: Some(execution_scope),
        };
        let workspace_product_data_io = shared.product_data_io.clone();
        let mut pool = Self {
            shared,
            agents: RwLock::new(HashMap::new()),
            creation: tokio::sync::Mutex::new(()),
            primary_agent: RwLock::new(None),
            primary_model_consumers: RwLock::new(None),
            mcp_config_snapshot: RwLock::new(mcp_config_snapshot.clone()),
            workspace_transitioning: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            admission: Arc::new(AgentPoolAdmission::default()),
            process_agent_execution: self.process_agent_execution.clone(),
            config: self.config.clone(),
            app_config: RwLock::new(self.app_config.read().await.clone()),
            conversation_model_overrides: RwLock::new(HashMap::new()),
            working_dir: RwLock::new(Some(execution_root.clone())),
            project_root: RwLock::new(project_root),
            permission_mode: RwLock::new(*self.permission_mode.read().await),
            thinking_override: RwLock::new(self.thinking_override.read().await.clone()),
            agent_generation: Arc::new(RwLock::new(authority_plugin_generation.clone())),
            cleanup_cancel: CancellationToken::new(),
            cleanup_handle: Mutex::new(None),
            conversation_store_override: RwLock::new(None),
            state_store_override: RwLock::new(None),
            tool_output_artifacts: RwLock::new(crate::infra::tool_output_artifact_config(Some(
                &root,
            ))),
            workspace_kind: RwLock::new(kind),
            instruction_projection: RwLock::new(self.instruction_projection.read().await.clone()),
            tool_control: Arc::clone(&self.tool_control),
            primary_tool_program: RwLock::new(self.primary_tool_program.read().await.clone()),
            primary_tool_binding: crate::tool_assembly::PrimaryToolBindingSlot::new(),
            #[cfg(test)]
            llm_client_override: RwLock::new(self.llm_client_override.read().await.clone()),
        };
        let command_cells = pool.shared.command_cell_runtime.clone().ok_or_else(|| {
            anyhow::anyhow!("workspace business pool lost its original command owner")
        })?;
        let execution_scope = pool.shared.execution_scope.clone().ok_or_else(|| {
            anyhow::anyhow!("workspace business pool lost its original execution scope")
        })?;
        let product_data_io = pool.shared.product_data_io.clone().ok_or_else(|| {
            anyhow::anyhow!("workspace business pool lost its original product-data owner")
        })?;
        let primary_tool_owner = crate::tool_assembly::PrimaryToolOwner::Workspace {
            workspace_id: execution_scope.workspace_id().to_string(),
        };
        pool.bind_business_runtime(
            task_runtime_store.clone(),
            command_cells,
            execution_scope,
            product_data_io,
        )?;
        let mut pool = Arc::new(pool);

        let primary = pool.create_agent("__workspace_primary__").await?;
        let app_config = self.app_config.read().await.clone();
        crate::infra::load_user_hooks(&primary.handle, &app_config, Some(execution_root.as_path()))
            .await
            .map_err(anyhow::Error::msg)?;
        primary
            .handle
            .write(move |agent| {
                if let Some(product_data_io) = workspace_product_data_io {
                    crate::research_connectors::install_auto_ingest_tools(
                        agent,
                        workspace_io_identity.clone(),
                        product_data_io.clone(),
                    );
                    agent.add_tool(Box::new(crate::research_tool::ResearchLibraryTool::new(
                        product_data_io,
                        workspace_io_identity,
                    )));
                }
            })
            .await;
        let (primary_tool_manager, agent_dispatch_registration) = primary
            .handle
            .read(|agent| {
                (
                    agent.tool_manager().clone(),
                    agent
                        .builtin_agent_dispatch_tool()
                        .as_ref()
                        .map(Arc::downgrade),
                )
            })
            .await;
        let primary_hook_registry = primary
            .handle
            .read(|agent| agent.hook_registry().clone())
            .await;
        let pool_mut = Arc::get_mut(&mut pool).ok_or_else(|| {
            anyhow::anyhow!("workspace AgentPool escaped before host resources were installed")
        })?;
        pool_mut.shared.tool_manager = Some(primary_tool_manager);
        pool_mut.shared.agent_dispatch_registration = agent_dispatch_registration;
        pool_mut.shared.hook_registry = Some(primary_hook_registry);
        *pool.primary_agent.write().await = Some(primary.handle.clone());
        *pool.primary_model_consumers.write().await = Some(primary.model_consumers.clone());
        if let Some(receipt) = pool.ensure_primary_tool_assembly(primary_tool_owner).await {
            tracing::info!(
                owner = ?receipt.owner,
                outcome = ?receipt.outcome,
                schema_bytes = receipt.schema_stats.schema_bytes,
                estimated_tokens = receipt.schema_stats.estimated_tokens,
                "workspace primary scheduler tools assembled"
            );
        }
        // A workspace fork starts from the seed generation only as a source of
        // process-safe resources. Remove its previous project/user descriptors
        // before loading the linked project's own Skills, so project scope wins
        // consistently over an identically named plugin or stale global Skill.
        let authority_for_cleanup = authority_plugin_generation.clone();
        primary
            .handle
            .write_async(|agent| {
                Box::pin(async move {
                    crate::agent_pool::remove_agent_plugin_generation(
                        agent,
                        &authority_for_cleanup,
                    )
                    .await;
                })
            })
            .await;
        let loaded_project_skills = crate::skills_hub::load_project_skills(
            &primary.handle,
            project_root_for_load.as_deref(),
        )
        .await
        .map_err(anyhow::Error::msg)?;
        if !loaded_project_skills.is_empty() {
            tracing::info!(skills = ?loaded_project_skills, "Loaded project-local Skills");
        }
        let (plugin_runtime, mcp_ownership) = match mcp_config_snapshot.as_ref() {
            Some(mcp_config) => {
                let ownership = crate::mcp_config_runtime::McpNameOwnershipRegistry::new(
                    mcp_config.mcp_servers.keys().cloned(),
                );
                let runtime =
                    match crate::plugin_runtime::PluginRuntimeService::new_owned_for_scope_after_agent_reset(
                        primary.handle.clone(),
                        root.clone(),
                        Arc::clone(&ownership),
                        plugin_target_scope,
                        Some(authority_plugin_generation.clone()),
                    )
                    .await
                    {
                        Ok(runtime) => runtime,
                        Err(failure) => {
                            // A failed bootstrap leaves cleanup obligations that no
                            // runtime owner exists to adopt. Report every receipt
                            // with its exact MCP ownership tokens, then park them
                            // with the process-level retry owner: the next
                            // bootstrap of this project adopts and retries them, so
                            // the obligations never shrink to log text.
                            let (error, receipts) = failure.into_parts();
                            let tokens = receipts.mcp_tokens();
                            for description in receipts.describe() {
                                tracing::error!(
                                    cleanup = %description,
                                    mcp_tokens = %tokens.join(","),
                                    "plugin runtime bootstrap parked an unsettled cleanup receipt"
                                );
                            }
                            let parked = receipts.park();
                            if parked.is_empty() {
                                return Err(error);
                            }
                            return Err(error.context(format!(
                                "plugin runtime bootstrap retained {} cleanup receipt(s) in the process retry ledger: {}",
                                parked.len(),
                                parked.join("; ")
                            )));
                        }
                    };
                runtime.bind_agent_pool(Arc::downgrade(&pool)).await?;
                (Some(runtime), ownership)
            }
            _ => {
                pool.agent_generation.write().await.skill_descriptors =
                    primary.handle.read(|agent| agent.skill_descriptors()).await;
                (
                    None,
                    crate::mcp_config_runtime::McpNameOwnershipRegistry::new(Vec::<String>::new()),
                )
            }
        };
        crate::infra::fire_startup_hook(&primary.handle).await;

        if pool.config.enable_background_agent {
            match pool.create_agent("__background__").await {
                Ok(pooled) => {
                    pool.agents
                        .write()
                        .await
                        .insert("__background__".to_string(), pooled);
                }
                Err(error) => {
                    tracing::warn!(%error, "workspace AgentPool background agent unavailable");
                }
            }
        }
        pool.spawn_cleanup_monitor().await;
        Ok((pool, plugin_runtime, mcp_ownership))
    }

    #[cfg(test)]
    pub(crate) async fn for_model_mutation_test(
        primary: &AgentHandle,
        app_config: EkoConfig,
    ) -> Self {
        Self::new_for_test_with_config(primary, None, None, 8, false, app_config).await
    }

    #[cfg(test)]
    pub(crate) async fn new_for_test(
        agent: AgentHandle,
        review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
        store: Option<Arc<dyn echo_agent::memory::Store>>,
        max_agents: usize,
        enable_background_agent: bool,
    ) -> Self {
        let mut app_config = EkoConfig::default();
        app_config.model.default_model_id = Some("test:test-model".to_string());
        app_config.model_providers.insert(
            "test".to_string(),
            crate::config::ModelProviderConfig {
                base_url: Some("http://127.0.0.1:11434/v1/chat/completions".to_string()),
                ..Default::default()
            },
        );
        app_config
            .configured_models
            .push(crate::config::ConfiguredModel {
                id: "test:test-model".to_string(),
                provider: "test".to_string(),
                model: "test-model".to_string(),
                ..Default::default()
            });
        Self::new_for_test_with_config(
            &agent,
            review_integration,
            store,
            max_agents,
            enable_background_agent,
            app_config,
        )
        .await
    }

    #[cfg(test)]
    async fn new_for_test_with_config(
        agent: &AgentHandle,
        review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
        store: Option<Arc<dyn echo_agent::memory::Store>>,
        max_agents: usize,
        enable_background_agent: bool,
        app_config: EkoConfig,
    ) -> Self {
        let mut shared = SharedResources::extract_from(agent, review_integration).await;
        // Match production: raw input validation uses this exact artifact scope.
        let tool_output_artifacts = agent
            .read(|agent| agent.tool_output_artifacts())
            .await
            .unwrap_or_else(|| crate::infra::tool_output_artifact_config(None));
        if let Some(store) = store {
            shared.store = Some(store);
        }
        Self {
            shared,
            agents: RwLock::new(HashMap::new()),
            creation: tokio::sync::Mutex::new(()),
            primary_agent: RwLock::new(Some(agent.clone())),
            primary_model_consumers: RwLock::new(None),
            mcp_config_snapshot: RwLock::new(None),
            workspace_transitioning: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            admission: Arc::new(AgentPoolAdmission::default()),
            process_agent_execution: Arc::new(AgentExecutionGovernor::new(
                PROCESS_AGENT_EXECUTION_LIMIT,
            )),
            config: PoolConfig {
                max_agents,
                idle_timeout: Duration::from_secs(1800),
                enable_background_agent,
            },
            app_config: RwLock::new(app_config),
            conversation_model_overrides: RwLock::new(HashMap::new()),
            working_dir: RwLock::new(None),
            project_root: RwLock::new(None),
            permission_mode: RwLock::new(PermissionMode::Default),
            thinking_override: RwLock::new(None),
            agent_generation: Arc::new(RwLock::new(AgentPluginGeneration::default())),
            cleanup_cancel: CancellationToken::new(),
            cleanup_handle: Mutex::new(None),
            conversation_store_override: RwLock::new(None),
            state_store_override: RwLock::new(None),
            tool_output_artifacts: RwLock::new(tool_output_artifacts),
            workspace_kind: RwLock::new(WorkspaceKind::General),
            instruction_projection: RwLock::new(None),
            tool_control: Arc::new(crate::tool_control::ToolControlService::default()),
            primary_tool_program: RwLock::new(None),
            primary_tool_binding: crate::tool_assembly::PrimaryToolBindingSlot::new(),
            #[cfg(test)]
            llm_client_override: RwLock::new(None),
        }
    }

    /// Bind the original business owners before publishing this pool. Production
    /// bootstrap, workspace forks and controlled transports use this same check;
    /// no registry lookup or replacement database is permitted here.
    fn bind_business_runtime(
        &mut self,
        task_runtime: Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
        command_cells: Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
        execution_scope: crate::workspace::WorkspaceExecutionScope,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.agents.get_mut().is_empty(),
            "business pool must bind before pool admission"
        );
        let database = task_runtime.sqlite_database().ok_or_else(|| {
            anyhow::anyhow!("business pool requires its original SQLite TaskRuntime")
        })?;
        let conversations =
            self.shared.conversation_store.as_ref().ok_or_else(|| {
                anyhow::anyhow!("business pool lost its original conversation owner")
            })?;
        let conversation_transaction =
            echo_agent::memory::SqliteConversationTransaction::for_store(conversations.as_ref())
                .ok_or_else(|| {
                    anyhow::anyhow!("business pool requires its original SQLite conversations")
                })?;
        anyhow::ensure!(
            database.same_owner(conversation_transaction.database()),
            "business pool owners differ"
        );
        anyhow::ensure!(
            self.shared.state_store.is_some(),
            "business pool lost its paired runtime store"
        );
        anyhow::ensure!(
            task_runtime.active_workspace_id() == execution_scope.workspace_id()
                && database.workspace_id() == Some(execution_scope.workspace_id()),
            "business pool workspace differs from its original owner"
        );
        anyhow::ensure!(
            self.shared
                .task_runtime_store
                .as_ref()
                .is_none_or(|original| Arc::ptr_eq(original, &task_runtime)),
            "business pool cannot replace an existing TaskRuntime"
        );
        self.shared.task_runtime_store = Some(task_runtime);
        self.shared.command_cell_runtime = Some(command_cells);
        self.shared.execution_scope = Some(execution_scope);
        self.shared.product_data_io = Some(product_data_io);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn with_workspace_fork_services_for_test(
        mut self,
        command_cells: Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.agents.get_mut().is_empty(),
            "workspace fork services must bind before seed pool admission"
        );
        anyhow::ensure!(
            self.shared.command_cell_runtime.is_none() && self.shared.product_data_io.is_none(),
            "workspace fork services cannot replace an existing seed owner"
        );
        // A process seed contributes these original services. The workspace
        // fork still validates its own SQLite conversation/state/Run owners.
        self.shared.command_cell_runtime = Some(command_cells);
        self.shared.product_data_io = Some(product_data_io);
        Ok(self)
    }

    #[cfg(test)]
    pub(crate) fn with_business_runtime_for_test(
        mut self,
        task_runtime: Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
        command_cells: Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
        execution_scope: crate::workspace::WorkspaceExecutionScope,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> anyhow::Result<Self> {
        self.bind_business_runtime(
            task_runtime,
            command_cells,
            execution_scope,
            product_data_io,
        )?;
        Ok(self)
    }

    #[cfg(test)]
    pub async fn set_llm_client_override_for_test(
        &self,
        client: Arc<dyn echo_agent::llm::LlmClient>,
    ) {
        *self.llm_client_override.write().await = Some(client);
    }

    /// Whether this key consumes one user-conversation capacity slot.
    fn is_conversation_agent(key: &str) -> bool {
        key != "__background__"
            && key != "__workspace_primary__"
            && !key.starts_with("__task__:")
            && !key.starts_with("__continuation__:")
    }

    /// Whether this key consumes one internal continuation capacity slot.
    fn is_continuation_agent(key: &str) -> bool {
        key.starts_with("__continuation__:")
    }

    /// Capacity is isolated by product ownership: foreground conversations
    /// cannot evict continuations, and continuations cannot evict conversations.
    fn shares_capacity_class(candidate: &str, requested: &str) -> bool {
        (Self::is_conversation_agent(requested) && Self::is_conversation_agent(candidate))
            || (Self::is_continuation_agent(requested) && Self::is_continuation_agent(candidate))
    }

    /// Acquire an agent for a given conversation ID.
    ///
    /// If an agent already exists for this ID, it is returned (with updated
    /// `last_used` timestamp). Otherwise, a new agent is created and added
    /// to the pool. Foreground conversations and internal continuations each
    /// have an independent capacity limit; task subagents and the background
    /// agent have separate product ownership.
    ///
    async fn try_acquire_cached(
        &self,
        conversation_id: &str,
        prepare_in_driver: bool,
    ) -> Result<Option<AgentPoolExecutionLease>, PoolError> {
        let mut agents = self.agents.write().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(PoolError::ShuttingDown);
        }
        if self.workspace_transitioning.load(Ordering::Acquire) {
            return Err(PoolError::WorkspaceTransition);
        }
        if self.admission.is_retiring(conversation_id) {
            return Err(PoolError::ConversationRetirementPending {
                conversation_id: conversation_id.to_string(),
            });
        }

        // Fast path: reuse existing agent
        if let Some(existing) = agents.get_mut(conversation_id) {
            if !prepare_in_driver && !existing.raw_context_initialized.load(Ordering::Acquire) {
                return Ok(None);
            }
            existing.last_used = Instant::now();
            let permission_mode = *self.permission_mode.read().await;
            let thinking_override = self.thinking_override.read().await.clone();
            let _updated = existing.handle.try_write(|agent| {
                if agent.get_permission_mode() != permission_mode {
                    self.mirror_published_permission_mode(agent, permission_mode);
                }
                if agent.thinking() != thinking_override.as_ref() {
                    agent.set_thinking(thinking_override);
                }
            });
            let handle = existing.handle.clone();
            let registry = existing.subagent_registry.clone();
            let tools = existing.tool_manager.clone();
            let lease = self
                .admission
                .issue_process_scoped(conversation_id, handle, &self.process_agent_execution)?
                .with_plugin_generation(
                    &*self.agent_generation.read().await,
                    registry,
                    tools,
                    self.tool_control.clone(),
                    existing.raw_context_initialized.clone(),
                );
            drop(agents);
            return Ok(Some(lease));
        }

        Ok(None)
    }

    /// 独立调用保持完整初始化；由 chat driver 驱动的调用使用 acquire_for_turn。
    pub async fn acquire(
        &self,
        conversation_id: &str,
    ) -> Result<AgentPoolExecutionLease, PoolError> {
        self.acquire_inner(conversation_id, false).await
    }

    /// 调用方必须进入既有 driver 的可失败上下文准备边界，不能直接请求模型。
    pub async fn acquire_for_turn(
        &self,
        conversation_id: &str,
    ) -> Result<AgentPoolExecutionLease, PoolError> {
        self.acquire_inner(conversation_id, true).await
    }

    async fn acquire_inner(
        &self,
        conversation_id: &str,
        context_prepared_by_invocation: bool,
    ) -> Result<AgentPoolExecutionLease, PoolError> {
        if let Some(lease) = self
            .try_acquire_cached(conversation_id, context_prepared_by_invocation)
            .await?
        {
            return Ok(lease);
        }
        let creation_wait_started = std::time::Instant::now();
        let _creation = self.creation.lock().await;
        let creation_wait_ms = creation_wait_started.elapsed().as_millis();
        // 等待构造锁期间同 key 可能已建立，或准入已经关闭。
        if let Some(lease) = self
            .try_acquire_cached(conversation_id, context_prepared_by_invocation)
            .await?
        {
            return Ok(lease);
        }
        if !context_prepared_by_invocation
            && let Some(lease) = self.prepare_deferred_cached_agent(conversation_id).await?
        {
            return Ok(lease);
        }
        let mut agents = self.agents.write().await;
        // Enforce the requested class limit and evict only from that class.
        // Dedicated background and task subagents own separate admission paths.
        let capacity_limited = Self::is_conversation_agent(conversation_id)
            || Self::is_continuation_agent(conversation_id);
        let active_count = agents
            .keys()
            .filter(|candidate| Self::shares_capacity_class(candidate, conversation_id))
            .count();
        if capacity_limited && active_count >= self.config.max_agents {
            // Find the oldest inactive agent in the requested capacity class.
            let mut candidates: Vec<(String, Instant)> = agents
                .iter()
                .filter(|(id, _)| {
                    Self::shares_capacity_class(id, conversation_id)
                        && !self.admission.is_active(id)
                })
                .map(|(id, agent)| (id.clone(), agent.last_used))
                .collect();
            candidates.sort_by_key(|(_, ts)| *ts);

            let mut evicted = false;
            for (candidate_id, _) in &candidates {
                // Check if the agent is currently executing by trying to
                // acquire its execution_mutex. If try_lock succeeds, the
                // agent is idle and safe to evict.
                let is_idle = agents
                    .get(candidate_id)
                    .and_then(|pa| pa.handle.inner().try_read().ok())
                    .map(|guard| guard.execution_mutex().try_lock().is_ok())
                    .unwrap_or(false);

                if is_idle {
                    agents.remove(candidate_id);
                    tracing::info!(
                        conv_id = %candidate_id,
                        "AgentPool: evicted idle agent to make room"
                    );
                    evicted = true;
                    break;
                }
            }

            if !evicted {
                return Err(PoolError::PoolFull {
                    max: self.config.max_agents,
                });
            }
        }

        drop(agents);
        let creation_started = std::time::Instant::now();
        let pooled = self
            .create_agent_with_context(conversation_id, context_prepared_by_invocation)
            .await
            .map_err(|e| PoolError::AgentCreation(e.to_string()))?;
        let mut agents = self.agents.write().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(PoolError::ShuttingDown);
        }
        if self.workspace_transitioning.load(Ordering::Acquire) {
            return Err(PoolError::WorkspaceTransition);
        }
        if self.admission.is_retiring(conversation_id) {
            return Err(PoolError::ConversationRetirementPending {
                conversation_id: conversation_id.to_string(),
            });
        }
        let handle = pooled.handle.clone();

        let lease = self
            .admission
            .issue_process_scoped(conversation_id, handle, &self.process_agent_execution)?
            .with_plugin_generation(
                &*self.agent_generation.read().await,
                pooled.subagent_registry.clone(),
                pooled.tool_manager.clone(),
                self.tool_control.clone(),
                pooled.raw_context_initialized.clone(),
            );
        agents.insert(conversation_id.to_string(), pooled);

        tracing::info!(
            conv_id = %conversation_id,
            pool_size = agents.len(),
            creation_wait_ms,
            creation_ms = creation_started.elapsed().as_millis(),
            "AgentPool: new agent created"
        );
        drop(agents);
        Ok(lease)
    }

    /// 延后构造的实例也可能被反思/压缩等原始消费者取得；在原实例上补全，
    /// 不重建、不丢消息，也不等待正在执行的 Agent 而持有构造互斥。
    async fn prepare_deferred_cached_agent(
        &self,
        conversation_id: &str,
    ) -> Result<Option<AgentPoolExecutionLease>, PoolError> {
        let agents = self.agents.write().await;
        let Some(pooled) = agents.get(conversation_id) else {
            return Ok(None);
        };
        if self.admission.is_active(conversation_id) {
            return Err(PoolError::AgentCreation(
                "project context is not initialized while its original turn is active".into(),
            ));
        }
        let handle = pooled.handle.clone();
        let mut agent = handle.inner().clone().try_write_owned().map_err(|_| {
            PoolError::AgentCreation("project context initialization requires an idle Agent".into())
        })?;
        let lease = self
            .admission
            .issue_process_scoped(
                conversation_id,
                handle.clone(),
                &self.process_agent_execution,
            )?
            .with_plugin_generation(
                &*self.agent_generation.read().await,
                pooled.subagent_registry.clone(),
                pooled.tool_manager.clone(),
                self.tool_control.clone(),
                pooled.raw_context_initialized.clone(),
            );
        let physical = lease
            .retain_physical_projection(None)
            .map_err(PoolError::AgentCreation)?;
        drop(agents);
        let project = self.project_root.read().await.clone();
        let cwd = self.working_dir.read().await.clone();
        let state = self
            .shared
            .workspace_data_root
            .as_deref()
            .map(crate::workspace::layout::WorkspaceLayout::state_dir);
        let files = self
            .shared
            .file_system
            .clone()
            .or_else(|| agent.file_system())
            .unwrap_or_else(|| Arc::new(echo_agent::tools::files::LocalFileSystem));
        let executor = self
            .shared
            .sandbox_manager
            .clone()
            .or_else(|| agent.sandbox_manager().cloned())
            .ok_or_else(|| {
                PoolError::AgentCreation("project context executor unavailable".into())
            })?;
        let prepared = crate::infra::prepare_project_context_at_location(
            project.as_deref(),
            cwd.as_deref(),
            state.as_deref(),
            files,
            executor,
            vec![echo_agent::tools::InvocationResourceGuard::new(physical)],
            agent.config().get_token_limit(),
        )
        .await
        .map_err(PoolError::AgentCreation)?;
        prepared.publish_projections(&mut agent).await;
        drop(agent);
        let mut agents = self.agents.write().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(PoolError::ShuttingDown);
        }
        if self.workspace_transitioning.load(Ordering::Acquire) {
            return Err(PoolError::WorkspaceTransition);
        }
        if self.admission.is_retiring(conversation_id) {
            return Err(PoolError::ConversationRetirementPending {
                conversation_id: conversation_id.into(),
            });
        }
        let pooled = agents
            .get_mut(conversation_id)
            .ok_or_else(|| PoolError::AgentCreation("initializing Agent disappeared".into()))?;
        if !Arc::ptr_eq(pooled.handle.inner(), handle.inner()) {
            return Err(PoolError::AgentCreation(
                "initializing Agent generation changed".into(),
            ));
        }
        pooled
            .raw_context_initialized
            .store(true, Ordering::Release);
        Ok(Some(lease))
    }

    /// Read the control capability of the already allocated source Agent.
    /// This does not acquire another model/tool execution slot and cannot
    /// create a replacement Agent when the original source has retired.
    pub async fn existing_invocation_executor(
        &self,
        conversation_id: &str,
    ) -> Result<Option<Arc<echo_agent::subagent::SubagentExecutor>>, PoolError> {
        let agents = self.agents.read().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(PoolError::ShuttingDown);
        }
        if self.workspace_transitioning.load(Ordering::Acquire) {
            return Err(PoolError::WorkspaceTransition);
        }
        if self.admission.is_retiring(conversation_id) {
            return Err(PoolError::ConversationRetirementPending {
                conversation_id: conversation_id.to_owned(),
            });
        }
        let handle = agents
            .get(conversation_id)
            .map(|pooled| pooled.handle.clone());
        drop(agents);
        match handle {
            Some(handle) => Ok(Some(
                handle
                    .read(|agent| Arc::clone(agent.subagent_executor()))
                    .await,
            )),
            None => Ok(None),
        }
    }

    /// Lease an existing agent without creating a new one.
    ///
    /// Returns `None` if no agent is allocated for this conversation ID.
    pub async fn lease_existing(
        &self,
        conversation_id: &str,
    ) -> Result<Option<AgentPoolExecutionLease>, PoolError> {
        let agents = self.agents.write().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(PoolError::ShuttingDown);
        }
        if self.workspace_transitioning.load(Ordering::Acquire) {
            return Err(PoolError::WorkspaceTransition);
        }
        if self.admission.is_retiring(conversation_id) {
            return Err(PoolError::ConversationRetirementPending {
                conversation_id: conversation_id.to_string(),
            });
        }
        let generation = self.agent_generation.read().await;
        let lease = agents
            .get(conversation_id)
            .map(|pooled| {
                self.admission
                    .issue_process_scoped(
                        conversation_id,
                        pooled.handle.clone(),
                        &self.process_agent_execution,
                    )
                    .map(|lease| {
                        lease.with_plugin_generation(
                            &generation,
                            pooled.subagent_registry.clone(),
                            pooled.tool_manager.clone(),
                            self.tool_control.clone(),
                            pooled.raw_context_initialized.clone(),
                        )
                    })
            })
            .transpose()?;
        drop(agents);
        Ok(lease)
    }

    /// Retire one cached agent using the exact execution receipt that owns it.
    /// The receipt and cache decision settle under the same pool lock, so reset
    /// cannot remove a generation still used by another accepted execution.
    pub async fn retire_execution(
        &self,
        conversation_id: &str,
        execution: AgentPoolExecutionLease,
    ) -> Result<bool, PoolError> {
        if !execution.owns(&self.admission, conversation_id) {
            return Err(PoolError::ExecutionLeaseMismatch);
        }
        Ok(self
            .release_supervised_execution(conversation_id, execution)
            .await)
    }

    /// Close admission for one conversation key, await every previously issued
    /// execution receipt, and remove that exact cached generation.
    ///
    /// New acquisitions fail with [`PoolError::ConversationRetirementPending`]
    /// until the operation settles. The admission guard is cancellation-safe:
    /// dropping the waiter reopens the key without claiming retirement, so a
    /// caller can retry rather than consuming a false terminal receipt.
    pub async fn retire_conversation_and_wait(
        &self,
        conversation_id: &str,
    ) -> Result<bool, PoolError> {
        let retirement = self.begin_conversation_retirement(conversation_id)?;
        self.complete_conversation_retirement(retirement).await
    }

    /// Close new admission for one exact conversation key before a caller
    /// settles its foreground owner and previously issued execution leases.
    pub fn begin_conversation_retirement(
        &self,
        conversation_id: &str,
    ) -> Result<AgentPoolConversationRetirement, PoolError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(PoolError::ShuttingDown);
        }
        if self.workspace_transitioning.load(Ordering::Acquire) {
            return Err(PoolError::WorkspaceTransition);
        }
        let admission = self.admission.begin_retirement(conversation_id)?;
        Ok(AgentPoolConversationRetirement {
            key: conversation_id.to_string(),
            admission,
        })
    }

    /// Await old leases and remove the exact cached Agent protected by a
    /// receipt from [`Self::begin_conversation_retirement`].
    pub async fn complete_conversation_retirement(
        &self,
        retirement: AgentPoolConversationRetirement,
    ) -> Result<bool, PoolError> {
        let removed = self.drain_conversation_retirement(&retirement).await?;
        drop(retirement);
        Ok(removed)
    }

    /// Drain and remove one cached generation while retaining its closed
    /// admission receipt in the caller.
    ///
    /// Aggregate reset/delete owners use this form to keep the exact key closed
    /// through persisted runtime cleanup. Dropping `retirement` reopens the key
    /// only after their commit boundary.
    pub async fn drain_conversation_retirement(
        &self,
        retirement: &AgentPoolConversationRetirement,
    ) -> Result<bool, PoolError> {
        if !Arc::ptr_eq(&self.admission, &retirement.admission.admission) {
            return Err(PoolError::RetirementReceiptMismatch);
        }
        let conversation_id = retirement.key.clone();
        // 退休票先封住 key，再等待在途构造，防止退休完成后旧构造重新发布。
        let creation = self.creation.lock().await;
        drop(creation);
        self.admission.wait_key_idle(&conversation_id).await;
        let mut agents = self.agents.write().await;
        let removed = agents.remove(&conversation_id).is_some();
        drop(agents);
        if removed {
            tracing::info!(
                conv_id = %conversation_id,
                "AgentPool: exact conversation generation retired after settlement"
            );
        }
        Ok(removed)
    }

    /// Release one exact supervised execution receipt. Dropping the receipt
    /// and deciding whether to remove the cached agent happen under the same
    /// agents lock used by acquire, so overlapping drivers for one key cannot
    /// remove each other's live agent.
    async fn release_supervised_execution(
        &self,
        conversation_id: &str,
        execution: AgentPoolExecutionLease,
    ) -> bool {
        // The original supervisor retains this receipt while real Subagent
        // projections run. Do not hold the pool lock across their settlement.
        execution.wait_for_physical_projections().await;
        let mut agents = self.agents.write().await;
        drop(execution);
        if self.admission.is_active(conversation_id) {
            return false;
        }
        let removed = agents.remove(conversation_id);
        if let Some(agent) = removed.as_ref() {
            tracing::info!(
                conv_id = %conversation_id,
                age_secs = agent.created_at.elapsed().as_secs(),
                "AgentPool: supervised agent released"
            );
        }
        removed.is_some()
    }

    #[cfg(test)]
    async fn background_agent(&self) -> Option<AgentHandle> {
        let agents = self.agents.read().await;
        agents.get("__background__").map(|pa| pa.handle.clone())
    }

    /// Update the pool's app config snapshot used for future agents.
    pub async fn update_app_config(&self, app_config: EkoConfig) {
        let _creation = self.creation.lock().await;
        let _agents = self.agents.write().await;
        *self.app_config.write().await = app_config;
    }

    pub(crate) async fn configured_subagent_depth(
        &self,
    ) -> crate::subagent_policy::SubagentDepthLimit {
        self.app_config.read().await.max_subagent_depth
    }

    /// Project one durable Side Conversation model selector into this pool.
    ///
    /// Changing the selector retires the cached child Agent before publishing
    /// the new projection, so the next turn cannot reuse the old model.
    pub async fn configure_side_conversation(
        &self,
        conversation_id: &str,
        model_id: Option<&str>,
    ) -> Result<(), PoolError> {
        if !Self::is_conversation_agent(conversation_id) {
            return Err(PoolError::AgentCreation(
                "model override requires a foreground conversation id".to_string(),
            ));
        }
        let normalized = model_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if let Some(selector) = normalized.as_deref() {
            let app_config = self.app_config.read().await;
            crate::model_config::resolve_runtime_model(&app_config, Some(selector))
                .map_err(|error| PoolError::AgentCreation(error.to_string()))?;
        }
        let current = self
            .conversation_model_overrides
            .read()
            .await
            .get(conversation_id)
            .cloned();
        if current == normalized {
            return Ok(());
        }

        let retirement = self.begin_conversation_retirement(conversation_id)?;
        self.drain_conversation_retirement(&retirement).await?;
        let mut overrides = self.conversation_model_overrides.write().await;
        match normalized {
            Some(model_id) => {
                overrides.insert(conversation_id.to_string(), model_id);
            }
            None => {
                overrides.remove(conversation_id);
            }
        }
        drop(overrides);
        drop(retirement);
        Ok(())
    }

    pub async fn conversation_model_override(&self, conversation_id: &str) -> Option<String> {
        self.conversation_model_overrides
            .read()
            .await
            .get(conversation_id)
            .cloned()
    }

    /// Publish the durable user MCP snapshot used by future conversation Agents
    /// and by workspace hosts opened after this generation commits.
    pub(crate) async fn update_mcp_config_snapshot(&self, snapshot: McpConfigFile) {
        *self.mcp_config_snapshot.write().await = Some(snapshot);
    }

    #[cfg(test)]
    pub(crate) async fn mcp_config_snapshot_for_test(&self) -> Option<McpConfigFile> {
        self.mcp_config_snapshot.read().await.clone()
    }

    /// Number of exact execution receipts currently retaining this pool.
    pub(crate) fn active_execution_count(&self) -> usize {
        self.admission.active_count()
    }

    /// Whether this pool owns the model consumers for its primary Agent.
    ///
    /// The process-global pool is also the publication owner for the primary
    /// Agent. Callers that coordinate several pools must not prepare that
    /// primary a second time while this pool retains its write guard.
    pub(crate) async fn owns_primary_model_consumers(&self) -> bool {
        self.primary_model_consumers.read().await.is_some()
    }

    #[cfg(test)]
    pub(crate) async fn set_primary_model_consumers_for_test(
        &self,
        consumers: infra::AgentModelConsumers,
    ) {
        *self.primary_model_consumers.write().await = Some(consumers);
    }

    /// Admit every existing and future pool consumer before persistence.
    pub(crate) async fn prepare_model_publication(
        &self,
        app_config: EkoConfig,
        runtime: ModelRuntimeConfig,
        prepared: infra::PreparedRuntimeLlm,
    ) -> Result<PreparedAgentPoolModelPublication<'_>, String> {
        let transition = self
            .preflight_model_mutation()
            .await
            .map_err(|error| error.to_string())?;
        let agents = self.agents.write().await;
        let token_limit = infra::effective_token_limit(&app_config, Some(&runtime));
        let primary_consumers = self.primary_model_consumers.read().await.clone();
        let primary_agent = self.primary_agent.read().await.clone();
        let mut publications = Vec::with_capacity(
            agents
                .len()
                .saturating_add(usize::from(primary_consumers.is_some())),
        );
        if let (Some(primary), Some(consumers)) = (primary_agent, primary_consumers) {
            publications.push(
                infra::prepare_agent_model_publication(
                    &primary,
                    consumers,
                    &runtime,
                    &prepared,
                    token_limit,
                )
                .await?,
            );
        }
        let model_overrides = self.conversation_model_overrides.read().await;
        let mut pooled_agents: Vec<(&String, &PooledAgent)> = agents.iter().collect();
        pooled_agents.sort_by(|left, right| left.0.cmp(right.0));
        let mut retire_overridden_conversations = Vec::new();
        for (conversation_id, pooled) in pooled_agents {
            if model_overrides.contains_key(conversation_id) {
                retire_overridden_conversations.push(conversation_id.clone());
                continue;
            }
            publications.push(
                infra::prepare_agent_model_publication(
                    &pooled.handle,
                    pooled.model_consumers.clone(),
                    &runtime,
                    &prepared,
                    token_limit,
                )
                .await?,
            );
        }
        Ok(PreparedAgentPoolModelPublication {
            pool: self,
            _transition: transition,
            _agents: agents,
            publications,
            retire_overridden_conversations,
            app_config,
            runtime,
        })
    }

    /// Admit every pooled agent before removing the final active model.
    pub(crate) async fn prepare_model_deactivation(
        &self,
        app_config: EkoConfig,
    ) -> Result<PreparedAgentPoolModelDeactivation<'_>, String> {
        let transition = self
            .preflight_model_mutation()
            .await
            .map_err(|error| error.to_string())?;
        let agents = self.agents.write().await;
        let primary_consumers = self.primary_model_consumers.read().await.clone();
        let primary_agent = self.primary_agent.read().await.clone();
        let mut publications = Vec::with_capacity(
            agents
                .len()
                .saturating_add(usize::from(primary_consumers.is_some())),
        );
        if let (Some(primary), Some(consumers)) = (primary_agent, primary_consumers) {
            publications.push(infra::prepare_agent_model_deactivation(&primary, consumers).await);
        }
        let mut pooled_agents: Vec<(&String, &PooledAgent)> = agents.iter().collect();
        pooled_agents.sort_by(|left, right| left.0.cmp(right.0));
        for (_, pooled) in pooled_agents {
            publications.push(
                infra::prepare_agent_model_deactivation(
                    &pooled.handle,
                    pooled.model_consumers.clone(),
                )
                .await,
            );
        }
        Ok(PreparedAgentPoolModelDeactivation {
            pool: self,
            _transition: transition,
            _agents: agents,
            publications,
            app_config,
        })
    }

    /// Mirror this pool's already-published shared authority into local config.
    /// Independent Agent services still receive the original runtime update.
    fn mirror_published_permission_mode(
        &self,
        agent: &mut echo_agent::agent::ReactAgent,
        mode: PermissionMode,
    ) {
        let uses_original_shared_service = match (
            agent.permission_service(),
            self.shared.permission_service.as_ref(),
        ) {
            (Some(attached), Some(original)) => Arc::ptr_eq(attached, original),
            _ => false,
        };
        if uses_original_shared_service {
            agent.config_mut().set_permission_mode(mode);
        } else {
            agent.set_permission_mode(mode);
        }
    }

    /// Publish the current permission mode without waiting for an active turn.
    ///
    /// The shared permission service is the authority used by tool execution,
    /// so it is updated first. Idle agents mirror the mode immediately; a busy
    /// agent refreshes its informational config on its next pool acquisition.
    pub async fn apply_permission_mode(&self, mode: PermissionMode) {
        let _creation = self.creation.lock().await;
        *self.permission_mode.write().await = mode;
        drop(_creation);

        if let Some(service) = &self.shared.permission_service {
            if mode == PermissionMode::BypassPermissions {
                tracing::warn!(
                    mode = %mode,
                    "Permission mode set to full-auto/BypassPermissions: ALL tools (including shell and file writes) will be auto-approved without per-action confirmation. Use the admin bypass_disabled switch to deny this in shared/CI environments."
                );
            }
            service.set_mode(mode).await;
            service.clear_cache();
        }

        let agents: Vec<AgentHandle> = self
            .agents
            .read()
            .await
            .values()
            .map(|pa| pa.handle.clone())
            .collect();

        let mut updated_agents = 0usize;
        for handle in agents {
            if handle
                .try_write(|agent| {
                    if agent.get_permission_mode() != mode {
                        self.mirror_published_permission_mode(agent, mode);
                    }
                })
                .is_some()
            {
                updated_agents = updated_agents.saturating_add(1);
            }
        }

        let pooled_agents = self.agents.read().await.len();
        let deferred_agents = pooled_agents.saturating_sub(updated_agents);
        tracing::info!(
            mode = %mode,
            pooled_agents,
            updated_agents,
            deferred_agents,
            "AgentPool: permission mode published"
        );
    }

    /// Publish a product system prompt to the primary, every existing pooled
    /// Agent, and the config template used for future pool admissions.
    pub async fn apply_system_prompt(&self, system_prompt: String) {
        let _creation = self.creation.lock().await;
        self.app_config.write().await.agent.system_prompt = system_prompt.clone();
        drop(_creation);
        let mut handles = self
            .agents
            .read()
            .await
            .values()
            .map(|pooled| pooled.handle.clone())
            .collect::<Vec<_>>();
        if let Some(primary) = self.primary_agent.read().await.clone()
            && !handles
                .iter()
                .any(|candidate| Arc::ptr_eq(candidate.inner(), primary.inner()))
        {
            handles.push(primary);
        }
        for handle in handles {
            let system_prompt = system_prompt.clone();
            handle
                .write_async(|agent| {
                    Box::pin(async move {
                        agent.set_system_prompt(system_prompt).await;
                        let disabled_tools = agent.disabled_tool_names();
                        crate::subagent_prompt::refresh_primary_system_prompt(
                            agent,
                            &disabled_tools,
                        );
                    })
                })
                .await;
        }
    }

    /// Publish the reasoning-depth knob to the primary, every existing pooled
    /// Agent, the creation template used for future pool admissions, and every
    /// Subagent generation that inherits the parent's thinking.
    pub async fn apply_thinking(&self, thinking: Option<echo_agent::llm::ThinkingConfig>) {
        let _creation = self.creation.lock().await;
        *self.thinking_override.write().await = thinking.clone();
        drop(_creation);

        let agents = self.agents.read().await;
        let mut handles = agents
            .values()
            .map(|pooled| pooled.handle.clone())
            .collect::<Vec<_>>();
        let mut model_consumers = agents
            .values()
            .map(|pooled| pooled.model_consumers.clone())
            .collect::<Vec<_>>();
        drop(agents);
        if let Some(primary) = self.primary_agent.read().await.clone()
            && !handles
                .iter()
                .any(|candidate| Arc::ptr_eq(candidate.inner(), primary.inner()))
        {
            handles.push(primary);
        }
        if let Some(primary_consumers) = self.primary_model_consumers.read().await.clone() {
            model_consumers.push(primary_consumers);
        }
        for handle in handles {
            let thinking = thinking.clone();
            let _updated = handle.try_write(|agent| {
                if agent.thinking() != thinking.as_ref() {
                    agent.set_thinking(thinking);
                }
            });
        }
        for consumers in model_consumers {
            consumers.apply_thinking(thinking.clone()).await;
        }
    }

    /// Project the current EKO tool-control generation into the primary and
    /// every cached Agent. Runs already holding a snapshot remain unchanged;
    /// the next run observes the new generation.
    pub(crate) async fn publish_tool_control_generation(
        &self,
    ) -> Result<(), crate::tool_control::ToolControlError> {
        let _creation = self.creation.lock().await;
        let agents = self.agents.write().await;
        drop(_creation);
        // Read the authority only after publication owns the pool generation.
        // Concurrent older publishers therefore observe the newest revision
        // instead of overwriting a later mutation with a stale snapshot.
        let snapshot = self.tool_control.snapshot()?;
        let disabled = snapshot.disabled_option();
        let mut handles = agents
            .values()
            .map(|pooled| pooled.handle.clone())
            .collect::<Vec<_>>();
        let mut model_consumers = agents
            .values()
            .map(|pooled| pooled.model_consumers.clone())
            .collect::<Vec<_>>();
        if let Some(primary) = self.primary_agent.read().await.clone()
            && !handles
                .iter()
                .any(|candidate| Arc::ptr_eq(candidate.inner(), primary.inner()))
        {
            handles.push(primary);
        }
        if let Some(primary_consumers) = self.primary_model_consumers.read().await.clone() {
            model_consumers.push(primary_consumers);
        }
        for handle in handles {
            let disabled = disabled.clone();
            handle
                .write(|agent| {
                    agent.set_disabled_tools(disabled.clone());
                    crate::subagent_prompt::refresh_primary_system_prompt(
                        agent,
                        &disabled.unwrap_or_default(),
                    );
                })
                .await;
        }
        for consumers in model_consumers {
            consumers.apply_disabled_tools(disabled.clone()).await;
        }
        tracing::info!(
            revision = snapshot.revision,
            disabled_tools = snapshot.disabled_tools.len(),
            pooled_agents = agents.len(),
            "AgentPool: tool-control generation published"
        );
        Ok(())
    }

    pub(crate) fn tool_control(&self) -> Arc<crate::tool_control::ToolControlService> {
        Arc::clone(&self.tool_control)
    }

    /// Propagate `working_dir` to all pooled agents.
    ///
    /// Called after a workspace switch so that background tasks and
    /// multi-conversation agents operate in the new workspace root.
    pub async fn apply_working_dir(&self, path: Option<std::path::PathBuf>) {
        let _creation = self.creation.lock().await;
        *self.working_dir.write().await = path.clone();
        let artifact_config = crate::infra::tool_output_artifact_config(path.as_deref());
        *self.tool_output_artifacts.write().await = artifact_config.clone();
        drop(_creation);
        let agents: Vec<AgentHandle> = self
            .agents
            .read()
            .await
            .values()
            .map(|pa| pa.handle.clone())
            .collect();
        for handle in agents {
            let path = path.clone();
            let artifact_config = artifact_config.clone();
            handle
                .write_async(|agent| {
                    Box::pin(async move {
                        agent.set_working_dir(path.clone());
                        agent.set_tool_output_artifacts(Some(artifact_config));
                        crate::infra::refresh_dynamic_context(agent, path.as_deref()).await;
                    })
                })
                .await;
        }
        let pooled_agents = self.agents.read().await.len();
        tracing::info!(?path, pooled_agents, "AgentPool: working_dir applied");
    }

    pub(crate) async fn default_task_mode(&self) -> crate::conversation_input::BuiltinTaskMode {
        crate::conversation_input::BuiltinTaskMode::from(&*self.workspace_kind.read().await)
    }

    /// Apply one workspace prompt/skill profile to existing and future agents.
    pub async fn apply_workspace_routing(&self, kind: WorkspaceKind) {
        let _creation = self.creation.lock().await;
        *self.workspace_kind.write().await = kind.clone();
        drop(_creation);
        let agents: Vec<AgentHandle> = self
            .agents
            .read()
            .await
            .values()
            .map(|pooled| pooled.handle.clone())
            .collect();
        for handle in agents {
            let kind = kind.clone();
            handle
                .write_async(|agent| {
                    Box::pin(async move {
                        crate::workspace_routing::configure_agent_for_workspace(agent, &kind).await;
                    })
                })
                .await;
        }
        let pooled_agents = self.agents.read().await.len();
        tracing::info!(?kind, pooled_agents, "AgentPool: workspace routing applied");
    }

    /// Rebind existing and future pooled agents to the active conversation store.
    pub async fn apply_conversation_store(
        &self,
        store: Arc<dyn echo_agent::memory::ConversationStore>,
    ) {
        let _creation = self.creation.lock().await;
        *self.conversation_store_override.write().await = Some(store.clone());
        drop(_creation);
        let agents: Vec<AgentHandle> = self
            .agents
            .read()
            .await
            .values()
            .map(|pooled| pooled.handle.clone())
            .collect();
        for handle in agents {
            let store = store.clone();
            handle
                .write(|agent| agent.set_conversation_store(store))
                .await;
        }
    }

    /// Rebind existing and future pooled agents to the active checkpoint store.
    pub async fn apply_state_store(&self, store: Arc<dyn echo_agent::state::RuntimeStateStore>) {
        let _creation = self.creation.lock().await;
        *self.state_store_override.write().await = Some(store.clone());
        drop(_creation);
        let agents: Vec<AgentHandle> = self
            .agents
            .read()
            .await
            .values()
            .map(|pooled| pooled.handle.clone())
            .collect();
        for handle in agents {
            let store = store.clone();
            handle.write(|agent| agent.set_state_store(store)).await;
        }
    }

    /// Current number of agents in the pool (including background).
    pub async fn pool_size(&self) -> usize {
        self.agents.read().await.len()
    }

    /// Return the primary Agent for this pool generation.
    pub(crate) async fn install_domain_registration_admission(&self, agent: &AgentHandle) {
        let registry = agent.read(|agent| agent.subagent_registry().clone()).await;
        registry
            .set_registration_admission(Some(Arc::new(DomainRegistrationAdmission)))
            .await;
    }

    pub(crate) async fn primary_agent(&self) -> anyhow::Result<AgentHandle> {
        self.primary_agent
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("AgentPool primary Agent is unavailable"))
    }

    /// The caller retains this same execution lease through invocation settlement.
    /// Plugin publication cannot replace its prepared data or role catalog while
    /// the lease is live; this is not a queue-time readiness observation.
    #[cfg(test)]
    pub(crate) async fn bind_domain(
        &self,
        lease: &AgentPoolExecutionLease,
        plugin_id: &str,
    ) -> Result<crate::domain_plugin::DomainBinding, String> {
        self.bind_task_rules(lease, Some(plugin_id), None).await
    }

    pub(crate) async fn bind_task_rules(
        &self,
        lease: &AgentPoolExecutionLease,
        plugin_id: Option<&str>,
        mode: Option<&crate::conversation_input::TaskMode>,
    ) -> Result<crate::domain_plugin::DomainBinding, String> {
        self.require_domain_lease(lease)?;
        let (components, style) = lease
            .domain_generation
            .as_ref()
            .ok_or_else(|| "domain admission lease has no published generation".to_string())?;
        let (registry, tools) = lease
            .admitted_catalogs
            .as_ref()
            .ok_or_else(|| "domain admission lost its original Agent catalogs".to_string())?;
        let definitions = registry.list_available().await;
        let binding = match (plugin_id, mode) {
            (Some(id), None) => components.bind(id, style.as_deref(), &definitions)?,
            (None, Some(mode)) => {
                components.bind_task_mode(mode, style.as_deref(), &definitions)?
            }
            _ => return Err("任务只能选择一种模式".into()),
        };
        let policy = self
            .tool_control
            .snapshot()
            .map_err(|error| error.to_string())?;
        binding.check_capabilities(&tools.list_tools(), &policy.disabled_tools)?;
        Ok(binding)
    }

    pub(crate) async fn verify_domain_binding(
        &self,
        lease: &AgentPoolExecutionLease,
        binding: &crate::domain_plugin::DomainBinding,
    ) -> Result<(), String> {
        self.require_domain_lease(lease)?;
        lease.verify_domain_binding(binding).await
    }

    fn require_domain_lease(&self, lease: &AgentPoolExecutionLease) -> Result<(), String> {
        if !lease
            .physical
            .admission
            .as_ref()
            .is_some_and(|(owner, key)| {
                Arc::ptr_eq(owner, &self.admission) && lease.owns(&self.admission, key)
            })
        {
            return Err(
                "domain execution requires this pool's original live execution lease".to_string(),
            );
        }
        Ok(())
    }

    /// Maximum number of non-background agents this pool may create.
    pub fn max_agents(&self) -> usize {
        self.config.max_agents
    }

    /// Conservative default parallelism for background tasks backed by this pool.
    ///
    /// Keep one slot notionally reserved for foreground/multi-session work and
    /// cap the initial task fan-out to avoid overwhelming tools, LLM calls, and
    /// workspace writes.
    pub fn background_task_concurrency(&self) -> usize {
        self.config
            .max_agents
            .saturating_sub(self.foreground_agent_reserve())
            .clamp(1, 4)
    }

    /// Number of pool slots reserved for foreground/multi-session work.
    pub fn foreground_agent_reserve(&self) -> usize {
        1
    }

    /// Conservative default fan-out for a single composite parallel task.
    pub fn composite_parallelism(&self) -> usize {
        self.background_task_concurrency().clamp(1, 3)
    }

    /// Start a periodic cleanup task that evicts idle agents.
    ///
    /// The cleanup runs every 5 minutes, removing agents that have been
    /// idle longer than `config.idle_timeout`. The `__background__` agent
    /// is never evicted. Call `shutdown()` to stop the monitor.
    pub async fn spawn_cleanup_monitor(self: &Arc<Self>) {
        let mut cleanup_handle = self
            .cleanup_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.shutting_down.load(Ordering::Acquire) || cleanup_handle.is_some() {
            return;
        }

        let pool = Arc::downgrade(self);
        let cancel = self.cleanup_cancel.clone();
        *cleanup_handle = Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300)); // 5 min
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        tracing::info!("AgentPool: cleanup monitor stopped");
                        return;
                    }
                    _ = interval.tick() => {}
                }

                let Some(pool) = pool.upgrade() else {
                    return;
                };
                let idle_timeout = pool.config.idle_timeout;
                let mut agents = pool.agents.write().await;
                // First pass: find agents that exceed idle timeout (except background).
                let timed_out: Vec<String> = agents
                    .iter()
                    .filter(|(id, agent)| {
                        id.as_str() != "__background__" && agent.last_used.elapsed() > idle_timeout
                    })
                    .map(|(id, _)| id.clone())
                    .collect();

                // Second pass: only evict agents that are NOT currently executing.
                // Uses the same try_lock(execution_mutex) check as the acquire() path
                // so long-running tasks (e.g. TaskRuntime DAG subagents) aren't killed.
                let to_remove: Vec<String> = timed_out
                    .into_iter()
                    .filter(|id| {
                        if pool.admission.is_active(id) {
                            return false;
                        }
                        let is_idle = agents
                            .get(id)
                            .and_then(|pa| pa.handle.inner().try_read().ok())
                            .map(|guard| guard.execution_mutex().try_lock().is_ok())
                            .unwrap_or(false);
                        if !is_idle {
                            tracing::debug!(
                                conv_id = %id,
                                "AgentPool: skipping eviction — agent is executing"
                            );
                        }
                        is_idle
                    })
                    .collect();

                for id in to_remove {
                    if let Some(pa) = agents.remove(&id) {
                        tracing::info!(
                            conv_id = %id,
                            idle_secs = pa.last_used.elapsed().as_secs(),
                            "AgentPool: evicted idle agent"
                        );
                    }
                }
            }
        }));
    }

    pub(crate) fn bind_lifecycle_retention(
        &self,
        root: &Arc<crate::runtime::ApplicationLifecycleRetention>,
    ) {
        *self
            .admission
            .lifecycle_retention
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Arc::downgrade(root);
    }

    pub(crate) fn has_unsettled_executions(&self) -> bool {
        self.admission.has_unsettled()
    }

    pub(crate) async fn join_known_executions(&self) -> Result<(), String> {
        self.begin_shutdown();
        let creation = self.creation.lock().await;
        drop(creation);
        self.admission.join_known().await
    }

    /// Stop the cleanup monitor and release all pool agents.
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.admission.close();
        self.cleanup_cancel.cancel();
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        let agents = self.agents.write().await;
        self.begin_shutdown();
        drop(agents);
        let cleanup_handle = self
            .cleanup_handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let monitor_error = if let Some(cleanup_handle) = cleanup_handle {
            cleanup_handle
                .await
                .err()
                .map(|error| format!("AgentPool cleanup monitor failed: {error}"))
        } else {
            None
        };
        self.admission.join_known().await?;
        let _creation = self.creation.lock().await;
        let mut agents = self.agents.write().await;
        let count = agents.len();
        // Every original execution has drained before withdrawing lazy
        // dispatch entries. A cached delegating Subagent may own its parent
        // registry; retiring the exact generation breaks that ownership ring
        // and releases its SQLite Store without closing any live database.
        for pooled in agents.values() {
            pooled.model_consumers.retire_registry_entries().await;
        }
        let primary_consumers = self.primary_model_consumers.read().await.clone();
        if let Some(consumers) = primary_consumers {
            consumers.retire_registry_entries().await;
        }
        agents.clear();
        tracing::info!(agents_cleared = count, "AgentPool: shutdown complete");
        match monitor_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Verify that cached conversations can be retired without mutating them.
    pub(crate) async fn preflight_workspace_transition(
        &self,
    ) -> anyhow::Result<AgentPoolWorkspaceTransition<'_>> {
        let agents = self.agents.write().await;
        if self.workspace_transitioning.swap(true, Ordering::AcqRel) {
            anyhow::bail!("Agent pool workspace transition is already in progress");
        }
        drop(agents);
        let transition = AgentPoolWorkspaceTransition {
            pool: self,
            #[cfg(test)]
            committed: false,
        };

        // 先封准入，再只等待在途构造越过原发布点；不能持构造锁等现有
        // 执行结束，后者仍可能需要获取其它 key 以完成结算。
        let creation = self.creation.lock().await;
        drop(creation);

        // An issued handle is execution ownership even before its framework
        // execution mutex is locked. Closing admission under the agents write
        // lock above makes the counter stable in the downward direction; wait
        // for every existing receipt to reach its real settlement.
        self.admission.wait_until_idle().await;

        let agents = self.agents.write().await;
        for (conversation_id, pooled) in agents.iter() {
            let Ok(agent) = pooled.handle.inner().try_read() else {
                anyhow::bail!(
                    "Cannot change workspace while pooled conversation {conversation_id} is busy"
                );
            };
            if agent.execution_mutex().try_lock().is_err() {
                anyhow::bail!(
                    "Cannot change workspace while pooled conversation {conversation_id} is executing"
                );
            }
        }
        drop(agents);
        Ok(transition)
    }

    /// Reuse the pool's existing generation admission boundary for an active
    /// model publication. Dropping the returned guard reopens admission
    /// without clearing cached agents.
    pub(crate) async fn preflight_model_mutation(
        &self,
    ) -> anyhow::Result<AgentPoolWorkspaceTransition<'_>> {
        self.preflight_workspace_transition().await
    }

    pub(crate) async fn begin_plugin_publication(
        &self,
    ) -> Result<PreparedAgentPoolPluginPublication<'_>, String> {
        let transition = self
            .preflight_workspace_transition()
            .await
            .map_err(|error| error.to_string())?;
        let agents = self.agents.write().await;
        let previous = self.agent_generation.read().await.clone();
        Ok(PreparedAgentPoolPluginPublication {
            pool: self,
            _transition: transition,
            agents,
            previous,
            candidate: None,
            application_skill_repair: None,
        })
    }

    /// Close pool execution/creation admission and retain the agents write
    /// guard until one instruction snapshot is committed.
    pub(crate) async fn begin_instruction_publication(
        &self,
    ) -> Result<PreparedAgentPoolInstructionPublication<'_>, String> {
        let transition = self
            .preflight_model_mutation()
            .await
            .map_err(|error| error.to_string())?;
        let agents = self.agents.write().await;
        Ok(PreparedAgentPoolInstructionPublication {
            pool: self,
            _transition: transition,
            agents,
            candidate: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn transition_admission_closed_for_test(&self) -> bool {
        self.workspace_transitioning.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) async fn plugin_generation_revision_for_test(&self) -> u64 {
        self.agent_generation.read().await.revision
    }

    #[cfg(test)]
    fn conversation_retiring_for_test(&self, conversation_id: &str) -> bool {
        self.admission.is_retiring(conversation_id)
    }

    #[cfg(test)]
    pub(crate) async fn instruction_projection_revision_for_test(&self) -> Option<String> {
        self.instruction_projection
            .read()
            .await
            .as_ref()
            .map(|snapshot| snapshot.revision().to_string())
    }

    /// Internal: create a new agent with shared resources injected.
    ///
    /// `conversation_id` is used both as the pool key and as the
    /// `AgentConfig.conversation_id` — the latter is required by
    /// `save_runtime_checkpoint` and `ConversationStore` projection. We also
    /// keep it as `session_id` so existing `session_id`-keyed paths (e.g.
    /// background tasks) continue to work.
    async fn create_agent(&self, conversation_id: &str) -> anyhow::Result<PooledAgent> {
        self.create_agent_with_context(conversation_id, false).await
    }

    async fn create_agent_with_context(
        &self,
        conversation_id: &str,
        context_prepared_by_invocation: bool,
    ) -> anyhow::Result<PooledAgent> {
        // 1. Create a base agent — pass conversation_id + state_store at build
        //    time so the agent boots with everything the framework's checkpoint
        //    helpers need. (Previously the pool called `set_state_store` here,
        //    but `self.shared.state_store` was always None because the primary
        //    agent never had a store wired in — `extract_from` would only ever
        //    see None and the runtime checkpoint loop silently no-op'd.)
        let app_config = self.app_config.read().await.clone();
        let working_dir = self.working_dir.read().await.clone();
        let project_root = self.project_root.read().await.clone();
        let state_store = self
            .state_store_override
            .read()
            .await
            .clone()
            .or_else(|| self.shared.state_store.clone());
        let model = self
            .conversation_model_overrides
            .read()
            .await
            .get(conversation_id)
            .cloned();
        let conversation_store = self
            .conversation_store_override
            .read()
            .await
            .clone()
            .or_else(|| self.shared.conversation_store.clone());
        let params = infra::AgentCreateParams {
            context_prepared_by_invocation,
            file_system: self.shared.file_system.clone(),
            sandbox_executor: self.shared.sandbox_manager.clone(),
            local_skill_executor: self.shared.local_skill_executor.clone(),
            workspace_data_root: self.shared.workspace_data_root.clone(),
            model,
            system_prompt: None,
            project: project_root
                .as_ref()
                .map(|root| root.to_string_lossy().into_owned()),
            session_id: Some(conversation_id.to_string()),
            conversation_id: Some(conversation_id.to_string()),
            react_checkpoint_interval: None,
            state_store,
            conversation_store: conversation_store.clone(),
            memory_context_suffix: None,
            working_dir,
            // 池会话与主Agent共用原轻量Run/Todo/Goal owner，不注册图工具。
            task_runtime_store: self.shared.task_runtime_store.clone(),
            // The host-owned trace store travels with the pool so pooled agents
            // persist trace rows in the same business database.
            run_store: self.shared.run_store.clone(),
            command_cell_runtime: self.shared.command_cell_runtime.clone(),
            product_data_io: self.shared.product_data_io.clone(),
            execution_scope: self.shared.execution_scope.clone(),
        };
        // Cold handoff opens a workspace while the parent bootstrap is still
        // polling. Keep the nested agent factory off that caller's stack.
        let created = Box::pin(infra::create_agent_with_diagnostics_and_event_bus(
            &params,
            &app_config,
            self.shared.subagent_event_bus.clone(),
            self.shared.store.clone(),
        ))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut agent = created.agent;
        let model_consumers = created.model_consumers;
        #[cfg(test)]
        if let Some(client) = self.llm_client_override.read().await.clone() {
            agent.set_llm_client(client);
        }
        if self.shared.tool_manager.is_none()
            && let Some(snapshot) = self.mcp_config_snapshot.read().await.clone()
            && let Err(error) = agent.load_mcp_config(snapshot).await
        {
            tracing::warn!(conversation_id, %error, "workspace pooled agent MCP connection failed");
        }
        agent.set_tool_output_artifacts(Some(self.tool_output_artifacts.read().await.clone()));

        // 2. Inject non-model shared resources. The model transport produced by
        // create_agent_with_diagnostics is authoritative and must not be
        // overwritten by the primary agent's startup client.
        if let Some(ref tm) = self.shared.tool_manager {
            agent.share_tool_manager(
                tm.clone(),
                self.shared
                    .agent_dispatch_registration
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade),
            );
        }
        agent.tool_manager().set_native_execution_admission(Some(
            crate::tasks::task_runtime::executor::process_execution_governor()
                .native_shell_admission(),
        ));
        if let Some(ref hr) = self.shared.hook_registry {
            agent.set_hook_registry(hr.clone());
        }
        if let Some(ref sm) = self.shared.sandbox_manager {
            agent.set_sandbox_executor(sm.clone());
        }
        if let Some(ref tt) = self.shared.token_tracker {
            agent.set_token_tracker(tt.clone());
        }
        // state_store is now injected via the builder above; nothing to set here.
        if let Some(ref rs) = self.shared.run_store {
            agent.set_run_store(rs.clone());
        }
        if let Some(ref tep) = self.shared.tool_execution_pipeline {
            agent.set_tool_execution_pipeline(tep.clone());
        }
        if let Some(skill_policy) = self.shared.review_integration.clone() {
            agent.set_skill_load_policy(Some(skill_policy));
        }
        if let Some(ref review_integration) = self.shared.review_integration {
            let memory_generation = review_integration
                .lease_generation()
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            let layer_manager = memory_generation.layer_manager()?;
            let skill_authority = memory_generation.skill_mutation_authority()?;
            agent.install_memory_layer_manager(layer_manager)?;
            agent.set_memory_trigger_sink(Some(review_integration.clone()));
            agent.set_skill_mutation_authority(Some(skill_authority));
            let mut projector = crate::turn_context::EkoContextProjector::new(
                crate::tasks::task_runtime::compact_context::task_runtime_projection_registry(),
                crate::turn_context::turn_prompt_context_registry(),
            )
            .with_hot_memory_source(review_integration.hot_memory_projection_source());
            if let (Some(command_cells), Some(execution_scope)) = (
                self.shared.command_cell_runtime.clone(),
                self.shared.execution_scope.clone(),
            ) {
                projector = projector.with_command_cell_watches(command_cells, execution_scope);
            }
            agent.set_pre_model_context_projector(Some(Arc::new(projector)));
        }
        // The fresh factory Agent has no shared permission service yet. Set
        // its local mode before attaching the authority so construction does
        // not invalidate another conversation's approved session actions.
        let permission_mode = *self.permission_mode.read().await;
        agent.set_permission_mode(permission_mode);
        if let Some(ref ps) = self.shared.permission_service {
            model_consumers.bind_default_subagent_permissions(ps.clone())?;
            agent.set_permission_service(ps.clone());
        }
        let thinking_override = self.thinking_override.read().await.clone();
        agent.set_thinking(thinking_override.clone());
        model_consumers.apply_thinking(thinking_override).await;
        let tool_control = self
            .tool_control
            .snapshot()
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let disabled_tools = tool_control.disabled_option();
        agent.set_disabled_tools(disabled_tools.clone());
        model_consumers.apply_disabled_tools(disabled_tools).await;

        // 3. Install the exact plugin generation committed by PluginRuntime.
        let agent_generation = self.agent_generation.read().await.clone();
        for desc in &agent_generation.skill_descriptors {
            if let Some(policy) = self.shared.review_integration.as_ref()
                && !echo_agent::skills::external::SkillLoadPolicy::allows(policy.as_ref(), desc)
                    .await
            {
                continue;
            }
            agent
                .register_skill_descriptor(desc.clone())
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        }
        register_plugin_agents(
            &mut agent,
            &agent_generation.plugin_agents,
            self.shared
                .workspace_data_root
                .as_deref()
                .map(crate::workspace::layout::WorkspaceLayout::state_dir),
        )
        .await
        .map_err(anyhow::Error::msg)?;
        agent
            .replace_system_context_projection(
                crate::plugin_runtime::OUTPUT_STYLE_PROJECTION,
                agent_generation.output_style.clone(),
            )
            .await;
        crate::runtime::configure_intent_router(&mut agent);

        if let Some(snapshot) = self.instruction_projection.read().await.clone() {
            crate::unified_memory::apply_instruction_projection_snapshot(&mut agent, &snapshot)
                .await;
        }

        let workspace_kind = self.workspace_kind.read().await.clone();
        crate::workspace_routing::configure_agent_for_workspace(&mut agent, &workspace_kind).await;

        // 3b. Auto-compression — pooled agents must not rely solely on the
        // 200-msg hard cap. Mirror the primary agent wiring (runtime.rs) so
        // long GUI multi-session runs are protected by the configured strategy.
        if app_config.has_compressor() {
            app_config.apply_compressor(&agent).await;
            tracing::debug!(conversation_id, "pooled agent auto-compression configured");
        }

        // 4. Wrap in AgentHandle
        let handle = AgentHandle::new(agent);
        if let (Some(runtime), Some(scope)) = (
            self.shared.command_cell_runtime.as_ref(),
            self.shared.execution_scope.as_ref(),
        ) {
            runtime.bind_agent(scope.workspace_id(), conversation_id, &handle);
        }

        // 独立workspace的ToolManager接相同轻量Run工作工具；共享manager
        // 已在bootstrap装配。任何路径都不保Framework默认内存图旁路。
        if self.shared.tool_manager.is_none()
            && let Some(store) = self.shared.task_runtime_store.as_ref()
        {
            crate::tasks::task_runtime::register_run_tools_on_agent(&handle, store.clone()).await;
        }

        // 5. Configure HITL for this agent.
        // Use an empty HitlDispatcher (no REPL provider!) so approval requests
        // auto-reject until the caller installs its original transport. This
        // initial transport binding preserves other conversations' approvals.
        {
            let dispatcher = Arc::new(crate::hitl::HitlDispatcher::new());
            handle
                .write_async(|a| {
                    let d = dispatcher.clone();
                    Box::pin(async move {
                        a.set_human_loop_provider_preserving_approvals(d);
                    })
                })
                .await;
        }

        // Capture the existing thread-safe catalog owners before the Agent
        // is admitted. Domain tools must not re-enter its streaming RwLock.
        self.install_domain_registration_admission(&handle).await;
        let (registry, tools) = handle
            .read(|agent| {
                (
                    agent.subagent_registry().clone(),
                    agent.tool_manager().clone(),
                )
            })
            .await;
        let pooled = PooledAgent::new(
            handle,
            model_consumers,
            conversation_id.to_string(),
            registry,
            tools,
        );
        pooled
            .raw_context_initialized
            .store(!context_prepared_by_invocation, Ordering::Release);
        Ok(pooled)
    }
}

#[cfg(test)]
mod invocation_executor_observation_tests {
    use super::*;

    #[tokio::test]
    async fn existing_control_capability_never_acquires_a_second_execution_or_creates_an_agent()
    -> Result<(), String> {
        let primary = echo_agent::agent::ReactAgentBuilder::new()
            .system_prompt("original control capability")
            .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
            .build()
            .map_err(|error| error.to_string())?;
        let pool = AgentPool::new_for_test(AgentHandle::new(primary), None, None, 2, false).await;
        assert!(
            pool.existing_invocation_executor("missing")
                .await
                .map_err(|error| error.to_string())?
                .is_none()
        );
        assert_eq!(pool.pool_size().await, 0);
        let lease = pool
            .acquire("original-source")
            .await
            .map_err(|error| error.to_string())?;
        let original = lease
            .agent()
            .read(|agent| Arc::clone(agent.subagent_executor()))
            .await;
        let active = pool.active_execution_count();
        let observed = pool
            .existing_invocation_executor("original-source")
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "original existing capability was unavailable".to_owned())?;
        assert!(Arc::ptr_eq(&observed, &original));
        assert_eq!(
            pool.active_execution_count(),
            active,
            "control observation cannot take another quota/admission"
        );
        assert_eq!(pool.pool_size().await, 1);
        assert!(
            pool.existing_invocation_executor("another-source")
                .await
                .map_err(|error| error.to_string())?
                .is_none()
        );
        assert_eq!(pool.pool_size().await, 1);
        drop((observed, original, lease));
        pool.shutdown().await?;
        Ok(())
    }
}
