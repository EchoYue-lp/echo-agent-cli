//! Bounded, nonpersisted GUI observations of invocation-local plaintext.
//! No preview value grants publication, recovery, or execution settlement.

use crate::chat_driver::ChatDriverEvent;
use crate::chat_event_log::ChatEventEnvelope;
use crate::state::ScopedChatRuntime;
use echo_agent::agent::{
    AgentEvent, AssistantPreviewEvent, AssistantPreviewRequest, AssistantPreviewResetReason,
    AssistantPreviewSink, EventIdentity, ExecutionStatusKind,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MAX_BLOCKS: usize = 8;
const MAX_PACKET_BYTES: usize = 8 * 1024;
const MAX_REQUEST_BYTES: usize = 256 * 1024;
const MAX_ID_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatPreviewScope {
    pub workspace_id: String,
    pub workspace_generation: String,
    pub database_id: String,
    pub conversation_id: String,
}

impl ChatPreviewScope {
    pub fn capture(runtime: &ScopedChatRuntime, conversation_id: String) -> Result<Self, String> {
        let database = runtime.sqlite_database()?;
        let scope = Self {
            workspace_id: runtime.execution_scope().workspace_id().to_owned(),
            workspace_generation: runtime.workspace_generation().to_owned(),
            database_id: database.database_id().to_owned(),
            conversation_id,
        };
        if !scope.valid() {
            return Err("preview scope identity is invalid".into());
        }
        Ok(scope)
    }

    fn valid(&self) -> bool {
        [
            &self.workspace_id,
            &self.workspace_generation,
            &self.database_id,
            &self.conversation_id,
        ]
        .into_iter()
        .all(|value| valid_id(value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatPreviewEnvelope {
    pub schema_version: u16,
    pub observation_id: String,
    pub workspace_id: String,
    pub workspace_generation: String,
    pub database_id: String,
    pub conversation_id: String,
    pub identity: EventIdentity,
    pub preview: AssistantPreviewEvent,
}

#[derive(Debug, Serialize)]
pub struct ChatPreviewSnapshot {
    pub begin: ChatPreviewEnvelope,
    pub blocks: Vec<ChatPreviewBlockSnapshot>,
}

#[derive(Debug, Serialize)]
pub struct ChatPreviewBlockSnapshot {
    pub source_request_id: String,
    pub block_id: String,
    pub last_piece: String,
    pub text: String,
}

/// A bounded, nonblocking surface send. `false` retires only this preview;
/// adapters must not wait for a renderer or perform persistence in this call.
pub type ChatPreviewEmitter = Arc<dyn Fn(&ChatPreviewEnvelope) -> bool + Send + Sync + 'static>;

/// One surface observer. Its callback owns only immutable values and local
/// preview bounds, never this hub, an AppState, or a database/lease owner.
pub struct ChatPreviewHub {
    scope: ChatPreviewScope,
    emitter: ChatPreviewEmitter,
    state: Mutex<HubState>,
}

#[derive(Default)]
struct HubState {
    closed: bool,
    active: Option<Arc<Observation>>,
}

struct Observation {
    scope: ChatPreviewScope,
    observation_id: String,
    identity: EventIdentity,
    emitter: ChatPreviewEmitter,
    closed: AtomicBool,
    state: Mutex<ObservationState>,
}

#[derive(Default)]
struct ObservationState {
    highwater: Option<AssistantPreviewRequest>,
    current: Option<AssistantPreviewRequest>,
    request_bytes: usize,
    // Tombstones share the same eight-slot bound as active blocks. Keeping a
    // canonical replacement cannot grow an unbounded retirement inventory.
    blocks: HashMap<(String, String), BlockState>,
}

#[derive(Default)]
struct BlockState {
    last_piece: Option<u64>,
    retired: bool,
    text: String,
    order: usize,
}

impl ChatPreviewHub {
    pub fn new(scope: ChatPreviewScope, emitter: ChatPreviewEmitter) -> Self {
        Self {
            scope,
            emitter,
            state: Mutex::new(HubState::default()),
        }
    }

    pub fn preview_sink(&self, identity: &EventIdentity) -> Option<AssistantPreviewSink> {
        if !self.scope.valid() || !valid_identity(identity, &self.scope.conversation_id) {
            return None;
        }
        let observation = Arc::new(Observation {
            scope: self.scope.clone(),
            observation_id: uuid::Uuid::new_v4().to_string(),
            identity: identity.clone(),
            emitter: self.emitter.clone(),
            closed: AtomicBool::new(false),
            state: Mutex::new(ObservationState::default()),
        });
        let previous = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.closed {
                return None;
            }
            state.active.replace(observation.clone())
        };
        if let Some(previous) = previous {
            previous.close(AssistantPreviewResetReason::ConsumerClosed);
        }
        Some(Arc::new(move |event| observation.accept(event)))
    }

    pub fn observe_canonical(&self, envelope: &ChatEventEnvelope) {
        let active = self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .clone();
        if let Some(active) = active {
            active.observe_canonical(envelope);
        }
    }

    pub(crate) fn snapshot(
        &self,
        workspace_generation: &str,
        root_turn_id: &str,
        active_turn_id: &str,
    ) -> Option<ChatPreviewSnapshot> {
        if self.scope.workspace_generation != workspace_generation {
            return None;
        }
        let hub = self.state.lock().ok()?;
        let observation = hub.active.as_ref()?;
        if observation.closed.load(Ordering::Acquire)
            || observation.identity.turn_id.as_str() != active_turn_id
            || observation
                .identity
                .message_id
                .as_ref()
                .map(|id| id.as_str())
                != Some(root_turn_id)
        {
            return None;
        }
        let state = observation.state.lock().ok()?;
        let request = state.current.clone()?;
        let mut blocks: Vec<_> = state
            .blocks
            .iter()
            .filter_map(|((source_request_id, block_id), block)| {
                if block.retired {
                    return None;
                }
                Some((
                    block.order,
                    ChatPreviewBlockSnapshot {
                        source_request_id: source_request_id.clone(),
                        block_id: block_id.clone(),
                        last_piece: block.last_piece?.to_string(),
                        text: block.text.clone(),
                    },
                ))
            })
            .collect();
        if observation.closed.load(Ordering::Acquire) {
            return None;
        }
        blocks.sort_unstable_by_key(|(order, _)| *order);
        Some(ChatPreviewSnapshot {
            begin: observation.envelope(AssistantPreviewEvent::Begin { request }),
            blocks: blocks.into_iter().map(|(_, block)| block).collect(),
        })
    }

    pub fn close(&self, reason: AssistantPreviewResetReason) {
        let active = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.closed = true;
            state.active.take()
        };
        if let Some(active) = active {
            active.close(reason);
        }
    }
}

impl Drop for ChatPreviewHub {
    fn drop(&mut self) {
        self.close(AssistantPreviewResetReason::ConsumerClosed);
    }
}

impl Observation {
    fn envelope(&self, preview: AssistantPreviewEvent) -> ChatPreviewEnvelope {
        ChatPreviewEnvelope {
            schema_version: 1,
            observation_id: self.observation_id.clone(),
            workspace_id: self.scope.workspace_id.clone(),
            workspace_generation: self.scope.workspace_generation.clone(),
            database_id: self.scope.database_id.clone(),
            conversation_id: self.scope.conversation_id.clone(),
            identity: self.identity.clone(),
            preview,
        }
    }

    fn emit(&self, preview: AssistantPreviewEvent) -> bool {
        let envelope = self.envelope(preview);
        // A rendering adapter must not unwind the original execution owner.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.emitter)(&envelope)))
            .unwrap_or(false)
    }

    fn close(&self, reason: AssistantPreviewResetReason) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.emit(AssistantPreviewEvent::Reset {
                request: None,
                reason,
            });
        }
    }

    fn accept(&self, event: AssistantPreviewEvent) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        // The snapshot reader holds this lock only to copy bounded memory.
        // No rendering callback or I/O runs with the lock held.
        let Ok(mut state) = self.state.lock() else {
            self.close(AssistantPreviewResetReason::ConsumerClosed);
            return;
        };
        let outgoing = state.accept(event);
        drop(state);
        match outgoing {
            Ok(events) => {
                for event in events {
                    if self.closed.load(Ordering::Acquire) {
                        break;
                    }
                    if matches!(event, AssistantPreviewEvent::Reset { request: None, .. }) {
                        if let AssistantPreviewEvent::Reset { reason, .. } = event {
                            self.close(reason);
                        }
                        break;
                    }
                    if !self.emit(event) {
                        self.close(AssistantPreviewResetReason::ConsumerClosed);
                        break;
                    }
                }
            }
            Err(reason) => self.close(reason),
        }
    }

    fn observe_canonical(&self, envelope: &ChatEventEnvelope) {
        if self.closed.load(Ordering::Acquire)
            || envelope.workspace_id != self.scope.workspace_id
            || envelope.conversation_id.as_deref() != Some(self.scope.conversation_id.as_str())
        {
            return;
        }
        match &envelope.payload {
            ChatDriverEvent::Agent(agent)
                if agent.stream_id == self.identity.stream_id
                    && agent.conversation_id == self.identity.conversation_id
                    && agent.run_id == self.identity.run_id
                    && agent.turn_id == self.identity.turn_id
                    && agent.message_id == self.identity.message_id
                    && agent.execution_id == self.identity.execution_id
                    && agent.parent_event_id == self.identity.parent_event_id =>
            {
                match &agent.payload {
                    AgentEvent::AssistantMessage { block } => {
                        if !valid_id(&block.request_id) || !valid_id(&block.block_id) {
                            self.close(AssistantPreviewResetReason::Failed);
                            return;
                        }
                        let Ok(mut state) = self.state.lock() else {
                            self.close(AssistantPreviewResetReason::ConsumerClosed);
                            return;
                        };
                        let key = (block.request_id.clone(), block.block_id.clone());
                        let result = state.retire_block(key);
                        drop(state);
                        if let Err(reason) = result {
                            self.close(reason);
                        }
                    }
                    AgentEvent::FinalAnswer(_) => self.close(AssistantPreviewResetReason::Finished),
                    AgentEvent::ExecutionStatus(status) => match status.status {
                        ExecutionStatusKind::Settled => {
                            self.close(AssistantPreviewResetReason::Finished)
                        }
                        ExecutionStatusKind::Cancelled => {
                            self.close(AssistantPreviewResetReason::Cancelled)
                        }
                        ExecutionStatusKind::Failed => {
                            self.close(AssistantPreviewResetReason::Failed)
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            // Product-only statuses lack the original stream/execution tuple.
            // Their admitted surface owner uses close(); a same-turn late
            // status cannot retire a different observation/attempt here.
            _ => {}
        }
    }
}

impl ObservationState {
    fn accept(
        &mut self,
        event: AssistantPreviewEvent,
    ) -> Result<Vec<AssistantPreviewEvent>, AssistantPreviewResetReason> {
        match &event {
            AssistantPreviewEvent::Begin { request } => {
                validate_request(request)?;
                if self
                    .highwater
                    .as_ref()
                    .is_some_and(|previous| request.request_index <= previous.request_index)
                {
                    return Ok(Vec::new());
                }
                let mut events = Vec::with_capacity(2);
                if let Some(previous) = self.current.replace(request.clone()) {
                    events.push(AssistantPreviewEvent::Reset {
                        request: Some(previous),
                        reason: AssistantPreviewResetReason::RequestReplaced,
                    });
                }
                for block in self.blocks.values_mut() {
                    block.retire();
                }
                self.highwater = Some(request.clone());
                self.request_bytes = 0;
                events.push(event);
                Ok(events)
            }
            AssistantPreviewEvent::Text {
                request,
                source_request_id,
                block_id,
                piece_index,
                delta,
            } => {
                validate_request(request)?;
                if self.current.as_ref() != Some(request) {
                    return Ok(Vec::new());
                }
                if !valid_id(source_request_id) || !valid_id(block_id) {
                    return Err(AssistantPreviewResetReason::Failed);
                }
                let key = (source_request_id.clone(), block_id.clone());
                if self.blocks.get(&key).is_some_and(|block| {
                    block.retired || block.last_piece.is_some_and(|last| *piece_index <= last)
                }) {
                    return Ok(Vec::new());
                }
                if !self.blocks.contains_key(&key) && self.blocks.len() >= MAX_BLOCKS {
                    return Err(AssistantPreviewResetReason::OverBudget);
                }
                let bytes = self
                    .request_bytes
                    .checked_add(delta.len())
                    .filter(|bytes| *bytes <= MAX_REQUEST_BYTES)
                    .ok_or(AssistantPreviewResetReason::OverBudget)?;
                if delta.len() > MAX_PACKET_BYTES {
                    return Err(AssistantPreviewResetReason::OverBudget);
                }
                let order = self.blocks.len();
                let block = self.blocks.entry(key).or_insert_with(|| BlockState {
                    order,
                    ..Default::default()
                });
                block.last_piece = Some(*piece_index);
                block.text.push_str(delta);
                self.request_bytes = bytes;
                Ok(vec![event])
            }
            AssistantPreviewEvent::Reset { request, .. } => {
                if let Some(request) = request {
                    validate_request(request)?;
                    if self
                        .highwater
                        .as_ref()
                        .is_some_and(|previous| request.request_index < previous.request_index)
                    {
                        return Ok(Vec::new());
                    }
                    if self.highwater.as_ref().is_some_and(|previous| {
                        request.request_index == previous.request_index && request != previous
                    }) {
                        return Err(AssistantPreviewResetReason::Failed);
                    }
                    self.highwater = Some(request.clone());
                    self.current = None;
                    for block in self.blocks.values_mut() {
                        block.retire();
                    }
                }
                Ok(vec![event])
            }
        }
    }

    fn retire_block(&mut self, key: (String, String)) -> Result<(), AssistantPreviewResetReason> {
        if !valid_id(&key.0) || !valid_id(&key.1) {
            return Err(AssistantPreviewResetReason::Failed);
        }
        if !self.blocks.contains_key(&key) && self.blocks.len() >= MAX_BLOCKS {
            return Err(AssistantPreviewResetReason::OverBudget);
        }
        self.blocks.entry(key).or_default().retire();
        Ok(())
    }
}

impl BlockState {
    fn retire(&mut self) {
        self.retired = true;
        self.text = String::new();
    }
}

fn valid_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_ID_BYTES
}

fn validate_request(request: &AssistantPreviewRequest) -> Result<(), AssistantPreviewResetReason> {
    if !valid_id(&request.request_id) || request.request_index == 0 {
        Err(AssistantPreviewResetReason::Failed)
    } else {
        Ok(())
    }
}

fn valid_identity(identity: &EventIdentity, conversation_id: &str) -> bool {
    identity.validate().is_ok()
        && identity.conversation_id.as_ref().map(|id| id.as_str()) == Some(conversation_id)
        && [
            Some(identity.stream_id.as_str()),
            Some(identity.turn_id.as_str()),
            identity.run_id.as_ref().map(|id| id.as_str()),
            identity.message_id.as_ref().map(|id| id.as_str()),
            identity.execution_id.as_ref().map(|id| id.as_str()),
            identity.parent_event_id.as_ref().map(|id| id.as_str()),
        ]
        .into_iter()
        .flatten()
        .all(valid_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::agent::{AssistantMessageBlock, AssistantPhase, EventEnvelope};

    type Captured = Arc<Mutex<Vec<ChatPreviewEnvelope>>>;

    fn scope() -> ChatPreviewScope {
        ChatPreviewScope {
            workspace_id: "original-workspace".into(),
            workspace_generation: "original-product-generation".into(),
            database_id: "original-database".into(),
            conversation_id: "original-conversation".into(),
        }
    }

    fn identity() -> anyhow::Result<EventIdentity> {
        Ok(EventIdentity::for_chat(
            Some(scope().conversation_id),
            "original-turn",
            "original-message",
            Some("original-run".into()),
        )?
        .with_execution_id("original-execution")?)
    }

    fn fixture() -> (ChatPreviewHub, Captured) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let output = captured.clone();
        let hub = ChatPreviewHub::new(
            scope(),
            Arc::new(move |envelope| {
                output.lock().unwrap().push(envelope.clone());
                true
            }),
        );
        (hub, captured)
    }

    fn request(index: u64) -> AssistantPreviewRequest {
        AssistantPreviewRequest {
            request_id: format!("framework-request-{index}"),
            request_index: index,
        }
    }

    fn text(index: u64, block: &str, piece: u64, delta: &str) -> AssistantPreviewEvent {
        AssistantPreviewEvent::Text {
            request: request(index),
            source_request_id: "native-request".into(),
            block_id: block.into(),
            piece_index: piece,
            delta: delta.into(),
        }
    }

    fn canonical(
        identity: &EventIdentity,
        source_request_id: &str,
        block_id: &str,
    ) -> anyhow::Result<ChatEventEnvelope> {
        let native = EventEnvelope::new(
            identity,
            1,
            None,
            AgentEvent::AssistantMessage {
                block: AssistantMessageBlock {
                    provider_source: Some(echo_agent::llm::types::ProviderOutputSource {
                        protocol: echo_agent::llm::LlmApiProtocol::Responses,
                        request_id: "distinct-provider-response-coordinate".into(),
                        item_id: block_id.into(),
                        output_index: 0,
                        content_index: None,
                        content_kind: Some("output_text".into()),
                        phase: None,
                    }),
                    request_id: source_request_id.into(),
                    block_id: block_id.into(),
                    sequence: 1,
                    phase: AssistantPhase::FinalAnswer,
                    delta: "approved canonical text".into(),
                    complete: true,
                    provider: None,
                    reasoning: None,
                },
            },
        )?;
        Ok(ChatEventEnvelope {
            journal_generation: None,
            schema_version: crate::chat_event_log::CHAT_EVENT_SCHEMA_VERSION,
            event_id: native.event_id.as_str().into(),
            content_hash: native.content_hash.clone(),
            sequence: 1,
            stream_id: "canonical-chat-stream".into(),
            workspace_id: scope().workspace_id,
            conversation_id: Some(scope().conversation_id),
            root_turn_id: identity.turn_id.as_str().into(),
            turn_id: identity.turn_id.as_str().into(),
            message_id: "original-message".into(),
            timestamp: native.timestamp,
            payload: ChatDriverEvent::Agent(Box::new(native)),
        })
    }

    fn texts(captured: &Captured) -> Vec<String> {
        captured
            .lock()
            .unwrap()
            .iter()
            .filter_map(|envelope| match &envelope.preview {
                AssistantPreviewEvent::Text { delta, .. } => Some(delta.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn fresh_observation_retires_same_identity_and_callback_does_not_own_hub() -> anyhow::Result<()>
    {
        let (hub, captured) = fixture();
        let hub = Arc::new(hub);
        let weak = Arc::downgrade(&hub);
        let identity = identity()?;
        let first = hub.preview_sink(&identity).unwrap();
        first(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        first(text(1, "block", 0, "first"));
        let second = hub.preview_sink(&identity).unwrap();
        first(AssistantPreviewEvent::Begin {
            request: request(2),
        });
        first(text(2, "late", 0, "must not reopen"));
        second(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        second(text(1, "block", 0, "second"));
        let events = captured.lock().unwrap();
        let first_id = events.first().unwrap().observation_id.clone();
        let second_id = events.last().unwrap().observation_id.clone();
        assert_ne!(first_id, second_id);
        assert!(events.iter().any(|event| event.observation_id == first_id
            && matches!(
                event.preview,
                AssistantPreviewEvent::Reset { request: None, .. }
            )));
        drop(events);
        assert_eq!(texts(&captured), vec!["first", "second"]);
        drop(hub);
        assert!(weak.upgrade().is_none());
        let count = captured.lock().unwrap().len();
        second(text(1, "block", 1, "late after owner drop"));
        assert_eq!(captured.lock().unwrap().len(), count);
        Ok(())
    }

    #[test]
    fn request_highwater_reset_and_piece_highwater_reject_late_reopening() -> anyhow::Result<()> {
        let (hub, captured) = fixture();
        let sink = hub.preview_sink(&identity()?).unwrap();
        sink(text(1, "before-begin", 0, "not started"));
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        sink(text(1, "first", 0, "old"));
        sink(AssistantPreviewEvent::Reset {
            request: Some(request(1)),
            reason: AssistantPreviewResetReason::CriticRejected,
        });
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        sink(text(1, "first", 1, "late old request"));
        sink(AssistantPreviewEvent::Begin {
            request: request(2),
        });
        sink(AssistantPreviewEvent::Reset {
            request: Some(request(1)),
            reason: AssistantPreviewResetReason::Cancelled,
        });
        sink(text(2, "second", 7, "new"));
        sink(text(2, "second", 7, "duplicate"));
        sink(text(2, "second", 6, "out of order"));
        sink(text(2, "second", 8, "🙂"));
        assert_eq!(texts(&captured), vec!["old", "new", "🙂"]);
        sink(AssistantPreviewEvent::Reset {
            request: None,
            reason: AssistantPreviewResetReason::Finished,
        });
        let count = captured.lock().unwrap().len();
        sink(AssistantPreviewEvent::Begin {
            request: request(3),
        });
        sink(text(3, "third", 0, "after observation reset"));
        assert_eq!(captured.lock().unwrap().len(), count);
        Ok(())
    }

    #[test]
    fn active_foreground_owner_recovers_only_unreplaced_preview() -> anyhow::Result<()> {
        use crate::foreground_turn::{ForegroundTurnControl, ForegroundTurnSurface};

        let (hub, _) = fixture();
        let hub = Arc::new(hub);
        let identity =
            EventIdentity::for_chat(Some(scope().conversation_id), "root", "root", None)?;
        let control = ForegroundTurnControl::default();
        let lease = control.begin_scoped(
            scope().workspace_id,
            ForegroundTurnSurface::Gui,
            scope().conversation_id,
            "root",
        )?;
        lease.bind_preview(hub.clone());
        let sink = hub
            .preview_sink(&identity)
            .ok_or_else(|| anyhow::anyhow!("missing preview"))?;
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        sink(text(1, "body", 0, "前缀"));
        sink(text(1, "body", 1, "🙂"));
        sink(text(1, "retired", 0, "已替换"));
        hub.observe_canonical(&canonical(&identity, "native-request", "retired")?);
        let read = |generation: &str, root: &str| {
            control.preview_snapshot(
                &scope().workspace_id,
                generation,
                &scope().conversation_id,
                root,
                "root",
            )
        };
        assert!(read("other-generation", "root").is_none());
        assert!(read(&scope().workspace_generation, "other-root").is_none());
        let snapshot = read(&scope().workspace_generation, "root")
            .ok_or_else(|| anyhow::anyhow!("missing snapshot"))?;
        assert_eq!(snapshot.blocks.len(), 1);
        let block = snapshot
            .blocks
            .first()
            .ok_or_else(|| anyhow::anyhow!("missing block"))?;
        assert_eq!(block.text, "前缀🙂");
        assert_eq!(block.last_piece, "1");
        lease.cancellation_token().cancel();
        assert!(read(&scope().workspace_generation, "root").is_none());
        Ok(())
    }

    #[test]
    fn canonical_retires_exact_native_key_and_full_original_identity() -> anyhow::Result<()> {
        let (hub, captured) = fixture();
        let identity = identity()?;
        let sink = hub.preview_sink(&identity).unwrap();
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        sink(text(1, "block", 0, "draft"));
        let mut foreign = canonical(&identity, "native-request", "block")?;
        foreign.workspace_id = "another-workspace".into();
        hub.observe_canonical(&foreign);
        let mut other_identity = identity.clone();
        other_identity = other_identity.with_execution_id("another-execution")?;
        hub.observe_canonical(&canonical(&other_identity, "native-request", "block")?);
        let mut other_identity = identity.clone();
        other_identity.stream_id = echo_agent::agent::StreamId::new("another-stream")?;
        hub.observe_canonical(&canonical(&other_identity, "native-request", "block")?);
        let mut other_identity = identity.clone();
        other_identity.turn_id =
            EventIdentity::new(identity.stream_id.as_str(), "another-turn")?.turn_id;
        hub.observe_canonical(&canonical(&other_identity, "native-request", "block")?);
        let mut other_identity = identity.clone();
        other_identity = other_identity.with_run_id("another-run")?;
        hub.observe_canonical(&canonical(&other_identity, "native-request", "block")?);
        let mut other_identity = identity.clone();
        other_identity = other_identity.with_message_id("another-message")?;
        hub.observe_canonical(&canonical(&other_identity, "native-request", "block")?);
        let mut other_identity = identity.clone();
        other_identity = other_identity.with_conversation_id("another-conversation")?;
        hub.observe_canonical(&canonical(&other_identity, "native-request", "block")?);
        hub.observe_canonical(&canonical(&identity, "other-native-request", "block")?);
        sink(text(1, "block", 1, "still original"));
        hub.observe_canonical(&canonical(&identity, "native-request", "block")?);
        sink(text(1, "block", 2, "late canonical replacement"));
        // A canonical block can arrive before its first preview piece too.
        hub.observe_canonical(&canonical(&identity, "native-request", "early-canonical")?);
        sink(text(1, "early-canonical", 0, "must not resurrect"));
        assert_eq!(texts(&captured), vec!["draft", "still original"]);
        Ok(())
    }

    #[test]
    fn canonical_foreign_parent_cannot_retire_current_draft() -> anyhow::Result<()> {
        let (hub, captured) = fixture();
        let identity = identity()?;
        let sink = hub.preview_sink(&identity).unwrap();
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        sink(text(1, "block", 0, "draft"));
        let original = canonical(&identity, "native-request", "block")?;
        let ChatDriverEvent::Agent(original_agent) = &original.payload else {
            return Err(anyhow::anyhow!(
                "canonical fixture must carry its native source"
            ));
        };
        let foreign_agent = EventEnvelope::new(
            &identity,
            original_agent.sequence,
            Some(echo_agent::agent::EventId::new("foreign-parent")?),
            original_agent.payload.clone(),
        )?;
        let mut foreign = original.clone();
        foreign.event_id = foreign_agent.event_id.as_str().into();
        foreign.content_hash = foreign_agent.content_hash.clone();
        foreign.payload = ChatDriverEvent::Agent(Box::new(foreign_agent));
        hub.observe_canonical(&foreign);
        sink(text(1, "block", 1, "original parent remains active"));
        assert_eq!(
            texts(&captured),
            vec!["draft", "original parent remains active"]
        );
        hub.observe_canonical(&original);
        sink(text(1, "block", 2, "late after original replacement"));
        assert_eq!(
            texts(&captured),
            vec!["draft", "original parent remains active"]
        );
        Ok(())
    }

    #[test]
    fn unicode_packet_and_request_byte_limits_do_not_publish_partial_overflow() -> anyhow::Result<()>
    {
        let (hub, captured) = fixture();
        let sink = hub.preview_sink(&identity()?).unwrap();
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        let packet = "🙂".repeat(MAX_PACKET_BYTES / 4);
        for piece in 0..32 {
            sink(text(1, "unicode", piece, &packet));
        }
        assert_eq!(texts(&captured).concat().len(), MAX_REQUEST_BYTES);
        sink(text(1, "unicode", 32, "overflow🙂"));
        assert_eq!(texts(&captured).concat(), packet.repeat(32));
        assert!(matches!(
            captured.lock().unwrap().last().unwrap().preview,
            AssistantPreviewEvent::Reset {
                request: None,
                reason: AssistantPreviewResetReason::OverBudget
            }
        ));
        let (hub, captured) = fixture();
        let sink = hub.preview_sink(&identity()?).unwrap();
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        sink(text(1, "oversized", 0, &(packet + "🙂")));
        assert!(texts(&captured).is_empty());
        Ok(())
    }

    #[test]
    fn active_and_retired_block_metadata_share_the_eight_slot_bound() -> anyhow::Result<()> {
        let (hub, captured) = fixture();
        let identity = identity()?;
        let sink = hub.preview_sink(&identity).unwrap();
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        for index in 0..MAX_BLOCKS {
            let block = format!("block-{index}");
            sink(text(1, &block, 0, "visible"));
            hub.observe_canonical(&canonical(&identity, "native-request", &block)?);
        }
        sink(text(1, "ninth", 0, "not visible"));
        assert_eq!(texts(&captured).len(), MAX_BLOCKS);
        assert!(matches!(
            captured.lock().unwrap().last().unwrap().preview,
            AssistantPreviewEvent::Reset {
                request: None,
                reason: AssistantPreviewResetReason::OverBudget
            }
        ));
        Ok(())
    }

    #[test]
    fn consumer_failure_and_panic_close_only_preview() -> anyhow::Result<()> {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let hub = ChatPreviewHub::new(
            scope(),
            Arc::new(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                false
            }),
        );
        let sink = hub.preview_sink(&identity()?).unwrap();
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        let before = calls.load(Ordering::SeqCst);
        sink(text(1, "block", 0, "consumer is gone"));
        assert_eq!(calls.load(Ordering::SeqCst), before);
        let hub = ChatPreviewHub::new(scope(), Arc::new(|_| panic!("display adapter failed")));
        let sink = hub.preview_sink(&identity()?).unwrap();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sink(AssistantPreviewEvent::Begin {
                    request: request(1),
                });
            }))
            .is_ok()
        );
        Ok(())
    }

    #[test]
    fn scope_and_wire_keep_original_values_and_decimal_counter_strings() -> anyhow::Result<()> {
        let (hub, captured) = fixture();
        let mut identity = identity()?;
        identity.execution_id = None;
        let sink = hub.preview_sink(&identity).unwrap();
        let request = request(u64::MAX);
        sink(AssistantPreviewEvent::Begin {
            request: request.clone(),
        });
        sink(AssistantPreviewEvent::Text {
            request,
            source_request_id: "native-request".into(),
            block_id: "block".into(),
            piece_index: u64::MAX,
            delta: "原文🙂".into(),
        });
        let envelope = captured.lock().unwrap().last().unwrap().clone();
        assert_eq!(envelope.identity, identity);
        assert_eq!(envelope.workspace_generation, scope().workspace_generation);
        assert_eq!(envelope.database_id, scope().database_id);
        let wire = serde_json::to_value(&envelope)?;
        assert_eq!(wire["schema_version"], 1);
        assert_eq!(wire["preview"]["piece_index"], u64::MAX.to_string());
        assert_eq!(
            wire["preview"]["request"]["request_index"],
            u64::MAX.to_string()
        );
        assert_eq!(
            serde_json::from_value::<ChatPreviewEnvelope>(wire)?,
            envelope
        );
        identity = identity.with_conversation_id("foreign-conversation")?;
        assert!(hub.preview_sink(&identity).is_none());
        hub.close(AssistantPreviewResetReason::Cancelled);
        assert!(hub.preview_sink(&envelope.identity).is_none());
        Ok(())
    }

    #[test]
    fn invalid_scope_or_request_never_starts_or_reopens_preview() -> anyhow::Result<()> {
        let mut invalid = scope();
        invalid.workspace_generation.clear();
        let hub = ChatPreviewHub::new(invalid, Arc::new(|_| panic!("invalid scope was emitted")));
        assert!(hub.preview_sink(&identity()?).is_none());
        let (hub, captured) = fixture();
        let sink = hub.preview_sink(&identity()?).unwrap();
        sink(AssistantPreviewEvent::Begin {
            request: request(0),
        });
        assert!(matches!(
            captured.lock().unwrap().last().unwrap().preview,
            AssistantPreviewEvent::Reset {
                request: None,
                reason: AssistantPreviewResetReason::Failed
            }
        ));
        let count = captured.lock().unwrap().len();
        sink(AssistantPreviewEvent::Begin {
            request: request(1),
        });
        sink(text(1, "block", 0, "no reopening after malformed request"));
        assert_eq!(captured.lock().unwrap().len(), count);
        Ok(())
    }
}
