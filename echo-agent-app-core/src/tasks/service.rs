//! Background task trigger adapter backed exclusively by EKO TaskRuntime.
//!
//! GUI/IM/cron后台工作共享轻量TaskRun、原监督者、AgentTurnDriver和SQLite。
//! 主模型安排工作与委派；本适配器不创建或恢复应用DAG。

use std::sync::Arc;

use async_trait::async_trait;
use echo_agent::agent::CancellationToken;
use echo_agent::tasks::progress::TaskProgress;

use super::background::BackgroundTaskKind;
use super::task_runtime::work_arrangement::{WorkArrangementStore, WorkTodo, WorkTodoStatus};
use super::task_runtime::{
    AttendedMode, DomainProfile, RecoveryBlocker, TaskRun, TaskRunBootReconciler, TaskRunStatus,
    TaskRuntimeOperation, TaskRuntimeStore,
};
use crate::agent_handle::AgentHandle;

#[derive(Debug, Clone)]
pub struct BackgroundTaskServiceConfig {
    pub max_concurrent: usize,
    pub reserve_foreground_agents: usize,
    pub composite_parallelism: usize,
}

impl Default for BackgroundTaskServiceConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 1,
            reserve_foreground_agents: 0,
            composite_parallelism: 1,
        }
    }
}

struct PromptRunRequest<'a> {
    prompt: &'a str,
    description: &'a str,
    source: &'a str,
    task_kind: &'a str,
    priority: u8,
    domain_profile: DomainProfile,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct UnifiedTaskInfo {
    pub id: String,
    pub description: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub kind: Option<String>,
    pub source: &'static str,
    pub priority: u8,
}

#[async_trait]
trait TaskAgentProvider: Send + Sync {
    async fn acquire_for_task(
        &self,
        task_key: &str,
        domain_binding: Option<&crate::domain_plugin::DomainBinding>,
        run_projection: Option<
            Arc<super::task_runtime::compact_context::TaskRuntimeProjectionRegistration>,
        >,
    ) -> Result<TaskAgentLease, echo_agent::error::ReactError>;
}

struct TaskAgentLease {
    agent: AgentHandle,
    pool_receipt: Option<crate::agent_pool::OwnedRunPoolReceipt>,
    invocation_resources: Vec<echo_agent::tools::InvocationResourceGuard>,
}

impl TaskAgentLease {
    fn agent(&self) -> AgentHandle {
        self.agent.clone()
    }
}

impl super::task_runtime::store::RunDriverExecutionReceipt for TaskAgentLease {
    fn observe_unsettled(&self, run_id: &str, execution_id: Option<&str>) {
        if let Some(receipt) = self.pool_receipt.as_ref() {
            super::task_runtime::store::RunDriverExecutionReceipt::observe_unsettled(
                receipt,
                run_id,
                execution_id,
            );
        }
    }
    fn release(mut self: Box<Self>) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(async move {
            if let Some(receipt) = self.pool_receipt.take() {
                super::task_runtime::store::RunDriverExecutionReceipt::release(Box::new(receipt))
                    .await;
            }
        })
    }
}

struct SingleAgentTaskProvider {
    agent: AgentHandle,
}

#[async_trait]
impl TaskAgentProvider for SingleAgentTaskProvider {
    async fn acquire_for_task(
        &self,
        _task_key: &str,
        domain_binding: Option<&crate::domain_plugin::DomainBinding>,
        _run_projection: Option<
            Arc<super::task_runtime::compact_context::TaskRuntimeProjectionRegistration>,
        >,
    ) -> Result<TaskAgentLease, echo_agent::error::ReactError> {
        if domain_binding.is_some() {
            return Err(echo_agent::error::ReactError::Other(
                "domain execution requires the original pooled plugin generation".to_string(),
            ));
        }
        Ok(TaskAgentLease {
            agent: self.agent.clone(),
            pool_receipt: None,
            invocation_resources: Vec::new(),
        })
    }
}

struct PoolTaskAgentProvider {
    pool: Arc<crate::agent_pool::AgentPool>,
}

#[async_trait]
impl TaskAgentProvider for PoolTaskAgentProvider {
    async fn acquire_for_task(
        &self,
        task_key: &str,
        domain_binding: Option<&crate::domain_plugin::DomainBinding>,
        run_projection: Option<
            Arc<super::task_runtime::compact_context::TaskRuntimeProjectionRegistration>,
        >,
    ) -> Result<TaskAgentLease, echo_agent::error::ReactError> {
        let key = format!("__task__:{task_key}");
        let pool_execution = self.pool.acquire(&key).await.map_err(|error| {
            echo_agent::error::ReactError::Other(format!("Failed to acquire task agent: {error}"))
        })?;
        if let Some(binding) = domain_binding {
            self.pool
                .verify_domain_binding(&pool_execution, binding)
                .await
                .map_err(echo_agent::error::ReactError::Other)?;
        }
        let invocation_resources = match domain_binding {
            Some(binding) => vec![
                pool_execution
                    .domain_resource_guard(task_key, binding, run_projection)
                    .map_err(echo_agent::error::ReactError::Other)?,
            ],
            None => Vec::new(),
        };
        let agent = pool_execution.agent();
        let pool_receipt = self.pool.retain_for_supervised_run(key, pool_execution);
        Ok(TaskAgentLease {
            agent,
            pool_receipt: Some(pool_receipt),
            invocation_resources,
        })
    }
}

pub struct BackgroundTaskService {
    cancel: CancellationToken,
    config: BackgroundTaskServiceConfig,
    task_runtime_store: Arc<TaskRuntimeStore>,
    agent_provider: Arc<dyn TaskAgentProvider>,
    run_semaphore: Arc<tokio::sync::Semaphore>,
    review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
    boot_reconciler: Arc<TaskRunBootReconciler>,
    #[cfg(feature = "channels")]
    notifications: Option<Arc<crate::weixin_cron::WeixinCronBinding>>,
    captured_runtime: Option<Arc<crate::state::ScopedChatRuntime>>,
}

impl BackgroundTaskService {
    pub async fn new(
        agent: AgentHandle,
        cancel: CancellationToken,
        task_runtime_store: Option<Arc<TaskRuntimeStore>>,
    ) -> anyhow::Result<Self> {
        Self::with_agent_provider(
            Arc::new(SingleAgentTaskProvider { agent }),
            BackgroundTaskServiceConfig::default(),
            cancel,
            task_runtime_store,
        )
    }

    pub async fn with_pool(
        pool: Arc<crate::agent_pool::AgentPool>,
        cancel: CancellationToken,
        task_runtime_store: Option<Arc<TaskRuntimeStore>>,
    ) -> anyhow::Result<Self> {
        let config = BackgroundTaskServiceConfig {
            max_concurrent: pool.background_task_concurrency(),
            reserve_foreground_agents: pool.foreground_agent_reserve(),
            composite_parallelism: pool.composite_parallelism(),
        };
        Self::with_agent_provider(
            Arc::new(PoolTaskAgentProvider { pool }),
            config,
            cancel,
            task_runtime_store,
        )
    }

    fn with_agent_provider(
        agent_provider: Arc<dyn TaskAgentProvider>,
        config: BackgroundTaskServiceConfig,
        cancel: CancellationToken,
        task_runtime_store: Option<Arc<TaskRuntimeStore>>,
    ) -> anyhow::Result<Self> {
        let task_runtime_store = task_runtime_store
            .ok_or_else(|| anyhow::anyhow!("TaskRuntimeStore is required for background tasks"))?;
        let boot_reconciler = TaskRunBootReconciler::for_store(&task_runtime_store);
        Ok(Self {
            cancel,
            run_semaphore: Arc::new(tokio::sync::Semaphore::new(config.max_concurrent.max(1))),
            config,
            task_runtime_store,
            agent_provider,
            review_integration: None,
            boot_reconciler,
            #[cfg(feature = "channels")]
            notifications: None,
            captured_runtime: None,
        })
    }

    #[cfg(feature = "channels")]
    pub(crate) fn with_notifications(
        mut self,
        notifier: Arc<crate::weixin_cron::WeixinCronBinding>,
    ) -> Self {
        self.notifications = Some(notifier);
        self
    }

    pub fn with_runtime_context(
        mut self,
        runtime: Arc<crate::state::ScopedChatRuntime>,
    ) -> anyhow::Result<Self> {
        let database = self.task_runtime_store.sqlite_database().ok_or_else(|| {
            anyhow::anyhow!("captured background execution requires its original SQLite task owner")
        })?;
        anyhow::ensure!(
            database.same_owner(&runtime.business_database()),
            "background execution and task storage have different original SQLite owners"
        );
        self.captured_runtime = Some(runtime);
        Ok(self)
    }

    pub fn with_review_integration(
        mut self,
        review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
    ) -> Self {
        self.review_integration = review_integration;
        self
    }

    pub async fn submit(
        &self,
        kind: BackgroundTaskKind,
        description: &str,
        submitted_via: Option<String>,
    ) -> anyhow::Result<String> {
        self.submit_with_options(kind, description, submitted_via, None)
            .await
    }

    pub async fn submit_with_options(
        &self,
        kind: BackgroundTaskKind,
        description: &str,
        submitted_via: Option<String>,
        priority: Option<u8>,
    ) -> anyhow::Result<String> {
        let domain_profile = kind.domain_profile();
        let prompt = kind.to_prompt();
        let task_kind = kind.tag();
        let source = submitted_via.unwrap_or_else(|| "background".to_string());
        self.submit_prompt_run(PromptRunRequest {
            prompt: &prompt,
            description,
            source: &source,
            task_kind: &task_kind,
            priority: priority.unwrap_or(5),
            domain_profile,
        })
        .await
    }

    pub async fn submit_run(
        &self,
        prompt: &str,
        description: &str,
        source_kind: &str,
        source_id: &str,
    ) -> anyhow::Result<String> {
        let task_kind = format!("bg:kind:{source_kind}_agent_chat");
        self.submit_prompt_run(PromptRunRequest {
            prompt,
            description,
            source: source_id,
            task_kind: &task_kind,
            priority: 5,
            domain_profile: DomainProfile::General,
        })
        .await
    }

    async fn submit_prompt_run(&self, request: PromptRunRequest<'_>) -> anyhow::Result<String> {
        let run_id = uuid::Uuid::new_v4().to_string();
        let cancel = self.cancel.child_token();
        let admission = self
            .task_runtime_store
            .reserve_run_driver_admission(run_id.clone(), cancel.clone())?;
        let generation_lease = self
            .task_runtime_store
            .lease_active_workspace_generation()?;
        let registration = self
            .task_runtime_store
            .register_observed_run_driver::<()>(admission, generation_lease)?;
        let conversation_id = format!("background:{}:{}", request.source, uuid::Uuid::new_v4());
        let goal = if request.description.trim().is_empty() {
            request.prompt
        } else {
            request.description
        };
        let workspace = self.task_runtime_store.active_workspace_id();
        #[cfg(feature = "channels")]
        let notification = match &self.notifications {
            Some(binding) => binding.freeze_background(&run_id, &workspace).await,
            None => None,
        };
        #[cfg(not(feature = "channels"))]
        let notification: Option<
            super::task_runtime::weixin_delivery::WeixinDeliveryTarget,
        > = None;
        let preparation_run_id = run_id.clone();
        let preparation_conversation_id = conversation_id.clone();
        let preparation_goal = goal.to_string();
        let preparation_kind = request.task_kind.to_string();
        let preparation_source = request.source.to_string();
        let preparation_prompt = request.prompt.to_string();
        let preparation_domain_profile = request.domain_profile;
        let preparation_priority = request.priority;
        let preparation_store = self.task_runtime_store.clone();
        let registration = TaskRuntimeOperation::new(self.task_runtime_store.clone())
            .run_owned("prepare background TaskRun", move || {
                let mut registration = registration;
                registration.mark_preparation_started();
                if let Err(error) = preparation_store
                    .create_run_with_profile_and_notification_result(
                        &preparation_run_id,
                        &workspace,
                        &preparation_conversation_id,
                        "",
                        preparation_domain_profile,
                        &preparation_goal,
                        &preparation_kind,
                        AttendedMode::Unattended,
                        super::task_runtime::TaskRunExecutionProfile::long_running(),
                        notification.as_ref(),
                        None,
                    )
                {
                    registration.fail_preparation(error.to_string());
                    return Err(error);
                }
                if let Err(error) = preparation_store.configure_run_continuation(
                    &preparation_run_id,
                    true,
                    false,
                    None,
                    None,
                ) {
                    registration.fail_preparation(error.to_string());
                    return Err(error);
                }
                if let Err(error) = preparation_store.record_trigger_metadata(
                    &preparation_run_id,
                    &preparation_source,
                    &preparation_kind,
                    &preparation_prompt,
                    preparation_priority,
                ) {
                    registration.fail_preparation(error.to_string());
                    return Err(error);
                }
                Ok(registration)
            })
            .await?;
        self.start_run_driver(
            run_id.clone(),
            request.prompt.to_string(),
            registration,
            cancel,
        )?;
        Ok(run_id)
    }

    fn start_run_driver(
        &self,
        run_id: String,
        prompt: String,
        registration: super::task_runtime::store::RegisteredRunDriver<
            (),
            super::task_runtime::store::RunDriverFailure,
        >,
        cancel: echo_agent::agent::CancellationToken,
    ) -> anyhow::Result<()> {
        let store = self.task_runtime_store.clone();
        let agent_provider = self.agent_provider.clone();
        let review_integration = self.review_integration.clone();
        #[cfg(feature = "channels")]
        let notifications = self.notifications.clone();
        let captured_runtime = self.captured_runtime.clone();
        let run_semaphore = self.run_semaphore.clone();
        let result_waiter = registration.start(move |receipt_owner| {
            drive_background_run(
                store,
                agent_provider,
                review_integration,
                run_semaphore,
                run_id,
                prompt,
                cancel,
                receipt_owner,
                #[cfg(feature = "channels")]
                notifications,
                captured_runtime,
            )
        });
        drop(result_waiter);
        Ok(())
    }

    pub async fn cancel(&self, id: &str) -> bool {
        let run_id = id.to_string();
        TaskRuntimeOperation::new(self.task_runtime_store.clone())
            .run_store("cancel background TaskRun", move |store| {
                store.request_cancel(&run_id)
            })
            .await
            .is_ok_and(|cancelled| cancelled)
    }

    pub async fn pause(&self, id: &str) -> anyhow::Result<bool> {
        let run_id = id.to_string();
        TaskRuntimeOperation::new(self.task_runtime_store.clone())
            .run_store("pause background TaskRun", move |store| {
                store.request_pause(&run_id)
            })
            .await
            .map_err(Into::into)
    }

    pub async fn resume(&self, id: &str) -> anyhow::Result<()> {
        let cancel = self.cancel.child_token();
        let admission = self
            .task_runtime_store
            .reserve_run_driver_admission(id.to_string(), cancel.clone())?;
        let generation_lease = self
            .task_runtime_store
            .lease_active_workspace_generation()?;
        let registration = self
            .task_runtime_store
            .register_observed_run_driver::<()>(admission, generation_lease)?;
        let run_id = id.to_string();
        let store = self.task_runtime_store.clone();
        let agent_provider = self.agent_provider.clone();
        let review_integration = self.review_integration.clone();
        #[cfg(feature = "channels")]
        let notifications = self.notifications.clone();
        let captured_runtime = self.captured_runtime.clone();
        let run_semaphore = self.run_semaphore.clone();
        TaskRuntimeOperation::new(store.clone())
            .run_owned("prepare exact background resume", move || {
                let mut registration = registration;
                let snapshot = store
                    .get_run_state(&run_id)?
                    .ok_or_else(|| super::task_runtime::StoreError::RunNotFound(run_id.clone()))?;
                if !snapshot.run.conversation_id.starts_with("background:") {
                    let error = super::task_runtime::StoreError::InvalidPlan(format!(
                        "task run is not owned by the background service: {run_id}"
                    ));
                    registration.reject(error.to_string());
                    return Err(error);
                }
                let metadata = trigger_metadata(&store, &run_id);
                let prompt = metadata.prompt.unwrap_or_else(|| snapshot.run.goal.clone());
                let expected =
                    crate::tasks::task_runtime::TaskRunResumeIdentity::capture(&snapshot);
                if let Err(error) = store.resume_task_run_expected(&expected) {
                    let detail = error.to_string();
                    if matches!(
                        error,
                        super::task_runtime::StoreError::ResumeOutcomeUnknown { .. }
                    ) {
                        registration.fail_preparation(detail);
                    } else {
                        registration.reject(detail);
                    }
                    return Err(error);
                }
                registration.mark_preparation_started();
                let result_waiter = registration.start(move |receipt_owner| {
                    drive_background_run(
                        store,
                        agent_provider,
                        review_integration,
                        run_semaphore,
                        run_id,
                        prompt,
                        cancel,
                        receipt_owner,
                        #[cfg(feature = "channels")]
                        notifications,
                        captured_runtime,
                    )
                });
                drop(result_waiter);
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn recovery_blockers(&self, id: &str) -> anyhow::Result<Vec<RecoveryBlocker>> {
        let run_id = id.to_string();
        TaskRuntimeOperation::new(self.task_runtime_store.clone())
            .run_store("load background recovery blockers", move |store| {
                store.list_recovery_blockers(&run_id)
            })
            .await
            .map_err(Into::into)
    }

    pub async fn list_unified(&self, status_filter: Option<&str>) -> Vec<UnifiedTaskInfo> {
        let status_filter = status_filter.map(str::to_string);
        TaskRuntimeOperation::new(self.task_runtime_store.clone())
            .run_store("list background TaskRuns", move |store| {
                store.list_runs_in(&all_run_statuses()).map(|runs| {
                    runs.into_iter()
                        .filter(|run| run.conversation_id.starts_with("background:"))
                        .map(|run| run_to_unified(&store, &run))
                        .filter(|task| {
                            status_filter
                                .as_deref()
                                .is_none_or(|status| task.status == status)
                        })
                        .collect()
                })
            })
            .await
            .unwrap_or_default()
    }

    pub async fn get_unified(&self, id: &str) -> Option<UnifiedTaskInfo> {
        let run_id = id.to_string();
        TaskRuntimeOperation::new(self.task_runtime_store.clone())
            .run_store("load background TaskRun", move |store| {
                store.get_run(&run_id).map(|run| {
                    run.filter(|run| run.conversation_id.starts_with("background:"))
                        .map(|run| run_to_unified(&store, &run))
                })
            })
            .await
            .ok()
            .flatten()
    }

    pub fn workspace_id(&self) -> String {
        self.task_runtime_store.active_workspace_id()
    }

    pub async fn list_task_todos(&self, run_id: &str) -> anyhow::Result<Vec<WorkTodo>> {
        let runtime = self.task_runtime_store.clone();
        let run_id = run_id.to_owned();
        TaskRuntimeOperation::new(runtime.clone())
            .run_store("list ordinary background work", move |_| {
                let database = runtime.sqlite_database().ok_or_else(|| {
                    super::task_runtime::StoreError::InvalidPlan(
                        "original work owner unavailable".into(),
                    )
                })?;
                let work = WorkArrangementStore::bind(
                    runtime,
                    &run_id,
                    database.product_data_generation(),
                )
                .map_err(|error| super::task_runtime::StoreError::InvalidPlan(error.to_string()))?;
                let mut items = Vec::new();
                let mut after = None;
                loop {
                    let page = work.list(after.as_deref(), 256).map_err(|error| {
                        super::task_runtime::StoreError::InvalidPlan(error.to_string())
                    })?;
                    items.extend(page.items);
                    match page.next_after_id {
                        Some(next) => after = Some(next),
                        None => break,
                    }
                }
                Ok(items)
            })
            .await
            .map_err(Into::into)
    }

    /// Reconcile startup records without restarting an old background future.
    /// Explicit live pause/resume still uses `resume`; interrupted work needs a
    /// fresh Run chosen from its saved results, not automatic prompt replay.
    pub async fn resume_pending(&self) -> anyhow::Result<usize> {
        self.boot_reconciler
            .recover_once()
            .await
            .map_err(anyhow::Error::msg)
    }

    pub fn spawn(self: Arc<Self>) {
        tokio::spawn(async move {
            match self.resume_pending().await {
                Ok(count) if count > 0 => {
                    tracing::info!(count, "interrupted abandoned background TaskRuntime runs")
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "background run recovery failed"),
            }
        });
    }

    pub async fn get_progress(&self, run_id: &str) -> Option<TaskProgress> {
        let todos = self.list_task_todos(run_id).await.ok()?;
        let id = run_id.to_owned();
        TaskRuntimeOperation::new(self.task_runtime_store.clone())
            .run_store("load background TaskRun progress", move |store| {
                Ok(store
                    .get_run(&id)?
                    .map(|run| task_progress(&id, run, todos)))
            })
            .await
            .ok()
            .flatten()
    }

    pub fn config(&self) -> &BackgroundTaskServiceConfig {
        &self.config
    }
}

fn task_progress(run_id: &str, run: TaskRun, todos: Vec<WorkTodo>) -> TaskProgress {
    let total = todos.len();
    let completed = todos
        .iter()
        .filter(|todo| matches!(todo.item.status, WorkTodoStatus::Completed))
        .count();
    let percentage = if total == 0 {
        if run.status == TaskRunStatus::Completed {
            100.0
        } else {
            0.0
        }
    } else {
        (completed as f64 / total as f64) * 100.0
    };
    TaskProgress {
        task_id: run_id.to_string(),
        percentage,
        current_phase: run_status_string(run.status).to_string(),
        phase_index: completed.min(total),
        total_phases: total,
        message: todos
            .iter()
            .find(|todo| todo.item.status == WorkTodoStatus::InProgress)
            .map(|todo| todo.item.content.clone()),
        eta_secs: None,
        updated_at: run.updated_at,
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_background_run(
    store: Arc<TaskRuntimeStore>,
    agent_provider: Arc<dyn TaskAgentProvider>,
    review_integration: Option<Arc<crate::evolution::ReviewIntegration>>,
    run_semaphore: Arc<tokio::sync::Semaphore>,
    run_id: String,
    prompt: String,
    cancel: CancellationToken,
    mut receipt_owner: super::task_runtime::store::RunDriverReceiptOwner,
    #[cfg(feature = "channels")] notifications: Option<Arc<crate::weixin_cron::WeixinCronBinding>>,
    captured_runtime: Option<Arc<crate::state::ScopedChatRuntime>>,
) -> Result<(), super::task_runtime::store::RunDriverFailure> {
    if let Some(runtime) = captured_runtime.as_ref() {
        receipt_owner.retain(runtime.as_ref().clone())?;
    }
    let blocking = TaskRuntimeOperation::new(store.clone());
    if cancel.is_cancelled() {
        let failure_run_id = run_id.clone();
        let failure_store = store.clone();
        blocking
            .run_owned("settle cancelled background run", move || {
                finish_pre_execution_failure(&failure_store, &failure_run_id, "run cancelled", true)
                    .map_err(super::task_runtime::StoreError::InvalidPlan)
            })
            .await
            .map_err(|settlement| settlement.to_string())?;
        return Ok(());
    }
    let _run_permit = tokio::select! {
        _ = cancel.cancelled() => {
            let failure_run_id = run_id.clone();
            let failure_store = store.clone();
            blocking
                .run_owned("settle cancelled background admission", move || {
                    finish_pre_execution_failure(&failure_store, &failure_run_id, "run cancelled", true)
                        .map_err(super::task_runtime::StoreError::InvalidPlan)
                })
                .await
                .map_err(|settlement| settlement.to_string())?;
            return Ok(());
        }
        permit = run_semaphore.acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(error) => {
                let message = format!("background concurrency closed: {error}");
                let failure_run_id = run_id.clone();
                let failure_store = store.clone();
                let failure = message.clone();
                blocking
                    .run_owned("settle background admission failure", move || {
                        finish_pre_execution_failure(&failure_store, &failure_run_id, &failure, false)
                            .map_err(super::task_runtime::StoreError::InvalidPlan)
                    })
                    .await
                    .map_err(|settlement| settlement.to_string())?;
                return Err(message.into());
            }
        }
    };
    let transition_run_id = run_id.clone();
    let transition = blocking
        .run_store("start background TaskRun", move |store| {
            transition_to_running(&store, &transition_run_id)
                .map_err(super::task_runtime::StoreError::InvalidPlan)
        })
        .await;
    if let Err(error) = transition {
        let message = error.to_string();
        let failure_run_id = run_id.clone();
        let failure_store = store.clone();
        let failure = message.clone();
        blocking
            .run_owned("settle background start failure", move || {
                finish_pre_execution_failure(&failure_store, &failure_run_id, &failure, false)
                    .map_err(super::task_runtime::StoreError::InvalidPlan)
            })
            .await
            .map_err(|settlement| settlement.to_string())?;
        return Err(message.into());
    }
    let memory_generation = review_integration
        .as_ref()
        .map(|integration| integration.lease_generation())
        .transpose()
        .map_err(|error| format!("memory generation unavailable: {error}"))?;
    if let Some(generation) = memory_generation.as_ref() {
        receipt_owner.retain(generation.clone())?;
    }
    let layer_manager = memory_generation
        .as_ref()
        .map(crate::evolution::ReviewGenerationLease::layer_manager)
        .transpose()
        .map_err(|error| format!("memory layer unavailable: {error}"))?;
    let domain_run_id = run_id.clone();
    let domain_state = blocking
        .run_store("load original background domain binding", move |store| {
            store
                .get_run_state(&domain_run_id)?
                .ok_or(super::task_runtime::StoreError::RunNotFound(domain_run_id))
        })
        .await
        .map_err(|error| error.to_string())?;
    let run_projection = if domain_state.domain_binding.is_some() {
        Some(Arc::new(
            super::task_runtime::compact_context::task_runtime_projection_registry()
                .retain_for_invocation(&run_id, store.clone())?,
        ))
    } else {
        None
    };
    let acquisition = if domain_state.domain_binding.is_none()
        && domain_state.run.domain_profile != super::task_runtime::DomainProfile::General
    {
        Err(echo_agent::error::ReactError::Other("historical professional TaskRun has no trusted plugin binding; create a new domain-bound task".to_string()))
    } else {
        agent_provider
            .acquire_for_task(
                &run_id,
                domain_state.domain_binding.as_ref(),
                run_projection,
            )
            .await
    };
    let mut lease = match acquisition {
        Ok(lease) => lease,
        Err(error) => {
            let message = format!("acquire agent: {error}");
            let failure_run_id = run_id.clone();
            let failure_store = store.clone();
            let failure = message.clone();
            blocking
                .run_owned("settle background agent acquisition", move || {
                    finish_running_failure(&failure_store, &failure_run_id, &failure)
                        .map_err(super::task_runtime::StoreError::InvalidPlan)
                })
                .await
                .map_err(|settlement| settlement.to_string())?;
            return Err(message.into());
        }
    };
    let agent = lease.agent();
    let invocation_resources = std::mem::take(&mut lease.invocation_resources);
    receipt_owner.retain(lease)?;
    if let Some(manager) = layer_manager.as_ref() {
        let manager = manager.clone();
        agent
            .write(|value| value.install_memory_layer_manager(manager))
            .await
            .map_err(|error| error.to_string())?;
    }
    let result = super::task_runtime::executor::drive_agent_run_with_resources(
        store.clone(),
        agent,
        &run_id,
        "background",
        &run_id,
        &prompt,
        cancel,
        None,
        None,
        invocation_resources,
        captured_runtime,
        None,
    )
    .await;
    if let Err(error) = result {
        if matches!(
            &error,
            super::task_runtime::executor::ExecError::Framework(
                echo_agent::error::ReactError::ExecutionNotSettled { .. }
            )
        ) {
            return Err(error.into());
        }
        let message = error.to_string();
        let status_run_id = run_id.clone();
        let status = blocking
            .run_store("read background run after turn settlement", move |store| {
                Ok(store.get_run(&status_run_id)?.map(|run| run.status))
            })
            .await
            .map_err(|settlement| settlement.to_string())?;
        // A claimed turn has already gone through turn_lifecycle before this
        // error returns; never overwrite a recorded pause/terminal with a
        // second Failed write. Only pre-turn admission failures remain Running.
        if status != Some(TaskRunStatus::Running) {
            return Err(message.into());
        }
        let failure_run_id = run_id.clone();
        let failure_store = store;
        let failure = message.clone();
        blocking
            .run_owned("settle background execution failure", move || {
                finish_running_failure(&failure_store, &failure_run_id, &failure)
                    .map_err(super::task_runtime::StoreError::InvalidPlan)
            })
            .await
            .map_err(|settlement| settlement.to_string())?;
        return Err(message.into());
    }
    #[cfg(feature = "channels")]
    if let Some(sender) = notifications {
        let id = run_id.clone();
        let eligible = blocking
            .run_store("read background notification", move |store| {
                Ok(store
                    .get_run(&id)?
                    .is_some_and(|r| r.status == TaskRunStatus::Completed)
                    && store
                        .frozen_weixin_notification(&id)?
                        .is_some_and(|target| target.wecom.is_some()))
            })
            .await;
        match eligible {
            Ok(true) => {
                if let Err(error) = store
                    .deliver_frozen_completion(run_id, None, sender.as_ref())
                    .await
                {
                    tracing::warn!(%error,"后台任务已完成，企业微信通知待核对");
                }
            }
            Err(error) => tracing::warn!(%error,"无法读取后台任务通知目标"),
            Ok(false) => {}
        }
    }
    Ok(())
}

#[derive(Default)]
struct TriggerMetadata {
    kind: Option<String>,
    prompt: Option<String>,
    priority: u8,
}

fn trigger_metadata(store: &TaskRuntimeStore, run_id: &str) -> TriggerMetadata {
    let Ok(events) = store.list_events(run_id, 0) else {
        return TriggerMetadata::default();
    };
    events
        .iter()
        .rev()
        .find(|event| {
            event.payload.get("kind").and_then(|value| value.as_str()) == Some("trigger_metadata")
        })
        .map(|event| TriggerMetadata {
            kind: event
                .payload
                .get("task_kind")
                .and_then(|value| value.as_str())
                .map(str::to_string),
            prompt: event
                .payload
                .get("prompt")
                .and_then(|value| value.as_str())
                .map(str::to_string),
            priority: event
                .payload
                .get("priority")
                .and_then(|value| value.as_u64())
                .and_then(|value| u8::try_from(value).ok())
                .unwrap_or(5)
                .min(10),
        })
        .unwrap_or_default()
}

fn run_to_unified(store: &TaskRuntimeStore, run: &TaskRun) -> UnifiedTaskInfo {
    let metadata = trigger_metadata(store, &run.run_id);
    let direct = store.direct_run_result(&run.run_id).ok().flatten();
    let result = direct
        .as_ref()
        .and_then(|result| result.final_answer.clone());
    let error = (run.status == TaskRunStatus::Failed)
        .then(|| {
            store.list_events(&run.run_id, 0).ok().and_then(|events| {
                events
                    .into_iter()
                    .rev()
                    .find(|event| {
                        event.event_type == super::task_runtime::RuntimeEventKind::RunFailed
                    })
                    .and_then(|event| {
                        event
                            .payload
                            .get("error")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
            })
        })
        .flatten();
    UnifiedTaskInfo {
        id: run.run_id.clone(),
        description: run.goal.clone(),
        status: run_status_string(run.status).to_string(),
        created_at: echo_agent::utils::time::to_local(run.created_at).to_rfc3339(),
        updated_at: echo_agent::utils::time::to_local(run.updated_at).to_rfc3339(),
        result,
        error,
        kind: metadata.kind.or_else(|| Some(run.route.clone())),
        source: "run",
        priority: if metadata.priority == 0 {
            5
        } else {
            metadata.priority
        },
    }
}

fn run_status_string(status: TaskRunStatus) -> &'static str {
    match status {
        TaskRunStatus::Pending => "pending",
        TaskRunStatus::Running => "in_progress",
        TaskRunStatus::Paused => "paused",
        TaskRunStatus::Cancelled => "cancelled",
        TaskRunStatus::Failed => "failed",
        TaskRunStatus::Completed => "completed",
        TaskRunStatus::Interrupted => "interrupted",
    }
}

fn all_run_statuses() -> [TaskRunStatus; 7] {
    [
        TaskRunStatus::Pending,
        TaskRunStatus::Running,
        TaskRunStatus::Paused,
        TaskRunStatus::Cancelled,
        TaskRunStatus::Failed,
        TaskRunStatus::Completed,
        TaskRunStatus::Interrupted,
    ]
}

fn transition_to_running(store: &TaskRuntimeStore, run_id: &str) -> Result<(), String> {
    let run = store
        .get_run(run_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("run not found: {run_id}"))?;
    match run.status {
        TaskRunStatus::Pending => store
            .transition_run(run_id, TaskRunStatus::Running)
            .map(|_| ())
            .map_err(|error| error.to_string()),
        TaskRunStatus::Running => Ok(()),
        TaskRunStatus::Paused
        | TaskRunStatus::Failed
        | TaskRunStatus::Cancelled
        | TaskRunStatus::Completed
        | TaskRunStatus::Interrupted => {
            Err(format!("run {run_id} is already {}", run.status.as_str()))
        }
    }
}

fn finish_pre_execution_failure(
    store: &TaskRuntimeStore,
    run_id: &str,
    error: &str,
    cancelled: bool,
) -> Result<(), String> {
    let target = if cancelled {
        TaskRunStatus::Cancelled
    } else {
        TaskRunStatus::Failed
    };
    store
        .finalize_run(run_id, target, Some(error))
        .map(|_| ())
        .map_err(|settlement_error| settlement_error.to_string())
}

fn finish_running_failure(
    store: &TaskRuntimeStore,
    run_id: &str,
    error: &str,
) -> Result<(), String> {
    store
        .finalize_run(run_id, TaskRunStatus::Failed, Some(error))
        .map(|_| ())
        .map_err(|settlement_error| settlement_error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_agent() -> Result<AgentHandle, String> {
        let llm = Arc::new(
            echo_agent::testing::MockLlmClient::new()
                .with_model_name("test-model")
                .with_response("done"),
        );
        echo_agent::agent::ReactAgentBuilder::new()
            .model("test-model")
            .llm_client(llm)
            .build()
            .map(AgentHandle::new)
            .map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn pipeline_submission_creates_only_task_runtime_run() -> Result<(), String> {
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let _resource_scope = store.test_resource_scope();
        let service = BackgroundTaskService::new(
            test_agent()?,
            CancellationToken::new(),
            Some(store.clone()),
        )
        .await
        .map_err(|error| error.to_string())?;
        let run_id = service
            .submit(
                BackgroundTaskKind::Research {
                    topic: "runtime".to_string(),
                    max_papers: 2,
                    output_format: Default::default(),
                },
                "research runtime",
                Some("test".to_string()),
            )
            .await
            .map_err(|error| error.to_string())?;
        let run = store
            .get_run(&run_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "run missing".to_string())?;
        assert!(run.conversation_id.starts_with("background:"));
        assert_eq!(run.route, "bg:kind:research");
        let continuation = store
            .get_run_state(&run_id)
            .map_err(|error| error.to_string())?
            .and_then(|snapshot| snapshot.continuation)
            .ok_or_else(|| "background continuation policy missing".to_string())?;
        assert!(continuation.enabled);
        Ok(())
    }

    #[tokio::test]
    async fn startup_interrupts_old_background_run_without_replaying_prompt() -> Result<(), String>
    {
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let _resource_scope = store.test_resource_scope();
        store
            .create_run(
                "run",
                &store.active_workspace_id(),
                "background:test:run",
                "root",
                DomainProfile::General,
                "old prompt must not be replayed",
                "bg:kind:test",
                AttendedMode::Unattended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("run", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .configure_run_continuation("run", true, true, None, None)
            .map_err(|error| error.to_string())?;
        // Live pause/resume still belongs to this execution before owner loss.
        store
            .transition_run("run", TaskRunStatus::Paused)
            .map_err(|error| error.to_string())?;
        store
            .resume_task_run("run")
            .map_err(|error| error.to_string())?;
        let service = BackgroundTaskService::new(
            test_agent()?,
            CancellationToken::new(),
            Some(store.clone()),
        )
        .await
        .map_err(|error| error.to_string())?;
        assert_eq!(
            service
                .resume_pending()
                .await
                .map_err(|error| error.to_string())?,
            1
        );
        assert_eq!(
            store
                .get_run("run")
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Interrupted)
        );
        assert!(!store.is_run_active("run"));
        assert!(
            !store
                .get_run_state("run")
                .map_err(|error| error.to_string())?
                .and_then(|state| state.continuation)
                .is_some_and(|state| state.active_turn.is_some())
        );
        assert!(
            service.resume("run").await.is_err(),
            "an interrupted original future cannot be resumed"
        );
        store
            .shutdown_run_drivers()
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod ordinary_progress_tests {
    use super::super::task_runtime::work_arrangement::WorkTodoInput;
    use super::*;

    #[tokio::test]
    async fn todo_progress_does_not_create_execution_success_or_run_completion()
    -> anyhow::Result<()> {
        let store = Arc::new(TaskRuntimeStore::new_in_memory()?);
        let _scope = store.test_resource_scope();
        let workspace = store.active_workspace_id();
        store.create_run(
            "progress-run",
            &workspace,
            "background:progress",
            "root",
            DomainProfile::General,
            "必须真实完成",
            "background",
            AttendedMode::Unattended,
        )?;
        let db = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("original database absent"))?;
        let work = WorkArrangementStore::bind(
            store.clone(),
            "progress-run",
            db.product_data_generation(),
        )?;
        work.update(
            WorkTodoInput {
                todo_id: "one".into(),
                content: "主模型安排".into(),
                status: WorkTodoStatus::Completed,
            },
            0,
        )?;
        let run = store
            .get_run("progress-run")?
            .ok_or_else(|| anyhow::anyhow!("run absent"))?;
        let page = work.list(None, 10)?;
        let progress = task_progress("progress-run", run, page.items);
        assert_eq!(progress.percentage, 100.0);
        assert_eq!(progress.current_phase, "pending");
        let unified = run_to_unified(
            &store,
            &store
                .get_run("progress-run")?
                .ok_or_else(|| anyhow::anyhow!("run absent"))?,
        );
        assert!(unified.result.is_none());
        assert!(unified.error.is_none());
        assert_eq!(
            store.get_run("progress-run")?.map(|run| run.status),
            Some(TaskRunStatus::Pending)
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_background_driver_admission_does_not_change_original_run() -> anyhow::Result<()>
    {
        let store = Arc::new(TaskRuntimeStore::new_in_memory()?);
        let _scope = store.test_resource_scope();
        let workspace = store.active_workspace_id();
        store.create_run(
            "held-run",
            &workspace,
            "background:held",
            "root",
            DomainProfile::General,
            "原目标",
            "background",
            AttendedMode::Unattended,
        )?;
        store.configure_run_continuation("held-run", true, true, None, None)?;
        store.transition_run("held-run", TaskRunStatus::Running)?;
        store.request_pause("held-run")?;
        let before = store
            .get_run_state("held-run")?
            .ok_or_else(|| anyhow::anyhow!("run absent"))?;
        // A pending reservation retains shutdown accounting, not a physical
        // execution lock. Exercise an actual registration refusal instead.
        store.fail_next_run_driver_registration_for_test();
        let model =
            Arc::new(echo_agent::testing::MockLlmClient::new().with_response("must not run"));
        let agent = AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .llm_client(model.clone())
                .build()?,
        );
        let service =
            BackgroundTaskService::new(agent, CancellationToken::new(), Some(store.clone()))
                .await?;
        assert!(service.resume("held-run").await.is_err());
        let after = store
            .get_run_state("held-run")?
            .ok_or_else(|| anyhow::anyhow!("run absent"))?;
        assert_eq!(serde_json::to_value(before)?, serde_json::to_value(after)?);
        assert_eq!(model.call_count(), 0);
        assert_eq!(
            store
                .active_run_driver_count()
                .map_err(anyhow::Error::msg)?,
            0
        );
        Ok(())
    }
}
