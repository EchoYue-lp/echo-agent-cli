//! 工作区创建、项目关联、切换和删除。后台结算保留原应用代次，资格与生命周期仍归 WorkspaceState。

use super::*;

pub struct WorkspaceService<'a> {
    owner: &'a Arc<AppState>,
}
impl<'a> WorkspaceService<'a> {
    pub(super) fn new(state: &'a Arc<AppState>) -> Self {
        Self { owner: state }
    }

    /// Reuse the boot owners once the user has prepared an SSH connection.
    /// No deferred store, retry loop, or replacement task owner is introduced.
    pub(super) async fn reconcile_ssh_workspace_after_activation(
        &self,
        workspace_id: &crate::workspace::WorkspaceId,
    ) -> Vec<String> {
        let workspace = match self.owner.workspace.registry.inspect(workspace_id) {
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
        self.owner
            .task_runtime_service()
            .reconcile_workspace_task_scope(workspace.clone(), true, &mut report)
            .await;
        #[cfg(feature = "channels")]
        if self.owner.scheduler.weixin_notifications.is_bound() {
            let notifications = self
                .owner
                .task_runtime_service()
                .recover_weixin_notification_scope(
                    workspace.clone(),
                    self.owner.scheduler.weixin_notifications.clone(),
                    &self.owner.tasks.cancel_token,
                )
                .await;
            report.failed_scopes.extend(notifications.pending);
        }
        let endpoints = self
            .owner
            .agent_directory()
            .discover_workspace_agent_endpoints(&workspace)
            .await;
        if let Err(error) = self
            .owner
            .agent_delivery()
            .recover_agent_endpoint_deliveries(endpoints)
            .await
        {
            report
                .failed_scopes
                .push(format!("workspace Agent deliveries: {error}"));
        }
        report.failed_scopes
    }

    /// Create workspace metadata under the same lifecycle write admission used
    /// by switch and delete. A control lookup can never observe a half-created
    /// registry generation.
    pub async fn create_workspace_owned(
        &self,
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
        &self,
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

    pub(super) async fn create_workspace_inner(
        &self,
        name: String,
        kind: crate::workspace::WorkspaceKind,
        root: Option<std::path::PathBuf>,
        source: Option<crate::workspace::ProjectSource>,
    ) -> anyhow::Result<(Workspace, bool)> {
        let _lifecycle = self.owner.workspace.transition.write().await;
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
            if self.owner.workspace.registry.is_identity_reserved(
                &crate::workspace::WorkspaceId::from_raw(connection_id.clone()),
            )? {
                anyhow::bail!("请使用新项目的独立 SSH 认证连接，不能转移已有工作空间 owner");
            }
            let connection = self
                .owner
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
                self.owner
                    .terminal
                    .reassign_project_ssh_checked(connection_id, &workspace_id, verified_connection)
                    .await
                    .map_err(anyhow::Error::msg)?;
                Some(workspace_id)
            } else {
                None
            };
        let registry = Arc::clone(&self.owner.workspace.registry);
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
            if let Err(error) = self.owner.terminal.close_project_ssh(&owner).await {
                tracing::warn!(%error, "failed project creation retained SSH cleanup obligation");
            }
        }
        result
    }

    pub async fn link_workspace_project_owned(
        &self,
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
        &self,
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

    pub(super) async fn link_workspace_project_inner(
        &self,
        workspace_id: Option<crate::workspace::WorkspaceId>,
        project_root: std::path::PathBuf,
    ) -> anyhow::Result<Workspace> {
        let _lifecycle = self.owner.workspace.transition.write().await;
        let workspace_id = match workspace_id {
            Some(workspace_id) => workspace_id,
            None => self
                .owner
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
        self.owner
            .workspace_access()
            .ensure_workspace_idle_for_delete_inner(&workspace_id)
            .await?;
        let previous_workspace =
            self.owner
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
            .owner
            .workspace
            .current
            .read()
            .await
            .as_ref()
            .is_some_and(|host| host.id() == &workspace_id);
        let had_loaded_runtime = self
            .owner
            .workspace
            .runtimes
            .loaded_host(&workspace_id)
            .await
            .is_some();
        let registry = Arc::clone(&self.owner.workspace.registry);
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
                .owner
                .workspace
                .runtimes
                .shutdown_and_evict_if_idle(&workspace_id)
                .await
            {
                let restore = self.owner.workspace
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
                *self.owner.workspace.current.write().await = None;
            }
        }
        if was_current {
            let receipt = match self.switch_workspace_inner_locked(workspace.clone()).await {
                Ok(receipt) => receipt,
                Err(error) => {
                    let restore = self
                        .owner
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

    /// Sole workspace deletion transaction. Router and delivery admission close
    /// before active delivery drain; only then does deletion take lifecycle
    /// write admission and recheck the complete idle proof.
    pub async fn delete_workspace_owned(
        &self,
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

    pub(super) async fn delete_workspace_inner(
        &self,
        workspace_id: &crate::workspace::WorkspaceId,
    ) -> anyhow::Result<()> {
        let watcher_identity = if self.owner.config_watcher.is_some() {
            let workspace = self.owner.workspace.registry.inspect(workspace_id)?;
            Some(crate::config_watcher::ConfigWatcherWorkspaceIdentity::new(
                workspace.id.to_string(),
                workspace.opaque_product_data_generation(),
            ))
        } else {
            None
        };
        let router_retirement = self
            .owner
            .agent_router
            .begin_workspace_retirement(workspace_id.clone())?;
        let _delivery_retirement = self
            .owner
            .agent_deliveries
            .retire_workspace(workspace_id.clone())
            .await?;
        let _lifecycle = self.owner.workspace.transition.write().await;
        self.owner
            .workspace_access()
            .ensure_workspace_idle_for_delete_inner(workspace_id)
            .await?;
        router_retirement.purge().await?;
        let current = self.owner.workspace.current.read().await.clone();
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
        if let (Some(watcher), Some(identity)) =
            (self.owner.config_watcher.as_ref(), watcher_identity)
            && let Err(error) = watcher.unregister_workspace(identity).await
        {
            tracing::warn!(workspace = %workspace_id, %error, "Failed to unregister deleted workspace from config watcher");
        }
        self.owner
            .workspace
            .runtimes
            .shutdown_and_evict_if_idle(workspace_id)
            .await?;
        self.owner
            .terminal
            .close_project_ssh(workspace_id.as_str())
            .await
            .map_err(anyhow::Error::msg)?;
        if let Some(hook) = self.owner.workspace_delete_hook.as_ref() {
            hook.remove_workspace(workspace_id.as_str()).await?;
        }
        let chat_events = Arc::clone(&self.owner.storage.chat_events);
        let registry = Arc::clone(&self.owner.workspace.registry);
        let workspace_id = workspace_id.clone();
        tokio::task::spawn_blocking(move || {
            chat_events.remove_workspace(workspace_id.as_str())?;
            registry.delete(&workspace_id).map_err(anyhow::Error::msg)
        })
        .await
        .map_err(|error| anyhow::anyhow!("workspace deletion task failed: {error}"))??;
        Ok(())
    }

    /// 切换到指定工作区。
    ///
    /// 这会重新初始化 persistence 和 session manager 以使用工作区路径。
    #[cfg(test)]
    pub(crate) async fn switch_workspace(
        &self,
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
        &self,
        workspace_id: crate::workspace::WorkspaceId,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        self.switch_workspace_registered_with_connection(workspace_id, None, None)
            .await
    }

    pub async fn switch_workspace_registered_with_connection(
        &self,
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
        &self,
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

    pub(super) async fn reconnect_workspace_project_inner(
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

    pub(super) async fn reconnect_workspace_project_with_verifier<F, Fut>(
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
        let _lifecycle = self.owner.workspace.transition.write().await;
        let workspace = self.owner.workspace.registry.inspect(workspace_id)?;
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
        let current = self.owner.terminal.project_ssh(workspace_id.as_str()).ok();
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
            .owner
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
                self.owner
                    .terminal
                    .reconnect_project_ssh_checked(
                        workspace_id.as_str(),
                        connection_id,
                        &previous,
                        &connection,
                    )
                    .await
            }
            None => {
                self.owner
                    .terminal
                    .reassign_project_ssh_checked(connection_id, workspace_id.as_str(), &connection)
                    .await
            }
        }
        .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    pub async fn exit_workspace(&self) -> anyhow::Result<WorkspaceTransitionReceipt> {
        match self
            .run_owned_workspace_transition(WorkspaceTransitionRequest::Exit)
            .await?
        {
            WorkspaceSettlementOutcome::Transition(receipt) => Ok(receipt),
            _ => anyhow::bail!("workspace exit settlement returned an unexpected outcome"),
        }
    }

    pub(super) async fn run_owned_workspace_transition(
        &self,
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
                self.owner.terminal.project_ssh(workspace_id.as_str()).ok()
            }
            _ => None,
        };
        let mut settlement = self.owner.workspace.settlement.lock().await;
        if let Some(previous) = settlement.as_mut() {
            if let Err(error) = await_workspace_settlement(previous).await {
                tracing::warn!(
                    %error,
                    "previous detached workspace transition settled with an error"
                );
            }
            settlement.take();
        }

        let marker = self.owner.workspace.begin_workspace_transition_marker()?;
        let state = Arc::clone(self.owner);
        *settlement = Some(tokio::spawn(async move {
            let _marker = marker;
            match request {
                WorkspaceTransitionRequest::Create {
                    name,
                    kind,
                    root,
                    source,
                } => state
                    .workspace_service()
                    .create_workspace_inner(name, kind, root, source)
                    .await
                    .map(|(workspace, created)| {
                        WorkspaceSettlementOutcome::Created(workspace, created)
                    }),
                #[cfg(test)]
                WorkspaceTransitionRequest::Switch(workspace) => {
                    let receipt = state
                        .workspace_service()
                        .switch_workspace_inner(*workspace)
                        .await?;
                    Ok(WorkspaceSettlementOutcome::Transition(
                        state
                            .workspace_service()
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
                            .workspace_service()
                            .reconnect_workspace_project_inner(
                                &workspace_id,
                                &connection_id,
                                expected_generation.as_deref(),
                                expected_project_connection,
                            )
                            .await?;
                    }
                    let mut receipt = state
                        .workspace_service()
                        .switch_registered_workspace_inner(
                            workspace_id.clone(),
                            expected_generation,
                        )
                        .await?;
                    let recovery_errors = state
                        .workspace_service()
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
                            .workspace_service()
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
                        .workspace_service()
                        .reconnect_workspace_project_inner(
                            &workspace_id,
                            &connection_id,
                            expected_generation.as_deref(),
                            expected_project_connection,
                        )
                        .await?;
                    for error in state
                        .workspace_service()
                        .reconcile_ssh_workspace_after_activation(&workspace_id)
                        .await
                    {
                        tracing::warn!(%workspace_id, %error, "SSH workspace recovery remains pending after reconnect");
                    }
                    Ok(WorkspaceSettlementOutcome::ProjectReconnected)
                }
                WorkspaceTransitionRequest::Exit => state
                    .workspace_service()
                    .exit_workspace_inner()
                    .await
                    .map(WorkspaceSettlementOutcome::Transition),
                WorkspaceTransitionRequest::Delete(workspace_id) => state
                    .workspace_service()
                    .delete_workspace_inner(&workspace_id)
                    .await
                    .map(|()| WorkspaceSettlementOutcome::Deleted),
                WorkspaceTransitionRequest::LinkProject {
                    workspace_id,
                    project_root,
                } => {
                    let workspace = state
                        .workspace_service()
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

    pub(super) async fn reconcile_extension_skills_after_workspace_load(
        &self,
        mut receipt: WorkspaceTransitionReceipt,
    ) -> WorkspaceTransitionReceipt {
        let repair = self
            .owner
            .extension_control
            .reconcile_enabled_skills_on_load(self.owner)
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
        *self.owner.workspace.last_transition.write().await = Some(receipt.clone());
        receipt
    }

    #[cfg(test)]
    pub(super) async fn switch_workspace_inner(
        &self,
        workspace: Workspace,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let _transition = self.owner.workspace.transition.write().await;
        #[cfg(test)]
        {
            let barrier = self
                .owner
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

    pub(super) async fn switch_registered_workspace_inner(
        &self,
        workspace_id: crate::workspace::WorkspaceId,
        expected_generation: Option<String>,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let _transition = self.owner.workspace.transition.write().await;
        // 原transition写锁内先核注册代际，旧Fork不得触碰后继目标或当前投影。
        if let Some(expected) = expected_generation.as_deref() {
            let snapshot = self.owner.workspace.registry.inspect(&workspace_id)?;
            validate_workspace_product_data_generation(Some(&snapshot), expected)?;
        }
        let workspace = self
            .owner
            .workspace
            .registry
            .open(&workspace_id)
            .map_err(anyhow::Error::msg)?;
        if let Some(expected) = expected_generation.as_deref() {
            validate_workspace_product_data_generation(Some(&workspace), expected)?;
        }
        self.switch_workspace_inner_locked(workspace).await
    }

    pub(super) async fn switch_workspace_inner_locked(
        &self,
        workspace: Workspace,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let previous_workspace_id = self
            .owner
            .workspace
            .current
            .read()
            .await
            .as_ref()
            .map(|host| host.id().to_string());
        let host = self.owner.workspace.runtimes.get_or_open(workspace).await?;
        let execution = match self.owner.connection.pool.as_ref() {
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
            let mut binding = self.owner.storage.conversation.write().await;
            *binding = ConversationStorageBinding {
                store: Some(resources.conversation_store()),
                runtime_state: Some(resources.runtime_state_store()),
                deletions: resources.deletion_service(),
            };
        }
        resources.tool_executions().register_artifact_config(
            crate::infra::tool_output_artifact_config(Some(&workspace.root)),
        );
        *self.owner.workspace.current.write().await = Some(host);

        let mut degraded_subsystems = Vec::new();
        if let (Some(watcher), Some(execution)) =
            (self.owner.config_watcher.as_ref(), execution.as_ref())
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
        *self.owner.workspace.last_transition.write().await = Some(receipt.clone());
        tracing::info!(
            workspace = %workspace.id,
            root = %workspace.root.display(),
            "Focused workspace runtime host"
        );
        Ok(receipt)
    }

    /// Exit workspace focus without mutating any loaded execution host.
    pub(super) async fn exit_workspace_inner(&self) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let _transition = self.owner.workspace.transition.write().await;
        self.exit_workspace_inner_locked().await
    }

    pub(super) async fn exit_workspace_inner_locked(
        &self,
    ) -> anyhow::Result<WorkspaceTransitionReceipt> {
        let global_execution_root = self
            .owner
            .workspace
            .global_execution_root
            .canonicalize()
            .map_err(|error| {
                anyhow::anyhow!("Failed to resolve the global working directory: {error}")
            })?;
        let previous_workspace_id = self
            .owner
            .workspace
            .current
            .read()
            .await
            .as_ref()
            .map(|host| host.id().to_string());
        let conversation_id = uuid::Uuid::new_v4().to_string();
        self.owner
            .connection
            .primary_agent()
            .write_async(|agent| {
                Box::pin(async move {
                    agent.reset().await;
                    agent.set_conversation_id(conversation_id);
                })
            })
            .await;

        *self.owner.storage.conversation.write().await =
            self.owner.workspace.global_conversation.clone();
        *self.owner.workspace.current.write().await = None;

        let receipt = WorkspaceTransitionReceipt::committed(
            previous_workspace_id,
            None,
            global_execution_root,
            Vec::new(),
        );
        *self.owner.workspace.last_transition.write().await = Some(receipt.clone());
        tracing::info!("Exited workspace focus; loaded hosts remain available");
        Ok(receipt)
    }
}
