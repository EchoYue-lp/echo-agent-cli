//! 应用层 IM channel 消息处理器 —— 把 IM 消息桥接到 `AgentPool`。
//!
//! 框架层 `AgentChannelHandler::from_config` 要求调用方显式传入 `LlmConfig`，而 EKO
//! channel 不直接构造该 handler。此处 agent 从 `AgentPool::acquire` 取，经
//! `AgentRuntime::bootstrap` 全套接通
//! （state_store / store / compressor / MemoryLayerManager / permission_service /
//! cache_user_id / conversation_id）。会话身份与 framework `SessionHandler` 一致，按
//! channel + conversation + sender 隔离；群聊成员不会交叉复用 Agent、TaskRun 或缓存。
//!
//! 归属（spec §D1-6）：`AgentPool` 是 EKO 产品概念，handler 放共享应用层（app-core），
//! 不进框架 `channels.rs`。框架复用方可按需使用要求显式 LLM 依赖的
//! `AgentChannelHandler::from_config` / `from_config_with_client`。

mod management;
#[cfg(feature = "channels")]
mod weixin_control;
pub use management::{
    ChannelConfigurationPatch, ChannelControlAction, ChannelRuntime, ManagedChannel,
    NotificationChoice, WecomQrStatus, WeixinQrStatus,
};

#[cfg(test)]
pub(crate) use management::test_support;

#[cfg(feature = "channels")]
mod commands;
#[cfg(feature = "channels")]
mod execution;
#[cfg(feature = "channels")]
mod ingress;
#[cfg(feature = "channels")]
mod recovery;
#[cfg(feature = "channels")]
mod session;

#[cfg(test)]
mod original_composition_tests;
#[cfg(test)]
mod reflection_adapter_tests;
#[cfg(test)]
mod tests;

#[cfg(feature = "channels")]
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

#[cfg(feature = "channels")]
use crate::foreground_turn::{ForegroundTurnControl, ForegroundTurnError, ForegroundTurnSurface};

#[cfg(feature = "channels")]
use crate::hitl::{ChannelHumanLoopProvider, ChannelHumanLoopResolution};

#[cfg(feature = "channels")]
use sha2::{Digest, Sha256};

#[cfg(feature = "channels")]
use weixin_control::{ControlEffectObserver, ControlEffectOutcome};

#[cfg(feature = "channels")]
mod delivery;
#[cfg(feature = "channels")]
mod journal_stream;
#[cfg(feature = "channels")]
mod outbound;

#[cfg(all(test, feature = "channels"))]
#[path = "channel_runtime/native_message_tests.rs"]
mod native_message_tests;

#[cfg(feature = "channels")]
mod input_pump;

#[cfg(feature = "channels")]
use outbound::{
    CHANNEL_CONTROL_QUEUE_CAPACITY, ChannelOutboundDraft, channel_outbound_chunks,
    channel_outbound_transport, channel_terminal_stream,
};
#[cfg(all(feature = "channels", test))]
use outbound::{ChannelSurfaceSink, TEST_EVENT_CAPTURE_CAPACITY};

#[cfg(all(feature = "channels", test))]
mod tool_render;

#[cfg(all(feature = "channels", test))]
use tool_render::{
    ChannelToolAddress, ChannelToolObserveOutcome, ChannelToolRenderState, ChannelToolTerminal,
    channel_tool_args_preview,
};

#[cfg(all(feature = "channels", test))]
use outbound::{
    ChannelBufferOutcome, ChannelStreamingSanitizer, TEST_OUTPUT_MESSAGE_COUNT,
    channel_outbound_transport_unpaced, channel_rate_deadline, channel_rate_policy,
};

#[cfg(all(feature = "channels", test))]
use tool_render::{
    CHANNEL_ACTIVE_TOOL_LIMIT, CHANNEL_RECENT_TOOL_TERMINALS, CHANNEL_TOOL_OUTPUT_CHARS,
};

// 06c 兼容旧路径：tests 与兄弟模块仍以 `super::<name>` / `crate::channel_runtime::<name>`
// 引用已移出的函数；root 仅保留私有 `use` 名称转发，不新增 `pub` 导出，
// 也不构成第二实现。新代码应直接引用对应子模块。
// 生产（channels 无 test）只导入生产代码真正引用的 10 项；其余仅在 `cfg(test)` 下被
// tests / 兄弟模块测试引用，必须 `#[cfg(all(feature = "channels", test))]`，否则会导入
// `cfg(test)` 定义的项（E0432）或在生产 lib 产生 unused imports。
#[cfg(all(feature = "channels", test))]
use commands::{
    channel_extension_scope_from_product_data, channel_resume_dispatch,
    channel_resume_rejects_attachments, parse_channel_budget, render_channel_reflection_receipt,
};
#[cfg(feature = "channels")]
use commands::{
    is_agent_management_command, is_task_run_control_command, parse_channel_extension_input,
    parse_developer_command,
};
#[cfg(all(feature = "channels", test))]
use execution::{
    aggregate_by_sentence, channel_attachment_data, channel_live_terminal_projector,
    channel_render_event_stream, drive_with_channel_prompts, hand_weixin_steer_to_original_owner,
    prepare_channel_turn, project_channel_committed_events,
    settle_channel_turn_after_input_observers, stage_channel_attachments,
};
#[cfg(feature = "channels")]
use execution::{aggregate_by_sentence_with_repository, drive_weixin_reply_stream};
#[cfg(feature = "channels")]
use ingress::ChannelAdmissionContext;
#[cfg(all(feature = "channels", test))]
use ingress::channel_immediate_response;
#[cfg(feature = "channels")]
use recovery::{channel_input_inventory, channel_input_scopes, channel_provider_input};
#[cfg(all(feature = "channels", test))]
use session::{
    await_channel_operation, await_channel_retirement, channel_active_generation_matches,
    channel_cancel_barrier_complete, channel_cancel_root, channel_snapshot_for_conversation,
    channel_snapshot_matches_root, channel_steer_target,
};

#[cfg(feature = "channels")]
async fn report_channel_control(
    control: &Option<ControlEffectObserver>,
    outcome: ControlEffectOutcome,
) {
    if let Some(control) = control {
        control.report(outcome).await;
    }
}

/// A retry is safe only when the original branch proves no business effect.
/// Cancellation attempted before reset admission may already have changed the
/// old turn, so failed reset admission then requires explicit recovery.
#[cfg(feature = "channels")]
fn reset_pre_effect_outcome(cancellation_attempted: bool, reason: &str) -> ControlEffectOutcome {
    if cancellation_attempted {
        ControlEffectOutcome::Unknown {
            reason: reason.to_string(),
        }
    } else {
        ControlEffectOutcome::NotAdmitted {
            reason: reason.to_string(),
        }
    }
}

#[cfg(feature = "channels")]
fn settled_control_outcome(
    effect_completed: bool,
    settlement_confirmed: bool,
    reason: &str,
) -> ControlEffectOutcome {
    if effect_completed && settlement_confirmed {
        ControlEffectOutcome::Applied
    } else {
        ControlEffectOutcome::Unknown {
            reason: reason.to_string(),
        }
    }
}

#[cfg(feature = "channels")]
fn channel_input_has_terminal_fact(
    receipt: &crate::conversation_input::ConversationInputReceipt,
) -> bool {
    use crate::conversation_input::ConversationInputPhase;
    receipt.phase == ConversationInputPhase::Cancelled
        || (receipt.phase == ConversationInputPhase::TurnSettled
            && receipt.drained
            && receipt.outcome.is_some())
}

#[cfg(feature = "channels")]
// The control queue has 16 slots. Keeping its owned driver packet inline
// avoids another allocation when normalizing one journal record; raw event
// backlogs stay in the journal and never accumulate in this enum queue.
#[allow(clippy::large_enum_variant)]
enum ChannelRenderEvent {
    Origin(crate::chat_event_log::ChannelEventOrigin),
    Source(futures::stream::BoxStream<'static, echo_agent::error::Result<ChannelRenderEvent>>),
    Driver(crate::chat_driver::ChatDriverEvent),
    // Keep the full owned journal envelope without inflating every bounded queue slot.
    #[cfg(test)]
    Journaled(Box<crate::chat_event_log::ChatEventEnvelope>),
    JournalRead(Box<crate::chat_event_log::ChatEventEnvelope>),
    CompactOutput((u64, u64), crate::chat_event_log::CompactImOutput),
    #[cfg(test)]
    ToolProjection(crate::tool_execution_projection::ToolExecutionProjectionUpdate),
    Prompt(String),
    HitlPrompt {
        prompt: String,
        guard: Arc<dyn echo_agent::channels::OutboundSendObserver>,
    },
    ObservationFailed(echo_agent::error::ReactError),
    // The original physical outcome is known; its immutable notice already exists.
    TerminalWithoutNotice(crate::chat_driver::TurnOutcome),
    Terminal(crate::chat_driver::TurnOutcome),
}

#[cfg(all(test, feature = "channels"))]
fn trace_channel_boundary(boundary: &str) {
    if std::env::var_os("EKO_WEIXIN_A2_PHASE").is_some() {
        eprintln!("A2_OWNER_BOUNDARY:{boundary}");
    }
}

#[cfg(feature = "channels")]
enum ChannelTaskRunControl {
    Reply(String),
    Resume {
        expected: crate::tasks::task_runtime::TaskRunResumeIdentity,
        continuation_enabled: bool,
        runtime: Box<crate::state::ScopedChatRuntime>,
    },
}

#[cfg(feature = "channels")]
#[derive(Clone)]
struct ChannelActiveTurn {
    runtime: crate::state::ScopedChatRuntime,
    agent_conversation_id: String,
    conversation_id: String,
    turn_id: String,
}

#[cfg(feature = "channels")]
fn channel_input_address(
    workspace_id: &str,
    conversation_id: &str,
) -> crate::conversation_input::ConversationInputAddress {
    crate::conversation_input::ConversationInputAddress {
        workspace_id: workspace_id.to_string(),
        conversation_id: conversation_id.to_string(),
    }
}

#[cfg(feature = "channels")]
fn channel_input_effective_text(
    payload: &crate::conversation_input::ConversationInputPayload,
) -> String {
    use crate::conversation_input::ChannelExecutionIntent;
    match payload
        .channel_binding
        .as_ref()
        .map(|binding| &binding.execution)
    {
        Some(ChannelExecutionIntent::Resume { expected, .. }) => format!(
            "Resume the existing TaskRun {} toward its unchanged Goal. Reload the authoritative TaskRuntime projection and continue the next useful work.",
            expected.run_id
        ),
        Some(ChannelExecutionIntent::Chat)
            if payload.text.split_whitespace().next() == Some("/steer") =>
        {
            payload
                .text
                .trim()
                .strip_prefix("/steer")
                .map(str::trim)
                .unwrap_or_default()
                .to_string()
        }
        _ => payload.text.clone(),
    }
}

#[cfg(feature = "channels")]
fn channel_input_attempt(
    projection: &crate::conversation_input::ConversationInputProjection,
) -> Result<crate::conversation_input::ConversationInputAttempt, String> {
    projection
        .active_attempt
        .clone()
        .ok_or_else(|| "channel input active attempt is missing".to_string())
}

#[cfg(feature = "channels")]
fn channel_input_phase_label(
    phase: crate::conversation_input::ConversationInputPhase,
) -> &'static str {
    use crate::conversation_input::ConversationInputPhase;

    match phase {
        ConversationInputPhase::Persisted => "persisted",
        ConversationInputPhase::AttemptStarted => "attempt_started",
        ConversationInputPhase::MailboxAccepted => "mailbox_accepted",
        ConversationInputPhase::Drained => "drained",
        ConversationInputPhase::TurnSettled => "turn_settled",
        ConversationInputPhase::Deferred => "deferred",
        ConversationInputPhase::RecoveryRequired => "recovery_required",
        ConversationInputPhase::Cancelled => "cancelled",
    }
}

#[cfg(feature = "channels")]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ChannelSurfaceIdentity {
    channel_id: String,
    chat_id: String,
    sender_id: String,
}

#[cfg(feature = "channels")]
type ChannelActiveTurnMap =
    Arc<std::sync::Mutex<HashMap<ChannelSurfaceIdentity, ChannelActiveTurn>>>;

#[cfg(feature = "channels")]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ChannelRuntimeOwnerKey {
    workspace_id: String,
    workspace_generation: String,
    runtime_state_id: String,
}

#[cfg(feature = "channels")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelRetirementPhase {
    Active,
    RetirePending,
    GcPending,
}

#[cfg(feature = "channels")]
#[derive(Clone, Debug)]
struct ChannelRuntimeObligation {
    key: ChannelRuntimeOwnerKey,
    product_conversation_id: String,
    incarnation_id: String,
    phase: ChannelRetirementPhase,
}

#[cfg(feature = "channels")]
type ChannelSessionRetirementGate =
    Arc<std::sync::Mutex<BTreeMap<ChannelRuntimeOwnerKey, ChannelRuntimeObligation>>>;

#[cfg(feature = "channels")]
#[derive(Default)]
struct ChannelSessionLifecycleRecord {
    current_incarnation_id: Option<String>,
    pending_ended_incarnation_id: Option<String>,
    retirement_gate: ChannelSessionRetirementGate,
}

#[derive(Clone)]
struct ChannelPumpSettlement {
    failures: Vec<String>,
}

#[derive(Default)]
struct ChannelInputPumpTasks {
    shutting_down: bool,
    // Original registry stays borrowed by the drain producer. Its panic must
    // not drop/abort the remaining original JoinSet.
    tasks: Arc<std::sync::Mutex<tokio::task::JoinSet<Result<(), String>>>>,
    joined_failures: Arc<std::sync::Mutex<Vec<String>>>,
    physical_receipt: Arc<std::sync::Mutex<Option<Result<ChannelPumpSettlement, String>>>>,
    settlement: Option<
        futures::future::Shared<
            futures::future::BoxFuture<'static, Result<ChannelPumpSettlement, String>>,
        >,
    >,
}

#[cfg(feature = "channels")]
#[derive(Default)]
struct ChannelRecoveryClaims {
    transport_epoch: Option<u64>,
    identities: HashSet<crate::conversation_input::ConversationInputIdentity>,
}

#[cfg(feature = "channels")]
#[derive(Default)]
pub(crate) struct ChannelSessionCoordinator {
    ingress_service_cancel: std::sync::Mutex<Option<tokio_util::sync::CancellationToken>>,
    active_turns: ChannelActiveTurnMap,
    lifecycle: std::sync::Mutex<HashMap<ChannelSurfaceIdentity, ChannelSessionLifecycleRecord>>,
    input_pumps: std::sync::Mutex<
        HashMap<
            ChannelSurfaceIdentity,
            Arc<
                input_pump::ChannelInputPumpSlot<
                    crate::conversation_input::ConversationInputIdentity,
                >,
            >,
        >,
    >,
    input_pump_tasks: std::sync::Mutex<ChannelInputPumpTasks>,
    // Wake handles retained from the original durable handler. They are only
    // a capability to re-enter the handler's own slot; they own no queue,
    // phase or settlement.
    session_wakes: std::sync::Mutex<HashMap<ChannelSurfaceIdentity, Arc<ChannelSessionWake>>>,
    recovery_claims: Arc<std::sync::Mutex<ChannelRecoveryClaims>>,
    lifecycle_retention:
        std::sync::Mutex<std::sync::Weak<crate::runtime::ApplicationLifecycleRetention>>,
}

#[cfg(feature = "channels")]
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChannelSessionRetirementError {
    Cancelled,
    Failed(String),
}

#[cfg(feature = "channels")]
impl std::fmt::Display for ChannelSessionRetirementError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("channel session retirement cancelled"),
            Self::Failed(error) => write!(formatter, "channel session retirement failed: {error}"),
        }
    }
}

#[cfg(feature = "channels")]
impl std::error::Error for ChannelSessionRetirementError {}

#[cfg(feature = "channels")]
struct ChannelActiveTurnOwner {
    active_turns: ChannelActiveTurnMap,
    surface_id: ChannelSurfaceIdentity,
    turn_id: String,
}

#[cfg(feature = "channels")]
struct ChannelStreamDropGuard(echo_agent::agent::CancellationToken);

#[cfg(feature = "channels")]
impl Drop for ChannelStreamDropGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// IM channel 消息处理器：每次接纳固定原 scoped runtime，再取/复用 per-sender agent。
///
/// IM channels drive chat through the shared foreground driver. Weixin pins
/// its stable global generation at transport start; explicit embeddings may
/// bind a different original runtime. GUI focus never chooses this context.
/// Whether a complex run is warranted is decided by the agent itself, not
/// pre-judged here.
#[cfg(feature = "channels")]
pub struct AppChannelMessageHandler {
    /// 传输启动时一次注入的接纳上下文（原 11 个注入字段收敛于此）。
    admission: ChannelAdmissionContext,
    service_cancel: std::sync::Mutex<Option<tokio_util::sync::CancellationToken>>,
    hitl: Arc<ChannelHumanLoopProvider>,
    session_instance: echo_agent::channels::ChannelSessionInstance,
    session_coordinator: Arc<ChannelSessionCoordinator>,
    initialization_error: Option<String>,
    incarnation_fault: Arc<std::sync::Mutex<Option<String>>>,
    active_turns: ChannelActiveTurnMap,
    input_pump:
        Arc<input_pump::ChannelInputPumpSlot<crate::conversation_input::ConversationInputIdentity>>,
    pending_retirement: ChannelSessionRetirementGate,
}

#[cfg(feature = "channels")]
struct ChannelInputPumpItem {
    agent_conversation_id: String,
    cache_id: String,
    projection: crate::conversation_input::ConversationInputProjection,
    attempt: crate::conversation_input::ConversationInputAttempt,
    runtime: crate::state::ScopedChatRuntime,
    lease: std::sync::Mutex<Option<crate::foreground_turn::ForegroundTurnLease>>,
}

#[cfg(feature = "channels")]
struct ChannelRuntimeRetirementContext {
    app_state: Arc<crate::state::AppState>,
    foreground_turns: ForegroundTurnControl,
    active_turns: ChannelActiveTurnMap,
    pending_retirement: ChannelSessionRetirementGate,
}

#[cfg(feature = "channels")]
struct ChannelInputPumpAdapter {
    coordinator: std::sync::Weak<ChannelSessionCoordinator>,
    retirement: Option<Arc<ChannelRuntimeRetirementContext>>,
    weixin_identity: Option<(String, String)>,
    session_instance: Option<echo_agent::channels::ChannelSessionInstance>,
    reply_slot: Option<
        Arc<input_pump::ChannelInputPumpSlot<crate::conversation_input::ConversationInputIdentity>>,
    >,
    service_cancel: tokio_util::sync::CancellationToken,
    weixin_delivery: Option<echo_agent::channels::weixin::WeixinDeliveryHandle>,
    bound_control_runtime: Option<crate::state::ScopedChatRuntime>,
    active_turns: ChannelActiveTurnMap,
    surface_id: ChannelSurfaceIdentity,
    app_state: Arc<crate::state::AppState>,
    foreground_turns: ForegroundTurnControl,
    address: crate::conversation_input::ConversationInputAddress,
    agent_conversation_id: String,
    cache_id: String,
    hitl: Arc<ChannelHumanLoopProvider>,
    gui_hitl_factory: Option<crate::hitl::ChannelGuiHitlFactorySlot>,
}

/// Current local storage plus its immutable namespace. Scanning this capability
/// does not require a project connection, primary Agent, pool, MCP or Review.
#[cfg(feature = "channels")]
#[derive(Clone)]
struct ChannelInputScope {
    workspace_id: String,
    workspace_generation: String,
    log: Arc<crate::chat_event_log::ChatEventLog>,
}

#[cfg(feature = "channels")]
impl ChannelInputScope {
    fn captured(runtime: &crate::state::ScopedChatRuntime) -> Self {
        Self {
            workspace_id: runtime.execution_scope().workspace_id().into(),
            workspace_generation: runtime.workspace_host_generation().into(),
            log: runtime.chat_events(),
        }
    }
    fn chat_events(&self) -> Arc<crate::chat_event_log::ChatEventLog> {
        self.log.clone()
    }
    fn conversation_inputs(&self) -> crate::conversation_input::ConversationInputService {
        crate::conversation_input::ConversationInputService::for_workspace(
            self.log.clone(),
            self.workspace_id.clone(),
        )
    }
}

/// Everything the original handler needs to re-enter its own pump slot.
/// Cloning these handles does not create an owner, queue or settlement path.
#[cfg(feature = "channels")]
#[derive(Clone)]
struct ChannelPumpWiring {
    retirement: Option<Arc<ChannelRuntimeRetirementContext>>,
    weixin_identity: Option<(String, String)>,
    session_instance: Option<echo_agent::channels::ChannelSessionInstance>,
    reply_slot: Option<
        Arc<input_pump::ChannelInputPumpSlot<crate::conversation_input::ConversationInputIdentity>>,
    >,
    service_cancel: tokio_util::sync::CancellationToken,
    weixin_delivery: Option<echo_agent::channels::weixin::WeixinDeliveryHandle>,
    bound_control_runtime: Option<crate::state::ScopedChatRuntime>,
    active_turns: ChannelActiveTurnMap,
    surface_id: ChannelSurfaceIdentity,
    // Weak: the coordinator retains this wake, so a strong handle would make
    // the registry's own type recursive.
    coordinator: std::sync::Weak<ChannelSessionCoordinator>,
    // Weak for the same reason: AppState reaches this registry through the
    // channel runtime, so a strong handle would recurse its Sync evaluation.
    app_state: std::sync::Weak<crate::state::AppState>,
    foreground_turns: ForegroundTurnControl,
    hitl: Arc<ChannelHumanLoopProvider>,
    gui_hitl_factory: Option<crate::hitl::ChannelGuiHitlFactorySlot>,
}

/// The original durable handler's retained wake capability. It lets a user
/// action re-enter the same slot after the queue stops being blocked; it does
/// not own scheduling, retry or recovery state.
#[cfg(feature = "channels")]
struct ChannelSessionWake {
    wiring: ChannelPumpWiring,
}

#[cfg(feature = "channels")]
enum ChannelLiveInputRoute {
    Routed,
    WeixinAcceptedPending,
    PumpPending(Box<input_pump::ChannelInputReplyRoute>),
}

#[cfg(feature = "channels")]
#[allow(clippy::large_enum_variant)]
enum ChannelExtensionInput {
    Request(crate::extension_commands::ExtensionCommandRequest),
    ParseFailure {
        kind: crate::extension_commands::ExtensionKind,
        identity: crate::extension_commands::ExtensionCommandIdentity,
        error: String,
    },
}

#[cfg(feature = "channels")]
enum ChannelHandlerResponse<'a> {
    Immediate {
        correlation: input_pump::ChannelReplyCorrelation,
        text: String,
    },
    Stream(
        futures::stream::BoxStream<
            'a,
            echo_agent::error::Result<echo_agent::channels::OutboundMessage>,
        >,
    ),
}

#[cfg(feature = "channels")]
impl<'a> ChannelHandlerResponse<'a> {
    fn into_stream(
        self,
    ) -> futures::stream::BoxStream<
        'a,
        echo_agent::error::Result<echo_agent::channels::OutboundMessage>,
    > {
        use futures::StreamExt;
        match self {
            Self::Stream(stream) => stream,
            Self::Immediate { correlation, text } => channel_outbound_transport(
                futures::stream::once(async move { Ok(ChannelOutboundDraft::ordinary(text)) })
                    .boxed(),
                correlation.channel_id,
                correlation.to,
                correlation.chat_type,
                None,
            ),
        }
    }
}

#[cfg(feature = "channels")]
type ChannelDispatchIdentity = (String, String, String, ChannelSurfaceIdentity, String);

#[cfg(feature = "channels")]
struct ChannelManagementResponse {
    message: String,
    terminal: crate::chat_driver::TurnOutcome,
    effect: ControlEffectOutcome,
}

/// Persist channel attachments and construct the canonical turn on the bounded
/// product-data I/O pool. The exact workspace receipt remains owned by the
/// blocking closure, while the foreground supervisor owns this future after
/// admission, so surface cancellation cannot detach a half-written turn.
#[cfg(feature = "channels")]
struct ChannelTurnPreparation {
    attachments: Vec<crate::types::AttachmentData>,
    uploads_dir: std::path::PathBuf,
    user_input_spill_dir: std::path::PathBuf,
    text: String,
    conversation_id: String,
    turn_id: String,
    runtime_authored: bool,
    workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt,
}

#[cfg(feature = "channels")]
#[cfg(test)]
const FLUSH_THRESHOLD: usize = 80;

#[cfg(all(test, feature = "channels"))]
fn test_channel_stores(
    root: &std::path::Path,
) -> anyhow::Result<(
    Arc<dyn echo_agent::memory::ConversationStore>,
    Arc<dyn echo_agent::state::RuntimeStateStore>,
)> {
    let base = root.join("sqlite-runtime");
    Ok((
        crate::infra::create_conversation_store_in(&base)?,
        crate::infra::create_runtime_state_store_in(&base)?,
    ))
}

/// 06c batch-03：`channel_session_config` 回到 root。`management::session_for_channel`
/// 的生产路径与 `management::tests`、`original_composition_tests` 共用这一旧路径；
/// 保持原 `#[cfg(feature = "channels")]`（非 `cfg(test)`，生产 lib 也会引用）。
#[cfg(feature = "channels")]
pub(super) fn channel_session_config(timeout_minutes: u64) -> echo_agent::channels::SessionConfig {
    echo_agent::channels::SessionConfig::default()
        .with_timeout_minutes(timeout_minutes)
        .with_reset_keywords(Vec::new())
        .with_command_prefix(None)
        .with_reset_commands(Vec::new())
}
