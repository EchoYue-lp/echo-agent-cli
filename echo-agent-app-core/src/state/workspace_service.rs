//! 工作区查询与原始代次控制。全局会话来自已捕获的不可变绑定，焦点查询读取当前绑定。
//! 控制租约跟随 ScopedChatRuntime，冷发现不会隐式启动工作区或外部连接。

use super::*;

/// 作用域访问所需的 `AppState` 借用切片；不是第二份状态。
pub struct WorkspaceAccess<'a> {
    agent_deliveries: &'a Arc<crate::agent_router::AgentDeliverySupervisor>,
    // `pub(super)`: 06d 把 agent 控制面绑定移到 `state::agent_control`（本模块的兄弟）
    // 后仍需读取以下控制面切片；其余切片保持本模块私有。
    pub(super) workspace: &'a WorkspaceState,
    storage: &'a StorageState,
    tasks: &'a TaskState,
    connection: &'a ConnectionState,
    pub(super) session: &'a SessionState,
    review_integration: Option<&'a Arc<crate::evolution::ReviewIntegration>>,
    pub(super) agent_control_wake: &'a Arc<std::sync::OnceLock<crate::agent_control::DeliveryWake>>,
    pub(super) agent_control_ops:
        &'a Arc<std::sync::OnceLock<Arc<dyn crate::agent_control::AgentControlAppOps>>>,
    pub(super) agent_router: &'a Arc<crate::agent_router::AgentRouter>,
}

impl<'a> WorkspaceAccess<'a> {
    pub(crate) fn new(state: &'a AppState) -> Self {
        Self {
            workspace: &state.workspace,
            agent_deliveries: &state.agent_deliveries,
            storage: &state.storage,
            tasks: &state.tasks,
            connection: &state.connection,
            session: &state.session,
            review_integration: state.review_integration.as_ref(),
            agent_control_wake: &state.agent_control_wake,
            agent_control_ops: &state.agent_control_ops,
            agent_router: &state.agent_router,
        }
    }

    /// 按已捕获的作用域、代次和数据库身份取得原控制租约。
    #[cfg(feature = "channels")]
    pub(crate) async fn capture(
        &self,
        entry: ScopeEntry,
        expected: &ExpectedScope,
    ) -> std::result::Result<CapturedScope, ScopeAccessError> {
        let _ = entry;
        let workspace_id = expected.workspace_id.clone();
        let control = match self.workspace_control_for_scope(&workspace_id).await {
            Ok(control) => control,
            Err(error) => {
                return Err(ScopeAccessError::OwnerUnavailable {
                    workspace_id,
                    reason: error.to_string(),
                });
            }
        };
        if let Some(expected_generation) = expected.workspace_generation.as_deref()
            && control.validate_generation(expected_generation).is_err()
        {
            return Err(ScopeAccessError::ScopeMismatch {
                workspace_id,
                field: "workspace_generation",
            });
        }
        let coordinate = ScopeCoordinate::of(control.runtime());
        if coordinate.workspace_id != expected.workspace_id {
            return Err(ScopeAccessError::ScopeMismatch {
                workspace_id,
                field: "workspace_id",
            });
        }
        if let Some(expected_database_id) = expected.database_id.as_deref()
            && coordinate.database_id != expected_database_id
        {
            return Err(ScopeAccessError::ScopeMismatch {
                workspace_id,
                field: "database_id",
            });
        }
        if let Some(expected_product_generation) = expected.product_data_generation.as_deref()
            && coordinate.product_data_generation != expected_product_generation
        {
            return Err(ScopeAccessError::ScopeMismatch {
                workspace_id,
                field: "product_data_generation",
            });
        }
        // 会话 epoch 不在 06b 核验；conversation_id 只留作调用方证据。
        let _conversation_id = expected.conversation_id.as_deref();
        let runtime = control.runtime().clone();
        Ok(CapturedScope {
            runtime,
            coordinate,
        })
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

    pub(crate) async fn chat_runtime_for_agent(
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

    pub(super) async fn conversation_control_for_scope(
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

    pub(super) async fn current_conversation_control(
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

    pub(crate) async fn chat_runtime_for_scope_locked(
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
            review_integration: self.review_integration.cloned(),
            verified_application_files: self.storage.verified_application_files.clone(),
            conversation_store: binding.store.clone(),
            runtime_state_store: binding.runtime_state.clone(),
            deletions: binding.deletions.clone(),
            handoffs: Arc::clone(&self.storage.conversation_archive),
        }
    }

    pub(crate) async fn chat_runtime_for_workspace_locked(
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

    pub(crate) async fn current_chat_runtime_inner(&self) -> anyhow::Result<ScopedChatRuntime> {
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
                    review_integration: self.review_integration.cloned(),
                    verified_application_files: self.storage.verified_application_files.clone(),
                    conversation_store: binding.store.clone(),
                    runtime_state_store: binding.runtime_state.clone(),
                    deletions: binding.deletions.clone(),
                    handoffs: Arc::clone(&self.storage.conversation_archive),
                })
            }
        }
    }
}

/// 入口标记：仅用于诊断/后续策略，不参与身份判断。
///
/// 06d：目前只有 `Channel` 被 06c 的 ingress 构造；其余四个入口变体尚未
/// 消费，因此保留这个 `allow(dead_code)`（移除会新增 dead_code warning）。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(feature = "channels")]
pub(crate) enum ScopeEntry {
    Gui,
    Channel,
    Scheduler,
    AgentDelivery,
    Background,
}

/// C01 `Scope` 的持久坐标：从原 owner 投影，不接受路径/焦点重建。
///
/// `product_data_generation` 是 SQLite 建库时的 host generation，**不等于**
/// `ScopedChatRuntime::workspace_generation()`（后者含 project_root_revision）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(any(feature = "channels", test))]
pub(crate) struct ScopeCoordinate {
    pub(crate) workspace_id: String,
    pub(crate) database_id: String,
    pub(crate) product_data_generation: String,
}

#[cfg(feature = "channels")]
impl ScopeCoordinate {
    /// 从已捕获 runtime 的 `business_database()` 投影；global 也适用。
    pub(crate) fn of(runtime: &ScopedChatRuntime) -> Self {
        let database = runtime.business_database();
        Self {
            workspace_id: runtime.execution_scope().workspace_id().to_owned(),
            database_id: database.database_id().to_owned(),
            product_data_generation: database.product_data_generation().to_owned(),
        }
    }
}

/// C01 `ExpectedScope` 的应用侧形状；可选项“给了就逐项校验”。
#[derive(Debug, Clone)]
#[cfg(feature = "channels")]
pub(crate) struct ExpectedScope {
    pub(crate) workspace_id: String,
    /// 视图/工作区代次 token（`opaque_product_data_generation`，global 为 "global"）。
    pub(crate) workspace_generation: Option<String>,
    /// C01 持久坐标；已知时校验。
    pub(crate) database_id: Option<String>,
    pub(crate) product_data_generation: Option<String>,
    /// 仅作调用方证据；会话 epoch 不在此核验（07a/04c 的 ConversationFence）。
    pub(crate) conversation_id: Option<String>,
}

/// `WorkspaceAccess::capture` 的失败分类；不产生业务写入、不返回租约。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[cfg(any(feature = "channels", test))]
pub(crate) enum ScopeAccessError {
    #[error("scope_mismatch: workspace '{workspace_id}' {field} changed")]
    ScopeMismatch {
        workspace_id: String,
        field: &'static str,
    },
    #[error("owner_unavailable: workspace '{workspace_id}': {reason}")]
    OwnerUnavailable {
        workspace_id: String,
        reason: String,
    },
}

/// C01 capture 的结果：租约随 runtime 存活；坐标只作证据，不具备选择权。
#[cfg(feature = "channels")]
pub(crate) struct CapturedScope {
    runtime: ScopedChatRuntime,
    coordinate: ScopeCoordinate,
}

#[cfg(feature = "channels")]
impl CapturedScope {
    pub(crate) fn runtime(&self) -> &ScopedChatRuntime {
        &self.runtime
    }

    pub(crate) fn coordinate(&self) -> &ScopeCoordinate {
        &self.coordinate
    }

    pub(crate) fn into_runtime(self) -> ScopedChatRuntime {
        self.runtime
    }
}

impl WorkspaceAccess<'_> {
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

    pub(super) async fn ensure_workspace_idle_for_delete_inner(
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_access_errors_keep_canonical_codes() {
        let mismatch = ScopeAccessError::ScopeMismatch {
            workspace_id: "w".to_string(),
            field: "database_id",
        };
        assert!(mismatch.to_string().starts_with("scope_mismatch:"));
        let unavailable = ScopeAccessError::OwnerUnavailable {
            workspace_id: "w".to_string(),
            reason: "not loaded".to_string(),
        };
        assert!(unavailable.to_string().starts_with("owner_unavailable:"));
    }

    #[test]
    fn scope_coordinate_keeps_persistent_coordinate_distinct_from_view_token() {
        let coordinate = ScopeCoordinate {
            workspace_id: "w".to_string(),
            database_id: "db".to_string(),
            product_data_generation: "created-at".to_string(),
        };
        assert_eq!(coordinate.workspace_id, "w");
        assert_eq!(coordinate.database_id, "db");
        assert_ne!(
            coordinate.product_data_generation.as_str(),
            "[\"w\",\"created-at\",1]"
        );
    }
}
