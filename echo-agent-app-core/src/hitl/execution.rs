//! HITL请求的原执行收据。只读校验原强owner，不从GUI焦点或全局注册表寻找执行。
use super::HitlRequestScope;
use crate::tasks::task_runtime::TaskRuntimeStore;
use crate::tasks::task_runtime::agent_invocation_store::{
    AgentInvocationStatus, AgentInvocationStore,
};
use echo_agent::{
    error::{ReactError, Result},
    tools::ExternalRunContext,
};
use std::sync::Arc;

/// 只能由实际调用行为scope创建。GUI pending sender保留此值直到原请求结束；
/// 冷数据库行不能重建它，也不能单独把持久Running当作仍可回答。
#[derive(Clone)]
pub struct InvocationHitlReceipt {
    store: Arc<TaskRuntimeStore>,
    database: echo_agent::sqlite::SqliteDatabase,
    generation: String,
    scope: HitlRequestScope,
    execution_id: String,
    session_id: Option<String>,
    cancel: echo_agent::agent::CancellationToken,
}

impl InvocationHitlReceipt {
    pub(crate) fn capture(
        store: Arc<TaskRuntimeStore>,
        scope: HitlRequestScope,
        child: &ExternalRunContext,
    ) -> Result<Self> {
        let database = store
            .sqlite_database()
            .ok_or_else(|| ReactError::Other("HITL original SQL owner unavailable".into()))?;
        let execution_id = child
            .execution_id
            .clone()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                ReactError::Other("HITL original execution identity unavailable".into())
            })?;
        let session_id = child
            .agent_session_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                ReactError::Other("HITL original child session identity unavailable".into())
            })?;
        if scope.workspace_id.as_deref() != Some(store.active_workspace_id().as_str())
            || scope.conversation_id != child.conversation_id
            || scope.run_id != child.run_id
            || scope.turn_id != child.turn_id
            || scope.root_turn_id.as_deref() != Some(execution_id.as_str())
            || child.subagent_lineage.as_ref().is_some_and(|lineage| {
                lineage.task_id.is_some()
                    || lineage.plan_revision.is_some()
                    || lineage.attempt.is_some()
            })
        {
            return Err(ReactError::Other(
                "HITL receipt differs from the actual ordinary child invocation".into(),
            ));
        }
        let cancel = child
            .cancel
            .as_ref()
            .map(|value| value.as_ref().clone())
            .ok_or_else(|| {
                ReactError::Other("HITL original execution cancellation owner unavailable".into())
            })?;
        Ok(Self {
            generation: database.product_data_generation().to_owned(),
            database,
            store,
            scope,
            execution_id,
            session_id: Some(session_id),
            cancel,
        })
    }

    /// 同一原runtime、SQL当前状态和原物理执行仍成立才允许回复。
    /// 函数不发送消息、不认领任务，也不恢复任何执行。
    pub fn is_current(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
        identity: &super::HitlRequestIdentity,
    ) -> Result<bool> {
        if self.cancel.is_cancelled()
            || self.scope.workspace_id.as_deref() != Some(runtime.execution_scope().workspace_id())
            || self.scope.host_generation.as_deref()
                != Some(runtime.workspace_io_receipt().host_generation())
            || !self.scope.accepts(&identity.scope)
            || !self.database.same_owner(&runtime.business_database())
            || self.database.product_data_generation() != self.generation
        {
            return Ok(false);
        }
        if !runtime
            .task_runtime()
            .as_ref()
            .is_some_and(|store| Arc::ptr_eq(store, &self.store))
        {
            return Ok(false);
        }
        let run_id = self
            .scope
            .run_id
            .as_deref()
            .ok_or_else(|| ReactError::Other("HITL original run is absent".into()))?;
        let run = self
            .store
            .get_run(run_id)
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let Some(run) = run else {
            return Ok(false);
        };
        if Some(run.workspace_id.as_str()) != self.scope.workspace_id.as_deref() {
            return Ok(false);
        }
        let Some(session_id) = self.session_id.as_deref() else {
            return Ok(false);
        };
        let calls =
            AgentInvocationStore::locate_session(self.store.clone(), session_id, &self.generation)
                .map_err(|error| ReactError::Other(error.to_string()))?;
        let Some(calls) = calls else {
            return Ok(false);
        };
        let call = calls
            .call(&self.execution_id)
            .map_err(|error| ReactError::Other(error.to_string()))?;
        Ok(call.is_some_and(|call| {
            call.invocation.status == AgentInvocationStatus::Running
                && call.invocation.outcome.is_none()
                && call.invocation.session_id == session_id
                && call.invocation.parent_run_id == run_id
                && Some(call.invocation.conversation_id.as_str())
                    == self.scope.conversation_id.as_deref()
                && Some(call.invocation.turn_id.as_str()) == self.scope.turn_id.as_deref()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::task_runtime::agent_invocation_store::{
        AgentInvocationInput, AgentInvocationOutcome, AgentSessionInput,
    };
    use crate::tasks::task_runtime::{AttendedMode, DomainProfile};

    #[tokio::test]
    async fn child_receipt_uses_ordinary_current_call_and_original_live_owner_without_node_claim()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let conversations = crate::infra::create_conversation_store_in(directory.path())?;
        let states = crate::infra::create_runtime_state_store_in(directory.path())?;
        let agent = crate::agent_handle::AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("controlled-hitl-receipt")
                .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
                .system_prompt("child receipt")
                .build()?,
        );
        let state = crate::api::AppState::from_shared(
            agent,
            None,
            Arc::new(crate::hitl::HitlDispatcher::new()),
            Some(conversations),
            Some(states),
            Default::default(),
            Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
                directory.path().join("mcp.json"),
                Default::default(),
            )),
            crate::product_data_io::ProductDataIoService::new(),
        )?;
        let runtime = state
            .workspace_access()
            .chat_runtime_for_scope("global")
            .await?;
        let store = runtime
            .task_runtime()
            .ok_or_else(|| anyhow::anyhow!("original runtime missing"))?;
        let database = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("original database missing"))?;
        store.create_run(
            "parent",
            "global",
            "parent-conversation",
            "parent-root",
            DomainProfile::General,
            "ordinary work",
            "conversation_turn",
            AttendedMode::Attended,
        )?;
        let calls = AgentInvocationStore::bind(
            store.clone(),
            "parent",
            database.product_data_generation(),
        )?;
        calls.register_session(AgentSessionInput {
            session_id: "child-session".into(),
            agent_id: "child-session".into(),
            agent_role: "explorer".into(),
            conversation_id: "child-session".into(),
        })?;
        let mut input = AgentInvocationInput {
            execution_id: "child-execution".into(),
            session_id: "child-session".into(),
            parent_run_id: "parent".into(),
            parent_execution_id: Some("parent-execution".into()),
            turn_id: "child-turn".into(),
            status: AgentInvocationStatus::Accepted,
            outcome: None,
            result: None,
        };
        let accepted = calls.record_call(input.clone(), 0)?;
        input.status = AgentInvocationStatus::Running;
        let running = calls.record_call(input.clone(), accepted.revision)?;
        let cancel = echo_agent::agent::CancellationToken::new();
        let child = ExternalRunContext {
            agent_session_id: Some("child-session".into()),
            conversation_id: Some("child-session".into()),
            run_id: Some("parent".into()),
            turn_id: Some("child-turn".into()),
            execution_id: Some("child-execution".into()),
            cancel: Some(Arc::new(cancel.clone())),
            ..Default::default()
        };
        let scope = HitlRequestScope {
            workspace_id: Some("global".into()),
            host_generation: Some(runtime.workspace_io_receipt().host_generation().into()),
            conversation_id: child.conversation_id.clone(),
            root_turn_id: child.execution_id.clone(),
            turn_id: child.turn_id.clone(),
            run_id: child.run_id.clone(),
            ..Default::default()
        };
        let receipt = InvocationHitlReceipt::capture(store.clone(), scope.clone(), &child)?;
        let mut request = echo_agent::human_loop::HumanLoopRequest::input("需要子调用确认");
        request.task_id = Some("selection-context-only".into());
        let paired = crate::hitl::pair_request(request, scope.clone())?;
        assert!(receipt.is_current(&runtime, &paired.identity)?);
        let mut wrong_identity = paired.identity.clone();
        wrong_identity.scope.conversation_id = Some("parent-conversation".into());
        assert!(!receipt.is_current(&runtime, &wrong_identity)?);
        let mut wrong_scope = scope.clone();
        wrong_scope.turn_id = Some("another-child-turn".into());
        assert!(InvocationHitlReceipt::capture(store.clone(), wrong_scope, &child).is_err());
        let mut graph_child = child.clone();
        graph_child.subagent_lineage = Some(echo_agent::tools::SubagentLineage {
            task_id: Some("retired-node".into()),
            ..Default::default()
        });
        assert!(
            InvocationHitlReceipt::capture(store.clone(), scope.clone(), &graph_child).is_err()
        );
        let mut wrong = paired.identity.clone();
        wrong.scope.conversation_id = Some("parent-conversation".into());
        assert!(!receipt.is_current(&runtime, &wrong)?);
        let mut changed = child.clone();
        changed.turn_id = Some("another-turn".into());
        assert!(InvocationHitlReceipt::capture(store.clone(), scope.clone(), &changed).is_err());
        input.status = AgentInvocationStatus::Settled;
        input.outcome = Some(AgentInvocationOutcome::Failed);
        calls.record_call(input, running.revision)?;
        assert!(!receipt.is_current(&runtime, &paired.identity)?);
        cancel.cancel();
        assert!(!receipt.is_current(&runtime, &paired.identity)?);
        Ok(())
    }
}
