//! 启动恢复、延迟工作区和通知复核。Run 接纳与结算由每个数据库原有的 TaskRunBootReconciler 负责。

use super::*;

pub struct TaskRuntimeService<'a> {
    access: WorkspaceAccess<'a>,
    agent_deliveries: &'a Arc<crate::agent_router::AgentDeliverySupervisor>,
    agent_router: &'a Arc<crate::agent_router::AgentRouter>,
    session: &'a SessionState,
    storage: &'a StorageState,
    tasks: &'a TaskState,
    workspace: &'a WorkspaceState,
    command_cell_runtime:
        &'a Option<Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>>,
}
impl<'a> TaskRuntimeService<'a> {
    pub(super) fn new(state: &'a AppState) -> Self {
        Self {
            access: state.workspace_access(),
            agent_deliveries: &state.agent_deliveries,
            agent_router: &state.agent_router,
            session: &state.session,
            storage: &state.storage,
            tasks: &state.tasks,
            workspace: &state.workspace,
            command_cell_runtime: &state.command_cell_runtime,
        }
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
    pub(super) async fn recover_weixin_notification_scope(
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

    pub(super) async fn reconcile_hitl_scope(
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

    pub(super) async fn reconcile_task_runs_at_boot(&self) -> TaskRunBootReport {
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

        let global_runtime = self.access.global_chat_runtime();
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
                        agent_router: Arc::clone(self.agent_router),
                        agent_deliveries: Arc::clone(self.agent_deliveries),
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

    pub(super) async fn reconcile_workspace_task_scope(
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
                    agent_router: Arc::clone(self.agent_router),
                    agent_deliveries: Arc::clone(self.agent_deliveries),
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

    pub(super) async fn reconcile_task_run_scope(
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
    pub(super) async fn record_unsettled_task_runs(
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

    pub async fn shutdown_command_cells(&self) -> Result<(), String> {
        match self.command_cell_runtime.as_ref() {
            Some(runtime) => runtime.shutdown().await,
            None => Ok(()),
        }
    }
}

impl SchedulerState {
    pub(super) async fn start(
        &mut self,
        schedule_database: echo_agent::sqlite::SqliteDatabase,
        emitter: Arc<crate::webhook::WebhookEmitter>,
    ) -> echo_agent::error::Result<()> {
        if self.runner.is_some() {
            return Ok(());
        }
        // Definition and occurrence rows stay in the global scheduler database.
        // Each occurrence's captured workspace resolves its own TaskRuntime
        // owner when it fires; GUI focus never retargets an admitted task.

        let schedule_store = crate::scheduler::open_business_schedule_store(&schedule_database)
            .map_err(|error| {
                echo_agent::error::ReactError::Other(format!(
                    "open scheduler business store: {error}"
                ))
            })?;
        #[cfg(feature = "channels")]
        let notifications = Some(self.weixin_notifications.clone()
            as Arc<dyn crate::tasks::task_runtime::weixin_delivery::WeixinCronDelivery>);
        #[cfg(not(feature = "channels"))]
        let notifications = None;
        let runner = crate::scheduler::runner::new_scheduler_runner_for_runtime(
            schedule_store,
            self.cancel_token.clone(),
            self.cron_runtime.clone(),
            Some(emitter),
            notifications,
        )
        .await?;
        let runner = Arc::new(runner);
        let handle = runner.clone().spawn();
        *self.handle.get_mut() = Some(handle);
        self.runner = Some(runner);
        tracing::info!("Scheduler runner started");
        Ok(())
    }
}

impl TaskState {
    pub(super) async fn start(
        &mut self,
        connection: &ConnectionState,
        runtime: ScopedChatRuntime,
        _scheduler: &SchedulerState,
        review: Option<Arc<crate::evolution::ReviewIntegration>>,
    ) {
        if self.service.is_some() {
            return;
        }

        let service_result = if let Some(ref pool) = connection.pool {
            crate::tasks::BackgroundTaskService::with_pool(
                pool.clone(),
                self.cancel_token.clone(),
                self.runtime.clone(),
            )
            .await
        } else {
            crate::tasks::BackgroundTaskService::new(
                connection.agent.clone(),
                self.cancel_token.clone(),
                self.runtime.clone(),
            )
            .await
        };

        let service_result =
            service_result.and_then(|service| service.with_runtime_context(Arc::new(runtime)));
        match service_result {
            Ok(service) => {
                #[cfg(feature = "channels")]
                let service = service.with_notifications(_scheduler.weixin_notifications.clone());
                let service = Arc::new(service.with_review_integration(review));
                service.clone().spawn();
                self.service = Some(service);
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
}
