//! 全局应用装配：按 `AppState::from_shared` 的原顺序建立全局数据库 owner、
//! 全局连接与服务持有。不启动调度/池，不注册工具，不发布任何弱引用。
//!
//! 06b 的形状提取：`AppState::from_shared` 保留原签名并一行委派到
//! [`AppStateComposition::compose`]；原体逐段搬入，顺序、错误路径与字段不变。
//! 06d 已切启动门序：`ApplicationServices::compose` 仍在 runtime.rs 原位（不搬入
//! 本文件），只把 cron 门移到能力安装/弱引用发布之后；退出顺序在 `state/shutdown.rs`。

use super::*;

/// `AppState::from_shared` 的命名入参（类型与原位置一致）。
pub(crate) struct AppStateSharedInputs {
    pub(crate) agent: AgentHandle,
    pub(crate) model_consumers: Option<crate::infra::AgentModelConsumers>,
    pub(crate) hitl_dispatcher: Arc<crate::hitl::HitlDispatcher>,
    pub(crate) conversation_store: Option<Arc<dyn ConversationStore>>,
    pub(crate) runtime_state_store: Option<Arc<dyn echo_agent::state::RuntimeStateStore>>,
    pub(crate) app_config: crate::config::EkoConfig,
    pub(crate) mcp_config_runtime: Arc<crate::mcp_config_runtime::McpConfigRuntime>,
    pub(crate) product_data_io: crate::product_data_io::ProductDataIoService,
}

/// 全局数据库 owner 与由它派生的持有（原 `from_shared` 的 A2–A7 顺序）。
/// 全部是原对象；不新建第二份连接/注册表。
pub(crate) struct GlobalDatabaseHoldings {
    business_database: echo_agent::sqlite::SqliteDatabase,
    business_runtime_authority: crate::state::business_authority::BusinessRuntimeAuthority,
    trace_store: Arc<dyn echo_agent::trace::RunStore>,
    task_runtime: Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
    conversation_binding: Arc<RwLock<ConversationStorageBinding>>,
    global_conversation: ConversationStorageBinding,
    conversation_archive: crate::conversation_archive::ConversationArchiveStore,
    product_data_root: std::path::PathBuf,
    artifact_config: echo_agent::tools::artifact::ToolOutputArtifactConfig,
    verified_application_files:
        Result<Option<Arc<dyn crate::application_backup::VerifiedApplicationFileResolver>>, String>,
}

impl GlobalDatabaseHoldings {
    /// 原 `from_shared` 的 A2–A7；失败时仍靠局部值逆序 drop 释放。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        agent: &AgentHandle,
        subagent_depth_defaults: &Arc<crate::subagent_policy::SubagentDepthDefaults>,
        conversation_store: Option<Arc<dyn ConversationStore>>,
        runtime_state_store: Option<Arc<dyn echo_agent::state::RuntimeStateStore>>,
        mut artifact_config: echo_agent::tools::artifact::ToolOutputArtifactConfig,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) -> anyhow::Result<Self> {
        // A2. 全局库唯一 owner；与原 from_shared 同序。
        let business_database =
            crate::state::business_schema::shared_business_database(conversation_store.as_ref())?;
        // A3. 必须先于任何 store/recovery；AppState 的末字段保证最后释放。
        let business_runtime_authority =
            crate::state::business_authority::BusinessRuntimeAuthority::acquire(
                &business_database,
                &crate::state::business_schema::business_scope_id(&business_database),
            )?;
        // A4. 产品数据根、已验证文件包、回写 primary Agent 的 artifact config。
        let product_data_root = business_database
            .path()
            .parent()
            .filter(|root| root.is_absolute())
            .map(std::path::Path::to_path_buf)
            .or_else(|| {
                artifact_config
                    .root_dir
                    .parent()
                    .map(std::path::Path::to_path_buf)
            })
            .unwrap_or_else(crate::data_root::user_data_dir);
        let verified_application_files =
            capture_verified_application_files(&product_data_root, &business_database, "global");
        artifact_config.root_dir = product_data_root.join("artifacts");
        artifact_config.max_age_secs = None;
        agent
            .try_write(|guard| {
                guard.set_tool_output_artifacts(Some(artifact_config.clone()));
            })
            .ok_or_else(|| {
                anyhow::anyhow!("initial Agent is busy while binding product storage")
            })?;
        // A5. trace_store
        let trace_store = agent
            .try_write(|guard| guard.run_store().cloned())
            .flatten()
            .map(Ok)
            .unwrap_or_else(|| {
                echo_agent::trace::SqliteRunStore::for_database(business_database.clone())
                    .map(|store| Arc::new(store) as Arc<dyn echo_agent::trace::RunStore>)
            })?;
        // A6. TaskRuntimeStore
        let task_runtime = Arc::new(
            crate::tasks::task_runtime::TaskRuntimeStore::open_for_workspace_sqlite(
                business_database.clone(),
                crate::state::business_schema::business_scope_id(&business_database),
            )?
            .with_subagent_depth_defaults(subagent_depth_defaults.clone()),
        );
        // A7. 全局会话绑定、删除服务与归档。
        let global_conversation = ConversationStorageBinding {
            store: conversation_store,
            runtime_state: runtime_state_store,
            deletions: Arc::new(
                crate::conversation_deletion::ConversationDeletionService::from_database(
                    business_database.clone(),
                    product_data_io,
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
            Some(participant) => {
                crate::conversation_archive::ConversationArchiveStore::from_database(
                    participant.database().clone(),
                )
            }
            None => crate::conversation_archive::ConversationArchiveStore::at_default_path(),
        }
        .map_err(anyhow::Error::msg)?;
        Ok(Self {
            business_database,
            business_runtime_authority,
            trace_store,
            task_runtime,
            conversation_binding,
            global_conversation,
            conversation_archive,
            product_data_root,
            artifact_config,
            verified_application_files,
        })
    }
}

/// 原 `AppState::from_shared` 的唯一全局装配入口。
pub(crate) struct AppStateComposition;

impl AppStateComposition {
    /// 等价于旧 `from_shared`：同序、同错、同字段。
    pub(crate) fn compose(inputs: AppStateSharedInputs) -> anyhow::Result<AppState> {
        let AppStateSharedInputs {
            agent,
            model_consumers,
            hitl_dispatcher,
            conversation_store,
            runtime_state_store,
            app_config,
            mcp_config_runtime,
            product_data_io,
        } = inputs;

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

        // A2–A7：全局数据库 owner 与其派生持有（原 from_shared 同序）。
        let GlobalDatabaseHoldings {
            business_database,
            business_runtime_authority,
            trace_store,
            task_runtime,
            conversation_binding,
            global_conversation,
            conversation_archive,
            product_data_root,
            artifact_config: initial_tool_output_artifacts,
            verified_application_files,
        } = GlobalDatabaseHoldings::open(
            &agent,
            &subagent_depth_defaults,
            conversation_store,
            runtime_state_store,
            initial_tool_output_artifacts,
            product_data_io.clone(),
        )?;

        let terminal = crate::terminal::TerminalService::new();
        let scheduler_cancel_token = CancellationToken::new();
        let cron_runtime = Arc::new(crate::scheduler::CronRuntimeBinding::new(
            scheduler_cancel_token.clone(),
        ));
        #[cfg(feature = "channels")]
        let weixin_notifications = Arc::new(crate::weixin_cron::WeixinCronBinding::new(
            scheduler_cancel_token.clone(),
        ));

        Ok(AppState {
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
