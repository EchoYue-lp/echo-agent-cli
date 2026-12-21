// Application-owned ordered chat change log and current chat state.
//
// The durable authority is the `echo_agent_chat_*` business table set
// (`chat_change` for the ordered, bounded change log; `chat_turn`,
// `chat_control`, `chat_publication` and `chat_usage` for current state).
// EKO owns stream identity, product retention, and the projections for GUI,
// TUI, CLI, channels and boot recovery.
//
// Design rules enforced here (see
// `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/design.md`
// §业务表权威与状态恢复):
//
// - current state is a row set; recovery reads those rows directly and never
//   replays the whole change history to rebuild them;
// - `chat_change` is an append-only, position-ordered read log for bounded
//   subscription catch-up and history display, not the sole recovery source;
// - retention is expressed in retained rows per conversation instead of file
//   segments.

use crate::chat_driver::ChatDriverEvent;
use crate::conversation_input::{
    ConversationInputAddress, ConversationInputAttempt, ConversationInputError,
    ConversationInputFact, ConversationInputFrontier, ConversationInputIdentity,
    ConversationInputOutcome, ConversationInputPayload, ConversationInputPhase,
    ConversationInputProjection, ConversationInputReceipt,
};
use crate::tool_execution::ToolExecutionRepository;
use crate::tool_execution_projection::ToolExecutionProjector;
use crate::tool_execution_projection::{ToolExecutionProjectionError, ToolProjectionOwner};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use echo_agent::state::journal::JournalIdentity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

pub const CHAT_EVENT_SCHEMA_VERSION: u16 = 2;
/// Product-data generation of the standalone chat database (`open(root, ..)`).
const CHAT_EVENT_GENERATION: &str = "echo-chat-events";
const REPLAY_BATCH_SIZE: usize = 4096;
const MAX_CACHED_STREAMS: usize = 128;
const PROCESS_CHAT_EVENT_IO_LIMIT: usize = 8;
static PROCESS_CHAT_EVENT_IO: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(PROCESS_CHAT_EVENT_IO_LIMIT)));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatEventRetention {
    pub segment_rollover_bytes: u64,
    pub max_segments: usize,
    pub max_replay_events: usize,
}

impl Default for ChatEventRetention {
    fn default() -> Self {
        Self {
            segment_rollover_bytes: 1024 * 1024,
            max_segments: 8,
            max_replay_events: 4096,
        }
    }
}

impl ChatEventRetention {
    /// Change rows retained per conversation.
    ///
    /// The former file policy kept `max_segments` segments of at most
    /// `segment_rollover_bytes`; the table policy keeps the newest
    /// `max_segments * max_replay_events` changes, which preserves the same
    /// "a bounded, replayable tail" contract without inventing a byte budget for
    /// rows whose encoded size varies.
    pub(crate) fn retained_change_rows(&self) -> usize {
        self.max_segments
            .saturating_mul(self.max_replay_events)
            .max(1)
    }

    /// Usage rows retained per conversation (same ordering budget).
    pub(crate) fn retained_usage_rows(&self) -> usize {
        self.retained_change_rows()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatEventEnvelope {
    /// 原 SQLite 会话代次。历史导入没有活动代次时保持空值。
    #[serde(skip)]
    pub journal_generation: Option<String>,
    pub schema_version: u16,
    pub event_id: String,
    pub content_hash: String,
    pub sequence: u64,
    pub stream_id: String,
    pub workspace_id: String,
    pub conversation_id: Option<String>,
    pub root_turn_id: String,
    pub turn_id: String,
    pub message_id: String,
    pub timestamp: DateTime<Utc>,
    pub payload: ChatDriverEvent,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChatEventReplay {
    pub stream_id: String,
    pub journal_generation: Option<String>,
    pub cursor_reset: bool,
    pub events: Vec<ChatEventEnvelope>,
    pub retained_earliest_cursor: Option<u64>,
    pub returned_earliest_cursor: Option<u64>,
    pub latest_cursor: u64,
    pub truncated: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ChatEventLogError {
    #[error("chat event identity is invalid: {0}")]
    InvalidIdentity(String),
    #[error("chat event payload is invalid: {0}")]
    InvalidEvent(String),
    #[error("chat event log I/O failed at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("chat event log is corrupt at {path}: {message}")]
    Corrupt { path: PathBuf, message: String },
    #[error("chat event serialization failed: {0}")]
    Serialization(String),
    /// A SQLite business-table read/write failed. The chat authority is the
    /// current-format business row set, so a storage failure must surface as a
    /// real error instead of being repaired from another authority.
    #[error("chat business storage failed: {0}")]
    Storage(String),
    /// A compare-and-swap write observed another revision. The late writer must
    /// not overwrite current state.
    #[error("chat business revision conflict for {identity}: expected {expected}, stored {actual}")]
    StaleRevision {
        identity: String,
        expected: u64,
        actual: u64,
    },
    #[error(
        "原生历史发布投影尚未追平原日志: through={through_sequence}, head={latest_sequence}；请续读同一原投影"
    )]
    NativeHistoryPending {
        through_sequence: u64,
        latest_sequence: u64,
    },
    #[error("原生历史读取已取消；未继续推进后续批次")]
    NativeHistoryReadCancelled,
    #[error("原生历史读取的原journal generation/scope已失效；不能切换到替代owner")]
    NativeHistoryReadChanged,
    #[error("原生历史投影在冻结head后出现新事实: frozen={frozen_head}, head={latest_sequence}")]
    NativeHistorySnapshotAdvanced {
        frozen_head: u64,
        latest_sequence: u64,
    },
    #[error(
        "原生历史缺少所需原发布事实: retained_floor={retained_floor}, key={key}；不能从被裁前缀补造完成"
    )]
    NativeHistoryGap { retained_floor: u64, key: String },
}

impl From<echo_agent::error::ReactError> for ChatEventLogError {
    fn from(error: echo_agent::error::ReactError) -> Self {
        Self::Storage(error.to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedChatEvent {
    schema_version: u16,
    stream_id: String,
    workspace_id: String,
    conversation_id: Option<String>,
    root_turn_id: String,
    turn_id: String,
    message_id: String,
    timestamp: DateTime<Utc>,
    payload: ChatDriverEvent,
}

// 同一chat scope下的耐久派生投影；只复制原记录，不写新的publication/执行终态。
// 每个key只保唯一事实及歧义见证，避免把原Token/工具噪声或整条历史装成一个快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativePublicationAnchor {
    key: String,
    records: Vec<ChatEventEnvelope>,
    ambiguous: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativePublicationCoverage {
    // 兼容已有被裁日志：缺失的旧前缀不能因新增投影被误称已恢复。
    first_observed_sequence: u64,
    /// 保留原wire字段：usage 已改为 `chat_usage` 当前行聚合，不再由该覆盖推进。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usage: Option<ConversationUsageProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    presentation: Option<NativePresentationCoverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_requests: Option<NativeToolRequestCoverage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeToolRequestCoverage {
    projection_version: u32,
    first_observed_sequence: u64,
    through_sequence: u64,
}

type StartedCommandCellWatchDelivery = (
    String,
    Option<String>,
    String,
    crate::tasks::task_runtime::command_cells::CommandCellWatchAcknowledgement,
);

/// Process-local fold of the original control facts for one conversation.
///
/// Nothing here is authoritative: every entry is also a current
/// `echo_agent_chat_control` row, and recovery rebuilds this fold from those rows
/// (never by replaying the change history).
#[derive(Debug, Default)]
struct RetentionPins {
    cursor: u64,
    /// Revisions observed with the current-state snapshot, never replaced at commit time.
    control_revisions: HashMap<String, u64>,
    channel_deliveries: BTreeMap<String, crate::channel_delivery::ChannelDeliveryState>,
    pending_command_cell_watches: HashMap<String, u64>,
    started_command_cell_watches: HashMap<
        String,
        (
            u64,
            crate::tasks::task_runtime::command_cells::CommandCellWatchAcknowledgement,
        ),
    >,
    active_cells: HashMap<String, u64>,
    conversation_inputs: HashMap<String, FoldedConversationInput>,
    queue_order: Vec<String>,
    queue_revision: u64,
    command_cell_watch_facts: HashMap<String, u64>,
    earliest: Option<u64>,
    #[cfg(test)]
    recovered_records: usize,
}

#[derive(Debug, Clone)]
struct FoldedConversationInput {
    projection: ConversationInputProjection,
    first_sequence: u64,
    last_sequence: u64,
    terminal_fact_self_contained: bool,
    // Monotonic fold of ALL retained history, never inferred from current phase.
    ever_claimed: bool,
}

struct StreamAuthority {
    expected_stream_id: String,
    workspace_id: String,
    conversation_id: String,
    /// Bounded read/append view of the `chat_change` rows of this conversation.
    journal: ChatChangeAuthority,
    pins: RetentionPins,
    /// 活跃读取位置只约束原journal的裁剪；不保存另一份事件或发送结果。
    #[cfg(any(test, feature = "channels"))]
    channel_readers: Arc<SharedChannelReaderPins>,
    #[cfg(any(test, feature = "channels"))]
    weixin_control_active: bool,
}

impl std::fmt::Debug for StreamAuthority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StreamAuthority")
            .field("stream_id", &self.expected_stream_id)
            .field("head", &self.journal.last_sequence())
            .finish_non_exhaustive()
    }
}

type StreamAuthorityCell = Mutex<Option<StreamAuthority>>;
type CachedStreamJournal = Arc<StreamAuthorityCell>;
// 当前调用局部的读游标，持有原缓存槽；不注册新owner/store/后台循环。
#[derive(Clone)]
struct NativeHistoryReadCursor {
    stream_id: String,
    cached: CachedStreamJournal,
    journal_identity: JournalIdentity,
    head: u64,
}

enum NativeHistoryReadStep {
    Pending(NativeHistoryReadCursor),
    Ready(Vec<Vec<ChatEventEnvelope>>),
}

#[cfg(test)]
struct NativeHistoryReadTestBarrier {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LiveChatSinkRoute {
    workspace_id: String,
    conversation_id: Option<String>,
    root_turn_id: String,
}

struct LiveChatSinkRegistration {
    surface: ChatSurface,
    sink: Weak<dyn crate::chat_driver::ChatSink>,
    last_delivered_sequence: u64,
}

type LiveChatSinkRegistry = HashMap<LiveChatSinkRoute, Vec<LiveChatSinkRegistration>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectedEventLiveDelivery {
    pub had_live_sink: bool,
    pub all_succeeded: bool,
}

/// Durability handle of the chat business store.
///
/// Construction normally succeeds; the fallback state exists so a composition
/// root that cannot open any database still gets a log whose operations report
/// the storage failure instead of the process panicking.
#[derive(Clone)]
enum ChatStoreHandle {
    Ready(ChatEventStore),
    Unavailable(String),
}

impl std::fmt::Debug for ChatStoreHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready(store) => formatter.debug_tuple("Ready").field(store).finish(),
            Self::Unavailable(error) => formatter.debug_tuple("Unavailable").field(error).finish(),
        }
    }
}

impl ChatStoreHandle {
    fn get(&self) -> Result<&ChatEventStore, ChatEventLogError> {
        match self {
            Self::Ready(store) => Ok(store),
            Self::Unavailable(error) => Err(ChatEventLogError::Storage(error.clone())),
        }
    }
}

pub struct ChatEventLog {
    /// SQLite business-table authority (`echo_agent_chat_*`).
    store: ChatStoreHandle,
    // Shared cache cells must never retain a single request's temporary I/O guard.
    cache_store: ChatStoreHandle,
    retention: ChatEventRetention,
    streams: Arc<DashMap<String, CachedStreamJournal>>,
    stream_access: Arc<Mutex<VecDeque<String>>>,
    live_sinks: Arc<Mutex<LiveChatSinkRegistry>>,
    #[cfg(test)]
    native_history_read_test_barrier: Arc<Mutex<Option<Arc<NativeHistoryReadTestBarrier>>>>,
    #[cfg(test)]
    orphan_recovery_pause: Option<Arc<(std::sync::Barrier, std::sync::Barrier)>>,
}

impl std::fmt::Debug for ChatEventLog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChatEventLog")
            .field("store", &self.store)
            .field("retention", &self.retention)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatSurface {
    Gui,
    Tui,
    Cli,
    Channel,
    Agent,
    BootRecovery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatDeliveryGuarantee {
    BestEffort,
    JournaledWithSemanticSafePoints,
}

pub struct JournaledChatSink {
    failure: std::sync::Mutex<Option<echo_agent::error::AgentFailure>>,
    inner: Arc<dyn crate::chat_driver::ChatSink>,
    log: Arc<ChatEventLog>,
    tool_execution_projector: Arc<ToolExecutionProjector>,
    surface: ChatSurface,
    producer: JournaledChatProducer,
    // Retain the original typed producer binding; never recover services from
    // its opaque lifetime receipt or a later workspace selection.
    projection_owner: Option<ToolProjectionOwner>,
}

#[derive(Clone)]
struct JournaledChatProducer {
    workspace_id: String,
    conversation_id: Option<String>,
    turn_id: String,
    generation: Result<JournalIdentity, String>,
}

impl JournaledChatSink {
    fn reject_durable(&self, code: &str, error: impl std::fmt::Display) {
        self.failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_or_insert_with(|| {
                echo_agent::error::AgentFailure::message(code, error.to_string())
            });
    }
    fn forward_committed_event(&self, envelope: ChatEventEnvelope) -> bool {
        // Tool detail is a secondary observation of an already-saved execution.
        // Only rejection of the original chat stream closes that stream.
        match self.tool_execution_projector.project_envelope(&envelope) {
            Ok(updates) => {
                for update in &updates {
                    if !self.inner.on_tool_execution_projection(update) {
                        tracing::warn!(
                            surface = ?self.surface,
                            event_id = %envelope.event_id,
                            "failed to deliver saved tool execution detail"
                        );
                    }
                }
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    surface = ?self.surface,
                    event_id = %envelope.event_id,
                    "failed to read saved tool execution detail"
                );
            }
        }
        self.inner.on_journaled_event(envelope)
    }

    fn wrap(
        inner: Arc<dyn crate::chat_driver::ChatSink>,
        log: Arc<ChatEventLog>,
        tool_execution_projector: Arc<ToolExecutionProjector>,
        surface: ChatSurface,
        workspace_id: impl Into<String>,
        conversation_id: Option<String>,
        turn_id: impl Into<String>,
    ) -> Arc<dyn crate::chat_driver::ChatSink> {
        let workspace_id = workspace_id.into();
        let turn_id = turn_id.into();
        let generation = log
            .bind_stream_generation(&workspace_id, conversation_id.as_deref(), &turn_id)
            .map_err(|error| error.to_string());
        Self::wrap_bound(
            inner,
            log,
            tool_execution_projector,
            surface,
            JournaledChatProducer {
                workspace_id,
                conversation_id,
                turn_id,
                generation,
            },
            None,
        )
    }

    fn wrap_bound(
        inner: Arc<dyn crate::chat_driver::ChatSink>,
        log: Arc<ChatEventLog>,
        tool_execution_projector: Arc<ToolExecutionProjector>,
        surface: ChatSurface,
        producer: JournaledChatProducer,
        projection_owner: Option<ToolProjectionOwner>,
    ) -> Arc<dyn crate::chat_driver::ChatSink> {
        Arc::new(Self {
            failure: std::sync::Mutex::new(None),
            inner,
            log,
            tool_execution_projector,
            surface,
            producer,
            projection_owner,
        })
    }
}

pub fn bind_surface_chat_sink(
    surface: ChatSurface,
    inner: Arc<dyn crate::chat_driver::ChatSink>,
    log: Arc<ChatEventLog>,
    tool_executions: Arc<ToolExecutionRepository>,
    workspace_id: impl Into<String>,
    conversation_id: Option<String>,
    turn_id: impl Into<String>,
) -> Arc<dyn crate::chat_driver::ChatSink> {
    let workspace_id = workspace_id.into();
    let turn_id = turn_id.into();
    log.register_live_sink(
        surface,
        &inner,
        &workspace_id,
        conversation_id.as_deref(),
        &turn_id,
    );
    JournaledChatSink::wrap(
        inner,
        log,
        Arc::new(ToolExecutionProjector::new(tool_executions, None)),
        surface,
        workspace_id,
        conversation_id,
        turn_id,
    )
}

/// Capture the already-admitted host's sole canonical tool projector.
/// Root Goal source pins are produced after the same original tool result is
/// committed, before its canonical envelope is published to the surface.
pub fn bind_scoped_surface_chat_sink(
    surface: ChatSurface,
    inner: Arc<dyn crate::chat_driver::ChatSink>,
    runtime: &crate::state::ScopedChatRuntime,
    conversation_id: Option<String>,
    turn_id: impl Into<String>,
) -> Result<Arc<dyn crate::chat_driver::ChatSink>, ToolExecutionProjectionError> {
    let owner = ToolProjectionOwner::capture(runtime)?;
    let workspace_id = runtime.execution_scope().workspace_id().to_owned();
    let turn_id = turn_id.into();
    let generation = owner
        .chat_events
        .bind_stream_generation(&workspace_id, conversation_id.as_deref(), &turn_id)
        .map_err(|error| ToolExecutionProjectionError::InvalidPayload {
            event: "tool_projection_owner",
            message: error.to_string(),
        })?;
    owner.chat_events.register_live_sink(
        surface,
        &inner,
        &workspace_id,
        conversation_id.as_deref(),
        &turn_id,
    );
    Ok(JournaledChatSink::wrap_bound(
        inner,
        owner.chat_events.clone(),
        Arc::new(ToolExecutionProjector::new(
            owner.repository.clone(),
            owner.task_runtime.clone(),
        )),
        surface,
        JournaledChatProducer {
            workspace_id,
            conversation_id,
            turn_id,
            generation: Ok(generation),
        },
        Some(owner),
    ))
}

impl ChatEventLog {
    fn register_live_sink(
        &self,
        surface: ChatSurface,
        sink: &Arc<dyn crate::chat_driver::ChatSink>,
        workspace_id: &str,
        conversation_id: Option<&str>,
        root_turn_id: &str,
    ) {
        let route = LiveChatSinkRoute {
            workspace_id: workspace_id.to_string(),
            conversation_id: conversation_id.map(ToString::to_string),
            root_turn_id: root_turn_id.to_string(),
        };
        let mut registry = self
            .live_sinks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let registrations = registry.entry(route).or_default();
        registrations.retain(|registration| registration.sink.strong_count() > 0);
        if registrations
            .iter()
            .any(|registration| Weak::ptr_eq(&registration.sink, &Arc::downgrade(sink)))
        {
            return;
        }
        registrations.push(LiveChatSinkRegistration {
            surface,
            sink: Arc::downgrade(sink),
            last_delivered_sequence: 0,
        });
    }

    /// Deliver one event already committed by an app-core projector to the
    /// currently bound surfaces for its exact Chat turn.
    ///
    /// The caller must first append the envelope and commit all tool detail
    /// projections. This live registry is not a second journal: delivery
    /// failure is reported to the caller but never changes durable state.
    pub fn deliver_projected_event(
        &self,
        envelope: &ChatEventEnvelope,
        tool_updates: &[crate::tool_execution_projection::ToolExecutionProjectionUpdate],
    ) -> bool {
        self.deliver_projected_event_with_status(envelope, tool_updates)
            .all_succeeded
    }

    /// Deliver and report whether a live sink was pinned under the registry
    /// lock. The pinned `Arc` values close the drop race before callbacks run.
    pub fn deliver_projected_event_with_status(
        &self,
        envelope: &ChatEventEnvelope,
        tool_updates: &[crate::tool_execution_projection::ToolExecutionProjectionUpdate],
    ) -> ProjectedEventLiveDelivery {
        let route = LiveChatSinkRoute {
            workspace_id: envelope.workspace_id.clone(),
            conversation_id: envelope.conversation_id.clone(),
            root_turn_id: envelope.root_turn_id.clone(),
        };
        let deliveries = {
            let mut registry = self
                .live_sinks
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let Some(registrations) = registry.get_mut(&route) else {
                return ProjectedEventLiveDelivery {
                    had_live_sink: false,
                    all_succeeded: true,
                };
            };
            let mut deliveries = Vec::with_capacity(registrations.len());
            let mut had_live_sink = false;
            registrations.retain_mut(|registration| {
                let Some(sink) = registration.sink.upgrade() else {
                    return false;
                };
                had_live_sink = true;
                if envelope.sequence <= registration.last_delivered_sequence {
                    return true;
                }
                registration.last_delivered_sequence = envelope.sequence;
                deliveries.push((registration.surface, sink));
                true
            });
            if registrations.is_empty() {
                registry.remove(&route);
            }
            (deliveries, had_live_sink)
        };

        let mut failed = Vec::new();
        for (surface, sink) in deliveries.0 {
            let updates_delivered = tool_updates
                .iter()
                .all(|update| sink.on_tool_execution_projection(update));
            let delivered = updates_delivered && sink.on_journaled_event(envelope.clone());
            if !delivered {
                tracing::warn!(?surface, sequence = envelope.sequence, event_id = %envelope.event_id, "live Chat event consumer closed after durable projection");
                failed.push(sink);
            }
        }
        if failed.is_empty() {
            return ProjectedEventLiveDelivery {
                had_live_sink: deliveries.1,
                all_succeeded: true,
            };
        }

        let mut registry = self
            .live_sinks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(registrations) = registry.get_mut(&route) {
            registrations.retain(|registration| {
                registration.sink.upgrade().is_some_and(|registered| {
                    !failed.iter().any(|sink| Arc::ptr_eq(&registered, sink))
                })
            });
            if registrations.is_empty() {
                registry.remove(&route);
            }
        }
        ProjectedEventLiveDelivery {
            had_live_sink: deliveries.1,
            all_succeeded: false,
        }
    }

    #[cfg(test)]
    fn live_sink_count(&self) -> usize {
        let mut registry = self
            .live_sinks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        registry.retain(|_, registrations| {
            registrations.retain(|registration| registration.sink.strong_count() > 0);
            !registrations.is_empty()
        });
        registry.values().map(Vec::len).sum()
    }
}

struct JournalOnlySink;

impl crate::chat_driver::ChatSink for JournalOnlySink {
    fn on_event(&self, _event: ChatDriverEvent) -> bool {
        true
    }
}

pub fn bind_boot_recovery_chat_sink(
    log: Arc<ChatEventLog>,
    tool_executions: Arc<ToolExecutionRepository>,
    workspace_id: impl Into<String>,
    conversation_id: String,
    root_turn_id: impl Into<String>,
) -> Arc<dyn crate::chat_driver::ChatSink> {
    // Boot recovery is durable projection only. Registering its JournalOnlySink
    // as a live renderer would suppress the committed fallback used by visible
    // surfaces while delivering the event to nobody.
    JournaledChatSink::wrap(
        Arc::new(JournalOnlySink),
        log,
        Arc::new(ToolExecutionProjector::new(tool_executions, None)),
        ChatSurface::BootRecovery,
        workspace_id,
        Some(conversation_id),
        root_turn_id,
    )
}

impl crate::chat_driver::ChatSink for JournaledChatSink {
    fn preview_sink(
        &self,
        identity: &echo_agent::agent::EventIdentity,
    ) -> Option<echo_agent::agent::AssistantPreviewSink> {
        self.inner.preview_sink(identity)
    }

    fn rejection_failure(&self) -> Option<echo_agent::error::AgentFailure> {
        self.failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .or_else(|| self.inner.rejection_failure())
    }
    fn on_event(&self, event: ChatDriverEvent) -> bool {
        if matches!(
            &event,
            ChatDriverEvent::InputLifecycle(_)
                | ChatDriverEvent::WeixinControlDelivery(_)
                | ChatDriverEvent::ChannelDelivery(_)
        ) {
            self.reject_durable(
                "chat_event_storage",
                "durable control writes must use their original owner",
            );
            return false;
        }
        let generation = match &self.producer.generation {
            Ok(generation) => generation,
            Err(error) => {
                self.reject_durable("chat_event_storage", error);
                return false;
            }
        };
        match self.log.append_internal(
            &self.producer.workspace_id,
            self.producer.conversation_id.as_deref(),
            &self.producer.turn_id,
            event,
            Some(generation),
        ) {
            Ok(envelope) => self.forward_committed_event(envelope),
            Err(error) => {
                self.reject_durable("chat_event_storage", &error);
                tracing::error!(%error, surface = ?self.surface, "failed to persist chat event; closing surface stream");
                false
            }
        }
    }

    fn on_events(&self, events: Vec<ChatDriverEvent>) -> bool {
        // Keep semantic boundaries on their original owner. A stream session
        // sends only ordinary observations here; direct callers retain ordered
        // single-event behaviour for mixed groups.
        if !events.iter().all(is_batchable_stream_event) {
            return events.into_iter().all(|event| self.on_event(event));
        }
        let generation = match &self.producer.generation {
            Ok(generation) => generation,
            Err(error) => {
                self.reject_durable("chat_event_storage", error);
                return false;
            }
        };
        match self.log.append_stream_batch(
            &self.producer.workspace_id,
            self.producer.conversation_id.as_deref(),
            &self.producer.turn_id,
            generation,
            events,
        ) {
            Ok(envelopes) => envelopes
                .into_iter()
                .all(|envelope| self.forward_committed_event(envelope)),
            Err(error) => {
                self.reject_durable("chat_event_storage", error);
                false
            }
        }
    }

    fn on_journaled_event(&self, envelope: ChatEventEnvelope) -> bool {
        self.inner.on_journaled_event(envelope)
    }

    fn delivery_guarantee(&self) -> ChatDeliveryGuarantee {
        ChatDeliveryGuarantee::JournaledWithSemanticSafePoints
    }

    fn continuation_sink(&self) -> Option<Arc<dyn crate::chat_driver::ChatSink>> {
        self.inner.continuation_sink().map(|inner| {
            self.log.register_live_sink(
                self.surface,
                &inner,
                &self.producer.workspace_id,
                self.producer.conversation_id.as_deref(),
                &self.producer.turn_id,
            );
            Self::wrap_bound(
                inner,
                self.log.clone(),
                self.tool_execution_projector.clone(),
                self.surface,
                self.producer.clone(),
                self.projection_owner.clone(),
            )
        })
    }

    fn deferred_continuation_sink(&self) -> Option<Arc<dyn crate::chat_driver::ChatSink>> {
        Some(Self::wrap_bound(
            Arc::new(JournalOnlySink),
            self.log.clone(),
            self.tool_execution_projector.clone(),
            self.surface,
            self.producer.clone(),
            self.projection_owner.clone(),
        ))
    }
}

#[cfg(test)]
mod preview_forwarding_tests {
    use super::*;
    use crate::chat_driver::ChatSink;
    use echo_agent::agent::{AssistantPreviewEvent, AssistantPreviewRequest, AssistantPreviewSink};

    #[test]
    fn journaled_preview_is_owned_and_never_uses_durable_or_deferred_paths() -> anyhow::Result<()> {
        struct PreviewSurface {
            callback: AssistantPreviewSink,
            identities: Arc<Mutex<Vec<echo_agent::agent::EventIdentity>>>,
        }

        impl ChatSink for PreviewSurface {
            fn on_event(&self, _event: ChatDriverEvent) -> bool {
                panic!("preview must not enter the durable event path")
            }

            fn preview_sink(
                &self,
                identity: &echo_agent::agent::EventIdentity,
            ) -> Option<AssistantPreviewSink> {
                self.identities.lock().unwrap().push(identity.clone());
                Some(self.callback.clone())
            }
        }

        let temporary = tempfile::tempdir()?;
        let blocked_tool_root = temporary.path().join("not-a-directory");
        std::fs::write(&blocked_tool_root, b"no database can be opened here")?;
        let repository = Arc::new(ToolExecutionRepository::without_initialization(
            blocked_tool_root,
        ));
        assert!(repository.database_id().is_err());
        let repository_weak = Arc::downgrade(&repository);
        let log = Arc::new(ChatEventLog::unavailable(ChatEventLogError::Storage(
            "preview has no SQL authority".into(),
        )));
        let log_weak = Arc::downgrade(&log);
        let identities = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let captured = observed.clone();
        let callback: AssistantPreviewSink = Arc::new(move |event| {
            captured.lock().unwrap().push(event);
        });
        let sink = JournaledChatSink::wrap_bound(
            Arc::new(PreviewSurface {
                callback: callback.clone(),
                identities: identities.clone(),
            }),
            log,
            Arc::new(ToolExecutionProjector::new(repository, None)),
            ChatSurface::Gui,
            JournaledChatProducer {
                workspace_id: "workspace".into(),
                conversation_id: Some("conversation".into()),
                turn_id: "root".into(),
                generation: Err("preview has no canonical generation".into()),
            },
            None,
        );
        let identity = echo_agent::agent::EventIdentity::for_chat(
            Some("conversation".into()),
            "turn",
            "root",
            None,
        )?;
        let forwarded = sink
            .preview_sink(&identity)
            .ok_or_else(|| anyhow::anyhow!("live preview callback was not forwarded"))?;
        assert!(Arc::ptr_eq(&callback, &forwarded));
        assert_eq!(*identities.lock().unwrap(), vec![identity.clone()]);
        assert!(sink.rejection_failure().is_none());
        let deferred = sink
            .deferred_continuation_sink()
            .ok_or_else(|| anyhow::anyhow!("durable deferred sink was not retained"))?;
        assert!(deferred.preview_sink(&identity).is_none());
        assert!(JournalOnlySink.preview_sink(&identity).is_none());
        drop(deferred);
        drop(sink);
        drop(callback);
        assert!(log_weak.upgrade().is_none());
        assert!(repository_weak.upgrade().is_none());

        let event = AssistantPreviewEvent::Text {
            request: AssistantPreviewRequest {
                request_id: "model-request".into(),
                request_index: 1,
            },
            source_request_id: "provider-request".into(),
            block_id: "plaintext-block".into(),
            piece_index: 0,
            delta: "临时正文🙂".into(),
        };
        forwarded(event.clone());
        assert_eq!(*observed.lock().unwrap(), vec![event]);
        Ok(())
    }
}
