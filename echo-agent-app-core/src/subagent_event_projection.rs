//! EKO projection of framework-owned Subagent execution envelopes.
//!
//! The framework owns attempt identity, ordering, replay, and terminal
//! reconciliation. This module adds only EKO workspace addressing, commits the
//! resulting [`ExecEvent`] to the existing [`ChatEventLog`] for display.
//! Tool results are saved by their execution callbacks; this observer only
//! reads existing tool summaries and never replays events into business state.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use echo_agent::agent::{StreamId, validate_envelope_trajectory};
use echo_agent::subagent::{
    SubagentEvent, SubagentEventBus, SubagentEventEnvelope, SubagentEventGap, SubagentEventReplay,
    SubagentStatus,
};

use crate::chat_driver::ChatDriverEvent;
use crate::chat_event_log::{
    ChatEventEnvelope, ChatEventLog, ChatEventLogError, ProjectedEventLiveDelivery,
};
use crate::foreground_turn::ForegroundTurnControl;
#[cfg(test)]
use crate::foreground_turn::ForegroundTurnSurface;
use crate::tasks::task_runtime::executor::{ExecEvent, SubagentEventMetadata};
use crate::tasks::task_runtime::{RuntimeEventKind, TaskRuntimeStore};
use crate::tool_execution::ToolExecutionRepository;
use crate::tool_execution_projection::{ToolExecutionProjectionUpdate, ToolProjectionOwner};
use crate::workspace::runtime::WorkspaceRuntimeRegistry;

const MAX_TRACKED_STREAMS: usize = 1024;
const MAX_COMMITTED_PROJECTION_REPLAY: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectionAddress {
    database_id: String,
    workspace_id: String,
    conversation_id: String,
    root_turn_id: String,
    run_id: String,
    execution_id: String,
    product_data_generation: String,
    producer_epoch: String,
    source_turn_id: String,
    source_run_id: Option<String>,
    source_message_id: Option<String>,
    invocation: echo_agent::subagent::SubagentInvocationIdentity,
}

struct ResolvedProjectionAddress {
    address: ProjectionAddress,
    owner: ToolProjectionOwner,
}

#[cfg(test)]
struct OwnerCaptureBarrier {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[derive(Debug, Default)]
struct ProjectionState {
    cursors: HashMap<String, u64>,
    addresses: HashMap<String, ProjectionAddress>,
    stream_order: VecDeque<String>,
}

impl ProjectionState {
    fn remember(&mut self, stream_id: &str, sequence: u64, address: ProjectionAddress) {
        self.cursors.insert(stream_id.to_string(), sequence);
        self.addresses.insert(stream_id.to_string(), address);
        if !self
            .stream_order
            .iter()
            .any(|candidate| candidate == stream_id)
        {
            self.stream_order.push_back(stream_id.to_string());
        }
        while self.stream_order.len() > MAX_TRACKED_STREAMS {
            if let Some(retired) = self.stream_order.pop_front() {
                self.cursors.remove(&retired);
                self.addresses.remove(&retired);
            }
        }
    }
}

/// One committed product event and its existing secondary tool projection.
#[derive(Debug, Clone)]
pub struct ProjectedSubagentEvent {
    pub envelope: ChatEventEnvelope,
    pub tool_updates: Vec<ToolExecutionProjectionUpdate>,
    // Only the delivery result is retained in the bounded replay window.
    // The original log and its host receipt are released after commit/delivery.
    live_delivery: Option<ProjectedEventLiveDelivery>,
}

/// Optional notification adapter over tool rows already saved by execution.
/// No pending write debt or replay is needed: missed UI updates can read the
/// current row, and observer failure cannot leave an invocation Running.
struct ObservedToolExecutionProjection {
    repository: Arc<ToolExecutionRepository>,
}

impl ObservedToolExecutionProjection {
    fn new(repository: Arc<ToolExecutionRepository>) -> Self {
        Self { repository }
    }

    fn project_envelope(&self, envelope: &ChatEventEnvelope) -> Vec<ToolExecutionProjectionUpdate> {
        self.project_envelope_with(&self.repository, envelope)
    }

    fn project_envelope_with(
        &self,
        repository: &ToolExecutionRepository,
        envelope: &ChatEventEnvelope,
    ) -> Vec<ToolExecutionProjectionUpdate> {
        match observed_tool_updates(repository, envelope) {
            Ok(updates) => updates,
            Err(error) => {
                tracing::warn!(%error, event_id=%envelope.event_id,
                    "optional tool notification could not read its original result");
                Vec::new()
            }
        }
    }
}

fn observed_tool_updates(
    repository: &ToolExecutionRepository,
    envelope: &ChatEventEnvelope,
) -> Result<Vec<ToolExecutionProjectionUpdate>, String> {
    use crate::tool_execution::{ToolExecutionOwner, ToolExecutionStatus};
    use crate::tool_execution_projection::ToolExecutionProjectionKind;
    use echo_agent::agent::AgentEvent;

    let (owner, call_id, finished, agent) = match &envelope.payload {
        ChatDriverEvent::Agent(event) => {
            let owner = ToolExecutionOwner::Chat {
                message_id: event
                    .message_id
                    .as_ref()
                    .map(|id| id.as_str())
                    .unwrap_or(event.turn_id.as_str())
                    .to_owned(),
            };
            match &event.payload {
                AgentEvent::ToolCall { call_id, .. } => {
                    (owner, call_id.as_str(), false, "echo-assistant")
                }
                AgentEvent::ToolResult { call_id, .. } => {
                    (owner, call_id.as_str(), true, "echo-assistant")
                }
                _ => return Ok(Vec::new()),
            }
        }
        ChatDriverEvent::Execution(event) => {
            if event.scope != crate::tasks::task_runtime::executor::ExecEventScope::Subagent {
                return Ok(Vec::new());
            }
            let execution = event
                .execution_id
                .as_deref()
                .ok_or("tool notification has no original invocation")?;
            let owner = ToolExecutionOwner::Subagent {
                subagent_run_id: execution.to_owned(),
            };
            let finished = match event.event {
                RuntimeEventKind::ToolStarted => false,
                RuntimeEventKind::ToolCompleted => true,
                _ => return Ok(Vec::new()),
            };
            let call_id = event
                .payload
                .get("call_id")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or("tool notification has no call identity")?;
            (
                owner,
                call_id,
                finished,
                event.agent.as_deref().unwrap_or("echo-assistant"),
            )
        }
        _ => return Ok(Vec::new()),
    };
    let Some(summary) = repository
        .checked_summary_for(&envelope.workspace_id, &owner, call_id)
        .map_err(|error| error.to_string())?
    else {
        // Display events cannot create missing business facts.
        return Ok(Vec::new());
    };
    let original_conversation = match &envelope.payload {
        ChatDriverEvent::Execution(event) => event
            .framework_event
            .as_ref()
            .and_then(|metadata| metadata.child_conversation_id.as_deref())
            .or(envelope.conversation_id.as_deref()),
        _ => envelope.conversation_id.as_deref(),
    };
    if summary.conversation_id.as_deref() != original_conversation {
        return Err("tool notification differs from its original execution conversation".into());
    }
    if finished && summary.status == ToolExecutionStatus::Running {
        return Ok(Vec::new());
    }
    // A late start must display the current terminal row, never regress it.
    let kind = if summary.status == ToolExecutionStatus::Running {
        ToolExecutionProjectionKind::Started
    } else {
        ToolExecutionProjectionKind::Finished
    };
    Ok(vec![ToolExecutionProjectionUpdate {
        kind,
        agent: agent.to_owned(),
        summary,
    }])
}

/// App-core boundary for EKO-native TaskRuntime execution events that do not
/// originate from a framework Subagent envelope (for example run-level and
/// primary-direct task events).
pub struct JournaledExecutionProjector {
    chat_events: Arc<ChatEventLog>,
    task_runtime: Arc<TaskRuntimeStore>,
    tool_projector: ObservedToolExecutionProjection,
}

impl JournaledExecutionProjector {
    pub fn new(
        chat_events: Arc<ChatEventLog>,
        tool_executions: Arc<ToolExecutionRepository>,
        task_runtime: Arc<TaskRuntimeStore>,
    ) -> Self {
        Self {
            chat_events,
            task_runtime: task_runtime.clone(),
            tool_projector: ObservedToolExecutionProjection::new(tool_executions),
        }
    }

    pub fn project(
        &self,
        event: ExecEvent,
    ) -> Result<ProjectedSubagentEvent, SubagentEventProjectionError> {
        let run = self
            .task_runtime
            .get_run(&event.run_id)
            .map_err(|error| SubagentEventProjectionError::TaskRuntime(error.to_string()))?
            .ok_or_else(|| {
                SubagentEventProjectionError::AddressUnavailable(format!(
                    "TaskRun '{}' was not found",
                    event.run_id
                ))
            })?;
        if run.workspace_id != event.workspace_id || run.conversation_id != event.conversation_id {
            return Err(SubagentEventProjectionError::InvalidIdentity(
                "TaskRuntime execution event address conflicts with its run".to_string(),
            ));
        }
        let envelope = self.chat_events.append(
            &run.workspace_id,
            Some(&run.conversation_id),
            &run.root_message_id,
            ChatDriverEvent::Execution(Box::new(event)),
        )?;
        let tool_updates = self.tool_projector.project_envelope(&envelope);
        Ok(ProjectedSubagentEvent {
            envelope,
            tool_updates,
            live_delivery: None,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SubagentEventProjectionError {
    #[error("framework Subagent envelope is invalid: {0}")]
    InvalidEnvelope(String),
    #[error("framework Subagent identity is invalid: {0}")]
    InvalidIdentity(String),
    #[error("EKO Subagent projection address is unavailable: {0}")]
    AddressUnavailable(String),
    #[error("TaskRun projection lookup failed: {0}")]
    TaskRuntime(String),
    #[error(transparent)]
    Journal(#[from] ChatEventLogError),
}

/// Pure app-core adapter over the framework bus and EKO's existing stores.
pub struct SubagentEnvelopeProjector {
    bus: SubagentEventBus,
    global_task_runtime: Option<Arc<TaskRuntimeStore>>,
    workspace_runtimes: Arc<WorkspaceRuntimeRegistry>,
    foreground_turns: ForegroundTurnControl,
    chat_events: Arc<ChatEventLog>,
    tool_projector: ObservedToolExecutionProjection,
    state: Mutex<ProjectionState>,
    #[cfg(test)]
    owner_capture_barrier: Mutex<Option<OwnerCaptureBarrier>>,
    #[cfg(test)]
    fixture_lifetimes: Mutex<Vec<tests::ProjectionFixtureSource>>,
}

impl SubagentEnvelopeProjector {
    pub(crate) fn new(
        bus: SubagentEventBus,
        global_task_runtime: Option<Arc<TaskRuntimeStore>>,
        workspace_runtimes: Arc<WorkspaceRuntimeRegistry>,
        foreground_turns: ForegroundTurnControl,
        chat_events: Arc<ChatEventLog>,
        tool_executions: Arc<ToolExecutionRepository>,
    ) -> Self {
        Self {
            tool_projector: ObservedToolExecutionProjection::new(tool_executions),
            bus,
            global_task_runtime,
            workspace_runtimes,
            foreground_turns,
            chat_events,
            state: Mutex::new(ProjectionState::default()),
            #[cfg(test)]
            owner_capture_barrier: Mutex::new(None),
            #[cfg(test)]
            fixture_lifetimes: Mutex::new(Vec::new()),
        }
    }

    #[cfg(test)]
    fn park_next_owner_capture(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, read) = tokio::sync::oneshot::channel();
        let (write, release) = tokio::sync::oneshot::channel();
        *self
            .owner_capture_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            Some(OwnerCaptureBarrier { entered, release });
        (read, write)
    }

    #[cfg(test)]
    async fn wait_at_owner_capture(&self) -> Result<(), SubagentEventProjectionError> {
        let barrier = self
            .owner_capture_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(barrier) = barrier {
            let _ = barrier.entered.send(());
            barrier.release.await.map_err(|error| {
                SubagentEventProjectionError::AddressUnavailable(error.to_string())
            })?;
        }
        Ok(())
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<SubagentEventEnvelope>> {
        self.bus.subscribe_envelopes()
    }

    /// Ingest one live envelope. A sequence jump is recovered from the
    /// framework's retained suffix before any newer event is committed.
    pub async fn ingest(
        &self,
        envelope: Arc<SubagentEventEnvelope>,
    ) -> Result<Vec<ProjectedSubagentEvent>, SubagentEventProjectionError> {
        validate_single_envelope(envelope.as_ref())?;
        let stream_id = envelope.stream_id.as_str().to_string();
        let last_sequence = self.cursor(&stream_id);
        if envelope.sequence <= last_sequence {
            return Ok(Vec::new());
        }
        if envelope.sequence == last_sequence.saturating_add(1) {
            return self
                .project_one(envelope.as_ref())
                .await
                .map(|event| vec![event]);
        }

        let replay = self.bus.replay_after(&envelope.stream_id, last_sequence);
        self.ingest_replay(Some(envelope), replay).await
    }

    /// Reconcile every retained framework stream after a broadcast lag,
    /// including short attempts EKO had not observed before the lag signal.
    pub async fn recover_known(
        &self,
    ) -> Result<Vec<ProjectedSubagentEvent>, SubagentEventProjectionError> {
        let known_cursors = {
            let state = self.lock_state();
            state
                .cursors
                .iter()
                .map(|(stream_id, sequence)| (stream_id.clone(), *sequence))
                .collect::<HashMap<_, _>>()
        };
        let mut stream_ids = self.bus.retained_stream_ids();
        stream_ids.extend(self.bus.active_stream_ids());
        for stream_id in known_cursors.keys() {
            stream_ids.push(StreamId::new(stream_id.clone()).map_err(|error| {
                SubagentEventProjectionError::InvalidEnvelope(error.to_string())
            })?);
        }
        stream_ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        stream_ids.dedup();

        let mut projected = Vec::new();
        for stream_id in stream_ids {
            let sequence = known_cursors.get(stream_id.as_str()).copied().unwrap_or(0);
            projected.extend(
                self.ingest_replay(None, self.bus.replay_after(&stream_id, sequence))
                    .await?,
            );
        }
        Ok(projected)
    }

    async fn ingest_replay(
        &self,
        live: Option<Arc<SubagentEventEnvelope>>,
        replay: SubagentEventReplay,
    ) -> Result<Vec<ProjectedSubagentEvent>, SubagentEventProjectionError> {
        let mut candidates = replay.events;
        if let Some(terminal) = replay.terminal {
            candidates.push(terminal);
        }
        if let Some(live) = live {
            candidates.push(live);
        }
        if candidates.is_empty()
            && let Some(gap) = replay.gap.as_ref()
            && let Some(anchor) = self.bus.active_stream_anchor(&gap.stream_id)
        {
            candidates.push(anchor);
        }
        candidates.sort_by_key(|event| event.sequence);
        let mut event_ids = HashSet::new();
        candidates.retain(|event| event_ids.insert(event.event_id.as_str().to_string()));

        let mut projected = Vec::new();
        if let Some(gap) = replay.gap {
            let before_gap = candidates
                .iter()
                .take_while(|event| event.sequence <= gap.requested_after)
                .cloned()
                .collect::<Vec<_>>();
            projected.extend(self.project_candidates(before_gap).await?);
            let exemplar = candidates.first().ok_or_else(|| {
                SubagentEventProjectionError::AddressUnavailable(format!(
                    "stream '{}' reported a gap without a retained event",
                    gap.stream_id
                ))
            })?;
            projected.push(self.project_gap(&gap, exemplar.as_ref()).await?);
            let skipped_through = gap
                .available_from
                .map(|sequence| sequence.saturating_sub(1))
                .unwrap_or(gap.latest_sequence);
            self.set_cursor(gap.stream_id.as_str(), skipped_through);
        }
        projected.extend(self.project_candidates(candidates).await?);
        Ok(projected)
    }

    async fn project_candidates(
        &self,
        candidates: Vec<Arc<SubagentEventEnvelope>>,
    ) -> Result<Vec<ProjectedSubagentEvent>, SubagentEventProjectionError> {
        let mut projected = Vec::new();
        for event in candidates {
            let last_sequence = self.cursor(event.stream_id.as_str());
            if event.sequence <= last_sequence {
                continue;
            }
            if event.sequence != last_sequence.saturating_add(1) {
                return Err(SubagentEventProjectionError::InvalidEnvelope(format!(
                    "stream '{}' remains non-contiguous after replay: expected {}, got {}",
                    event.stream_id,
                    last_sequence.saturating_add(1),
                    event.sequence
                )));
            }
            projected.push(self.project_one(event.as_ref()).await?);
        }
        Ok(projected)
    }

    async fn project_gap(
        &self,
        gap: &SubagentEventGap,
        exemplar: &SubagentEventEnvelope,
    ) -> Result<ProjectedSubagentEvent, SubagentEventProjectionError> {
        let resolved = self.resolve_address(exemplar).await?;
        let address = &resolved.address;
        let execution = ExecEvent::invocation(
            address.workspace_id.clone(),
            address.conversation_id.clone(),
            address.run_id.clone(),
            address.execution_id.clone(),
            RuntimeEventKind::SubagentStreamGap,
            serde_json::json!({
                "stream_id": gap.stream_id.as_str(),
                "requested_after": gap.requested_after,
                "available_from": gap.available_from,
                "latest_sequence": gap.latest_sequence,
            }),
        )
        .with_agent(exemplar.payload.invocation.agent_name.clone());
        self.commit(resolved, execution).await
    }

    async fn project_one(
        &self,
        envelope: &SubagentEventEnvelope,
    ) -> Result<ProjectedSubagentEvent, SubagentEventProjectionError> {
        validate_single_envelope(envelope)?;
        validate_route_identity(envelope)?;
        let resolved = self.resolve_address(envelope).await?;
        let address = resolved.address.clone();
        let event = runtime_event_kind(&envelope.payload.event);
        let mut payload = event_payload(&envelope.payload.event)?;
        if event == RuntimeEventKind::Usage
            && let serde_json::Value::Object(fields) = &mut payload
        {
            fields.insert(
                "usage_event_id".to_string(),
                envelope.event_id.as_str().into(),
            );
        }
        let metadata = SubagentEventMetadata {
            schema_version: envelope.schema_version,
            event_id: envelope.event_id.as_str().to_string(),
            content_hash: envelope.content_hash.clone(),
            sequence: envelope.sequence,
            stream_id: envelope.stream_id.as_str().to_string(),
            turn_id: envelope.turn_id.as_str().to_string(),
            message_id: envelope
                .message_id
                .as_ref()
                .map(|value| value.as_str().to_string()),
            execution_id: address.execution_id.clone(),
            parent_event_id: envelope
                .parent_event_id
                .as_ref()
                .map(|value| value.as_str().to_string()),
            timestamp: envelope.timestamp.to_rfc3339(),
            parent_agent: envelope.payload.invocation.parent_agent.clone(),
            agent_name: envelope.payload.invocation.agent_name.clone(),
            agent_session_id: envelope.payload.invocation.agent_session_id.clone(),
            child_conversation_id: envelope.payload.invocation.child_conversation_id.clone(),
            child_turn_id: envelope.payload.invocation.child_turn_id.clone(),
            child_message_id: envelope.payload.invocation.child_message_id.clone(),
            parent_execution_id: envelope.payload.invocation.parent_execution_id.clone(),
            agent_path: envelope.payload.invocation.agent_path.clone(),
        };
        let execution = ExecEvent::invocation(
            address.workspace_id.clone(),
            address.conversation_id.clone(),
            address.run_id.clone(),
            address.execution_id.clone(),
            event,
            payload,
        )
        .with_agent(envelope.payload.invocation.agent_name.clone())
        .with_framework_event(metadata);
        let committed = self.commit(resolved, execution).await?;
        self.lock_state()
            .remember(envelope.stream_id.as_str(), envelope.sequence, address);
        Ok(committed)
    }

    async fn commit(
        &self,
        resolved: ResolvedProjectionAddress,
        event: ExecEvent,
    ) -> Result<ProjectedSubagentEvent, SubagentEventProjectionError> {
        let ResolvedProjectionAddress { address, owner } = resolved;
        if owner
            .repository
            .database_id()
            .map_err(|error| SubagentEventProjectionError::AddressUnavailable(error.to_string()))?
            != address.database_id
        {
            return Err(SubagentEventProjectionError::AddressUnavailable(
                "captured original tool database disagrees with its address".into(),
            ));
        }
        let envelope = owner.chat_events.append(
            &address.workspace_id,
            Some(&address.conversation_id),
            &address.root_turn_id,
            ChatDriverEvent::Execution(Box::new(event)),
        )?;
        let tool_updates = self
            .tool_projector
            .project_envelope_with(&owner.repository, &envelope);
        let live_delivery = owner
            .chat_events
            .deliver_projected_event_with_status(&envelope, &tool_updates);
        Ok(ProjectedSubagentEvent {
            envelope,
            tool_updates,
            live_delivery: Some(live_delivery),
        })
    }

    async fn resolve_address(
        &self,
        envelope: &SubagentEventEnvelope,
    ) -> Result<ResolvedProjectionAddress, SubagentEventProjectionError> {
        let cached_address = {
            let state = self.lock_state();
            state.addresses.get(envelope.stream_id.as_str()).cloned()
        };
        if let Some(address) = cached_address {
            validate_cached_address(envelope, &address)?;
            let owner = if address.workspace_id == "global" {
                let owner = ToolProjectionOwner::retained(
                    self.tool_projector.repository.clone(),
                    self.global_task_runtime.clone(),
                    self.chat_events.clone(),
                    (),
                );
                if owner.database_id().map_err(|error| {
                    SubagentEventProjectionError::AddressUnavailable(error.to_string())
                })? != address.database_id
                {
                    return Err(SubagentEventProjectionError::AddressUnavailable(
                        "original global tool owner was replaced".into(),
                    ));
                }
                owner
            } else {
                self.workspace_runtimes
                    .tool_projection_owner(&address.workspace_id, &address.database_id)
                    .await
                    .map_err(|error| {
                        SubagentEventProjectionError::AddressUnavailable(error.to_string())
                    })?
            };
            let resolved = ResolvedProjectionAddress { address, owner };
            self.validate_current_invocation(envelope, &resolved)
                .await?;
            return Ok(resolved);
        }
        if let Some(run_id) = envelope.run_id.as_ref() {
            return self
                .resolve_task_run_address(envelope, run_id.as_str())
                .await;
        }
        self.resolve_foreground_address(envelope).await
    }

    async fn resolve_task_run_address(
        &self,
        envelope: &SubagentEventEnvelope,
        run_id: &str,
    ) -> Result<ResolvedProjectionAddress, SubagentEventProjectionError> {
        let (owner, run) = self
            .workspace_runtimes
            .resolve_run_owner(
                self.global_task_runtime.clone(),
                self.tool_projector.repository.clone(),
                self.chat_events.clone(),
                run_id,
            )
            .await
            .map_err(|error| SubagentEventProjectionError::TaskRuntime(error.to_string()))?
            .ok_or_else(|| {
                SubagentEventProjectionError::AddressUnavailable(format!(
                    "TaskRun '{run_id}' was not found"
                ))
            })?;
        #[cfg(test)]
        self.wait_at_owner_capture().await?;
        if envelope
            .conversation_id
            .as_ref()
            .is_some_and(|value| value.as_str() != run.conversation_id)
        {
            return Err(SubagentEventProjectionError::InvalidIdentity(
                "framework conversation does not match TaskRun".to_string(),
            ));
        }
        if envelope
            .message_id
            .as_ref()
            .is_some_and(|value| value.as_str() != run.root_message_id)
        {
            return Err(SubagentEventProjectionError::InvalidIdentity(
                "framework message does not match TaskRun root message".to_string(),
            ));
        }
        let database_id = owner
            .database_id()
            .map_err(|error| SubagentEventProjectionError::AddressUnavailable(error.to_string()))?;
        let execution_id = required_execution_id(envelope)?;
        let (product_data_generation, producer_epoch) = projection_generation(&owner)?;
        let resolved = ResolvedProjectionAddress {
            owner,
            address: ProjectionAddress {
                database_id,
                product_data_generation,
                producer_epoch,
                source_turn_id: envelope.turn_id.to_string(),
                source_run_id: envelope.run_id.as_ref().map(ToString::to_string),
                source_message_id: envelope.message_id.as_ref().map(ToString::to_string),
                invocation: envelope.payload.invocation.clone(),
                workspace_id: run.workspace_id,
                conversation_id: run.conversation_id,
                root_turn_id: run.root_message_id,
                run_id: run_id.to_string(),
                execution_id,
            },
        };
        self.validate_current_invocation(envelope, &resolved)
            .await?;
        Ok(resolved)
    }

    async fn resolve_foreground_address(
        &self,
        envelope: &SubagentEventEnvelope,
    ) -> Result<ResolvedProjectionAddress, SubagentEventProjectionError> {
        let conversation_id = envelope
            .conversation_id
            .as_ref()
            .map(|value| value.as_str())
            .ok_or_else(|| {
                SubagentEventProjectionError::AddressUnavailable(
                    "ordinary Subagent envelope lacks conversation id".to_string(),
                )
            })?;
        let message_id = envelope
            .message_id
            .as_ref()
            .map(|value| value.as_str())
            .unwrap_or_else(|| envelope.turn_id.as_str());
        let matches = self
            .foreground_turns
            .projection_sources(conversation_id, message_id, envelope.turn_id.as_str())
            .map_err(|error| SubagentEventProjectionError::AddressUnavailable(error.to_string()))?;
        let (first,owner)=matches.first().cloned().ok_or_else(||SubagentEventProjectionError::AddressUnavailable(format!("no original foreground owner matches conversation '{conversation_id}' and message '{message_id}'")))?;
        if matches.iter().skip(1).any(|(candidate, _)| {
            candidate.workspace_id != first.workspace_id
                || candidate.conversation_id != first.conversation_id
                || candidate.root_turn_id != first.root_turn_id
        }) {
            return Err(SubagentEventProjectionError::AddressUnavailable(format!(
                "multiple foreground turns match conversation '{conversation_id}' and message '{message_id}'"
            )));
        }
        #[cfg(test)]
        self.wait_at_owner_capture().await?;
        let execution_id = required_execution_id(envelope)?;
        let runtime = owner.task_runtime.clone().ok_or_else(|| {
            SubagentEventProjectionError::AddressUnavailable(
                "ordinary foreground event has no captured runtime owner".into(),
            )
        })?;
        let lookup = execution_id.clone();
        let source_run = tokio::task::spawn_blocking(move || {
            crate::tasks::task_runtime::agent_invocation_store::AgentInvocationStore::read_execution(&runtime,&lookup)
                .and_then(|call|call.ok_or_else(||anyhow::anyhow!("ordinary foreground event has no original invocation")))
                .map(|call|call.invocation.parent_run_id)
        }).await.map_err(|error|SubagentEventProjectionError::TaskRuntime(error.to_string()))?
            .map_err(|error|SubagentEventProjectionError::InvalidIdentity(error.to_string()))?;
        let (product_data_generation, producer_epoch) = projection_generation(&owner)?;
        let resolved = ResolvedProjectionAddress {
            address: ProjectionAddress {
                product_data_generation,
                producer_epoch,
                source_turn_id: envelope.turn_id.to_string(),
                source_run_id: envelope.run_id.as_ref().map(ToString::to_string),
                source_message_id: envelope.message_id.as_ref().map(ToString::to_string),
                invocation: envelope.payload.invocation.clone(),
                database_id: owner.database_id().map_err(|error| {
                    SubagentEventProjectionError::AddressUnavailable(error.to_string())
                })?,
                workspace_id: first.workspace_id,
                conversation_id: first.conversation_id,
                root_turn_id: first.root_turn_id,
                run_id: source_run,
                execution_id,
            },
            owner,
        };
        self.validate_current_invocation(envelope, &resolved)
            .await?;
        Ok(resolved)
    }

    async fn validate_current_invocation(
        &self,
        envelope: &SubagentEventEnvelope,
        resolved: &ResolvedProjectionAddress,
    ) -> Result<(), SubagentEventProjectionError> {
        let runtime = resolved.owner.task_runtime.clone().ok_or_else(|| {
            SubagentEventProjectionError::AddressUnavailable(
                "Subagent event lost its captured runtime owner".into(),
            )
        })?;
        let address = resolved.address.clone();
        let original = envelope.payload.invocation.clone();
        if original != address.invocation
            || envelope.turn_id.as_str() != address.source_turn_id
            || envelope.run_id.as_ref().map(ToString::to_string) != address.source_run_id
            || envelope.message_id.as_ref().map(ToString::to_string) != address.source_message_id
        {
            return Err(SubagentEventProjectionError::InvalidIdentity(
                "framework invocation coordinates changed within the original stream".into(),
            ));
        }
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            use crate::tasks::task_runtime::agent_invocation_store::AgentInvocationStore;
            let database = runtime
                .sqlite_database()
                .ok_or_else(|| anyhow::anyhow!("original invocation SQL owner missing"))?;
            anyhow::ensure!(
                database.database_id() == address.database_id
                    && database.product_data_generation() == address.product_data_generation
                    && runtime.owner_process_epoch()? == address.producer_epoch
                    && runtime.active_workspace_id() == address.workspace_id,
                "Subagent event captured owner/database/producer generation changed"
            );
            let session_id = original
                .agent_session_id
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("Subagent event lacks its original ordinary session")
                })?;
            anyhow::ensure!(
                original.task_id.is_none()
                    && original.attempt.is_none()
                    && original.plan_revision.is_none(),
                "Echo Subagent event cannot introduce graph lineage"
            );
            let calls = AgentInvocationStore::locate_session(
                runtime.clone(),
                session_id,
                &address.product_data_generation,
            )?
            .ok_or_else(|| {
                anyhow::anyhow!("Subagent event session has no original current owner")
            })?;
            // This public current reader validates typed session/current header,
            // source-parent link, parent authority, content hashes and result pins.
            let call = calls
                .call(&address.execution_id)?
                .ok_or_else(|| anyhow::anyhow!("Subagent event has no original invocation"))?;
            let session = calls
                .session(session_id)?
                .ok_or_else(|| anyhow::anyhow!("Subagent event session disappeared"))?;
            let run = runtime
                .get_run(&call.invocation.parent_run_id)?
                .ok_or_else(|| anyhow::anyhow!("Subagent source parent disappeared"))?;
            anyhow::ensure!(
                call.invocation.execution_id == address.execution_id
                    && call.invocation.parent_run_id == address.run_id
                    && call.invocation.session_id == session_id
                    && call.invocation.agent_id == session.session.agent_id
                    && call.invocation.agent_role == original.agent_name
                    && call.invocation.producer_epoch == address.producer_epoch
                    && call.invocation.parent_execution_id == original.parent_execution_id
                    && Some(call.invocation.conversation_id.as_str())
                        == original.child_conversation_id.as_deref()
                    && Some(call.invocation.turn_id.as_str()) == original.child_turn_id.as_deref()
                    && original
                        .child_message_id
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())
                    && run.workspace_id == address.workspace_id
                    && run.conversation_id == address.conversation_id
                    && run.root_message_id == address.root_turn_id,
                "Subagent event conflicts with its original invocation/source parent coordinates"
            );
            Ok(())
        })
        .await
        .map_err(|error| SubagentEventProjectionError::TaskRuntime(error.to_string()))?
        .map_err(|error| SubagentEventProjectionError::InvalidIdentity(error.to_string()))
    }

    fn cursor(&self, stream_id: &str) -> u64 {
        self.lock_state()
            .cursors
            .get(stream_id)
            .copied()
            .unwrap_or(0)
    }

    fn set_cursor(&self, stream_id: &str, sequence: u64) {
        self.lock_state()
            .cursors
            .insert(stream_id.to_string(), sequence);
    }

    fn lock_state(&self) -> MutexGuard<'_, ProjectionState> {
        self.state.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("Subagent projection state lock was poisoned; recovering state");
            poisoned.into_inner()
        })
    }
}

/// One process-owned consumer for the shared Subagent event bus.
pub struct SubagentEnvelopeProjectionService {
    cancel: tokio_util::sync::CancellationToken,
    handle: tokio::sync::Mutex<Option<tokio::task::JoinHandle<Result<(), String>>>>,
    committed: tokio::sync::broadcast::Sender<Arc<ProjectedSubagentEvent>>,
    committed_replay: Arc<Mutex<VecDeque<Arc<ProjectedSubagentEvent>>>>,
}

impl SubagentEnvelopeProjectionService {
    pub(crate) fn start(projector: Arc<SubagentEnvelopeProjector>) -> Arc<Self> {
        let cancel = tokio_util::sync::CancellationToken::new();
        let (committed, _) = tokio::sync::broadcast::channel(256);
        let committed_replay = Arc::new(Mutex::new(VecDeque::new()));
        let mut receiver = projector.subscribe();
        let task_cancel = cancel.clone();
        let task_projector = projector.clone();
        let task_committed = committed.clone();
        let task_committed_replay = Arc::clone(&committed_replay);
        let handle = tokio::spawn(async move {
            loop {
                let received = tokio::select! {
                    _ = task_cancel.cancelled() => {
                        while let Ok(envelope) = receiver.try_recv() {
                            deliver_projection_result(
                                &task_committed,
                                &task_committed_replay,
                                task_projector.ingest(envelope).await,
                            );
                        }
                        deliver_projection_result(
                            &task_committed,
                            &task_committed_replay,
                            task_projector.recover_known().await,
                        );
                        break;
                    },
                    received = receiver.recv() => received,
                };
                let events = match received {
                    Ok(envelope) => task_projector.ingest(envelope).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "Subagent envelope receiver lagged; reconciling retained streams"
                        );
                        task_projector.recover_known().await
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                deliver_projection_result(&task_committed, &task_committed_replay, events);
            }
            Ok(())
        });
        Arc::new(Self {
            cancel,
            handle: tokio::sync::Mutex::new(Some(handle)),
            committed,
            committed_replay,
        })
    }

    /// Subscribe to committed events that had no live turn sink. Surface
    /// bridges use this for background completions without reading framework
    /// execution events directly.
    pub fn subscribe_committed(
        &self,
    ) -> tokio::sync::broadcast::Receiver<Arc<ProjectedSubagentEvent>> {
        self.committed.subscribe()
    }

    /// Snapshot the bounded process-level fallback window. Callers subscribe
    /// first, then apply this snapshot and deduplicate by Chat event id so an
    /// event racing with subscription is neither lost nor rendered twice.
    pub fn replay_committed(&self) -> Vec<Arc<ProjectedSubagentEvent>> {
        self.committed_replay
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub async fn shutdown_and_join(&self) -> Result<(), String> {
        self.cancel.cancel();
        let handle = self.handle.lock().await.take();
        match handle {
            Some(handle) => handle
                .await
                .map_err(|error| format!("Subagent projection task join failed: {error}"))?,
            None => Ok(()),
        }
    }

    pub fn abort(&self) {
        self.cancel.cancel();
        if let Ok(mut handle) = self.handle.try_lock()
            && let Some(handle) = handle.take()
        {
            handle.abort();
        }
    }
}

fn deliver_projection_result(
    committed: &tokio::sync::broadcast::Sender<Arc<ProjectedSubagentEvent>>,
    committed_replay: &Mutex<VecDeque<Arc<ProjectedSubagentEvent>>>,
    result: Result<Vec<ProjectedSubagentEvent>, SubagentEventProjectionError>,
) {
    match result {
        Ok(events) => {
            for event in events {
                let delivery = event.live_delivery.unwrap_or_else(|| {
                    tracing::error!(
                        event_id = %event.envelope.event_id,
                        "Subagent commit is missing its original-owner live delivery result"
                    );
                    ProjectedEventLiveDelivery {
                        had_live_sink: false,
                        all_succeeded: false,
                    }
                });
                if !delivery.had_live_sink || !delivery.all_succeeded {
                    let event = Arc::new(event);
                    {
                        let mut replay = committed_replay
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        replay.push_back(Arc::clone(&event));
                        while replay.len() > MAX_COMMITTED_PROJECTION_REPLAY {
                            if let Some(evicted) = replay.pop_front() {
                                tracing::warn!(
                                    event_id = %evicted.envelope.event_id,
                                    "committed Subagent fallback replay window advanced; ChatEventLog remains authoritative"
                                );
                            }
                        }
                    }
                    let _ = committed.send(event);
                }
            }
        }
        Err(error) => {
            tracing::error!(%error, "failed to project framework Subagent event");
        }
    }
}

fn validate_single_envelope(
    envelope: &SubagentEventEnvelope,
) -> Result<(), SubagentEventProjectionError> {
    if envelope.sequence == 0 || envelope.payload.invocation.attempt == Some(0) {
        return Err(SubagentEventProjectionError::InvalidEnvelope(
            "Subagent event sequence and attempt must be one-based".to_string(),
        ));
    }
    let violations = validate_envelope_trajectory(std::slice::from_ref(envelope));
    if violations.is_empty() {
        Ok(())
    } else {
        Err(SubagentEventProjectionError::InvalidEnvelope(
            violations.join("; "),
        ))
    }
}

fn required_execution_id(
    envelope: &SubagentEventEnvelope,
) -> Result<String, SubagentEventProjectionError> {
    envelope
        .execution_id
        .as_ref()
        .map(|value| value.as_str().to_string())
        .ok_or_else(|| {
            SubagentEventProjectionError::InvalidIdentity(
                "Subagent envelope lacks an execution id".to_string(),
            )
        })
}

fn projection_generation(
    owner: &ToolProjectionOwner,
) -> Result<(String, String), SubagentEventProjectionError> {
    let runtime = owner.task_runtime.as_ref().ok_or_else(|| {
        SubagentEventProjectionError::AddressUnavailable(
            "original invocation runtime absent".into(),
        )
    })?;
    let database = runtime.sqlite_database().ok_or_else(|| {
        SubagentEventProjectionError::AddressUnavailable(
            "original invocation SQL owner absent".into(),
        )
    })?;
    if owner
        .database_id()
        .map_err(|error| SubagentEventProjectionError::AddressUnavailable(error.to_string()))?
        != database.database_id()
    {
        return Err(SubagentEventProjectionError::AddressUnavailable(
            "original invocation tool and runtime databases disagree".into(),
        ));
    }
    Ok((
        database.product_data_generation().to_owned(),
        runtime
            .owner_process_epoch()
            .map_err(|error| SubagentEventProjectionError::TaskRuntime(error.to_string()))?
            .to_owned(),
    ))
}

fn validate_cached_address(
    envelope: &SubagentEventEnvelope,
    address: &ProjectionAddress,
) -> Result<(), SubagentEventProjectionError> {
    if required_execution_id(envelope)? != address.execution_id
        || envelope
            .run_id
            .as_ref()
            .is_some_and(|value| value.as_str() != address.run_id)
        || envelope
            .conversation_id
            .as_ref()
            .is_some_and(|value| value.as_str() != address.conversation_id)
    {
        return Err(SubagentEventProjectionError::InvalidIdentity(
            "framework stream identity changed after EKO address resolution".to_string(),
        ));
    }
    Ok(())
}

fn validate_route_identity(
    envelope: &SubagentEventEnvelope,
) -> Result<(), SubagentEventProjectionError> {
    let (parent, agent, execution_id, run_id) = event_route(&envelope.payload.event);
    if parent != envelope.payload.invocation.parent_agent
        || agent != envelope.payload.invocation.agent_name
        || execution_id != envelope.execution_id.as_ref().map(|value| value.as_str())
        || run_id != envelope.run_id.as_ref().map(|value| value.as_str())
    {
        return Err(SubagentEventProjectionError::InvalidIdentity(
            "Subagent payload route conflicts with envelope identity".to_string(),
        ));
    }
    if let SubagentEvent::DispatchStarted {
        conversation_id,
        message_id,
        ..
    } = &envelope.payload.event
        && (conversation_id.as_deref()
            != envelope
                .conversation_id
                .as_ref()
                .map(|value| value.as_str())
            || message_id.as_deref() != envelope.message_id.as_ref().map(|value| value.as_str()))
    {
        return Err(SubagentEventProjectionError::InvalidIdentity(
            "Subagent start address conflicts with envelope identity".to_string(),
        ));
    }
    Ok(())
}

fn event_route(event: &SubagentEvent) -> (&str, &str, Option<&str>, Option<&str>) {
    match event {
        SubagentEvent::UplinkReceived {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchStarted {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchIsolationObserved {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchCompleted {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchFailed {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchCancelled {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchThinkingStarted {
            parent,
            agent,
            execution_id,
            run_id,
        }
        | SubagentEvent::DispatchThinkingDelta {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchThinkingEnded {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchTokenDelta {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchLlmUsage {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchToolStarted {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        }
        | SubagentEvent::DispatchToolCompleted {
            parent,
            agent,
            execution_id,
            run_id,
            ..
        } => (parent, agent, execution_id.as_deref(), run_id.as_deref()),
        SubagentEvent::Registered { name } | SubagentEvent::Unregistered { name } => {
            ("", name, None, None)
        }
    }
}

fn runtime_event_kind(event: &SubagentEvent) -> RuntimeEventKind {
    match event {
        SubagentEvent::UplinkReceived { .. } => RuntimeEventKind::SubagentEscalationRequested,
        SubagentEvent::DispatchStarted { .. } => RuntimeEventKind::Started,
        SubagentEvent::DispatchIsolationObserved { .. } => RuntimeEventKind::IsolationObserved,
        SubagentEvent::DispatchCompleted { .. } => RuntimeEventKind::Completed,
        SubagentEvent::DispatchFailed { status, .. } => match status {
            SubagentStatus::TimedOut => RuntimeEventKind::TimedOut,
            SubagentStatus::Cancelled => RuntimeEventKind::Cancelled,
            SubagentStatus::Running | SubagentStatus::Completed | SubagentStatus::Failed => {
                RuntimeEventKind::Failed
            }
        },
        SubagentEvent::DispatchCancelled { .. } => RuntimeEventKind::Cancelled,
        SubagentEvent::DispatchThinkingStarted { .. } => RuntimeEventKind::ThinkingStarted,
        SubagentEvent::DispatchThinkingDelta { .. } => RuntimeEventKind::ThinkingDelta,
        SubagentEvent::DispatchThinkingEnded { .. } => RuntimeEventKind::ThinkingEnded,
        SubagentEvent::DispatchTokenDelta { .. } => RuntimeEventKind::TokenDelta,
        SubagentEvent::DispatchLlmUsage { .. } => RuntimeEventKind::Usage,
        SubagentEvent::DispatchToolStarted { .. } => RuntimeEventKind::ToolStarted,
        SubagentEvent::DispatchToolCompleted { .. } => RuntimeEventKind::ToolCompleted,
        SubagentEvent::Registered { .. } | SubagentEvent::Unregistered { .. } => {
            RuntimeEventKind::Note
        }
    }
}

fn event_payload(event: &SubagentEvent) -> Result<serde_json::Value, SubagentEventProjectionError> {
    match event {
        SubagentEvent::DispatchToolStarted {
            call_id,
            invocation,
            ..
        } => {
            return Ok(serde_json::json!({
                "call_id": call_id,
                "invocation": invocation,
            }));
        }
        SubagentEvent::DispatchToolCompleted {
            call_id,
            name,
            result,
            ..
        } => {
            return Ok(serde_json::json!({
                "call_id": call_id,
                "name": name,
                "result": result,
            }));
        }
        _ => {}
    }
    let value = serde_json::to_value(event)
        .map_err(|error| SubagentEventProjectionError::InvalidEnvelope(error.to_string()))?;
    let mut variants = value.as_object().into_iter().flatten();
    let (_, payload) = variants.next().ok_or_else(|| {
        SubagentEventProjectionError::InvalidEnvelope(
            "Subagent event did not serialize as one variant".to_string(),
        )
    })?;
    if variants.next().is_some() {
        return Err(SubagentEventProjectionError::InvalidEnvelope(
            "Subagent event serialized with multiple variants".to_string(),
        ));
    }
    Ok(payload.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_execution_projection::ToolExecutionProjectionKind;
    use echo_agent::agent::{EventEnvelope, EventIdentity};
    use echo_agent::subagent::{
        ExecutionMode, ObservedIsolation, SubagentEventPayload, SubagentInvocationIdentity,
        SubagentOutcome,
    };
    use echo_agent::tools::ToolResult;
    use tempfile::TempDir;

    fn fixture_invocation_identity(execution: &str, role: &str) -> SubagentInvocationIdentity {
        let (session, conversation, turn, message) = if execution == "execution-1" {
            (
                "child-session".to_owned(),
                "child-conversation".to_owned(),
                "child-turn".to_owned(),
                "child-message".to_owned(),
            )
        } else {
            (
                format!("session-{execution}"),
                format!("conversation-{execution}"),
                format!("turn-{execution}"),
                format!("message-{execution}"),
            )
        };
        SubagentInvocationIdentity {
            agent_session_id: Some(session),
            child_conversation_id: Some(conversation),
            child_turn_id: Some(turn),
            child_message_id: Some(message),
            parent_agent: "primary".into(),
            agent_name: role.into(),
            parent_execution_id: None,
            agent_path: Some(format!("primary/{role}")),
            task_id: None,
            attempt: None,
            plan_revision: None,
        }
    }

    pub(super) struct ProjectionFixtureSource {
        _retention: Arc<crate::runtime::ApplicationLifecycleRetention>,
        command_cells: Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
        product_data_io: crate::product_data_io::ProductDataIoService,
        admitted: Arc<dyn echo_agent::tools::DelegationScope>,
        runtime: echo_agent::tools::ExternalRunContext,
    }

    impl ProjectionFixtureSource {
        async fn finish(&self) -> Result<(), String> {
            self.command_cells.shutdown().await?;
            self.product_data_io.join_shutdown().await
        }
    }

    impl SubagentEnvelopeProjector {
        async fn complete_fixture_source(&self, execution_id: &str) -> anyhow::Result<()> {
            let (admitted, runtime) = self
                .fixture_lifetimes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .find(|source| source.runtime.execution_id.as_deref() == Some(execution_id))
                .map(|source| (source.admitted.clone(), source.runtime.clone()))
                .ok_or_else(|| anyhow::anyhow!("original fixture invocation is absent"))?;
            let role = runtime
                .subagent_lineage
                .as_ref()
                .and_then(|lineage| lineage.agent_name.as_deref())
                .ok_or_else(|| anyhow::anyhow!("original fixture role is absent"))?;
            let agent: Arc<dyn echo_agent::agent::Agent> =
                Arc::new(echo_agent::testing::MockAgent::new(role).with_response("done"));
            admitted.agent_ready(&runtime, &agent).await?;
            let identity = EventIdentity::new(
                format!("fixture-source-{execution_id}"),
                runtime
                    .turn_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("original fixture turn is absent"))?,
            )?
            .with_conversation_id(
                runtime
                    .conversation_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("original fixture conversation is absent"))?,
            )?
            .with_message_id(
                runtime
                    .message_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("original fixture message is absent"))?,
            )?
            .with_run_id(
                runtime
                    .run_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("original fixture Run is absent"))?,
            )?
            .with_execution_id(execution_id)?;
            let receipt = echo_agent::runtime::AgentTurnDriver
                .drive(
                    agent.as_ref(),
                    echo_agent::runtime::TurnRequest::new(identity, "controlled projection source")
                        .mode(echo_agent::runtime::TurnMode::Execute)
                        .invocation(echo_agent::agent::AgentInvocationContext {
                            runtime: Some(runtime.clone()),
                            ..Default::default()
                        }),
                    &ProjectionFixtureSink,
                )
                .await?;
            anyhow::ensure!(
                matches!(
                    &receipt.outcome,
                    echo_agent::runtime::TurnOutcome::Completed
                ),
                "controlled fixture invocation did not complete: {receipt:?}"
            );
            let output = receipt
                .final_answer
                .ok_or_else(|| anyhow::anyhow!("controlled fixture result is absent"))?;
            let outcome = SubagentOutcome::terminal(SubagentStatus::Completed, output, Vec::new());
            admitted
                .settled(&runtime, &serde_json::to_value(outcome)?)
                .await?;
            agent.close().await?;
            Ok(())
        }

        async fn finish_fixture_sources(&self) -> Result<(), String> {
            let sources = std::mem::take(
                &mut *self
                    .fixture_lifetimes
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()),
            );
            for source in sources {
                source.finish().await?;
            }
            Ok(())
        }
    }

    struct ProjectionFixtureSink;
    impl crate::chat_driver::ChatSink for ProjectionFixtureSink {
        fn on_event(&self, _event: ChatDriverEvent) -> bool {
            true
        }
    }

    #[async_trait::async_trait]
    impl echo_agent::runtime::EventSink for ProjectionFixtureSink {
        async fn on_event(
            &self,
            _event: echo_agent::agent::EventEnvelope,
        ) -> echo_agent::error::Result<echo_agent::runtime::SinkControl> {
            Ok(echo_agent::runtime::SinkControl::Continue)
        }
    }

    async fn admit_projection_fixture_source(
        host: &Arc<crate::workspace::runtime::WorkspaceRuntimeHost>,
        store: Arc<TaskRuntimeStore>,
        run_id: &str,
        parent_conversation: &str,
        parent_turn: &str,
        execution: &str,
        identity: SubagentInvocationIdentity,
    ) -> anyhow::Result<ProjectionFixtureSource> {
        let lifetime = store.test_resource_scope();
        let product_data_io = crate::product_data_io::ProductDataIoService::new();
        product_data_io.bind_lifecycle_retention(&lifetime);
        let command_cells =
            crate::tasks::task_runtime::command_cells::CommandCellRuntimeService::new(
                Arc::new(echo_agent::sandbox::SandboxManager::local_sandbox()),
                host.resources().chat_events(),
                product_data_io.clone(),
            )
            .map_err(anyhow::Error::msg)?;
        let seed = crate::agent_handle::AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("controlled-projection")
                .auto_project_rules(false)
                .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
                .build()?,
        );
        let seed = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(seed, None, None, 3, false)
                .await
                .with_workspace_fork_services_for_test(
                    command_cells.clone(),
                    product_data_io.clone(),
                )?,
        );
        let execution_runtime = host.get_or_open_execution(&seed).await?;
        let pool = execution_runtime.pool();
        pool.bind_lifecycle_retention(&lifetime);
        let resources = Arc::new(crate::chat_resources::ChatResources {
            notification_source: None,
            execution_scope: host.execution_scope(),
            workspace_io_receipt: None,
            pool: Some(pool),
            store: Some(store),
            sink: Arc::new(ProjectionFixtureSink),
            webhook_emitter: None,
            conv_id: Some(parent_conversation.to_owned()),
            root_message_id: parent_turn.to_owned(),
            attachments: Vec::new(),
            cancel: echo_agent::agent::CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let child = echo_agent::tools::ExternalRunContext {
            agent_session_id: identity.agent_session_id.clone(),
            conversation_id: identity.child_conversation_id.clone(),
            turn_id: identity.child_turn_id.clone(),
            message_id: identity.child_message_id.clone(),
            parent_conversation_id: Some(parent_conversation.to_owned()),
            parent_turn_id: Some(parent_turn.to_owned()),
            parent_message_id: Some(parent_turn.to_owned()),
            run_id: Some(run_id.to_owned()),
            execution_id: Some(execution.to_owned()),
            subagent_lineage: Some(echo_agent::tools::SubagentLineage {
                agent_name: Some(identity.agent_name.clone()),
                execution_id: Some(execution.to_owned()),
                run_id: Some(run_id.to_owned()),
                parent_agent: Some(identity.parent_agent.clone()),
                parent_execution_id: identity.parent_execution_id.clone(),
                agent_path: identity.agent_path.clone(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let scope = crate::delegation_scope::AppDelegationScope::capture(resources)?;
        let definition = echo_agent::subagent::SubagentDefinition::new(
            identity.agent_name,
            "controlled original projection source",
        );
        let admitted = scope
            .admit(&serde_json::to_value(definition)?, &child)
            .await?;
        // Accepted is the true fixture state: no model/provider is run merely
        // to prepare an original source for projection contract tests.
        admitted
            .started(
                &child,
                &serde_json::json!({"task":"controlled projection source"}),
            )
            .await?;
        Ok(ProjectionFixtureSource {
            _retention: lifetime,
            command_cells,
            product_data_io,
            admitted,
            runtime: child,
        })
    }

    fn ordinary_envelope(
        sequence: u64,
        event: SubagentEvent,
    ) -> Result<SubagentEventEnvelope, String> {
        let identity = EventIdentity::new("subagent-stream", "message-1")
            .map_err(|error| error.to_string())?
            .with_conversation_id("conversation-1")
            .map_err(|error| error.to_string())?
            .with_message_id("message-1")
            .map_err(|error| error.to_string())?
            .with_execution_id("execution-1")
            .map_err(|error| error.to_string())?;
        EventEnvelope::new(
            &identity,
            sequence,
            None,
            SubagentEventPayload {
                invocation: fixture_invocation_identity("execution-1", "explorer"),
                event,
            },
        )
        .map_err(|error| error.to_string())
    }

    async fn test_workspace_registry(
        temp: &TempDir,
        name: &str,
    ) -> Result<Arc<WorkspaceRuntimeRegistry>, String> {
        let registry = Arc::new(WorkspaceRuntimeRegistry::new());
        let root = temp.path().join(name);
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let now = chrono::Utc::now();
        let workspace = crate::workspace::Workspace {
            id: crate::workspace::WorkspaceId::from_raw(name.to_owned()),
            name: name.to_owned(),
            root: root.clone(),
            project_root: None,
            kind: crate::workspace::WorkspaceKind::General,
            metadata: crate::workspace::WorkspaceMetadata::new(
                crate::workspace::ProjectLocation::Local { path: root },
            ),
            product_data_generation: String::new(),
            created_at: now,
            last_active: now,
        };
        registry
            .get_or_open(workspace)
            .await
            .map_err(|error| error.to_string())?;
        Ok(registry)
    }

    async fn test_projector(
        bus: SubagentEventBus,
        foreground_turns: ForegroundTurnControl,
        temp: &TempDir,
    ) -> Result<(Arc<SubagentEnvelopeProjector>, Arc<ChatEventLog>), String> {
        let global_chat_events = Arc::new(
            ChatEventLog::open(
                temp.path().join("chat-events"),
                crate::chat_event_log::ChatEventRetention::default(),
            )
            .map_err(|error| error.to_string())?,
        );
        let tools = Arc::new(
            ToolExecutionRepository::open(temp.path().join("tool-executions"))
                .map_err(|error| error.to_string())?,
        );
        let registry = test_workspace_registry(temp, "workspace-1").await?;
        let host = registry
            .loaded_host(&crate::workspace::WorkspaceId::from_raw(
                "workspace-1".into(),
            ))
            .await
            .ok_or("workspace fixture missing")?;
        let chat_events = host.resources().chat_events();
        let task_runtime = host
            .task_runtime()
            .await
            .map_err(|error| error.to_string())?;
        let mut lifetimes = Vec::new();
        for surface in [
            ForegroundTurnSurface::Gui,
            ForegroundTurnSurface::Tui,
            ForegroundTurnSurface::Cli,
            ForegroundTurnSurface::Channel,
            ForegroundTurnSurface::Agent,
        ] {
            for snapshot in foreground_turns
                .snapshots(surface)
                .map_err(|error| error.to_string())?
            {
                let run_id = crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(
                    &snapshot.root_turn_id,
                );
                task_runtime
                    .create_run(
                        &run_id,
                        "workspace-1",
                        &snapshot.conversation_id,
                        &snapshot.root_turn_id,
                        crate::tasks::task_runtime::DomainProfile::General,
                        "original source owner",
                        "agent_autonomous",
                        crate::tasks::task_runtime::AttendedMode::Attended,
                    )
                    .map_err(|error| error.to_string())?;
                for (execution, role) in [
                    ("execution-1", "explorer"),
                    ("execution-gap", "explorer"),
                    ("continuation-execution", "explorer"),
                    ("service-execution", "explorer"),
                    ("unseen-execution-a", "explorer"),
                    ("unseen-execution-b", "explorer"),
                    ("active-execution", "explorer"),
                    ("noisy-execution", "reviewer"),
                ] {
                    if crate::tasks::task_runtime::agent_invocation_store::AgentInvocationStore::read_execution(&task_runtime,execution).map_err(|error|error.to_string())?.is_none() {
                        lifetimes.push(admit_projection_fixture_source(&host,task_runtime.clone(),&run_id,&snapshot.conversation_id,&snapshot.root_turn_id,execution,fixture_invocation_identity(execution,role))
                            .await.map_err(|error|error.to_string())?);
                    }
                }
                let lease = registry
                    .acquire_control_for_host(&host)
                    .await
                    .map_err(|error| error.to_string())?;
                foreground_turns
                    .bind_projection_owner_for_test(
                        &snapshot,
                        ToolProjectionOwner::retained(
                            host.resources().tool_executions(),
                            Some(task_runtime.clone()),
                            chat_events.clone(),
                            lease,
                        ),
                    )
                    .map_err(|error| error.to_string())?;
            }
        }
        let projector = Arc::new(SubagentEnvelopeProjector::new(
            bus,
            None,
            registry,
            foreground_turns,
            global_chat_events,
            tools,
        ));
        *projector
            .fixture_lifetimes
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = lifetimes;
        Ok((projector, chat_events))
    }

    #[test]
    fn notification_reads_only_the_bound_database_and_never_replays_tool_results()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let a = Arc::new(ToolExecutionRepository::open(temp.path().join("a"))?);
        let b = Arc::new(ToolExecutionRepository::open(temp.path().join("b"))?);
        let observer = ObservedToolExecutionProjection::new(a.clone());
        let log = ChatEventLog::open(
            temp.path().join("events"),
            crate::chat_event_log::ChatEventRetention::default(),
        )?;
        let identity = EventIdentity::new("same-stream", "same-root")?
            .with_conversation_id("same-conversation")?
            .with_message_id("same-root")?
            .with_execution_id("same-execution")?;
        let event = |sequence, payload| -> Result<ChatEventEnvelope, Box<dyn std::error::Error>> {
            Ok(log.append(
                "workspace-1",
                Some("same-conversation"),
                "same-root",
                ChatDriverEvent::Agent(Box::new(echo_agent::agent::EventEnvelope::new(
                    &identity, sequence, None, payload,
                )?)),
            )?)
        };
        let old = event(
            1,
            echo_agent::agent::AgentEvent::ToolResult {
                call_id: "same-call".into(),
                name: "shell".into(),
                result: ToolResult::success("old database A result"),
            },
        )?;
        assert!(observer.project_envelope_with(&a, &old).is_empty());
        let owner = crate::tool_execution::ToolExecutionOwner::Chat {
            message_id: "same-root".into(),
        };
        let invocation = echo_agent::agent::ToolInvocation {
            requested_name: "shell".into(),
            requested_args: serde_json::json!({"command":"same"}),
            name: "shell".into(),
            args: serde_json::json!({"command":"same"}),
            rewrites: Vec::new(),
        };
        // Fixture setup models the execution-owned writes before notification.
        // This test only qualifies the observer, not a full tool execution.
        b.project_start(
            "workspace-1",
            owner.clone(),
            Some("same-conversation"),
            Some("same-execution"),
            "same-call",
            &invocation,
        )?;
        b.project_finish(
            "workspace-1",
            &owner,
            "same-call",
            &ToolResult::success("new database B result"),
        )?;
        let updates = observer.project_envelope_with(&b, &old);
        let summary = &updates
            .first()
            .ok_or("bound result was not observed")?
            .summary;
        let detail = summary.detail_ref.clone();
        assert_eq!(summary.database_id, b.database_id()?);
        assert_eq!(
            b.detail_manifest("workspace-1", &detail)?
                .result
                .as_ref()
                .map(|result| result.output.as_str()),
            Some("new database B result")
        );
        assert!(observer.project_envelope_with(&a, &old).is_empty());
        assert!(
            a.checked_summaries_for_conversation("workspace-1", "same-conversation")?
                .is_empty()
        );
        // A delayed start reads the current terminal; it cannot regress the row.
        let late_start = event(
            2,
            echo_agent::agent::AgentEvent::ToolCall {
                call_id: "same-call".into(),
                invocation,
            },
        )?;
        assert_eq!(
            observer.project_envelope_with(&b, &late_start)[0].kind,
            ToolExecutionProjectionKind::Finished
        );
        assert_eq!(
            b.detail_manifest("workspace-1", &detail)?
                .result
                .as_ref()
                .map(|result| result.output.as_str()),
            Some("new database B result")
        );
        Ok(())
    }

    async fn register_projection_fixture_invocation(
        host: &Arc<crate::workspace::runtime::WorkspaceRuntimeHost>,
        store: Arc<TaskRuntimeStore>,
        run_id: &str,
    ) -> anyhow::Result<(String, String, ProjectionFixtureSource)> {
        let run = store
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("original fixture parent missing"))?;
        let session = format!("projection-session-{run_id}");
        let execution = format!("projection-execution-{run_id}");
        let mut identity = fixture_invocation_identity(&execution, "explorer");
        identity.agent_session_id = Some(session.clone());
        identity.child_conversation_id = Some(session.clone());
        identity.child_turn_id = Some(execution.clone());
        identity.child_message_id = Some(execution.clone());
        let lifetime = admit_projection_fixture_source(
            host,
            store,
            run_id,
            &run.conversation_id,
            &run.root_message_id,
            &execution,
            identity,
        )
        .await?;
        Ok((session, execution, lifetime))
    }

    fn owner_race_invocation() -> echo_agent::agent::ToolInvocation {
        echo_agent::agent::ToolInvocation {
            requested_name: "read_file".into(),
            requested_args: serde_json::json!({"path":"owner"}),
            name: "read_file".into(),
            args: serde_json::json!({"path":"owner"}),
            rewrites: Vec::new(),
        }
    }

    async fn replace_closed_fixture_host(
        projector: &SubagentEnvelopeProjector,
        temp: &TempDir,
        host: Arc<crate::workspace::runtime::WorkspaceRuntimeHost>,
    ) -> anyhow::Result<Arc<crate::workspace::runtime::WorkspaceRuntimeHost>> {
        let mut replacement = host.workspace().await;
        let id = replacement.id.clone();
        assert!(
            projector
                .workspace_runtimes
                .shutdown_and_evict_if_idle(&id)
                .await?
        );
        drop(host);
        let root = temp.path().join("replacement");
        std::fs::create_dir_all(&root)?;
        replacement.root = root.clone();
        replacement.project_root = None;
        replacement.metadata =
            crate::workspace::WorkspaceMetadata::new(crate::workspace::ProjectLocation::Local {
                path: root,
            });
        replacement.created_at = chrono::Utc::now();
        replacement.product_data_generation.clear();
        projector.workspace_runtimes.get_or_open(replacement).await
    }

    #[tokio::test]
    async fn first_foreground_packet_keeps_original_owner_across_settlement_and_same_id_recreation()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let foreground = ForegroundTurnControl::default();
        let turn = foreground.begin_scoped(
            "workspace-1",
            ForegroundTurnSurface::Gui,
            "conversation-1",
            "message-1",
        )?;
        let (projector, _) = test_projector(SubagentEventBus::new(), foreground, &temp)
            .await
            .map_err(anyhow::Error::msg)?;
        let host = projector
            .workspace_runtimes
            .loaded_host(&crate::workspace::WorkspaceId::from_raw(
                "workspace-1".into(),
            ))
            .await
            .ok_or_else(|| anyhow::anyhow!("original host absent"))?;
        let original = host
            .resources()
            .business_database()
            .database_id()
            .to_owned();
        let start = Arc::new(
            ordinary_envelope(
                1,
                SubagentEvent::DispatchToolStarted {
                    parent: "primary".into(),
                    agent: "explorer".into(),
                    call_id: "same-call".into(),
                    invocation: owner_race_invocation(),
                    execution_id: Some("execution-1".into()),
                    run_id: None,
                },
            )
            .map_err(anyhow::Error::msg)?,
        );
        host.resources().tool_executions().project_start(
            "workspace-1",
            crate::tool_execution::ToolExecutionOwner::Subagent {
                subagent_run_id: "execution-1".into(),
            },
            Some("child-conversation"),
            None,
            "same-call",
            &owner_race_invocation(),
        )?;
        let (entered, release) = projector.park_next_owner_capture();
        let worker = projector.clone();
        let mut first = tokio::spawn(async move { worker.ingest(start).await });
        tokio::select! {
            ready=entered=>ready?,
            early=&mut first=>return Err(anyhow::anyhow!("foreground first packet ended before original-owner barrier: {early:?}")),
        }
        turn.settle_after_observers(crate::chat_driver::TurnOutcome::Completed)
            .await?;
        let busy = projector
            .workspace_runtimes
            .shutdown_and_evict_if_idle(host.id())
            .await
            .err()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "snapshot settlement released the captured original projection owner"
                )
            })?;
        assert!(
            busy.to_string().contains("controls: 1"),
            "wrong retirement failure: {busy}"
        );
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("capture worker ended"))?;
        let projected = first.await??;
        assert_eq!(projected[0].tool_updates[0].summary.database_id, original);
        projector
            .ingest(Arc::new(
                ordinary_envelope(
                    2,
                    SubagentEvent::DispatchToolCompleted {
                        parent: "primary".into(),
                        agent: "explorer".into(),
                        call_id: "same-call".into(),
                        name: "read_file".into(),
                        result: ToolResult::success("original A"),
                        execution_id: Some("execution-1".into()),
                        run_id: None,
                    },
                )
                .map_err(anyhow::Error::msg)?,
            ))
            .await?;
        let replacement = replace_closed_fixture_host(&projector, &temp, host).await?;
        assert_ne!(
            replacement.resources().business_database().database_id(),
            original
        );
        assert!(
            projector
                .ingest(Arc::new(
                    ordinary_envelope(
                        3,
                        SubagentEvent::DispatchToolStarted {
                            parent: "primary".into(),
                            agent: "explorer".into(),
                            call_id: "same-call".into(),
                            invocation: owner_race_invocation(),
                            execution_id: Some("execution-1".into()),
                            run_id: None
                        }
                    )
                    .map_err(anyhow::Error::msg)?
                ))
                .await
                .is_err()
        );
        assert!(
            replacement
                .resources()
                .tool_executions()
                .checked_summaries_for_conversation("workspace-1", "conversation-1")?
                .is_empty()
        );
        projector
            .finish_fixture_sources()
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    #[tokio::test]
    async fn first_invocation_packet_pins_actual_store_and_host_before_identity_validation()
    -> anyhow::Result<()> {
        use crate::tasks::task_runtime::{AttendedMode, DomainProfile};
        let temp = tempfile::tempdir()?;
        let registry = test_workspace_registry(&temp, "workspace-1")
            .await
            .map_err(anyhow::Error::msg)?;
        let host = registry
            .loaded_host(&crate::workspace::WorkspaceId::from_raw(
                "workspace-1".into(),
            ))
            .await
            .ok_or_else(|| anyhow::anyhow!("original host absent"))?;
        let store = host.task_runtime().await?;
        store.create_run(
            "run-a",
            "workspace-1",
            "conversation-1",
            "message-1",
            DomainProfile::General,
            "inspect",
            "task_runtime",
            AttendedMode::Attended,
        )?;
        let _source_lifetime = store.test_resource_scope();
        let (session_id, execution_id, _source_lifetime) =
            register_projection_fixture_invocation(&host, store.clone(), "run-a").await?;
        let log = Arc::new(ChatEventLog::open(
            temp.path().join("events"),
            crate::chat_event_log::ChatEventRetention::default(),
        )?);
        let projector = Arc::new(SubagentEnvelopeProjector::new(
            SubagentEventBus::new(),
            None,
            registry,
            ForegroundTurnControl::default(),
            log,
            Arc::new(ToolExecutionRepository::open(
                temp.path().join("global-tools"),
            )?),
        ));
        let identity = EventIdentity::new("invocation-owner-race", "message-1")?
            .with_conversation_id("conversation-1")?
            .with_message_id("message-1")?
            .with_run_id("run-a")?
            .with_execution_id(execution_id.clone())?;
        let event = |sequence, payload| -> anyhow::Result<Arc<SubagentEventEnvelope>> {
            Ok(Arc::new(EventEnvelope::new(
                &identity,
                sequence,
                None,
                SubagentEventPayload {
                    invocation: SubagentInvocationIdentity {
                        agent_session_id: Some(session_id.clone()),
                        child_conversation_id: Some(session_id.clone()),
                        child_turn_id: Some(execution_id.clone()),
                        child_message_id: Some(execution_id.clone()),
                        parent_agent: "primary".into(),
                        agent_name: "explorer".into(),
                        parent_execution_id: None,
                        agent_path: Some("primary/explorer".into()),
                        task_id: None,
                        attempt: None,
                        plan_revision: None,
                    },
                    event: payload,
                },
            )?))
        };
        let start = event(
            1,
            SubagentEvent::DispatchToolStarted {
                parent: "primary".into(),
                agent: "explorer".into(),
                call_id: "same-call".into(),
                invocation: owner_race_invocation(),
                execution_id: Some(execution_id.clone()),
                run_id: Some("run-a".into()),
            },
        )?;
        let original = store
            .sqlite_database_id()
            .ok_or_else(|| anyhow::anyhow!("Task lacks actual SQL owner"))?
            .to_owned();
        host.resources().tool_executions().project_start(
            "workspace-1",
            crate::tool_execution::ToolExecutionOwner::Subagent {
                subagent_run_id: execution_id.clone(),
            },
            Some(&session_id),
            Some("run-a"),
            "same-call",
            &owner_race_invocation(),
        )?;
        let (entered, release) = projector.park_next_owner_capture();
        let worker = projector.clone();
        let mut first = tokio::spawn(async move { worker.ingest(start).await });
        tokio::select! {
            ready=entered=>ready?,
            early=&mut first=>return Err(anyhow::anyhow!("Task first packet ended before original-owner barrier: {early:?}")),
        }
        let busy = projector
            .workspace_runtimes
            .shutdown_and_evict_if_idle(host.id())
            .await
            .err()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Task lookup lost its original host receipt before assignment validation"
                )
            })?;
        assert!(
            busy.to_string().contains("controls: 1"),
            "wrong retirement failure: {busy}"
        );
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("capture worker ended"))?;
        let projected = first.await??;
        assert_eq!(projected[0].tool_updates[0].summary.database_id, original);
        projector
            .ingest(event(
                2,
                SubagentEvent::DispatchToolCompleted {
                    parent: "primary".into(),
                    agent: "explorer".into(),
                    call_id: "same-call".into(),
                    name: "read_file".into(),
                    result: ToolResult::success("original Task A"),
                    execution_id: Some(execution_id.clone()),
                    run_id: Some("run-a".into()),
                },
            )?)
            .await?;
        drop(store);
        let replacement = replace_closed_fixture_host(&projector, &temp, host).await?;
        assert_ne!(
            replacement.resources().business_database().database_id(),
            original
        );
        assert!(
            projector
                .ingest(event(
                    3,
                    SubagentEvent::DispatchToolStarted {
                        parent: "primary".into(),
                        agent: "explorer".into(),
                        call_id: "same-call".into(),
                        invocation: owner_race_invocation(),
                        execution_id: Some(execution_id.clone()),
                        run_id: Some("run-a".into())
                    }
                )?)
                .await
                .is_err()
        );
        assert!(
            replacement
                .resources()
                .tool_executions()
                .checked_summaries_for_conversation("workspace-1", "conversation-1")?
                .is_empty()
        );
        _source_lifetime
            .finish()
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    #[test]
    fn maps_every_display_event_without_parsing_execution_identity() -> Result<(), String> {
        let started = ordinary_envelope(
            1,
            SubagentEvent::DispatchStarted {
                parent: "primary".to_string(),
                agent: "explorer".to_string(),
                mode: ExecutionMode::Sync,
                task: "inspect".to_string(),
                execution_id: Some("execution-1".to_string()),
                run_id: None,
                conversation_id: Some("conversation-1".to_string()),
                message_id: Some("message-1".to_string()),
                background: false,
            },
        )?;
        validate_route_identity(&started).map_err(|error| error.to_string())?;
        assert_eq!(
            runtime_event_kind(&started.payload.event),
            RuntimeEventKind::Started
        );
        let payload = event_payload(&started.payload.event).map_err(|error| error.to_string())?;
        assert_eq!(
            payload.get("task").and_then(serde_json::Value::as_str),
            Some("inspect")
        );
        let outcome = SubagentOutcome::terminal(SubagentStatus::Completed, "done", Vec::new());
        let classes = vec![
            (
                SubagentEvent::UplinkReceived {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    direction: "parent".to_string(),
                    status: "event_emitted".to_string(),
                    summary: "question".to_string(),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::SubagentEscalationRequested,
            ),
            (started.payload.event, RuntimeEventKind::Started),
            (
                SubagentEvent::DispatchIsolationObserved {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    isolation: ObservedIsolation::new("context"),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::IsolationObserved,
            ),
            (
                SubagentEvent::DispatchThinkingStarted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::ThinkingStarted,
            ),
            (
                SubagentEvent::DispatchThinkingDelta {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    content: "think".to_string(),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::ThinkingDelta,
            ),
            (
                SubagentEvent::DispatchThinkingEnded {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    prompt_tokens: 2,
                    completion_tokens: 3,
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::ThinkingEnded,
            ),
            (
                SubagentEvent::DispatchTokenDelta {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    content: "answer".to_string(),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::TokenDelta,
            ),
            (
                SubagentEvent::DispatchLlmUsage {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    model: "test".to_string(),
                    prompt_tokens: 2,
                    completion_tokens: 3,
                    total_tokens: 5,
                    cached_prompt_tokens: 1,
                    cache_creation_prompt_tokens: 0,
                    usage_reported: true,
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::Usage,
            ),
            (
                SubagentEvent::DispatchToolStarted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    call_id: "call-1".to_string(),
                    invocation: echo_agent::agent::ToolInvocation {
                        requested_name: "read_file".to_string(),
                        requested_args: serde_json::json!({"path": "README.md"}),
                        name: "read_file".to_string(),
                        args: serde_json::json!({"path": "README.md"}),
                        rewrites: Vec::new(),
                    },
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::ToolStarted,
            ),
            (
                SubagentEvent::DispatchToolCompleted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    call_id: "call-1".to_string(),
                    name: "read_file".to_string(),
                    result: ToolResult::success("ok"),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::ToolCompleted,
            ),
            (
                SubagentEvent::DispatchCompleted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    duration_ms: 10,
                    tokens_used: Some(5),
                    iterations: Some(1),
                    output: "done".to_string(),
                    outcome: outcome.clone(),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::Completed,
            ),
            (
                SubagentEvent::DispatchFailed {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    error: "failed".to_string(),
                    status: SubagentStatus::TimedOut,
                    outcome: SubagentOutcome::terminal(
                        SubagentStatus::TimedOut,
                        "failed",
                        vec!["continue".to_string()],
                    ),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::TimedOut,
            ),
            (
                SubagentEvent::DispatchCancelled {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    outcome: SubagentOutcome::terminal(
                        SubagentStatus::Cancelled,
                        "cancelled",
                        Vec::new(),
                    ),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
                RuntimeEventKind::Cancelled,
            ),
        ];
        for (event, expected) in classes {
            assert_eq!(runtime_event_kind(&event), expected);
            assert!(
                event_payload(&event)
                    .map_err(|error| error.to_string())?
                    .is_object()
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_payload_route_that_conflicts_with_envelope() -> Result<(), String> {
        let envelope = ordinary_envelope(
            1,
            SubagentEvent::DispatchThinkingStarted {
                parent: "primary".to_string(),
                agent: "reviewer".to_string(),
                execution_id: Some("execution-1".to_string()),
                run_id: None,
            },
        )?;
        assert!(matches!(
            validate_route_identity(&envelope),
            Err(SubagentEventProjectionError::InvalidIdentity(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn dispatch_started_json_preserves_child_target_before_tool_result() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let foreground = ForegroundTurnControl::default();
        let _turn = foreground
            .begin_scoped(
                "workspace-1",
                ForegroundTurnSurface::Gui,
                "conversation-1",
                "message-1",
            )
            .map_err(|error| error.to_string())?;
        let (projector, _) = test_projector(SubagentEventBus::new(), foreground, &temp).await?;
        let original = ordinary_envelope(
            1,
            SubagentEvent::DispatchStarted {
                parent: "primary".into(),
                agent: "explorer".into(),
                mode: ExecutionMode::Sync,
                task: "等待子调用自己的人工确认".into(),
                execution_id: Some("execution-1".into()),
                run_id: None,
                conversation_id: Some("conversation-1".into()),
                message_id: Some("message-1".into()),
                background: false,
            },
        )?;
        let mut payload = original.payload;
        payload.invocation.agent_session_id = Some("child-session".into());
        payload.invocation.child_conversation_id = Some("child-conversation".into());
        payload.invocation.child_turn_id = Some("child-turn".into());
        payload.invocation.child_message_id = Some("child-message".into());
        // Rebuild through the real envelope constructor so the content hash is
        // the actual serialized payload witness, never hand patched.
        let identity = EventIdentity::new("subagent-stream", "message-1")
            .map_err(|error| error.to_string())?
            .with_conversation_id("conversation-1")
            .map_err(|error| error.to_string())?
            .with_message_id("message-1")
            .map_err(|error| error.to_string())?
            .with_execution_id("execution-1")
            .map_err(|error| error.to_string())?;
        let envelope =
            EventEnvelope::new(&identity, 1, None, payload).map_err(|error| error.to_string())?;
        let projected = projector
            .ingest(Arc::new(envelope))
            .await
            .map_err(|error| error.to_string())?;
        let first = projected
            .first()
            .ok_or_else(|| "DispatchStarted was not projected".to_string())?;
        let wire = serde_json::to_value(&first.envelope).map_err(|error| error.to_string())?;
        let serialized = serde_json::to_string(&wire).map_err(|error| error.to_string())?;
        for (key, value) in [
            ("agent_session_id", "child-session"),
            ("child_conversation_id", "child-conversation"),
            ("child_turn_id", "child-turn"),
            ("child_message_id", "child-message"),
        ] {
            assert!(
                serialized.contains(&format!("\"{key}\":\"{value}\"")),
                "missing original child field {key}"
            );
        }
        assert_eq!(projected.len(), 1);
        projector.finish_fixture_sources().await?;
        Ok(())
    }

    #[tokio::test]
    async fn projects_ordered_events_once_into_existing_chat_log() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let foreground_turns = ForegroundTurnControl::default();
        let _turn = foreground_turns
            .begin_scoped(
                "workspace-1",
                ForegroundTurnSurface::Gui,
                "conversation-1",
                "message-1",
            )
            .map_err(|error| error.to_string())?;
        let (projector, chat_events) =
            test_projector(SubagentEventBus::new(), foreground_turns, &temp).await?;
        let events = [
            ordinary_envelope(
                1,
                SubagentEvent::DispatchStarted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    mode: ExecutionMode::Sync,
                    task: "inspect".to_string(),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                    conversation_id: Some("conversation-1".to_string()),
                    message_id: Some("message-1".to_string()),
                    background: false,
                },
            )?,
            ordinary_envelope(
                2,
                SubagentEvent::DispatchThinkingDelta {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    content: "reasoning".to_string(),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
            )?,
            ordinary_envelope(
                3,
                SubagentEvent::DispatchTokenDelta {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    content: "answer".to_string(),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
            )?,
            ordinary_envelope(
                4,
                SubagentEvent::DispatchCompleted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    duration_ms: 12,
                    tokens_used: Some(8),
                    iterations: Some(1),
                    output: "answer".to_string(),
                    outcome: SubagentOutcome::terminal(
                        SubagentStatus::Completed,
                        "done",
                        Vec::new(),
                    ),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
            )?,
        ];
        for event in events {
            let projected = projector
                .ingest(Arc::new(event))
                .await
                .map_err(|error| error.to_string())?;
            assert_eq!(projected.len(), 1);
        }
        let duplicate = projector
            .ingest(Arc::new(ordinary_envelope(
                4,
                SubagentEvent::DispatchCompleted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    duration_ms: 12,
                    tokens_used: Some(8),
                    iterations: Some(1),
                    output: "answer".to_string(),
                    outcome: SubagentOutcome::terminal(
                        SubagentStatus::Completed,
                        "done",
                        Vec::new(),
                    ),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                },
            )?))
            .await
            .map_err(|error| error.to_string())?;
        assert!(duplicate.is_empty());

        let replay = chat_events
            .replay("workspace-1", Some("conversation-1"), "message-1", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(replay.events.len(), 4);
        let sequences = replay
            .events
            .iter()
            .filter_map(|event| match &event.payload {
                ChatDriverEvent::Execution(event) => event
                    .framework_event
                    .as_ref()
                    .map(|metadata| metadata.sequence),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(sequences, vec![1, 2, 3, 4]);
        projector.finish_fixture_sources().await?;
        Ok(())
    }

    #[tokio::test]
    async fn invocation_event_resolves_its_original_runtime_owner_without_ui_focus()
    -> Result<(), String> {
        use crate::tasks::task_runtime::{AttendedMode, DomainProfile};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let registry = test_workspace_registry(&temp, "workspace-task").await?;
        let host = registry
            .loaded_host(&crate::workspace::WorkspaceId::from_raw(
                "workspace-task".into(),
            ))
            .await
            .ok_or("workspace fixture host missing")?;
        let task_runtime = host
            .task_runtime()
            .await
            .map_err(|error| error.to_string())?;
        task_runtime
            .create_run(
                "run-1",
                "workspace-task",
                "conversation-task",
                "message-task",
                DomainProfile::General,
                "inspect",
                "task_runtime",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        let _source_lifetime = task_runtime.test_resource_scope();
        let (session_id, execution_id, _source_lifetime) =
            register_projection_fixture_invocation(&host, task_runtime.clone(), "run-1")
                .await
                .map_err(|error| error.to_string())?;
        let bus = SubagentEventBus::new();
        let global_chat_events = Arc::new(
            ChatEventLog::open(
                temp.path().join("chat-events"),
                crate::chat_event_log::ChatEventRetention::default(),
            )
            .map_err(|error| error.to_string())?,
        );
        let chat_events = host.resources().chat_events();
        let projector = SubagentEnvelopeProjector::new(
            bus,
            None,
            registry,
            ForegroundTurnControl::default(),
            global_chat_events.clone(),
            Arc::new(
                ToolExecutionRepository::open(temp.path().join("tools"))
                    .map_err(|error| error.to_string())?,
            ),
        );
        let identity = EventIdentity::new("invocation-stream", "message-task")
            .map_err(|error| error.to_string())?
            .with_conversation_id("conversation-task")
            .map_err(|error| error.to_string())?
            .with_run_id("run-1")
            .map_err(|error| error.to_string())?
            .with_message_id("message-task")
            .map_err(|error| error.to_string())?
            .with_execution_id(execution_id.clone())
            .map_err(|error| error.to_string())?;
        let envelope = EventEnvelope::new(
            &identity,
            1,
            None,
            SubagentEventPayload {
                invocation: SubagentInvocationIdentity {
                    agent_session_id: Some(session_id.clone()),
                    child_conversation_id: Some(session_id.clone()),
                    child_turn_id: Some(execution_id.clone()),
                    child_message_id: Some(execution_id.clone()),
                    parent_agent: "primary".to_string(),
                    agent_name: "explorer".to_string(),
                    parent_execution_id: None,
                    agent_path: Some("primary/explorer".to_string()),
                    task_id: None,
                    attempt: None,
                    plan_revision: None,
                },
                event: SubagentEvent::DispatchStarted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    mode: ExecutionMode::Fork,
                    task: "inspect".to_string(),
                    execution_id: Some(execution_id.clone()),
                    run_id: Some("run-1".to_string()),
                    conversation_id: Some("conversation-task".to_string()),
                    message_id: Some("message-task".to_string()),
                    background: false,
                },
            },
        )
        .map_err(|error| error.to_string())?;
        projector
            .ingest(Arc::new(envelope))
            .await
            .map_err(|error| error.to_string())?;

        let replay = chat_events
            .replay(
                "workspace-task",
                Some("conversation-task"),
                "message-task",
                0,
            )
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            replay.events.first().map(|event| &event.payload),
            Some(ChatDriverEvent::Execution(event))
                if event.execution_id.as_deref() == Some(execution_id.as_str())
        ));
        assert!(
            global_chat_events
                .replay(
                    "workspace-task",
                    Some("conversation-task"),
                    "message-task",
                    0
                )
                .map_err(|error| error.to_string())?
                .events
                .is_empty(),
            "workspace Task facts must not be stored in the global journal"
        );

        let conflicting_identity = EventIdentity::new("invocation-conflict", "message-task")
            .map_err(|error| error.to_string())?
            .with_conversation_id("conversation-task")
            .map_err(|error| error.to_string())?
            .with_run_id("run-1")
            .map_err(|error| error.to_string())?
            .with_message_id("message-task")
            .map_err(|error| error.to_string())?
            .with_execution_id(execution_id.clone())
            .map_err(|error| error.to_string())?;
        let conflict = EventEnvelope::new(
            &conflicting_identity,
            1,
            None,
            SubagentEventPayload {
                invocation: SubagentInvocationIdentity {
                    agent_session_id: Some(session_id.clone()),
                    child_conversation_id: Some(session_id.clone()),
                    child_turn_id: Some("another-child-turn".into()),
                    child_message_id: Some(execution_id.clone()),
                    parent_agent: "primary".to_string(),
                    agent_name: "explorer".to_string(),
                    parent_execution_id: None,
                    agent_path: Some("primary/explorer".to_string()),
                    task_id: None,
                    attempt: None,
                    plan_revision: None,
                },
                event: SubagentEvent::DispatchThinkingStarted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    execution_id: Some(execution_id.clone()),
                    run_id: Some("run-1".to_string()),
                },
            },
        )
        .map_err(|error| error.to_string())?;
        assert!(matches!(
            projector.ingest(Arc::new(conflict)).await,
            Err(SubagentEventProjectionError::InvalidIdentity(_))
        ));
        _source_lifetime.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn continuation_event_keeps_framework_active_turn_in_chat_envelope() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let foreground_turns = ForegroundTurnControl::default();
        let _turn = foreground_turns
            .begin_scoped(
                "workspace-1",
                ForegroundTurnSurface::Gui,
                "conversation-1",
                "message-root",
            )
            .map_err(|error| error.to_string())?;
        let (projector, _) =
            test_projector(SubagentEventBus::new(), foreground_turns, &temp).await?;
        let identity = EventIdentity::new("continuation-stream", "continuation-turn")
            .map_err(|error| error.to_string())?
            .with_conversation_id("conversation-1")
            .map_err(|error| error.to_string())?
            .with_message_id("message-root")
            .map_err(|error| error.to_string())?
            .with_execution_id("continuation-execution")
            .map_err(|error| error.to_string())?;
        let envelope = EventEnvelope::new(
            &identity,
            1,
            None,
            SubagentEventPayload {
                invocation: fixture_invocation_identity("continuation-execution", "explorer"),
                event: SubagentEvent::DispatchStarted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    mode: ExecutionMode::Fork,
                    task: "continue".to_string(),
                    execution_id: Some("continuation-execution".to_string()),
                    run_id: None,
                    conversation_id: Some("conversation-1".to_string()),
                    message_id: Some("message-root".to_string()),
                    background: false,
                },
            },
        )
        .map_err(|error| error.to_string())?;
        let projected = projector
            .ingest(Arc::new(envelope))
            .await
            .map_err(|error| error.to_string())?;
        let event = projected
            .first()
            .ok_or_else(|| "missing continuation projection".to_string())?;
        assert_eq!(event.envelope.root_turn_id, "message-root");
        assert_eq!(event.envelope.turn_id, "continuation-turn");
        assert_eq!(event.envelope.message_id, "message-root");
        projector.finish_fixture_sources().await?;
        Ok(())
    }

    #[tokio::test]
    async fn missing_tool_rows_are_not_rebuilt_by_notification_or_replay() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let foreground_turns = ForegroundTurnControl::default();
        let _turn = foreground_turns
            .begin_scoped(
                "workspace-1",
                ForegroundTurnSurface::Gui,
                "conversation-1",
                "message-1",
            )
            .map_err(|error| error.to_string())?;
        let (projector, chat_events) =
            test_projector(SubagentEventBus::new(), foreground_turns, &temp).await?;
        projector
            .ingest(Arc::new(ordinary_envelope(
                1,
                SubagentEvent::DispatchStarted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    mode: ExecutionMode::Fork,
                    task: "inspect".to_string(),
                    execution_id: Some("execution-1".to_string()),
                    run_id: None,
                    conversation_id: Some("conversation-1".to_string()),
                    message_id: Some("message-1".to_string()),
                    background: false,
                },
            )?))
            .await
            .map_err(|error| error.to_string())?;
        let orphan = Arc::new(ordinary_envelope(
            2,
            SubagentEvent::DispatchToolCompleted {
                parent: "primary".to_string(),
                agent: "explorer".to_string(),
                call_id: "missing-call".to_string(),
                name: "read_file".to_string(),
                result: ToolResult::success("done"),
                execution_id: Some("execution-1".to_string()),
                run_id: None,
            },
        )?);
        let projected = projector
            .ingest(orphan.clone())
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(projected.len(), 1);
        assert!(
            projected
                .first()
                .is_some_and(|event| event.tool_updates.is_empty())
        );
        assert!(
            projector
                .ingest(orphan)
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );

        let start = Arc::new(ordinary_envelope(
            3,
            SubagentEvent::DispatchToolStarted {
                parent: "primary".to_string(),
                agent: "explorer".to_string(),
                call_id: "missing-call".to_string(),
                invocation: echo_agent::agent::ToolInvocation {
                    requested_name: "read_file".to_string(),
                    requested_args: serde_json::json!({"path": "README.md"}),
                    name: "read_file".to_string(),
                    args: serde_json::json!({"path": "README.md"}),
                    rewrites: Vec::new(),
                },
                execution_id: Some("execution-1".to_string()),
                run_id: None,
            },
        )?);
        projector
            .ingest(start)
            .await
            .map_err(|error| error.to_string())?;

        let retry_trigger = Arc::new(ordinary_envelope(
            4,
            SubagentEvent::DispatchTokenDelta {
                parent: "primary".to_string(),
                agent: "explorer".to_string(),
                content: "continue".to_string(),
                execution_id: Some("execution-1".to_string()),
                run_id: None,
            },
        )?);
        let retried = projector
            .ingest(retry_trigger)
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            retried
                .first()
                .is_some_and(|event| event.tool_updates.is_empty())
        );
        let host = projector
            .workspace_runtimes
            .loaded_host(&crate::workspace::WorkspaceId::from_raw(
                "workspace-1".into(),
            ))
            .await
            .ok_or("original notification host is absent")?;
        assert!(
            host.resources()
                .tool_executions()
                .checked_summaries_for_conversation("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?
                .is_empty(),
            "UI events must not reconstruct missing execution facts"
        );
        assert_eq!(
            chat_events
                .replay("workspace-1", Some("conversation-1"), "message-1", 0,)
                .map_err(|error| error.to_string())?
                .events
                .len(),
            4
        );
        projector.finish_fixture_sources().await?;
        Ok(())
    }

    #[tokio::test]
    async fn retained_replay_marks_unrecoverable_transient_gap() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let foreground_turns = ForegroundTurnControl::default();
        let _turn = foreground_turns
            .begin_scoped(
                "workspace-1",
                ForegroundTurnSurface::Gui,
                "conversation-1",
                "message-1",
            )
            .map_err(|error| error.to_string())?;
        let bus = SubagentEventBus::with_capacity(2);
        let (projector, _) = test_projector(bus.clone(), foreground_turns, &temp).await?;
        let identity = EventIdentity::new("gap-stream", "message-1")
            .map_err(|error| error.to_string())?
            .with_conversation_id("conversation-1")
            .map_err(|error| error.to_string())?
            .with_message_id("message-1")
            .map_err(|error| error.to_string())?
            .with_execution_id("execution-gap")
            .map_err(|error| error.to_string())?;
        let invocation = fixture_invocation_identity("execution-gap", "explorer");
        let publisher = bus
            .publisher(identity, invocation)
            .map_err(|error| error.to_string())?;
        publisher
            .emit(SubagentEvent::DispatchStarted {
                parent: "primary".to_string(),
                agent: "explorer".to_string(),
                mode: ExecutionMode::Sync,
                task: "inspect".to_string(),
                execution_id: Some("execution-gap".to_string()),
                run_id: None,
                conversation_id: Some("conversation-1".to_string()),
                message_id: Some("message-1".to_string()),
                background: false,
            })
            .map_err(|error| error.to_string())?;
        for content in ["a", "b", "c", "d"] {
            publisher
                .emit(SubagentEvent::DispatchTokenDelta {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    content: content.to_string(),
                    execution_id: Some("execution-gap".to_string()),
                    run_id: None,
                })
                .map_err(|error| error.to_string())?;
        }
        let terminal = publisher
            .emit(SubagentEvent::DispatchCompleted {
                parent: "primary".to_string(),
                agent: "explorer".to_string(),
                duration_ms: 20,
                tokens_used: Some(10),
                iterations: Some(1),
                output: "abcd".to_string(),
                outcome: SubagentOutcome::terminal(SubagentStatus::Completed, "done", Vec::new()),
                execution_id: Some("execution-gap".to_string()),
                run_id: None,
            })
            .map_err(|error| error.to_string())?;

        let projected = projector
            .ingest(terminal)
            .await
            .map_err(|error| error.to_string())?;
        let kinds = projected
            .iter()
            .filter_map(|event| match &event.envelope.payload {
                ChatDriverEvent::Execution(event) => Some(event.event),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![
                RuntimeEventKind::Started,
                RuntimeEventKind::SubagentStreamGap,
                RuntimeEventKind::TokenDelta,
                RuntimeEventKind::Completed,
            ]
        );
        projector.finish_fixture_sources().await?;
        Ok(())
    }

    #[tokio::test]
    async fn workspace_commit_and_live_delivery_use_original_log_without_global_fallback()
    -> anyhow::Result<()> {
        #[derive(Default)]
        struct Sink {
            events: Mutex<Vec<ChatEventEnvelope>>,
            tools: Mutex<Vec<String>>,
        }
        impl crate::chat_driver::ChatSink for Sink {
            fn on_event(&self, _event: ChatDriverEvent) -> bool {
                false
            }
            fn on_journaled_event(&self, envelope: ChatEventEnvelope) -> bool {
                self.events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(envelope);
                true
            }
            fn on_tool_execution_projection(&self, update: &ToolExecutionProjectionUpdate) -> bool {
                self.tools
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(update.summary.database_id.clone());
                true
            }
        }
        let temp = tempfile::tempdir()?;
        let foreground = ForegroundTurnControl::default();
        let turn = foreground.begin_scoped(
            "workspace-1",
            ForegroundTurnSurface::Gui,
            "conversation-1",
            "message-1",
        )?;
        let (projector, log) = test_projector(SubagentEventBus::new(), foreground, &temp)
            .await
            .map_err(anyhow::Error::msg)?;
        let host = projector
            .workspace_runtimes
            .loaded_host(&crate::workspace::WorkspaceId::from_raw(
                "workspace-1".into(),
            ))
            .await
            .ok_or_else(|| anyhow::anyhow!("workspace host absent"))?;
        let tools = host.resources().tool_executions();
        let database_id = tools.database_id()?.to_owned();
        let original = Arc::new(Sink::default());
        let decoy = Arc::new(Sink::default());
        let _live = crate::chat_event_log::bind_surface_chat_sink(
            crate::chat_event_log::ChatSurface::Gui,
            original.clone(),
            log.clone(),
            tools.clone(),
            "workspace-1",
            Some("conversation-1".into()),
            "message-1",
        );
        let _global = crate::chat_event_log::bind_surface_chat_sink(
            crate::chat_event_log::ChatSurface::Gui,
            decoy.clone(),
            projector.chat_events.clone(),
            projector.tool_projector.repository.clone(),
            "workspace-1",
            Some("conversation-1".into()),
            "message-1",
        );
        let (committed, mut receiver) = tokio::sync::broadcast::channel(4);
        let replay = Mutex::new(VecDeque::new());
        for (sequence, payload) in [
            (
                1,
                SubagentEvent::DispatchToolStarted {
                    parent: "primary".into(),
                    agent: "explorer".into(),
                    call_id: "same-call".into(),
                    invocation: owner_race_invocation(),
                    execution_id: Some("execution-1".into()),
                    run_id: None,
                },
            ),
            (
                2,
                SubagentEvent::DispatchToolCompleted {
                    parent: "primary".into(),
                    agent: "explorer".into(),
                    call_id: "same-call".into(),
                    name: "read_file".into(),
                    result: ToolResult::success("workspace result"),
                    execution_id: Some("execution-1".into()),
                    run_id: None,
                },
            ),
        ] {
            // Only execution callbacks create tool facts in production. This
            // observer test seeds each durable state before publishing it.
            let owner = crate::tool_execution::ToolExecutionOwner::Subagent {
                subagent_run_id: "execution-1".into(),
            };
            if sequence == 1 {
                tools.project_start(
                    "workspace-1",
                    owner,
                    Some("child-conversation"),
                    None,
                    "same-call",
                    &owner_race_invocation(),
                )?;
            } else {
                tools.project_finish(
                    "workspace-1",
                    &owner,
                    "same-call",
                    &ToolResult::success("workspace result"),
                )?;
            }
            let result = projector
                .ingest(Arc::new(
                    ordinary_envelope(sequence, payload).map_err(anyhow::Error::msg)?,
                ))
                .await?;
            assert_eq!(
                result[0].live_delivery,
                Some(ProjectedEventLiveDelivery {
                    had_live_sink: true,
                    all_succeeded: true,
                })
            );
            deliver_projection_result(&committed, &replay, Ok(result));
        }
        assert_eq!(
            original
                .events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len(),
            2
        );
        assert_eq!(
            *original
                .tools
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            vec![database_id.clone(), database_id]
        );
        assert!(
            decoy
                .events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        assert!(
            decoy
                .tools
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        assert_eq!(
            log.replay("workspace-1", Some("conversation-1"), "message-1", 0)?
                .events
                .len(),
            2
        );
        assert!(
            projector
                .chat_events
                .replay("workspace-1", Some("conversation-1"), "message-1", 0,)?
                .events
                .is_empty()
        );
        assert!(
            replay
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        drop(_live);
        drop(_global);
        turn.settle_after_observers(crate::chat_driver::TurnOutcome::Completed)
            .await?;
        assert!(
            projector
                .workspace_runtimes
                .shutdown_and_evict_if_idle(host.id())
                .await?
        );
        projector
            .finish_fixture_sources()
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    #[tokio::test]
    async fn service_is_the_single_bus_subscriber_and_publishes_background_commits()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let foreground_turns = ForegroundTurnControl::default();
        let _turn = foreground_turns
            .begin_scoped(
                "workspace-1",
                ForegroundTurnSurface::Gui,
                "conversation-1",
                "message-1",
            )
            .map_err(|error| error.to_string())?;
        let bus = SubagentEventBus::new();
        let (projector, _) = test_projector(bus.clone(), foreground_turns, &temp).await?;
        let service = SubagentEnvelopeProjectionService::start(projector.clone());
        let mut committed = service.subscribe_committed();
        assert_eq!(bus.envelope_subscriber_count(), 1);

        let identity = EventIdentity::new("service-stream", "message-1")
            .map_err(|error| error.to_string())?
            .with_conversation_id("conversation-1")
            .map_err(|error| error.to_string())?
            .with_message_id("message-1")
            .map_err(|error| error.to_string())?
            .with_execution_id("service-execution")
            .map_err(|error| error.to_string())?;
        let publisher = bus
            .publisher(
                identity,
                fixture_invocation_identity("service-execution", "explorer"),
            )
            .map_err(|error| error.to_string())?;
        publisher
            .emit(SubagentEvent::DispatchStarted {
                parent: "primary".to_string(),
                agent: "explorer".to_string(),
                mode: ExecutionMode::Fork,
                task: "background inspection".to_string(),
                execution_id: Some("service-execution".to_string()),
                run_id: None,
                conversation_id: Some("conversation-1".to_string()),
                message_id: Some("message-1".to_string()),
                background: true,
            })
            .map_err(|error| error.to_string())?;
        let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), committed.recv())
            .await
            .map_err(|_| "timed out waiting for committed projection".to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            &delivered.envelope.payload,
            ChatDriverEvent::Execution(event) if event.event == RuntimeEventKind::Started
        ));
        assert!(
            service
                .replay_committed()
                .iter()
                .any(|candidate| { candidate.envelope.event_id == delivered.envelope.event_id })
        );
        service.shutdown_and_join().await?;
        projector.finish_fixture_sources().await?;
        Ok(())
    }

    #[tokio::test]
    async fn lag_recovery_discovers_short_streams_that_were_never_observed() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let foreground_turns = ForegroundTurnControl::default();
        let _turn = foreground_turns
            .begin_scoped(
                "workspace-1",
                ForegroundTurnSurface::Gui,
                "conversation-1",
                "message-1",
            )
            .map_err(|error| error.to_string())?;
        let bus = SubagentEventBus::with_capacity(8);
        let (projector, _) = test_projector(bus.clone(), foreground_turns, &temp).await?;
        for (stream_id, execution_id) in [
            ("unseen-stream-a", "unseen-execution-a"),
            ("unseen-stream-b", "unseen-execution-b"),
        ] {
            let identity = EventIdentity::new(stream_id, "message-1")
                .map_err(|error| error.to_string())?
                .with_conversation_id("conversation-1")
                .map_err(|error| error.to_string())?
                .with_message_id("message-1")
                .map_err(|error| error.to_string())?
                .with_execution_id(execution_id)
                .map_err(|error| error.to_string())?;
            let publisher = bus
                .publisher(
                    identity,
                    fixture_invocation_identity(execution_id, "explorer"),
                )
                .map_err(|error| error.to_string())?;
            publisher
                .emit(SubagentEvent::DispatchStarted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    mode: ExecutionMode::Fork,
                    task: "short background task".to_string(),
                    execution_id: Some(execution_id.to_string()),
                    run_id: None,
                    conversation_id: Some("conversation-1".to_string()),
                    message_id: Some("message-1".to_string()),
                    background: true,
                })
                .map_err(|error| error.to_string())?;
            publisher
                .emit(SubagentEvent::DispatchCompleted {
                    parent: "primary".to_string(),
                    agent: "explorer".to_string(),
                    duration_ms: 1,
                    tokens_used: None,
                    iterations: Some(1),
                    output: "done".to_string(),
                    outcome: SubagentOutcome::terminal(
                        SubagentStatus::Completed,
                        "done",
                        Vec::new(),
                    ),
                    execution_id: Some(execution_id.to_string()),
                    run_id: None,
                })
                .map_err(|error| error.to_string())?;
        }

        let recovered = projector
            .recover_known()
            .await
            .map_err(|error| error.to_string())?;
        let executions = recovered
            .iter()
            .filter_map(|projected| match &projected.envelope.payload {
                ChatDriverEvent::Execution(event) => event.execution_id.clone(),
                _ => None,
            })
            .collect::<HashSet<_>>();
        assert_eq!(recovered.len(), 4);
        assert_eq!(
            executions,
            HashSet::from([
                "unseen-execution-a".to_string(),
                "unseen-execution-b".to_string(),
            ])
        );
        projector.finish_fixture_sources().await?;
        Ok(())
    }

    #[tokio::test]
    async fn lag_recovery_addresses_a_fully_evicted_active_stream_from_its_anchor()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let foreground_turns = ForegroundTurnControl::default();
        let _turn = foreground_turns
            .begin_scoped(
                "workspace-1",
                ForegroundTurnSurface::Gui,
                "conversation-1",
                "message-1",
            )
            .map_err(|error| error.to_string())?;
        let bus = SubagentEventBus::with_capacity(1);
        let (projector, _) = test_projector(bus.clone(), foreground_turns, &temp).await?;
        let active = bus
            .publisher(
                EventIdentity::new("active-stream", "message-1")
                    .map_err(|error| error.to_string())?
                    .with_conversation_id("conversation-1")
                    .map_err(|error| error.to_string())?
                    .with_message_id("message-1")
                    .map_err(|error| error.to_string())?
                    .with_execution_id("active-execution")
                    .map_err(|error| error.to_string())?,
                fixture_invocation_identity("active-execution", "explorer"),
            )
            .map_err(|error| error.to_string())?;
        active
            .emit(SubagentEvent::DispatchStarted {
                parent: "primary".to_string(),
                agent: "explorer".to_string(),
                mode: ExecutionMode::Fork,
                task: "long task".to_string(),
                execution_id: Some("active-execution".to_string()),
                run_id: None,
                conversation_id: Some("conversation-1".to_string()),
                message_id: Some("message-1".to_string()),
                background: true,
            })
            .map_err(|error| error.to_string())?;
        let noisy = bus
            .publisher(
                EventIdentity::new("noisy-stream", "message-1")
                    .map_err(|error| error.to_string())?
                    .with_conversation_id("conversation-1")
                    .map_err(|error| error.to_string())?
                    .with_message_id("message-1")
                    .map_err(|error| error.to_string())?
                    .with_execution_id("noisy-execution")
                    .map_err(|error| error.to_string())?,
                fixture_invocation_identity("noisy-execution", "reviewer"),
            )
            .map_err(|error| error.to_string())?;
        noisy
            .emit(SubagentEvent::DispatchStarted {
                parent: "primary".to_string(),
                agent: "reviewer".to_string(),
                mode: ExecutionMode::Fork,
                task: "noisy task".to_string(),
                execution_id: Some("noisy-execution".to_string()),
                run_id: None,
                conversation_id: Some("conversation-1".to_string()),
                message_id: Some("message-1".to_string()),
                background: true,
            })
            .map_err(|error| error.to_string())?;

        let recovered = projector
            .recover_known()
            .await
            .map_err(|error| error.to_string())?;
        assert!(recovered.iter().any(|projected| {
            matches!(
                &projected.envelope.payload,
                ChatDriverEvent::Execution(event)
                    if event.execution_id.as_deref() == Some("active-execution")
                        && event.event == RuntimeEventKind::SubagentStreamGap
            )
        }));
        projector.finish_fixture_sources().await?;
        Ok(())
    }

    fn projection_writer_counts(
        database: &echo_agent::sqlite::SqliteDatabase,
    ) -> anyhow::Result<(i64, i64, i64)> {
        Ok(database.read_blocking(None,|connection|connection.query_row(
            "SELECT (SELECT count(*) FROM echo_product_chat_change),(SELECT count(*) FROM echo_product_tool_execution),(SELECT count(*) FROM echo_product_task_record)",
            [],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))
        ).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?)
    }

    #[tokio::test]
    async fn cached_stream_revalidates_original_current_call_before_every_fresh_side_effect()
    -> anyhow::Result<()> {
        use echo_agent::sqlite::rusqlite::params;
        use echo_agent::sqlite::{CODEC_JSON, get_content, put_json};
        for mode in [
            "missing-call",
            "missing-session",
            "missing-link",
            "scope-generation",
            "producer-epoch",
            "parent-execution",
            "child-coordinate",
        ] {
            let temp = TempDir::new()?;
            let foreground = ForegroundTurnControl::default();
            let _turn = foreground.begin_scoped(
                "workspace-1",
                ForegroundTurnSurface::Gui,
                "conversation-1",
                "message-1",
            )?;
            let (projector, log) = test_projector(SubagentEventBus::new(), foreground, &temp)
                .await
                .map_err(anyhow::Error::msg)?;
            let host = projector
                .workspace_runtimes
                .loaded_host(&crate::workspace::WorkspaceId::from_raw(
                    "workspace-1".into(),
                ))
                .await
                .ok_or_else(|| anyhow::anyhow!("original host missing"))?;
            let database = host.resources().business_database();
            let started = Arc::new(
                ordinary_envelope(
                    1,
                    SubagentEvent::DispatchStarted {
                        parent: "primary".into(),
                        agent: "explorer".into(),
                        mode: ExecutionMode::Sync,
                        task: "original source".into(),
                        execution_id: Some("execution-1".into()),
                        run_id: None,
                        conversation_id: Some("conversation-1".into()),
                        message_id: Some("message-1".into()),
                        background: true,
                    },
                )
                .map_err(anyhow::Error::msg)?,
            );
            assert_eq!(projector.ingest(started.clone()).await?.len(), 1);
            database.transaction_blocking(None,|connection|{
                match mode {
                    "missing-call"=>{connection.execute("DELETE FROM echo_product_task_record WHERE record_kind='agent_invocation' AND record_id='execution-1'",[]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;},
                    "missing-session"=>{connection.execute("DELETE FROM echo_product_task_record WHERE record_kind='agent_session' AND record_id='child-session'",[]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;},
                    "missing-link"=>{connection.execute("DELETE FROM echo_product_task_record WHERE record_kind='agent_invocation_link' AND record_id='execution-1'",[]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;},
                    "scope-generation"|"producer-epoch"|"parent-execution"=>{
                        let content:String=connection.query_row("SELECT payload_content_id FROM echo_product_task_record WHERE record_kind='agent_invocation' AND record_id='execution-1'",[],|row|row.get(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                        let (_,bytes)=get_content(connection,&content)?.ok_or_else(||echo_agent::error::ReactError::Other("original source content missing".into()))?;
                        let mut record:serde_json::Value=serde_json::from_slice(&bytes)?;
                        let (part,field)=match mode {"scope-generation"=>("owner","scope_generation"),"producer-epoch"=>("value","producer_epoch"),_=>("value","parent_execution_id")};
                        record.get_mut(part).and_then(serde_json::Value::as_object_mut).ok_or_else(||echo_agent::error::ReactError::Other("original typed source unavailable".into()))?
                            .insert(field.into(),serde_json::json!("foreign-original-owner"));
                        // A deliberate corrupt-source fixture, with a valid
                        // immutable content hash. Never a replacement good row.
                        let changed=put_json(connection,CODEC_JSON,&record)?;
                        connection.execute("UPDATE echo_product_task_record SET payload_content_id=?1 WHERE record_kind='agent_invocation' AND record_id='execution-1'",params![changed]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                    },
                    _=>{},
                }
                Ok(())
            })?;
            let before = projection_writer_counts(&database)?;
            assert!(
                projector.ingest(started).await?.is_empty(),
                "{mode}: the exact already-committed duplicate remains an ACK"
            );
            let mut next = ordinary_envelope(
                2,
                SubagentEvent::DispatchToolStarted {
                    parent: "primary".into(),
                    agent: "explorer".into(),
                    call_id: "must-not-start".into(),
                    invocation: owner_race_invocation(),
                    execution_id: Some("execution-1".into()),
                    run_id: None,
                },
            )
            .map_err(anyhow::Error::msg)?;
            if mode == "child-coordinate" {
                next.payload.invocation.child_message_id = Some("foreign-child-message".into());
                let identity = EventIdentity {
                    stream_id: next.stream_id.clone(),
                    conversation_id: next.conversation_id.clone(),
                    run_id: next.run_id.clone(),
                    turn_id: next.turn_id.clone(),
                    message_id: next.message_id.clone(),
                    execution_id: next.execution_id.clone(),
                    parent_event_id: next.parent_event_id.clone(),
                };
                next = EventEnvelope::new(
                    &identity,
                    2,
                    identity.parent_event_id.clone(),
                    next.payload,
                )?;
            }
            assert!(
                projector.ingest(Arc::new(next.clone())).await.is_err(),
                "{mode}: a cached address admitted a fresh event without its original current owner"
            );
            assert_eq!(
                projection_writer_counts(&database)?,
                before,
                "{mode}: source rejection wrote a new chat/tool/task fact"
            );
            assert!(
                host.resources()
                    .tool_executions()
                    .checked_summaries_for_conversation("workspace-1", "conversation-1")?
                    .is_empty()
            );
            assert_eq!(
                log.replay("workspace-1", Some("conversation-1"), "message-1", 0)?
                    .events
                    .len(),
                1
            );
            // A cold projector has no cache that could mask the same invalid
            // source. Resolve through the original foreground/store snapshot.
            // Current-row corruptions also reject without an address cache.
            // Rebuild sequence 1 so a gap error cannot masquerade as source
            // validation. A stream-coordinate change is tested above against
            // its actual frozen first envelope, not invented cold authority.
            if mode != "child-coordinate" {
                let cold = SubagentEnvelopeProjector::new(
                    SubagentEventBus::new(),
                    None,
                    projector.workspace_runtimes.clone(),
                    projector.foreground_turns.clone(),
                    projector.chat_events.clone(),
                    projector.tool_projector.repository.clone(),
                );
                let identity = EventIdentity {
                    stream_id: next.stream_id.clone(),
                    conversation_id: next.conversation_id.clone(),
                    run_id: next.run_id.clone(),
                    turn_id: next.turn_id.clone(),
                    message_id: next.message_id.clone(),
                    execution_id: next.execution_id.clone(),
                    parent_event_id: next.parent_event_id.clone(),
                };
                let cold_event = EventEnvelope::new(
                    &identity,
                    1,
                    identity.parent_event_id.clone(),
                    next.payload,
                )?;
                assert!(
                    cold.ingest(Arc::new(cold_event)).await.is_err(),
                    "{mode}: a cold resolver accepted an invalid original current owner"
                );
                assert_eq!(projection_writer_counts(&database)?, before);
            }
            projector
                .finish_fixture_sources()
                .await
                .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn fresh_terminal_can_publish_after_its_original_invocation_has_settled()
    -> anyhow::Result<()> {
        let temp = TempDir::new()?;
        let foreground = ForegroundTurnControl::default();
        let _turn = foreground.begin_scoped(
            "workspace-1",
            ForegroundTurnSurface::Gui,
            "conversation-1",
            "message-1",
        )?;
        let (projector, log) = test_projector(SubagentEventBus::new(), foreground, &temp)
            .await
            .map_err(anyhow::Error::msg)?;
        projector
            .ingest(Arc::new(
                ordinary_envelope(
                    1,
                    SubagentEvent::DispatchStarted {
                        parent: "primary".into(),
                        agent: "explorer".into(),
                        mode: ExecutionMode::Sync,
                        task: "original source".into(),
                        execution_id: Some("execution-1".into()),
                        run_id: None,
                        conversation_id: Some("conversation-1".into()),
                        message_id: Some("message-1".into()),
                        background: true,
                    },
                )
                .map_err(anyhow::Error::msg)?,
            ))
            .await?;
        projector.complete_fixture_source("execution-1").await?;
        let terminal = ordinary_envelope(
            2,
            SubagentEvent::DispatchCompleted {
                parent: "primary".into(),
                agent: "explorer".into(),
                duration_ms: 1,
                tokens_used: None,
                iterations: Some(1),
                output: "done".into(),
                outcome: SubagentOutcome::terminal(SubagentStatus::Completed, "done", Vec::new()),
                execution_id: Some("execution-1".into()),
                run_id: None,
            },
        )
        .map_err(anyhow::Error::msg)?;
        assert_eq!(projector.ingest(Arc::new(terminal)).await?.len(), 1);
        assert_eq!(
            log.replay("workspace-1", Some("conversation-1"), "message-1", 0)?
                .events
                .len(),
            2
        );
        projector
            .finish_fixture_sources()
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    #[tokio::test]
    async fn stopping_optional_observer_releases_its_single_bus_subscription() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let bus = SubagentEventBus::new();
        let (projector, _) =
            test_projector(bus.clone(), ForegroundTurnControl::default(), &temp).await?;
        let service = SubagentEnvelopeProjectionService::start(projector.clone());
        assert_eq!(bus.envelope_subscriber_count(), 1);
        service.shutdown_and_join().await?;
        assert_eq!(bus.envelope_subscriber_count(), 0);
        service.shutdown_and_join().await?;
        projector.finish_fixture_sources().await?;
        Ok(())
    }

    #[tokio::test]
    async fn aborting_optional_observer_releases_its_subscription_without_business_writes()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let bus = SubagentEventBus::new();
        let (projector, _) =
            test_projector(bus.clone(), ForegroundTurnControl::default(), &temp).await?;
        let host = projector
            .workspace_runtimes
            .loaded_host(&crate::workspace::WorkspaceId::from_raw(
                "workspace-1".into(),
            ))
            .await
            .ok_or("original fixture host is absent")?;
        let repository = host.resources().tool_executions();
        let before = repository
            .checked_summaries_for_conversation("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        let service = SubagentEnvelopeProjectionService::start(projector.clone());
        let task = service
            .handle
            .lock()
            .await
            .take()
            .ok_or("observer task is absent")?;
        task.abort();
        assert!(task.await.is_err());
        assert_eq!(bus.envelope_subscriber_count(), 0);
        assert_eq!(
            repository
                .checked_summaries_for_conversation("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?,
            before
        );
        service.shutdown_and_join().await?;
        projector.finish_fixture_sources().await?;
        Ok(())
    }
}
