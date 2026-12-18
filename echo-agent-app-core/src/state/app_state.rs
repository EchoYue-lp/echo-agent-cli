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

fn capture_verified_application_files(
    product_data_root: &std::path::Path,
    database: &echo_agent::sqlite::SqliteDatabase,
    expected_scope: &str,
) -> Result<Option<Arc<dyn crate::application_backup::VerifiedApplicationFileResolver>>, String> {
    let Some(backup) = crate::application_backup::VerifiedApplicationBackup::capture_managed_files(
        product_data_root,
        database,
    )
    .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    if backup.scope_id().map_err(|error| error.to_string())? != expected_scope {
        return Err("verified application file package belongs to another scope".into());
    }
    let resolver: Arc<dyn crate::application_backup::VerifiedApplicationFileResolver> = backup;
    Ok(Some(resolver))
}

impl AppState {
    /// Global input authority for process-level services and explicit embeddings.
    /// Workspace turns use their captured `ScopedChatRuntime` input adapter.
    pub fn conversation_inputs(&self) -> crate::conversation_input::ConversationInputService {
        crate::conversation_input::ConversationInputService::new(self.storage.chat_events.clone())
    }

    pub fn workspace_transition_in_progress(&self) -> bool {
        self.workspace
            .transitioning
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[cfg(all(test, feature = "channels"))]
    pub(crate) fn set_workspace_transition_for_test(&self, in_progress: bool) {
        self.workspace
            .transitioning
            .store(in_progress, std::sync::atomic::Ordering::Release);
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
        let subagent_depth_defaults = Arc::new(crate::subagent_policy::SubagentDepthDefaults::new(
            app_config.max_subagent_depth,
        ));
        let config = agent
            .try_write(|guard| WebConfig {
                model: guard.model_name().to_string(),
                system_prompt: guard.system_prompt().to_string(),
                token_limit: 8000,
                ..Default::default()
            })
            .unwrap_or_default();
        let initial_tool_output_artifacts = agent
            .try_write(|guard| guard.tool_output_artifacts())
            .flatten()
            .unwrap_or_else(|| crate::infra::tool_output_artifact_config(None));

        let active_model_id = app_config
            .model
            .default_model_id
            .as_deref()
            .and_then(|id| {
                app_config
                    .configured_models
                    .iter()
                    .find(|model| model.id == id && model.enabled)
            })
            .or_else(|| {
                app_config
                    .configured_models
                    .iter()
                    .find(|model| model.enabled)
            })
            .map(|model| model.id.clone())
            .unwrap_or_default();
        let webhook_emitter = Arc::new(crate::webhook::WebhookEmitter::from_config(&app_config));
        // Bootstrap/global stores share this exact conversation database.
        // Workspace resources construct their own fixed stores; captured
        // runtimes keep those owners after focus changes. Test compositions with
        // a file/memory conversation store get a private in-memory core database
        // instead of a file journal.
        let business_database =
            crate::state::business_schema::shared_business_database(conversation_store.as_ref())?;
        let business_runtime_authority =
            crate::state::business_authority::BusinessRuntimeAuthority::acquire(
                &business_database,
                &crate::state::business_schema::business_scope_id(&business_database),
            )?;
        let product_data_root = business_database
            .path()
            .parent()
            .filter(|root| root.is_absolute())
            .map(std::path::Path::to_path_buf)
            .or_else(|| {
                initial_tool_output_artifacts
                    .root_dir
                    .parent()
                    .map(std::path::Path::to_path_buf)
            })
            .unwrap_or_else(crate::data_root::user_data_dir);
        let verified_application_files =
            capture_verified_application_files(&product_data_root, &business_database, "global");
        let mut initial_tool_output_artifacts = initial_tool_output_artifacts;
        initial_tool_output_artifacts.root_dir = product_data_root.join("artifacts");
        initial_tool_output_artifacts.max_age_secs = None;
        agent
            .try_write(|guard| {
                guard.set_tool_output_artifacts(Some(initial_tool_output_artifacts.clone()));
            })
            .ok_or_else(|| {
                anyhow::anyhow!("initial Agent is busy while binding product storage")
            })?;
        let trace_store = agent
            .try_write(|guard| guard.run_store().cloned())
            .flatten()
            .map(Ok)
            .unwrap_or_else(|| {
                echo_agent::trace::SqliteRunStore::for_database(business_database.clone())
                    .map(|store| Arc::new(store) as Arc<dyn echo_agent::trace::RunStore>)
            })?;
        let task_runtime = Arc::new(
            crate::tasks::task_runtime::TaskRuntimeStore::open_for_workspace_sqlite(
                business_database.clone(),
                crate::state::business_schema::business_scope_id(&business_database),
            )?
            .with_subagent_depth_defaults(subagent_depth_defaults.clone()),
        );
        let global_conversation = ConversationStorageBinding {
            store: conversation_store,
            runtime_state: runtime_state_store,
            deletions: Arc::new(
                crate::conversation_deletion::ConversationDeletionService::from_database(
                    business_database.clone(),
                    product_data_io.clone(),
                )?,
            ),
        };
        let conversation_binding = Arc::new(RwLock::new(global_conversation.clone()));
        let conversation_archive = match global_conversation
            .store
            .as_deref()
            .and_then(echo_agent::memory::SqliteConversationTransaction::for_store)
            .filter(|participant| participant.database().workspace_id() == Some("global"))
        {
            Some(participant) => crate::conversation_archive::ConversationArchiveStore::from_database(
                participant.database().clone(),
            ),
            None => crate::conversation_archive::ConversationArchiveStore::at_default_path(),
        }
        .map_err(anyhow::Error::msg)?;
        let terminal = crate::terminal::TerminalService::new();
        let scheduler_cancel_token = CancellationToken::new();
        let cron_runtime = Arc::new(crate::scheduler::CronRuntimeBinding::new(
            scheduler_cancel_token.clone(),
        ));
        #[cfg(feature = "channels")]
        let weixin_notifications = Arc::new(crate::weixin_cron::WeixinCronBinding::new(
            scheduler_cancel_token.clone(),
        ));

        Ok(Self {
            _business_runtime_authority: business_runtime_authority,
            connection: ConnectionState {
                agent,
                model_consumers,
                hitl_dispatcher,
                pool: None,
                conversation_binding: conversation_binding.clone(),
            },
            config: ConfigState {
                subagent_depth_defaults: subagent_depth_defaults.clone(),
                app_config: RwLock::new(app_config),
                app_config_revision: std::sync::Mutex::new(uuid::Uuid::new_v4().to_string()),
                active_model_id: RwLock::new(active_model_id),
                config_path: crate::config_watcher::resolve_config_save_path(None),
                web_config: RwLock::new(config),
                sandbox_config: RwLock::new(SandboxConfigData::default()),
                permission_mode: RwLock::new(
                    echo_agent::tools::permission::PermissionMode::Default,
                ),
                permission_rules: RwLock::new(Vec::new()),
                model_mutations: Mutex::new(ModelMutationOwnerState::default()),
                model_mutation_admission_open: std::sync::atomic::AtomicBool::new(true),
            },
            session: SessionState {
                analysis_runs: Arc::new(crate::product_data_io::AnalysisRunSupervisor::default()),
                product_data_io: product_data_io.clone(),
                foreground_turns: crate::foreground_turn::ForegroundTurnControl::default(),
            },
            plugins: PluginState {
                mcp_config: mcp_config_runtime,
                mcp_health: RwLock::new(HashMap::new()),
            },
            storage: StorageState {
                business_database: business_database.clone(),
                product_data_root,
                verified_application_files,
                artifact_config: initial_tool_output_artifacts.clone(),
                trace_store,
                conversation: conversation_binding,
                conversation_archive: Arc::new(conversation_archive),
                tool_executions: {
                    let repository = crate::tool_execution::ToolExecutionRepository::from_database(
                        business_database.clone(),
                    )
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                    repository.recover_running_after_owner_admission()
                        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                    repository.register_artifact_config(initial_tool_output_artifacts.clone());
                    Arc::new(repository)
                },
                chat_events: Arc::new(
                    crate::chat_event_log::ChatEventLog::from_database(business_database.clone())
                        .map_err(|error| anyhow::anyhow!(error.to_string()))?,
                ),
            },
            history: HistoryState {
                audit_logs: RwLock::new(Vec::new()),
                structured_extraction: Arc::new(
                    crate::structured_extraction::StructuredExtractionService,
                ),
            },
            scheduler: SchedulerState {
                runner: None,
                cancel_token: scheduler_cancel_token,
                cron_runtime,
                #[cfg(feature = "channels")]
                weixin_notifications,
                handle: Mutex::new(None),
            },
            tasks: TaskState {
                service: None,
                cancel_token: CancellationToken::new(),
                runtime: Some(task_runtime),
            },
            webhook: WebhookState {
                emitter: webhook_emitter,
            },
            observability: ObservabilityState {
                prompt_assembly: RwLock::new(None),
            },
            workspace: WorkspaceState {
                current: RwLock::new(None),
                runtimes: Arc::new(
                    crate::workspace::runtime::WorkspaceRuntimeRegistry::new_with_product_data_io(
                        product_data_io,
                    )
                    .with_subagent_depth_defaults(subagent_depth_defaults)
                    .with_terminal_service(terminal.clone()),
                ),
                global_conversation,
                transition: Arc::new(RwLock::new(())),
                transitioning: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                #[cfg(test)]
                transition_test_barrier: std::sync::Mutex::new(None),
                settlement: Mutex::new(None),
                last_transition: RwLock::new(None),
                global_execution_root: std::env::current_dir()
                    .unwrap_or_else(|_| std::path::PathBuf::from(".")),
                registry: Arc::new(WorkspaceRegistry::new().unwrap_or_else(|e| {
                    tracing::warn!("Failed to init workspace registry: {e}");
                    let fallback_dir = std::env::temp_dir().join("echo-workspaces");
                    WorkspaceRegistry::with_base_dir(fallback_dir.clone()).unwrap_or_else(
                        |fallback_error| {
                            tracing::warn!(
                                error = %fallback_error,
                                path = %fallback_dir.display(),
                                "Failed to create fallback workspace directory; registry writes may fail"
                            );
                            WorkspaceRegistry::without_initialization(fallback_dir)
                        },
                    )
                })),
            },
            skills_hub: Arc::new(RwLock::new(crate::skills_hub::SkillsHub::new())),
            extension_control: Arc::new(
                crate::extension_control::ExtensionControlService::default(),
            ),
            tool_control: Arc::new(crate::tool_control::ToolControlService::default()),
            review_integration: None,
            plugin_runtime: None,
            config_watcher: None,
            command_cell_runtime: None,
            terminal,
            agent_router: crate::agent_router::AgentRouter::at_default_root_with_database(
                business_database.clone(),
            )?,
            agent_control_wake: Arc::new(std::sync::OnceLock::new()),
            agent_control_ops: Arc::new(std::sync::OnceLock::new()),
            agent_control_binding: crate::agent_control::AgentControlBindingSlot::new(),
            agent_deliveries: Arc::new(crate::agent_router::AgentDeliverySupervisor::default()),
            workspace_delete_hook: None,
            #[cfg(test)]
            side_snapshot_barrier: tokio::sync::Mutex::new(None),
        })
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

    /// Persist one complete config snapshot to the immutable bootstrap source.
    fn save_app_config(
        &self,
        config: &crate::config::EkoConfig,
    ) -> std::result::Result<(), String> {
        crate::config::save_config_file(&self.config.config_path, config)
    }

    /// Upsert one configured model through the sole application-owned config
    /// mutation settlement path.
    pub async fn upsert_configured_model_owned(
        self: &Arc<Self>,
        mutation: ConfiguredModelMutation,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::UpsertModel(mutation))
            .await
    }

    /// Upsert one provider and refresh the active generation when it uses the
    /// edited provider.
    pub async fn upsert_model_provider_owned(
        self: &Arc<Self>,
        mutation: ModelProviderMutation,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::UpsertProvider(mutation))
            .await
    }

    /// Resolve an id or unambiguous model selector, persist it as the default,
    /// and publish the exact prepared client to primary and pooled agents.
    pub async fn set_default_model_owned(
        self: &Arc<Self>,
        selector: impl Into<String>,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::SetDefault(selector.into()))
            .await
    }

    /// Delete a configured model. Deleting the active default is accepted only
    /// when another enabled model has passed the real client preflight.
    pub async fn delete_configured_model_owned(
        self: &Arc<Self>,
        model_id: impl Into<String>,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::DeleteModel(model_id.into()))
            .await
    }

    /// Delete a provider after all of its models have been removed.
    pub async fn delete_model_provider_owned(
        self: &Arc<Self>,
        provider_id: impl Into<String>,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::DeleteProvider(provider_id.into()))
            .await
    }

    /// Serialize a broader EkoConfig edit with model mutations so a stale
    /// whole-config snapshot cannot overwrite an accepted model publication.
    /// When model runtime fields change, the active model is preflighted and
    /// republished within the same owned settlement.
    pub async fn update_app_config_owned<Update>(
        self: &Arc<Self>,
        reapply_active_model: bool,
        update: Update,
    ) -> Result<crate::config::EkoConfig, ModelMutationError>
    where
        Update: FnOnce(&mut crate::config::EkoConfig) -> Result<(), String> + Send + 'static,
    {
        self.run_owned_model_mutation(ModelMutationRequest::UpdateConfig {
            update: Box::new(update),
            reapply_active_model,
        })
        .await
        .map(|receipt| receipt.config)
    }

    /// Compare channel edits inside the existing config mutation owner, after
    /// earlier accepted publications; a preflight read alone would race.
    #[cfg(feature = "channels")]
    pub async fn update_channels_config_owned<Update>(
        self: &Arc<Self>,
        expected_revision: String,
        update: Update,
    ) -> Result<ModelMutationReceipt, ModelMutationError>
    where
        Update: FnOnce(&mut crate::config::ChannelsConfig) -> Result<(), String> + Send + 'static,
    {
        let state = Arc::clone(self);
        self.run_owned_model_mutation(ModelMutationRequest::UpdateConfig {
            reapply_active_model: false,
            update: Box::new(move |config| {
                if state.config.configuration_revision() != expected_revision {
                    return Err("Channel configuration changed; reload before saving".to_string());
                }
                update(&mut config.channels)
            }),
        })
        .await
    }

    async fn run_owned_model_mutation(
        self: &Arc<Self>,
        request: ModelMutationRequest,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        if !self
            .config
            .model_mutation_admission_open
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ModelMutationError::ShuttingDown);
        }
        let mut owner = self.config.model_mutations.lock().await;
        if !self
            .config
            .model_mutation_admission_open
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ModelMutationError::ShuttingDown);
        }
        if let ModelMutationOwnerLifecycle::Closed(_) = &owner.lifecycle {
            return Err(ModelMutationError::ShuttingDown);
        }
        owner.await_previous().await?;

        let state = Arc::clone(self);
        #[cfg(test)]
        let abort_for_test = matches!(&request, ModelMutationRequest::AbortSettlementForTest);
        let task = tokio::spawn(async move {
            #[cfg(test)]
            if matches!(&request, ModelMutationRequest::AbortSettlementForTest) {
                return std::future::pending::<Result<ModelMutationReceipt, ModelMutationError>>()
                    .await;
            }
            state.apply_model_mutation_inner(request).await
        });
        #[cfg(test)]
        if abort_for_test {
            task.abort();
        }
        let settlement = async move {
            task.await
                .map_err(|error| ModelMutationError::Settlement(error.to_string()))?
        }
        .boxed()
        .shared();
        owner.lifecycle = ModelMutationOwnerLifecycle::Running(settlement.clone());
        let result = settlement.await;
        owner.lifecycle = ModelMutationOwnerLifecycle::Settled(Box::new(result.clone().map(Some)));
        result
    }

    async fn apply_model_mutation_inner(
        &self,
        request: ModelMutationRequest,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        let current = self.config.app_config.read().await.clone();
        let active_model_id = self.config.active_model_id.read().await.clone();
        let mutation = prepare_model_mutation(&current, &active_model_id, request)?;
        let next_active_runtime = if mutation.deactivated {
            None
        } else if mutation.activated {
            Some(mutation.runtime.clone().ok_or_else(|| {
                ModelMutationError::Publication(
                    "active model mutation lost its runtime candidate".to_string(),
                )
            })?)
        } else {
            resolve_active_model_runtime(&mutation.config, &active_model_id)?
        };
        let pool_session_config = match next_active_runtime.as_ref() {
            Some(runtime) => {
                crate::model_config::session_config_for_runtime(&mutation.config, runtime)
                    .map_err(ModelMutationError::Publication)?
            }
            None => mutation.config.clone(),
        };
        let _workspace_generation = self.workspace.transition.write().await;
        let mut model_pools = self.connection.pool.iter().cloned().collect::<Vec<_>>();
        model_pools.extend(
            self.workspace
                .runtimes
                .loaded_execution_runtimes()
                .await
                .into_iter()
                .map(|(_, runtime)| runtime.pool()),
        );
        // The process-global pool owns the primary Agent's model consumers in
        // production. Its prepared pool publication already retains the
        // primary Agent write guard, so preparing the same Agent again here
        // would wait forever on that guard. Lightweight test pools may omit
        // those consumers; retain the direct publication fallback for them.
        let primary_owned_by_global_pool = match self.connection.pool.as_ref() {
            Some(pool) => pool.owns_primary_model_consumers().await,
            None => false,
        };
        let _foreground = if mutation.activated || mutation.deactivated {
            Some(
                self.session
                    .foreground_turns
                    .suspend_admission_if_idle()
                    .map_err(|error| ModelMutationError::Publication(error.to_string()))?,
            )
        } else {
            None
        };
        let (runtime, prepared) = if mutation.activated {
            let runtime = mutation.runtime.clone().ok_or_else(|| {
                ModelMutationError::Publication(
                    "active model mutation lost its runtime candidate".to_string(),
                )
            })?;
            let prepared = mutation.prepared.clone().ok_or_else(|| {
                ModelMutationError::Publication(
                    "active model mutation lost its prepared client".to_string(),
                )
            })?;
            (Some(runtime), Some(prepared))
        } else {
            (None, None)
        };
        let mut pool_publications = Vec::new();
        if let (Some(runtime), Some(prepared)) = (runtime.as_ref(), prepared.as_ref()) {
            for pool in &model_pools {
                pool_publications.push(
                    pool.prepare_model_publication(
                        pool_session_config.clone(),
                        runtime.clone(),
                        prepared.clone(),
                    )
                    .await
                    .map_err(ModelMutationError::Publication)?,
                );
            }
        }
        let pool_deactivation = if mutation.deactivated {
            let mut deactivations = Vec::new();
            for pool in &model_pools {
                deactivations.push(
                    pool.prepare_model_deactivation(pool_session_config.clone())
                        .await
                        .map_err(ModelMutationError::Publication)?,
                );
            }
            deactivations
        } else {
            Vec::new()
        };
        let primary_publication = if primary_owned_by_global_pool {
            None
        } else {
            match (runtime.as_ref(), prepared.as_ref()) {
                (Some(runtime), Some(prepared)) => {
                    let consumers = self.connection.model_consumers.clone().ok_or_else(|| {
                        ModelMutationError::Publication(
                            "primary model consumers are unavailable".to_string(),
                        )
                    })?;
                    Some(
                        crate::infra::prepare_agent_model_publication(
                            &self.connection.agent,
                            consumers,
                            runtime,
                            prepared,
                            crate::infra::effective_token_limit(&mutation.config, Some(runtime)),
                        )
                        .await
                        .map_err(ModelMutationError::Publication)?,
                    )
                }
                _ => None,
            }
        };
        let primary_deactivation = if mutation.deactivated && !primary_owned_by_global_pool {
            let consumers = self.connection.model_consumers.clone().ok_or_else(|| {
                ModelMutationError::Publication(
                    "primary model consumers are unavailable".to_string(),
                )
            })?;
            Some(
                crate::infra::prepare_agent_model_deactivation(&self.connection.agent, consumers)
                    .await,
            )
        } else {
            None
        };

        self.save_app_config(&mutation.config)
            .map_err(ModelMutationError::Persistence)?;
        // Publish only the default for future admissions. Never walk active
        // agents/runs and rewrite their captured delegation policy.
        let configuration_revision = uuid::Uuid::new_v4().to_string();
        {
            let mut config = self.config.app_config.write().await;
            *config = mutation.config.clone();
            *self
                .config
                .app_config_revision
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = configuration_revision.clone();
            self.config
                .subagent_depth_defaults
                .publish(mutation.config.max_subagent_depth);
        }

        if let Some(publication) = primary_publication {
            publication.commit().await;
        } else if let Some(deactivation) = primary_deactivation {
            deactivation.commit().await;
        }

        for publication in pool_publications {
            publication.commit().await;
        }
        for deactivation in pool_deactivation {
            deactivation.commit().await;
        }
        if !mutation.activated && !mutation.deactivated {
            for pool in model_pools {
                pool.update_app_config(pool_session_config.clone()).await;
            }
        }

        if let Some(runtime) = runtime.as_ref() {
            *self.config.active_model_id.write().await = runtime.id.clone();
            tracing::info!(
                model_id = %runtime.id,
                provider = %runtime.provider,
                model = %runtime.model,
                "active model mutation fully settled"
            );
        } else if mutation.deactivated {
            self.config.active_model_id.write().await.clear();
            tracing::info!("active model removed; agent requires model configuration");
        }
        Ok(ModelMutationReceipt {
            configuration_revision,
            config: mutation.config,
            model_id: mutation.model_id,
            runtime: mutation.runtime,
            activated: mutation.activated,
            deleted: mutation.deleted,
        })
    }

    /// Close model mutation admission and await an accepted settlement whose
    /// caller was dropped before application shutdown.
    pub async fn shutdown_model_mutations(&self) -> Result<(), ModelMutationError> {
        let mut owner = self.config.model_mutations.lock().await;
        let result = owner.await_previous().await;
        owner.lifecycle = ModelMutationOwnerLifecycle::Closed(result.clone());
        result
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

    pub async fn shutdown_command_cells(&self) -> Result<(), String> {
        match self.command_cell_runtime.as_ref() {
            Some(runtime) => runtime.shutdown().await,
            None => Ok(()),
        }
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

    /// Return the conversation store from the currently published workspace binding.
    pub async fn conversation_store(&self) -> Option<Arc<dyn ConversationStore>> {
        self.storage.conversation.read().await.store.clone()
    }

    /// Return archived conversation ids for one workspace projection.
    pub async fn archived_conversation_ids(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<String>, String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .conversation_visibility()?
            .archived_ids(workspace_id)
            .await
    }

    pub async fn archived_conversation_ids_for_page(
        &self,
        workspace_id: &str,
        conversation_ids: &[String],
    ) -> Result<Vec<String>, String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .conversation_visibility()?
            .archived_ids_for_page(workspace_id, conversation_ids)
            .await
    }

    async fn update_side_conversation_status(
        &self,
        runtime: &ScopedChatRuntime,
        workspace_id: &str,
        entries: &mut [crate::side_conversation::SideConversationEntry],
    ) -> Result<(), String> {
        for entry in entries {
            if !entry.degraded
                && !self
                    .session
                    .foreground_turns
                    .snapshots_for_conversation_scoped(workspace_id, &entry.conversation_id)
                    .map_err(|error| error.to_string())?
                    .is_empty()
            {
                entry.status = crate::side_conversation::SideConversationStatus::Running;
                continue;
            }
            let replay = runtime
                .chat_events()
                .replay(workspace_id, Some(&entry.conversation_id), "side-status", 0)
                .map_err(|error| error.to_string())?;
            if let Some((_, status)) = replay
                .events
                .iter()
                .filter_map(|event| match &event.payload {
                    crate::chat_driver::ChatDriverEvent::TurnStatus { status } => {
                        Some((event.sequence, status.as_str()))
                    }
                    _ => None,
                })
                .max_by_key(|(sequence, _)| *sequence)
            {
                entry.status = match status {
                    "idle" => crate::side_conversation::SideConversationStatus::Idle,
                    "running" | "thinking" | "using_tool" | "waiting_approval"
                    | "waiting_input" => crate::side_conversation::SideConversationStatus::Running,
                    "completed" => crate::side_conversation::SideConversationStatus::Completed,
                    "failed" => crate::side_conversation::SideConversationStatus::Failed,
                    "cancelled" => crate::side_conversation::SideConversationStatus::Cancelled,
                    _ => entry.status,
                };
            }
        }
        Ok(())
    }

    /// Page-local visibility lookup. It never runs transcript settlement or
    /// scans the conversation; unresolved provenance stays an explicit error.
    pub async fn internal_message_ids_for_history_page(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        expected_epoch: Option<u64>,
        page_message_ids: &[i64],
    ) -> Result<std::collections::BTreeSet<i64>, String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let epoch = store
            .get_projection_authority(conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .map(|authority| authority.epoch);
        if epoch != expected_epoch {
            return Err("history visibility epoch changed before classification".into());
        }
        let ids = runtime
            .conversation_visibility()?
            .internal_message_ids_for_page(
                workspace_id,
                conversation_id,
                expected_epoch,
                page_message_ids,
            )
            .await?;
        let after = store
            .get_projection_authority(conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .map(|authority| authority.epoch);
        if after != expected_epoch {
            return Err("history visibility epoch changed during classification".into());
        }
        Ok(ids)
    }

    pub async fn internal_message_ids_scoped(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<std::collections::BTreeSet<i64>, String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let epoch = store
            .get_projection_authority(conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .map(|authority| authority.epoch);
        runtime
            .conversation_visibility()?
            .ensure_internal_epoch(workspace_id, conversation_id, epoch)
            .await?;
        if runtime
            .conversation_visibility()?
            .pending_visibility_transfer(workspace_id, conversation_id)
            .await?
            .is_some()
        {
            let committed_epoch = epoch.ok_or_else(|| {
                "visibility transfer has no committed conversation epoch".to_string()
            })?;
            let rows = store
                .get_messages(conversation_id)
                .await
                .map_err(|error| error.to_string())?;
            runtime
                .conversation_visibility()?
                .settle_visibility_transfer(workspace_id, conversation_id, committed_epoch, &rows)
                .await?;
        }
        let pending = runtime
            .conversation_visibility()?
            .pending_internal_turns(workspace_id, conversation_id)
            .await?;
        if !pending.is_empty() {
            let messages = store
                .get_messages(conversation_id)
                .await
                .map_err(|error| error.to_string())?;
            let target = crate::agent_router::AgentAddress::new(
                crate::workspace::WorkspaceId::from_raw(workspace_id.to_string()),
                conversation_id.to_string(),
            );
            let records = self
                .agent_router
                .records(&target)
                .await
                .map_err(|error| error.to_string())?;
            for (delivery_id, intent) in pending {
                let record = records
                    .iter()
                    .find(|record| record.message_id == delivery_id)
                    .ok_or_else(|| {
                        format!("internal turn {delivery_id} lost its delivery record")
                    })?;
                let instruction = render_agent_delivery_instruction(&record.payload);
                let cutoff = record.turn_settled_at.unwrap_or_else(chrono::Utc::now);
                let committed = crate::conversation_archive::committed_internal_turn_ids(
                    &messages,
                    &intent,
                    &instruction,
                    cutoff,
                )?;
                match (record.drained, committed) {
                    (true, Some(ids)) => {
                        runtime
                            .conversation_visibility()?
                            .settle_internal_turn(workspace_id, conversation_id, &delivery_id, ids)
                            .await?
                    }
                    (false, None) if record.terminal => {
                        runtime
                            .conversation_visibility()?
                            .settle_internal_turn(
                                workspace_id,
                                conversation_id,
                                &delivery_id,
                                std::collections::BTreeSet::new(),
                            )
                            .await?
                    }
                    (_, None) if !record.terminal => continue,
                    _ => {
                        return Err(format!(
                            "internal turn {delivery_id} transcript provenance is ambiguous"
                        ));
                    }
                }
            }
        }
        runtime
            .conversation_visibility()?
            .internal_message_ids(workspace_id, conversation_id)
            .await
    }

    /// Update one conversation's EKO visibility projection.
    pub async fn set_conversation_archived(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        archived: bool,
    ) -> Result<(), String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .conversation_visibility()?
            .set_archived(workspace_id, conversation_id, archived)
            .await
    }

    pub async fn list_side_conversations_scoped(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<crate::side_conversation::SideConversationEntry>, String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let mut entries =
            crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router))
                .list_for_workspace(store, workspace_id)
                .await
                .map_err(|error| error.to_string())?;
        self.update_side_conversation_status(&runtime, workspace_id, &mut entries)
            .await?;
        Ok(entries)
    }

    pub async fn list_side_conversations_for_scoped_parents(
        &self,
        workspace_id: &str,
        parent_conversation_ids: &[String],
    ) -> Result<Vec<crate::side_conversation::SideConversationEntry>, String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let mut entries = crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router))
            .list_for_parents(store, workspace_id, parent_conversation_ids)
            .await
            .map_err(|error| error.to_string())?;
        self.update_side_conversation_status(&runtime, workspace_id, &mut entries)
            .await?;
        Ok(entries)
    }

    pub async fn prepare_side_conversation_model(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<bool, String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let relation =
            crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router))
                .relation_for_child(store, workspace_id, conversation_id)
                .await
                .map_err(|error| error.to_string())?;
        let Some(relation) = relation else {
            return Ok(false);
        };
        if let Some(pool) = runtime.pool() {
            pool.configure_side_conversation(conversation_id, relation.model_id.as_deref())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(true)
    }

    pub async fn create_side_conversation_owned(
        self: &Arc<Self>,
        request: crate::side_conversation::SideConversationCreateRequest,
    ) -> Result<crate::side_conversation::SideConversationLaunchPreparation, String> {
        let runtime = self
            .chat_runtime_for_scope(&request.workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let service =
            crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router));
        let child_id =
            crate::side_conversation::SideConversationService::child_id_for_request(&request)
                .map_err(|error| error.to_string())?;
        let _parent_identity = runtime
            .deletions
            .acquire_identity(&request.parent_conversation_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .deletions
            .ensure_admission_allowed(
                &request.parent_conversation_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await
            .map_err(|error| error.to_string())?;
        let _child_identity = runtime
            .deletions
            .acquire_identity(&child_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .deletions
            .ensure_admission_allowed(&child_id, Some(runtime.workspace_io_receipt()))
            .await
            .map_err(|error| error.to_string())?;
        let mut consistent_snapshot = None;
        for _ in 0..3 {
            let before = store
                .get_projection_authority(&request.parent_conversation_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "parent conversation has no managed projection epoch".to_string())?;
            let hidden_before = self
                .internal_message_ids_scoped(&request.workspace_id, &request.parent_conversation_id)
                .await?;
            let pending_before = runtime
                .conversation_visibility()?
                .pending_internal_turns(&request.workspace_id, &request.parent_conversation_id)
                .await?;
            #[cfg(test)]
            if let Some((entered, release)) = self.side_snapshot_barrier.lock().await.take() {
                let _ = entered.send(());
                let _ = release.await;
            }
            let captured = store
                .get_messages(&request.parent_conversation_id)
                .await
                .map_err(|error| error.to_string())?;
            let hidden_after = self
                .internal_message_ids_scoped(&request.workspace_id, &request.parent_conversation_id)
                .await?;
            let pending_after = runtime
                .conversation_visibility()?
                .pending_internal_turns(&request.workspace_id, &request.parent_conversation_id)
                .await?;
            let after = store
                .get_projection_authority(&request.parent_conversation_id)
                .await
                .map_err(|error| error.to_string())?;
            if after.as_ref() == Some(&before)
                && hidden_before == hidden_after
                && pending_before.is_empty()
                && pending_after.is_empty()
            {
                consistent_snapshot = Some((hidden_after, captured));
                break;
            }
        }
        let (hidden_message_ids, captured_messages) = consistent_snapshot.ok_or_else(|| {
            "parent conversation changed while capturing the Side snapshot".to_string()
        })?;
        let prompt = request.prompt.trim().to_string();
        let creation = service
            .create_with_hidden_messages(
                Arc::clone(&store),
                request,
                &hidden_message_ids,
                Some(captured_messages),
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok(
            crate::side_conversation::SideConversationLaunchPreparation {
                admission: crate::side_conversation::SideConversationLaunchAdmission {
                    workspace_id: creation.entry.workspace_id.clone(),
                    parent_conversation_id: creation.entry.parent_conversation_id.clone(),
                    conversation_id: child_id,
                    _parent_identity,
                    _child_identity,
                },
                creation,
                prompt,
            },
        )
    }

    pub async fn prepare_side_conversation_retry(
        self: &Arc<Self>,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<crate::side_conversation::SideConversationLaunchPreparation, String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let service =
            crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router));
        let initial_entry = service
            .relation_for_child(Arc::clone(&store), workspace_id, conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "conversation is not a Side Conversation".to_string())?;
        let parent_identity = runtime
            .deletions
            .acquire_identity(&initial_entry.parent_conversation_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .deletions
            .ensure_admission_allowed(
                &initial_entry.parent_conversation_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await
            .map_err(|error| error.to_string())?;
        let child_identity = runtime
            .deletions
            .acquire_identity(conversation_id)
            .await
            .map_err(|error| error.to_string())?;
        runtime
            .deletions
            .ensure_admission_allowed(conversation_id, Some(runtime.workspace_io_receipt()))
            .await
            .map_err(|error| error.to_string())?;
        let entry = service
            .relation_for_child(Arc::clone(&store), workspace_id, conversation_id)
            .await
            .map_err(|error| error.to_string())?
            .filter(|entry| {
                entry.parent_conversation_id == initial_entry.parent_conversation_id
                    && entry.group_id == initial_entry.group_id
            })
            .ok_or_else(|| "Side Conversation relation changed before retry".to_string())?;
        let parent_conversation_id = entry.parent_conversation_id.clone();
        let creation = crate::side_conversation::SideConversationCreateReceipt {
            entry,
            duplicate: true,
        };
        let prompt = service
            .initial_prompt_for_child(workspace_id, conversation_id)
            .await;
        Ok(
            crate::side_conversation::SideConversationLaunchPreparation {
                admission: crate::side_conversation::SideConversationLaunchAdmission {
                    workspace_id: workspace_id.to_string(),
                    parent_conversation_id,
                    conversation_id: conversation_id.to_string(),
                    _parent_identity: parent_identity,
                    _child_identity: child_identity,
                },
                creation,
                prompt: prompt.map_err(|error| error.to_string())?,
            },
        )
    }

    pub async fn begin_side_conversation_gui_turn(
        &self,
        admission: crate::side_conversation::SideConversationLaunchAdmission,
        turn_id: impl Into<String>,
    ) -> Result<
        crate::foreground_turn::ForegroundTurnLease,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let runtime = self
            .chat_runtime_for_scope(&admission.workspace_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        runtime
            .deletions
            .ensure_admission_allowed(
                &admission.parent_conversation_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await?;
        runtime
            .deletions
            .ensure_admission_allowed(
                &admission.conversation_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await?;
        let store = runtime
            .conversation_store()
            .ok_or(crate::conversation_deletion::ConversationDeletionError::StoreUnavailable)?;
        let relation =
            crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router))
                .relation_for_child(store, &admission.workspace_id, &admission.conversation_id)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        error.to_string(),
                    )
                })?
                .filter(|entry| entry.parent_conversation_id == admission.parent_conversation_id)
                .ok_or_else(|| {
                    crate::conversation_deletion::ConversationDeletionError::NotFound(
                        admission.conversation_id.clone(),
                    )
                })?;
        let lease = self
            .session
            .foreground_turns
            .begin_scoped(
                &relation.workspace_id,
                crate::foreground_turn::ForegroundTurnSurface::Gui,
                &relation.conversation_id,
                turn_id,
            )
            .map_err(crate::conversation_deletion::ConversationDeletionError::Foreground)?;
        runtime.bind_tool_projection_owner(&lease)?;
        Ok(lease)
    }

    pub async fn mark_side_conversation_viewed(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<bool, String> {
        crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router))
            .mark_viewed(workspace_id, conversation_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn set_side_conversation_launch_error(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        launch_error: Option<String>,
    ) -> Result<crate::side_conversation::SideConversationEntry, String> {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router))
            .set_launch_error(store, workspace_id, conversation_id, launch_error)
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn update_side_conversation_model(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        model_id: Option<String>,
    ) -> Result<crate::side_conversation::SideConversationEntry, String> {
        if let Some(selector) = model_id.as_deref() {
            let app_config = self.config.app_config.read().await;
            crate::model_config::resolve_runtime_model(&app_config, Some(selector))
                .map_err(|error| error.to_string())?;
        }
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .conversation_store()
            .ok_or_else(|| "conversation store is unavailable".to_string())?;
        let entry =
            crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router))
                .update_model(store, workspace_id, conversation_id, model_id)
                .await
                .map_err(|error| error.to_string())?;
        if let Some(pool) = runtime.pool() {
            pool.configure_side_conversation(conversation_id, entry.model_id.as_deref())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(entry)
    }

    pub async fn cancel_conversation_turn_scoped(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<bool, String> {
        self.cancel_conversation_turn_for_delete(workspace_id, conversation_id)
            .await
            .map_err(|error| error.to_string())
    }

    /// Create a conversation under the same identity lock used by aggregate deletion.
    pub async fn create_conversation_owned(
        &self,
        conversation: NewConversation,
    ) -> std::result::Result<Conversation, crate::conversation_deletion::ConversationDeletionError>
    {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self.current_chat_runtime_inner().await.map_err(|error| {
            crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                error.to_string(),
            )
        })?;
        runtime.create_conversation(conversation).await
    }

    /// Ensure a conversation under the same identity lock used by aggregate deletion.
    pub async fn ensure_conversation_owned(
        &self,
        conversation: NewConversation,
    ) -> std::result::Result<Conversation, crate::conversation_deletion::ConversationDeletionError>
    {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self.current_chat_runtime_inner().await.map_err(|error| {
            crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                error.to_string(),
            )
        })?;
        runtime.ensure_conversation(conversation).await
    }

    /// Begin a real user turn through the durable conversation admission boundary.
    pub async fn begin_conversation_turn_owned(
        &self,
        surface: crate::foreground_turn::ForegroundTurnSurface,
        conversation_id: &str,
        turn_id: impl Into<String>,
    ) -> std::result::Result<
        crate::foreground_turn::ForegroundTurnLease,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self.current_chat_runtime_inner().await.map_err(|error| {
            crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                error.to_string(),
            )
        })?;
        let lease = runtime
            .deletions
            .begin_foreground_turn_scoped(
                &self.session.foreground_turns,
                runtime.execution_scope().workspace_id(),
                surface,
                conversation_id,
                turn_id,
                Some(runtime.workspace_io_receipt()),
            )
            .await?;
        runtime.bind_tool_projection_owner(&lease)?;
        Ok(lease)
    }

    /// Delete every application-owned projection before retiring transcript authority.
    pub async fn delete_conversation_owned(
        &self,
        conversation_id: &str,
    ) -> std::result::Result<
        crate::conversation_deletion::ConversationDeletionReceipt,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self.current_chat_runtime_inner().await.map_err(|error| {
            crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                error.to_string(),
            )
        })?;
        self.delete_conversation_tree_with_runtime(&runtime, conversation_id, None)
            .await
    }

    /// Delete one exact workspace conversation without consulting UI focus.
    pub async fn delete_conversation_scoped(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> std::result::Result<
        crate::conversation_deletion::ConversationDeletionReceipt,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        self.delete_conversation_tree_with_runtime(&runtime, conversation_id, None)
            .await
    }

    async fn delete_conversation_tree_with_runtime(
        &self,
        runtime: &ScopedChatRuntime,
        conversation_id: &str,
        admission: Option<crate::managed_conversation::ManagedConversationAdmission>,
    ) -> std::result::Result<
        crate::conversation_deletion::ConversationDeletionReceipt,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let store = runtime
            .conversation_store()
            .ok_or(crate::conversation_deletion::ConversationDeletionError::StoreUnavailable)?;
        let workspace_id = runtime.execution_scope().workspace_id();
        let service =
            crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router));
        let handoff_owned = admission.is_some();
        let (identity, source_suspension) = match admission {
            Some(admission)
                if admission.matches(runtime.execution_scope().workspace_id(), conversation_id) =>
            {
                let (identity, suspension) = admission.into_parts();
                (identity, Some(suspension))
            }
            Some(_) => {
                return Err(
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        "deletion admission does not match source identity".to_string(),
                    ),
                );
            }
            None => (
                runtime.deletions.acquire_identity(conversation_id).await?,
                None,
            ),
        };
        if !handoff_owned
            && self
                .storage
                .conversation_archive
                .has_pending_handoff_for(workspace_id, conversation_id, runtime.sqlite_database().map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?.database_id()).await
                .map_err(
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore,
                )?
        {
            return Err(
                crate::conversation_deletion::ConversationDeletionError::HandoffPending(
                    conversation_id.to_string(),
                ),
            );
        }
        let relation = service
            .relation_for_child(Arc::clone(&store), workspace_id, conversation_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        if relation.as_ref().is_some_and(|entry| entry.degraded) {
            self.cancel_conversation_turn_for_delete(workspace_id, conversation_id)
                .await?;
            self.delete_degraded_side_relation(runtime, &service, workspace_id, conversation_id)
                .await?;
            return Ok(crate::conversation_deletion::ConversationDeletionReceipt {
                conversation_id: conversation_id.to_string(),
                resumed: false,
                cleanup_pending: false,
            });
        }
        if relation.is_some() {
            self.cancel_conversation_turn_for_delete(workspace_id, conversation_id)
                .await?;
            let receipt = self
                .delete_conversation_with_identity(
                    runtime,
                    conversation_id,
                    identity,
                    source_suspension,
                )
                .await?;
            service
                .remove_relation(workspace_id, conversation_id)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        error.to_string(),
                    )
                })?;
            return Ok(receipt);
        }

        let children = service
            .list_for_parent(Arc::clone(&store), workspace_id, conversation_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        let mut child_cleanup_pending = false;
        for child in children {
            let child_identity = runtime
                .deletions
                .acquire_identity(&child.conversation_id)
                .await?;
            let child_exists = store
                .get_conversation(&child.conversation_id)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        error.to_string(),
                    )
                })?
                .is_some();
            if !child_exists {
                self.delete_degraded_side_relation(
                    runtime,
                    &service,
                    workspace_id,
                    &child.conversation_id,
                )
                .await?;
                drop(child_identity);
                continue;
            }
            self.cancel_conversation_turn_for_delete(workspace_id, &child.conversation_id)
                .await?;
            let child_receipt = self
                .delete_conversation_with_identity(
                    runtime,
                    &child.conversation_id,
                    child_identity,
                    None,
                )
                .await?;
            child_cleanup_pending |= child_receipt.cleanup_pending;
            service
                .remove_relation(workspace_id, &child.conversation_id)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                        error.to_string(),
                    )
                })?;
        }
        self.cancel_conversation_turn_for_delete(workspace_id, conversation_id)
            .await?;
        let mut receipt = self
            .delete_conversation_with_identity(
                runtime,
                conversation_id,
                identity,
                source_suspension,
            )
            .await?;
        receipt.cleanup_pending |= child_cleanup_pending;
        Ok(receipt)
    }

    async fn delete_degraded_side_relation(
        &self,
        runtime: &ScopedChatRuntime,
        service: &crate::side_conversation::SideConversationService,
        workspace_id: &str,
        conversation_id: &str,
    ) -> std::result::Result<(), crate::conversation_deletion::ConversationDeletionError> {
        let target = crate::agent_router::AgentAddress::new(
            crate::workspace::WorkspaceId::from_raw(workspace_id.to_string()),
            conversation_id.to_string(),
        );
        let router_retirement = self
            .agent_router
            .begin_target_retirement(target.clone())
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::AgentRouter(
                    error.to_string(),
                )
            })?;
        let delivery_retirement =
            self.agent_deliveries
                .retire_target(target)
                .await
                .map_err(|error| {
                    crate::conversation_deletion::ConversationDeletionError::AgentRouter(
                        error.to_string(),
                    )
                })?;
        router_retirement.purge().await.map_err(|error| {
            crate::conversation_deletion::ConversationDeletionError::AgentRouter(error.to_string())
        })?;
        service
            .remove_relation(workspace_id, conversation_id)
            .await
            .map_err(|error| {
                crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                    error.to_string(),
                )
            })?;
        runtime
            .conversation_visibility()
            .map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?
            .remove(workspace_id, conversation_id)
            .await
            .map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?;
        drop(delivery_retirement);
        drop(router_retirement);
        Ok(())
    }

    async fn cancel_conversation_turn_for_delete(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> std::result::Result<bool, crate::conversation_deletion::ConversationDeletionError> {
        let snapshots = self
            .session
            .foreground_turns
            .snapshots_for_conversation_scoped(workspace_id, conversation_id)?;
        let Some(snapshot) = snapshots.first() else {
            return Ok(false);
        };
        if snapshots.len() != 1 {
            return Err(
                crate::conversation_deletion::ConversationDeletionError::Foreground(
                    crate::foreground_turn::ForegroundTurnError::ActiveConversationTurns {
                        conversation_id: conversation_id.to_string(),
                    },
                ),
            );
        }
        let waiter = self.session.foreground_turns.request_root_cancel_scoped(
            workspace_id,
            snapshot.surface,
            conversation_id,
            &snapshot.root_turn_id,
        )?;
        waiter.wait().await?;
        Ok(true)
    }

    async fn delete_conversation_with_identity(
        &self,
        runtime: &ScopedChatRuntime,
        conversation_id: &str,
        identity: crate::conversation_deletion::ConversationIdentityGuard,
        suspension: Option<crate::foreground_turn::ForegroundConversationSuspension>,
    ) -> std::result::Result<
        crate::conversation_deletion::ConversationDeletionReceipt,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let artifact_config = runtime
            .primary_agent()
            .read(|agent| agent.tool_output_artifacts())
            .await;
        let receipt = runtime
            .deletions
            .delete_with_identity(
                identity,
                suspension,
                runtime.execution_scope().workspace_id(),
                conversation_id,
                runtime.conversation_store(),
                runtime.pool(),
                runtime.task_runtime(),
                runtime.tool_executions(),
                runtime.chat_events(),
                runtime.runtime_state_store(),
                &self.session.foreground_turns,
                Arc::clone(&self.agent_router),
                Arc::clone(&self.agent_deliveries),
                artifact_config,
                runtime.workspace_io_receipt(),
            )
            .await?;
        runtime
            .conversation_visibility()
            .map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?
            .remove(runtime.execution_scope().workspace_id(), conversation_id)
            .await
            .map_err(crate::conversation_deletion::ConversationDeletionError::ConversationStore)?;
        Ok(receipt)
    }

    /// Resume finalizer cleanup that crossed the transcript commit boundary.
    pub async fn recover_committed_conversation_deletions(
        &self,
    ) -> std::result::Result<
        Vec<crate::conversation_deletion::ConversationDeletionReceipt>,
        crate::conversation_deletion::ConversationDeletionError,
    > {
        let _workspace = self.workspace.transition.read().await;
        let runtime = self.current_chat_runtime_inner().await.map_err(|error| {
            crate::conversation_deletion::ConversationDeletionError::ConversationStore(
                error.to_string(),
            )
        })?;
        let store = runtime
            .conversation_store()
            .ok_or(crate::conversation_deletion::ConversationDeletionError::StoreUnavailable)?;
        let artifact_config = runtime
            .primary_agent()
            .read(|agent| agent.tool_output_artifacts())
            .await;
        let receipts = runtime
            .deletions
            .recover_committed_deletions(
                crate::conversation_deletion::ConversationDeletionRecoveryContext {
                    workspace_id: runtime.execution_scope().workspace_id().to_string(),
                    conversation_store: store,
                    runtime_state: runtime.runtime_state_store(),
                    agent_pool: runtime.pool(),
                    task_runtime: runtime.task_runtime(),
                    tool_executions: runtime.tool_executions(),
                    chat_events: runtime.chat_events(),
                    foreground_turns: self.session.foreground_turns.clone(),
                    artifact_config,
                    workspace_io_receipt: runtime.workspace_io_receipt(),
                    agent_router: Arc::clone(&self.agent_router),
                    agent_deliveries: Arc::clone(&self.agent_deliveries),
                },
            )
            .await?;
        for receipt in &receipts {
            runtime
                .conversation_visibility()
                .map_err(
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore,
                )?
                .remove(
                    runtime.execution_scope().workspace_id(),
                    &receipt.conversation_id,
                )
                .await
                .map_err(
                    crate::conversation_deletion::ConversationDeletionError::ConversationStore,
                )?;
        }
        Ok(receipts)
    }

    pub async fn recover_pending_conversation_handoffs(self: &Arc<Self>) -> Result<(), String> {
        let pending = self.storage.conversation_archive.pending_handoffs().await?;
        for intent in pending {
            let operation_id = intent.operation_id.clone();
            let request = crate::agent_control::AgentHandoffRequest {
                workspace_id: intent.source_workspace_id,
                destination_workspace_id: intent.destination_workspace_id,
                conversation_id: intent.conversation_id,
                follow_up: intent.follow_up,
            };
            let result = crate::agent_control::AgentControlAppOps::handoff_conversation(
                &AppStateAgentControlOps::new(self),
                request,
            )
            .await;
            if let Err(error) = result
                && self
                    .storage
                    .conversation_archive
                    .handoff(&operation_id)
                    .await?
                    .is_some()
            {
                return Err(format!("handoff {operation_id} recovery failed: {error}"));
            }
        }
        Ok(())
    }

    /// Set the agent pool for multi-conversation parallel execution.
    ///
    /// Call this **before** wrapping in `Arc`.
    pub fn set_pool(&mut self, pool: Arc<crate::agent_pool::AgentPool>) {
        self.tool_control = pool.tool_control();
        self.connection.pool = Some(pool);
    }

    /// 启动定时任务调度器，可选 Store 后端。
    ///
    /// Deliberately private: the only startup entry is
    /// [`Self::start_scheduler_and_task_service`], so no surface can start the
    /// scheduler while skipping TaskRun boot recovery.
    async fn start_scheduler_with_store(
        &mut self,
        backend: Option<Arc<dyn echo_agent::memory::Store>>,
    ) -> echo_agent::error::Result<()> {
        if self.scheduler.runner.is_some() {
            return Ok(());
        }
        // Definition and occurrence rows stay in the global scheduler database.
        // Each occurrence's captured workspace resolves its own TaskRuntime
        // owner when it fires; GUI focus never retargets an admitted task.
        let schedule_database = self.global_chat_runtime().business_database();
        let schedule_store: Arc<dyn echo_agent::scheduler::ScheduleStore> = Arc::new(
            crate::scheduler::open_business_schedule_store(&schedule_database)
                .map(|store| store.with_authoritative_definitions())
                .map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "open scheduler business store: {error}"
                    ))
                })?,
        );
        let backend = match backend {
            Some(backend) => backend,
            None => Arc::new(crate::scheduler::SqliteCronDefinitionStore::for_database(
                schedule_database.clone(),
            )?) as Arc<dyn echo_agent::memory::Store>,
        };
        // Explicit new-format composition never invokes file migration. The
        // database path is only the shared mutation-owner anchor, never a file backend.
        let store = crate::scheduler::CronTaskStore::from_store(backend)
            .with_path(schedule_database.path().to_path_buf());
        // Phase C: pass the agent pool so each cron run acquires its OWN
        // per-run agent (worktree working_dir binding is per-run, fixing the
        // latent override bug where overlapping cron runs clobbered the shared
        // agent's working_dir). Falls back to the shared primary agent when no
        // pool is configured.
        #[cfg(feature = "channels")]
        let notifications = Some(self.scheduler.weixin_notifications.clone()
            as Arc<dyn crate::tasks::task_runtime::weixin_delivery::WeixinCronDelivery>);
        #[cfg(not(feature = "channels"))]
        let notifications = None;
        let runner = crate::scheduler::runner::new_scheduler_runner_for_runtime(
            store,
            self.scheduler.cancel_token.clone(),
            self.scheduler.cron_runtime.clone(),
            Some(self.webhook.emitter.clone()),
            notifications,
            schedule_store,
        )
        .await?;
        let runner = Arc::new(runner);
        let handle = runner.clone().spawn();
        *self.scheduler.handle.get_mut() = Some(handle);
        self.scheduler.runner = Some(runner);
        tracing::info!("Scheduler runner started");
        Ok(())
    }

    /// Cancel the scheduler loop and await any in-flight cron fire.
    ///
    /// Repeated calls are harmless. The framework handle is process-scoped and
    /// workspace host execution remains independently owned.
    pub async fn shutdown_scheduler(&self) -> echo_agent::error::Result<()> {
        self.scheduler.shutdown().await
    }

    /// Validate a user task's captured workspace before it becomes durable.
    ///
    /// The scheduler resolves this workspace at fire time; rejecting an unknown
    /// ID here prevents a task that can only fail later. The legacy `global`
    /// workspace is the scheduler's own default and always valid.
    pub fn validate_scheduler_workspace_id(&self, workspace_id: &str) -> Result<(), String> {
        if workspace_id == "global" {
            return Ok(());
        }
        if workspace_id.is_empty() || workspace_id.trim() != workspace_id {
            return Err("scheduled task workspace must be a non-empty trimmed string".to_string());
        }
        let workspaces = self
            .workspace
            .registry
            .list()
            .map_err(|error| format!("list workspaces: {error}"))?;
        if workspaces
            .iter()
            .any(|workspace| workspace.id.as_str() == workspace_id)
        {
            Ok(())
        } else {
            Err(format!("workspace '{workspace_id}' is not registered"))
        }
    }

    /// Bind or clear one user task's IM notification destination through the
    /// original channel configuration owner.
    pub async fn configure_scheduler_notification(
        self: &Arc<Self>,
        request: crate::scheduler::notifications::SchedulerNotificationRequest,
    ) -> Result<crate::scheduler::notifications::SchedulerNotificationOutcome, String> {
        #[cfg(feature = "channels")]
        {
            self.scheduler
                .weixin_notifications
                .configure_task_notification(&request)
                .await
        }
        #[cfg(not(feature = "channels"))]
        {
            let _ = request;
            Err("IM channels are not enabled in this build".to_string())
        }
    }

    /// Current notification channel binding of a user task, if any.
    pub async fn describe_scheduler_notification(
        &self,
        task_id: &str,
        definition_id: &str,
    ) -> Result<Option<String>, String> {
        #[cfg(feature = "channels")]
        {
            self.scheduler
                .weixin_notifications
                .describe_task_notification(task_id, definition_id)
                .await
        }
        #[cfg(not(feature = "channels"))]
        {
            let _ = (task_id, definition_id);
            Err("IM channels are not enabled in this build".to_string())
        }
    }

    /// Register the model-facing scheduled-task tools on the shared Agent
    /// ToolManager. The tools use only the existing scheduler runner,
    /// notification configuration owner and the current invocation resources.
    pub async fn register_scheduler_tools(self: &Arc<Self>) {
        let Some(runner) = self.scheduler.runner.clone() else {
            tracing::warn!("scheduled task tools require a running scheduler");
            return;
        };
        let notifications: Arc<dyn crate::scheduler::tools::SchedulerNotificationPort> =
            Arc::new(Arc::downgrade(self));
        let service = Arc::new(crate::scheduler::tools::SchedulerToolService::new(
            runner,
            notifications,
        ));
        let tools = crate::scheduler::tools::scheduler_tools(service);
        let agent = self.connection.primary_agent();
        agent
            .write(move |agent| {
                for tool in tools {
                    agent.add_tool(tool);
                }
                crate::subagent_prompt::refresh_primary_system_prompt(
                    agent,
                    &crate::tool_exposure::disabled_tools(),
                );
            })
            .await;
    }

    /// Sole startup entry for the scheduler and TaskRun recovery.
    ///
    /// The fallible scheduler starts before TaskRun recovery is admitted, then
    /// the background task service and pool monitor start only after both
    /// owners exist. Cron delivery retains its original occurrence owner;
    /// boot reconciliation marks ownerless active runs interrupted and never
    /// resumes their old calls. The startup order remains unchanged.
    ///
    /// TaskRun recovery converges on [`Self::reconcile_task_runs_at_boot`],
    /// which delegates to the per-store [`TaskRunBootReconciler`] singleflight —
    /// the same implementation used by lazy workspace open and by
    /// `BackgroundTaskService`. No second recovery path may be added here.
    pub async fn start_scheduler_and_task_service(
        &mut self,
        backend: Option<Arc<dyn echo_agent::memory::Store>>,
    ) -> echo_agent::error::Result<()> {
        self.start_scheduler_with_store(backend).await?;
        let report = self.reconcile_task_runs_at_boot().await;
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
        self.start_task_service().await;
        if let Some(pool) = self.connection.pool.as_ref() {
            pool.spawn_cleanup_monitor().await;
        }
        Ok(())
    }

    /// Reconcile notification debt only after the original channel-start
    /// owner has installed its GUI/HITL factory and attempted configured
    /// transport startup. The caller retains that startup/lifecycle receipt.
    /// Every candidate comes from the original completed TaskRun admission;
    /// current GUI workspace and mutable notification config are not consulted.
    #[cfg(feature = "channels")]
    pub async fn recover_weixin_notifications_after_channel_start(
        &self,
        sender: Arc<dyn crate::tasks::task_runtime::weixin_delivery::WeixinCronDelivery>,
        cancel: &CancellationToken,
    ) -> crate::tasks::task_runtime::weixin_delivery::WeixinNotificationRecoveryReport {
        use crate::tasks::task_runtime::weixin_delivery::WeixinNotificationRecoveryReport;
        let mut report = WeixinNotificationRecoveryReport::default();
        if let Some(store) = self.tasks.runtime.clone() {
            report.merge(
                store
                    .recover_weixin_notifications(sender.clone(), cancel)
                    .await,
            );
        }
        let registry = Arc::clone(&self.workspace.registry);
        let workspaces = match self
            .session
            .product_data_io
            .run(
                "list original workspaces for Weixin notification recovery",
                move || registry.list(),
            )
            .await
        {
            Ok(Ok(workspaces)) => workspaces,
            Ok(Err(error)) => {
                report.pending.push(format!("workspace registry: {error}"));
                return report;
            }
            Err(error) => {
                report
                    .pending
                    .push(format!("workspace registry owner: {error}"));
                return report;
            }
        };
        for workspace in workspaces {
            if !self
                .workspace
                .runtimes
                .can_open_in_background(&workspace)
                .await
            {
                continue;
            }
            if cancel.is_cancelled() {
                report.pending.push(
                    "original channel-start recovery cancelled; frozen admissions remain pending"
                        .to_string(),
                );
                break;
            }
            report.merge(
                self.recover_weixin_notification_scope(workspace, sender.clone(), cancel)
                    .await,
            );
        }
        report
    }

    #[cfg(feature = "channels")]
    async fn recover_weixin_notification_scope(
        &self,
        workspace: crate::workspace::Workspace,
        sender: Arc<dyn crate::tasks::task_runtime::weixin_delivery::WeixinCronDelivery>,
        cancel: &CancellationToken,
    ) -> crate::tasks::task_runtime::weixin_delivery::WeixinNotificationRecoveryReport {
        let mut report =
            crate::tasks::task_runtime::weixin_delivery::WeixinNotificationRecoveryReport::default(
            );
        let workspace_id = workspace.id.to_string();
        let (host, control_lease) =
            match self.workspace.runtimes.get_or_open_control(workspace).await {
                Ok(binding) => binding,
                Err(error) => {
                    report
                        .pending
                        .push(format!("workspace {workspace_id}: {error}"));
                    return report;
                }
            };
        let store = match host.task_runtime().await {
            Ok(store) => store,
            Err(error) => {
                report
                    .pending
                    .push(format!("workspace {workspace_id}: {error}"));
                return report;
            }
        };
        // Hold the same original scoped control lease through physical
        // send settlement; workspace deletion cannot overtake recovery.
        report.merge(
            store
                .recover_weixin_notifications_with_workspace(
                    sender.clone(),
                    cancel,
                    Some(control_lease.io_lifetime()),
                )
                .await,
        );
        drop(control_lease);
        report
    }

    async fn reconcile_hitl_scope(
        &self,
        workspace_id: &str,
        log: Arc<crate::chat_event_log::ChatEventLog>,
        store: Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
        report: &mut TaskRunBootReport,
    ) {
        let Some(database) = store.sqlite_database() else {
            return;
        };
        let workspace = workspace_id.to_owned();
        let foreground = self.session.foreground_turns.clone();
        let recovered = self
            .session
            .product_data_io
            .run("recover original pending HITL requests", move || {
                if !database.same_owner(&log.sqlite_database().map_err(|error| error.to_string())?)
                {
                    return Err(
                        "HITL recovery and task runtime have different original SQLite owners"
                            .to_owned(),
                    );
                }
                let mut scope_cursor = None::<String>;
                let mut changed = 0usize;
                loop {
                    let scopes = log
                        .active_hitl_scopes(&workspace, scope_cursor.as_deref(), 512)
                        .map_err(|error| error.to_string())?;
                    for conversation in scopes.conversations {
                        let mut cursor = None::<String>;
                        loop {
                            let page = log
                                .active_hitl_requests(
                                    &workspace,
                                    &conversation,
                                    cursor.as_deref(),
                                    512,
                                )
                                .map_err(|error| error.to_string())?;
                            for request in page.requests {
                                if request.status
                                    != crate::chat_event_log::HitlRequestStatus::Pending
                                {
                                    continue;
                                }
                                let identity = &request.receipt.identity;
                                // Standalone transports without an application run retain
                                // their explicit recovery contract; a cold log never guesses.
                                let Some(run_id) = identity.scope.run_id.as_deref() else {
                                    continue;
                                };
                                if store
                                    .has_current_process_unsettled_owner(run_id)
                                    .map_err(|error| error.to_string())?
                                {
                                    continue;
                                }
                                let live = foreground
                                    .snapshots_for_conversation_scoped(&workspace, &conversation)
                                    .map_err(|error| error.to_string())?
                                    .iter()
                                    .any(|turn| {
                                        turn.run_id.as_deref() == Some(run_id)
                                            && identity.scope.turn_id.as_deref()
                                                == Some(turn.active_turn_id.as_str())
                                    });
                                if live {
                                    continue;
                                }
                                if log
                                    .mark_hitl_request_unknown(&request.receipt, request.revision)
                                    .map_err(|error| error.to_string())?
                                {
                                    changed = changed.saturating_add(1);
                                }
                            }
                            if !page.has_more {
                                break;
                            }
                            let next = page.next_after.ok_or_else(|| {
                                "pending HITL page has no progress cursor".to_owned()
                            })?;
                            if cursor.as_ref() == Some(&next) {
                                return Err("pending HITL page did not advance".into());
                            }
                            cursor = Some(next);
                        }
                    }
                    if !scopes.has_more {
                        break;
                    }
                    let next = scopes
                        .next_after
                        .ok_or_else(|| "active HITL scopes have no progress cursor".to_owned())?;
                    if scope_cursor.as_ref() == Some(&next) {
                        return Err("active HITL scopes did not advance".into());
                    }
                    scope_cursor = Some(next);
                }
                Ok::<_, String>(changed)
            })
            .await;
        match recovered {
            Ok(Ok(recovered)) if recovered > 0 => tracing::info!(
                workspace_id,
                recovered,
                "lost original HITL waiters retained as unknown; no request was replayed"
            ),
            Ok(Ok(_)) => {}
            Ok(Err(error)) => report.failed_scopes.push(format!(
                "workspace {workspace_id} HITL current recovery: {error}"
            )),
            Err(error) => report.failed_scopes.push(format!(
                "workspace {workspace_id} HITL recovery owner: {error}"
            )),
        }
    }

    async fn reconcile_task_runs_at_boot(&self) -> TaskRunBootReport {
        let mut report = TaskRunBootReport::default();
        let chat_events = Arc::clone(&self.storage.chat_events);
        match self
            .session
            .product_data_io
            .run("recover ordinary Chat command cells", move || {
                chat_events.recover_orphan_command_cells()
            })
            .await
        {
            Ok(Ok(recovered)) if recovered > 0 => {
                tracing::info!(recovered, "ordinary Chat command cells recovered at boot");
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => report
                .failed_scopes
                .push(format!("ordinary Chat command cells: {error}")),
            Err(error) => report.failed_scopes.push(format!(
                "ordinary Chat command-cell recovery owner: {error}"
            )),
        }

        let chat_events = Arc::clone(&self.storage.chat_events);
        match self
            .session
            .product_data_io
            .run("reconcile conversation inputs at boot", move || {
                chat_events.reconcile_conversation_inputs_at_boot()
            })
            .await
        {
            Ok(Ok(recovered)) if recovered > 0 => {
                tracing::info!(recovered, "conversation inputs reconciled at boot");
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => report
                .failed_scopes
                .push(format!("conversation inputs: {error}")),
            Err(error) => report
                .failed_scopes
                .push(format!("conversation input recovery owner: {error}")),
        }

        let global_runtime = self.global_chat_runtime();
        let global_artifact_config = global_runtime
            .primary_agent()
            .read(|agent| agent.tool_output_artifacts())
            .await;
        if let Some(conversation_store) = global_runtime.conversation_store()
            && let Err(error) = global_runtime
                .deletions
                .recover_committed_deletions(
                    crate::conversation_deletion::ConversationDeletionRecoveryContext {
                        workspace_id: "global".to_string(),
                        conversation_store,
                        runtime_state: global_runtime.runtime_state_store(),
                        agent_pool: global_runtime.pool(),
                        task_runtime: global_runtime.task_runtime(),
                        tool_executions: self.storage.tool_executions.clone(),
                        chat_events: self.storage.chat_events.clone(),
                        foreground_turns: self.session.foreground_turns.clone(),
                        artifact_config: global_artifact_config,
                        workspace_io_receipt: global_runtime.workspace_io_receipt(),
                        agent_router: Arc::clone(&self.agent_router),
                        agent_deliveries: Arc::clone(&self.agent_deliveries),
                    },
                )
                .await
        {
            report
                .failed_scopes
                .push(format!("global conversation deletions: {error}"));
        }
        if let Some(store) = self.tasks.runtime.clone() {
            self.reconcile_hitl_scope(
                "global",
                global_runtime.chat_events(),
                store.clone(),
                &mut report,
            )
            .await;
            self.reconcile_task_run_scope("global", store, false, &mut report)
                .await;
        }
        let registry = Arc::clone(&self.workspace.registry);
        let workspaces = match self
            .session
            .product_data_io
            .run("list workspaces for boot recovery", move || registry.list())
            .await
        {
            Ok(Ok(workspaces)) => workspaces,
            Ok(Err(error)) => {
                report
                    .failed_scopes
                    .push(format!("workspace registry: {error}"));
                return report;
            }
            Err(error) => {
                report
                    .failed_scopes
                    .push(format!("workspace registry owner: {error}"));
                return report;
            }
        };
        for workspace in workspaces {
            if !self
                .workspace
                .runtimes
                .can_open_in_background(&workspace)
                .await
            {
                continue;
            }
            self.reconcile_workspace_task_scope(workspace, false, &mut report)
                .await;
        }
        report
    }

    async fn reconcile_workspace_task_scope(
        &self,
        workspace: crate::workspace::Workspace,
        activation: bool,
        report: &mut TaskRunBootReport,
    ) {
        let workspace_id = workspace.id.to_string();
        let (host, control_lease) =
            match self.workspace.runtimes.get_or_open_control(workspace).await {
                Ok(binding) => binding,
                Err(error) => {
                    report
                        .failed_scopes
                        .push(format!("workspace {workspace_id}: {error}"));
                    return;
                }
            };
        let workspace_receipt = ScopedWorkspaceIoReceipt {
            _lifetime: Some(control_lease.io_lifetime()),
            identity: host.workspace_io_identity(),
            verified_application_files: Ok(host.resources().verified_application_file_resolver()),
        };
        let store = match host.task_runtime().await {
            Ok(store) => store,
            Err(error) => {
                report
                    .failed_scopes
                    .push(format!("workspace {workspace_id}: {error}"));
                return;
            }
        };
        if let Err(error) = host
            .resources()
            .deletion_service()
            .recover_committed_deletions(
                crate::conversation_deletion::ConversationDeletionRecoveryContext {
                    workspace_id: workspace_id.clone(),
                    conversation_store: host.resources().conversation_store(),
                    runtime_state: Some(host.resources().runtime_state_store()),
                    agent_pool: None,
                    task_runtime: Some(store.clone()),
                    tool_executions: host.resources().tool_executions(),
                    chat_events: host.resources().chat_events(),
                    foreground_turns: self.session.foreground_turns.clone(),
                    artifact_config: Some(crate::infra::tool_output_artifact_config(Some(
                        host.root(),
                    ))),
                    workspace_io_receipt: workspace_receipt.clone(),
                    agent_router: Arc::clone(&self.agent_router),
                    agent_deliveries: Arc::clone(&self.agent_deliveries),
                },
            )
            .await
        {
            report.failed_scopes.push(format!(
                "workspace {workspace_id} conversation deletions: {error}"
            ));
        }
        let hitl_log = Arc::new(host.resources().chat_events().retaining(workspace_receipt));
        self.reconcile_hitl_scope(&workspace_id, hitl_log, store.clone(), report)
            .await;
        self.reconcile_task_run_scope(&workspace_id, store, activation, report)
            .await;
    }

    /// Reuse the boot owners once the user has prepared an SSH connection.
    /// No deferred store, retry loop, or replacement task owner is introduced.
    async fn reconcile_ssh_workspace_after_activation(
        self: &Arc<Self>,
        workspace_id: &crate::workspace::WorkspaceId,
    ) -> Vec<String> {
        let workspace = match self.workspace.registry.inspect(workspace_id) {
            Ok(workspace) => workspace,
            Err(error) => return vec![format!("workspace {workspace_id}: {error}")],
        };
        if !matches!(
            workspace.project_location(),
            crate::workspace::ProjectLocation::Ssh { .. }
        ) {
            return Vec::new();
        }
        let mut report = TaskRunBootReport::default();
        self.reconcile_workspace_task_scope(workspace.clone(), true, &mut report)
            .await;
        #[cfg(feature = "channels")]
        if self.scheduler.weixin_notifications.is_bound() {
            let notifications = self
                .recover_weixin_notification_scope(
                    workspace.clone(),
                    self.scheduler.weixin_notifications.clone(),
                    &self.tasks.cancel_token,
                )
                .await;
            report.failed_scopes.extend(notifications.pending);
        }
        let endpoints = self.discover_workspace_agent_endpoints(&workspace).await;
        if let Err(error) = self.recover_agent_endpoint_deliveries(endpoints).await {
            report
                .failed_scopes
                .push(format!("workspace Agent deliveries: {error}"));
        }
        report.failed_scopes
    }

    async fn reconcile_task_run_scope(
        &self,
        workspace_id: &str,
        store: Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
        activation: bool,
        report: &mut TaskRunBootReport,
    ) {
        let reconciler = crate::tasks::task_runtime::TaskRunBootReconciler::for_store(&store);
        // `recover_incomplete()` counts the runs it settled. It is NOT a
        // settlement proof: a run refused by the physical-owner fence stays
        // `Running` and is not counted (R1). The recovery entry therefore
        // inspects the surviving state below instead of trusting this count.
        match reconciler.recover_once().await {
            Ok(recovered) => report.recovered = report.recovered.saturating_add(recovered),
            Err(error) => {
                report
                    .failed_scopes
                    .push(format!("{workspace_id}: {error}"));
                return;
            }
        }
        self.record_unsettled_task_runs(workspace_id, &store, activation, report)
            .await;
        // Cold owner loss is terminal for that Run. A follow-up message uses
        // the ordinary admission path and a new Run in the original session.
    }

    /// Count TaskRuns that are still `Running` after the recovery scan.
    ///
    /// `recover_incomplete() == Ok(0)` does not prove settlement: the
    /// physical-owner fence can leave a `Running` run untouched (R1). Those
    /// runs are deliberately left exactly as they are — this lane does not
    /// change fence semantics — but they must be observable as `blocked` so a
    /// boot never reports a settled recovery for unsettled work.
    async fn record_unsettled_task_runs(
        &self,
        workspace_id: &str,
        store: &Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
        activation: bool,
        report: &mut TaskRunBootReport,
    ) {
        let store = store.clone();
        let running = match crate::tasks::task_runtime::TaskRuntimeOperation::new(store)
            .run_store(
                "list unsettled TaskRuns after boot recovery",
                move |store| {
                    let live = if activation {
                        store.healthy_owned_run_ids()?
                    } else {
                        std::collections::HashSet::new()
                    };
                    Ok(store
                        .list_runs_in(&[crate::tasks::task_runtime::TaskRunStatus::Running])?
                        .into_iter()
                        .filter(|run| !live.contains(&run.run_id))
                        .collect::<Vec<_>>())
                },
            )
            .await
        {
            Ok(runs) => runs,
            Err(error) => {
                report.failed_scopes.push(format!(
                    "{workspace_id}: unsettled TaskRun scan failed: {error}"
                ));
                return;
            }
        };
        if running.is_empty() {
            return;
        }
        report.blocked = report.blocked.saturating_add(running.len());
        report.failed_scopes.push(format!(
            "{workspace_id}: {} TaskRun(s) remain unsettled after boot recovery (physical owner fence)",
            running.len()
        ));
        for run in running.iter().take(5) {
            tracing::warn!(
                workspace_id = %workspace_id,
                run_id = %run.run_id,
                conversation_id = %run.conversation_id,
                "TaskRun remains unsettled after boot recovery; the physical owner fence still owns it"
            );
        }
    }

    /// 启动后台任务服务（所有模式都应调用）
    ///
    /// When an agent pool is active, background tasks run on a dedicated
    /// pool agent instead of the primary agent, enabling parallel execution
    /// with foreground conversations.
    ///
    /// Call this **before** wrapping in `Arc`.
    pub async fn start_task_service(&mut self) {
        if self.tasks.service.is_some() {
            return;
        }

        let service_result = if let Some(ref pool) = self.connection.pool {
            crate::tasks::BackgroundTaskService::with_pool(
                pool.clone(),
                self.tasks.cancel_token.clone(),
                self.tasks.runtime.clone(),
            )
            .await
        } else {
            crate::tasks::BackgroundTaskService::new(
                self.connection.agent.clone(),
                self.tasks.cancel_token.clone(),
                self.tasks.runtime.clone(),
            )
            .await
        };

        let service_result = service_result
            .and_then(|service| service.with_runtime_context(Arc::new(self.global_chat_runtime())));
        match service_result {
            Ok(service) => {
                #[cfg(feature = "channels")]
                let service =
                    service.with_notifications(self.scheduler.weixin_notifications.clone());
                let service =
                    Arc::new(service.with_review_integration(self.review_integration.clone()));
                service.clone().spawn();
                self.tasks.service = Some(service);
                tracing::info!("BackgroundTaskService started");
            }
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "BackgroundTaskService failed to initialize — background tasks will be unavailable"
                );
            }
        }
    }

    /// 获取工具列表信息
    pub async fn get_tool_infos(
        &self,
        handle: &AgentHandle,
    ) -> std::result::Result<Vec<crate::types::ToolInfo>, crate::tool_control::ToolControlError>
    {
        let policy_disabled = self.tool_control.snapshot()?.disabled_tools;
        let (definitions, mut disabled, sources) = handle
            .read(|agent| {
                let runtime = echo_agent::agent::AgentRunSnapshot::from_agent(agent);
                (
                    agent.tool_definitions(),
                    runtime.tools.disabled_tools.clone(),
                    crate::tool_control::mcp_tool_sources(agent),
                )
            })
            .await;
        disabled.extend(policy_disabled.iter().cloned());

        Ok(definitions
            .into_iter()
            .map(|def| crate::types::ToolInfo {
                enabled: !disabled.contains(&def.function.name),
                policy_enabled: !policy_disabled.contains(&def.function.name),
                required_reason: crate::tool_control::required_tool_reason(&def.function.name)
                    .map(str::to_string),
                category: crate::tool_control::tool_category(&def.function.name),
                source: sources
                    .get(&def.function.name)
                    .cloned()
                    .unwrap_or(crate::types::ToolSource::Unknown),
                name: def.function.name,
                description: def.function.description,
                parameters: def.function.parameters,
            })
            .collect())
    }

    /// GUI选择持原transition读锁直至取目录/操作完成，不能跨workspace焦点漂移。
    /// 本地仍需校验：防迟到页面操作误改替代workspace中的同名工具。
    pub async fn tool_control_runtime_for_scope(
        &self,
        workspace_id: &str,
        workspace_generation: &str,
    ) -> std::result::Result<(tokio::sync::OwnedRwLockReadGuard<()>, ScopedChatRuntime), String>
    {
        let publication = self
            .workspace
            .transition
            .clone()
            .try_read_owned()
            .map_err(|_| "工作空间正在切换，请重新加载工具".to_string())?;
        if self
            .workspace
            .transitioning
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("工作空间正在切换，请重新加载工具".to_string());
        }
        let host = self.workspace.current.read().await.clone();
        let matches = match host {
            Some(host) => {
                let workspace = host.workspace().await;
                workspace.id.to_string() == workspace_id
                    && workspace.opaque_product_data_generation() == workspace_generation
            }
            None => workspace_id == "global" && workspace_generation == "global",
        };
        if !matches {
            return Err("工作空间或工程版本已变化，请重新加载工具".to_string());
        }
        let runtime = self
            .current_chat_runtime_inner()
            .await
            .map_err(|error| error.to_string())?;
        Ok((publication, runtime))
    }

    /// Apply one direct-user tool visibility choice to every current pool.
    /// This intentionally does not consult automated-agent permission mode.
    pub async fn set_tool_enabled(
        &self,
        handle: &AgentHandle,
        name: &str,
        enabled: bool,
    ) -> std::result::Result<
        crate::tool_control::ToolControlReceipt,
        crate::tool_control::ToolControlError,
    > {
        let name = name.trim();
        let exists = handle
            .read(|agent| agent.tool_names().iter().any(|tool| tool == name))
            .await;
        if !exists {
            return Err(crate::tool_control::ToolControlError::NotRegistered {
                name: name.to_string(),
            });
        }

        crate::tool_control::validate_tool_choice(name, enabled)?;
        let mutation = self.tool_control.set_enabled(name, enabled)?;
        match self.connection.pool.as_ref() {
            Some(pool) => pool.publish_tool_control_generation().await?,
            None => {
                let disabled = self.tool_control.snapshot()?.disabled_option();
                self.connection
                    .primary_agent()
                    .write(|agent| {
                        agent.set_disabled_tools(disabled.clone());
                        crate::subagent_prompt::refresh_primary_system_prompt(
                            agent,
                            &disabled.unwrap_or_default(),
                        );
                    })
                    .await;
            }
        }
        for (_, runtime) in self.workspace.runtimes.loaded_execution_runtimes().await {
            runtime.pool().publish_tool_control_generation().await?;
        }
        let effective_enabled = self
            .get_tool_infos(handle)
            .await?
            .into_iter()
            .find(|tool| tool.name == name)
            .map(|tool| tool.enabled)
            .ok_or_else(|| crate::tool_control::ToolControlError::NotRegistered {
                name: name.to_string(),
            })?;
        Ok(crate::tool_control::ToolControlReceipt {
            success: true,
            name: mutation.name,
            policy_enabled: mutation.policy_enabled,
            effective_enabled,
            changed: mutation.changed,
            revision: mutation.revision,
        })
    }

    /// 运行一次 MCP 健康检查，更新 `mcp_health` 状态
    pub async fn run_mcp_health_check(&self) {
        if let Err(error) = self
            .extension_control
            .refresh_current_mcp_health(self)
            .await
        {
            tracing::warn!(%error, "MCP health check skipped during extension transition");
        }
    }

    /// 添加审计日志条目（FIFO 淘汰，防止内存无限增长）
    pub async fn add_audit_entry(&self, entry: AuditLogEntry) {
        let mut logs = self.history.audit_logs.write().await;
        logs.push(entry);
        // Trim oldest entries if over the limit
        if logs.len() > max_audit_log_entries() {
            let excess = logs.len() - max_audit_log_entries();
            logs.drain(0..excess);
        }
    }

    /// 获取审计日志的只读快照
    pub async fn get_audit_logs(&self) -> Vec<AuditLogEntry> {
        self.history.audit_logs.read().await.clone()
    }

    /// 获取审计日志分页
    pub async fn get_audit_logs_paged(&self, offset: usize, limit: usize) -> Vec<AuditLogEntry> {
        let logs = self.history.audit_logs.read().await;
        logs.iter().skip(offset).take(limit).cloned().collect()
    }

    /// 获取审计日志总数
    pub async fn audit_log_count(&self) -> usize {
        self.history.audit_logs.read().await.len()
    }

    /// 清空审计日志，返回清除的条目数
    pub async fn clear_audit_entries(&self) -> usize {
        let mut logs = self.history.audit_logs.write().await;
        let count = logs.len();
        logs.clear();
        count
    }

    // ── 工作区管理 ──

    /// Create workspace metadata under the same lifecycle write admission used
    /// by switch and delete. A control lookup can never observe a half-created
    /// registry generation.
    pub async fn create_workspace_owned(
        self: &Arc<Self>,
        name: &str,
        kind: crate::workspace::WorkspaceKind,
        root: Option<std::path::PathBuf>,
    ) -> anyhow::Result<(Workspace, bool)> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::Create {
                name: name.to_string(),
                kind,
                root,
                source: None,
            })
            .await?
        {
            WorkspaceSettlementOutcome::Created(workspace, created) => Ok((workspace, created)),
            _ => anyhow::bail!("workspace create settlement returned an unexpected outcome"),
        }
    }

    /// Three project sources share the original owned creation settlement.
    /// A caller disappearing during filesystem/SSH preparation cannot abandon
    /// an admitted publication or expose a half-created workspace.
    pub async fn create_project_workspace_owned(
        self: &Arc<Self>,
        name: &str,
        kind: crate::workspace::WorkspaceKind,
        source: crate::workspace::ProjectSource,
    ) -> anyhow::Result<(Workspace, bool)> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::Create {
                name: name.to_string(),
                kind,
                root: None,
                source: Some(source),
            })
            .await?
        {
            WorkspaceSettlementOutcome::Created(workspace, created) => Ok((workspace, created)),
            _ => anyhow::bail!("workspace create settlement returned an unexpected outcome"),
        }
    }

    async fn create_workspace_inner(
        &self,
        name: String,
        kind: crate::workspace::WorkspaceKind,
        root: Option<std::path::PathBuf>,
        source: Option<crate::workspace::ProjectSource>,
    ) -> anyhow::Result<(Workspace, bool)> {
        let _lifecycle = self.workspace.transition.write().await;
        let name = name.trim().to_string();
        if name.is_empty() {
            anyhow::bail!("请输入项目名称");
        }
        let verified_remote = if let Some(crate::workspace::ProjectSource::Ssh {
            host,
            user,
            port,
            path,
            connection_id,
        }) = source.as_ref()
        {
            // 本地数据/连接保护：项目创建只接独立 draft，不能迁走已登记来源。
            if self.workspace.registry.is_identity_reserved(
                &crate::workspace::WorkspaceId::from_raw(connection_id.clone()),
            )? {
                anyhow::bail!("请使用新项目的独立 SSH 认证连接，不能转移已有工作空间 owner");
            }
            let connection = self
                .terminal
                .project_ssh(connection_id)
                .map_err(anyhow::Error::msg)?;
            let target = crate::terminal::TerminalTarget::Ssh {
                host: host.clone(),
                user: user.clone(),
                port: *port,
            };
            let verified_path = connection
                .verify_target_directory(target, path.clone())
                .await
                .map_err(anyhow::Error::msg)?;
            let crate::terminal::TerminalTarget::Ssh {
                host: effective_host,
                user: effective_user,
                port: effective_port,
            } = connection.effective_target().map_err(anyhow::Error::msg)?
            else {
                anyhow::bail!("SSH effective target is unavailable");
            };
            Some((
                crate::workspace::ProjectLocation::Ssh {
                    host: host.clone(),
                    user: user.clone(),
                    port: *port,
                    path: path.clone(),
                },
                crate::workspace::ProjectLocation::Ssh {
                    host: effective_host.clone(),
                    user: effective_user.clone(),
                    port: *effective_port,
                    path: verified_path,
                },
                connection,
            ))
        } else {
            None
        };
        let remote_owner =
            if let Some(crate::workspace::ProjectSource::Ssh { connection_id, .. }) =
                source.as_ref()
            {
                let workspace_id = crate::workspace::WorkspaceId::from_name(&name).to_string();
                let verified_connection = verified_remote
                    .as_ref()
                    .map(|(_, _, connection)| connection)
                    .ok_or_else(|| anyhow::anyhow!("已认证 SSH owner 缺失，未转移连接"))?;
                self.terminal
                    .reassign_project_ssh_checked(connection_id, &workspace_id, verified_connection)
                    .await
                    .map_err(anyhow::Error::msg)?;
                Some(workspace_id)
            } else {
                None
            };
        let registry = Arc::clone(&self.workspace.registry);
        let result = tokio::task::spawn_blocking(move || {
            let workspace_id = crate::workspace::WorkspaceId::from_name(&name);
            let requested_root = root.clone().unwrap_or_else(|| registry.default_root(&name));
            if let Ok(existing) = registry.open(&workspace_id) {
                if source.is_some() {
                    anyhow::bail!("项目名称已存在，请从列表打开或使用其它名称");
                }
                let same_root = match (existing.root.canonicalize(), requested_root.canonicalize())
                {
                    (Ok(existing), Ok(requested)) => existing == requested,
                    _ => existing.root == requested_root,
                };
                if root.is_none() || same_root {
                    return Ok((existing, false));
                }
                anyhow::bail!(
                    "Workspace '{}' already exists at a different path: {}",
                    workspace_id,
                    existing.root.display()
                );
            }
            let workspace =
                if let Some((location, execution_location, _connection)) = verified_remote {
                    registry.create_project(&name, kind, location, Some(execution_location))?
                } else if let Some(source) = source {
                    registry.create_local_project(&name, kind, source)?
                } else {
                    match root {
                        Some(root) => registry
                            .create_at(&name, kind, root)
                            .map_err(anyhow::Error::msg),
                        None => registry.create(&name, kind).map_err(anyhow::Error::msg),
                    }?
                };
            Ok((workspace, true))
        })
        .await
        .map_err(|error| anyhow::anyhow!("workspace create task failed: {error}"))?;
        if result.is_err()
            && let Some(owner) = remote_owner
        {
            // Publication failed after connection handoff. The same detached
            // transition observes physical connection cleanup; GUI teardown
            // cannot assume its draft key still owns this connection.
            if let Err(error) = self.terminal.close_project_ssh(&owner).await {
                tracing::warn!(%error, "failed project creation retained SSH cleanup obligation");
            }
        }
        result
    }

    pub async fn link_workspace_project_owned(
        self: &Arc<Self>,
        workspace_id: &crate::workspace::WorkspaceId,
        project_root: std::path::PathBuf,
    ) -> anyhow::Result<Workspace> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::LinkProject {
                workspace_id: Some(workspace_id.clone()),
                project_root,
            })
            .await?
        {
            WorkspaceSettlementOutcome::Linked(workspace) => Ok(workspace),
            _ => anyhow::bail!("workspace link settlement returned an unexpected outcome"),
        }
    }

    pub async fn link_current_workspace_project_owned(
        self: &Arc<Self>,
        project_root: std::path::PathBuf,
    ) -> anyhow::Result<Workspace> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::LinkProject {
                workspace_id: None,
                project_root,
            })
            .await?
        {
            WorkspaceSettlementOutcome::Linked(workspace) => Ok(workspace),
            _ => anyhow::bail!("workspace link settlement returned an unexpected outcome"),
        }
    }

    async fn link_workspace_project_inner(
        &self,
        workspace_id: Option<crate::workspace::WorkspaceId>,
        project_root: std::path::PathBuf,
    ) -> anyhow::Result<Workspace> {
        let _lifecycle = self.workspace.transition.write().await;
        let workspace_id = match workspace_id {
            Some(workspace_id) => workspace_id,
            None => self
                .workspace
                .current
                .read()
                .await
                .as_ref()
                .map(|host| host.id().clone())
                .ok_or_else(|| anyhow::anyhow!("No active workspace"))?,
        };
        // Project relink changes the product-data generation and tool root.
        // It cannot commit while any execution or control still owns the old
        // incarnation, otherwise exact wait/cancel and file CAS become stale.
        self.ensure_workspace_idle_for_delete_inner(&workspace_id)
            .await?;
        let previous_workspace = self
            .workspace
            .registry
            .open(&workspace_id)
            .map_err(|error| {
                anyhow::anyhow!("failed to capture workspace before project relink: {error}")
            })?;
        let requested_project_root = project_root.canonicalize().map_err(|error| {
            anyhow::anyhow!(
                "Project root cannot be resolved ({}): {error}",
                project_root.display()
            )
        })?;
        if !requested_project_root.is_dir() {
            anyhow::bail!(
                "Project root is not a directory: {}",
                requested_project_root.display()
            );
        }
        let was_current = self
            .workspace
            .current
            .read()
            .await
            .as_ref()
            .is_some_and(|host| host.id() == &workspace_id);
        let had_loaded_runtime = self
            .workspace
            .runtimes
            .loaded_host(&workspace_id)
            .await
            .is_some();
        let registry = Arc::clone(&self.workspace.registry);
        let link_workspace_id = workspace_id.clone();
        let workspace = tokio::task::spawn_blocking(move || {
            registry.link_project(&link_workspace_id, requested_project_root)
        })
        .await
        .map_err(|error| anyhow::anyhow!("workspace link task failed: {error}"))??;
        let execution_generation_changed = workspace.root != previous_workspace.root
            || workspace.project_root != previous_workspace.project_root
            || workspace.opaque_product_data_generation()
                != previous_workspace.opaque_product_data_generation();
        if had_loaded_runtime && execution_generation_changed {
            // A linked project root is part of the execution generation. Retire
            // the idle host only after the registry commit succeeds, so an
            // invalid project path cannot destroy the current runtime. Linking
            // the same project keeps the shared Review owner and its admission;
            // the focus/configuration refresh below still runs on that host.
            if let Err(error) = self
                .workspace
                .runtimes
                .shutdown_and_evict_if_idle(&workspace_id)
                .await
            {
                let restore = self
                    .workspace
                    .registry
                    .restore_project_link(&previous_workspace)
                    .map_err(|restore_error| {
                        anyhow::anyhow!(
                            "project relink runtime shutdown failed: {error}; restoring project link failed: {restore_error}"
                        )
                    })?;
                let _ = restore;
                return Err(error);
            }
            if was_current {
                *self.workspace.current.write().await = None;
            }
        }
        if was_current {
            let receipt = match self.switch_workspace_inner_locked(workspace.clone()).await {
                Ok(receipt) => receipt,
                Err(error) => {
                    let restore = self
                        .workspace
                        .registry
                        .restore_project_link(&previous_workspace);
                    let recovery = match restore {
                        Ok(_) => self.switch_workspace_inner_locked(previous_workspace).await,
                        Err(restore_error) => Err(anyhow::anyhow!(
                            "project relink rebuild failed: {error}; restoring project link failed: {restore_error}"
                        )),
                    };
                    return match recovery {
                        Ok(_) => Err(anyhow::anyhow!(
                            "project relink rebuild failed; previous runtime restored: {error}"
                        )),
                        Err(recovery_error) => Err(anyhow::anyhow!(
                            "project relink rebuild failed: {error}; previous runtime recovery failed: {recovery_error}"
                        )),
                    };
                }
            };
            if receipt.status == WorkspaceTransitionStatus::Degraded {
                tracing::warn!(
                    workspace = %workspace.id,
                    degraded = receipt.degraded_subsystems.len(),
                    "Workspace relink rebuilt the current runtime with degraded subsystems"
                );
            }
        }
        Ok(workspace)
    }

    /// 获取当前活跃工作区（None 表示使用全局默认路径）。
    pub async fn current_workspace(&self) -> Option<Workspace> {
        let current = self.workspace.current.read().await.clone();
        match current {
            Some(host) => Some(host.workspace().await),
            None => None,
        }
    }

    /// Resolve a captured GUI project scope without creating an AgentPool or
    /// requiring a configured model. Both IDs are checked before host admission.
    pub async fn project_resources_for_workspace(
        &self,
        workspace_id: &str,
        workspace_generation: &str,
    ) -> anyhow::Result<ScopedProjectResources> {
        let _lifecycle = self.workspace.transition.read().await;
        let registry = self.workspace.registry.clone();
        let id = crate::workspace::WorkspaceId::from_raw(workspace_id.to_string());
        let workspace = self
            .session
            .product_data_io
            .run("resolve GUI project resources", move || {
                registry.inspect(&id)
            })
            .await
            .map_err(anyhow::Error::msg)??;
        validate_workspace_product_data_generation(Some(&workspace), workspace_generation)
            .map_err(anyhow::Error::msg)?;
        let (host, lease) = self
            .workspace
            .runtimes
            .get_or_open_control(workspace)
            .await?;
        Ok(ScopedProjectResources {
            host: host.clone(),
            workspace: host.workspace().await,
            working_dir: host.execution_scope().root().to_path_buf(),
            files: host.project_file_system(),
            executor: host.project_executor(),
            lifetime: lease.io_lifetime(),
        })
    }

    /// Snapshot the immutable execution identity/root for a new turn.
    /// Existing turns retain their own snapshot across later focus changes.
    pub async fn current_execution_scope(&self) -> crate::workspace::WorkspaceExecutionScope {
        let current = self.workspace.current.read().await.clone();
        match current {
            Some(host) => host.execution_scope(),
            None => crate::workspace::WorkspaceExecutionScope::global(
                self.workspace.global_execution_root.clone(),
            ),
        }
    }

    /// Reject workspace deletion while any application-owned execution is
    /// still attached to the target host.
    pub async fn ensure_workspace_idle_for_delete(
        &self,
        workspace_id: &crate::workspace::WorkspaceId,
    ) -> anyhow::Result<()> {
        let _lifecycle = self.workspace.transition.read().await;
        self.ensure_workspace_idle_for_delete_inner(workspace_id)
            .await
    }

    async fn ensure_workspace_idle_for_delete_inner(
        &self,
        workspace_id: &crate::workspace::WorkspaceId,
    ) -> anyhow::Result<()> {
        let foreground = self
            .session
            .foreground_turns
            .snapshots_for_workspace(workspace_id.as_str())
            .map_err(anyhow::Error::msg)?;
        if !foreground.is_empty() {
            anyhow::bail!(
                "workspace '{}' has {} active foreground turn(s)",
                workspace_id,
                foreground.len()
            );
        }
        if self.agent_deliveries.has_active_workspace(workspace_id) {
            anyhow::bail!("workspace '{}' has active Agent delivery", workspace_id);
        }
        let activities = self.workspace.runtimes.activity_snapshot().await?;
        if let Some(activity) = activities
            .into_iter()
            .find(|activity| &activity.workspace_id == workspace_id)
            && !activity.is_idle()
        {
            anyhow::bail!(
                "workspace '{}' is busy (pool executions: {}, run drivers: {}, driver receipts: {}, controls: {})",
                workspace_id,
                activity.active_pool_executions,
                activity.active_run_drivers,
                activity.active_run_driver_receipts,
                activity.active_controls
            );
        }
        Ok(())
    }

    /// Sole workspace deletion transaction. Router and delivery admission close
    /// before active delivery drain; only then does deletion take lifecycle
    /// write admission and recheck the complete idle proof.
    pub async fn delete_workspace_owned(
        self: &Arc<Self>,
        workspace_id: &crate::workspace::WorkspaceId,
    ) -> anyhow::Result<()> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::Delete(
                workspace_id.clone(),
            ))
            .await?
        {
            WorkspaceSettlementOutcome::Deleted => Ok(()),
            _ => anyhow::bail!("workspace delete settlement returned an unexpected outcome"),
        }
    }

    async fn delete_workspace_inner(
        &self,
        workspace_id: &crate::workspace::WorkspaceId,
    ) -> anyhow::Result<()> {
        let watcher_identity = if self.config_watcher.is_some() {
            let workspace = self.workspace.registry.inspect(workspace_id)?;
            Some(crate::config_watcher::ConfigWatcherWorkspaceIdentity::new(
                workspace.id.to_string(),
                workspace.opaque_product_data_generation(),
            ))
        } else {
            None
        };
        let router_retirement = self
            .agent_router
            .begin_workspace_retirement(workspace_id.clone())?;
        let _delivery_retirement = self
            .agent_deliveries
            .retire_workspace(workspace_id.clone())
            .await?;
        let _lifecycle = self.workspace.transition.write().await;
        self.ensure_workspace_idle_for_delete_inner(workspace_id)
            .await?;
        router_retirement.purge().await?;
        let current = self.workspace.current.read().await.clone();
        if current
            .as_ref()
            .is_some_and(|host| host.id() == workspace_id)
        {
            self.exit_workspace_inner_locked().await?;
        }
        drop(current);
        // The watcher acknowledgement is a drain boundary for earlier file
        // events. Remove the exact generation before specialist teardown so a
        // delayed event cannot race host shutdown or same-id recreation.
        if let (Some(watcher), Some(identity)) = (self.config_watcher.as_ref(), watcher_identity)
            && let Err(error) = watcher.unregister_workspace(identity).await
        {
            tracing::warn!(workspace = %workspace_id, %error, "Failed to unregister deleted workspace from config watcher");
        }
        self.workspace
            .runtimes
            .shutdown_and_evict_if_idle(workspace_id)
            .await?;
        self.terminal
            .close_project_ssh(workspace_id.as_str())
            .await
            .map_err(anyhow::Error::msg)?;
        if let Some(hook) = self.workspace_delete_hook.as_ref() {
            hook.remove_workspace(workspace_id.as_str()).await?;
        }
        let chat_events = Arc::clone(&self.storage.chat_events);
        let registry = Arc::clone(&self.workspace.registry);
        let workspace_id = workspace_id.clone();
        tokio::task::spawn_blocking(move || {
            chat_events.remove_workspace(workspace_id.as_str())?;
            registry.delete(&workspace_id).map_err(anyhow::Error::msg)
        })
        .await
        .map_err(|error| anyhow::anyhow!("workspace deletion task failed: {error}"))??;
        Ok(())
    }

    pub async fn apply_permission_mode_to_agents(
        &self,
        mode: echo_agent::tools::permission::PermissionMode,
    ) {
        match self.connection.pool.as_ref() {
            Some(pool) => pool.apply_permission_mode(mode).await,
            None => {
                self.connection
                    .primary_agent()
                    .write(|agent| agent.set_permission_mode(mode))
                    .await;
            }
        }
        for (_, runtime) in self.workspace.runtimes.loaded_execution_runtimes().await {
            runtime.pool().apply_permission_mode(mode).await;
        }
    }

    pub async fn apply_system_prompt_to_agents(&self, system_prompt: String) {
        match self.connection.pool.as_ref() {
            Some(pool) => pool.apply_system_prompt(system_prompt.clone()).await,
            None => {
                let prompt = system_prompt.clone();
                self.connection
                    .primary_agent()
                    .write_async(|agent| {
                        Box::pin(async move {
                            agent.set_system_prompt(prompt).await;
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
        for (_, runtime) in self.workspace.runtimes.loaded_execution_runtimes().await {
            runtime
                .pool()
                .apply_system_prompt(system_prompt.clone())
                .await;
        }
    }

    /// Discover persisted conversation addresses from the existing workspace
    /// registry and per-workspace ConversationStores.
    pub async fn discover_agent_endpoints(
        &self,
    ) -> Result<Vec<crate::agent_router::AgentEndpoint>, AgentMessageSendError> {
        let workspaces = self
            .workspace
            .registry
            .list()
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?;
        let mut endpoints = Vec::new();
        for workspace in workspaces {
            if !self
                .workspace
                .runtimes
                .can_open_in_background(&workspace)
                .await
            {
                continue;
            }
            endpoints.extend(self.discover_workspace_agent_endpoints(&workspace).await);
        }
        endpoints.sort_by(|left, right| {
            left.workspace_name
                .cmp(&right.workspace_name)
                .then_with(|| {
                    left.address
                        .conversation_id
                        .cmp(&right.address.conversation_id)
                })
        });
        Ok(endpoints)
    }

    async fn discover_workspace_agent_endpoints(
        &self,
        workspace: &crate::workspace::Workspace,
    ) -> Vec<crate::agent_router::AgentEndpoint> {
        let control = match self
            .conversation_control_for_scope(workspace.id.as_str())
            .await
        {
            Ok(control) => control,
            Err(error) => {
                tracing::warn!(workspace = %workspace.id, %error, "Agent endpoint discovery skipped an unavailable workspace");
                return Vec::new();
            }
        };
        let conversations = match control
            .store
            .list_conversation_summaries(Default::default())
            .await
        {
            Ok(conversations) => conversations,
            Err(error) => {
                tracing::warn!(workspace = %workspace.id, %error, "Agent endpoint discovery skipped an unreadable conversation store");
                return Vec::new();
            }
        };
        conversations
            .into_iter()
            .map(|conversation| crate::agent_router::AgentEndpoint {
                address: crate::agent_router::AgentAddress::new(
                    workspace.id.clone(),
                    conversation.conversation_id,
                ),
                workspace_name: workspace.name.clone(),
                conversation_title: conversation.title,
                updated_at: conversation.updated_at,
            })
            .collect()
    }

    /// Resolve a persisted conversation in the focused workspace into an
    /// optional Agent source address. Surfaces may still send one-way messages
    /// before their current conversation has been persisted.
    pub async fn current_agent_address(
        &self,
        conversation_id: Option<&str>,
    ) -> Result<Option<crate::agent_router::AgentAddress>, AgentMessageSendError> {
        let Some(conversation_id) = conversation_id.filter(|value| !value.trim().is_empty()) else {
            return Ok(None);
        };
        let Some((workspace_id, control)) = self
            .current_conversation_control()
            .await
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?
        else {
            return Ok(None);
        };
        let address = crate::agent_router::AgentAddress::new(workspace_id, conversation_id);
        let conversation = control
            .store
            .get_conversation(&address.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
        Ok(conversation.map(|_| address))
    }

    /// Read the durable delivery projection for one persisted Agent endpoint.
    /// The router remains the only inbox owner; product surfaces render this
    /// projection without reading or folding inbox files themselves.
    pub async fn agent_delivery_records(
        &self,
        target: &crate::agent_router::AgentAddress,
    ) -> Result<Vec<crate::agent_router::AgentDeliveryRecord>, AgentMessageSendError> {
        self.validate_agent_address(target).await?;
        self.agent_router.records(target).await.map_err(Into::into)
    }

    pub async fn list_agent_groups(
        &self,
    ) -> Result<Vec<crate::agent_router::AgentGroup>, AgentMessageSendError> {
        self.agent_router.list_groups().await.map_err(Into::into)
    }

    pub async fn create_agent_group(
        &self,
        name: impl Into<String>,
        leader: crate::agent_router::AgentAddress,
        members: Vec<crate::agent_router::AgentGroupMember>,
    ) -> Result<crate::agent_router::AgentGroup, AgentMessageSendError> {
        self.validate_agent_group_addresses(&leader, &members)
            .await?;
        self.agent_router
            .create_group(name, leader, members)
            .await
            .map_err(Into::into)
    }

    pub async fn update_agent_group(
        &self,
        group_id: impl Into<String>,
        name: impl Into<String>,
        leader: crate::agent_router::AgentAddress,
        members: Vec<crate::agent_router::AgentGroupMember>,
    ) -> Result<crate::agent_router::AgentGroup, AgentMessageSendError> {
        self.validate_agent_group_addresses(&leader, &members)
            .await?;
        self.agent_router
            .update_group(group_id, name, leader, members)
            .await
            .map_err(Into::into)
    }

    pub async fn delete_agent_group(&self, group_id: &str) -> Result<bool, AgentMessageSendError> {
        self.agent_router
            .delete_group(group_id)
            .await
            .map_err(Into::into)
    }

    async fn validate_agent_group_addresses(
        &self,
        leader: &crate::agent_router::AgentAddress,
        members: &[crate::agent_router::AgentGroupMember],
    ) -> Result<(), AgentMessageSendError> {
        self.validate_agent_address(leader).await?;
        for member in members {
            self.validate_agent_address(&member.address).await?;
        }
        Ok(())
    }

    /// Validate both endpoints, then durably queue the message before any
    /// target wake or Agent execution occurs. The shared AgentRouter facade
    /// persists through its framework-backed DeliveryLedger; AppState remains
    /// the EKO owner for endpoint validation and wake scheduling.
    pub async fn send_agent_message_owned(
        self: &Arc<Self>,
        message: crate::agent_router::AgentMessage,
    ) -> Result<crate::agent_router::AgentDeliveryReceipt, AgentMessageSendError> {
        if let Some(source) = message.from.as_ref() {
            self.validate_agent_address(source).await?;
        }
        self.validate_agent_address(&message.to).await?;
        let target = message.to.clone();
        let receipt = self.agent_router.enqueue(message).await?;
        self.kick_agent_delivery(target)?;
        Ok(receipt)
    }

    /// Register the model Agent collaboration controls against this AppState's
    /// shared router, workspace registry, and delivery supervisor. The
    /// ToolManager is shared with pooled agents, so binding after pool setup
    /// updates every surface without constructing a second authority.
    pub async fn register_agent_control_tools(self: &Arc<Self>) {
        let Some(task_runtime) = self.tasks.runtime.clone() else {
            tracing::warn!("Agent control tools require a TaskRuntimeStore");
            return;
        };
        let weak_state = Arc::downgrade(self);
        // The wake and app-ops owners are process-stable: a repeated call must
        // reuse the published closure, otherwise the binding identity would
        // change on every call and defeat reuse.
        self.agent_control_wake.get_or_init(|| {
            Arc::new(move |target| {
                let Some(state) = weak_state.upgrade() else {
                    return Err("AppState is no longer available".to_string());
                };
                state
                    .kick_agent_delivery(target)
                    .map_err(|error| error.to_string())
            }) as crate::agent_control::DeliveryWake
        });
        let _ = self.agent_control_ops.get_or_init(|| {
            Arc::new(AppStateAgentControlOps::new(self))
                as Arc<dyn crate::agent_control::AgentControlAppOps>
        });
        self.bind_agent_control_tools(
            &self.agent_control_binding,
            &self.connection.primary_agent(),
            task_runtime,
            self.workspace.global_conversation.store.clone(),
            "global",
            "global",
        )
        .await;
    }

    /// Bind the ten control tools for one execution owner, reusing the
    /// published binding unless the owner's actual identity changed.
    ///
    /// No service, Agent write lock or tool replacement happens on an
    /// unchanged read. The resources are captured before the admission and
    /// never re-resolved from focus, so an old owner cannot be retargeted at
    /// the workspace that happens to be focused when it is next read.
    #[allow(clippy::too_many_arguments)]
    async fn bind_agent_control_tools(
        &self,
        slot: &crate::agent_control::AgentControlBindingSlot,
        agent: &crate::agent_handle::AgentHandle,
        task_runtime: Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
        conversation_store: Option<Arc<dyn ConversationStore>>,
        workspace_id: &str,
        workspace_generation: &str,
    ) {
        let delivery_wake = self.agent_control_wake.get().cloned();
        let app_ops = self.agent_control_ops.get().cloned();
        let identity = crate::agent_control::AgentControlBindingIdentity::capture(
            workspace_id,
            workspace_generation,
            agent,
            &task_runtime,
            conversation_store.as_ref(),
            app_ops.as_ref(),
            delivery_wake.as_ref(),
        )
        .await;
        let router = Arc::clone(&self.agent_router);
        let registry = Arc::clone(&self.workspace.registry);
        let service_workspace_id = workspace_id.to_string();
        let outcome = slot
            .ensure(identity, move || {
                let task_runtime = task_runtime;
                let conversation_store = conversation_store;
                let delivery_wake = delivery_wake;
                let app_ops = app_ops;
                async move {
                    let mut service = crate::agent_control::AgentControlService::new(
                        router,
                        task_runtime,
                        registry,
                    );
                    if let Some(wake) = delivery_wake {
                        service = service.with_delivery_wake(wake);
                    }
                    if let Some(store) = conversation_store {
                        service = service.with_conversation_store(store, service_workspace_id);
                    }
                    if let Some(ops) = app_ops {
                        service = service.with_app_ops(ops);
                    }
                    Ok(crate::agent_control::register_agent_control_tools_on_agent(
                        agent,
                        Arc::new(service),
                    )
                    .await)
                }
            })
            .await;
        match outcome {
            crate::agent_control::AgentControlBindOutcome::Reused => {}
            crate::agent_control::AgentControlBindOutcome::Installed {
                first: true,
                receipt,
            } => {
                tracing::info!(
                    added = receipt.added,
                    replaced = receipt.replaced,
                    "Registered unified model Agent control tools"
                );
            }
            crate::agent_control::AgentControlBindOutcome::Installed {
                first: false,
                receipt,
            } => {
                tracing::info!(
                    added = receipt.added,
                    replaced = receipt.replaced,
                    "Updated unified model Agent control tool binding"
                );
            }
            crate::agent_control::AgentControlBindOutcome::Failed { error, repeated } => {
                if !repeated {
                    tracing::warn!(
                        %error,
                        "Agent control tool binding failed; the next read retries"
                    );
                }
            }
        }
    }

    async fn validate_agent_address(
        &self,
        address: &crate::agent_router::AgentAddress,
    ) -> Result<(), AgentMessageSendError> {
        let control = self
            .conversation_control_for_scope(address.workspace_id.as_str())
            .await
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?;
        let conversation = control
            .store
            .get_conversation(&address.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
        if conversation.is_none() {
            return Err(AgentMessageSendError::ConversationNotFound {
                workspace_id: address.workspace_id.to_string(),
                conversation_id: address.conversation_id.clone(),
            });
        }
        Ok(())
    }

    async fn chat_runtime_for_agent(
        &self,
        address: &crate::agent_router::AgentAddress,
    ) -> Result<ScopedChatRuntime, AgentMessageSendError> {
        self.chat_runtime_for_scope(address.workspace_id.as_str())
            .await
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))
    }

    /// Resolve one immutable execution runtime by explicit workspace identity.
    ///
    /// `current_workspace` is deliberately not consulted. Once a command has
    /// accepted a workspace identity, later UI focus changes cannot retarget it.
    pub async fn chat_runtime_for_scope(
        &self,
        workspace_id: &str,
    ) -> anyhow::Result<ScopedChatRuntime> {
        // Lock order: lifecycle admission -> metadata registry -> runtime
        // registry/host lifecycle. Workspace deletion takes the write side and
        // therefore cannot evict or remove metadata between lookup and pin.
        let _lifecycle = self.workspace.transition.read().await;
        self.chat_runtime_for_scope_locked(workspace_id).await
    }

    async fn conversation_control_for_scope(
        &self,
        workspace_id: &str,
    ) -> anyhow::Result<ScopedConversationControl> {
        let _lifecycle = self.workspace.transition.read().await;
        if workspace_id == "global" {
            let binding = &self.workspace.global_conversation;
            let store = binding
                .store
                .clone()
                .ok_or_else(|| anyhow::anyhow!("global conversation store is unavailable"))?;
            return Ok(ScopedConversationControl {
                _lifetime: ScopedRuntimeLifetime::Global,
                store,
            });
        }

        let workspace = self
            .workspace
            .registry
            .list()?
            .into_iter()
            .find(|workspace| workspace.id.as_str() == workspace_id)
            .ok_or_else(|| anyhow::anyhow!("workspace '{workspace_id}' is not registered"))?;
        let (host, control_lease) = self
            .workspace
            .runtimes
            .get_or_open_control(workspace)
            .await?;
        Ok(ScopedConversationControl {
            _lifetime: ScopedRuntimeLifetime::Workspace {
                _lease: control_lease,
            },
            store: host.resources().conversation_store(),
        })
    }

    async fn current_conversation_control(
        &self,
    ) -> anyhow::Result<Option<(crate::workspace::WorkspaceId, ScopedConversationControl)>> {
        let _lifecycle = self.workspace.transition.read().await;
        let Some(host) = self.workspace.current.read().await.clone() else {
            return Ok(None);
        };
        let control_lease = self
            .workspace
            .runtimes
            .acquire_control_for_host(&host)
            .await?;
        Ok(Some((
            host.id().clone(),
            ScopedConversationControl {
                _lifetime: ScopedRuntimeLifetime::Workspace {
                    _lease: control_lease,
                },
                store: host.resources().conversation_store(),
            },
        )))
    }

    /// Read current local channel storage without loading project executors,
    /// AgentPool, plugins or Review. A missing current database is distinct
    /// from an unreadable/foreign scope and never creates a replacement file.
    #[cfg(feature = "channels")]
    pub(crate) async fn channel_chat_events_for_generation(
        &self,
        workspace_id: &str,
        expected_generation: &str,
    ) -> anyhow::Result<Option<Arc<crate::chat_event_log::ChatEventLog>>> {
        let publication = self.workspace.transition.clone().read_owned().await;
        if workspace_id == "global" {
            validate_workspace_product_data_generation(None, expected_generation)
                .map_err(anyhow::Error::msg)?;
            drop(publication);
            return Ok(Some(self.storage.chat_events.clone()));
        }
        let id = crate::workspace::WorkspaceId::from_raw(workspace_id.to_owned());
        let registry = self.workspace.registry.clone();
        let inspect_id = id.clone();
        let workspace = self
            .session
            .product_data_io
            .run("inspect original channel storage scope", move || {
                registry.inspect(&inspect_id).map_err(anyhow::Error::msg)
            })
            .await
            .map_err(anyhow::Error::msg)??;
        anyhow::ensure!(
            workspace.id == id,
            "channel storage manifest belongs to another registered identity"
        );
        validate_workspace_product_data_generation(Some(&workspace), expected_generation)
            .map_err(anyhow::Error::msg)?;
        if let Some(host) = self.workspace.runtimes.loaded_host(&id).await {
            let lease = self
                .workspace
                .runtimes
                .acquire_control_for_host(&host)
                .await?;
            let original = host.workspace().await;
            anyhow::ensure!(
                original.id == workspace.id
                    && original.opaque_product_data_generation()
                        == workspace.opaque_product_data_generation(),
                "channel storage belongs to a replaced workspace generation"
            );
            let log = host
                .resources()
                .chat_events()
                .retaining(lease.io_lifetime());
            // Thin scope inventory later captures execution with a fresh
            // generation check. Holding this read lock across that await (or
            // the next scope) would deadlock behind a queued writer.
            drop(publication);
            return Ok(Some(Arc::new(log)));
        }
        // The local workspace root names product storage even when its project
        // cwd is SSH. No remote adapter or host execution is involved here.
        self.session
            .product_data_io
            .run("read existing local channel database", move || {
                let root = workspace.root.canonicalize()?;
                anyhow::ensure!(root.is_dir(), "channel workspace root is not a directory");
                let identity = crate::workspace::WorkspaceIoIdentity::workspace(&workspace);
                let path = crate::workspace::layout::WorkspaceLayout::state_dir(&root)
                    .join("state.sqlite");
                let Some(database) =
                    crate::state::sqlite::open_existing_workspace_database(&path, &identity)?
                else {
                    return Ok(None);
                };
                let authority =
                    crate::state::business_authority::BusinessRuntimeAuthority::acquire(
                        &database,
                        &crate::state::business_schema::business_scope_id(&database),
                    )?;
                // No business recovery runs in this discovery path. The original
                // producer and publication lease only protect this accepted read.
                let log = crate::chat_event_log::ChatEventLog::from_existing_database(
                    database.retaining(authority),
                )
                .map_err(anyhow::Error::msg)?;
                drop(publication);
                Ok::<_, anyhow::Error>(Some(Arc::new(log)))
            })
            .await
            .map_err(anyhow::Error::msg)?
    }

    /// Channel effects validate the current registry manifest under the same
    /// publication lease that excludes unlink/recreate until admission ends.
    #[cfg(feature = "channels")]
    pub(crate) async fn channel_control_for_generation(
        &self,
        workspace_id: &str,
        expected: &str,
    ) -> anyhow::Result<(
        tokio::sync::OwnedRwLockReadGuard<()>,
        ScopedWorkspaceControl,
    )> {
        let publication = self.workspace.transition.clone().read_owned().await;
        let control = if workspace_id == "global" {
            ScopedWorkspaceControl {
                runtime: self.global_chat_runtime(),
                workspace: None,
            }
        } else {
            let registry = Arc::clone(&self.workspace.registry);
            let id = crate::workspace::WorkspaceId::from_raw(workspace_id.to_string());
            let workspace = self
                .session
                .product_data_io
                .run("validate channel workspace generation", move || {
                    registry.inspect(&id).map_err(anyhow::Error::msg)
                })
                .await
                .map_err(anyhow::Error::msg)??;
            validate_workspace_product_data_generation(Some(&workspace), expected)
                .map_err(anyhow::Error::msg)?;
            let runtime = self
                .chat_runtime_for_workspace_locked(workspace.clone())
                .await?;
            ScopedWorkspaceControl {
                runtime,
                workspace: Some(workspace),
            }
        };
        control
            .validate_generation(expected)
            .map_err(anyhow::Error::msg)?;
        Ok((publication, control))
    }

    pub async fn workspace_control_for_scope(
        &self,
        workspace_id: &str,
    ) -> anyhow::Result<ScopedWorkspaceControl> {
        let _lifecycle = self.workspace.transition.read().await;
        if workspace_id == "global" {
            return Ok(ScopedWorkspaceControl {
                runtime: self.global_chat_runtime(),
                workspace: None,
            });
        }
        let registry = Arc::clone(&self.workspace.registry);
        let id = crate::workspace::WorkspaceId::from_raw(workspace_id.to_string());
        let workspace = self
            .session
            .product_data_io
            .run("inspect workspace control scope", move || {
                registry.inspect(&id).map_err(anyhow::Error::msg)
            })
            .await
            .map_err(anyhow::Error::msg)??;
        let runtime = self
            .chat_runtime_for_workspace_locked(workspace.clone())
            .await?;
        Ok(ScopedWorkspaceControl {
            runtime,
            workspace: Some(workspace),
        })
    }

    /// Validate a captured product-data token against the very host/control lease returned.
    /// Callers keep this receipt through their operation; resolving by id again would lose
    /// the checked generation and could mutate a replacement workspace incarnation.
    pub async fn workspace_control_for_generation(
        &self,
        workspace_id: &str,
        expected_generation: &str,
    ) -> anyhow::Result<ScopedWorkspaceControl> {
        let control = self.workspace_control_for_scope(workspace_id).await?;
        control
            .validate_generation(expected_generation)
            .map_err(anyhow::Error::new)?;
        Ok(control)
    }

    /// Resolve one exact product-data authority without running synchronous
    /// registry I/O on a Tokio runtime thread.
    pub async fn product_data_for_scope(
        &self,
        workspace_id: &str,
        workspace_generation: &str,
    ) -> anyhow::Result<crate::product_data_io::ScopedProductData> {
        let _lifecycle = self.workspace.transition.read().await;
        let control = if workspace_id == "global" {
            ScopedWorkspaceControl {
                runtime: self.global_chat_runtime(),
                workspace: None,
            }
        } else {
            let registry = Arc::clone(&self.workspace.registry);
            let id = crate::workspace::WorkspaceId::from_raw(workspace_id.to_string());
            let workspace = self
                .session
                .product_data_io
                .run("resolve product-data workspace", move || {
                    registry.inspect(&id).map_err(anyhow::Error::msg)
                })
                .await
                .map_err(anyhow::Error::msg)??;
            validate_workspace_product_data_generation(Some(&workspace), workspace_generation)
                .map_err(anyhow::Error::msg)?;
            let runtime = self
                .chat_runtime_for_workspace_locked(workspace.clone())
                .await?;
            ScopedWorkspaceControl {
                runtime,
                workspace: Some(workspace),
            }
        };
        if workspace_id == "global" {
            control
                .validate_generation(workspace_generation)
                .map_err(anyhow::Error::msg)?;
        }
        Ok(crate::product_data_io::ScopedProductData::new(
            control,
            Arc::clone(&self.session.analysis_runs),
            self.session.product_data_io.clone(),
        ))
    }

    /// Capture the currently focused product-data authority for an interactive
    /// CLI/TUI command. The returned value carries explicit immutable scope;
    /// callers never infer a root from a long-lived Agent.
    pub async fn current_product_data(
        &self,
    ) -> Result<crate::product_data_io::ScopedProductData, ScopedControlError> {
        if self
            .workspace
            .transitioning
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ScopedControlError::WorkspaceTransition);
        }
        let _lifecycle = self.workspace.transition.read().await;
        if self
            .workspace
            .transitioning
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ScopedControlError::WorkspaceTransition);
        }
        let control = match self.workspace.current.read().await.clone() {
            Some(host) => {
                let workspace = host.workspace().await;
                let runtime = self
                    .chat_runtime_for_workspace_locked(workspace.clone())
                    .await
                    .map_err(|error| ScopedControlError::Runtime(error.to_string()))?;
                ScopedWorkspaceControl {
                    runtime,
                    workspace: Some(workspace),
                }
            }
            None => ScopedWorkspaceControl {
                runtime: self.global_chat_runtime(),
                workspace: None,
            },
        };
        Ok(crate::product_data_io::ScopedProductData::new(
            control,
            Arc::clone(&self.session.analysis_runs),
            self.session.product_data_io.clone(),
        ))
    }

    pub async fn product_data_for_runtime(
        &self,
        runtime: &ScopedChatRuntime,
    ) -> anyhow::Result<crate::product_data_io::ScopedProductData> {
        let _lifecycle = self.workspace.transition.read().await;
        let workspace_id = runtime.execution_scope().workspace_id();
        let workspace = if workspace_id == "global" {
            None
        } else {
            let registry = Arc::clone(&self.workspace.registry);
            let id = crate::workspace::WorkspaceId::from_raw(workspace_id.to_string());
            Some(
                self.session
                    .product_data_io
                    .run("resolve runtime product-data workspace", move || {
                        registry.inspect(&id).map_err(anyhow::Error::msg)
                    })
                    .await
                    .map_err(anyhow::Error::msg)??,
            )
        };
        let control = ScopedWorkspaceControl {
            runtime: runtime.clone(),
            workspace,
        };
        Ok(crate::product_data_io::ScopedProductData::new(
            control,
            Arc::clone(&self.session.analysis_runs),
            self.session.product_data_io.clone(),
        ))
    }

    async fn chat_runtime_for_scope_locked(
        &self,
        workspace_id: &str,
    ) -> anyhow::Result<ScopedChatRuntime> {
        if workspace_id == "global" {
            return Ok(self.global_chat_runtime());
        }

        let workspace = self
            .workspace
            .registry
            .list()?
            .into_iter()
            .find(|workspace| workspace.id.as_str() == workspace_id)
            .ok_or_else(|| anyhow::anyhow!("workspace '{workspace_id}' is not registered"))?;
        self.chat_runtime_for_workspace_locked(workspace).await
    }

    pub(crate) fn global_chat_runtime(&self) -> ScopedChatRuntime {
        let binding = &self.workspace.global_conversation;
        ScopedChatRuntime {
            _lifetime: ScopedRuntimeLifetime::Global,
            execution_scope: crate::workspace::WorkspaceExecutionScope::global(
                self.workspace.global_execution_root.clone(),
            ),
            workspace_io_identity: crate::workspace::WorkspaceIoIdentity::global(
                self.workspace.global_execution_root.clone(),
            ),
            workspace_generation: "global".to_string(),
            primary_agent: self.connection.primary_agent(),
            tool_executions: self.storage.tool_executions.clone(),
            chat_events: self.storage.chat_events.clone(),
            business_database: self.storage.business_database.clone(),
            trace_store: self.storage.trace_store.clone(),
            product_data_root: self.storage.product_data_root.clone(),
            artifact_config: self.storage.artifact_config.clone(),
            pool: self.connection.pool.clone(),
            task_runtime: self.tasks.runtime.clone(),
            review_integration: self.review_integration.clone(),
            verified_application_files: self.storage.verified_application_files.clone(),
            conversation_store: binding.store.clone(),
            runtime_state_store: binding.runtime_state.clone(),
            deletions: binding.deletions.clone(),
            handoffs: Arc::clone(&self.storage.conversation_archive),
        }
    }

    async fn chat_runtime_for_workspace_locked(
        &self,
        workspace: Workspace,
    ) -> anyhow::Result<ScopedChatRuntime> {
        let (host, control_lease) = self
            .workspace
            .runtimes
            .get_or_open_control(workspace)
            .await?;
        let seed_pool = self.connection.pool.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "Workspace execution requires the application AgentPool to be initialized"
            )
        })?;
        let execution = host.get_or_open_execution(seed_pool).await?;
        let task_runtime = execution.task_runtime();
        if self.agent_control_wake.get().is_some() {
            let workspace = host.workspace().await;
            self.bind_agent_control_tools(
                execution.control_binding(),
                &execution.primary_agent(),
                task_runtime.clone(),
                Some(host.resources().conversation_store()),
                workspace.id.as_str(),
                &workspace.opaque_product_data_generation(),
            )
            .await;
        }
        Ok(ScopedChatRuntime {
            _lifetime: ScopedRuntimeLifetime::Workspace {
                _lease: control_lease,
            },
            execution_scope: host.execution_scope(),
            workspace_io_identity: host.workspace_io_identity(),
            workspace_generation: host.workspace().await.opaque_product_data_generation(),
            primary_agent: execution.primary_agent(),
            tool_executions: host.resources().tool_executions(),
            chat_events: host.resources().chat_events(),
            business_database: host.resources().business_database(),
            trace_store: host.resources().trace_store(),
            product_data_root: host.resources().state_dir().to_path_buf(),
            artifact_config: host.resources().artifact_config(),
            pool: Some(execution.pool()),
            task_runtime: Some(task_runtime),
            review_integration: Some(execution.review_integration()),
            verified_application_files: Ok(host.resources().verified_application_file_resolver()),
            conversation_store: Some(host.resources().conversation_store()),
            runtime_state_store: Some(host.resources().runtime_state_store()),
            deletions: host.resources().deletion_service(),
            handoffs: Arc::clone(&self.storage.conversation_archive),
        })
    }

    fn kick_agent_delivery(
        self: &Arc<Self>,
        target: crate::agent_router::AgentAddress,
    ) -> Result<(), AgentMessageSendError> {
        let state = Arc::clone(self);
        let supervisor = Arc::clone(&self.agent_deliveries);
        let operation_target = target.clone();
        let delivery_cancel = supervisor.cancellation_token();
        let recovery_state = Arc::downgrade(self);
        let recover: Arc<dyn Fn(crate::agent_router::AgentAddress) + Send + Sync> = Arc::new(
            move |target: crate::agent_router::AgentAddress| {
                if let Some(state) = recovery_state.upgrade()
                    && let Err(error) = state.kick_agent_delivery(target.clone())
                {
                    tracing::error!(conversation = %target.conversation_id, %error, "Agent delivery recovery wake failed");
                }
            },
        );
        supervisor.supervise(target, recover, move |cycle| async move {
            loop {
                state
                    .drain_agent_target(&operation_target, delivery_cancel.clone())
                    .await;
                match cycle.complete() {
                    Ok(true) => continue,
                    Ok(false) => return,
                    Err(error) => {
                        tracing::error!(
                            target = %operation_target.conversation_id,
                            %error,
                            "Agent delivery supervisor failed to settle target cycle"
                        );
                        return;
                    }
                }
            }
        })?;
        Ok(())
    }

    async fn drain_agent_target(
        self: &Arc<Self>,
        target: &crate::agent_router::AgentAddress,
        shutdown: CancellationToken,
    ) {
        loop {
            if shutdown.is_cancelled() {
                return;
            }
            let pending = match self.agent_router.pending(target).await {
                Ok(pending) => pending,
                Err(error) => {
                    tracing::error!(
                        workspace = %target.workspace_id,
                        conversation = %target.conversation_id,
                        %error,
                        "Agent inbox replay failed"
                    );
                    return;
                }
            };
            if pending.is_empty() {
                return;
            }
            if let Some(next_attempt_at) = match self.agent_router.next_attempt_at(target).await {
                Ok(deadline) => deadline,
                Err(error) => {
                    tracing::error!(%error, "Agent inbox retry deadline could not be read");
                    return;
                }
            } {
                let delay = next_attempt_at
                    .signed_duration_since(chrono::Utc::now())
                    .to_std()
                    .unwrap_or(std::time::Duration::ZERO);
                if !delay.is_zero() {
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }
            }
            let active = match self
                .session
                .foreground_turns
                .snapshots_for_conversation_scoped(
                    target.workspace_id.as_str(),
                    &target.conversation_id,
                ) {
                Ok(active) => active,
                Err(error) => {
                    tracing::error!(%error, "Agent delivery could not inspect target activity");
                    return;
                }
            };
            match self
                .reconcile_agent_delivery_in_flight(target, &active, &shutdown)
                .await
            {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, "in-flight Agent delivery reconciliation failed");
                    return;
                }
            }
            let delivered = if active.is_empty() {
                self.deliver_agent_message_cold(target, &shutdown).await
            } else {
                self.deliver_agent_message_live(target, &active, &shutdown)
                    .await
            };
            match delivered {
                Ok(true) => {}
                Ok(false) => {
                    // A typed steer rejection records Deferred with a bounded
                    // retry deadline. Re-enter the loop so that deadline, not
                    // the whole foreground turn settlement, controls the next
                    // attempt. Paths that did not create a deferred receipt
                    // still wait for activity to change and cannot busy-loop.
                    match self.agent_router.next_attempt_at(target).await {
                        Ok(Some(_)) => continue,
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(%error, "Agent delivery retry deadline could not be read");
                            return;
                        }
                    }
                    let next_active = self
                        .session
                        .foreground_turns
                        .snapshots_for_conversation_scoped(
                            target.workspace_id.as_str(),
                            &target.conversation_id,
                        )
                        .unwrap_or_default();
                    if let Some(snapshot) = next_active.first()
                        && let Ok(waiter) = self.session.foreground_turns.settlement_waiter_scoped(
                            target.workspace_id.as_str(),
                            snapshot.surface,
                            &target.conversation_id,
                            &snapshot.root_turn_id,
                        )
                    {
                        tokio::select! {
                            _ = shutdown.cancelled() => return,
                            _ = waiter.wait() => {}
                        }
                    } else {
                        tokio::select! {
                            _ = shutdown.cancelled() => return,
                            _ = tokio::time::sleep(AGENT_DELIVERY_RETRY_DELAY) => {}
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        workspace = %target.workspace_id,
                        conversation = %target.conversation_id,
                        %error,
                        "Agent inbox delivery paused"
                    );
                    return;
                }
            }
        }
    }

    async fn reconcile_agent_delivery_in_flight(
        self: &Arc<Self>,
        target: &crate::agent_router::AgentAddress,
        active: &[crate::foreground_turn::ForegroundTurnSnapshot],
        shutdown: &CancellationToken,
    ) -> Result<bool, AgentMessageSendError> {
        let Some(in_flight) = self.agent_router.in_flight_claim(target).await? else {
            return Ok(false);
        };
        if !in_flight.effect_started {
            self.reconcile_in_flight_visibility(target, &in_flight.claim.payload, true)
                .await?;
            self.agent_router
                .turn_settled(
                    &in_flight.claim,
                    Some(in_flight.turn_id.clone()),
                    crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                    false,
                    agent_delivery_unknown_reason("effect started state was not durably observed"),
                    false,
                    None,
                )
                .await?;
            return Ok(true);
        }
        let exact = active
            .iter()
            .find(|snapshot| snapshot.active_turn_id == in_flight.turn_id);
        let Some(snapshot) = exact else {
            self.reconcile_owner_lost_transcript(target).await?;
            self.reconcile_in_flight_visibility(target, &in_flight.claim.payload, true)
                .await?;
            self.agent_router
                .turn_settled(
                    &in_flight.claim,
                    Some(in_flight.turn_id),
                    crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                    in_flight.phase == crate::agent_router::AgentDeliveryPhase::Drained,
                    agent_delivery_unknown_reason(
                        "Agent delivery side effect started before owner loss; automatic replay is blocked",
                    ),
                    false,
                    None,
                )
                .await?;
            return Ok(true);
        };
        let waiter = self
            .session
            .foreground_turns
            .settlement_waiter_scoped(
                target.workspace_id.as_str(),
                snapshot.surface,
                &target.conversation_id,
                &snapshot.root_turn_id,
            )
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?;
        let Some(settlement) = wait_for_live_delivery_or_shutdown(shutdown, waiter.wait()).await
        else {
            return Ok(true);
        };
        let settlement =
            settlement.map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?;
        self.reconcile_in_flight_visibility(target, &in_flight.claim.payload, true)
            .await?;
        match settlement.outcome {
            crate::chat_driver::TurnOutcome::Completed
                if !in_flight.claim.payload.expects_reply() =>
            {
                self.agent_router
                    .turn_settled(
                        &in_flight.claim,
                        Some(in_flight.turn_id),
                        crate::agent_router::AgentDeliveryOutcome::Completed,
                        true,
                        None,
                        false,
                        None,
                    )
                    .await?;
            }
            crate::chat_driver::TurnOutcome::Completed => {
                self.agent_router
                    .turn_settled(
                        &in_flight.claim,
                        Some(in_flight.turn_id),
                        crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                        true,
                        agent_delivery_unknown_reason(
                            "turn completed after owner loss without a delivery-owned reply terminal",
                        ),
                        false,
                        None,
                    )
                    .await?;
            }
            crate::chat_driver::TurnOutcome::Cancelled => {
                self.agent_router
                    .turn_settled(
                        &in_flight.claim,
                        Some(in_flight.turn_id),
                        crate::agent_router::AgentDeliveryOutcome::Cancelled,
                        true,
                        Some("target turn was cancelled after injection".to_string()),
                        false,
                        None,
                    )
                    .await?;
            }
            crate::chat_driver::TurnOutcome::Failed(failure) => {
                self.agent_router
                    .turn_settled(
                        &in_flight.claim,
                        Some(in_flight.turn_id),
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        true,
                        Some(format!("{}: {}", failure.code, failure.message)),
                        false,
                        None,
                    )
                    .await?;
            }
        }
        Ok(true)
    }

    async fn reconcile_owner_lost_transcript(
        &self,
        target: &crate::agent_router::AgentAddress,
    ) -> Result<(), AgentMessageSendError> {
        let runtime = self.chat_runtime_for_agent(target).await?;
        let store = runtime.conversation_store().ok_or_else(|| {
            AgentMessageSendError::Conversation(
                "target conversation store is unavailable".to_string(),
            )
        })?;
        let runtime_state = runtime.runtime_state_store().ok_or_else(|| {
            AgentMessageSendError::Conversation(
                "target runtime state store is unavailable".to_string(),
            )
        })?;
        if runtime_state
            .load_runtime_state(&target.conversation_id, &target.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?
            .is_some()
        {
            let context = echo_agent::memory::PersistenceCallContext::with_timeout(
                std::time::Duration::from_secs(30),
            )
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
            let settlement = echo_agent::state::settle_pending_transcript_projection(
                store.as_ref(),
                runtime_state.as_ref(),
                &target.conversation_id,
                &target.conversation_id,
                context,
            )
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
            if settlement.status
                != echo_agent::memory::TranscriptProjectionSettlementStatus::Settled
            {
                return Err(AgentMessageSendError::Conversation(
                    "owner-lost transcript projection remains unsettled".to_string(),
                ));
            }
        }
        Ok(())
    }

    async fn reconcile_in_flight_visibility(
        &self,
        target: &crate::agent_router::AgentAddress,
        payload: &crate::agent_router::AgentMessage,
        allow_empty: bool,
    ) -> Result<(), AgentMessageSendError> {
        let workspace_id = target.workspace_id.as_str();
        let conversation_id = &target.conversation_id;
        let runtime = self.chat_runtime_for_agent(target).await?;
        let pending = runtime
            .conversation_visibility()
            .map_err(AgentMessageSendError::Conversation)?
            .pending_internal_turns(workspace_id, conversation_id)
            .await
            .map_err(AgentMessageSendError::Conversation)?;
        let Some(intent) = pending.get(&payload.message_id) else {
            return Ok(());
        };
        let instruction = render_agent_delivery_instruction(payload);
        self.settle_internal_delivery_visibility(
            &runtime,
            target,
            &payload.message_id,
            Some(intent.start_index),
            &instruction,
            chrono::Utc::now(),
            allow_empty,
        )
        .await
    }

    async fn deliver_agent_message_live(
        self: &Arc<Self>,
        target: &crate::agent_router::AgentAddress,
        active: &[crate::foreground_turn::ForegroundTurnSnapshot],
        shutdown: &CancellationToken,
    ) -> Result<bool, AgentMessageSendError> {
        let runtime = self.chat_runtime_for_agent(target).await?;
        let pool = runtime.pool().ok_or_else(|| {
            AgentMessageSendError::Workspace(
                "target workspace AgentPool is not available".to_string(),
            )
        })?;
        let Some(execution) = pool
            .lease_existing(&target.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?
        else {
            return Ok(false);
        };
        let Some(claim) = self.agent_router.claim_next(target).await? else {
            return Ok(true);
        };
        if claim.payload.expects_reply() {
            self.agent_router
                .defer(
                    &claim,
                    "reply-bearing Agent delivery waits for a delivery-owned cold turn",
                )
                .await?;
            return Ok(false);
        }
        if claim.payload.origin != crate::agent_router::AgentMessageOrigin::User
            && self
                .agent_delivery_involves_side_conversation(&claim.payload)
                .await?
        {
            self.agent_router
                .defer(
                    &claim,
                    "internal Agent messages wait for a delivery-owned cold turn",
                )
                .await?;
            return Ok(false);
        }
        let agent = execution.agent();
        let instruction = render_agent_delivery_instruction(&claim.payload);
        let Some(snapshot) = exact_live_delivery_candidate(active) else {
            self.agent_router
                .defer(
                    &claim,
                    "foreground projection has no unique candidate for the Agent active turn",
                )
                .await?;
            return Ok(false);
        };
        let waiter = match self.session.foreground_turns.settlement_waiter_scoped(
            target.workspace_id.as_str(),
            snapshot.surface,
            &target.conversation_id,
            &snapshot.root_turn_id,
        ) {
            Ok(waiter) => waiter,
            Err(_) => {
                self.agent_router
                    .defer(
                        &claim,
                        "exact foreground candidate settled before steer admission",
                    )
                    .await?;
                return Ok(false);
            }
        };
        let input = (|| -> std::io::Result<echo_agent::llm::types::Message> {
            let spill_dir = runtime.user_input_spill_dir();
            let mut prepared =
                crate::prepared_turn::PreparedUserTurn::runtime_instruction(instruction.clone());
            prepared.bind_agent_input(
                &claim.payload,
                &spill_dir,
                &target.conversation_id,
                &snapshot.active_turn_id,
            )?;
            prepared.to_message()
        })();
        let input = match input {
            Ok(input) => input,
            Err(error) => {
                self.agent_router
                    .turn_settled(
                        &claim,
                        None,
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        false,
                        Some(format!(
                            "Agent input preparation failed before injection: {error}"
                        )),
                        false,
                        None,
                    )
                    .await?;
                return Ok(true);
            }
        };
        self.agent_router
            .begin_injection(&claim, snapshot.active_turn_id.clone())
            .await?;
        match agent
            .steer_input_tracked(Some(&snapshot.active_turn_id), input)
            .await
        {
            Ok(mut receipt) => {
                let turn_id = receipt.turn_id().to_string();
                if claim.payload.origin == crate::agent_router::AgentMessageOrigin::User
                    && let Err(error) = self
                        .record_user_steer_for_active_turn(
                            target.workspace_id.as_str(),
                            &target.conversation_id,
                            &snapshot.active_turn_id,
                            claim.payload.text(),
                        )
                        .await
                {
                    tracing::debug!(%error, "user steer constraint was not bound to a TaskRun");
                }
                self.agent_router
                    .mailbox_accepted(&claim, turn_id.clone())
                    .await?;
                let drained = tokio::select! {
                    _ = shutdown.cancelled() => {
                        let reason = agent_delivery_unknown_reason("delivery shutdown while waiting for model-context drain");
                        self.agent_router
                            .turn_settled(
                                &claim,
                                Some(turn_id.clone()),
                                crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                                false,
                                reason,
                                false,
                                None,
                            )
                            .await?;
                        return Ok(true);
                    }
                    state = receipt.wait_for_drained() => state,
                };
                if !drained.was_drained() {
                    self.agent_router
                        .turn_settled(
                            &claim,
                            Some(turn_id.clone()),
                            crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                            false,
                            agent_delivery_unknown_reason(
                                "live Agent delivery mailbox did not confirm consumption before the target turn settled",
                            ),
                            false,
                            None,
                        )
                        .await?;
                    return Ok(true);
                }
                self.agent_router.drained(&claim, turn_id.clone()).await?;
                let Some(settlement) =
                    wait_for_live_delivery_or_shutdown(shutdown, waiter.wait()).await
                else {
                    self.agent_router
                        .turn_settled(
                            &claim,
                            Some(turn_id.clone()),
                            crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                            true,
                            agent_delivery_unknown_reason(
                                "delivery shutdown while waiting for target turn settlement",
                            ),
                            false,
                            None,
                        )
                        .await?;
                    return Ok(true);
                };
                let settlement =
                    settlement.map_err(|error| AgentMessageSendError::Workspace(error.to_string()));
                let (outcome, reason) = match settlement {
                    Ok(settlement) => (
                        agent_delivery_outcome(&settlement.outcome),
                        agent_delivery_reason(&settlement.outcome),
                    ),
                    Err(error) => (
                        crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                        agent_delivery_unknown_reason(error.to_string()),
                    ),
                };
                self.agent_router
                    .turn_settled(&claim, None, outcome, true, reason, false, None)
                    .await?;
                Ok(true)
            }
            Err(error) if is_explicit_live_steer_rejection(&error) => {
                self.agent_router.defer(&claim, error.to_string()).await?;
                Ok(false)
            }
            Err(error) => {
                self.agent_router
                    .turn_settled(
                        &claim,
                        None,
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        false,
                        Some(error.to_string()),
                        false,
                        None,
                    )
                    .await?;
                Ok(true)
            }
        }
    }

    /// 沿原输入日志固定唯一任务去向；此成功不代表TaskRuntime、mailbox或Applied。
    pub(crate) async fn bind_user_input_target(
        &self,
        runtime: &ScopedChatRuntime,
        source: crate::conversation_input::ConversationInputSource,
        projection: &crate::conversation_input::ConversationInputProjection,
        run_id: &str,
        turn_id: &str,
    ) -> Result<crate::conversation_input::BoundRunInput, String> {
        use crate::conversation_input::ConversationInputPhase;
        let receipt = &projection.receipt;
        let attempt = projection
            .active_attempt
            .as_ref()
            .ok_or_else(|| "原输入投递 attempt 不可用".to_string())?;
        if receipt.phase != ConversationInputPhase::AttemptStarted
            || receipt.identity != attempt.identity
            || receipt.attempt != Some(attempt.attempt)
            || receipt.attempt_id.as_deref() != Some(attempt.attempt_id.as_str())
            || receipt.turn_id.as_deref() != Some(attempt.turn_id.as_str())
            || turn_id != attempt.turn_id
            || run_id.trim().is_empty()
        {
            return Err("原输入 attempt 与准确任务准入不匹配，未投递".to_string());
        }
        if projection.claimed_before_current && projection.task_target.is_none() {
            return Err(
                "旧输入已有claim而任务去向未知，保留RecoveryRequired，禁止改绑新任务".to_string(),
            );
        }
        let input = crate::tasks::task_runtime::RunInputSnapshot {
            source,
            identity: receipt.identity.clone(),
            payload: projection.payload.clone(),
        };
        input.validate()?;
        if runtime.execution_scope().workspace_id() != receipt.identity.address.workspace_id {
            return Err("原输入与捕获的运行上下文不匹配，未投递".to_string());
        }
        runtime
            .conversation_inputs()
            .bind_task_target(attempt.clone(), run_id.to_string())
            .await
            .map_err(|error| error.to_string())?;
        Ok(crate::conversation_input::BoundRunInput {
            target: crate::conversation_input::ConversationInputTaskTarget {
                run_id: run_id.to_string(),
                turn_id: turn_id.to_string(),
                identity: receipt.identity.clone(),
            },
            snapshot: input,
        })
    }

    /// 首轮沿既有RunTurnBinding传递原文；不把PreparedUserTurn引用预览当作完整Goal。
    pub async fn bind_initial_user_input(
        &self,
        runtime: &ScopedChatRuntime,
        source: crate::conversation_input::ConversationInputSource,
        projection: &crate::conversation_input::ConversationInputProjection,
        binding: Option<crate::tasks::task_runtime::RunTurnBinding>,
    ) -> Result<
        (
            crate::tasks::task_runtime::RunTurnBinding,
            crate::conversation_input::BoundRunInput,
        ),
        String,
    > {
        use crate::tasks::task_runtime::{RunTurnBinding, RunTurnOrigin, TurnVisibility};
        let attempt = projection
            .active_attempt
            .as_ref()
            .ok_or_else(|| "原输入attempt不存在".to_string())?;
        let mut binding = binding.unwrap_or_else(|| RunTurnBinding {
            domain_plugin: projection.payload.domain_plugin.clone(),
            run_id: None,
            turn_id: attempt.turn_id.clone(),
            root_message_id: attempt.turn_id.clone(),
            origin: RunTurnOrigin::User,
            transcript_visibility: TurnVisibility::Visible,
            expected_resume: None,
        });
        let run_id = binding.run_id.clone().unwrap_or_else(|| {
            crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(&binding.turn_id)
        });
        binding.run_id = Some(run_id.clone());
        let input = self
            .bind_user_input_target(runtime, source, projection, &run_id, &binding.turn_id)
            .await?;
        Ok((binding, input))
    }

    /// 原输入 attempt 和精确前台 TaskRun 共同授权投递；持久接受失败不触碰mailbox。
    pub async fn accept_user_input_for_active_turn(
        &self,
        foreground: &crate::foreground_turn::ForegroundTurnControl,
        source: crate::conversation_input::ConversationInputSource,
        projection: &crate::conversation_input::ConversationInputProjection,
    ) -> Result<crate::tasks::task_runtime::RunInputAcceptance, String> {
        let attempt = projection
            .active_attempt
            .as_ref()
            .ok_or_else(|| "原输入attempt不存在".to_string())?;
        let address = &projection.receipt.identity.address;
        let snapshots = foreground
            .snapshots_for_conversation_scoped(&address.workspace_id, &address.conversation_id)
            .map_err(|error| error.to_string())?;
        let snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.active_turn_id == attempt.turn_id)
            .ok_or_else(|| "原输入目标turn已变化，未投递".to_string())?;
        let run_id = snapshot
            .run_id
            .clone()
            .ok_or_else(|| "原turn的TaskRun身份尚未发布，输入继续保留".to_string())?;
        let runtime = self
            .chat_runtime_for_scope(&address.workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let store = runtime
            .task_runtime()
            .ok_or_else(|| "原输入的TaskRuntime不可用，未投递".to_string())?;
        let input = self
            .bind_user_input_target(&runtime, source, projection, &run_id, &attempt.turn_id)
            .await?;
        let turn_id = attempt.turn_id.clone();
        crate::tasks::task_runtime::TaskRuntimeOperation::new(store)
            .run_store("投递前持久接受原用户输入", move |store| {
                store.accept_run_steer_input(
                    &run_id,
                    &turn_id,
                    input.snapshot.source,
                    &input.snapshot.identity,
                    &input.snapshot.payload,
                )
            })
            .await
            .map_err(|error| error.to_string())
    }

    /// GUI/IM共用原消费顺序：outer错误只代表持久接受/准确目标未准许，inner保原mailbox结果。
    /// 用户输入不受agent自动权限门控；本检查只防应用自身丢输入或投到错误运行。
    pub async fn steer_user_input_for_active_turn(
        &self,
        foreground: &crate::foreground_turn::ForegroundTurnControl,
        source: crate::conversation_input::ConversationInputSource,
        projection: &crate::conversation_input::ConversationInputProjection,
        agent: &crate::agent_handle::AgentHandle,
        message: echo_agent::prelude::Message,
    ) -> Result<
        Result<echo_agent::agent::AgentSteerReceipt, echo_agent::agent::TurnSteerError>,
        String,
    > {
        let accepted = self
            .accept_user_input_for_active_turn(foreground, source, projection)
            .await?;
        let current = foreground
            .snapshots_for_conversation_scoped(
                &accepted.identity.address.workspace_id,
                &accepted.identity.address.conversation_id,
            )
            .map_err(|error| error.to_string())?;
        if !current.iter().any(|turn| {
            turn.active_turn_id == accepted.turn_id
                && turn.run_id.as_deref() == Some(accepted.run_id.as_str())
                && !turn.cancellation_requested
        }) {
            return Err("持久接受后的原目标已结束、取消或切换，输入保留且未投递".to_string());
        }
        #[cfg(test)]
        if let Some(attempt) = projection.active_attempt.as_ref() {
            attempt.observation.mark_mailbox_invocation();
        }
        Ok(agent
            .steer_input_tracked(Some(&accepted.turn_id), message)
            .await)
    }

    /// Record one accepted user-authored steer against the exact foreground
    /// TaskRun binding. The foreground owner is the identity authority for
    /// ordinary, resumed, and internal continuation turns.
    pub async fn record_user_steer_for_active_turn(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        active_turn_id: &str,
        text: &str,
    ) -> Result<bool, String> {
        if text.trim().is_empty() {
            return Ok(false);
        }
        let snapshots = self
            .session
            .foreground_turns
            .snapshots_for_conversation_scoped(workspace_id, conversation_id)
            .map_err(|error| error.to_string())?;
        let run_id = snapshots
            .iter()
            .find(|snapshot| snapshot.active_turn_id == active_turn_id)
            .and_then(|snapshot| snapshot.run_id.clone());
        let Some(run_id) = run_id else {
            return Ok(false);
        };
        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let Some(store) = runtime.task_runtime() else {
            return Ok(false);
        };
        let turn_id = active_turn_id.to_string();
        let text = text.to_string();
        crate::tasks::task_runtime::TaskRuntimeOperation::new(store)
            .run_store("record user steer constraint", move |store| {
                store.record_run_steer(&run_id, &turn_id, &text)
            })
            .await
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    fn retain_cold_delivery_execution(
        lease: &crate::foreground_turn::ForegroundTurnLease,
        execution: crate::agent_pool::AgentPoolExecutionLease,
    ) -> Arc<std::sync::Mutex<Option<crate::agent_pool::AgentPoolExecutionLease>>> {
        // This cell only has synchronous take/observation operations. It must
        // share the exact lease hook used by GUI, not silently miss a busy lock.
        let execution = Arc::new(std::sync::Mutex::new(Some(execution)));
        lease.retain_execution(execution.clone());
        execution
    }

    async fn deliver_agent_message_cold(
        self: &Arc<Self>,
        target: &crate::agent_router::AgentAddress,
        shutdown: &CancellationToken,
    ) -> Result<bool, AgentMessageSendError> {
        let runtime = self.chat_runtime_for_agent(target).await?;
        self.prepare_side_conversation_model(target.workspace_id.as_str(), &target.conversation_id)
            .await
            .map_err(AgentMessageSendError::Workspace)?;
        let Some(claim) = self.agent_router.claim_next(target).await? else {
            return Ok(true);
        };
        let side_delivery = self
            .agent_delivery_involves_side_conversation(&claim.payload)
            .await?;
        let root_turn_id = claim.payload.delivery_turn_id();
        let lease = match runtime
            .begin_turn(
                &self.session.foreground_turns,
                crate::foreground_turn::ForegroundTurnSurface::Agent,
                &target.conversation_id,
                root_turn_id.clone(),
            )
            .await
        {
            Ok(lease) => lease,
            Err(crate::conversation_deletion::ConversationDeletionError::Foreground(
                crate::foreground_turn::ForegroundTurnError::Busy { .. },
            )) => {
                self.agent_router
                    .defer(
                        &claim,
                        "target conversation became busy before cold delivery",
                    )
                    .await?;
                return Ok(false);
            }
            Err(error) => return Err(AgentMessageSendError::Conversation(error.to_string())),
        };
        if shutdown.is_cancelled() {
            let _settled = self
                .agent_router
                .turn_settled(
                    &claim,
                    Some(root_turn_id.clone()),
                    crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                    false,
                    agent_delivery_unknown_reason("shutdown before cold delivery effect admission"),
                    false,
                    None,
                )
                .await?;
            drop(lease);
            return Ok(true);
        }
        let transcript_count_before = if side_delivery
            && claim.payload.origin != crate::agent_router::AgentMessageOrigin::User
        {
            Some(
                runtime
                    .conversation_store()
                    .ok_or_else(|| {
                        AgentMessageSendError::Conversation(
                            "target conversation store is unavailable".to_string(),
                        )
                    })?
                    .count_messages(&target.conversation_id)
                    .await
                    .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?,
            )
        } else {
            None
        };
        let instruction = render_agent_delivery_instruction(&claim.payload);
        if let Some(start_index) = transcript_count_before {
            let epoch = runtime
                .conversation_store()
                .ok_or_else(|| {
                    AgentMessageSendError::Conversation(
                        "target conversation store is unavailable".to_string(),
                    )
                })?
                .get_projection_authority(&target.conversation_id)
                .await
                .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?
                .ok_or_else(|| {
                    AgentMessageSendError::Conversation(
                        "internal turn has no managed conversation epoch".to_string(),
                    )
                })?
                .epoch;
            runtime
                .conversation_visibility()
                .map_err(AgentMessageSendError::Conversation)?
                .prepare_internal_turn(
                    target.workspace_id.as_str(),
                    &target.conversation_id,
                    epoch,
                    &claim.payload.message_id,
                    start_index,
                    &instruction,
                )
                .await
                .map_err(AgentMessageSendError::Conversation)?;
        }
        let execution = match runtime.agent_for(&target.conversation_id).await {
            Ok(execution) => execution,
            Err(error) => {
                let detail = format!("AgentPool admission failed: {error}");
                self.settle_internal_delivery_visibility(
                    &runtime,
                    target,
                    &claim.payload.message_id,
                    transcript_count_before,
                    &instruction,
                    chrono::Utc::now(),
                    true,
                )
                .await?;
                self.agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        false,
                        Some(detail),
                        claim.attempt < MAX_AGENT_DELIVERY_ATTEMPTS,
                        None,
                    )
                    .await?;
                return Ok(true);
            }
        };
        let spill_dir = runtime.user_input_spill_dir();
        let mut turn = match runtime
            .verified_application_file_resolver()
            .and_then(|resolver| {
                crate::prepared_turn::PreparedUserTurn::build_with_resolver(
                    crate::prepared_turn::UserTurnInput {
                        text: &instruction,
                        attachments: &[],
                        spill_dir: &spill_dir,
                        conversation_id: Some(&target.conversation_id),
                        turn_id: Some(&root_turn_id),
                    },
                    resolver.as_deref(),
                )
                .map_err(|error| error.to_string())
            })
            .and_then(|mut turn| {
                turn.bind_agent_input(
                    &claim.payload,
                    &spill_dir,
                    &target.conversation_id,
                    &root_turn_id,
                )
                .map_err(|error| error.to_string())?;
                Ok(turn)
            }) {
            Ok(turn) => turn,
            Err(error) => {
                let detail = format!("Agent message preparation failed: {error}");
                self.settle_internal_delivery_visibility(
                    &runtime,
                    target,
                    &claim.payload.message_id,
                    transcript_count_before,
                    &instruction,
                    chrono::Utc::now(),
                    true,
                )
                .await?;
                self.agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        false,
                        Some(detail),
                        false,
                        None,
                    )
                    .await?;
                return Ok(true);
            }
        };
        if claim.payload.origin != crate::agent_router::AgentMessageOrigin::User
            || matches!(
                &claim.payload.payload,
                crate::agent_router::AgentMessagePayload::Reply { .. }
            )
        {
            turn.authorship = crate::prepared_turn::InstructionAuthorship::Runtime;
        }
        let capture = Arc::new(AgentDeliveryCaptureSink::default());
        let sink: Arc<dyn crate::chat_driver::ChatSink> = if side_delivery {
            crate::chat_event_log::bind_surface_chat_sink(
                crate::chat_event_log::ChatSurface::Agent,
                capture.clone(),
                runtime.chat_events(),
                runtime.tool_executions(),
                target.workspace_id.to_string(),
                Some(target.conversation_id.clone()),
                root_turn_id.clone(),
            )
        } else {
            capture.clone()
        };
        let resources = Arc::new(crate::chat_resources::ChatResources {
            notification_source: None,
            execution_scope: runtime.execution_scope().clone(),
            workspace_io_receipt: Some(runtime.workspace_io_receipt()),
            pool: runtime.pool(),
            store: runtime.task_runtime(),
            sink,
            webhook_emitter: Some(self.webhook.emitter.clone()),
            conv_id: Some(target.conversation_id.clone()),
            root_message_id: root_turn_id.clone(),
            attachments: turn.inline_attachment_refs(),
            cancel: lease.cancellation_token(),
            review_integration: runtime.review_integration(),
            memory_generation: None,
            human_loop_provider: Some(Arc::new(crate::hitl::HitlDispatcher::new())),
        });
        let agent = execution.agent();
        let turn_cancel = lease.cancellation_token();
        self.agent_router
            .begin_injection(&claim, root_turn_id.clone())
            .await?;
        let (observation_tx, observation_rx) = tokio::sync::oneshot::channel();
        let observation_tx = Arc::new(Mutex::new(Some(observation_tx)));
        let router = Arc::clone(&self.agent_router);
        let observed_claim = claim.clone();
        let observed_turn_id = root_turn_id.clone();
        let input_observer: crate::chat_driver::InputReceiptObserver = Arc::new(
            move |mut receipt| {
                let observation_tx = Arc::clone(&observation_tx);
                let router = Arc::clone(&router);
                let claim = observed_claim.clone();
                let expected_turn_id = observed_turn_id.clone();
                Box::pin(async move {
                    let observation = if receipt.turn_id() != expected_turn_id {
                        Err(format!(
                            "cold Agent delivery receipt turn mismatch: expected {expected_turn_id}, got {}",
                            receipt.turn_id()
                        ))
                    } else {
                        let accepted = receipt
                            .wait_for_accepted()
                            .await
                            .map_err(|error| error.to_string())?;
                        let drained_state = match accepted {
                            echo_agent::runtime::TurnInputState::Accepted => receipt
                                .wait_for_drained()
                                .await
                                .map_err(|error| error.to_string())?,
                            state => state,
                        };
                        match drained_state {
                            echo_agent::runtime::TurnInputState::Drained
                            | echo_agent::runtime::TurnInputState::TurnSettled {
                                drained: true,
                                ..
                            } => {
                                router
                                    .mailbox_accepted(&claim, expected_turn_id.clone())
                                    .await
                                    .map_err(|error| error.to_string())?;
                                router
                                    .drained(&claim, expected_turn_id.clone())
                                    .await
                                    .map(|_| true)
                                    .map_err(|error| error.to_string())
                            }
                            echo_agent::runtime::TurnInputState::Pending
                            | echo_agent::runtime::TurnInputState::Accepted
                            | echo_agent::runtime::TurnInputState::TurnSettled {
                                drained: false,
                                ..
                            } => Ok(false),
                        }
                    };
                    if let Some(sender) = observation_tx.lock().await.take() {
                        let _ = sender.send(observation);
                    }
                    Ok(())
                })
            },
        );
        let execution = Self::retain_cold_delivery_execution(&lease, execution);
        let driver = crate::foreground_turn::drive_foreground_chat_with_input_observer(
            lease,
            &agent,
            &turn,
            resources,
            input_observer,
        );
        tokio::pin!(driver);
        let outcome = tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                turn_cancel.cancel();
                driver.await
            }
            outcome = &mut driver => outcome,
        };
        if let Some(error) = outcome
            .as_ref()
            .err()
            .filter(|error| error.is_observation())
        {
            return Err(AgentMessageSendError::Workspace(error.to_string()));
        }
        let effect_cutoff = chrono::Utc::now();
        let input_drained = observation_rx.await.unwrap_or_else(|_| {
            Err("cold Agent delivery input observer ended without a receipt".to_string())
        });
        let input_drained = match input_drained {
            Ok(drained) => drained,
            Err(error) => {
                let outcome_detail = cold_delivery_outcome_detail(&outcome);
                self.settle_internal_delivery_visibility(
                    &runtime,
                    target,
                    &claim.payload.message_id,
                    transcript_count_before,
                    &instruction,
                    effect_cutoff,
                    true,
                )
                .await?;
                self.agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                        false,
                        agent_delivery_unknown_reason(format!(
                            "cold Agent delivery receipt projection failed: {error}; {outcome_detail}"
                        )),
                        false,
                        None,
                    )
                    .await?;
                return Ok(true);
            }
        };
        if !input_drained {
            let outcome_detail = cold_delivery_outcome_detail(&outcome);
            self.settle_internal_delivery_visibility(
                &runtime,
                target,
                &claim.payload.message_id,
                transcript_count_before,
                &instruction,
                effect_cutoff,
                true,
            )
            .await?;
            self.agent_router
                .turn_settled(
                    &claim,
                    Some(root_turn_id.clone()),
                    match &outcome {
                        Ok(crate::chat_driver::TurnOutcome::Cancelled) => {
                            crate::agent_router::AgentDeliveryOutcome::Cancelled
                        }
                        Ok(crate::chat_driver::TurnOutcome::Failed(_)) => {
                            crate::agent_router::AgentDeliveryOutcome::Failed
                        }
                        Ok(crate::chat_driver::TurnOutcome::Completed) | Err(_) => {
                            crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown
                        }
                    },
                    false,
                    agent_delivery_unknown_reason(format!(
                        "cold Agent delivery turn settled before its input reached model context; {outcome_detail}"
                    )),
                    false,
                    None,
                )
                .await?;
            return Ok(true);
        }
        execution
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        self.settle_internal_delivery_visibility(
            &runtime,
            target,
            &claim.payload.message_id,
            transcript_count_before,
            &instruction,
            effect_cutoff,
            false,
        )
        .await?;
        match outcome {
            Ok(crate::chat_driver::TurnOutcome::Completed) => {
                let reply_message_id = self
                    .queue_agent_delivery_reply(&claim.payload, capture.final_answer())
                    .await;
                if claim.payload.expects_reply() && reply_message_id.is_none() {
                    self.agent_router
                        .turn_settled(
                            &claim,
                            Some(root_turn_id.clone()),
                            crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                            true,
                            agent_delivery_unknown_reason(
                                "Agent delivery completed without a durable correlated reply",
                            ),
                            false,
                            None,
                        )
                        .await?;
                } else {
                    self.agent_router
                        .turn_settled(
                            &claim,
                            Some(root_turn_id.clone()),
                            crate::agent_router::AgentDeliveryOutcome::Completed,
                            true,
                            None,
                            false,
                            reply_message_id,
                        )
                        .await?;
                }
            }
            Ok(crate::chat_driver::TurnOutcome::Failed(failure)) => {
                let detail = format!("{}: {}", failure.code, failure.message);
                self.agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        true,
                        Some(detail),
                        false,
                        None,
                    )
                    .await?;
            }
            Ok(crate::chat_driver::TurnOutcome::Cancelled) => {
                self.agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::Cancelled,
                        true,
                        Some("Agent delivery turn was cancelled".to_string()),
                        false,
                        None,
                    )
                    .await?;
            }
            Err(error) => {
                self.agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id),
                        crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                        true,
                        agent_delivery_unknown_reason(error.to_string()),
                        false,
                        None,
                    )
                    .await?;
            }
        }
        Ok(true)
    }

    // The cutoff and empty-row policy distinguish effect-started recovery from live settlement.
    #[allow(clippy::too_many_arguments)]
    async fn settle_internal_delivery_visibility(
        &self,
        runtime: &ScopedChatRuntime,
        target: &crate::agent_router::AgentAddress,
        delivery_id: &str,
        start_index: Option<usize>,
        instruction: &str,
        effect_cutoff: chrono::DateTime<chrono::Utc>,
        allow_empty: bool,
    ) -> Result<(), AgentMessageSendError> {
        let Some(start_index) = start_index else {
            return Ok(());
        };
        let workspace_id = target.workspace_id.as_str();
        let conversation_id = &target.conversation_id;
        if runtime
            .conversation_visibility()
            .map_err(AgentMessageSendError::Conversation)?
            .internal_turn_is_settled(workspace_id, conversation_id, delivery_id)
            .await
            .map_err(AgentMessageSendError::Conversation)?
        {
            return Ok(());
        }
        let intent = runtime
            .conversation_visibility()
            .map_err(AgentMessageSendError::Conversation)?
            .pending_internal_turns(workspace_id, conversation_id)
            .await
            .map_err(AgentMessageSendError::Conversation)?
            .remove(delivery_id)
            .ok_or_else(|| {
                AgentMessageSendError::Conversation(
                    "internal turn lost its durable visibility intent".to_string(),
                )
            })?;
        if intent.start_index != start_index {
            return Err(AgentMessageSendError::Conversation(
                "internal turn visibility intent changed its transcript boundary".to_string(),
            ));
        }
        let store = runtime.conversation_store().ok_or_else(|| {
            AgentMessageSendError::Conversation(
                "target conversation store is unavailable".to_string(),
            )
        })?;
        let messages = store
            .get_messages(conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
        let ids = crate::conversation_archive::committed_internal_turn_ids(
            &messages,
            &intent,
            instruction,
            effect_cutoff,
        )
        .map_err(AgentMessageSendError::Conversation)?;
        let ids = match ids {
            Some(ids) => ids,
            None if allow_empty => std::collections::BTreeSet::new(),
            None => {
                return Err(AgentMessageSendError::Conversation(
                    "internal turn transcript is not yet settled for visibility".to_string(),
                ));
            }
        };
        runtime
            .conversation_visibility()
            .map_err(AgentMessageSendError::Conversation)?
            .settle_internal_turn(workspace_id, conversation_id, delivery_id, ids)
            .await
            .map_err(AgentMessageSendError::Conversation)
    }

    async fn agent_delivery_involves_side_conversation(
        &self,
        message: &crate::agent_router::AgentMessage,
    ) -> Result<bool, AgentMessageSendError> {
        let service =
            crate::side_conversation::SideConversationService::new(Arc::clone(&self.agent_router));
        if service
            .is_side_conversation(
                message.to.workspace_id.as_str(),
                &message.to.conversation_id,
            )
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?
        {
            return Ok(true);
        }
        let Some(source) = message.from.as_ref() else {
            return Ok(false);
        };
        service
            .is_side_conversation(source.workspace_id.as_str(), &source.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))
    }

    async fn queue_agent_delivery_reply(
        self: &Arc<Self>,
        message: &crate::agent_router::AgentMessage,
        answer: Option<String>,
    ) -> Option<String> {
        if !message.expects_reply() {
            return None;
        }
        let (Some(source), Some(answer)) = (message.from.clone(), answer) else {
            return None;
        };
        let correlation_id = message
            .correlation_id
            .clone()
            .unwrap_or_else(|| message.message_id.clone());
        let reply = crate::agent_router::AgentMessage::agent_reply(
            message.to.clone(),
            source.clone(),
            answer,
            correlation_id,
            message.message_id.clone(),
        );
        let reply_message_id = reply.message_id.clone();
        match self.agent_router.enqueue(reply).await {
            Ok(_) => {
                if let Err(error) = self.kick_agent_delivery(source) {
                    tracing::warn!(%error, "Agent reply was queued but could not be scheduled");
                }
                Some(reply_message_id)
            }
            Err(error) => {
                tracing::error!(%error, "Agent reply could not be queued");
                None
            }
        }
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

    /// Resume every durable inbox that was accepted or left in-flight before
    /// the previous process exited. Call once after the application pool is
    /// installed and before user-facing surfaces start accepting input.
    pub async fn recover_agent_deliveries(
        self: &Arc<Self>,
    ) -> Result<usize, AgentMessageSendError> {
        let endpoints = self.discover_agent_endpoints().await?;
        self.recover_agent_endpoint_deliveries(endpoints).await
    }

    async fn recover_agent_endpoint_deliveries(
        self: &Arc<Self>,
        endpoints: Vec<crate::agent_router::AgentEndpoint>,
    ) -> Result<usize, AgentMessageSendError> {
        let mut resumed = 0usize;
        for endpoint in endpoints {
            match self.agent_router.pending(&endpoint.address).await {
                Ok(pending) if !pending.is_empty() => {
                    if let Err(error) = self.kick_agent_delivery(endpoint.address.clone()) {
                        tracing::warn!(workspace = %endpoint.address.workspace_id, conversation = %endpoint.address.conversation_id, %error, "Agent delivery recovery could not schedule one endpoint");
                        continue;
                    }
                    resumed = resumed.saturating_add(1);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(workspace = %endpoint.address.workspace_id, conversation = %endpoint.address.conversation_id, %error, "Agent delivery recovery skipped one corrupt inbox");
                }
            }
        }
        Ok(resumed)
    }

    pub(crate) async fn replace_mcp_config_owned(
        self: &Arc<Self>,
        targets: &ExtensionRuntimeTargets,
        candidate: echo_agent::mcp::McpConfigFile,
    ) -> Result<u64, crate::mcp_config_runtime::McpConfigRuntimeError> {
        self.plugins
            .mcp_config
            .replace_and_reconcile(targets.mcp_reconcile_targets().await, candidate)
            .await
    }

    pub(crate) async fn upsert_mcp_server_owned(
        self: &Arc<Self>,
        targets: &ExtensionRuntimeTargets,
        name: String,
        entry: echo_agent::mcp::McpServerEntry,
    ) -> Result<u64, crate::mcp_config_runtime::McpConfigRuntimeError> {
        self.plugins
            .mcp_config
            .upsert_and_reconcile(targets.mcp_reconcile_targets().await, name, entry)
            .await
    }

    pub(crate) async fn set_mcp_server_enabled_owned(
        self: &Arc<Self>,
        targets: &ExtensionRuntimeTargets,
        name: &str,
        enabled: bool,
    ) -> Result<u64, crate::mcp_config_runtime::McpConfigRuntimeError> {
        self.plugins
            .mcp_config
            .set_enabled_and_reconcile(targets.mcp_reconcile_targets().await, name, enabled)
            .await
    }

    pub(crate) async fn remove_mcp_server_owned(
        self: &Arc<Self>,
        targets: &ExtensionRuntimeTargets,
        name: &str,
    ) -> Result<u64, crate::mcp_config_runtime::McpConfigRuntimeError> {
        self.plugins
            .mcp_config
            .remove_and_reconcile(targets.mcp_reconcile_targets().await, name)
            .await
    }

    /// Capture all execution authorities for the currently focused workspace.
    pub async fn current_chat_runtime(&self) -> anyhow::Result<ScopedChatRuntime> {
        let _lifecycle = self.workspace.transition.read().await;
        self.current_chat_runtime_inner().await
    }

    /// Pin the exact currently published runtime for one control operation.
    ///
    /// Unlike chat admission, a control command is not queued across a
    /// workspace transition. Returning a typed transition error keeps a command
    /// issued against workspace A from silently landing in workspace B.
    pub async fn current_control_runtime(&self) -> Result<ScopedChatRuntime, ScopedControlError> {
        if self
            .workspace
            .transitioning
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ScopedControlError::WorkspaceTransition);
        }
        let _lifecycle = self.workspace.transition.read().await;
        if self
            .workspace
            .transitioning
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ScopedControlError::WorkspaceTransition);
        }
        self.current_chat_runtime_inner()
            .await
            .map_err(|error| ScopedControlError::Runtime(error.to_string()))
    }

    /// Capture the exact runtime and extension authorities for the focused host.
    pub async fn current_extension_control(
        &self,
    ) -> Result<ScopedExtensionControl, ScopedControlError> {
        let _lifecycle = self
            .workspace
            .transition
            .try_read()
            .map_err(|_| ScopedControlError::WorkspaceTransition)?;
        let current = self.workspace.current.read().await.clone();
        match current {
            Some(host) => {
                let seed_pool = self.connection.pool.as_ref().ok_or_else(|| {
                    ScopedControlError::Runtime(
                        "workspace extension control requires an AgentPool".to_string(),
                    )
                })?;
                let control_lease = self
                    .workspace
                    .runtimes
                    .acquire_control_for_host(&host)
                    .await
                    .map_err(|error| ScopedControlError::Runtime(error.to_string()))?;
                let execution = host
                    .get_or_open_execution(seed_pool)
                    .await
                    .map_err(|error| ScopedControlError::Runtime(error.to_string()))?;
                let workspace = host.workspace().await;
                let project_root = workspace
                    .project_root
                    .clone()
                    .unwrap_or_else(|| workspace.root.clone());
                let resources = host.resources();
                let runtime = ScopedChatRuntime {
                    _lifetime: ScopedRuntimeLifetime::Workspace {
                        _lease: control_lease,
                    },
                    execution_scope: host.execution_scope(),
                    workspace_io_identity: host.workspace_io_identity(),
                    workspace_generation: host.workspace().await.opaque_product_data_generation(),
                    primary_agent: execution.primary_agent(),
                    tool_executions: host.resources().tool_executions(),
                    chat_events: host.resources().chat_events(),
                    business_database: host.resources().business_database(),
                    trace_store: host.resources().trace_store(),
                    product_data_root: host.resources().state_dir().to_path_buf(),
                    artifact_config: host.resources().artifact_config(),
                    pool: Some(execution.pool()),
                    task_runtime: Some(execution.task_runtime()),
                    review_integration: Some(execution.review_integration()),
                    verified_application_files: Ok(host
                        .resources()
                        .verified_application_file_resolver()),
                    conversation_store: Some(resources.conversation_store()),
                    runtime_state_store: Some(resources.runtime_state_store()),
                    deletions: resources.deletion_service(),
                    handoffs: Arc::clone(&self.storage.conversation_archive),
                };
                let plugin_runtime = execution.plugin_runtime().ok_or_else(|| {
                    ScopedControlError::Runtime(
                        "workspace plugin runtime is not initialized".to_string(),
                    )
                })?;
                Ok(ScopedExtensionControl {
                    runtime,
                    plugin_runtime,
                    project_root,
                })
            }
            None => {
                let runtime = self
                    .current_chat_runtime_inner()
                    .await
                    .map_err(|error| ScopedControlError::Runtime(error.to_string()))?;
                let plugin_runtime = self.plugin_runtime.clone().ok_or_else(|| {
                    ScopedControlError::Runtime(
                        "plugin runtime service is not initialized".to_string(),
                    )
                })?;
                Ok(ScopedExtensionControl {
                    project_root: runtime.execution_scope().root().to_path_buf(),
                    runtime,
                    plugin_runtime,
                })
            }
        }
    }

    /// Resolve Extension control from a surface-captured runtime generation.
    ///
    /// Channel and background surfaces must not re-read mutable workspace
    /// focus after their turn has already pinned an exact runtime. Pool
    /// identity distinguishes deletion/recreation ABA even when the workspace
    /// id is reused.
    pub async fn extension_control_for_runtime(
        &self,
        runtime: &ScopedChatRuntime,
    ) -> Result<ScopedExtensionControl, ScopedControlError> {
        let _lifecycle = self
            .workspace
            .transition
            .try_read()
            .map_err(|_| ScopedControlError::WorkspaceTransition)?;
        let workspace_id = runtime.execution_scope().workspace_id();
        let runtime_pool = runtime.pool().ok_or_else(|| {
            ScopedControlError::Runtime(format!(
                "extension runtime '{workspace_id}' has no AgentPool"
            ))
        })?;

        let plugin_runtime = if workspace_id == "global" {
            let current_pool = self.connection.pool.as_ref().ok_or_else(|| {
                ScopedControlError::Runtime("global AgentPool is not initialized".to_string())
            })?;
            if !Arc::ptr_eq(current_pool, &runtime_pool) {
                return Err(ScopedControlError::Runtime(
                    "global extension runtime generation was replaced".to_string(),
                ));
            }
            self.plugin_runtime.clone().ok_or_else(|| {
                ScopedControlError::Runtime(
                    "global plugin runtime service is not initialized".to_string(),
                )
            })?
        } else {
            let controls = self
                .workspace
                .runtimes
                .loaded_execution_controls()
                .await
                .map_err(|error| ScopedControlError::Runtime(error.to_string()))?;
            let mut matched = None;
            for (candidate_id, _workspace_generation, execution, _lease) in controls {
                if candidate_id.as_str() != workspace_id {
                    continue;
                }
                let candidate_pool = execution.pool();
                if !Arc::ptr_eq(&candidate_pool, &runtime_pool) {
                    return Err(ScopedControlError::Runtime(format!(
                        "workspace '{workspace_id}' extension runtime generation was replaced"
                    )));
                }
                matched = execution.plugin_runtime();
                break;
            }
            matched.ok_or_else(|| {
                ScopedControlError::Runtime(format!(
                    "workspace '{workspace_id}' plugin runtime is not registered"
                ))
            })?
        };
        let project_root = plugin_runtime.project_root().await;
        Ok(ScopedExtensionControl {
            runtime: runtime.clone(),
            plugin_runtime,
            project_root,
        })
    }

    /// Pin the global seed plus every loaded workspace extension generation.
    /// The global pool is first so future workspace forks inherit a committed
    /// policy even when no workspace host is currently loaded.
    pub async fn extension_runtime_targets(
        &self,
    ) -> Result<ExtensionRuntimeTargets, ScopedControlError> {
        let transition = Arc::clone(&self.workspace.transition)
            .try_read_owned()
            .map_err(|_| ScopedControlError::WorkspaceTransition)?;
        let global_runtime = self.plugin_runtime.clone().ok_or_else(|| {
            ScopedControlError::Runtime("plugin runtime service is not initialized".to_string())
        })?;
        let global_pool = self.connection.pool.clone().ok_or_else(|| {
            ScopedControlError::Runtime("global AgentPool is not initialized".to_string())
        })?;
        let mut targets = vec![ExtensionRuntimeTarget {
            scope: "global".to_string(),
            workspace_generation: "global".to_string(),
            prepared_generation_identity: global_runtime.prepared_generation_identity().await,
            _lifetime: ScopedRuntimeLifetime::Global,
            primary_agent: self.connection.primary_agent(),
            pool: global_pool,
            plugin_runtime: global_runtime,
        }];
        let controls = self
            .workspace
            .runtimes
            .loaded_execution_controls()
            .await
            .map_err(|error| ScopedControlError::Runtime(error.to_string()))?;
        for (workspace_id, workspace_generation, execution, lease) in controls {
            if workspace_generation.is_empty() {
                return Err(ScopedControlError::Runtime(format!(
                    "workspace '{workspace_id}' extension generation is invalid"
                )));
            }
            let plugin_runtime = execution.plugin_runtime().ok_or_else(|| {
                ScopedControlError::Runtime(format!(
                    "workspace '{workspace_id}' plugin runtime is not initialized"
                ))
            })?;
            targets.push(ExtensionRuntimeTarget {
                scope: workspace_id.to_string(),
                workspace_generation,
                prepared_generation_identity: plugin_runtime.prepared_generation_identity().await,
                _lifetime: ScopedRuntimeLifetime::Workspace { _lease: lease },
                primary_agent: execution.primary_agent(),
                pool: execution.pool(),
                plugin_runtime,
            });
        }
        Ok(ExtensionRuntimeTargets {
            _transition: transition,
            targets,
        })
    }

    /// Run one structured extraction against the pooled Agent resolved by the
    /// explicit workspace and conversation address supplied by the surface.
    pub async fn extract_structured_for_scope(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        surface: crate::foreground_turn::ForegroundTurnSurface,
        request: crate::structured_extraction::StructuredExtractionRequest,
    ) -> Result<
        crate::structured_extraction::StructuredExtractionOutcome,
        crate::structured_extraction::StructuredExtractionError,
    > {
        use crate::structured_extraction::StructuredExtractionError;

        let runtime = self
            .chat_runtime_for_scope(workspace_id)
            .await
            .map_err(|error| StructuredExtractionError::Runtime(error.to_string()))?;
        let turn_id = format!("extract:{}", uuid::Uuid::new_v4());
        let foreground = runtime
            .begin_turn(
                &self.session.foreground_turns,
                surface,
                conversation_id,
                turn_id,
            )
            .await
            .map_err(|error| StructuredExtractionError::Admission(error.to_string()))?;
        let execution = match runtime.agent_for(conversation_id).await {
            Ok(execution) => execution,
            Err(error) => {
                let error = StructuredExtractionError::AgentPool(error.to_string());
                let settlement = foreground
                    .settle_after_observers(crate::chat_driver::TurnOutcome::Failed(
                        echo_agent::error::AgentFailure::message(error.code(), error.to_string()),
                    ))
                    .await;
                if let Err(settlement_error) = settlement {
                    return Err(StructuredExtractionError::Admission(format!(
                        "{error}; foreground settlement failed: {settlement_error}"
                    )));
                }
                return Err(error);
            }
        };
        let result = self
            .history
            .structured_extraction
            .extract(&execution.agent(), request)
            .await;
        drop(execution);
        let outcome = match &result {
            Ok(_) => crate::chat_driver::TurnOutcome::Completed,
            Err(error) => crate::chat_driver::TurnOutcome::Failed(
                echo_agent::error::AgentFailure::message(error.code(), error.to_string()),
            ),
        };
        match foreground.settle_after_observers(outcome).await {
            Ok(_) => result,
            Err(settlement_error) => Err(StructuredExtractionError::Admission(format!(
                "structured extraction foreground settlement failed: {settlement_error}"
            ))),
        }
    }

    /// Parse and execute the shared `/extract` contract for terminal and
    /// channel surfaces while preserving the same typed app-core outcomes.
    pub async fn execute_structured_extraction_command_for_scope(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        surface: crate::foreground_turn::ForegroundTurnSurface,
        command: &str,
    ) -> Result<String, crate::structured_extraction::StructuredExtractionError> {
        use crate::structured_extraction::{
            PreparedStructuredExtractionCommand, StructuredExtractionError,
        };

        let prepared = self.history.structured_extraction.parse_command(command)?;
        let value = match prepared {
            PreparedStructuredExtractionCommand::Examples => {
                serde_json::to_value(self.history.structured_extraction.examples())
            }
            PreparedStructuredExtractionCommand::Validate(schema) => {
                serde_json::to_value(self.history.structured_extraction.validate_schema(&schema))
            }
            PreparedStructuredExtractionCommand::Extract(request) => serde_json::to_value(
                self.extract_structured_for_scope(workspace_id, conversation_id, surface, request)
                    .await?,
            ),
        }
        .map_err(|error| StructuredExtractionError::Serialization(error.to_string()))?;
        serde_json::to_string_pretty(&value)
            .map_err(|error| StructuredExtractionError::Serialization(error.to_string()))
    }

    async fn current_chat_runtime_inner(&self) -> anyhow::Result<ScopedChatRuntime> {
        let current = self.workspace.current.read().await.clone();
        match current {
            Some(host) => {
                let control_lease = self
                    .workspace
                    .runtimes
                    .acquire_control_for_host(&host)
                    .await?;
                let seed_pool = self.connection.pool.as_ref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "Workspace execution requires the application AgentPool to be initialized"
                    )
                })?;
                let execution = host.get_or_open_execution(seed_pool).await?;
                let task_runtime = execution.task_runtime();
                Ok(ScopedChatRuntime {
                    _lifetime: ScopedRuntimeLifetime::Workspace {
                        _lease: control_lease,
                    },
                    execution_scope: host.execution_scope(),
                    workspace_io_identity: host.workspace_io_identity(),
                    workspace_generation: host.workspace().await.opaque_product_data_generation(),
                    primary_agent: execution.primary_agent(),
                    tool_executions: host.resources().tool_executions(),
                    chat_events: host.resources().chat_events(),
                    business_database: host.resources().business_database(),
                    trace_store: host.resources().trace_store(),
                    product_data_root: host.resources().state_dir().to_path_buf(),
                    artifact_config: host.resources().artifact_config(),
                    pool: Some(execution.pool()),
                    task_runtime: Some(task_runtime),
                    review_integration: Some(execution.review_integration()),
                    verified_application_files: Ok(host
                        .resources()
                        .verified_application_file_resolver()),
                    conversation_store: Some(host.resources().conversation_store()),
                    runtime_state_store: Some(host.resources().runtime_state_store()),
                    deletions: host.resources().deletion_service(),
                    handoffs: Arc::clone(&self.storage.conversation_archive),
                })
            }
            None => {
                let binding = self.storage.conversation.read().await;
                Ok(ScopedChatRuntime {
                    _lifetime: ScopedRuntimeLifetime::Global,
                    execution_scope: crate::workspace::WorkspaceExecutionScope::global(
                        self.workspace.global_execution_root.clone(),
                    ),
                    workspace_io_identity: crate::workspace::WorkspaceIoIdentity::global(
                        self.workspace.global_execution_root.clone(),
                    ),
                    workspace_generation: "global".to_string(),
                    primary_agent: self.connection.primary_agent(),
                    tool_executions: self.storage.tool_executions.clone(),
                    chat_events: self.storage.chat_events.clone(),
                    business_database: self.storage.business_database.clone(),
                    trace_store: self.storage.trace_store.clone(),
                    product_data_root: self.storage.product_data_root.clone(),
                    artifact_config: self.storage.artifact_config.clone(),
                    pool: self.connection.pool.clone(),
                    task_runtime: self.tasks.runtime.clone(),
                    review_integration: self.review_integration.clone(),
                    verified_application_files: self.storage.verified_application_files.clone(),
                    conversation_store: binding.store.clone(),
                    runtime_state_store: binding.runtime_state.clone(),
                    deletions: binding.deletions.clone(),
                    handoffs: Arc::clone(&self.storage.conversation_archive),
                })
            }
        }
    }

    /// Atomically capture the focused runtime and admit one foreground turn.
    pub async fn begin_scoped_chat_turn_owned(
        &self,
        surface: crate::foreground_turn::ForegroundTurnSurface,
        conversation_id: &str,
        turn_id: impl Into<String>,
    ) -> Result<
        (
            ScopedChatRuntime,
            crate::foreground_turn::ForegroundTurnLease,
        ),
        ScopedChatTurnError,
    > {
        let _lifecycle = self.workspace.transition.read().await;
        let runtime = self
            .current_chat_runtime_inner()
            .await
            .map_err(|error| ScopedChatTurnError::Runtime(error.to_string()))?;
        let lease = runtime
            .begin_turn(
                &self.session.foreground_turns,
                surface,
                conversation_id,
                turn_id,
            )
            .await?;
        Ok((runtime, lease))
    }

    /// 切换到指定工作区。
    ///
    /// 这会重新初始化 persistence 和 session manager 以使用工作区路径。
    #[cfg(test)]
    pub(crate) async fn switch_workspace(
        self: &Arc<Self>,
        workspace: Workspace,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::Switch(Box::new(workspace)))
            .await?
        {
            WorkspaceSettlementOutcome::Transition(receipt) => Ok(receipt),
            _ => anyhow::bail!("workspace switch settlement returned an unexpected outcome"),
        }
    }

    pub async fn switch_workspace_registered(
        self: &Arc<Self>,
        workspace_id: crate::workspace::WorkspaceId,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        self.switch_workspace_registered_with_connection(workspace_id, None, None)
            .await
    }

    pub async fn switch_workspace_registered_with_connection(
        self: &Arc<Self>,
        workspace_id: crate::workspace::WorkspaceId,
        connection_id: Option<String>,
        expected_generation: Option<String>,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::SwitchRegistered {
                workspace_id,
                connection_id,
                expected_generation,
            })
            .await?
        {
            WorkspaceSettlementOutcome::Transition(receipt) => Ok(receipt),
            _ => anyhow::bail!("workspace switch settlement returned an unexpected outcome"),
        }
    }

    /// Reconnect a registered target through its original owned transition,
    /// without changing GUI focus. Reply-fork retries use this after a partial
    /// publication; source connections are never transferred to the target.
    pub async fn reconnect_workspace_project_owned(
        self: &Arc<Self>,
        workspace_id: crate::workspace::WorkspaceId,
        connection_id: String,
        expected_generation: Option<String>,
    ) -> anyhow::Result<()> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::ReconnectProject {
                workspace_id,
                connection_id,
                expected_generation,
            })
            .await?
        {
            WorkspaceSettlementOutcome::ProjectReconnected => Ok(()),
            _ => anyhow::bail!("workspace reconnect settlement returned an unexpected outcome"),
        }
    }

    async fn reconnect_workspace_project_inner(
        &self,
        workspace_id: &crate::workspace::WorkspaceId,
        connection_id: &str,
        expected_generation: Option<&str>,
        expected_connection: Option<Arc<crate::terminal::ProjectSshConnection>>,
    ) -> anyhow::Result<()> {
        self.reconnect_workspace_project_with_verifier(
            workspace_id,
            connection_id,
            expected_generation,
            expected_connection,
            |connection, target, path| async move {
                connection.verify_target_directory(target, path).await
            },
        )
        .await
    }

    async fn reconnect_workspace_project_with_verifier<F, Fut>(
        &self,
        workspace_id: &crate::workspace::WorkspaceId,
        connection_id: &str,
        expected_generation: Option<&str>,
        previous: Option<Arc<crate::terminal::ProjectSshConnection>>,
        verifier: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(
                Arc<crate::terminal::ProjectSshConnection>,
                crate::terminal::TerminalTarget,
                String,
            ) -> Fut
            + Send,
        Fut: std::future::Future<Output = Result<String, String>> + Send,
    {
        if connection_id == workspace_id.as_str() {
            anyhow::bail!("Reconnection must hand off a newly prepared draft connection");
        }
        let _lifecycle = self.workspace.transition.write().await;
        let workspace = self.workspace.registry.inspect(workspace_id)?;
        if let Some(expected) = expected_generation {
            validate_workspace_product_data_generation(Some(&workspace), expected)?;
        }
        let crate::workspace::ProjectLocation::Ssh {
            host,
            user,
            port,
            path,
        } = workspace.project_location()
        else {
            anyhow::bail!("This project uses a local folder");
        };
        let current = self.terminal.project_ssh(workspace_id.as_str()).ok();
        let unchanged = match (&previous, &current) {
            (None, None) => true,
            (Some(expected), Some(actual)) => Arc::ptr_eq(expected, actual),
            _ => false,
        };
        if !unchanged {
            anyhow::bail!(
                "SSH connection generation changed while reconnect was queued; candidate was not published"
            );
        }
        let connection = self
            .terminal
            .project_ssh(connection_id)
            .map_err(anyhow::Error::msg)?;
        let actual_path = verifier(
            connection.clone(),
            crate::terminal::TerminalTarget::Ssh { host, user, port },
            path,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let crate::terminal::TerminalTarget::Ssh { host, user, port } =
            connection.effective_target().map_err(anyhow::Error::msg)?
        else {
            anyhow::bail!("SSH effective target is unavailable");
        };
        let actual = crate::workspace::ProjectLocation::Ssh {
            host: host.clone(),
            user: user.clone(),
            port: *port,
            path: actual_path,
        };
        if workspace.metadata.project_execution_location.as_ref() != Some(&actual) {
            anyhow::bail!("远程主机或目录身份已变化；本次重连未修改项目位置");
        }
        // 通信恢复不退休Host/store；旧请求和unknown保留原代际。
        match previous {
            Some(previous) => {
                self.terminal
                    .reconnect_project_ssh_checked(
                        workspace_id.as_str(),
                        connection_id,
                        &previous,
                        &connection,
                    )
                    .await
            }
            None => {
                self.terminal
                    .reassign_project_ssh_checked(connection_id, workspace_id.as_str(), &connection)
                    .await
            }
        }
        .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    pub async fn exit_workspace(self: &Arc<Self>) -> anyhow::Result<WorkspaceTransitionReceipt> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::Exit)
            .await?
        {
            WorkspaceSettlementOutcome::Transition(receipt) => Ok(receipt),
            _ => anyhow::bail!("workspace exit settlement returned an unexpected outcome"),
        }
    }

    #[cfg(test)]
    fn park_next_workspace_transition(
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
            .workspace
            .transition_test_barrier
            .lock()
            .map_err(|_| "workspace transition test barrier lock is poisoned".to_string())?;
        if barrier.is_some() {
            return Err("workspace transition test barrier is already installed".to_string());
        }
        *barrier = Some(WorkspaceTransitionTestBarrier {
            entered: entered_tx,
            release: release_rx,
        });
        Ok((entered_rx, release_tx))
    }

    #[cfg(test)]
    pub(crate) fn park_next_workspace_control_acquire_for_test(
        &self,
    ) -> Result<
        (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ),
        String,
    > {
        self.workspace.runtimes.park_next_control_acquire()
    }

    #[cfg(test)]
    pub(crate) async fn evict_workspace_runtime_if_idle_for_test(
        &self,
        workspace_id: &crate::workspace::WorkspaceId,
    ) -> anyhow::Result<bool> {
        self.workspace
            .runtimes
            .shutdown_and_evict_if_idle(workspace_id)
            .await
    }

    async fn run_owned_workspace_transition(
        self: &Arc<Self>,
        request: WorkspaceTransitionRequest,
    ) -> anyhow::Result<WorkspaceSettlementOutcome> {
        // 请求第一次进入原owned队列前固定预期代际；不能等前次发布后重新取current。
        let expected_project_connection = match &request {
            WorkspaceTransitionRequest::SwitchRegistered {
                workspace_id,
                connection_id: Some(_),
                ..
            }
            | WorkspaceTransitionRequest::ReconnectProject { workspace_id, .. } => {
                self.terminal.project_ssh(workspace_id.as_str()).ok()
            }
            _ => None,
        };
        let mut settlement = self.workspace.settlement.lock().await;
        if let Some(previous) = settlement.as_mut() {
            if let Err(error) = await_workspace_settlement(previous).await {
                tracing::warn!(
                    %error,
                    "previous detached workspace transition settled with an error"
                );
            }
            settlement.take();
        }

        let marker = self.begin_workspace_transition_marker()?;
        let state = Arc::clone(self);
        *settlement = Some(tokio::spawn(async move {
            let _marker = marker;
            match request {
                WorkspaceTransitionRequest::Create {
                    name,
                    kind,
                    root,
                    source,
                } => state
                    .create_workspace_inner(name, kind, root, source)
                    .await
                    .map(|(workspace, created)| {
                        WorkspaceSettlementOutcome::Created(workspace, created)
                    }),
                #[cfg(test)]
                WorkspaceTransitionRequest::Switch(workspace) => {
                    let receipt = state.switch_workspace_inner(*workspace).await?;
                    Ok(WorkspaceSettlementOutcome::Transition(
                        state
                            .reconcile_extension_skills_after_workspace_load(receipt)
                            .await,
                    ))
                }
                WorkspaceTransitionRequest::SwitchRegistered {
                    workspace_id,
                    connection_id,
                    expected_generation,
                } => {
                    if let Some(connection_id) = connection_id {
                        state
                            .reconnect_workspace_project_inner(
                                &workspace_id,
                                &connection_id,
                                expected_generation.as_deref(),
                                expected_project_connection,
                            )
                            .await?;
                    }
                    let mut receipt = state
                        .switch_registered_workspace_inner(
                            workspace_id.clone(),
                            expected_generation,
                        )
                        .await?;
                    let recovery_errors = state
                        .reconcile_ssh_workspace_after_activation(&workspace_id)
                        .await;
                    if !recovery_errors.is_empty() {
                        receipt.status = WorkspaceTransitionStatus::Degraded;
                        receipt
                            .degraded_subsystems
                            .push(WorkspaceSubsystemTransition {
                                subsystem: "workspace_recovery".into(),
                                target_root: receipt.target_root.clone(),
                                stale_roots: Vec::new(),
                                error: recovery_errors.join("; "),
                            });
                    }
                    if let Some(error) = state
                        .terminal
                        .project_ssh_uncertainty(workspace_id.as_str())
                    {
                        receipt.status = WorkspaceTransitionStatus::Degraded;
                        receipt
                            .degraded_subsystems
                            .push(WorkspaceSubsystemTransition {
                                subsystem: "ssh_previous_operation".into(),
                                target_root: receipt.target_root.clone(),
                                stale_roots: Vec::new(),
                                error,
                            });
                    }
                    Ok(WorkspaceSettlementOutcome::Transition(
                        state
                            .reconcile_extension_skills_after_workspace_load(receipt)
                            .await,
                    ))
                }
                WorkspaceTransitionRequest::ReconnectProject {
                    workspace_id,
                    connection_id,
                    expected_generation,
                } => {
                    state
                        .reconnect_workspace_project_inner(
                            &workspace_id,
                            &connection_id,
                            expected_generation.as_deref(),
                            expected_project_connection,
                        )
                        .await?;
                    for error in state
                        .reconcile_ssh_workspace_after_activation(&workspace_id)
                        .await
                    {
                        tracing::warn!(%workspace_id, %error, "SSH workspace recovery remains pending after reconnect");
                    }
                    Ok(WorkspaceSettlementOutcome::ProjectReconnected)
                }
                WorkspaceTransitionRequest::Exit => state
                    .exit_workspace_inner()
                    .await
                    .map(WorkspaceSettlementOutcome::Transition),
                WorkspaceTransitionRequest::Delete(workspace_id) => state
                    .delete_workspace_inner(&workspace_id)
                    .await
                    .map(|()| WorkspaceSettlementOutcome::Deleted),
                WorkspaceTransitionRequest::LinkProject {
                    workspace_id,
                    project_root,
                } => {
                    let workspace = state
                        .link_workspace_project_inner(workspace_id, project_root)
                        .await?;
                    match state
                        .extension_control
                        .reconcile_enabled_skills_on_load(&state)
                        .await
                    {
                        Ok(receipt)
                            if receipt.status
                                == crate::extension_control::SkillSettlementStatus::Settled => {}
                        Ok(receipt) => tracing::warn!(
                            status = ?receipt.status,
                            "Project relink committed but user Skill reconciliation is degraded"
                        ),
                        Err(error) => tracing::warn!(
                            %error,
                            "Project relink committed but user Skill reconciliation remains pending"
                        ),
                    }
                    Ok(WorkspaceSettlementOutcome::Linked(workspace))
                }
            }
        }));
        let result = match settlement.as_mut() {
            Some(handle) => await_workspace_settlement(handle).await,
            None => Err(anyhow::anyhow!(
                "workspace settlement owner lost the accepted transition"
            )),
        };
        settlement.take();
        result
    }

    async fn reconcile_extension_skills_after_workspace_load(
        self: &Arc<Self>,
        mut receipt: WorkspaceTransitionReceipt,
    ) -> WorkspaceTransitionReceipt {
        let repair = self
            .extension_control
            .reconcile_enabled_skills_on_load(self)
            .await;
        let error = match repair {
            Ok(skill_receipt)
                if skill_receipt.status
                    == crate::extension_control::SkillSettlementStatus::Settled =>
            {
                None
            }
            Ok(skill_receipt)
                if skill_receipt.target_receipts.iter().all(|target| {
                    target.error.as_deref().is_some_and(|error| {
                        error.contains("plugin runtime service is not initialized")
                    })
                }) =>
            {
                None
            }
            Ok(skill_receipt) => Some(format!(
                "skill runtime reconciliation remains {:?}: {}",
                skill_receipt.status,
                skill_receipt
                    .target_receipts
                    .iter()
                    .filter_map(|target| target
                        .error
                        .as_ref()
                        .map(|error| format!("{}={error}", target.target)))
                    .collect::<Vec<_>>()
                    .join("; "),
            )),
            Err(error)
                if error
                    .to_string()
                    .contains("plugin runtime service is not initialized") =>
            {
                // Lightweight state fixtures and the earliest bootstrap phase may not have
                // attached the specialist runtime yet. Startup performs the same repair after
                // binding that owner; do not misclassify this ordering gap as a workspace fault.
                None
            }
            Err(error) => Some(error.to_string()),
        };
        if let Some(error) = error {
            receipt.status = WorkspaceTransitionStatus::Degraded;
            receipt
                .degraded_subsystems
                .push(WorkspaceSubsystemTransition {
                    subsystem: "extension_skill_repair".to_string(),
                    target_root: receipt.target_root.clone(),
                    stale_roots: Vec::new(),
                    error,
                });
        }
        *self.workspace.last_transition.write().await = Some(receipt.clone());
        receipt
    }

    fn begin_workspace_transition_marker(&self) -> anyhow::Result<WorkspaceTransitionMarker> {
        if self
            .workspace
            .transitioning
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            anyhow::bail!("workspace transition owner is already active");
        }
        Ok(WorkspaceTransitionMarker {
            transitioning: Arc::clone(&self.workspace.transitioning),
        })
    }

    /// Await the detached workspace settlement without tearing down its runtime.
    ///
    /// Application shutdown uses this boundary before joining ProductData flows
    /// so an accepted transition settles while its workspace specialists remain
    /// available.
    pub(crate) async fn join_workspace_transition(&self) -> anyhow::Result<()> {
        let mut settlement = self.workspace.settlement.lock().await;
        let result = match settlement.as_mut() {
            Some(handle) => await_workspace_settlement(handle).await.map(|_| ()),
            None => Ok(()),
        };
        settlement.take();
        result
    }

    /// Tear down workspace specialist runtimes after ProductData settlement.
    pub(crate) async fn shutdown_workspace_runtimes(&self) -> anyhow::Result<()> {
        for activity in self.workspace.runtimes.activity_snapshot().await? {
            tracing::debug!(
                workspace = %activity.workspace_id,
                execution_loaded = activity.execution_loaded,
                active_pool_executions = activity.active_pool_executions,
                active_run_drivers = activity.active_run_drivers,
                active_run_driver_receipts = activity.active_run_driver_receipts,
                active_task_runtime_operations = activity.active_task_runtime_operations,
                active_controls = activity.active_controls,
                idle = activity.is_idle(),
                "workspace runtime activity before shutdown"
            );
        }
        self.workspace.runtimes.shutdown().await
    }

    /// Await a detached workspace settlement and then tear down its runtime.
    /// Callers coordinating ProductData must use the two explicit phase methods
    /// so accepted extension settlement runs before specialist teardown.
    pub async fn shutdown_workspace_transition(&self) -> anyhow::Result<()> {
        let transition_result = self.join_workspace_transition().await;
        let runtime_result = self.shutdown_workspace_runtimes().await;
        match (transition_result, runtime_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(transition), Err(runtime)) => Err(anyhow::anyhow!(
                "workspace transition: {transition}; workspace runtimes: {runtime}"
            )),
        }
    }

    #[cfg(test)]
    async fn switch_workspace_inner(
        &self,
        workspace: Workspace,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let _transition = self.workspace.transition.write().await;
        #[cfg(test)]
        {
            let barrier = self
                .workspace
                .transition_test_barrier
                .lock()
                .map_err(|_| anyhow::anyhow!("workspace transition test barrier is poisoned"))?
                .take();
            if let Some(barrier) = barrier {
                let _ = barrier.entered.send(());
                barrier.release.await.map_err(|_| {
                    anyhow::anyhow!("workspace transition test barrier release was dropped")
                })?;
            }
        }
        self.switch_workspace_inner_locked(workspace).await
    }

    async fn switch_registered_workspace_inner(
        &self,
        workspace_id: crate::workspace::WorkspaceId,
        expected_generation: Option<String>,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let _transition = self.workspace.transition.write().await;
        // 原transition写锁内先核注册代际，旧Fork不得触碰后继目标或当前投影。
        if let Some(expected) = expected_generation.as_deref() {
            let snapshot = self.workspace.registry.inspect(&workspace_id)?;
            validate_workspace_product_data_generation(Some(&snapshot), expected)?;
        }
        let workspace = self
            .workspace
            .registry
            .open(&workspace_id)
            .map_err(anyhow::Error::msg)?;
        if let Some(expected) = expected_generation.as_deref() {
            validate_workspace_product_data_generation(Some(&workspace), expected)?;
        }
        self.switch_workspace_inner_locked(workspace).await
    }

    async fn switch_workspace_inner_locked(
        &self,
        workspace: Workspace,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let previous_workspace_id = self
            .workspace
            .current
            .read()
            .await
            .as_ref()
            .map(|host| host.id().to_string());
        let host = self.workspace.runtimes.get_or_open(workspace).await?;
        let execution = match self.connection.pool.as_ref() {
            Some(seed_pool) => Some(host.get_or_open_execution(seed_pool).await?),
            None => None,
        };
        if let Some(execution) = execution.as_ref() {
            let conversation_id = uuid::Uuid::new_v4().to_string();
            execution
                .primary_agent()
                .write_async(|agent| {
                    Box::pin(async move {
                        agent.reset().await;
                        agent.set_conversation_id(conversation_id);
                    })
                })
                .await;
        }

        let workspace = host.workspace().await;
        let resources = host.resources();
        {
            let mut binding = self.storage.conversation.write().await;
            *binding = ConversationStorageBinding {
                store: Some(resources.conversation_store()),
                runtime_state: Some(resources.runtime_state_store()),
                deletions: resources.deletion_service(),
            };
        }
        resources.tool_executions().register_artifact_config(
            crate::infra::tool_output_artifact_config(Some(&workspace.root)),
        );
        *self.workspace.current.write().await = Some(host);

        let mut degraded_subsystems = Vec::new();
        if let (Some(watcher), Some(execution)) = (self.config_watcher.as_ref(), execution.as_ref())
        {
            match watcher
                .register_workspace(
                    crate::config_watcher::ConfigWatcherWorkspaceIdentity::new(
                        workspace.id.to_string(),
                        workspace.opaque_product_data_generation(),
                    ),
                    workspace.root.clone(),
                    execution.primary_agent(),
                    execution.plugin_runtime(),
                )
                .await
            {
                Ok(registration) if registration.errors.is_empty() => {}
                Ok(registration) => degraded_subsystems.push(WorkspaceSubsystemTransition {
                    subsystem: "config_watcher".to_string(),
                    target_root: registration.registered_root,
                    stale_roots: Vec::new(),
                    error: registration.errors.join("; "),
                }),
                Err(error) => degraded_subsystems.push(WorkspaceSubsystemTransition {
                    subsystem: "config_watcher".to_string(),
                    target_root: workspace.root.clone(),
                    stale_roots: Vec::new(),
                    error: error.to_string(),
                }),
            }
        }
        let receipt = WorkspaceTransitionReceipt::committed(
            previous_workspace_id,
            Some(workspace.id.to_string()),
            workspace.root.clone(),
            degraded_subsystems,
        );
        *self.workspace.last_transition.write().await = Some(receipt.clone());
        tracing::info!(
            workspace = %workspace.id,
            root = %workspace.root.display(),
            "Focused workspace runtime host"
        );
        Ok(receipt)
    }

    /// Exit workspace focus without mutating any loaded execution host.
    async fn exit_workspace_inner(&self) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let _transition = self.workspace.transition.write().await;
        self.exit_workspace_inner_locked().await
    }

    async fn exit_workspace_inner_locked(&self) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let global_execution_root = self
            .workspace
            .global_execution_root
            .canonicalize()
            .map_err(|error| {
                anyhow::anyhow!("Failed to resolve the global working directory: {error}")
            })?;
        let previous_workspace_id = self
            .workspace
            .current
            .read()
            .await
            .as_ref()
            .map(|host| host.id().to_string());
        let conversation_id = uuid::Uuid::new_v4().to_string();
        self.connection
            .primary_agent()
            .write_async(|agent| {
                Box::pin(async move {
                    agent.reset().await;
                    agent.set_conversation_id(conversation_id);
                })
            })
            .await;

        *self.storage.conversation.write().await = self.workspace.global_conversation.clone();
        *self.workspace.current.write().await = None;

        let receipt = WorkspaceTransitionReceipt::committed(
            previous_workspace_id,
            None,
            global_execution_root,
            Vec::new(),
        );
        *self.workspace.last_transition.write().await = Some(receipt.clone());
        tracing::info!("Exited workspace focus; loaded hosts remain available");
        Ok(receipt)
    }
}

async fn wait_for_live_delivery_or_shutdown<F>(
    shutdown: &CancellationToken,
    settlement: F,
) -> Option<F::Output>
where
    F: std::future::Future,
{
    tokio::pin!(settlement);
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => None,
        settlement = &mut settlement => Some(settlement),
    }
}

fn prepare_model_mutation(
    current: &crate::config::EkoConfig,
    active_model_id: &str,
    request: ModelMutationRequest,
) -> Result<PreparedModelMutation, ModelMutationError> {
    match request {
        ModelMutationRequest::UpsertModel(mutation) => {
            let mut config = current.clone();
            let active_before = resolve_active_model_runtime(current, active_model_id)?;
            let previous_default = current.model.default_model_id.clone();
            let model_id =
                crate::model_config::upsert_configured_model(&mut config, mutation.model)
                    .map_err(ModelMutationError::Validation)?;
            let became_first_default = previous_default.is_none()
                && config.model.default_model_id.as_deref() == Some(model_id.as_str());
            let updates_persisted_default = mutation.set_default
                || previous_default.as_deref() == Some(model_id.as_str())
                || became_first_default;
            if updates_persisted_default {
                crate::model_config::set_default_model(&mut config, &model_id)
                    .map_err(ModelMutationError::Validation)?;
            }
            let updates_active_model = active_before
                .as_ref()
                .is_some_and(|runtime| runtime.id == model_id);
            let activates_upserted_model =
                mutation.set_default || updates_active_model || became_first_default;
            let runtime = crate::model_config::resolve_runtime_model(&config, Some(&model_id))
                .map_err(|error| ModelMutationError::Validation(error.to_string()))?;
            let prepared = crate::infra::prepare_runtime_llm(&runtime)
                .map_err(ModelMutationError::Validation)?;
            Ok(PreparedModelMutation {
                config,
                model_id,
                runtime: Some(runtime),
                prepared: Some(prepared),
                activated: activates_upserted_model,
                deactivated: false,
                deleted: false,
            })
        }
        ModelMutationRequest::UpsertProvider(mutation) => {
            let mut config = current.clone();
            let active_before = resolve_active_model_runtime(current, active_model_id)?;
            let mut provider = mutation.provider;
            if mutation.preserve_auth_token && provider.auth_token.is_none() {
                provider.auth_token = current
                    .model_providers
                    .get(&mutation.id)
                    .and_then(|current| current.auth_token.clone());
            }
            let provider_id =
                crate::model_config::upsert_model_provider(&mut config, &mutation.id, provider)
                    .map_err(ModelMutationError::Validation)?;
            let activated = active_before
                .as_ref()
                .is_some_and(|runtime| runtime.provider == provider_id);
            let runtime = if activated {
                let active_id = active_before
                    .as_ref()
                    .map(|runtime| runtime.id.as_str())
                    .unwrap_or_default();
                resolve_active_model_runtime(&config, active_id)?
            } else {
                None
            };
            let prepared = runtime
                .as_ref()
                .map(crate::infra::prepare_runtime_llm)
                .transpose()
                .map_err(ModelMutationError::Validation)?;
            Ok(PreparedModelMutation {
                config,
                model_id: provider_id,
                runtime,
                prepared,
                activated,
                deactivated: false,
                deleted: false,
            })
        }
        ModelMutationRequest::SetDefault(selector) => {
            let selected = crate::model_config::resolve_runtime_model(current, Some(&selector))
                .map_err(|error| ModelMutationError::Validation(error.to_string()))?;
            let mut config = current.clone();
            let runtime = crate::model_config::set_default_model(&mut config, &selected.id)
                .map_err(ModelMutationError::Validation)?;
            let prepared = crate::infra::prepare_runtime_llm(&runtime)
                .map_err(ModelMutationError::Validation)?;
            Ok(PreparedModelMutation {
                config,
                model_id: runtime.id.clone(),
                runtime: Some(runtime),
                prepared: Some(prepared),
                activated: true,
                deactivated: false,
                deleted: false,
            })
        }
        ModelMutationRequest::DeleteModel(model_id) => {
            let mut config = current.clone();
            match crate::model_config::delete_configured_model(&mut config, &model_id)
                .map_err(ModelMutationError::Validation)?
            {
                crate::model_config::DeleteConfiguredModelOutcome::RemovedNonDefault => {
                    if active_model_id == model_id {
                        let runtime = resolve_active_model_runtime(&config, active_model_id)?
                            .ok_or_else(|| {
                                ModelMutationError::Validation(
                                    "Deleted active model has no enabled successor".to_string(),
                                )
                            })?;
                        let prepared = crate::infra::prepare_runtime_llm(&runtime)
                            .map_err(ModelMutationError::Validation)?;
                        Ok(PreparedModelMutation {
                            config,
                            model_id,
                            runtime: Some(runtime),
                            prepared: Some(prepared),
                            activated: true,
                            deactivated: false,
                            deleted: true,
                        })
                    } else {
                        Ok(PreparedModelMutation {
                            config,
                            model_id,
                            runtime: None,
                            prepared: None,
                            activated: false,
                            deactivated: false,
                            deleted: true,
                        })
                    }
                }
                crate::model_config::DeleteConfiguredModelOutcome::ActivatedSuccessor(runtime) => {
                    let prepared = crate::infra::prepare_runtime_llm(&runtime)
                        .map_err(ModelMutationError::Validation)?;
                    Ok(PreparedModelMutation {
                        config,
                        model_id,
                        runtime: Some(*runtime),
                        prepared: Some(prepared),
                        activated: true,
                        deactivated: false,
                        deleted: true,
                    })
                }
                crate::model_config::DeleteConfiguredModelOutcome::Deactivated => {
                    Ok(PreparedModelMutation {
                        config,
                        model_id,
                        runtime: None,
                        prepared: None,
                        activated: false,
                        deactivated: true,
                        deleted: true,
                    })
                }
            }
        }
        ModelMutationRequest::DeleteProvider(provider_id) => {
            let mut config = current.clone();
            let active_before = resolve_active_model_runtime(current, active_model_id)?;
            let removes_active_model = active_before
                .as_ref()
                .is_some_and(|runtime| runtime.provider == provider_id);
            crate::model_config::delete_model_provider(&mut config, &provider_id)
                .map_err(ModelMutationError::Validation)?;
            let runtime = if removes_active_model {
                resolve_active_model_runtime(&config, active_model_id)?
            } else {
                None
            };
            if removes_active_model && runtime.is_none() {
                crate::model_config::clear_selected_model(&mut config);
            }
            let prepared = runtime
                .as_ref()
                .map(crate::infra::prepare_runtime_llm)
                .transpose()
                .map_err(ModelMutationError::Validation)?;
            Ok(PreparedModelMutation {
                config,
                model_id: provider_id,
                activated: runtime.is_some(),
                deactivated: removes_active_model && runtime.is_none(),
                runtime,
                prepared,
                deleted: true,
            })
        }
        ModelMutationRequest::UpdateConfig {
            update,
            reapply_active_model,
        } => {
            let mut config = current.clone();
            update(&mut config).map_err(ModelMutationError::Validation)?;
            let runtime = if reapply_active_model {
                resolve_active_model_runtime(&config, active_model_id)?
            } else {
                None
            };
            let prepared = runtime
                .as_ref()
                .map(crate::infra::prepare_runtime_llm)
                .transpose()
                .map_err(ModelMutationError::Validation)?;
            let model_id = runtime
                .as_ref()
                .map(|runtime| runtime.id.clone())
                .or_else(|| config.model.default_model_id.clone())
                .unwrap_or_default();
            Ok(PreparedModelMutation {
                config,
                model_id,
                runtime,
                prepared,
                activated: reapply_active_model,
                deactivated: false,
                deleted: false,
            })
        }
        #[cfg(test)]
        ModelMutationRequest::AbortSettlementForTest => Err(ModelMutationError::Settlement(
            "test-only aborted settlement reached mutation preparation".to_string(),
        )),
    }
}

fn resolve_active_model_runtime(
    config: &crate::config::EkoConfig,
    active_model_id: &str,
) -> Result<Option<crate::model_config::ModelRuntimeConfig>, ModelMutationError> {
    if !config.configured_models.iter().any(|model| model.enabled) {
        return Ok(None);
    }
    let active_is_available = config
        .configured_models
        .iter()
        .any(|model| model.id == active_model_id && model.enabled);
    let selector = if active_is_available || config.configured_models.is_empty() {
        Some(active_model_id)
    } else {
        config.model.default_model_id.as_deref()
    };
    crate::model_config::resolve_runtime_model(config, selector)
        .map(Some)
        .map_err(|error| ModelMutationError::Validation(error.to_string()))
}

// ── Agent control application operations (spawn / resume / handoff) ──
// Implements `AgentControlAppOps` for the six-tool plane's newer siblings.
// Kept inside app_state.rs because these operations open workspace hosts and
// drive pooled chat runtimes — AppState-private machinery that the thin
// AgentControlService must not own (ADR 0016 layering).

struct AppStateAgentControlOps {
    state: std::sync::Weak<AppState>,
}

impl AppStateAgentControlOps {
    fn new(state: &Arc<AppState>) -> Self {
        Self {
            state: Arc::downgrade(state),
        }
    }

    fn handoff_source_fingerprint(
        conversation: &Conversation,
        messages: &[echo_agent::memory::StoredMessage],
    ) -> Result<String, crate::agent_control::AgentControlError> {
        let bytes = serde_json::to_vec(&(conversation, messages))
            .map_err(|error| crate::agent_control::AgentControlError::Runtime(error.to_string()))?;
        Ok(format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(bytes)
        ))
    }

    fn handoff_result(
        request: &crate::agent_control::AgentHandoffRequest,
        completed: &crate::conversation_archive::CompletedConversationHandoff,
    ) -> serde_json::Value {
        serde_json::json!({
            "workspace_id": request.destination_workspace_id,
            "source_workspace_id": request.workspace_id,
            "conversation_id": request.conversation_id,
            "messages_migrated": completed.message_count,
            "follow_up_delivered": completed.follow_up_delivered,
        })
    }

    async fn finish_handoff(
        state: &Arc<AppState>,
        request: &crate::agent_control::AgentHandoffRequest,
        operation_id: &str,
        message_count: usize,
        catalog: &crate::conversation_archive::ConversationArchiveStore,
    ) -> Result<serde_json::Value, crate::agent_control::AgentControlError> {
        let intent = catalog
            .handoff(operation_id)
            .await
            .map_err(crate::agent_control::AgentControlError::Runtime)?
            .ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "handoff completion lost its durable intent".to_string(),
                )
            })?;
        catalog
            .advance_handoff(
                operation_id,
                crate::conversation_archive::ConversationHandoffPhase::SourceRetired,
            )
            .await
            .map_err(crate::agent_control::AgentControlError::Runtime)?;
        let mut follow_up_delivered = false;
        if let Some(text) = request.follow_up.as_deref() {
            let address = crate::agent_router::AgentAddress::new(
                crate::workspace::WorkspaceId::from_raw(request.destination_workspace_id.clone()),
                request.conversation_id.clone(),
            );
            let mut message =
                crate::agent_router::AgentMessage::agent_text(None, address, text.to_string());
            message.message_id = format!("handoff-followup:{operation_id}");
            state
                .send_agent_message_owned(message)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            follow_up_delivered = true;
        }
        let completed = crate::conversation_archive::CompletedConversationHandoff {
            operation_id: operation_id.to_string(),
            source_epoch: intent.source_epoch,
            source_database_id: intent.source_database_id,
            destination_database_id: intent.destination_database_id,
            follow_up: request.follow_up.clone(),
            message_count,
            follow_up_delivered,
        };
        catalog
            .finish_handoff(completed.clone())
            .await
            .map_err(crate::agent_control::AgentControlError::Runtime)?;
        Ok(Self::handoff_result(request, &completed))
    }
}

impl crate::agent_control::AgentControlAppOps for AppStateAgentControlOps {
    fn spawn_conversation(
        &self,
        request: crate::agent_control::AgentSpawnRequest,
    ) -> futures::future::BoxFuture<
        'static,
        Result<serde_json::Value, crate::agent_control::AgentControlError>,
    > {
        let weak = self.state.clone();
        Box::pin(async move {
            let state = weak.upgrade().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "app state unavailable".to_string(),
                )
            })?;
            let workspace_id = match request.workspace_id.as_deref() {
                Some(id) if !id.trim().is_empty() => id.to_string(),
                _ => state
                    .current_chat_runtime_inner()
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?
                    .execution_scope()
                    .workspace_id()
                    .to_string(),
            };
            let runtime = state
                .chat_runtime_for_scope(&workspace_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let conversation_id = format!("spawn-{}", uuid::Uuid::new_v4().as_simple());
            let title = request
                .title
                .clone()
                .unwrap_or_else(|| request.goal.chars().take(80).collect());
            let conversation = runtime
                .create_conversation(echo_agent::memory::NewConversation {
                    conversation_id: conversation_id.clone(),
                    user_id: "eko".to_string(),
                    agent_type: None,
                    title: Some(title),
                })
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let address = crate::agent_router::AgentAddress::new(
                crate::workspace::WorkspaceId::from_raw(workspace_id.clone()),
                conversation.conversation_id.clone(),
            );
            let mut started = false;
            if request.start {
                let text = request
                    .first_message
                    .clone()
                    .unwrap_or_else(|| request.goal.clone());
                let message =
                    crate::agent_router::AgentMessage::agent_text(None, address.clone(), text);
                state
                    .send_agent_message_owned(message)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                started = true;
            }
            Ok(serde_json::json!({
                "workspace_id": workspace_id,
                "conversation_id": conversation.conversation_id,
                "started": started,
            }))
        })
    }

    fn resume_target(
        &self,
        request: crate::agent_control::AgentResumeRequest,
    ) -> futures::future::BoxFuture<
        'static,
        Result<serde_json::Value, crate::agent_control::AgentControlError>,
    > {
        let weak = self.state.clone();
        Box::pin(async move {
            let state = weak.upgrade().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "app state unavailable".to_string(),
                )
            })?;
            let address = crate::agent_router::AgentAddress::new(
                crate::workspace::WorkspaceId::from_raw(request.workspace_id.clone()),
                request.conversation_id.clone(),
            );
            match request.resume_policy {
                crate::agent_control::AgentResumePolicy::Followup => {
                    let text = request
                        .text
                        .unwrap_or_else(|| "请继续之前的工作:汇报当前状态并接着推进。".to_string());
                    let message =
                        crate::agent_router::AgentMessage::agent_text(None, address.clone(), text);
                    state
                        .send_agent_message_owned(message)
                        .await
                        .map_err(|error| {
                            crate::agent_control::AgentControlError::Runtime(error.to_string())
                        })?;
                    Ok(serde_json::json!({
                        "workspace_id": request.workspace_id,
                        "conversation_id": request.conversation_id,
                        "policy": "followup",
                        "queued": true,
                    }))
                }
                crate::agent_control::AgentResumePolicy::TaskRun => {
                    let run_id = request.run_id.clone().ok_or_else(|| {
                        crate::agent_control::AgentControlError::Invalid(
                            "task_run resume requires run_id".to_string(),
                        )
                    })?;
                    // Resolve the workspace-scoped task runtime and pooled
                    // conversation agent, then relaunch the paused run.
                    let runtime = state.current_chat_runtime_inner().await.map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                    if runtime.execution_scope().workspace_id() != request.workspace_id.as_str() {
                        return Err(crate::agent_control::AgentControlError::Invalid(format!(
                            "task_run resume is bound to the current workspace ({}); target {} requires a handoff or direct workspace focus",
                            runtime.execution_scope().workspace_id(),
                            request.workspace_id
                        )));
                    }
                    let store = runtime.task_runtime().ok_or_else(|| {
                        crate::agent_control::AgentControlError::Runtime(
                            "workspace has no TaskRuntimeStore".to_string(),
                        )
                    })?;
                    let probe_run_id = run_id.clone();
                    let run_state =
                        crate::tasks::task_runtime::executor::TaskRuntimeOperation::new(
                            Arc::clone(&store),
                        )
                        .run_store("load resume run state", move |store| {
                            store.get_run_state(&probe_run_id)
                        })
                        .await
                        .map_err(|error| {
                            crate::agent_control::AgentControlError::Runtime(error.to_string())
                        })?
                        .ok_or_else(|| {
                            crate::agent_control::AgentControlError::Invalid(format!(
                                "run {run_id} not found"
                            ))
                        })?;
                    if run_state.run.conversation_id != request.conversation_id {
                        return Err(crate::agent_control::AgentControlError::Invalid(
                            "task_run continuation belongs to another conversation".to_string(),
                        ));
                    }
                    if run_state.run.status
                        == crate::tasks::task_runtime::TaskRunStatus::Interrupted
                    {
                        // The router hydrates the original saved session; no old ToolCall
                        // command or old invocation identity is copied into this input.
                        let text = request.text.unwrap_or_else(|| format!(
                            "先读取本会话已保存的消息、Todo和真实结果，再继续之前的工作：{}。上次运行已中断；效果不明的写操作先检查，不自动重发。",
                            run_state.run.goal,
                        ));
                        let mut message = crate::agent_router::AgentMessage::agent_text(
                            None,
                            address,
                            text.clone(),
                        );
                        message.message_id =
                            crate::agent_control::interrupted_run_resume_message_id(
                                &request.workspace_id,
                                &request.conversation_id,
                                &run_id,
                                &text,
                            );
                        let receipt =
                            state
                                .send_agent_message_owned(message)
                                .await
                                .map_err(|error| {
                                    crate::agent_control::AgentControlError::Runtime(
                                        error.to_string(),
                                    )
                                })?;
                        return Ok(serde_json::json!({
                            "workspace_id": request.workspace_id,
                            "conversation_id": request.conversation_id,
                            "previous_run_id": run_id,
                            "policy": "followup",
                            "queue_receipt": receipt,
                        }));
                    }
                    let pool = runtime.pool().ok_or_else(|| {
                        crate::agent_control::AgentControlError::Runtime(
                            "workspace has no AgentPool".to_string(),
                        )
                    })?;
                    let pool_execution =
                        pool.acquire(&request.conversation_id)
                            .await
                            .map_err(|error| {
                                crate::agent_control::AgentControlError::Runtime(error.to_string())
                            })?;
                    let expected =
                        crate::tasks::task_runtime::types::TaskRunResumeIdentity::capture(
                            &run_state,
                        );
                    let resume_cancel = echo_agent::agent::CancellationToken::new();
                    let delegation_scope = crate::tasks::task_runtime::task_delegation_scope::capture_task_execution_host(
                        &runtime, &run_id, resume_cancel.clone(), None,
                    ).await.map_err(|error| crate::agent_control::AgentControlError::Runtime(error.to_string()))?;
                    let launch = crate::tasks::task_runtime::launch_task_run_resume(
                        store,
                        expected,
                        pool_execution.agent().clone(),
                        Some(pool_execution),
                        runtime.review_integration(),
                        None,
                        resume_cancel,
                        Some(runtime.workspace_io_invocation()),
                        Some(delegation_scope),
                    )
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                    if let Some(text) = request.text {
                        let note =
                            crate::agent_router::AgentMessage::agent_text(None, address, text);
                        let _ = state.send_agent_message_owned(note).await;
                    }
                    Ok(serde_json::json!({
                        "workspace_id": request.workspace_id,
                        "conversation_id": request.conversation_id,
                        "run_id": run_id,
                        "policy": "task_run",
                        "launched": true,
                        "launch_run_id": launch.run_id,
                    }))
                }
            }
        })
    }

    fn handoff_conversation(
        &self,
        request: crate::agent_control::AgentHandoffRequest,
    ) -> futures::future::BoxFuture<
        'static,
        Result<serde_json::Value, crate::agent_control::AgentControlError>,
    > {
        let weak = self.state.clone();
        Box::pin(async move {
            let state = weak.upgrade().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "app state unavailable".to_string(),
                )
            })?;
            if request.workspace_id == request.destination_workspace_id {
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "destination workspace must differ from the source".to_string(),
                ));
            }
            let handoff_operation_id =
                crate::conversation_archive::ConversationArchiveStore::handoff_operation_id(
                    &request.workspace_id,
                    &request.destination_workspace_id,
                    &request.conversation_id,
                )
                .map_err(crate::agent_control::AgentControlError::Invalid)?;
            let completed_handoff = state
                .storage
                .conversation_archive
                .completed_handoff(&handoff_operation_id)
                .await
                .map_err(crate::agent_control::AgentControlError::Runtime)?;
            if let Some(completed) = completed_handoff.as_ref()
                && completed.follow_up != request.follow_up
            {
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "handoff retry changed its follow-up payload".to_string(),
                ));
            }
            let existing_handoff = state
                .storage
                .conversation_archive
                .handoff(&handoff_operation_id)
                .await
                .map_err(crate::agent_control::AgentControlError::Runtime)?;
            if existing_handoff
                .as_ref()
                .is_some_and(|intent| intent.follow_up != request.follow_up)
            {
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "handoff retry changed its follow-up payload".to_string(),
                ));
            }
            let source_runtime = state
                .chat_runtime_for_scope(&request.workspace_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let source_store = source_runtime.conversation_store().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "source conversation store is unavailable".to_string(),
                )
            })?;
            let destination_runtime = state
                .chat_runtime_for_scope(&request.destination_workspace_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let destination_store = destination_runtime.conversation_store().ok_or_else(|| {
                crate::agent_control::AgentControlError::Runtime(
                    "destination conversation store is unavailable".to_string(),
                )
            })?;
            let source_database_id = source_runtime
                .sqlite_database()
                .map_err(crate::agent_control::AgentControlError::Runtime)?
                .database_id()
                .to_string();
            let destination_database_id = destination_runtime
                .sqlite_database()
                .map_err(crate::agent_control::AgentControlError::Runtime)?
                .database_id()
                .to_string();
            if completed_handoff.as_ref().is_some_and(|receipt| {
                receipt.source_database_id != source_database_id
                    || receipt.destination_database_id != destination_database_id
            }) || existing_handoff.as_ref().is_some_and(|intent| {
                intent.source_database_id != source_database_id
                    || intent.destination_database_id != destination_database_id
            }) {
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "handoff database incarnation changed".into(),
                ));
            }
            let catalog = state.storage.conversation_archive.retaining((
                source_runtime.workspace_io_receipt(),
                destination_runtime.workspace_io_receipt(),
            ));
            if let Some(completed) = completed_handoff.as_ref() {
                let _source_identity = source_runtime
                    .deletions
                    .acquire_identity(&request.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                if source_store
                    .get_conversation(&request.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?
                    .is_some()
                {
                    return Err(crate::agent_control::AgentControlError::Invalid(
                        "handoff source identity reappeared after completion; use a new conversation id"
                            .to_string(),
                    ));
                }
                return Ok(Self::handoff_result(&request, completed));
            }
            let (source_admission, destination_admission) =
                if request.workspace_id < request.destination_workspace_id {
                    let source = if existing_handoff.is_some() {
                        source_runtime
                            .begin_handoff_recovery(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    } else {
                        source_runtime
                            .begin_managed_replacement(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    }
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Invalid(error.to_string())
                    })?;
                    let destination = if existing_handoff.is_some() {
                        destination_runtime
                            .begin_handoff_recovery(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    } else {
                        destination_runtime
                            .begin_managed_replacement(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    }
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Invalid(error.to_string())
                    })?;
                    (source, destination)
                } else {
                    let destination = if existing_handoff.is_some() {
                        destination_runtime
                            .begin_handoff_recovery(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    } else {
                        destination_runtime
                            .begin_managed_replacement(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    }
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Invalid(error.to_string())
                    })?;
                    let source = if existing_handoff.is_some() {
                        source_runtime
                            .begin_handoff_recovery(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    } else {
                        source_runtime
                            .begin_managed_replacement(
                                &state.session.foreground_turns,
                                &request.conversation_id,
                            )
                            .await
                    }
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Invalid(error.to_string())
                    })?;
                    (source, destination)
                };
            let source_conversation = source_store
                .get_conversation(&request.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let source_authority = source_store
                .get_projection_authority(&request.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let Some(conversation) = source_conversation else {
                let intent = existing_handoff.as_ref().ok_or_else(|| {
                    crate::agent_control::AgentControlError::Invalid(format!(
                        "conversation '{}' does not exist in workspace '{}'",
                        request.conversation_id, request.workspace_id
                    ))
                })?;
                if intent.phase == crate::conversation_archive::ConversationHandoffPhase::Prepared {
                    return Err(crate::agent_control::AgentControlError::Runtime(
                        "handoff source disappeared before destination import was recorded"
                            .to_string(),
                    ));
                }
                let destination = destination_store
                    .get_conversation(&request.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?
                    .ok_or_else(|| {
                        crate::agent_control::AgentControlError::Runtime(
                            "handoff source and destination are both absent".to_string(),
                        )
                    })?;
                let destination_state =
                    destination_runtime.runtime_state_store().ok_or_else(|| {
                        crate::agent_control::AgentControlError::Runtime(
                            "destination runtime state store is unavailable".to_string(),
                        )
                    })?;
                let destination_execution = destination_runtime
                    .agent_for_handoff(&destination.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                crate::managed_conversation::resume_or_import(
                    destination_store.as_ref(),
                    destination_state.as_ref(),
                    &destination_execution.agent(),
                    &destination.conversation_id,
                )
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
                state
                    .internal_message_ids_scoped(
                        &request.destination_workspace_id,
                        &destination.conversation_id,
                    )
                    .await
                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
                let message_count = destination_store
                    .count_messages(&destination.conversation_id)
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
                drop(destination_execution);
                drop(source_admission);
                drop(destination_admission);
                return Self::finish_handoff(
                    &state,
                    &request,
                    &handoff_operation_id,
                    message_count,
                    &catalog,
                )
                .await;
            };
            let source_epoch = source_authority
                .as_ref()
                .filter(|authority| {
                    authority.lifecycle == echo_agent::memory::ConversationProjectionLifecycle::Live
                })
                .map(|authority| authority.epoch)
                .ok_or_else(|| {
                    crate::agent_control::AgentControlError::Runtime(
                        "handoff source has no live managed epoch".to_string(),
                    )
                })?;
            let messages = source_store
                .get_messages(&request.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let source_fingerprint = Self::handoff_source_fingerprint(&conversation, &messages)?;
            if existing_handoff.as_ref().is_some_and(|intent| {
                intent.source_fingerprint != source_fingerprint
                    || intent.source_epoch != source_epoch
            }) {
                return Err(crate::agent_control::AgentControlError::Runtime(
                    "handoff source changed after its durable snapshot was prepared".to_string(),
                ));
            }
            let hidden_ids = state
                .internal_message_ids_scoped(&request.workspace_id, &request.conversation_id)
                .await
                .map_err(crate::agent_control::AgentControlError::Runtime)?;
            let hidden_rows = messages
                .iter()
                .enumerate()
                .filter(|(_, message)| message.id.is_some_and(|id| hidden_ids.contains(&id)))
                .map(|(index, message)| {
                    echo_agent::memory::transcript_projection_message_digest(message)
                        .map(|digest| (index, digest))
                        .map_err(|error| {
                            crate::agent_control::AgentControlError::Runtime(error.to_string())
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if hidden_rows.len() != hidden_ids.len() {
                return Err(crate::agent_control::AgentControlError::Runtime(
                    "source visibility references missing transcript messages".to_string(),
                ));
            }
            let target_existing = destination_store
                .get_conversation(&conversation.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            let target_authority = destination_store
                .get_projection_authority(&conversation.conversation_id)
                .await
                .map_err(|error| {
                    crate::agent_control::AgentControlError::Runtime(error.to_string())
                })?;
            if existing_handoff.as_ref().is_some_and(|intent| {
                target_existing.is_none()
                    && target_authority.as_ref().is_some_and(|authority| {
                        authority.lifecycle
                            == echo_agent::memory::ConversationProjectionLifecycle::Deleted
                            && authority.epoch >= intent.target_base_epoch
                    })
            }) {
                catalog
                    .abandon_handoff(&handoff_operation_id)
                    .await
                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
                return Err(crate::agent_control::AgentControlError::Invalid(
                    "previous handoff attempt rolled back; submit a new request".to_string(),
                ));
            }
            let target_base_epoch = existing_handoff
                .as_ref()
                .map_or(1, |intent| intent.target_base_epoch);
            if target_existing.is_none()
                && crate::managed_runtime_identity::is_reserved_ordinary_runtime_id(
                    &conversation.conversation_id,
                )
            {
                if target_authority.is_none()
                    && existing_handoff.as_ref().is_some_and(|intent| {
                        intent.phase
                            == crate::conversation_archive::ConversationHandoffPhase::Prepared
                    })
                {
                    // Nothing was created. Release the legacy intent's admission fence.
                    catalog
                        .abandon_handoff(&handoff_operation_id)
                        .await
                        .map_err(crate::agent_control::AgentControlError::Runtime)?;
                }
                return Err(crate::agent_control::AgentControlError::Invalid(
                    crate::managed_runtime_identity::RESERVED_CONVERSATION_ID.into(),
                ));
            }
            if existing_handoff.is_none() {
                if target_existing.is_some() || target_authority.is_some() {
                    return Err(crate::agent_control::AgentControlError::Invalid(
                        "handoff destination conversation already exists".to_string(),
                    ));
                }
                catalog
                    .prepare_handoff(crate::conversation_archive::ConversationHandoffIntent {
                        operation_id: handoff_operation_id.clone(),
                        source_workspace_id: request.workspace_id.clone(),
                        destination_workspace_id: request.destination_workspace_id.clone(),
                        conversation_id: request.conversation_id.clone(),
                        source_epoch,
                        source_database_id: source_database_id.clone(),
                        destination_database_id: destination_database_id.clone(),
                        target_base_epoch,
                        source_fingerprint,
                        follow_up: request.follow_up.clone(),
                        phase: crate::conversation_archive::ConversationHandoffPhase::Prepared,
                    })
                    .await
                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
            }
            let target_created_here = target_existing.is_none();
            if let Some(target) = target_existing {
                if target.user_id != conversation.user_id
                    || target.agent_type != conversation.agent_type
                    || target.title != conversation.title
                {
                    return Err(crate::agent_control::AgentControlError::Runtime(
                        "handoff destination does not match its prepared source".to_string(),
                    ));
                }
            } else {
                destination_runtime
                    .create_managed_conversation_under_admission(
                        &destination_admission,
                        echo_agent::memory::NewConversation {
                            conversation_id: conversation.conversation_id.clone(),
                            user_id: conversation.user_id.clone(),
                            agent_type: conversation.agent_type.clone(),
                            title: conversation.title.clone(),
                        },
                    )
                    .await
                    .map_err(|error| {
                        crate::agent_control::AgentControlError::Runtime(error.to_string())
                    })?;
            }
            // 2. Replay only this operation's exact destination import.
            let imported = async {
                let acquired = destination_store
                    .get_projection_authority(&conversation.conversation_id)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("destination projection authority is missing")
                    })?;
                let destination_rows = destination_store
                    .get_messages(&conversation.conversation_id)
                    .await?;
                let imported_epoch = target_base_epoch
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("handoff destination epoch overflow"))?;
                if acquired.epoch == target_base_epoch {
                    if !destination_rows.is_empty()
                        || existing_handoff.as_ref().is_some_and(|intent| {
                            intent.phase
                                != crate::conversation_archive::ConversationHandoffPhase::Prepared
                        })
                    {
                        anyhow::bail!(
                            "prepared handoff destination has unexpected transcript state"
                        );
                    }
                    destination_runtime
                        .conversation_visibility()
                        .map_err(anyhow::Error::msg)?
                        .prepare_visibility_transfer(
                            &request.destination_workspace_id,
                            &conversation.conversation_id,
                            crate::conversation_archive::VisibilityTransfer {
                                expected_epoch: imported_epoch,
                                hidden_rows: hidden_rows.clone(),
                            },
                        )
                        .await
                        .map_err(anyhow::Error::msg)?;
                } else if acquired.epoch == imported_epoch {
                    let locator = destination_store
                        .get_latest_managed_import(&conversation.conversation_id)
                        .await?
                        .ok_or_else(|| {
                            anyhow::anyhow!("handoff destination has no import receipt")
                        })?;
                    if locator.expected_epoch != target_base_epoch
                        || locator.applied_epoch != imported_epoch
                        || locator.generation_id != conversation.conversation_id
                        || crate::managed_conversation::canonical_rows(
                            &conversation.conversation_id,
                            &destination_rows,
                        ) != crate::managed_conversation::canonical_rows(
                            &conversation.conversation_id,
                            &messages,
                        )
                    {
                        anyhow::bail!(
                            "handoff destination differs from its prepared source snapshot"
                        );
                    }
                } else {
                    anyhow::bail!("handoff destination epoch is not the prepared generation");
                }
                let destination_state =
                    destination_runtime.runtime_state_store().ok_or_else(|| {
                        anyhow::anyhow!("destination runtime state store is unavailable")
                    })?;
                let destination_execution = destination_runtime
                    .agent_for_handoff(&conversation.conversation_id)
                    .await?;
                if acquired.epoch == target_base_epoch {
                    crate::managed_conversation::replace_and_resume(
                        destination_store.as_ref(),
                        destination_state.as_ref(),
                        &destination_execution.agent(),
                        &conversation.conversation_id,
                        &messages,
                    )
                    .await?;
                } else {
                    crate::managed_conversation::resume_or_import(
                        destination_store.as_ref(),
                        destination_state.as_ref(),
                        &destination_execution.agent(),
                        &conversation.conversation_id,
                    )
                    .await?;
                }
                let mapped_ids = state
                    .internal_message_ids_scoped(
                        &request.destination_workspace_id,
                        &conversation.conversation_id,
                    )
                    .await
                    .map_err(anyhow::Error::msg)?;
                let imported_rows = destination_store
                    .get_messages(&conversation.conversation_id)
                    .await?;
                let expected_ids = hidden_rows
                    .iter()
                    .map(|(index, digest)| {
                        let row = imported_rows.get(*index).ok_or_else(|| {
                            anyhow::anyhow!("handoff hidden destination row is missing")
                        })?;
                        if echo_agent::memory::transcript_projection_message_digest(row)? != *digest
                        {
                            anyhow::bail!("handoff hidden destination row changed");
                        }
                        row.id.ok_or_else(|| {
                            anyhow::anyhow!("handoff hidden destination row has no ID")
                        })
                    })
                    .collect::<anyhow::Result<std::collections::BTreeSet<_>>>()?;
                if mapped_ids != expected_ids {
                    anyhow::bail!(
                        "handoff destination visibility does not match source hidden rows"
                    );
                }
                Ok::<(), anyhow::Error>(())
            }
            .await;
            if let Err(error) = imported {
                drop(source_admission);
                if target_created_here {
                    let rollback = state
                        .delete_conversation_tree_with_runtime(
                            &destination_runtime,
                            &conversation.conversation_id,
                            Some(destination_admission),
                        )
                        .await;
                    return Err(crate::agent_control::AgentControlError::Runtime(
                        match rollback {
                            Ok(_) => {
                                catalog
                                    .abandon_handoff(&handoff_operation_id)
                                    .await
                                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
                                format!("destination import failed: {error}")
                            }
                            Err(rollback_error) => format!(
                                "destination import failed: {error}; rollback failed: {rollback_error}; handoff debt retained"
                            ),
                        },
                    ));
                }
                drop(destination_admission);
                return Err(crate::agent_control::AgentControlError::Runtime(format!(
                    "destination import recovery failed: {error}; handoff debt retained"
                )));
            }
            catalog
                .advance_handoff(
                    &handoff_operation_id,
                    crate::conversation_archive::ConversationHandoffPhase::TargetImported,
                )
                .await
                .map_err(crate::agent_control::AgentControlError::Runtime)?;
            // 3. Aggregate deletion retires the source Agent and transcript.
            if let Err(error) = state
                .delete_conversation_tree_with_runtime(
                    &source_runtime,
                    &request.conversation_id,
                    Some(source_admission),
                )
                .await
            {
                let source_exists = source_store
                    .get_conversation(&request.conversation_id)
                    .await
                    .map_err(|read_error| {
                        crate::agent_control::AgentControlError::Runtime(format!(
                            "source retirement failed: {error}; source re-read failed: {read_error}; destination retained"
                        ))
                    })?
                    .is_some();
                let source_open = source_runtime
                    .deletions
                    .ensure_admission_allowed(
                        &request.conversation_id,
                        Some(source_runtime.workspace_io_receipt()),
                    )
                    .await
                    .is_ok();
                if source_exists && source_open {
                    let rollback = state
                        .delete_conversation_tree_with_runtime(
                            &destination_runtime,
                            &request.conversation_id,
                            Some(destination_admission),
                        )
                        .await;
                    return Err(crate::agent_control::AgentControlError::Runtime(
                        match rollback {
                            Ok(_) => {
                                catalog
                                    .abandon_handoff(&handoff_operation_id)
                                    .await
                                    .map_err(crate::agent_control::AgentControlError::Runtime)?;
                                format!("source conversation retirement failed: {error}")
                            }
                            Err(rollback_error) => format!(
                                "source conversation retirement failed: {error}; destination rollback failed: {rollback_error}; handoff debt retained"
                            ),
                        },
                    ));
                }
                drop(destination_admission);
                return Err(crate::agent_control::AgentControlError::Runtime(format!(
                    "source retirement outcome is ambiguous: {error}; destination retained"
                )));
            }
            drop(destination_admission);
            Self::finish_handoff(
                &state,
                &request,
                &handoff_operation_id,
                messages.len(),
                &catalog,
            )
            .await
        })
    }
}
