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
