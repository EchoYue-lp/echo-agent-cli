//! 轻量运行的宿主装配接缝。入口捕获真实 owner 后交给原 AgentTurnDriver。
use std::sync::Arc;

use echo_agent::agent::CancellationToken;
use echo_agent::tools::DelegationScope;

use super::{StoreError, TaskRuntimeOperation, TaskRuntimeStore};

struct TaskObservationSink;
impl crate::chat_driver::ChatSink for TaskObservationSink {
    fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
        // 正式节点事件由原 ExecSink/TaskRuntime 投影，不能借父前台 responder。
        true
    }
}

/// 不透明的完整宿主绑定。公开入口可携带它，但不能拆出可变服务或换owner。
/// Scope是框架行为合同，resources仅在本宿主有限turn装配时使用。
#[derive(Clone)]
pub struct CapturedTaskHost {
    resources: Arc<crate::chat_resources::ChatResources>,
    delegation_scope: Arc<dyn DelegationScope>,
}

impl CapturedTaskHost {
    pub fn delegation_scope(&self) -> Arc<dyn DelegationScope> {
        self.delegation_scope.clone()
    }

    /// 原入口提供自己的HITL传输；只替换这份已校验绑定中的传输，原owner不变。
    pub fn with_human_loop_provider(
        self,
        provider: Arc<dyn echo_agent::human_loop::HumanLoopProvider>,
    ) -> Result<Self, StoreError> {
        let original = self.resources;
        Self::from_resources(Arc::new(crate::chat_resources::ChatResources {
            notification_source: None,
            execution_scope: original.execution_scope.clone(),
            workspace_io_receipt: original.workspace_io_receipt.clone(),
            pool: original.pool.clone(),
            store: original.store.clone(),
            sink: original.sink.clone(),
            webhook_emitter: original.webhook_emitter.clone(),
            conv_id: original.conv_id.clone(),
            root_message_id: original.root_message_id.clone(),
            attachments: original.attachments.clone(),
            cancel: original.cancel.clone(),
            review_integration: original.review_integration.clone(),
            memory_generation: original.memory_generation.clone(),
            human_loop_provider: Some(provider),
        }))
    }

    pub(crate) fn resources(&self) -> Arc<crate::chat_resources::ChatResources> {
        self.resources.clone()
    }

    fn from_resources(
        resources: Arc<crate::chat_resources::ChatResources>,
    ) -> Result<Self, StoreError> {
        let delegation_scope =
            crate::delegation_scope::AppDelegationScope::capture(resources.clone())
                .map_err(|error| StoreError::InvalidPlan(error.to_string()))?;
        Ok(Self {
            resources,
            delegation_scope,
        })
    }
}

/// 只需委派行为的入口使用原中立合同，不建立图节点。
pub async fn capture_task_delegation_scope(
    runtime: &crate::state::ScopedChatRuntime,
    run_id: &str,
    cancel: CancellationToken,
    memory_generation: Option<crate::evolution::ReviewGenerationLease>,
) -> Result<Arc<dyn DelegationScope>, StoreError> {
    Ok(
        capture_task_execution_host(runtime, run_id, cancel, memory_generation)
            .await?
            .delegation_scope,
    )
}

/// 从原入口已经捕获的运行时构造委派绑定。这里只组装原资源，不选择工作区、
/// 不创建数据库，也不从投影注册表或 Pool 弱引用重新寻找 TaskRuntime。
pub async fn capture_task_execution_host(
    runtime: &crate::state::ScopedChatRuntime,
    run_id: &str,
    cancel: CancellationToken,
    memory_generation: Option<crate::evolution::ReviewGenerationLease>,
) -> Result<CapturedTaskHost, StoreError> {
    let store = runtime.task_runtime().ok_or_else(|| {
        StoreError::InvalidPlan("task execution lost its captured runtime owner".into())
    })?;
    let database = store.sqlite_database().ok_or_else(|| {
        StoreError::InvalidPlan("task execution requires its original SQLite owner".into())
    })?;
    if !database.same_owner(&runtime.business_database())
        || store.active_workspace_id() != runtime.execution_scope().workspace_id()
    {
        return Err(StoreError::InvalidPlan(
            "captured task execution owners belong to different runtime scopes".into(),
        ));
    }
    let owned_id = run_id.to_owned();
    let run = TaskRuntimeOperation::new(store.clone())
        .run_store("capture original task delegation owner", move |store| {
            store
                .get_run(&owned_id)?
                .ok_or(StoreError::RunNotFound(owned_id))
        })
        .await?;
    if run.workspace_id != runtime.execution_scope().workspace_id() {
        return Err(StoreError::InvalidPlan(
            "task run differs from the captured execution scope".into(),
        ));
    }
    let pool = runtime.pool().ok_or_else(|| {
        StoreError::InvalidPlan("task execution lost its captured AgentPool".into())
    })?;
    let resources = Arc::new(crate::chat_resources::ChatResources {
        notification_source: None,
        execution_scope: runtime.execution_scope().clone(),
        workspace_io_receipt: Some(runtime.workspace_io_receipt()),
        pool: Some(pool),
        store: Some(store),
        sink: Arc::new(TaskObservationSink),
        webhook_emitter: None,
        conv_id: Some(run.conversation_id),
        root_message_id: run.root_message_id,
        attachments: run.attachments,
        cancel,
        review_integration: runtime.review_integration(),
        memory_generation,
        // 原入口显式注入自己的传输；本装配不猜测前台responder。
        human_loop_provider: None,
    });
    CapturedTaskHost::from_resources(resources)
}

/// 保留轻量运行的原物理准入；projection仅保原上下文职责，不用来查owner。
/// 调用者在监督者接收lease之前取得此值，再与原执行一同传递。
pub async fn capture_task_invocation_resources(
    store: Arc<TaskRuntimeStore>,
    run_id: &str,
    execution: Option<&crate::agent_pool::AgentPoolExecutionLease>,
) -> Result<Vec<echo_agent::tools::InvocationResourceGuard>, StoreError> {
    let owned_id = run_id.to_owned();
    let snapshot = TaskRuntimeOperation::new(store.clone())
        .run_store("capture exact task physical admission", move |store| {
            store
                .get_run_state(&owned_id)?
                .ok_or(StoreError::RunNotFound(owned_id))
        })
        .await?;
    let Some(binding) = snapshot.domain_binding else {
        if snapshot.run.domain_profile != super::DomainProfile::General {
            return Err(StoreError::InvalidPlan(
                "professional task is missing its original domain binding".into(),
            ));
        }
        return Ok(Vec::new());
    };
    let execution = execution.ok_or_else(|| {
        StoreError::InvalidPlan("domain task requires its original physical execution lease".into())
    })?;
    execution
        .verify_domain_binding(&binding)
        .await
        .map_err(StoreError::InvalidPlan)?;
    let projection = super::compact_context::task_runtime_projection_registry()
        .retain_for_invocation(run_id, store)
        .map_err(StoreError::InvalidPlan)?;
    let guard = execution
        .domain_resource_guard(run_id, &binding, Some(Arc::new(projection)))
        .map_err(StoreError::InvalidPlan)?;
    Ok(vec![guard])
}

/// 原生产driver为每个有限turn构造自己的绑定，独立长Goal Run不复用父
/// 前台的conversation、消息、取消或sink。完整宿主资源只从原入口值传。
pub(crate) fn task_chat_resources_for_turn(
    store: Arc<TaskRuntimeStore>,
    run: &super::TaskRun,
    turn_id: &str,
    cancel: CancellationToken,
    original: Option<&crate::state::ScopedChatRuntime>,
    inherited: Option<&Arc<crate::chat_resources::ChatResources>>,
) -> Result<Option<Arc<crate::chat_resources::ChatResources>>, StoreError> {
    let (scope, receipt, pool, review_integration, memory_generation, human_loop_provider) =
        match (original, inherited) {
            (Some(runtime), _) => {
                let owner = runtime.task_runtime().ok_or_else(|| {
                    StoreError::InvalidPlan("task driver lost its captured TaskRuntime".into())
                })?;
                if !Arc::ptr_eq(&owner, &store) {
                    return Err(StoreError::InvalidPlan(
                        "task driver runtime owner changed".into(),
                    ));
                }
                (
                    runtime.execution_scope().clone(),
                    Some(runtime.workspace_io_receipt()),
                    runtime.pool(),
                    runtime.review_integration(),
                    None,
                    None,
                )
            }
            (None, Some(resources)) => {
                if !resources
                    .store
                    .as_ref()
                    .is_some_and(|owner| Arc::ptr_eq(owner, &store))
                {
                    return Err(StoreError::InvalidPlan(
                        "independent Run replaced its original TaskRuntime".into(),
                    ));
                }
                (
                    resources.execution_scope.clone(),
                    resources.workspace_io_receipt.clone(),
                    resources.pool.clone(),
                    resources.review_integration.clone(),
                    resources.memory_generation.clone(),
                    resources.human_loop_provider.as_ref().map(|provider| {
                        crate::hitl::delegated::retain_source_transport(
                            provider.clone(),
                            crate::hitl::delegated::resources_scope(resources),
                        )
                    }),
                )
            }
            // Explicit minimal embedding drivers can execute without product
            // tools. Their absent product scope never gains a guessed owner.
            (None, None) => return Ok(None),
        };
    if scope.workspace_id() != run.workspace_id || store.active_workspace_id() != run.workspace_id {
        return Err(StoreError::InvalidPlan(
            "task driver scope differs from original Run".into(),
        ));
    }
    if pool.is_none() {
        return Err(StoreError::InvalidPlan(
            "product task driver lost its original AgentPool".into(),
        ));
    }
    Ok(Some(Arc::new(crate::chat_resources::ChatResources {
        notification_source: None,
        execution_scope: scope,
        workspace_io_receipt: receipt,
        pool,
        store: Some(store),
        sink: Arc::new(TaskObservationSink),
        webhook_emitter: None,
        conv_id: Some(run.conversation_id.clone()),
        root_message_id: turn_id.to_owned(),
        attachments: run.attachments.clone(),
        cancel,
        review_integration,
        memory_generation,
        human_loop_provider,
    })))
}
