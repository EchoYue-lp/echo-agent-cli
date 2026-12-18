//! Ordinary tool tests consume the same captured host callbacks as production.
use std::{path::Path, sync::Arc};

use echo_agent::{
    agent::{EventIdentity, ToolInvocation},
    tools::{
        ExternalRunContext, Tool, ToolContext, ToolExecutionScope, ToolParameters, ToolResult,
    },
};

use super::TaskRuntimeStore;

struct Sink;
impl crate::chat_driver::ChatSink for Sink {
    fn on_event(&self, _: crate::chat_driver::ChatDriverEvent) -> bool {
        true
    }
}

pub(super) struct CapturedToolCall {
    pub(super) scope: Arc<dyn ToolExecutionScope>,
    pub(super) context: ToolContext,
    _lifecycle: Arc<crate::runtime::ApplicationLifecycleRetention>,
}

impl CapturedToolCall {
    pub(super) fn capture(
        store: Arc<TaskRuntimeStore>,
        identity: &EventIdentity,
        data_root: &Path,
        working_dir: &Path,
        call_id: &str,
        invocation: ToolInvocation,
        child: Option<&ExternalRunContext>,
    ) -> anyhow::Result<Self> {
        let lifecycle = store.test_resource_scope();
        store
            .bind_workspace_io_identity(crate::workspace::WorkspaceIoIdentity::global(data_root))?;
        let receipt = crate::state::ScopedWorkspaceIoReceipt::global_for_test(data_root);
        let resources = Arc::new(crate::chat_resources::ChatResources {
            notification_source: None,
            execution_scope: crate::workspace::WorkspaceExecutionScope::global(data_root),
            workspace_io_receipt: Some(receipt.clone()),
            pool: None,
            store: Some(store),
            sink: Arc::new(Sink),
            webhook_emitter: None,
            conv_id: identity.conversation_id.as_ref().map(ToString::to_string),
            root_message_id: identity
                .message_id
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            attachments: Vec::new(),
            cancel: echo_agent::agent::CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let scope = match child {
            Some(child) => crate::chat_resources::ChatToolExecutionScope::capture_child(
                resources,
                identity.clone(),
                child,
            ),
            None => crate::chat_resources::ChatToolExecutionScope::capture_root(
                resources,
                identity.clone(),
            ),
        }
        .map_err(anyhow::Error::msg)?;
        let context = ToolContext {
            tool_execution_scope: Some(scope.clone()),
            canonical_invocation: Some(Arc::new(invocation)),
            working_dir: Some(working_dir.to_path_buf()),
            resource_guards: receipt.invocation().resource_guards(),
            conversation_id: identity.conversation_id.as_ref().map(ToString::to_string),
            message_id: identity.message_id.as_ref().map(ToString::to_string),
            run_id: identity.run_id.as_ref().map(ToString::to_string),
            turn_id: Some(identity.turn_id.to_string()),
            execution_id: identity.execution_id.as_ref().map(ToString::to_string),
            call_id: Some(call_id.into()),
            agent_session_id: child.and_then(|value| value.agent_session_id.clone()),
            parent_conversation_id: child.and_then(|value| value.parent_conversation_id.clone()),
            parent_turn_id: child.and_then(|value| value.parent_turn_id.clone()),
            parent_message_id: child.and_then(|value| value.parent_message_id.clone()),
            agent_session_resume: child.is_some_and(|value| value.agent_session_resume),
            subagent_lineage: child.and_then(|value| value.subagent_lineage.clone()),
            ..Default::default()
        };
        Ok(Self {
            scope,
            context,
            _lifecycle: lifecycle,
        })
    }

    pub(super) async fn execute(
        &self,
        tool: &dyn Tool,
        parameters: ToolParameters,
    ) -> echo_agent::error::Result<ToolResult> {
        let invocation = self
            .context
            .canonical_invocation
            .as_deref()
            .ok_or_else(|| {
                echo_agent::error::ReactError::Other("captured test invocation missing".into())
            })?;
        self.scope.before_effect(&self.context, invocation).await?;
        let result = self
            .scope
            .scope(
                &self.context,
                tool.execute_with_context(parameters, &self.context),
            )
            .await?;
        self.scope.terminal_result(&self.context, &result).await?;
        Ok(result)
    }
}
