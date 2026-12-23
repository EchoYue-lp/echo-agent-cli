//! 调用级委派装配。原宿主在接纳处传入 owner，框架只消费行为合同。
use std::sync::Arc;

use echo_agent::agent::EventIdentity;
use echo_agent::error::{ReactError, Result};
use echo_agent::tools::{DelegationScope, ExternalRunContext, ToolExecutionScope};
use futures::future::BoxFuture;
use serde_json::Value;

use crate::chat_driver::settlement::FrozenInvocation;
use crate::chat_resources::{ChatResources, ChatToolExecutionScope};
use crate::tasks::task_runtime::agent_invocation_store::{
    AgentInvocationInput, AgentInvocationOutcome, AgentInvocationResultInput,
    AgentInvocationStatus, AgentInvocationStore, AgentSessionInput,
};

/// 每个子调用单独构造，保留同一物理数据库与原作用域；不借父前台 responder。
#[derive(Clone)]
pub(crate) struct AppDelegationScope {
    resources: Arc<ChatResources>,
    tool_scope: Option<Arc<dyn ToolExecutionScope>>,
    calls: Option<AgentInvocationStore>,
    database: Option<echo_agent::sqlite::SqliteDatabase>,
    database_generation: Option<String>,
    admitted: Option<AdmittedCall>,
    root_identity: Option<EventIdentity>,
    root_executor: Option<Arc<echo_agent::subagent::SubagentExecutor>>,
    turns: Option<Arc<crate::turn_context::TurnPromptContextRegistry>>,
    /// 04c：接纳时冻结的调用合同（scope/身份/授权/TaskMode）。`None` 保留旧
    /// `capture` / `capture_for_turn` 调用方的 legacy 行为。
    frozen: Option<Arc<FrozenInvocation>>,
    hitl_origin: crate::hitl::HitlRequestScope,
    // 一次物理执行只拥有一份HITL路由。inner tool scope重建task-local时
    // 复用它；Weak只观察该已捕获provider，不用于查找业务owner。
    hitl_executions: Arc<
        std::sync::Mutex<
            std::collections::HashMap<
                String,
                std::sync::Weak<dyn echo_agent::human_loop::HumanLoopProvider>,
            >,
        >,
    >,
}

tokio::task_local! {
    pub(crate) static INVOCATION_CONTROL_EXECUTOR: Option<Arc<echo_agent::subagent::SubagentExecutor>>;
}

/// 同一次受控重试沿用原身份；这不是一个可读的服务容器。
#[derive(Clone, PartialEq)]
struct AdmittedCall {
    definition: Value,
    session: Option<String>,
    execution: Option<String>,
    conversation: Option<String>,
    run: Option<String>,
    turn: Option<String>,
    message: Option<String>,
    parent_conversation: Option<String>,
    parent_turn: Option<String>,
    parent_message: Option<String>,
    resumed: bool,
    lineage: Option<echo_agent::tools::SubagentLineage>,
    policy: Option<echo_agent::tasks::NestedDelegationPolicy>,
}
impl AdmittedCall {
    fn capture(definition: Value, child: &ExternalRunContext) -> Self {
        Self {
            definition,
            session: child.agent_session_id.clone(),
            execution: child.execution_id.clone(),
            conversation: child.conversation_id.clone(),
            run: child.run_id.clone(),
            turn: child.turn_id.clone(),
            message: child.message_id.clone(),
            parent_conversation: child.parent_conversation_id.clone(),
            parent_turn: child.parent_turn_id.clone(),
            parent_message: child.parent_message_id.clone(),
            resumed: child.agent_session_resume,
            lineage: child.subagent_lineage.clone(),
            policy: child.delegation_policy,
        }
    }
}

impl AppDelegationScope {
    pub(crate) fn capture(resources: Arc<ChatResources>) -> Result<Arc<dyn DelegationScope>> {
        Self::capture_with_turns(resources, None, None, None, None)
    }

    #[cfg(test)]
    pub(crate) fn capture_for_turn(
        resources: Arc<ChatResources>,
        turns: Arc<crate::turn_context::TurnPromptContextRegistry>,
        identity: EventIdentity,
        executor: Option<Arc<echo_agent::subagent::SubagentExecutor>>,
    ) -> Result<Arc<dyn DelegationScope>> {
        Self::capture_for_turn_with_contract_impl(resources, turns, identity, executor, None)
    }

    /// 04c：带冻结调用合同的 root 委派绑定（`chat_driver` / `executor::events` 使用）。
    pub(crate) fn capture_for_turn_with_contract(
        resources: Arc<ChatResources>,
        turns: Arc<crate::turn_context::TurnPromptContextRegistry>,
        identity: EventIdentity,
        executor: Option<Arc<echo_agent::subagent::SubagentExecutor>>,
        frozen: Arc<FrozenInvocation>,
    ) -> Result<Arc<dyn DelegationScope>> {
        Self::capture_for_turn_with_contract_impl(
            resources,
            turns,
            identity,
            executor,
            Some(frozen),
        )
    }

    fn capture_for_turn_with_contract_impl(
        resources: Arc<ChatResources>,
        turns: Arc<crate::turn_context::TurnPromptContextRegistry>,
        identity: EventIdentity,
        executor: Option<Arc<echo_agent::subagent::SubagentExecutor>>,
        frozen: Option<Arc<FrozenInvocation>>,
    ) -> Result<Arc<dyn DelegationScope>> {
        identity.validate()?;
        if identity.run_id.is_none()
            || identity.conversation_id.is_none()
            || identity.message_id.is_none()
            || identity.execution_id.is_none()
            || identity.conversation_id.as_ref().map(|id| id.as_str())
                != resources.conv_id.as_deref()
            || identity.message_id.as_ref().map(|id| id.as_str())
                != Some(resources.root_message_id.as_str())
        {
            return Err(ReactError::Other(
                "Root invocation capture has incomplete or foreign original coordinates".into(),
            ));
        }
        Self::capture_with_turns(resources, Some(turns), Some(identity), executor, frozen)
    }

    fn capture_with_turns(
        resources: Arc<ChatResources>,
        turns: Option<Arc<crate::turn_context::TurnPromptContextRegistry>>,
        root_identity: Option<EventIdentity>,
        root_executor: Option<Arc<echo_agent::subagent::SubagentExecutor>>,
        frozen: Option<Arc<FrozenInvocation>>,
    ) -> Result<Arc<dyn DelegationScope>> {
        let store = resources.store.as_ref().ok_or_else(|| {
            ReactError::Other("delegation requires its original runtime owner".into())
        })?;
        if store.active_workspace_id() != resources.execution_scope.workspace_id() {
            return Err(ReactError::Other(
                "delegation runtime scope differs from admission".into(),
            ));
        }
        let database = store.sqlite_database();
        let database_generation = database
            .as_ref()
            .map(|owner| owner.product_data_generation().to_owned());
        let hitl_origin = crate::hitl::delegated::resources_scope(&resources);
        Ok(Arc::new(Self {
            resources,
            hitl_origin,
            hitl_executions: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            tool_scope: None,
            calls: None,
            database,
            database_generation,
            admitted: None,
            root_identity,
            root_executor,
            turns,
            frozen,
        }))
    }
}

/// 子调用的观察端不是父前台输入/批准 responder；正式事件仍由框架原
/// trace/event adapter按原来源向协调者报告，子工具不直接写父聊天事件。
struct ChildToolSink;
impl crate::chat_driver::ChatSink for ChildToolSink {
    fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
        true
    }
}

impl DelegationScope for AppDelegationScope {
    fn admit<'a>(
        &'a self,
        definition: &'a Value,
        child: &'a ExternalRunContext,
    ) -> BoxFuture<'a, Result<Arc<dyn DelegationScope>>> {
        Box::pin(async move {
            let fail = |message: &str| ReactError::Other(message.to_owned());
            let store = self
                .resources
                .store
                .clone()
                .ok_or_else(|| fail("delegation owner was lost"))?;
            let pool = self
                .resources
                .pool
                .clone()
                .ok_or_else(|| fail("delegation pool owner was not captured"))?;
            if store.active_workspace_id() != self.resources.execution_scope.workspace_id() {
                return Err(fail("delegation runtime scope changed"));
            }
            match (store.sqlite_database(), self.database.as_ref()) {
                (Some(current), Some(original))
                    if current.same_owner(original)
                        && Some(current.product_data_generation())
                            == self.database_generation.as_deref() => {}
                _ => return Err(fail("delegation database owner or generation changed")),
            }
            if child
                .subagent_lineage
                .as_ref()
                .is_some_and(|lineage| lineage.task_id.is_some() || lineage.plan_revision.is_some())
            {
                return Err(fail("Echo does not admit graph-bound Agent invocations"));
            }
            if let Some(receipt) = self.resources.workspace_io_receipt.as_ref() {
                let proof = echo_agent::tools::ToolContext {
                    resource_guards: child.resource_guards.clone(),
                    ..Default::default()
                };
                if !receipt.matches_tool_context(&proof) {
                    return Err(fail(
                        "delegation lost its captured workspace generation receipt",
                    ));
                }
            }
            let definition: echo_agent::subagent::SubagentDefinition =
                serde_json::from_value(definition.clone())?;
            pool.admit_original_delegation(store.clone(), child, &definition)
                .await?;
            let admitted = AdmittedCall::capture(serde_json::to_value(&definition)?, child);
            if let Some(original) = self.admitted.as_ref()
                && original.execution == admitted.execution
            {
                if original != &admitted {
                    return Err(fail(
                        "delegation retry changed its admitted identity or actual registration",
                    ));
                }
                return Ok(Arc::new(self.clone()) as Arc<dyn DelegationScope>);
            }
            // 04c：从父合同派生 child 合同（同 scope / TaskMode 摘要 / 授权上界）。
            // 先于 register_session / record_call；失败零写、零模型副作用。
            let child_frozen = match self.frozen.as_ref() {
                Some(parent) => Some(Arc::new(
                    FrozenInvocation::capture_child(parent, child, &definition)
                        .map_err(|message| fail(&message))?,
                )),
                None => None,
            };
            let parent_conversation = child.parent_conversation_id.as_deref();
            if parent_conversation != self.resources.conv_id.as_deref() {
                return Err(fail(
                    "delegation does not belong to its captured parent conversation",
                ));
            }

            if child.conversation_id.is_none()
                || child.message_id.is_none()
                || child.turn_id.is_none()
            {
                return Err(fail("ordinary child invocation identity is incomplete"));
            }
            let conversation = child.conversation_id.clone();
            let message = child.message_id.clone().unwrap_or_default();
            let identity = EventIdentity::from_runtime_context(Some(child))?;
            let _lineage = child
                .subagent_lineage
                .as_ref()
                .ok_or_else(|| fail("child lost its original delegation source"))?;
            let run_id = child
                .run_id
                .as_deref()
                .ok_or_else(|| fail("child lost its original Run owner"))?;
            let current_run = store
                .get_run(run_id)
                .map_err(|error| ReactError::Other(error.to_string()))?
                .ok_or_else(|| fail("child original Run is absent"))?;
            if current_run.workspace_id != self.resources.execution_scope.workspace_id() {
                return Err(fail("child original Run belongs to another workspace"));
            }
            let calls = {
                let session_id = child
                    .agent_session_id
                    .as_deref()
                    .ok_or_else(|| fail("child session identity is absent"))?;
                let run_id = child
                    .run_id
                    .as_deref()
                    .ok_or_else(|| fail("child original runtime is absent"))?;
                // 持久行绑定数据库业务代际。host receipt 只作当前准入，
                // 不能写成冷恢复所依赖的永久代际。
                let generation = self
                    .database_generation
                    .clone()
                    .ok_or_else(|| fail("child original database generation is absent"))?;
                let located =
                    AgentInvocationStore::locate_session(store.clone(), session_id, &generation)
                        .map_err(|error| ReactError::Other(error.to_string()))?;
                let calls = match (child.agent_session_resume, located) {
                    (true, Some(owner)) => owner,
                    (true, None) => {
                        return Err(fail(
                            "continued child session has no original durable owner",
                        ));
                    }
                    (false, Some(_)) => {
                        return Err(fail("new child session identity already exists"));
                    }
                    (false, None) => AgentInvocationStore::bind(store.clone(), run_id, &generation)
                        .map_err(|error| ReactError::Other(error.to_string()))?,
                };
                let session = AgentSessionInput {
                    session_id: session_id.to_owned(),
                    agent_id: session_id.to_owned(),
                    agent_role: definition.name.clone(),
                    conversation_id: conversation
                        .clone()
                        .ok_or_else(|| fail("ordinary child conversation is absent"))?,
                };
                if let Some(original) = calls
                    .session(session_id)
                    .map_err(|error| ReactError::Other(error.to_string()))?
                    && original.session != session
                {
                    return Err(fail(
                        "continued child session changed its original identity",
                    ));
                }
                calls
                    .register_session(session)
                    .map_err(|error| ReactError::Other(error.to_string()))?;
                Some(calls)
            };
            let resources = Arc::new(ChatResources {
                notification_source: None,
                execution_scope: self.resources.execution_scope.clone(),
                workspace_io_receipt: self.resources.workspace_io_receipt.clone(),
                pool: Some(pool),
                store: Some(store),
                sink: Arc::new(ChildToolSink),
                webhook_emitter: self.resources.webhook_emitter.clone(),
                conv_id: conversation,
                root_message_id: message,
                attachments: self.resources.attachments.clone(),
                cancel: child
                    .cancel
                    .as_ref()
                    .map(|value| value.as_ref().clone())
                    .unwrap_or_default(),
                review_integration: self.resources.review_integration.clone(),
                memory_generation: self.resources.memory_generation.clone(),
                human_loop_provider: self.resources.human_loop_provider.clone(),
            });
            let tool_scope = match child_frozen.as_ref() {
                Some(frozen) => ChatToolExecutionScope::capture_child_with_contract(
                    resources.clone(),
                    identity,
                    child,
                    frozen.clone(),
                )
                .map_err(ReactError::Other)?,
                None => ChatToolExecutionScope::capture_child(resources.clone(), identity, child)
                    .map_err(ReactError::Other)?,
            };
            Ok(Arc::new(Self {
                resources,
                tool_scope: Some(tool_scope),
                calls,
                database: self.database.clone(),
                database_generation: self.database_generation.clone(),
                admitted: Some(admitted),
                root_identity: None,
                root_executor: None,
                // This is the actual admitted call's context, never its
                // parent's. A controlled retry keeps this same scope object.
                turns: Some(Arc::new(
                    crate::turn_context::TurnPromptContextRegistry::new(),
                )),
                frozen: child_frozen,
                hitl_origin: self.hitl_origin.clone(),
                hitl_executions: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            }) as Arc<dyn DelegationScope>)
        })
    }

    fn started<'a>(
        &'a self,
        child: &'a ExternalRunContext,
        _input: &'a Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.save_call(child, AgentInvocationStatus::Accepted, None, None) })
    }

    fn agent_ready<'a>(
        &'a self,
        child: &'a ExternalRunContext,
        _agent: &'a Arc<dyn echo_agent::agent::Agent>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.save_call(child, AgentInvocationStatus::Running, None, None) })
    }

    fn settled<'a>(
        &'a self,
        child: &'a ExternalRunContext,
        outcome: &'a Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let status = match outcome.get("status").and_then(Value::as_str) {
                Some("completed") => AgentInvocationOutcome::Completed,
                Some("cancelled") => AgentInvocationOutcome::Cancelled,
                Some("timed_out") | Some("failed") => AgentInvocationOutcome::Failed,
                _ => {
                    return Err(ReactError::Other(
                        "delegation settlement has no runtime terminal outcome".into(),
                    ));
                }
            };
            self.save_call(
                child,
                AgentInvocationStatus::Settled,
                Some(status),
                Some(outcome.clone()),
            )?;
            Ok(())
        })
    }

    fn scope_execution<'a>(
        &'a self,
        child: &'a ExternalRunContext,
        future: BoxFuture<'a, Result<()>>,
    ) -> BoxFuture<'a, Result<()>> {
        let scoped: BoxFuture<'a, Result<()>> = Box::pin(async move {
            let fail = |message: &str| ReactError::Other(message.to_owned());
            let store = self
                .resources
                .store
                .as_ref()
                .ok_or_else(|| fail("HITL execution lost its original runtime"))?;
            let database = store
                .sqlite_database()
                .ok_or_else(|| fail("HITL execution lost its original database"))?;
            if !self
                .database
                .as_ref()
                .is_some_and(|original| original.same_owner(&database))
                || self.database_generation.as_deref() != Some(database.product_data_generation())
                || store.active_workspace_id() != self.resources.execution_scope.workspace_id()
            {
                return Err(fail("HITL execution owner changed after admission"));
            }
            if let Some(admitted) = self.admitted.as_ref() {
                let complete = [
                    child.agent_session_id.as_deref(),
                    child.execution_id.as_deref(),
                    child.conversation_id.as_deref(),
                    child.run_id.as_deref(),
                    child.turn_id.as_deref(),
                    child.message_id.as_deref(),
                    child.parent_conversation_id.as_deref(),
                    child.parent_turn_id.as_deref(),
                    child.parent_message_id.as_deref(),
                ]
                .iter()
                .all(|value| value.is_some_and(|value| !value.trim().is_empty()));
                if self.root_identity.is_some()
                    || self.calls.is_none()
                    || !complete
                    || child.subagent_lineage.is_none()
                    || AdmittedCall::capture(admitted.definition.clone(), child) != *admitted
                {
                    return Err(fail(
                        "child execution differs from its complete original admission",
                    ));
                }
            } else {
                let original = self
                    .root_identity
                    .as_ref()
                    .ok_or_else(|| fail("Root execution has no captured invocation identity"))?;
                if self.calls.is_some()
                    || child.cancel.is_none()
                    || child.agent_session_id.is_some()
                    || child.agent_session_resume
                    || child.subagent_lineage.is_some()
                    || child.parent_conversation_id.is_some()
                    || child.parent_turn_id.is_some()
                    || child.parent_message_id.is_some()
                    || child.run_id.as_deref() != original.run_id.as_ref().map(|id| id.as_str())
                    || child.conversation_id.as_deref()
                        != original.conversation_id.as_ref().map(|id| id.as_str())
                    || child.turn_id.as_deref() != Some(original.turn_id.as_str())
                    || child.message_id.as_deref()
                        != original.message_id.as_ref().map(|id| id.as_str())
                    || child.execution_id.as_deref()
                        != original.execution_id.as_ref().map(|id| id.as_str())
                    || child.conversation_id != self.resources.conv_id
                    || child.message_id.as_deref() != Some(self.resources.root_message_id.as_str())
                {
                    return Err(fail(
                        "Root execution differs from its captured original coordinates",
                    ));
                }
                let run_id = original
                    .run_id
                    .as_ref()
                    .ok_or_else(|| fail("Root captured Run identity is absent"))?;
                let state = store
                    .get_run_state(run_id.as_str())
                    .map_err(|error| ReactError::Other(error.to_string()))?
                    .ok_or_else(|| fail("Root original Run is absent"))?;
                let active = state
                    .continuation
                    .as_ref()
                    .and_then(|state| state.active_turn.as_ref());
                if state.run.workspace_id != self.resources.execution_scope.workspace_id()
                    || Some(state.run.conversation_id.as_str()) != child.conversation_id.as_deref()
                    || state.run.status != crate::tasks::task_runtime::TaskRunStatus::Running
                    || active.is_none_or(|turn| {
                        turn.turn_id != original.turn_id.as_str()
                            || turn.status != crate::tasks::task_runtime::RunTurnStatus::Running
                    })
                {
                    return Err(fail(
                        "Root execution is outside its original active RunTurn",
                    ));
                }
                // Root/child identity is independent of conversation/long Run mode.
                // The original Root provider, journal and lifecycle own any HITL;
                // installing the task context must not create a child approval route.
                return INVOCATION_CONTROL_EXECUTOR
                    .scope(self.root_executor.clone(), future)
                    .await;
            }
            let execution = child
                .execution_id
                .as_deref()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| fail("HITL execution identity is absent"))?;
            let conversation = child
                .conversation_id
                .as_deref()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| fail("HITL execution conversation is absent"))?;
            let cancel = child
                .cancel
                .as_ref()
                .map(|value| value.as_ref().clone())
                .ok_or_else(|| fail("HITL execution cancellation owner is absent"))?;
            let target = crate::hitl::HitlRequestScope {
                workspace_id: Some(self.resources.execution_scope.workspace_id().to_owned()),
                host_generation: self
                    .resources
                    .workspace_io_receipt
                    .as_ref()
                    .map(|receipt| receipt.host_generation().to_owned()),
                conversation_id: Some(conversation.to_owned()),
                root_turn_id: Some(execution.to_owned()),
                turn_id: child.turn_id.clone(),
                run_id: child.run_id.clone(),
                task_id: None,
                ..Default::default()
            };
            let (provider, owned_journal) = {
                let mut executions = self
                    .hitl_executions
                    .lock()
                    .map_err(|_| fail("HITL invocation routing unavailable"))?;
                executions.retain(|_, provider| provider.strong_count() > 0);
                if let Some(provider) = executions.get(execution).and_then(std::sync::Weak::upgrade)
                {
                    (provider, None)
                } else {
                    let log = Arc::new(
                        crate::chat_event_log::ChatEventLog::from_database(database)
                            .map_err(|error| ReactError::Other(error.to_string()))?,
                    );
                    let journal = Arc::new(crate::chat_event_log::bind_owned_run_chat_session(
                        log,
                        self.resources.execution_scope.workspace_id().to_owned(),
                        conversation.to_owned(),
                        execution.to_owned(),
                        child.resource_guards.clone(),
                        cancel.clone(),
                    ));
                    let provider = crate::hitl::delegated::provider(
                        self.resources.human_loop_provider.clone(),
                        journal.clone(),
                        crate::hitl::delegated::DelegatedHitlBinding {
                            source: self.hitl_origin.clone(),
                            receipt: Some(crate::hitl::InvocationHitlReceipt::capture(
                                store.clone(),
                                target.clone(),
                                child,
                            )?),
                            target,
                        },
                        cancel,
                    );
                    executions.insert(execution.to_owned(), Arc::downgrade(&provider));
                    (provider, Some(journal))
                }
            };
            let result = echo_agent::human_loop::with_optional_invocation_provider(
                Some(provider.clone()),
                INVOCATION_CONTROL_EXECUTOR.scope(None, future),
            )
            .await;
            if let Some(journal) = owned_journal {
                let closed = journal.close().await;
                if let Ok(mut executions) = self.hitl_executions.lock()
                    && executions
                        .get(execution)
                        .is_some_and(|entry| entry.ptr_eq(&Arc::downgrade(&provider)))
                {
                    executions.remove(execution);
                }
                result?;
                closed
            } else {
                result
            }
        });
        match self.turns.as_ref() {
            Some(turns) => crate::turn_context::scope_turn_prompt_context(turns.clone(), scoped),
            None => scoped,
        }
    }

    fn tool_execution_scope(&self) -> Option<Arc<dyn ToolExecutionScope>> {
        self.tool_scope.clone()
    }
}

impl AppDelegationScope {
    fn save_call(
        &self,
        child: &ExternalRunContext,
        status: AgentInvocationStatus,
        outcome: Option<AgentInvocationOutcome>,
        result: Option<Value>,
    ) -> Result<()> {
        let Some(calls) = self.calls.as_ref() else {
            return Ok(());
        };
        let fail = |message: &str| ReactError::Other(message.to_owned());
        let admitted = self
            .admitted
            .as_ref()
            .ok_or_else(|| fail("child result has no original admission"))?;
        if AdmittedCall::capture(admitted.definition.clone(), child) != *admitted {
            return Err(fail(
                "child result changed its original invocation identity",
            ));
        }
        let store = self
            .resources
            .store
            .as_ref()
            .ok_or_else(|| fail("child result lost its original runtime owner"))?;
        let database = store
            .sqlite_database()
            .ok_or_else(|| fail("child result lost its original database"))?;
        if !self
            .database
            .as_ref()
            .is_some_and(|original| original.same_owner(&database))
            || self.database_generation.as_deref() != Some(database.product_data_generation())
            || store.active_workspace_id() != self.resources.execution_scope.workspace_id()
        {
            return Err(fail("child result owner, scope or generation changed"));
        }
        let execution = child
            .execution_id
            .as_ref()
            .ok_or_else(|| fail("child execution is absent"))?;
        let previous = calls
            .call(execution)
            .map_err(|error| ReactError::Other(error.to_string()))?;
        // 原执行的受控 retry 会重复经过接纳，不把 Running 倒写成 Accepted。
        // 同 ID 已结算后不能借 retry 重新启动模型。
        if status == AgentInvocationStatus::Accepted
            && let Some(current) = previous.as_ref()
        {
            let value = &current.invocation;
            if value.session_id != child.agent_session_id.as_deref().unwrap_or_default()
                || value.parent_run_id != child.run_id.as_deref().unwrap_or_default()
                || value.turn_id != child.turn_id.as_deref().unwrap_or_default()
                || value.parent_execution_id
                    != child
                        .subagent_lineage
                        .as_ref()
                        .and_then(|lineage| lineage.parent_execution_id.clone())
            {
                return Err(fail(
                    "repeated delegation acceptance changed its original call identity",
                ));
            }
            if current.invocation.status == AgentInvocationStatus::Settled {
                return Err(fail(
                    "settled delegation cannot be started again under the same execution identity",
                ));
            }
            return Ok(());
        }
        let input = AgentInvocationInput {
            execution_id: execution.clone(),
            session_id: child
                .agent_session_id
                .clone()
                .ok_or_else(|| fail("child session is absent"))?,
            parent_run_id: child
                .run_id
                .clone()
                .ok_or_else(|| fail("child runtime is absent"))?,
            parent_execution_id: child
                .subagent_lineage
                .as_ref()
                .and_then(|lineage| lineage.parent_execution_id.clone()),
            turn_id: child
                .turn_id
                .clone()
                .ok_or_else(|| fail("child turn is absent"))?,
            status,
            outcome,
            result: result.map(|value| AgentInvocationResultInput {
                source_execution_id: execution.clone(),
                source_event_id: None,
                value,
            }),
        };
        let expected_revision = previous.map(|record| record.revision).unwrap_or(0);
        if let Err(error) = calls.record_call(input.clone(), expected_revision) {
            // 04c：record_call 返回 Err 时只读回看原 execution 的当前行；绝不重新启动、
            // 也不写第二次。同一 identity 已到目标状态即 duplicate；否则保留原错误。
            let current = calls
                .call(execution)
                .map_err(|read_error| ReactError::Other(read_error.to_string()))?;
            let Some(current) = current else {
                return Err(ReactError::Other(error.to_string()));
            };
            return match classify_recorded_call(&input, &current) {
                CallReadback::Duplicate => Ok(()),
                CallReadback::ForeignOwner => Err(fail(
                    "another invocation owner already admitted this execution identity",
                )),
                CallReadback::Conflict => Err(ReactError::Other(error.to_string())),
            };
        }
        Ok(())
    }
}

/// 04c：`record_call` 出错后，只凭读回的同一 execution 当前行判断是否已是本次尝试的
/// 目标状态。`Duplicate` 仅表示「由本次身份落库到目标状态」——不写第二次、不启动。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallReadback {
    Duplicate,
    ForeignOwner,
    Conflict,
}

fn classify_recorded_call(
    input: &AgentInvocationInput,
    current: &crate::tasks::task_runtime::agent_invocation_store::AgentInvocation,
) -> CallReadback {
    let value = &current.invocation;
    if value.session_id != input.session_id
        || value.parent_run_id != input.parent_run_id
        || value.turn_id != input.turn_id
        || value.parent_execution_id != input.parent_execution_id
    {
        return CallReadback::ForeignOwner;
    }
    let duplicate = match (input.status, value.status) {
        (AgentInvocationStatus::Accepted, AgentInvocationStatus::Accepted)
        | (AgentInvocationStatus::Accepted, AgentInvocationStatus::Running)
        | (AgentInvocationStatus::Accepted, AgentInvocationStatus::Paused)
        | (AgentInvocationStatus::Running, AgentInvocationStatus::Running)
        | (AgentInvocationStatus::Running, AgentInvocationStatus::Settled)
        | (AgentInvocationStatus::Paused, AgentInvocationStatus::Paused)
        | (AgentInvocationStatus::Paused, AgentInvocationStatus::Settled) => true,
        (AgentInvocationStatus::Settled, AgentInvocationStatus::Settled) => {
            value.outcome == input.outcome
        }
        _ => false,
    };
    if duplicate {
        CallReadback::Duplicate
    } else {
        CallReadback::Conflict
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_driver::{ChatDriverEvent, ChatSink};
    use crate::tasks::task_runtime::{
        AttendedMode, DomainProfile, RunTurnOrigin, TaskRunExecutionProfile, TaskRunStatus,
        TaskRuntimeStore, TurnVisibility,
    };
    use echo_agent::agent::CancellationToken;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Sink;
    impl ChatSink for Sink {
        fn on_event(&self, _: ChatDriverEvent) -> bool {
            true
        }
    }

    struct RootFixture {
        _directory: tempfile::TempDir,
        _lifecycle: Arc<crate::runtime::ApplicationLifecycleRetention>,
        store: Arc<TaskRuntimeStore>,
        resources: Arc<ChatResources>,
        identity: EventIdentity,
        runtime: ExternalRunContext,
    }
    impl RootFixture {
        fn new(profile: TaskRunExecutionProfile) -> anyhow::Result<Self> {
            let directory = tempfile::tempdir()?;
            let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
                directory.path().join("state.sqlite"),
                "root-scope-unit",
                "global",
            )?;
            crate::state::sqlite::ensure_workspace_schema(&database)?;
            let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
                database, "global",
            )?);
            let lifecycle = store.test_resource_scope();
            store.create_run_with_profile(
                "root-run",
                "global",
                "root-conversation",
                "original-user-message",
                DomainProfile::General,
                "original Root goal",
                "scope-regression",
                AttendedMode::Attended,
                profile,
            )?;
            store.configure_run_continuation("root-run", true, false, None, None)?;
            store.transition_run("root-run", TaskRunStatus::Running)?;
            let claim = store.claim_run_turn(
                "root-run",
                "finite-root-turn",
                RunTurnOrigin::User,
                TurnVisibility::Visible,
            )?;
            anyhow::ensure!(matches!(
                claim,
                crate::tasks::task_runtime::store::RunTurnClaimOutcome::Started(_)
            ));
            // These are three independent original coordinates, including the
            // GUI-style driver execution identity that differs from the turn.
            let identity = EventIdentity::for_chat(
                Some("root-conversation".into()),
                "finite-root-turn",
                "original-root-message",
                Some("root-run".into()),
            )?
            .with_execution_id("physical-root-execution")?;
            store.bind_native_primary_source("root-run", &identity)?;
            let cancel = CancellationToken::new();
            let resources = Arc::new(ChatResources {
                notification_source: None,
                execution_scope: crate::workspace::WorkspaceExecutionScope::global(
                    directory.path(),
                ),
                workspace_io_receipt: Some(
                    crate::state::ScopedWorkspaceIoReceipt::global_for_test(directory.path()),
                ),
                pool: None,
                store: Some(store.clone()),
                sink: Arc::new(Sink),
                webhook_emitter: None,
                conv_id: Some("root-conversation".into()),
                root_message_id: "original-root-message".into(),
                attachments: Vec::new(),
                cancel: cancel.clone(),
                review_integration: None,
                memory_generation: None,
                human_loop_provider: None,
            });
            let runtime = ExternalRunContext {
                conversation_id: Some("root-conversation".into()),
                run_id: Some("root-run".into()),
                turn_id: Some("finite-root-turn".into()),
                message_id: Some("original-root-message".into()),
                execution_id: Some("physical-root-execution".into()),
                cancel: Some(Arc::new(cancel)),
                ..Default::default()
            };
            Ok(Self {
                _directory: directory,
                _lifecycle: lifecycle,
                store,
                resources,
                identity,
                runtime,
            })
        }

        fn scope(&self) -> anyhow::Result<Arc<dyn DelegationScope>> {
            Ok(AppDelegationScope::capture_for_turn(
                self.resources.clone(),
                Arc::new(crate::turn_context::TurnPromptContextRegistry::new()),
                self.identity.clone(),
                None,
            )?)
        }
        fn child_records(&self) -> anyhow::Result<i64> {
            let database = self
                .store
                .sqlite_database()
                .ok_or_else(|| anyhow::anyhow!("original SQL owner missing"))?;
            Ok(database.read_blocking(None, |connection| connection.query_row(
                "SELECT count(*) FROM echo_product_task_record WHERE run_id='root-run' AND record_kind IN ('agent_session','agent_invocation')",
                [], |row|row.get(0)).map_err(|error|ReactError::Other(error.to_string())))?)
        }
    }

    async fn poll_count(
        scope: &dyn DelegationScope,
        runtime: &ExternalRunContext,
        count: Arc<AtomicUsize>,
    ) -> Result<()> {
        scope
            .scope_execution(
                runtime,
                Box::pin(async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
            )
            .await
    }

    #[tokio::test]
    async fn ordinary_and_long_root_keep_captured_execution_without_a_child_hitl_route()
    -> anyhow::Result<()> {
        for profile in [
            TaskRunExecutionProfile::conversation_turn(),
            TaskRunExecutionProfile::long_running(),
        ] {
            let fixture = RootFixture::new(profile)?;
            let scope = fixture.scope()?;
            let count = Arc::new(AtomicUsize::new(0));
            poll_count(scope.as_ref(), &fixture.runtime, count.clone()).await?;
            assert_eq!(count.load(Ordering::SeqCst), 1);
            assert_ne!(fixture.runtime.turn_id, fixture.runtime.execution_id);
            assert_eq!(fixture.child_records()?, 0);
            assert!(fixture.store.direct_run_result("root-run")?.is_none());
            assert_eq!(
                fixture.store.get_run("root-run")?.map(|run| run.status),
                Some(TaskRunStatus::Running)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn changed_or_uncaptured_root_coordinates_reject_before_poll_without_child_fallback()
    -> anyhow::Result<()> {
        let fixture = RootFixture::new(TaskRunExecutionProfile::long_running())?;
        let scope = fixture.scope()?;
        let count = Arc::new(AtomicUsize::new(0));
        for variant in 0..12 {
            let mut bad = fixture.runtime.clone();
            match variant {
                0 => bad.run_id = None,
                1 => bad.conversation_id = Some("foreign-conversation".into()),
                2 => bad.turn_id = Some("foreign-turn".into()),
                3 => bad.message_id = Some("foreign-message".into()),
                4 => bad.execution_id = Some("foreign-execution".into()),
                5 => bad.agent_session_id = Some("fake-root-session".into()),
                6 => bad.parent_conversation_id = Some("fake-parent".into()),
                7 => bad.parent_turn_id = Some("fake-parent-turn".into()),
                8 => bad.parent_message_id = Some("fake-parent-message".into()),
                9 => bad.subagent_lineage = Some(Default::default()),
                10 => bad.agent_session_resume = true,
                _ => bad.cancel = None,
            }
            let error = poll_count(scope.as_ref(), &bad, count.clone())
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("Root execution"),
                "wrong identity branch: {error}"
            );
            assert_eq!(count.load(Ordering::SeqCst), 0);
            assert_eq!(fixture.child_records()?, 0);
        }
        let uncaptured = AppDelegationScope::capture(fixture.resources.clone())?;
        assert!(
            poll_count(uncaptured.as_ref(), &fixture.runtime, count.clone())
                .await
                .is_err()
        );
        let mut incomplete = fixture.identity.clone();
        incomplete.execution_id = None;
        assert!(
            AppDelegationScope::capture_for_turn(
                fixture.resources.clone(),
                Arc::new(crate::turn_context::TurnPromptContextRegistry::new()),
                incomplete,
                None,
            )
            .is_err()
        );
        assert_eq!(count.load(Ordering::SeqCst), 0);
        fixture
            .store
            .transition_run("root-run", TaskRunStatus::Cancelled)?;
        assert!(
            poll_count(scope.as_ref(), &fixture.runtime, count.clone())
                .await
                .is_err()
        );
        assert_eq!(count.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn admitted_child_keeps_session_and_rejects_changed_parent_or_lineage_before_poll()
    -> anyhow::Result<()> {
        use echo_agent::memory::ConversationStore;
        let fixture = RootFixture::new(TaskRunExecutionProfile::conversation_turn())?;
        let database = fixture
            .store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("original SQL owner missing"))?;
        let conversations =
            echo_agent::memory::SqliteConversationStore::from_database(database.clone())?;
        conversations
            .create_conversation(echo_agent::memory::NewConversation {
                conversation_id: "child-conversation".into(),
                user_id: "default".into(),
                agent_type: None,
                title: None,
            })
            .await?;
        let calls = AgentInvocationStore::bind(
            fixture.store.clone(),
            "root-run",
            database.product_data_generation(),
        )?;
        calls.register_session(AgentSessionInput {
            session_id: "child-session".into(),
            agent_id: "child-session".into(),
            agent_role: "explorer".into(),
            conversation_id: "child-conversation".into(),
        })?;
        let original = calls.record_call(
            AgentInvocationInput {
                execution_id: "child-execution".into(),
                session_id: "child-session".into(),
                parent_run_id: "root-run".into(),
                parent_execution_id: Some("physical-root-execution".into()),
                turn_id: "child-turn".into(),
                status: AgentInvocationStatus::Accepted,
                outcome: None,
                result: None,
            },
            0,
        )?;
        let mut runtime = ExternalRunContext {
            agent_session_id: Some("child-session".into()),
            conversation_id: Some("child-conversation".into()),
            run_id: Some("root-run".into()),
            turn_id: Some("child-turn".into()),
            message_id: Some("child-message".into()),
            execution_id: Some("child-execution".into()),
            parent_conversation_id: Some("root-conversation".into()),
            parent_turn_id: Some("finite-root-turn".into()),
            parent_message_id: Some("original-root-message".into()),
            subagent_lineage: Some(echo_agent::tools::SubagentLineage {
                agent_name: Some("explorer".into()),
                execution_id: Some("child-execution".into()),
                run_id: Some("root-run".into()),
                parent_execution_id: Some("physical-root-execution".into()),
                ..Default::default()
            }),
            cancel: fixture.runtime.cancel.clone(),
            resource_guards: fixture
                .resources
                .workspace_io_receipt
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("original I/O receipt missing"))?
                .invocation()
                .resource_guards(),
            ..Default::default()
        };
        let child_resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: fixture.resources.execution_scope.clone(),
            workspace_io_receipt: fixture.resources.workspace_io_receipt.clone(),
            pool: None,
            store: Some(fixture.store.clone()),
            sink: Arc::new(Sink),
            webhook_emitter: None,
            conv_id: runtime.conversation_id.clone(),
            root_message_id: "child-message".into(),
            attachments: Vec::new(),
            cancel: fixture.resources.cancel.clone(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        // This mechanism fixture records the same accepted current-row identity;
        // the existing ordinary production tests cover real catalog/factory admission.
        let scope = AppDelegationScope {
            resources: child_resources,
            tool_scope: None,
            calls: Some(calls.clone()),
            database: Some(database.clone()),
            database_generation: Some(database.product_data_generation().into()),
            admitted: Some(AdmittedCall::capture(
                serde_json::json!({"name":"explorer"}),
                &runtime,
            )),
            root_identity: None,
            root_executor: None,
            turns: Some(Arc::new(
                crate::turn_context::TurnPromptContextRegistry::new(),
            )),
            frozen: None,
            hitl_origin: crate::hitl::delegated::resources_scope(&fixture.resources),
            hitl_executions: Arc::new(std::sync::Mutex::new(Default::default())),
        };
        let count = Arc::new(AtomicUsize::new(0));
        poll_count(&scope, &runtime, count.clone()).await?;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(
            calls
                .call("child-execution")?
                .ok_or_else(|| anyhow::anyhow!("original call missing"))?
                .revision,
            original.revision
        );
        for variant in 0..8 {
            let mut bad = runtime.clone();
            match variant {
                0 => bad.agent_session_id = None,
                1 => bad.parent_conversation_id = Some("foreign-parent".into()),
                2 => bad.parent_turn_id = None,
                3 => bad.parent_message_id = Some("foreign-parent-message".into()),
                4 => bad.subagent_lineage = None,
                5 => {
                    bad.subagent_lineage
                        .as_mut()
                        .ok_or_else(|| anyhow::anyhow!("original lineage missing"))?
                        .parent_execution_id = Some("foreign-parent-execution".into())
                }
                6 => bad.execution_id = Some("foreign-child-execution".into()),
                _ => {
                    bad.agent_session_id = None;
                    bad.subagent_lineage = None;
                    bad.parent_conversation_id = None;
                    bad.parent_turn_id = None;
                    bad.parent_message_id = None;
                }
            }
            let error = poll_count(&scope, &bad, count.clone()).await.unwrap_err();
            assert!(error.to_string().contains("child execution"));
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
        runtime.agent_session_resume = true;
        assert!(poll_count(&scope, &runtime, count.clone()).await.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let after = calls
            .call("child-execution")?
            .ok_or_else(|| anyhow::anyhow!("original call missing"))?;
        assert_eq!(after.revision, original.revision);
        assert_eq!(after.invocation.status, AgentInvocationStatus::Accepted);
        assert_eq!(fixture.child_records()?, 2);
        Ok(())
    }

    fn readback_invocation(
        execution: &str,
        status: AgentInvocationStatus,
        outcome: Option<AgentInvocationOutcome>,
    ) -> crate::tasks::task_runtime::agent_invocation_store::AgentInvocation {
        use crate::tasks::task_runtime::agent_invocation_store::{
            AgentInvocation, AgentInvocationValue,
        };
        use crate::tasks::task_runtime::work_arrangement::WorkRecordIdentity;
        AgentInvocation {
            owner: WorkRecordIdentity {
                database_id: "database".into(),
                product_data_generation: "generation".into(),
                scope_id: "scope".into(),
                scope_generation: "generation".into(),
                owner_run_id: "root-run".into(),
                owner_conversation_id: "root-conversation".into(),
            },
            revision: 3,
            invocation: AgentInvocationValue {
                producer_epoch: "epoch".into(),
                execution_id: execution.into(),
                session_id: "child-session".into(),
                agent_id: "child-session".into(),
                agent_role: "explorer".into(),
                conversation_id: "child-conversation".into(),
                parent_run_id: "root-run".into(),
                parent_execution_id: Some("root-execution".into()),
                turn_id: "child-turn".into(),
                status,
                outcome,
                result: None,
            },
        }
    }

    #[test]
    fn admission_readback_classifies_duplicate_without_a_second_start() {
        let accepted_input = AgentInvocationInput {
            execution_id: "child-execution".into(),
            session_id: "child-session".into(),
            parent_run_id: "root-run".into(),
            parent_execution_id: Some("root-execution".into()),
            turn_id: "child-turn".into(),
            status: AgentInvocationStatus::Accepted,
            outcome: None,
            result: None,
        };
        let accepted =
            readback_invocation("child-execution", AgentInvocationStatus::Accepted, None);
        assert_eq!(
            classify_recorded_call(&accepted_input, &accepted),
            CallReadback::Duplicate
        );
        let running = readback_invocation("child-execution", AgentInvocationStatus::Running, None);
        assert_eq!(
            classify_recorded_call(&accepted_input, &running),
            CallReadback::Duplicate
        );
        let settled = readback_invocation(
            "child-execution",
            AgentInvocationStatus::Settled,
            Some(AgentInvocationOutcome::Completed),
        );
        assert_eq!(
            classify_recorded_call(&accepted_input, &settled),
            CallReadback::Conflict
        );

        // 同一 execution 被另一个 session/parent 占用是 stale，不是 duplicate。
        let mut foreign = accepted.clone();
        foreign.invocation.session_id = "foreign-session".into();
        assert_eq!(
            classify_recorded_call(&accepted_input, &foreign),
            CallReadback::ForeignOwner
        );

        let settled_input = AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Completed),
            ..accepted_input.clone()
        };
        assert_eq!(
            classify_recorded_call(&settled_input, &settled),
            CallReadback::Duplicate
        );
        let mut other_outcome = settled.clone();
        other_outcome.invocation.outcome = Some(AgentInvocationOutcome::Failed);
        assert_eq!(
            classify_recorded_call(&settled_input, &other_outcome),
            CallReadback::Conflict
        );
    }
}
