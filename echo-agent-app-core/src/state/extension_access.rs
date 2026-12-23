//! 扩展安装、健康检查和跨运行时发布需要的目标。配置修改由原 ExtensionControlService 负责。

use super::*;

pub struct ExtensionAccess<'a> {
    owner: &'a AppState,
}
impl<'a> ExtensionAccess<'a> {
    pub(super) fn new(state: &'a AppState) -> Self {
        Self { owner: state }
    }

    /// 运行一次 MCP 健康检查，更新 `mcp_health` 状态
    pub async fn run_mcp_health_check(&self) {
        if let Err(error) = self
            .owner
            .extension_control
            .refresh_current_mcp_health(self.owner)
            .await
        {
            tracing::warn!(%error, "MCP health check skipped during extension transition");
        }
    }

    /// Capture the exact runtime and extension authorities for the focused host.
    pub async fn current_extension_control(
        &self,
    ) -> Result<ScopedExtensionControl, ScopedControlError> {
        let _lifecycle = self
            .owner
            .workspace
            .transition
            .try_read()
            .map_err(|_| ScopedControlError::WorkspaceTransition)?;
        let current = self.owner.workspace.current.read().await.clone();
        match current {
            Some(host) => {
                let seed_pool = self.owner.connection.pool.as_ref().ok_or_else(|| {
                    ScopedControlError::Runtime(
                        "workspace extension control requires an AgentPool".to_string(),
                    )
                })?;
                let control_lease = self
                    .owner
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
                    handoffs: Arc::clone(&self.owner.storage.conversation_archive),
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
                    .owner
                    .workspace_access()
                    .current_chat_runtime_inner()
                    .await
                    .map_err(|error| ScopedControlError::Runtime(error.to_string()))?;
                let plugin_runtime = self.owner.plugin_runtime.clone().ok_or_else(|| {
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
            .owner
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
            let current_pool = self.owner.connection.pool.as_ref().ok_or_else(|| {
                ScopedControlError::Runtime("global AgentPool is not initialized".to_string())
            })?;
            if !Arc::ptr_eq(current_pool, &runtime_pool) {
                return Err(ScopedControlError::Runtime(
                    "global extension runtime generation was replaced".to_string(),
                ));
            }
            self.owner.plugin_runtime.clone().ok_or_else(|| {
                ScopedControlError::Runtime(
                    "global plugin runtime service is not initialized".to_string(),
                )
            })?
        } else {
            let controls = self
                .owner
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
        let transition = Arc::clone(&self.owner.workspace.transition)
            .try_read_owned()
            .map_err(|_| ScopedControlError::WorkspaceTransition)?;
        let global_runtime = self.owner.plugin_runtime.clone().ok_or_else(|| {
            ScopedControlError::Runtime("plugin runtime service is not initialized".to_string())
        })?;
        let global_pool = self.owner.connection.pool.clone().ok_or_else(|| {
            ScopedControlError::Runtime("global AgentPool is not initialized".to_string())
        })?;
        let mut targets = vec![ExtensionRuntimeTarget {
            scope: "global".to_string(),
            workspace_generation: "global".to_string(),
            prepared_generation_identity: global_runtime.prepared_generation_identity().await,
            _lifetime: ScopedRuntimeLifetime::Global,
            primary_agent: self.owner.connection.primary_agent(),
            pool: global_pool,
            plugin_runtime: global_runtime,
        }];
        let controls = self
            .owner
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
}
