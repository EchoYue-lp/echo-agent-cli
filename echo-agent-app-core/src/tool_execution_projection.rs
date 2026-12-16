//! Read-only notifications for tool results saved by the execution owner.
//!
//! Canonical events validate or query the original SQLite row. They never
//! create, complete or retire a tool call on behalf of an async consumer.

use crate::chat_driver::ChatDriverEvent;
use crate::chat_event_log::{ChatEventEnvelope, ChatEventLog};
use crate::tasks::task_runtime::TaskRuntimeStore;
use crate::tasks::task_runtime::executor::{ExecEvent, ExecEventScope};
use crate::tasks::task_runtime::types::RuntimeEventKind;
use crate::tool_execution::{
    ToolExecutionError, ToolExecutionOwner, ToolExecutionRepository, ToolExecutionStart,
    ToolExecutionStatus, ToolExecutionSummary,
};
use echo_agent::agent::{AgentEvent, ToolInvocation};
use echo_agent::tools::ToolResult;
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

#[derive(Debug, thiserror::Error)]
pub enum ToolExecutionProjectionError {
    #[error("invalid {event} projection payload: {message}")]
    InvalidPayload {
        event: &'static str,
        message: String,
    },
    #[error(transparent)]
    Repository(#[from] ToolExecutionError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolExecutionProjectionKind {
    Started,
    Finished,
}

#[derive(Debug, Clone)]
pub struct ToolExecutionProjectionUpdate {
    pub kind: ToolExecutionProjectionKind,
    pub agent: String,
    pub summary: ToolExecutionSummary,
}

#[derive(Clone, Copy)]
pub struct SubagentToolStart<'a> {
    pub workspace_id: &'a str,
    pub subagent_run_id: &'a str,
    pub conversation_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub call_id: &'a str,
    pub invocation: &'a ToolInvocation,
    pub agent: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolStartedPayload {
    call_id: String,
    invocation: ToolInvocation,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCompletedPayload {
    call_id: String,
    name: String,
    result: ToolResult,
}

/// Read-only adapter from canonical notifications to current tool detail.
pub struct ToolExecutionProjector {
    repository: Arc<ToolExecutionRepository>,
    notified: Mutex<HashSet<(String, ToolExecutionProjectionKind)>>,
}

/// One original producer identity and its existing retirement/I/O receipt.
/// This value is transient: address caches retain IDs, never a permanent host.
#[derive(Clone)]
pub(crate) struct ToolProjectionOwner {
    pub(crate) repository: Arc<ToolExecutionRepository>,
    pub(crate) task_runtime: Option<Arc<TaskRuntimeStore>>,
    pub(crate) chat_events: Arc<ChatEventLog>,
    _retention: echo_agent::tools::InvocationResourceGuard,
}

impl ToolProjectionOwner {
    pub(crate) fn capture(
        runtime: &crate::state::ScopedChatRuntime,
    ) -> Result<Self, ToolExecutionProjectionError> {
        let invalid = |message: &str| ToolExecutionProjectionError::InvalidPayload {
            event: "tool_projection_owner",
            message: message.to_owned(),
        };
        let database = runtime.business_database();
        let workspace_id = runtime.execution_scope().workspace_id();
        let repository = runtime.tool_executions();
        let task_runtime = runtime.task_runtime();
        let chat_events = runtime.chat_events();
        let receipt = runtime.workspace_io_receipt();
        if database.workspace_id() != Some(workspace_id)
            || receipt.workspace_id() != workspace_id
            || !repository.shares_database_owner(&database)?
        {
            return Err(invalid(
                "captured tool projection owners belong to different scopes or databases",
            ));
        }
        let journal_database = chat_events.sqlite_database().map_err(|error| {
            ToolExecutionProjectionError::InvalidPayload {
                event: "tool_projection_owner",
                message: error.to_string(),
            }
        })?;
        if !journal_database.same_owner(&database) {
            return Err(invalid(
                "captured tool projection journal belongs to another database",
            ));
        }
        if let Some(store) = task_runtime.as_ref()
            && (store.active_workspace_id() != workspace_id
                || !store
                    .sqlite_database()
                    .is_some_and(|owner| owner.same_owner(&database)))
        {
            return Err(invalid(
                "captured tool projection TaskRuntime belongs to another owner",
            ));
        }
        Ok(Self::retained(
            repository,
            task_runtime,
            chat_events,
            receipt,
        ))
    }

    pub(crate) fn retained<R: Send + Sync + 'static>(
        repository: Arc<ToolExecutionRepository>,
        task_runtime: Option<Arc<TaskRuntimeStore>>,
        chat_events: Arc<ChatEventLog>,
        receipt: R,
    ) -> Self {
        Self {
            repository,
            task_runtime,
            chat_events,
            _retention: echo_agent::tools::InvocationResourceGuard::new(receipt),
        }
    }

    pub(crate) fn database_id(&self) -> Result<String, ToolExecutionProjectionError> {
        self.repository
            .database_id()
            .map(str::to_owned)
            .map_err(Into::into)
    }
}

impl ToolExecutionProjector {
    pub fn new(
        repository: Arc<ToolExecutionRepository>,
        _task_runtime_store: Option<Arc<TaskRuntimeStore>>,
    ) -> Self {
        Self {
            repository,
            notified: Mutex::new(HashSet::new()),
        }
    }

    pub fn project_envelope(
        &self,
        envelope: &ChatEventEnvelope,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        match &envelope.payload {
            ChatDriverEvent::Agent(event) => {
                self.project_agent_envelope(&envelope.workspace_id, event)
            }
            ChatDriverEvent::Execution(event) => self.project_execution_event_for_conversation(
                event,
                envelope.conversation_id.as_deref(),
            ),
            _ => Ok(Vec::new()),
        }
    }

    /// Observe the original invocation envelope; Goal acceptance is not a tool projection.
    pub fn project_agent_envelope(
        &self,
        workspace_id: &str,
        event: &echo_agent::agent::EventEnvelope,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        self.project_agent_event_for_owner(
            workspace_id,
            &event.payload,
            event.conversation_id.as_ref().map(|value| value.as_str()),
            event
                .message_id
                .as_ref()
                .map(|value| value.as_str())
                .unwrap_or(event.turn_id.as_str()),
            event.run_id.as_ref().map(|value| value.as_str()),
        )
    }

    /// Fixture-only validation of retained notifications against already-saved
    /// rows. This does not reconstruct tool state from a change window.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn rebuild_from_retained(
        &self,
        envelopes: &[ChatEventEnvelope],
    ) -> Result<(), ToolExecutionProjectionError> {
        for envelope in envelopes {
            match self.project_envelope(envelope) {
                Ok(_) => {}
                Err(ToolExecutionProjectionError::Repository(ToolExecutionError::NotFound(
                    call_id,
                ))) => {
                    tracing::warn!(
                        %call_id,
                        sequence = envelope.sequence,
                        "retained chat replay lacks the tool start needed to rebuild detail"
                    );
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn project_agent_event(
        &self,
        workspace_id: &str,
        event: &AgentEvent,
        conversation_id: Option<&str>,
        message_id: &str,
        turn_id: &str,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        self.project_agent_event_for_owner(
            workspace_id,
            event,
            conversation_id,
            message_id,
            Some(turn_id),
        )
    }

    fn project_agent_event_for_owner(
        &self,
        workspace_id: &str,
        event: &AgentEvent,
        conversation_id: Option<&str>,
        message_id: &str,
        run_id: Option<&str>,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        let owner = ToolExecutionOwner::Chat {
            message_id: message_id.to_string(),
        };
        match event {
            AgentEvent::ToolCall {
                call_id,
                invocation,
            } => self.observe_started(
                ToolExecutionStart {
                    workspace_id,
                    owner,
                    conversation_id,
                    run_id,
                    call_id,
                    invocation,
                },
                "echo-assistant",
            ),
            AgentEvent::ToolResult {
                call_id,
                name,
                result,
            } => self.observe_finished(
                workspace_id,
                &owner,
                call_id,
                name,
                result,
                "echo-assistant",
            ),
            // The original execution scope saves eligible stream chunks and
            // the final guarded result; notifications never write them again.
            AgentEvent::ToolStream { .. } => Ok(Vec::new()),
            AgentEvent::Cancelled | AgentEvent::Error { .. } | AgentEvent::FinalAnswer(_) => {
                self.observe_settled_owner(workspace_id, &owner, "echo-assistant")
            }
            _ => Ok(Vec::new()),
        }
    }

    pub fn project_execution_event(
        &self,
        event: &ExecEvent,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        self.project_execution_event_for_conversation(event, None)
    }

    pub fn project_execution_event_for_conversation(
        &self,
        event: &ExecEvent,
        _known_conversation_id: Option<&str>,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        if event.scope != ExecEventScope::Subagent {
            return Ok(Vec::new());
        }
        let Some(subagent_run_id) = event.execution_id.as_deref() else {
            return Err(invalid_payload(
                "subagent event",
                "subagent_run_id is missing",
            ));
        };
        let owner = ToolExecutionOwner::Subagent {
            subagent_run_id: subagent_run_id.to_string(),
        };
        let agent = event.agent.as_deref().unwrap_or("echo-assistant");

        match event.event {
            RuntimeEventKind::ToolStarted => {
                let payload = decode_payload::<ToolStartedPayload>(&event.payload, "tool_started")?;
                let conversation_id = event
                    .framework_event
                    .as_ref()
                    .and_then(|metadata| metadata.child_conversation_id.as_deref())
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        invalid_payload(
                            "execution event",
                            "original child conversation identity is missing",
                        )
                    })?;
                self.observe_started(
                    ToolExecutionStart {
                        workspace_id: &event.workspace_id,
                        owner,
                        conversation_id: Some(conversation_id),
                        run_id: Some(&event.run_id),
                        call_id: &payload.call_id,
                        invocation: &payload.invocation,
                    },
                    agent,
                )
            }
            RuntimeEventKind::ToolCompleted => {
                let payload =
                    decode_payload::<ToolCompletedPayload>(&event.payload, "tool_completed")?;
                self.verify_child_conversation(event, &owner)?;
                self.observe_finished(
                    &event.workspace_id,
                    &owner,
                    &payload.call_id,
                    &payload.name,
                    &payload.result,
                    agent,
                )
            }
            RuntimeEventKind::Cancelled
            | RuntimeEventKind::TimedOut
            | RuntimeEventKind::Completed
            | RuntimeEventKind::Failed => {
                self.observe_settled_owner(&event.workspace_id, &owner, agent)
            }
            _ => Ok(Vec::new()),
        }
    }

    pub fn terminate_chat(
        &self,
        workspace_id: &str,
        message_id: &str,
        _status: ToolExecutionStatus,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        self.observe_settled_owner(
            workspace_id,
            &ToolExecutionOwner::Chat {
                message_id: message_id.to_string(),
            },
            "echo-assistant",
        )
    }

    pub fn project_subagent_started(
        &self,
        start: SubagentToolStart<'_>,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        self.observe_started(
            ToolExecutionStart {
                workspace_id: start.workspace_id,
                owner: ToolExecutionOwner::Subagent {
                    subagent_run_id: start.subagent_run_id.to_owned(),
                },
                conversation_id: start.conversation_id,
                run_id: start.run_id,
                call_id: start.call_id,
                invocation: start.invocation,
            },
            start.agent,
        )
    }

    pub fn project_subagent_completed(
        &self,
        workspace_id: &str,
        subagent_run_id: &str,
        call_id: &str,
        name: &str,
        result: &ToolResult,
        agent: &str,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        let owner = ToolExecutionOwner::Subagent {
            subagent_run_id: subagent_run_id.to_string(),
        };
        self.observe_finished(workspace_id, &owner, call_id, name, result, agent)
    }

    pub fn terminate_subagent(
        &self,
        workspace_id: &str,
        subagent_run_id: &str,
        _status: ToolExecutionStatus,
        agent: &str,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        self.observe_settled_owner(
            workspace_id,
            &ToolExecutionOwner::Subagent {
                subagent_run_id: subagent_run_id.to_string(),
            },
            agent,
        )
    }

    fn ensure_name_matches(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        call_id: &str,
        name: &str,
        event: &'static str,
    ) -> Result<(), ToolExecutionProjectionError> {
        let summary = self
            .repository
            .checked_summary_for(workspace_id, owner, call_id)?
            .ok_or_else(|| ToolExecutionError::NotFound(call_id.to_string()))?;
        if summary.name == name {
            Ok(())
        } else {
            Err(invalid_payload(
                event,
                format!(
                    "tool name {name:?} conflicts with persisted name {:?}",
                    summary.name
                ),
            ))
        }
    }

    fn observe_started(
        &self,
        start: ToolExecutionStart<'_>,
        agent: &str,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        Ok(self
            .repository
            .observe_start(start)?
            .map(|summary| self.notify_once(ToolExecutionProjectionKind::Started, agent, summary))
            .unwrap_or_default())
    }

    fn observe_finished(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        call_id: &str,
        name: &str,
        result: &ToolResult,
        agent: &str,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        self.ensure_name_matches(workspace_id, owner, call_id, name, "tool_result")?;
        let summary = self
            .repository
            .observe_result(workspace_id, owner, call_id, result)?;
        Ok(self.notify_once(ToolExecutionProjectionKind::Finished, agent, summary))
    }

    fn verify_child_conversation(
        &self,
        event: &ExecEvent,
        owner: &ToolExecutionOwner,
    ) -> Result<(), ToolExecutionProjectionError> {
        let expected = event
            .framework_event
            .as_ref()
            .and_then(|metadata| metadata.child_conversation_id.as_deref())
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                invalid_payload(
                    "execution event",
                    "original child conversation identity is missing",
                )
            })?;
        let Some(call_id) = event
            .payload
            .get("call_id")
            .and_then(serde_json::Value::as_str)
        else {
            return Err(invalid_payload(
                "execution event",
                "tool call identity is missing",
            ));
        };
        let summary = self
            .repository
            .checked_summary_for(&event.workspace_id, owner, call_id)?
            .ok_or_else(|| ToolExecutionError::NotFound(call_id.to_owned()))?;
        if summary.conversation_id.as_deref() != Some(expected) {
            return Err(invalid_payload(
                "execution event",
                "child conversation does not match the original saved tool owner",
            ));
        }
        Ok(())
    }

    fn observe_settled_owner(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        agent: &str,
    ) -> Result<Vec<ToolExecutionProjectionUpdate>, ToolExecutionProjectionError> {
        Ok(self
            .repository
            .settled_for_owner(workspace_id, owner)?
            .into_iter()
            .flat_map(|summary| {
                self.notify_once(ToolExecutionProjectionKind::Finished, agent, summary)
            })
            .collect())
    }

    fn notify_once(
        &self,
        kind: ToolExecutionProjectionKind,
        agent: &str,
        summary: ToolExecutionSummary,
    ) -> Vec<ToolExecutionProjectionUpdate> {
        let mut notified = self
            .notified
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if notified.insert((summary.detail_ref.clone(), kind)) {
            vec![projection_update(kind, agent, summary)]
        } else {
            Vec::new()
        }
    }
}

fn projection_update(
    kind: ToolExecutionProjectionKind,
    agent: &str,
    summary: ToolExecutionSummary,
) -> ToolExecutionProjectionUpdate {
    ToolExecutionProjectionUpdate {
        kind,
        agent: agent.to_string(),
        summary,
    }
}

fn invalid_payload(
    event: &'static str,
    message: impl Into<String>,
) -> ToolExecutionProjectionError {
    ToolExecutionProjectionError::InvalidPayload {
        event,
        message: message.into(),
    }
}

fn decode_payload<T: serde::de::DeserializeOwned>(
    payload: &serde_json::Value,
    event: &'static str,
) -> Result<T, ToolExecutionProjectionError> {
    serde_json::from_value(payload.clone())
        .map_err(|error| invalid_payload(event, error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::agent::ToolInvocationRewrite;
    use echo_agent::tools::{ToolFailure, ToolFailureCategory, ToolOutputChannel, ToolStreamEvent};

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            requested_name: "run".to_string(),
            requested_args: serde_json::json!({"command": "build"}),
            name: "shell".to_string(),
            args: serde_json::json!({"command": "./build"}),
            rewrites: vec![ToolInvocationRewrite::Approval],
        }
    }

    fn tool_started(run_id: &str) -> ExecEvent {
        let mut event = ExecEvent::invocation(
            "workspace-1",
            "conversation-1",
            run_id,
            format!("{run_id}:task-1:1:1"),
            RuntimeEventKind::ToolStarted,
            serde_json::json!({
                "call_id": "call-1",
                "invocation": invocation(),
            }),
        );
        event.framework_event = Some(
            crate::tasks::task_runtime::executor::SubagentEventMetadata {
                schema_version: 1,
                event_id: "child-tool-start".into(),
                content_hash: "validated-at-source".into(),
                sequence: 1,
                stream_id: "child-stream".into(),
                turn_id: "child-turn".into(),
                message_id: None,
                execution_id: event.execution_id.clone().unwrap_or_default(),
                parent_event_id: None,
                timestamp: "2026-11-17T00:00:00Z".into(),
                parent_agent: "coordinator".into(),
                agent_name: "reader".into(),
                agent_session_id: Some("child-session".into()),
                child_conversation_id: Some("conversation-1".into()),
                child_turn_id: Some("child-turn".into()),
                child_message_id: None,
                parent_execution_id: None,
                agent_path: None,
            },
        );
        event
    }

    #[test]
    fn agent_projection_preserves_rewrite_and_rich_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        repository.project_start(
            "workspace-1",
            ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            Some("conversation-1"),
            Some("turn-1"),
            "call-1",
            &invocation(),
        )?;
        let started = projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolCall {
                call_id: "call-1".to_string(),
                invocation: invocation(),
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        assert_eq!(started.len(), 1);
        let started = started.first().ok_or("started projection missing")?;

        let mut result = ToolResult::error("deadline exceeded");
        result.failure = Some(ToolFailure::new(ToolFailureCategory::Timeout));
        result.data = Some(serde_json::json!({"retry_after_ms": 1000}));
        result.truncated = true;
        result
            .metadata
            .insert("attempt".to_string(), "1".to_string());
        repository.project_finish(
            "workspace-1",
            &ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            "call-1",
            &result,
        )?;
        projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolResult {
                call_id: "call-1".to_string(),
                name: "shell".to_string(),
                result,
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;

        let detail = repository.detail_manifest("workspace-1", &started.summary.detail_ref)?;
        assert_eq!(detail.invocation.requested_name, "run");
        assert_eq!(detail.invocation.name, "shell");
        assert_eq!(detail.invocation.rewrites.len(), 1);
        let result = detail.result.ok_or("terminal result missing")?;
        assert_eq!(
            result.failure.map(|failure| failure.category),
            Some(ToolFailureCategory::Timeout)
        );
        assert_eq!(
            result.data,
            Some(serde_json::json!({"retry_after_ms": 1000}))
        );
        assert!(result.truncated);
        Ok(())
    }

    #[test]
    fn agent_stream_notifications_do_not_write_tool_body() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        repository.project_start(
            "workspace-1",
            ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            Some("conversation-1"),
            Some("turn-1"),
            "call-stream",
            &invocation(),
        )?;
        let started = projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolCall {
                call_id: "call-stream".to_string(),
                invocation: invocation(),
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        let started = started.first().ok_or("started projection missing")?;
        let updates = projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolStream {
                call_id: "call-stream".to_string(),
                name: "shell".to_string(),
                event: ToolStreamEvent::Output {
                    channel: ToolOutputChannel::Stdout,
                    chunk: "live output".to_string(),
                },
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        assert!(updates.is_empty());
        let detail = repository.detail_manifest("workspace-1", &started.summary.detail_ref)?;
        assert_eq!(detail.status, ToolExecutionStatus::Running);
        assert!(detail.result.is_none());
        let page = repository.read_output("workspace-1", &started.summary.detail_ref, None, 64)?;
        assert!(
            page.chunks.is_empty(),
            "notification cannot write the producer body"
        );
        assert!(!page.complete);
        repository.project_finish(
            "workspace-1",
            &ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            "call-stream",
            &ToolResult::success("live output"),
        )?;
        let page = repository.read_output("workspace-1", &started.summary.detail_ref, None, 64)?;
        assert_eq!(
            page.chunks.first().map(|chunk| chunk.text.as_str()),
            Some("live output")
        );
        assert!(page.complete);
        Ok(())
    }

    #[test]
    fn runtime_tool_output_notification_preserves_the_saved_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        repository.project_start(
            "workspace-1",
            ToolExecutionOwner::Subagent {
                subagent_run_id: "run-1:task-1:1:1".into(),
            },
            Some("conversation-1"),
            Some("run-1"),
            "call-1",
            &invocation(),
        )?;
        let started = projector.project_execution_event_for_conversation(
            &tool_started("run-1"),
            Some("conversation-1"),
        )?;
        let started = started.first().ok_or("started projection missing")?;
        let output = ExecEvent::invocation(
            "workspace-1",
            "conversation-1",
            "run-1",
            "run-1:task-1:1:1",
            RuntimeEventKind::ToolOutput,
            serde_json::json!({
                "call_id": "call-1",
                "name": "shell",
                "channel": "stderr",
                "chunk": "warning",
            }),
        );
        assert!(
            projector
                .project_execution_event_for_conversation(&output, Some("conversation-1"))?
                .is_empty()
        );
        let page = repository.read_output("workspace-1", &started.summary.detail_ref, None, 64)?;
        assert!(page.chunks.is_empty());
        assert!(!page.complete);
        let saved = repository
            .checked_summary_for(
                "workspace-1",
                &ToolExecutionOwner::Subagent {
                    subagent_run_id: "run-1:task-1:1:1".into(),
                },
                "call-1",
            )?
            .ok_or("original child start missing")?;
        assert_eq!(saved.conversation_id.as_deref(), Some("conversation-1"));
        assert_eq!(saved.status, ToolExecutionStatus::Running);
        Ok(())
    }

    #[test]
    fn unowned_child_start_notification_does_not_create_a_tool_row()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        assert!(
            projector
                .project_execution_event(&tool_started("missing-run"))?
                .is_empty()
        );
        assert!(
            repository
                .summaries_for_conversation("workspace-1", "conversation-1")
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn parent_terminal_notification_cannot_settle_a_physical_tool()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        repository.project_start(
            "workspace-1",
            ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            Some("conversation-1"),
            Some("turn-1"),
            "call-1",
            &invocation(),
        )?;
        projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolCall {
                call_id: "call-1".to_string(),
                invocation: invocation(),
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        let updates = projector.project_agent_event(
            "workspace-1",
            &AgentEvent::error_message("test", "provider failed"),
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        assert!(updates.is_empty());
        assert_eq!(
            repository
                .checked_summary_for(
                    "workspace-1",
                    &ToolExecutionOwner::Chat {
                        message_id: "message-1".into(),
                    },
                    "call-1"
                )?
                .map(|summary| summary.status),
            Some(ToolExecutionStatus::Running)
        );
        Ok(())
    }

    #[test]
    fn duplicate_subagent_observers_do_not_reemit_the_same_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);

        let tool_invocation = invocation();
        let start = SubagentToolStart {
            workspace_id: "workspace-1",
            subagent_run_id: "subagent-run-1",
            conversation_id: Some("conversation-1"),
            run_id: Some("run-1"),
            call_id: "call-1",
            invocation: &tool_invocation,
            agent: "explorer",
        };
        repository.project_start(
            start.workspace_id,
            ToolExecutionOwner::Subagent {
                subagent_run_id: start.subagent_run_id.into(),
            },
            start.conversation_id,
            start.run_id,
            start.call_id,
            start.invocation,
        )?;
        let first = projector.project_subagent_started(start)?;
        let replay = projector.project_subagent_started(start)?;
        assert_eq!(first.len(), 1);
        assert!(replay.is_empty());

        let result = ToolResult::success("done");
        repository.project_finish(
            "workspace-1",
            &ToolExecutionOwner::Subagent {
                subagent_run_id: "subagent-run-1".into(),
            },
            "call-1",
            &result,
        )?;
        let first = projector.project_subagent_completed(
            "workspace-1",
            "subagent-run-1",
            "call-1",
            "shell",
            &result,
            "explorer",
        )?;
        let replay = projector.project_subagent_completed(
            "workspace-1",
            "subagent-run-1",
            "call-1",
            "shell",
            &result,
            "explorer",
        )?;
        assert_eq!(first.len(), 1);
        assert!(replay.is_empty());
        Ok(())
    }
}
