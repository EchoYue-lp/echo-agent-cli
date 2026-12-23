//! Tauri IPC commands for chat streaming.
//!
//! Uses `app.emit()` to stream the application-owned canonical chat envelope
//! to the frontend, replacing the WebSocket transport from the Axum server.

use crate::tauri::error::IpcError;
use crate::tauri::state::TauriState;
use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
use echo_agent_app_core::api::chat_driver::ChatDriverEvent;
use echo_agent_app_core::api::chat_driver::ChatSink;
use echo_agent_app_core::api::chat_event_log::{
    ChatEventEnvelope, ChatEventLog, ChatSurface, HitlRequestAdmission, HitlRequestReceipt,
    bind_surface_chat_sink,
};
use echo_agent_app_core::api::conversation_input::{
    ConversationInputAddress, ConversationInputAttempt, ConversationInputIdentity,
    ConversationInputOutcome, ConversationInputPhase, ConversationInputProjection,
    ConversationInputReceipt, ConversationInputSource, TaskMode, stable_scoped_input_id,
};
use echo_agent_app_core::api::hitl::{
    HitlOutcomeGuard, HitlRequestIdentity, HitlRequestKind, HitlRequestOutcome, HitlRequestScope,
    HitlScopeResolver, ObservedHumanLoopResult, PairedHumanLoopProvider, PairedHumanLoopRequest,
    pair_request,
};
#[cfg(test)]
use echo_agent_app_core::api::subagent_event_projection::JournaledExecutionProjector;
#[cfg(test)]
use echo_agent_app_core::api::tasks::task_runtime::executor::ExecEvent;
#[cfg(test)]
use echo_agent_app_core::api::tool_execution::ToolExecutionRepository;
use echo_agent_app_core::api::tool_execution::ToolExecutionSummary;
#[cfg(test)]
use echo_agent_app_core::api::tool_execution_projection::ToolExecutionProjector;
use echo_agent_app_core::api::tool_execution_projection::{
    ToolExecutionProjectionKind, ToolExecutionProjectionUpdate,
};
use futures::future::BoxFuture;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, MutexGuard as StdMutexGuard};
use tauri::Emitter;
use tokio::sync::oneshot;
use uuid::Uuid;

fn canonical_chat_wire(envelope: &ChatEventEnvelope) -> serde_json::Result<serde_json::Value> {
    let mut wire = serde_json::to_value(envelope)?;
    if let Some(generation) = &envelope.journal_generation
        && let Some(object) = wire.as_object_mut()
    {
        object.insert(
            "journal_generation".into(),
            serde_json::Value::String(generation.clone()),
        );
    }
    Ok(wire)
}

pub(crate) fn emit_chat_envelope(app: &tauri::AppHandle, envelope: &ChatEventEnvelope) -> bool {
    // This is a backend durability fact, not a user conversation event.
    if matches!(
        &envelope.payload,
        ChatDriverEvent::WeixinControlDelivery(_) | ChatDriverEvent::ChannelDelivery(_)
    ) {
        return true;
    }
    let wire = match canonical_chat_wire(envelope) {
        Ok(wire) => wire,
        Err(error) => {
            tracing::warn!(%error, "failed to encode canonical chat event");
            return false;
        }
    };
    if let Err(error) = app.emit("chat://event", &wire) {
        tracing::warn!(%error, "failed to emit canonical chat journal event");
        return false;
    }
    true
}

fn conversation_input_address(
    workspace_id: &str,
    conversation_id: &str,
) -> ConversationInputAddress {
    ConversationInputAddress {
        workspace_id: workspace_id.to_string(),
        conversation_id: conversation_id.to_string(),
    }
}

/// Serialize the already-admitted original input; admission and driving remain
/// with the shared foreground runtime. The headless wire consumer uses this
/// same production response after a real dispatch, without an AppHandle.
pub(crate) fn started_gui_chat_response(
    started_input: &ConversationInputProjection,
    message_key: &str,
) -> serde_json::Value {
    serde_json::json!({
        "kind": "started",
        "success": true,
        "workspace_id": started_input.receipt.identity.address.workspace_id,
        "conversation_id": started_input.receipt.identity.address.conversation_id,
        "input_id": started_input.receipt.identity.input_id,
        "message_key": message_key,
        "root_turn_id": message_key,
        "active_turn_id": message_key,
    })
}

fn conversation_input_attempt(
    projection: &ConversationInputProjection,
) -> Result<ConversationInputAttempt, IpcError> {
    let receipt = &projection.receipt;
    let attempt = projection.active_attempt.clone().ok_or_else(|| {
        IpcError::Internal("conversation input active attempt is missing".to_string())
    })?;
    if attempt.identity != receipt.identity
        || receipt.attempt != Some(attempt.attempt)
        || receipt.attempt_id.as_deref() != Some(attempt.attempt_id.as_str())
        || receipt.turn_id.as_deref() != Some(attempt.turn_id.as_str())
    {
        return Err(IpcError::Internal(
            "conversation input active attempt does not match its receipt".to_string(),
        ));
    }
    Ok(attempt)
}

fn emit_conversation_input_lifecycle_after(
    app: &tauri::AppHandle,
    log: &ChatEventLog,
    address: &ConversationInputAddress,
    after_cursor: u64,
) -> Result<(), IpcError> {
    let replay = log
        .replay(
            &address.workspace_id,
            Some(&address.conversation_id),
            &address.conversation_id,
            after_cursor,
        )
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let mut failed = 0usize;
    for envelope in replay.events {
        if matches!(&envelope.payload, ChatDriverEvent::InputLifecycle(_))
            && !emit_chat_envelope(app, &envelope)
        {
            failed = failed.saturating_add(1);
        }
    }
    if failed == 0 {
        Ok(())
    } else {
        Err(IpcError::Internal(format!(
            "failed to emit {failed} durable conversation input event(s)"
        )))
    }
}

fn record_gui_transport_debt(operation: &'static str, error: impl std::fmt::Display) {
    tracing::error!(%error, operation, "GUI transport debt recorded after durable commit");
}

fn emit_gui_turn_status(sink: &Arc<dyn ChatSink>, status: &str) -> bool {
    let delivered = sink.on_event(ChatDriverEvent::TurnStatus {
        status: status.to_string(),
    });
    if !delivered {
        record_gui_transport_debt("turn_status", format!("failed to emit {status}"));
    }
    delivered
}

async fn settle_gui_input_attempt(
    service: &echo_agent_app_core::api::conversation_input::ConversationInputService,
    attempt: &ConversationInputAttempt,
    outcome: &echo_agent_app_core::api::chat_driver::TurnOutcome,
) -> Result<u64, String> {
    let receipt = service
        .settle_attempt(attempt, outcome)
        .await
        .map_err(|error| error.to_string())?;
    Ok(receipt.queue_revision.saturating_sub(1))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendChatMessageRequest {
    workspace_id: String,
    message: String,
    #[serde(default)]
    domain_plugin: Option<String>,
    #[serde(default)]
    task_mode: Option<TaskMode>,
    conversation_id: Option<String>,
    message_key: Option<String>,
    attachments: Option<Vec<echo_agent_app_core::api::types::AttachmentData>>,
    input_identity: Option<ConversationInputIdentity>,
    expected_queue_revision: Option<u64>,
    #[serde(default)]
    terminal_duplicate_ok: bool,
    #[serde(default)]
    restore_transcript_before_turn: bool,
}

impl SendChatMessageRequest {
    pub(crate) fn side_initial(
        workspace_id: String,
        conversation_id: String,
        message_key: String,
        message: String,
    ) -> Self {
        Self {
            workspace_id,
            message,
            domain_plugin: None,
            task_mode: None,
            conversation_id: Some(conversation_id),
            message_key: Some(message_key),
            attachments: None,
            input_identity: None,
            expected_queue_revision: None,
            terminal_duplicate_ok: true,
            restore_transcript_before_turn: true,
        }
    }
}

pub(crate) struct ExecutionEventProjection<'a> {
    pub workspace_id: &'a str,
    pub conversation_id: &'a str,
    pub run_id: &'a str,
    pub kind: &'a str,
    pub event: &'a str,
    pub agent: &'a str,
    pub subagent_run_id: &'a str,
    pub payload: serde_json::Value,
}

/// Emit an event on the unified `execution://event` channel. `kind` is `run`,
/// `task`, or `subagent`.
///
/// `subagent_run_id` is the aggregation key the frontend store uses to group a
/// Subagent's events into one card. It is the concrete execution id
/// (for formal PlanTasks, `{run_id}:{task_id}:{plan_revision}:{attempt}`), never the
/// stable PlanTask id. For non-Subagent events pass `""`; this function only
/// attaches the field for `kind == "subagent"`.
pub(crate) fn emit_execution_event(
    app: &tauri::AppHandle,
    projection: ExecutionEventProjection<'_>,
) {
    let mut map = serde_json::Map::new();
    map.insert("workspace_id".into(), projection.workspace_id.into());
    map.insert("conversation_id".into(), projection.conversation_id.into());
    map.insert("kind".into(), projection.kind.into());
    if projection.kind == "subagent" {
        // Fall back to "main" only when a caller genuinely has no task_id
        // (shouldn't happen for kind="subagent", but guards against empty string).
        let id = if projection.subagent_run_id.is_empty() {
            "main"
        } else {
            projection.subagent_run_id
        };
        map.insert("subagent_run_id".into(), id.into());
        map.insert("agent".into(), projection.agent.into());
    }
    map.insert("run_id".into(), projection.run_id.into());
    map.insert("event".into(), projection.event.into());
    if let serde_json::Value::Object(fields) = projection.payload {
        for (k, v) in fields {
            map.insert(k, v);
        }
    }
    let _ = app.emit("execution://event", serde_json::Value::Object(map));
}

pub(crate) fn emit_tool_execution_summary(
    app: &tauri::AppHandle,
    event: &str,
    agent: &str,
    summary: &ToolExecutionSummary,
) -> bool {
    let payload = match serde_json::to_value(summary) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!(%error, "failed to serialize tool execution summary");
            return false;
        }
    };
    emit_execution_event(
        app,
        ExecutionEventProjection {
            workspace_id: &summary.workspace_id,
            conversation_id: summary.conversation_id.as_deref().unwrap_or(""),
            run_id: summary.run_id.as_deref().unwrap_or(""),
            kind: "tool",
            event,
            agent,
            subagent_run_id: "",
            payload,
        },
    );
    true
}

/// Global pending map for approval/input responses.
#[allow(clippy::type_complexity)]
static PENDING_RESPONSES: LazyLock<Arc<StdMutex<HashMap<String, PendingRequest>>>> =
    LazyLock::new(|| Arc::new(StdMutex::new(HashMap::new())));

struct PendingRequest {
    expires_at: tokio::time::Instant,
    message_key: String,
    identity: HitlRequestIdentity,
    selection_options: Option<Vec<String>>,
    authority: Option<(Arc<ChatEventLog>, HitlRequestReceipt)>,
    execution: Option<echo_agent_app_core::api::hitl::InvocationHitlReceipt>,
    tx: oneshot::Sender<PendingResponse>,
}

#[derive(Debug)]
enum PendingResponse {
    Approval {
        approved: bool,
        reason: Option<String>,
        scope: Option<String>,
    },
    Input {
        text: String,
    },
    Selection {
        selection: String,
        instructions: Option<String>,
    },
    Cancelled {
        reason: String,
    },
}

/// Removes a pending GUI request synchronously if its provider future is
/// dropped before a response or timeout consumes the entry.
struct PendingResponseReservation {
    pending: Arc<StdMutex<HashMap<String, PendingRequest>>>,
    response_target: String,
    identity: HitlRequestIdentity,
    sink: Option<Arc<dyn ChatSink>>,
}

impl PendingResponseReservation {
    fn insert(
        pending: Arc<StdMutex<HashMap<String, PendingRequest>>>,
        response_target: String,
        request: PendingRequest,
        sink: Option<Arc<dyn ChatSink>>,
    ) -> Self {
        let identity = request.identity.clone();
        lock_std(&pending, "pending GUI HITL responses").insert(response_target.clone(), request);
        Self {
            pending,
            response_target,
            identity,
            sink,
        }
    }
}

impl Drop for PendingResponseReservation {
    fn drop(&mut self) {
        let request =
            lock_std(&self.pending, "pending GUI HITL responses").remove(&self.response_target);
        if let Some(request) = request {
            let _ = request.tx.send(PendingResponse::Cancelled {
                reason: "HITL request owner was cancelled".to_string(),
            });
        }
        if let Some(sink) = self.sink.as_ref() {
            let _ = sink.on_event(ChatDriverEvent::HitlRequestReleased {
                identity: self.identity.clone(),
                outcome: None,
            });
        }
    }
}

pub(crate) async fn cancel_pending_hitl(
    workspace_id: &str,
    conversation_id: &str,
    message_key: Option<&str>,
    reason: &str,
) -> usize {
    let mut pending = lock_std(&PENDING_RESPONSES, "pending GUI HITL responses");
    let request_ids = pending
        .iter()
        .filter(|(_, request)| {
            request.identity.scope.workspace_id.as_deref() == Some(workspace_id)
                && request.identity.scope.conversation_id.as_deref() == Some(conversation_id)
                && message_key.is_none_or(|key| request.message_key == key)
        })
        .map(|(request_id, _)| request_id.clone())
        .collect::<Vec<_>>();
    let mut cancelled = 0usize;
    for request_id in request_ids {
        let Some(request) = pending.remove(&request_id) else {
            continue;
        };
        let _ = request.tx.send(PendingResponse::Cancelled {
            reason: reason.to_string(),
        });
        cancelled = cancelled.saturating_add(1);
        tracing::debug!(%request_id, "cancelled pending HITL request");
    }
    cancelled
}

fn deliver_hitl_request(
    waiting_status: &str,
    request: ChatDriverEvent,
    sink: &Arc<dyn ChatSink>,
    fail_turn_on_delivery_error: bool,
) -> echo_agent::error::Result<()> {
    let status_delivered = sink.on_event(ChatDriverEvent::TurnStatus {
        status: waiting_status.to_string(),
    });
    let request_delivered = status_delivered && sink.on_event(request);
    if request_delivered {
        Ok(())
    } else {
        // A paired GUI observer cannot terminate the channel's canonical turn:
        // its original IM provider may still deliver the effective human answer.
        if fail_turn_on_delivery_error {
            let _ = sink.on_event(ChatDriverEvent::TurnStatus {
                status: "failed".to_string(),
            });
        }
        Err(echo_agent::error::ReactError::Other(
            "GUI human-loop request could not reach the durable surface".to_string(),
        ))
    }
}

/// Tauri-based HumanLoopProvider — emits approval/input requests via Tauri events
/// and awaits responses through the shared PENDING_RESPONSES map.
pub(crate) struct TauriHumanLoopHandler {
    sink: Arc<dyn ChatSink>,
    pending: Arc<StdMutex<HashMap<String, PendingRequest>>>,
    message_key: String,
    scope: HitlRequestScope,
    scope_resolver: Option<HitlScopeResolver>,
    journal: Option<Arc<ChatEventLog>>,
    request_receipts: StdMutex<HashMap<String, HitlRequestReceipt>>,
}

/// A live desktop only observes the already paired original channel request.
/// Weak host/state links avoid a channel-manager -> AppHandle -> TauriState cycle.
pub(crate) fn channel_gui_hitl_factory(
    app: std::sync::Weak<tauri::AppHandle>,
    _state: std::sync::Weak<echo_agent_app_core::api::state::AppState>,
) -> echo_agent_app_core::api::hitl::ChannelGuiHitlFactory {
    Arc::new(move |scope, resolver, runtime| {
        let unavailable = || {
            echo_agent::error::ReactError::Other(
                "Original desktop HITL observer unavailable".to_string(),
            )
        };
        let app = app.upgrade().ok_or_else(unavailable)?;
        let runtime = runtime.ok_or_else(unavailable)?;
        let workspace = scope.workspace_id.clone().ok_or_else(unavailable)?;
        let conversation = scope.conversation_id.clone().ok_or_else(unavailable)?;
        let root = scope.root_turn_id.clone().ok_or_else(unavailable)?;
        if runtime.workspace_id() != workspace
            || scope.host_generation.as_deref() != Some(runtime.workspace_generation())
        {
            return Err(unavailable());
        }
        let sink = tauri_chat_sink(
            app.as_ref().clone(),
            workspace,
            root.clone(),
            Some(conversation),
            runtime.tool_executions(),
            runtime.chat_events(),
            None,
        );
        Ok(Arc::new(
            TauriHumanLoopHandler::new(sink, root, scope)
                .with_journal(runtime.chat_events())
                .with_scope_resolver(resolver),
        ))
    })
}

/// 每个GUI入口捕获自己的观察factory和原runtime；后台子调用不重新找焦点。
pub(crate) fn invocation_routed_gui_provider(
    app: &tauri::AppHandle,
    state: &Arc<echo_agent_app_core::api::state::AppState>,
    runtime: &echo_agent_app_core::api::state::ScopedChatRuntime,
    original: Arc<dyn HumanLoopProvider>,
) -> Arc<dyn HumanLoopProvider> {
    let app_owner = Arc::new(app.clone());
    let factory = channel_gui_hitl_factory(Arc::downgrade(&app_owner), Arc::downgrade(state));
    let retained_factory: echo_agent_app_core::api::hitl::ChannelGuiHitlFactory =
        Arc::new(move |scope, resolver, runtime| {
            let _original_window = &app_owner;
            factory(scope, resolver, runtime)
        });
    echo_agent_app_core::api::hitl::invocation_routed_provider(
        original,
        retained_factory,
        echo_agent_app_core::api::hitl::ChannelHitlContext::from_runtime(runtime),
    )
}

pub(crate) fn gui_hitl_scope_resolver(
    state: &Arc<echo_agent_app_core::api::state::AppState>,
    scope: HitlRequestScope,
) -> HitlScopeResolver {
    let observer = state.session.foreground_turns.downgrade();
    Arc::new(move || {
        scope.for_foreground_observer(
            &observer,
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
        )
    })
}

impl TauriHumanLoopHandler {
    pub(crate) fn new(
        sink: Arc<dyn ChatSink>,
        message_key: String,
        scope: HitlRequestScope,
    ) -> Self {
        Self {
            sink,
            pending: PENDING_RESPONSES.clone(),
            message_key,
            scope,
            scope_resolver: None,
            journal: None,
            request_receipts: StdMutex::new(HashMap::new()),
        }
    }
    pub(crate) fn with_journal(mut self, journal: Arc<ChatEventLog>) -> Self {
        self.journal = Some(journal);
        self
    }
    pub(crate) fn with_scope_resolver(mut self, resolver: HitlScopeResolver) -> Self {
        self.scope_resolver = Some(resolver);
        self
    }
    fn request_scope(&self) -> echo_agent::error::Result<HitlRequestScope> {
        let scope = match self.scope_resolver.as_ref() {
            Some(resolve) => resolve()?,
            None => self.scope.clone(),
        };
        echo_agent_app_core::api::hitl::invocation_request_scope(scope)
    }
}

impl HumanLoopProvider for TauriHumanLoopHandler {
    fn request(
        &self,
        request: HumanLoopRequest,
    ) -> BoxFuture<'_, echo_agent::error::Result<HumanLoopResponse>> {
        Box::pin(async move {
            let paired = pair_request(request, self.request_scope()?)?;
            let mut outcome =
                HitlOutcomeGuard::new(paired.identity.clone(), |identity, outcome| {
                    self.observe_outcome(identity, outcome).map(|_| ())
                });
            let (response, result) = self
                .request_with_observation(paired, true)
                .await
                .into_parts();
            outcome.finish(result);
            response
        })
    }
}

impl PairedHumanLoopProvider for TauriHumanLoopHandler {
    fn request_paired(
        &self,
        paired: PairedHumanLoopRequest,
    ) -> BoxFuture<'_, echo_agent::error::Result<HumanLoopResponse>> {
        Box::pin(async move { self.request_observed(paired).await.into_parts().0 })
    }

    fn request_observed(
        &self,
        paired: PairedHumanLoopRequest,
    ) -> BoxFuture<'_, ObservedHumanLoopResult> {
        self.request_with_observation(paired, false)
    }

    fn observe_outcome(
        &self,
        identity: &HitlRequestIdentity,
        outcome: HitlRequestOutcome,
    ) -> echo_agent::error::Result<bool> {
        let mut expected = self.scope.clone();
        if self.scope_resolver.is_some() {
            // The resolver may advance the active turn. Settlement keeps the
            // exact pair admitted earlier, rather than consulting today's turn.
            expected.turn_id = None;
        }
        if !expected.accepts(&identity.scope) || !outcome.matches_kind(identity.kind) {
            return Err(echo_agent::error::ReactError::Other(
                "GUI HITL outcome scope mismatch".into(),
            ));
        }
        if let Some(journal) = self.journal.as_ref() {
            let receipt = {
                let mut receipts = lock_std(&self.request_receipts, "original GUI HITL receipts");
                if !receipts
                    .get(&identity.response_target)
                    .is_some_and(|receipt| &receipt.identity == identity)
                {
                    return Ok(false);
                }
                receipts.remove(&identity.response_target)
            };
            if let Some(receipt) = receipt {
                match journal.observe_hitl_outcome(&receipt, Some(outcome)) {
                    Ok(envelope) => {
                        let delivery = journal.deliver_projected_event_with_status(&envelope, &[]);
                        if delivery.had_live_sink && !delivery.all_succeeded {
                            tracing::warn!(request_id=%identity.request_id, "committed GUI HITL outcome delivery failed; original answer is unchanged");
                        }
                    }
                    Err(error) => tracing::warn!(%error, request_id=%identity.request_id,
                        "GUI HITL outcome persistence failed; original answer is unchanged"),
                }
            }
            return Ok(true);
        }
        // The existing sink journals before publishing to the view. A closed
        // observer must not change the already selected GUI/IM response.
        if !self.sink.on_event(ChatDriverEvent::HitlRequestReleased {
            identity: identity.clone(),
            outcome: Some(outcome),
        }) {
            tracing::warn!(request_id=%identity.request_id, "HITL outcome observation failed; original response is unchanged");
        }
        Ok(true)
    }
}

impl TauriHumanLoopHandler {
    fn publish_admitted_request(
        &self,
        admission: &HitlRequestAdmission,
    ) -> echo_agent::error::Result<()> {
        let journal = self.journal.as_ref().ok_or_else(|| {
            echo_agent::error::ReactError::Other("original GUI HITL journal is unavailable".into())
        })?;
        let delivery = journal.deliver_projected_event_with_status(&admission.envelope, &[]);
        if delivery.had_live_sink && delivery.all_succeeded {
            Ok(())
        } else {
            Err(echo_agent::error::ReactError::Other(
                "GUI human-loop request could not reach its original surface".into(),
            ))
        }
    }

    fn request_with_observation(
        &self,
        paired: PairedHumanLoopRequest,
        fail_turn_on_delivery_error: bool,
    ) -> BoxFuture<'_, ObservedHumanLoopResult> {
        let cancelled = Arc::new(AtomicBool::new(false));
        Box::pin(async move {
            let response = self
                .request_with_delivery(paired, fail_turn_on_delivery_error, cancelled.clone())
                .await;
            ObservedHumanLoopResult::new(response, cancelled.load(Ordering::Acquire))
        })
    }

    fn request_with_delivery(
        &self,
        paired: PairedHumanLoopRequest,
        fail_turn_on_delivery_error: bool,
        cancelled: Arc<AtomicBool>,
    ) -> BoxFuture<'_, echo_agent::error::Result<HumanLoopResponse>> {
        let (tx_response, rx_response) = oneshot::channel();
        let sink = self.sink.clone();
        let pending = self.pending.clone();
        let message_key = self.message_key.clone();

        Box::pin(async move {
            paired.validate()?;
            if !self.request_scope()?.accepts(&paired.identity.scope) {
                return Err(echo_agent::error::ReactError::Other(
                    "GUI HITL owner scope mismatch".to_string(),
                ));
            }
            let identity = paired.identity;
            let request_id = identity.request_id.clone();
            let response_target = identity.response_target.clone();
            let req = paired.request;
            let deadline = paired.deadline;
            if tokio::time::Instant::now() >= deadline {
                return Ok(HumanLoopResponse::Timeout);
            }
            let canonical = if let Some(journal) = self.journal.as_ref() {
                let status = match &req.kind {
                    echo_agent::human_loop::HumanLoopKind::Approval => "waiting_approval",
                    echo_agent::human_loop::HumanLoopKind::Input
                    | echo_agent::human_loop::HumanLoopKind::Selection => "waiting_input",
                };
                if !sink.on_event(ChatDriverEvent::TurnStatus {
                    status: status.into(),
                }) {
                    return Err(echo_agent::error::ReactError::Other(
                        "GUI human-loop status could not reach its original durable surface".into(),
                    ));
                }
                let admission = journal
                    .admit_hitl_request(&identity, &req)
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                lock_std(&self.request_receipts, "original GUI HITL receipts")
                    .insert(response_target.clone(), admission.receipt.clone());
                if tokio::time::Instant::now() >= deadline {
                    return Ok(HumanLoopResponse::Timeout);
                }
                Some(admission)
            } else {
                None
            };
            let authority = canonical.as_ref().and_then(|admission| {
                self.journal
                    .as_ref()
                    .map(|journal| (journal.clone(), admission.receipt.clone()))
            });
            tracing::debug!(
                request_id = %request_id,
                message_key = %message_key,
                "Tauri HITL request created"
            );

            match req.kind {
                echo_agent::human_loop::HumanLoopKind::Approval => {
                    let tool_name = req.tool_name.clone().unwrap_or_default();
                    let args = req.args.clone().unwrap_or(serde_json::Value::Null);
                    let event = ChatDriverEvent::ApprovalRequest {
                        request_id: request_id.clone(),
                        identity: Some(identity.clone()),
                        tool_name,
                        args,
                        prompt: req.prompt.clone(),
                    };
                    let _reservation = PendingResponseReservation::insert(
                        pending.clone(),
                        response_target.clone(),
                        PendingRequest {
                            expires_at: deadline,
                            message_key: message_key.clone(),
                            identity: identity.clone(),
                            selection_options: req.options.clone(),
                            authority: authority.clone(),
                            execution:
                                echo_agent_app_core::api::hitl::current_invocation_hitl_receipt(),
                            tx: tx_response,
                        },
                        Some(sink.clone()),
                    );
                    if let Some(admission) = canonical.as_ref() {
                        self.publish_admitted_request(admission)?;
                    } else {
                        deliver_hitl_request(
                            "waiting_approval",
                            event,
                            &sink,
                            fail_turn_on_delivery_error,
                        )?;
                    }

                    tokio::select! {
                        response = rx_response => {
                            if tokio::time::Instant::now() >= deadline { return Ok(HumanLoopResponse::Timeout); }
                            match response {
                                Ok(PendingResponse::Approval { approved, reason, scope }) => {
                                    if approved {
                                        match scope.as_deref() {
                                            Some("session_tool") => {
                                                Ok(HumanLoopResponse::ApprovedWithScope {
                                                    scope: echo_agent::human_loop::ApprovalScope::SessionTool,
                                                })
                                            }
                                            _ => Ok(HumanLoopResponse::Approved),
                                        }
                                    } else {
                                        Ok(HumanLoopResponse::Rejected { reason })
                                    }
                                }
                                Ok(PendingResponse::Cancelled { reason }) => {
                                    cancelled.store(true, Ordering::Release);
                                    Err(echo_agent::error::ReactError::Other(reason))
                                }
                                _ => Err(echo_agent::error::ReactError::Other("GUI HITL response unavailable".to_string())),
                            }
                        }
                        _ = tokio::time::sleep_until(deadline) => {
                            lock_std(&pending, "pending GUI HITL responses").remove(&response_target);
                            Ok(HumanLoopResponse::Timeout)
                        }
                    }
                }
                echo_agent::human_loop::HumanLoopKind::Input => {
                    let event = ChatDriverEvent::InputRequest {
                        request_id: request_id.clone(),
                        identity: Some(identity.clone()),
                        prompt: req.prompt.clone(),
                    };
                    let _reservation = PendingResponseReservation::insert(
                        pending.clone(),
                        response_target.clone(),
                        PendingRequest {
                            expires_at: deadline,
                            message_key: message_key.clone(),
                            identity: identity.clone(),
                            selection_options: req.options.clone(),
                            authority: authority.clone(),
                            execution:
                                echo_agent_app_core::api::hitl::current_invocation_hitl_receipt(),
                            tx: tx_response,
                        },
                        Some(sink.clone()),
                    );
                    if let Some(admission) = canonical.as_ref() {
                        self.publish_admitted_request(admission)?;
                    } else {
                        deliver_hitl_request(
                            "waiting_input",
                            event,
                            &sink,
                            fail_turn_on_delivery_error,
                        )?;
                    }

                    tokio::select! {
                        response = rx_response => {
                            if tokio::time::Instant::now() >= deadline { return Ok(HumanLoopResponse::Timeout); }
                            match response {
                                Ok(PendingResponse::Input { text }) => Ok(HumanLoopResponse::Text(text)),
                                Ok(PendingResponse::Cancelled { reason }) => {
                                    cancelled.store(true, Ordering::Release);
                                    Err(echo_agent::error::ReactError::Other(reason))
                                }
                                _ => Err(echo_agent::error::ReactError::Other("GUI HITL response unavailable".to_string())),
                            }
                        }
                        _ = tokio::time::sleep_until(deadline) => {
                            lock_std(&pending, "pending GUI HITL responses").remove(&response_target);
                            Ok(HumanLoopResponse::Timeout)
                        }
                    }
                }
                echo_agent::human_loop::HumanLoopKind::Selection => {
                    let event = ChatDriverEvent::SelectionRequest {
                        request_id: request_id.clone(),
                        identity: Some(identity.clone()),
                        prompt: req.prompt.clone(),
                        options: req.options.clone().unwrap_or_default(),
                        task_id: req.task_id.clone(),
                        context: req.context.clone(),
                        phase: req.phase.clone(),
                    };
                    let _reservation = PendingResponseReservation::insert(
                        pending.clone(),
                        response_target.clone(),
                        PendingRequest {
                            expires_at: deadline,
                            message_key: message_key.clone(),
                            identity: identity.clone(),
                            selection_options: req.options.clone(),
                            authority: authority.clone(),
                            execution:
                                echo_agent_app_core::api::hitl::current_invocation_hitl_receipt(),
                            tx: tx_response,
                        },
                        Some(sink.clone()),
                    );
                    if let Some(admission) = canonical.as_ref() {
                        self.publish_admitted_request(admission)?;
                    } else {
                        deliver_hitl_request(
                            "waiting_input",
                            event,
                            &sink,
                            fail_turn_on_delivery_error,
                        )?;
                    }

                    tokio::select! {
                        response = rx_response => {
                            if tokio::time::Instant::now() >= deadline { return Ok(HumanLoopResponse::Timeout); }
                            match response {
                                Ok(PendingResponse::Selection { selection, instructions }) => {
                                    Ok(HumanLoopResponse::Selection { selection, instructions })
                                }
                                Ok(PendingResponse::Cancelled { reason }) => {
                                    cancelled.store(true, Ordering::Release);
                                    Err(echo_agent::error::ReactError::Other(reason))
                                }
                                _ => Err(echo_agent::error::ReactError::Other("GUI HITL response unavailable".to_string())),
                            }
                        }
                        _ = tokio::time::sleep_until(deadline) => {
                            lock_std(&pending, "pending GUI HITL responses").remove(&response_target);
                            Ok(HumanLoopResponse::Timeout)
                        }
                    }
                }
            }
        })
    }
}

/// Send a chat message and stream agent events via Tauri events.
///
/// When `conversation_id` is provided and an agent pool is active,
/// the message is routed to a pool agent dedicated to that conversation.
/// This enables parallel multi-conversation execution.
#[tauri::command]
pub async fn send_chat_message(
    state: tauri::State<'_, TauriState>,
    app: tauri::AppHandle,
    request: SendChatMessageRequest,
) -> Result<serde_json::Value, IpcError> {
    send_chat_message_inner(state.inner(), app, request).await
}

pub(crate) async fn send_chat_message_inner(
    state: &TauriState,
    app: tauri::AppHandle,
    request: SendChatMessageRequest,
) -> Result<serde_json::Value, IpcError> {
    send_chat_message_inner_with_side_admission(state, app, request, None).await
}

pub(crate) async fn send_chat_message_inner_with_side_admission(
    state: &TauriState,
    app: tauri::AppHandle,
    request: SendChatMessageRequest,
    side_admission: Option<
        echo_agent_app_core::api::side_conversation::SideConversationLaunchAdmission,
    >,
) -> Result<serde_json::Value, IpcError> {
    let SendChatMessageRequest {
        workspace_id,
        message,
        domain_plugin,
        task_mode,
        conversation_id,
        message_key,
        attachments,
        input_identity,
        expected_queue_revision,
        terminal_duplicate_ok,
        restore_transcript_before_turn,
    } = request;
    let conversation_id = conversation_id
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| IpcError::Validation("conversation_id is required".to_string()))?;
    state
        .app_state
        .conversations()
        .prepare_side_conversation_model(&workspace_id, &conversation_id)
        .await
        .map_err(IpcError::Validation)?;
    let scoped_runtime = state
        .app_state
        .workspace_access()
        .chat_runtime_for_scope(&workspace_id)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let message_key = message_key.unwrap_or_else(|| Uuid::new_v4().to_string());
    let address = conversation_input_address(&workspace_id, &conversation_id);
    let input_service = scoped_runtime.conversation_inputs();
    let frontier_before = input_service
        .list(&address)
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let (input_identity, input_frontier) = if let Some(identity) = input_identity {
        if identity.address != address {
            return Err(IpcError::Validation(
                "queued input belongs to another conversation".to_string(),
            ));
        }
        let expected = expected_queue_revision.ok_or_else(|| {
            IpcError::Validation("expected_queue_revision is required".to_string())
        })?;
        if frontier_before.queue_revision != expected {
            return Ok(serde_json::json!({
                "kind": "queued",
                "workspace_id": workspace_id,
                "conversation_id": conversation_id,
                "input_id": identity.input_id,
            }));
        }
        (identity, frontier_before)
    } else {
        let input_id = stable_scoped_input_id(&address, ConversationInputSource::Gui, &message_key)
            .map_err(|error| IpcError::Validation(error.to_string()))?;
        let receipt = input_service
            .submit_with_mode(
                address.clone(),
                input_id,
                message,
                attachments.unwrap_or_default(),
                domain_plugin,
                task_mode,
            )
            .await
            .map_err(|error| IpcError::Validation(error.to_string()))?;
        if terminal_duplicate_ok
            && (receipt.phase == ConversationInputPhase::Cancelled
                || (receipt.phase == ConversationInputPhase::TurnSettled && receipt.drained))
        {
            let kind = match receipt.outcome {
                Some(ConversationInputOutcome::Completed) => "completed",
                Some(ConversationInputOutcome::Cancelled) => "cancelled",
                Some(ConversationInputOutcome::Failed | ConversationInputOutcome::Dropped)
                | None => "failed",
            };
            return Ok(serde_json::json!({
                "kind": kind,
                "success": kind == "completed",
                "workspace_id": workspace_id,
                "conversation_id": conversation_id,
                "input_id": receipt.identity.input_id,
                "message_key": message_key,
                "root_turn_id": receipt.turn_id.unwrap_or_else(|| message_key.clone()),
                "active_turn_id": null,
                "duplicate": true,
            }));
        }
        if let Err(error) = emit_conversation_input_lifecycle_after(
            &app,
            scoped_runtime.chat_events().as_ref(),
            &address,
            frontier_before.queue_revision,
        ) {
            record_gui_transport_debt("persisted_input_lifecycle", error);
        }
        let frontier = input_service
            .list(&address)
            .await
            .map_err(|error| IpcError::Internal(error.to_string()))?;
        (receipt.identity, frontier)
    };
    let queued_input = input_frontier
        .items
        .iter()
        .find(|item| item.receipt.identity == input_identity)
        .cloned()
        .ok_or_else(|| IpcError::Validation("queued input is no longer pending".to_string()))?;
    require_gui_owned_input(&queued_input.payload)?;
    let dispatch_queue_revision = input_frontier.queue_revision;
    // ── Persist attachments + build multimodal message (if any) ──────────
    // The frontend base64-encodes uploads; we write them to a per-workspace
    // uploads dir and rebuild a `Message` with the right ContentParts so the
    // LLM sees images/files via the unified PreparedUserTurn (instruction + input
    // resources). Attachments are persisted first, then converted to refs; the
    // turn's to_message() rebuilds the multimodal Message from disk (the refs
    // path), so the in-memory `build_message` helper is no longer used here.
    let saved_attachments = queued_input.payload.attachments.clone();
    let (attachment_refs, mut staged_attachment_batch): (
        Vec<echo_agent_app_core::api::attachments::AttachmentRef>,
        Option<echo_agent_app_core::api::attachments::StagedAttachmentBatch>,
    ) = if saved_attachments.is_empty() {
        (Vec::new(), None)
    } else {
        let uploads_dir = scoped_runtime.uploads_dir();
        let saved = echo_agent_app_core::api::attachments::save_attachments(
            &saved_attachments,
            &uploads_dir,
        )
        .map_err(|error| IpcError::Validation(format!("Failed to stage attachments: {error}")))?;
        // Build refs (path + name + mime) for binding to the run so plan-level
        // subagents can rebuild the multimodal message later, and so the
        // PreparedUserTurn can re-read them for inline delivery.
        let refs = saved
            .iter()
            .map(|(path, att)| {
                echo_agent_app_core::api::attachments::AttachmentRef::from_saved(path.clone(), att)
            })
            .collect();
        let batch =
            echo_agent_app_core::api::attachments::StagedAttachmentBatch::from_saved(&saved);
        (refs, Some(batch))
    };
    if !attachment_refs.is_empty() {
        tracing::info!(
            count = attachment_refs.len(),
            "send_chat_message: multimodal message with attachments"
        );
    }

    let renderer = tauri_chat_renderer(
        app.clone(),
        // Preview bounds cannot introduce a new canonical admission failure.
        echo_agent_app_core::api::chat_preview::ChatPreviewScope::capture(
            &scoped_runtime,
            conversation_id.clone(),
        )
        .ok(),
    );
    let sink = bind_scoped_gui_renderer(
        renderer.clone(),
        &scoped_runtime,
        message_key.clone(),
        Some(conversation_id.clone()),
    )
    .map_err(|error| IpcError::Validation(error.to_string()))?;

    // ── Interrupt detection ─────────────────────────────────────────────
    // If the same conversation already has an in-progress (Running/Paused)
    // run, do NOT start a new one. Instead, emit an InterruptPrompt event
    // so the GUI can ask the user what to do (resume / edit-and-resume /
    // abandon).
    let in_progress_run = if let Some(store) = scoped_runtime.task_runtime() {
        let conv_id = conversation_id.clone();
        echo_agent_app_core::api::tasks::task_runtime::TaskRuntimeOperation::new(store)
            .run_store("load GUI in-progress TaskRun", move |store| {
                store.find_in_progress_run_by_conversation(&conv_id)
            })
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    if let Some(existing) = in_progress_run
        && matches!(
            existing.status,
            echo_agent_app_core::api::tasks::task_runtime::TaskRunStatus::Running
                | echo_agent_app_core::api::tasks::task_runtime::TaskRunStatus::Paused
        )
    {
        let conv_id = existing.conversation_id.clone();
        if !sink.on_event(ChatDriverEvent::Interrupt {
            run_id: existing.run_id.clone(),
            goal: existing.goal.clone(),
            new_message: queued_input.payload.text.clone(),
        }) {
            return Err(IpcError::Internal(
                "failed to persist the interrupt prompt".to_string(),
            ));
        }
        return Ok(serde_json::json!({
            "kind": "task_run_conflict",
            "workspace_id": workspace_id,
            "conversation_id": conv_id,
            "run_id": existing.run_id,
            "run_status": existing.status.as_str(),
            "goal": existing.goal,
            "new_message": queued_input.payload.text,
            "message_key": message_key,
            "input_id": input_identity.input_id,
        }));
    }

    let active_turn_key = conversation_id.clone();
    let foreground_admission = match side_admission {
        Some(admission) => {
            state
                .app_state
                .conversations()
                .begin_side_conversation_gui_turn(admission, message_key.clone())
                .await
        }
        None => {
            scoped_runtime
                .begin_turn(
                    &state.app_state.session.foreground_turns,
                    echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
                    &active_turn_key,
                    message_key.clone(),
                )
                .await
        }
    };
    let foreground_lease = match foreground_admission {
        Ok(lease) => lease,
        Err(
            echo_agent_app_core::api::conversation_deletion::ConversationDeletionError::Foreground(
                echo_agent_app_core::api::foreground_turn::ForegroundTurnError::Busy { .. },
            ),
        ) => {
            return Ok(serde_json::json!({
                "kind": "queued",
                "workspace_id": workspace_id,
                "conversation_id": conversation_id,
                "input_id": input_identity.input_id,
            }));
        }
        Err(error) => return Err(IpcError::Validation(error.to_string())),
    };
    renderer.bind_preview(&foreground_lease);
    let cancel_token = foreground_lease.cancellation_token();

    // Foreground admission must precede pool admission. Retain the pool
    // receipt in the spawned turn until the shared driver and HITL reset have
    // both settled, so workspace publication cannot race an issued handle.
    let pool_execution = scoped_runtime
        .agent_for_turn(&conversation_id)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let agent_handle = pool_execution.agent();
    if restore_transcript_before_turn {
        let store = scoped_runtime
            .conversation_store()
            .ok_or_else(|| IpcError::Internal("Conversation store not available".to_string()))?;
        let runtime_state = scoped_runtime
            .runtime_state_store()
            .ok_or_else(|| IpcError::Internal("Runtime state store not available".to_string()))?;
        echo_agent_app_core::api::managed_conversation::resume_or_import(
            store.as_ref(),
            runtime_state.as_ref(),
            &agent_handle,
            &conversation_id,
        )
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    }

    // Ensure stable cache_user_id for KVCache isolation (DeepSeek requires this
    // for prompt cache reuse across requests; without it, cache hit rate drops
    // to <1% because every request is treated as from a different user).
    // Persisted to ~/.echo/cache_user_id — generated once, reused forever.
    {
        let cache_id = echo_agent_app_core::api::infra::load_or_create_cache_user_id();
        agent_handle
            .write_async(|a| {
                Box::pin(async move {
                    a.config_mut().set_cache_user_id(&cache_id);
                })
            })
            .await;
    }

    // Attach a Tauri HITL handler to this specific agent. This keeps concurrent
    // GUI conversations isolated instead of racing through the global dispatcher.
    let hitl_scope = HitlRequestScope {
        workspace_id: Some(workspace_id.clone()),
        host_generation: Some(
            scoped_runtime
                .workspace_io_receipt()
                .host_generation()
                .to_string(),
        ),
        conversation_id: Some(conversation_id.clone()),
        root_turn_id: Some(message_key.clone()),
        turn_id: Some(message_key.clone()),
        ..Default::default()
    };
    let hitl_handler: Arc<dyn HumanLoopProvider> = Arc::new(
        TauriHumanLoopHandler::new(sink.clone(), message_key.clone(), hitl_scope.clone())
            .with_journal(scoped_runtime.chat_events())
            .with_scope_resolver(gui_hitl_scope_resolver(&state.app_state, hitl_scope)),
    );
    let hitl_handler =
        invocation_routed_gui_provider(&app, &state.app_state, &scoped_runtime, hitl_handler);
    // Build the GUI sink and per-turn resources for the shared driver. The
    // primary Agent works directly or delegates while retaining this owner.
    let agent_handle_clone = agent_handle.clone();
    // Build the prepared turn (instruction + input resources, with long pastes
    // spilled to user-input artifacts). Replaces the old
    // (message, multimodal_message) pair handed to drive_chat.
    let spill_dir = scoped_runtime.user_input_spill_dir();
    let file_resolver = scoped_runtime
        .verified_application_file_resolver()
        .map_err(IpcError::Validation)?;
    let prepared_turn =
        match echo_agent_app_core::api::prepared_turn::PreparedUserTurn::build_with_resolver(
            echo_agent_app_core::api::prepared_turn::UserTurnInput {
                text: &queued_input.payload.text,
                attachments: &attachment_refs,
                spill_dir: &spill_dir,
                conversation_id: Some(&conversation_id),
                turn_id: Some(&message_key),
            },
            file_resolver.as_deref(),
        ) {
            Ok(turn) => turn,
            Err(e) => {
                tracing::warn!(error = %e, "failed to prepare user turn");
                let settlement_error = foreground_lease
                    .settle_after_observers(
                        echo_agent_app_core::api::chat_driver::TurnOutcome::Failed(
                            echo_agent::error::AgentFailure::message(
                                "prepared_turn",
                                e.to_string(),
                            ),
                        ),
                    )
                    .await
                    .err();
                let cleanup = staged_attachment_batch
                    .take()
                    .and_then(|batch| batch.rollback().err());
                let cleanup_suffix = settlement_error
                    .map(|error| format!("; foreground settlement failed: {error}"))
                    .into_iter()
                    .chain(
                        cleanup.map(|error| format!("; staged attachment cleanup failed: {error}")),
                    )
                    .collect::<String>();
                return Err(IpcError::Validation(format!(
                    "failed to prepare user turn: {e}{cleanup_suffix}"
                )));
            }
        };
    let res = std::sync::Arc::new(echo_agent_app_core::api::chat_resources::ChatResources {
        execution_scope: scoped_runtime.execution_scope().clone(),
        workspace_io_receipt: Some(scoped_runtime.workspace_io_receipt()),
        pool: scoped_runtime.pool(),
        store: scoped_runtime.task_runtime(),
        sink: sink.clone(),
        webhook_emitter: Some(state.app_state.webhook.emitter.clone()),
        conv_id: Some(active_turn_key.clone()),
        root_message_id: message_key.clone(),
        attachments: prepared_turn.inline_attachment_refs(),
        cancel: cancel_token.clone(),
        review_integration: scoped_runtime.review_integration(),
        memory_generation: None,
        human_loop_provider: Some(hitl_handler),
        notification_source: None,
    });
    let started_input = match input_service
        .dispatch_selected(input_identity, dispatch_queue_revision, message_key.clone())
        .await
    {
        Ok(started) => started,
        Err(error) => {
            let settlement_error = foreground_lease
                .settle_after_observers(
                    echo_agent_app_core::api::chat_driver::TurnOutcome::Cancelled,
                )
                .await
                .err();
            let prepared_cleanup = prepared_turn.cleanup_resources(&spill_dir).err();
            let staged_cleanup = staged_attachment_batch
                .take()
                .and_then(|batch| batch.rollback().err());
            let suffix = prepared_cleanup
                .map(|cleanup| format!("; prepared artifact cleanup failed: {cleanup}"))
                .into_iter()
                .chain(
                    staged_cleanup
                        .map(|cleanup| format!("; staged attachment cleanup failed: {cleanup}")),
                )
                .chain(
                    settlement_error
                        .map(|settlement| format!("; foreground settlement failed: {settlement}")),
                )
                .collect::<String>();
            return Err(IpcError::Validation(format!("{error}{suffix}")));
        }
    };
    if let Err(error) = emit_conversation_input_lifecycle_after(
        &app,
        scoped_runtime.chat_events().as_ref(),
        &address,
        dispatch_queue_revision,
    ) {
        record_gui_transport_debt("attempt_started_lifecycle", error);
    }
    let input_attempt = conversation_input_attempt(&started_input)?;
    let observer_service = input_service.clone();
    let observer_attempt = input_attempt.clone();
    let observer_address = address.clone();
    let observer_app = app.clone();
    let observer_log = scoped_runtime.chat_events();
    let observer_after_cursor = started_input.receipt.queue_revision;
    let input_observer: echo_agent_app_core::api::chat_driver::InputReceiptObserver =
        Arc::new(move |receipt| {
            let service = observer_service.clone();
            let attempt = observer_attempt.clone();
            let address = observer_address.clone();
            let app = observer_app.clone();
            let log = observer_log.clone();
            Box::pin(async move {
                let observed = service
                    .observe_turn_input_through_drain(attempt, receipt)
                    .await
                    .map_err(|error| error.to_string());
                if let Err(error) = emit_conversation_input_lifecycle_after(
                    &app,
                    log.as_ref(),
                    &address,
                    observer_after_cursor,
                ) {
                    record_gui_transport_debt("initial_input_lifecycle", error);
                }
                observed.map(|_| ())
            })
        });
    let run_binding = queued_input.payload.domain_plugin.clone().map(|plugin| {
        use echo_agent_app_core::api::tasks::task_runtime::{
            RunTurnBinding, RunTurnOrigin, TurnVisibility,
        };
        RunTurnBinding {
            domain_plugin: Some(plugin),
            run_id: None,
            turn_id: message_key.clone(),
            root_message_id: message_key.clone(),
            origin: RunTurnOrigin::User,
            transcript_visibility: TurnVisibility::Visible,
            expected_resume: None,
        }
    });
    let (run_binding, input_source) = match state
        .app_state
        .conversations()
        .bind_initial_user_input(
            &scoped_runtime,
            echo_agent_app_core::api::conversation_input::ConversationInputSource::Gui,
            &started_input,
            run_binding,
        )
        .await
    {
        Ok(bound) => bound,
        Err(error) => {
            let mut failures = vec![error.clone()];
            if let Err(failure) = input_service
                .recovery_required(input_attempt.clone(), error.clone())
                .await
            {
                failures.push(failure.to_string());
            }
            if let Err(failure) = foreground_lease
                .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Failed(
                    echo_agent::error::AgentFailure::message("input_admission", error),
                ))
                .await
            {
                failures.push(failure.to_string());
            }
            if let Err(failure) = prepared_turn.cleanup_resources(&spill_dir) {
                failures.push(failure.to_string());
            }
            if let Some(batch) = staged_attachment_batch.take()
                && let Err(failure) = batch.rollback()
            {
                failures.push(failure);
            }
            return Err(IpcError::Validation(failures.join("; ")));
        }
    };
    // 固定原输入去向后才发布运行状态；TaskRuntime完整接受仍在原driver准入中。
    let _ = emit_gui_turn_status(&sink, "running");
    if let Some(batch) = staged_attachment_batch.take() {
        batch.commit();
    }
    let terminal_service = input_service.clone();
    let terminal_address = address.clone();
    let terminal_attempt = input_attempt;
    let durable_app = app.clone();
    let durable_log = scoped_runtime.chat_events();
    tokio::spawn(async move {
        let start = std::time::Instant::now();
        // The prepared turn carries instruction + inline resources (images /
        // files re-read from disk via refs). Background runs created by
        // create_complex_task pick up attachments via ChatResources.attachments
        // (already bound above).
        let held_execution = Arc::new(std::sync::Mutex::new(Some(pool_execution)));
        foreground_lease.retain_execution(held_execution.clone());
        let outcome = echo_agent_app_core::api::chat_driver::with_foreground_pool_execution(
            Arc::downgrade(&held_execution),
            echo_agent_app_core::api::foreground_turn::drive_foreground_chat_with_source_ingress(
                foreground_lease,
                &agent_handle_clone,
                &prepared_turn,
                res,
                Some(run_binding),
                Some(input_source),
                input_observer,
                move |outcome| {
                    let service = terminal_service.clone();
                    let address = terminal_address.clone();
                    let attempt = terminal_attempt.clone();
                    let app = durable_app.clone();
                    let log = durable_log.clone();
                    async move {
                        let after_cursor =
                            settle_gui_input_attempt(&service, &attempt, &outcome).await?;
                        if let Err(error) = emit_conversation_input_lifecycle_after(
                            &app,
                            log.as_ref(),
                            &address,
                            after_cursor,
                        ) {
                            record_gui_transport_debt("terminal_input_lifecycle", error);
                        }
                        Ok(())
                    }
                },
            ),
        )
        .await;
        if outcome
            .as_ref()
            .err()
            .is_some_and(|error| error.is_observation())
        {
            tracing::warn!(error = %outcome.as_ref().err().map(ToString::to_string).unwrap_or_default(), "GUI turn remains physically unsettled");
            return;
        }
        let terminal_status = match &outcome {
            Ok(terminal_outcome) => {
                let status = terminal_outcome.status();
                // `drive_foreground_chat_with_ingress` publishes an outcome only
                // after exact durable input settlement and lease release.
                let _ = emit_gui_turn_status(&sink, status);
                status
            }
            Err(error) => {
                tracing::error!(%error, "GUI foreground terminal remains durable debt");
                "settlement_debt"
            }
        };
        if let Err(error) = &outcome {
            tracing::warn!(%error, "drive_chat chat turn errored");
        }
        agent_handle_clone
            .write_async(|agent| {
                Box::pin(async move {
                    let empty = Arc::new(echo_agent_app_core::api::hitl::HitlDispatcher::new());
                    agent.set_human_loop_provider_preserving_approvals(empty);
                })
            })
            .await;
        held_execution
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        tracing::info!(
            elapsed_ms = start.elapsed().as_millis() as u64,
            status = %terminal_status,
            "Tauri chat turn finished (drive_chat)"
        );
    });

    Ok(started_gui_chat_response(&started_input, &message_key))
}

/// Inject additional user input into the active foreground turn.
#[tauri::command]
pub async fn steer_chat_message(
    state: tauri::State<'_, TauriState>,
    app: tauri::AppHandle,
    workspace_id: String,
    conversation_id: String,
    expected_active_turn_id: String,
    identity: ConversationInputIdentity,
    expected_queue_revision: u64,
) -> Result<ConversationInputReceipt, IpcError> {
    let address = conversation_input_address(&workspace_id, &conversation_id);
    if identity.address != address {
        return Err(IpcError::Validation(
            "queued input belongs to another conversation".to_string(),
        ));
    }
    let scoped_runtime = state
        .app_state
        .workspace_access()
        .chat_runtime_for_scope(&workspace_id)
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let active = state
        .app_state
        .session
        .foreground_turns
        .snapshots_for_conversation_scoped(&workspace_id, &conversation_id)
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let snapshot = active
        .first()
        .ok_or_else(|| IpcError::Validation("no active chat turn".to_string()))?;
    if snapshot.active_turn_id != expected_active_turn_id {
        return Err(IpcError::Validation(format!(
            "active chat turn mismatch: expected {expected_active_turn_id}, actual {}",
            snapshot.active_turn_id
        )));
    }
    let expected_turn_id = snapshot.active_turn_id.clone();
    let service = scoped_runtime.conversation_inputs();
    let frontier = service
        .list(&address)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if frontier.queue_revision != expected_queue_revision {
        return Err(IpcError::Validation(
            "queued input frontier changed; refresh and retry".to_string(),
        ));
    }
    let queued = frontier
        .items
        .iter()
        .find(|item| item.receipt.identity == identity)
        .cloned()
        .ok_or_else(|| IpcError::Validation("queued input is no longer pending".to_string()))?;
    require_gui_owned_input(&queued.payload)?;
    if queued.payload.task_mode.is_some() {
        return Err(IpcError::Validation(
            "带有模式的排队消息需要作为新一轮运行，不能覆盖当前任务的模式".into(),
        ));
    }
    if let Some(selected) = queued.payload.domain_plugin.as_deref() {
        let run_id = snapshot.run_id.as_deref().ok_or_else(|| {
            IpcError::Validation("domain steer requires its original TaskRun identity".to_string())
        })?;
        let run = scoped_runtime
            .task_runtime()
            .ok_or_else(|| {
                IpcError::Validation("domain steer requires its TaskRun owner".to_string())
            })?
            .get_run(run_id)
            .map_err(|error| IpcError::Validation(error.to_string()))?
            .ok_or_else(|| IpcError::Validation("domain steer TaskRun is missing".to_string()))?;
        if run
            .domain_binding
            .as_ref()
            .map(|binding| binding.plugin.plugin_id.as_str())
            != Some(selected)
        {
            return Err(IpcError::Validation(
                "a queued domain selection cannot change an active TaskRun; start a new turn"
                    .to_string(),
            ));
        }
    }
    let saved_attachments = queued.payload.attachments.clone();
    let uploads_dir = scoped_runtime.uploads_dir();
    let saved = echo_agent_app_core::api::attachments::save_attachments(
        &saved_attachments,
        &uploads_dir,
    )
    .map_err(|error| IpcError::Validation(format!("Failed to stage attachments: {error}")))?;
    let mut staged_attachment_batch =
        Some(echo_agent_app_core::api::attachments::StagedAttachmentBatch::from_saved(&saved));
    let attachment_refs: Vec<_> = saved
        .iter()
        .map(|(path, att)| {
            echo_agent_app_core::api::attachments::AttachmentRef::from_saved(path.clone(), att)
        })
        .collect();
    let spill_dir = scoped_runtime.user_input_spill_dir();
    let file_resolver = scoped_runtime
        .verified_application_file_resolver()
        .map_err(IpcError::Validation)?;
    let prepared =
        match echo_agent_app_core::api::prepared_turn::PreparedUserTurn::build_with_resolver(
            echo_agent_app_core::api::prepared_turn::UserTurnInput {
                text: &queued.payload.text,
                attachments: &attachment_refs,
                spill_dir: &spill_dir,
                conversation_id: Some(&conversation_id),
                turn_id: Some(&expected_turn_id),
            },
            file_resolver.as_deref(),
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                let cleanup = staged_attachment_batch
                    .take()
                    .and_then(|batch| batch.rollback().err());
                let suffix = cleanup
                    .map(|cleanup| format!("; staged attachment cleanup failed: {cleanup}"))
                    .unwrap_or_default();
                return Err(IpcError::Validation(format!("{error}{suffix}")));
            }
        };
    let steer_message = match prepared.to_message() {
        Ok(message) => message,
        Err(error) => {
            let cleanup = prepared.cleanup_resources(&spill_dir).err();
            let suffix = cleanup
                .map(|cleanup| format!("; prepared artifact cleanup failed: {cleanup}"))
                .unwrap_or_default();
            return Err(IpcError::Validation(format!("{error}{suffix}")));
        }
    };
    let agent_execution = match scoped_runtime.agent_for_turn(&conversation_id).await {
        Ok(execution) => execution,
        Err(error) => {
            let cleanup = prepared.cleanup_resources(&spill_dir).err();
            let suffix = cleanup
                .map(|cleanup| format!("; prepared artifact cleanup failed: {cleanup}"))
                .unwrap_or_default();
            return Err(IpcError::Validation(format!("{error}{suffix}")));
        }
    };
    let agent = agent_execution.agent();
    let started = match service
        .dispatch_selected(identity, expected_queue_revision, expected_turn_id.clone())
        .await
    {
        Ok(started) => started,
        Err(error) => {
            let prepared_cleanup = prepared.cleanup_resources(&spill_dir).err();
            let staged_cleanup = staged_attachment_batch
                .take()
                .and_then(|batch| batch.rollback().err());
            let suffix = prepared_cleanup
                .map(|cleanup| format!("; prepared artifact cleanup failed: {cleanup}"))
                .into_iter()
                .chain(
                    staged_cleanup
                        .map(|cleanup| format!("; staged attachment cleanup failed: {cleanup}")),
                )
                .collect::<String>();
            return Err(IpcError::Validation(format!("{error}{suffix}")));
        }
    };
    if let Err(error) = emit_conversation_input_lifecycle_after(
        &app,
        scoped_runtime.chat_events().as_ref(),
        &address,
        expected_queue_revision,
    ) {
        record_gui_transport_debt("steer_attempt_lifecycle", error);
    }
    let attempt = conversation_input_attempt(&started)?;
    let observer_service = service.clone();
    let observer_attempt = attempt.clone();
    let observer_address = address.clone();
    let observer_log = scoped_runtime.chat_events();
    let observer_app = app.clone();
    let observer_after_cursor = started.receipt.queue_revision;
    let observer_prepared = prepared.clone();
    let observer_spill_dir = spill_dir.clone();
    let terminal_service = service.clone();
    let terminal_address = address.clone();
    let terminal_attempt = attempt.clone();
    let terminal_app = app.clone();
    let terminal_log = scoped_runtime.chat_events();
    let terminal_projector: echo_agent_app_core::api::foreground_turn::ForegroundTerminalProjector =
        Arc::new(move |outcome| {
            let service = terminal_service.clone();
            let address = terminal_address.clone();
            let attempt = terminal_attempt.clone();
            let app = terminal_app.clone();
            let log = terminal_log.clone();
            Box::pin(async move {
                let after_cursor = settle_gui_input_attempt(&service, &attempt, &outcome).await?;
                if let Err(error) = emit_conversation_input_lifecycle_after(
                    &app,
                    log.as_ref(),
                    &address,
                    after_cursor,
                ) {
                    record_gui_transport_debt("live_terminal_input_lifecycle", error);
                }
                Ok(())
            })
        });
    let (steer_tx, steer_rx) = tokio::sync::oneshot::channel();
    let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
    let observer = async move {
        let result: Result<ConversationInputReceipt, String> = match steer_rx.await {
            Ok(steer_result) => match observer_service
                .observe_durable_steer_through_drain(observer_attempt.clone(), steer_result)
                .await
            {
                Ok(receipt) if receipt.drained => {
                    if let Some(batch) = staged_attachment_batch.take() {
                        batch.commit();
                    }
                    Ok(receipt)
                }
                Ok(receipt) => {
                    let cleanup = observer_prepared
                        .cleanup_resources(&observer_spill_dir)
                        .err()
                        .map(|error| error.to_string())
                        .into_iter()
                        .chain(
                            staged_attachment_batch
                                .take()
                                .and_then(|batch| batch.rollback().err()),
                        )
                        .collect::<Vec<_>>();
                    if !cleanup.is_empty() {
                        record_gui_transport_debt(
                            "steer_input_resource_cleanup",
                            cleanup.join("; "),
                        );
                    }
                    Ok(receipt)
                }
                Err(error) => {
                    let reason = std::iter::once(error.to_string())
                        .chain(
                            observer_prepared
                                .cleanup_resources(&observer_spill_dir)
                                .err()
                                .map(|cleanup| cleanup.to_string()),
                        )
                        .chain(
                            staged_attachment_batch
                                .take()
                                .and_then(|batch| batch.rollback().err()),
                        )
                        .collect::<Vec<_>>()
                        .join("; ");
                    Err(reason)
                }
            },
            Err(error) => {
                let prepared_cleanup = observer_prepared
                    .cleanup_resources(&observer_spill_dir)
                    .err()
                    .map(|cleanup| cleanup.to_string());
                let staged_cleanup = staged_attachment_batch
                    .take()
                    .and_then(|batch| batch.rollback().err());
                let mut reasons = std::iter::once(format!("tracked steer handoff failed: {error}"))
                    .chain(prepared_cleanup)
                    .chain(staged_cleanup)
                    .collect::<Vec<_>>();
                let reason = reasons.join("; ");
                if let Err(recovery) = observer_service
                    .recovery_required_with_drain(observer_attempt.clone(), reason.clone(), false)
                    .await
                {
                    reasons.push(format!("recovery-required persistence failed: {recovery}"));
                }
                Err(reasons.join("; "))
            }
        };
        if let Err(error) = emit_conversation_input_lifecycle_after(
            &observer_app,
            observer_log.as_ref(),
            &observer_address,
            observer_after_cursor,
        ) {
            record_gui_transport_debt("steer_input_lifecycle", error);
        }
        let supervisor_result = result.as_ref().map(|_| ()).map_err(Clone::clone);
        let _ = observed_tx.send(result);
        supervisor_result
    };
    if let Err(error) = state
        .app_state
        .session
        .foreground_turns
        .supervise_input_lifecycle_scoped(
            &workspace_id,
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
            &conversation_id,
            &expected_turn_id,
            observer,
            terminal_projector,
        )
    {
        let cleanup = prepared
            .cleanup_resources(&spill_dir)
            .err()
            .map(|cleanup| cleanup.to_string());
        let reason = std::iter::once(error.to_string())
            .chain(cleanup)
            .collect::<Vec<_>>()
            .join("; ");
        let receipt = service
            .deferred(attempt, reason)
            .await
            .map_err(|error| IpcError::Internal(error.to_string()))?;
        return Ok(receipt);
    }
    let steer_text = started.payload.text.clone();
    let steer_result = state
        .app_state
        .conversations()
        .steer_user_input_for_active_turn(
            &state.app_state.session.foreground_turns,
            echo_agent_app_core::api::conversation_input::ConversationInputSource::Gui,
            &started,
            &agent,
            steer_message,
        )
        .await;
    if matches!(&steer_result, Ok(Ok(_)))
        && let Err(error) = state
            .app_state
            .conversations()
            .record_user_steer_for_active_turn(
                &workspace_id,
                &conversation_id,
                &expected_turn_id,
                &steer_text,
            )
            .await
    {
        tracing::debug!(%error, "GUI user steer was not bound to its TaskRun");
    }
    if steer_tx.send(steer_result).is_err() {
        let reason = "tracked steer observer ended before receipt handoff".to_string();
        let recovery = service
            .recovery_required_with_drain(attempt, reason.clone(), false)
            .await
            .err()
            .map(|error| format!("; recovery-required persistence failed: {error}"))
            .unwrap_or_default();
        return Err(IpcError::Internal(format!("{reason}{recovery}")));
    }
    observed_rx
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?
        .map_err(IpcError::Internal)
}

fn select_active_chat_turn(
    control: &echo_agent_app_core::api::foreground_turn::ForegroundTurnControl,
    workspace_id: &str,
    conversation_id: Option<&str>,
) -> Result<Option<echo_agent_app_core::api::foreground_turn::ForegroundTurnSnapshot>, IpcError> {
    use echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface;

    if let Some(conversation_id) = conversation_id {
        let mut snapshots = control
            .snapshots_for_conversation_scoped(workspace_id, conversation_id)
            .map_err(|error| IpcError::Internal(error.to_string()))?;
        return match snapshots.len() {
            0 => Ok(None),
            1 => Ok(snapshots.pop()),
            _ => Err(IpcError::Validation(
                "active_chat_turn_ambiguous:multiple_surfaces".to_string(),
            )),
        };
    }
    let mut snapshots = control
        .snapshots(ForegroundTurnSurface::Gui)
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    snapshots.retain(|snapshot| snapshot.workspace_id == workspace_id);
    match snapshots.len() {
        0 => Ok(None),
        1 => Ok(snapshots.pop()),
        _ => Err(IpcError::Validation(
            "active_chat_turn_ambiguous:conversation_id_required".to_string(),
        )),
    }
}

/// Restore the exact registry scope after a WebView/hook remount.
///
/// If no product conversation id exists yet, fallback is permitted only when
/// there is exactly one active GUI turn. The returned `conversation_id` is the
/// registry's real scope key and may therefore be `message:<turn_id>`.
#[tauri::command]
pub async fn get_active_chat_turn(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    conversation_id: Option<String>,
) -> Result<Option<echo_agent_app_core::api::foreground_turn::ForegroundTurnSnapshot>, IpcError> {
    select_active_chat_turn(
        &state.app_state.session.foreground_turns,
        &workspace_id,
        conversation_id.as_deref(),
    )
}

#[tauri::command]
pub fn get_active_chat_preview(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    conversation_id: String,
    root_turn_id: String,
    active_turn_id: String,
) -> Option<echo_agent_app_core::api::chat_preview::ChatPreviewSnapshot> {
    state.app_state.session.foreground_turns.preview_snapshot(
        &workspace_id,
        &workspace_generation,
        &conversation_id,
        &root_turn_id,
        &active_turn_id,
    )
}

/// Replay the canonical ordered journal after the WebView's last applied cursor.
#[tauri::command]
pub async fn replay_chat_events(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    conversation_id: Option<String>,
    message_key: Option<String>,
    after_cursor: Option<u64>,
    journal_generation: Option<String>,
) -> Result<echo_agent_app_core::api::chat_event_log::ChatEventReplay, IpcError> {
    let turn_id = message_key
        .or_else(|| conversation_id.clone())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            IpcError::Validation(
                "conversation_id or message_key is required for chat replay".to_string(),
            )
        })?;
    let runtime = state
        .app_state
        .workspace_access()
        .chat_runtime_for_scope(&workspace_id)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    // Tool details are current SQL authority; replay is a read-only delivery
    // history query and must never rebuild or overwrite them from old events.
    runtime
        .chat_events()
        .replay_for_generation(
            &workspace_id,
            conversation_id.as_deref(),
            &turn_id,
            after_cursor.unwrap_or(0),
            journal_generation.as_deref(),
        )
        .map_err(|error| IpcError::Internal(error.to_string()))
}

include!("chat_hitl_current.rs");

// This is an ownership boundary for local recovery, not an agent permission:
// GUI dispatch/edit must not consume channel input without its original route.
fn require_gui_owned_input(
    payload: &echo_agent_app_core::api::conversation_input::ConversationInputPayload,
) -> Result<(), IpcError> {
    if payload.channel_binding.is_some() {
        return Err(IpcError::Validation(
            "channel input remains owned by its original channel runtime".to_string(),
        ));
    }
    Ok(())
}

async fn validate_queue_address(
    state: &TauriState,
    workspace_id: &str,
    conversation_id: &str,
) -> Result<echo_agent_app_core::api::state::ScopedChatRuntime, IpcError> {
    let runtime = state
        .app_state
        .workspace_access()
        .chat_runtime_for_scope(workspace_id)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let store = runtime
        .conversation_store()
        .ok_or_else(|| IpcError::Internal("Conversation store not available".to_string()))?;
    if store
        .get_conversation(conversation_id)
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?
        .is_none()
    {
        return Err(IpcError::NotFound(format!(
            "Conversation '{conversation_id}' not found in workspace '{workspace_id}'"
        )));
    }
    Ok(runtime)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Tauri injects state/app; this adapter preserves the established flat input address and payload"
)]
#[tauri::command]
pub async fn queue_chat_input(
    state: tauri::State<'_, TauriState>,
    app: tauri::AppHandle,
    workspace_id: String,
    conversation_id: String,
    external_id: String,
    text: String,
    attachments: Option<Vec<echo_agent_app_core::api::types::AttachmentData>>,
    domain_plugin: Option<String>,
    task_mode: Option<TaskMode>,
) -> Result<ConversationInputReceipt, IpcError> {
    let scoped_runtime = validate_queue_address(&state, &workspace_id, &conversation_id).await?;
    let address = conversation_input_address(&workspace_id, &conversation_id);
    let service = scoped_runtime.conversation_inputs();
    let before = service
        .list(&address)
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let input_id = stable_scoped_input_id(&address, ConversationInputSource::Gui, &external_id)
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let receipt = service
        .submit_with_mode(
            address.clone(),
            input_id,
            text,
            attachments.unwrap_or_default(),
            domain_plugin,
            task_mode,
        )
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if let Err(error) = emit_conversation_input_lifecycle_after(
        &app,
        scoped_runtime.chat_events().as_ref(),
        &address,
        before.queue_revision,
    ) {
        record_gui_transport_debt("queued_input_lifecycle", error);
    }
    Ok(receipt)
}

#[tauri::command]
pub async fn list_queued_chat_inputs(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    conversation_id: String,
) -> Result<echo_agent_app_core::api::conversation_input::ConversationInputFrontier, IpcError> {
    let scoped_runtime = validate_queue_address(&state, &workspace_id, &conversation_id).await?;
    scoped_runtime
        .conversation_inputs()
        .list(&conversation_input_address(&workspace_id, &conversation_id))
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))
}

#[tauri::command]
pub async fn remove_queued_chat_input(
    state: tauri::State<'_, TauriState>,
    app: tauri::AppHandle,
    identity: ConversationInputIdentity,
) -> Result<ConversationInputReceipt, IpcError> {
    let scoped_runtime = validate_queue_address(
        &state,
        &identity.address.workspace_id,
        &identity.address.conversation_id,
    )
    .await?;
    let service = scoped_runtime.conversation_inputs();
    let before = service
        .list(&identity.address)
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    if let Some(input) = before
        .items
        .iter()
        .find(|input| input.receipt.identity == identity)
    {
        require_gui_owned_input(&input.payload)?;
    }
    let receipt = service
        .cancel(identity.clone())
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if let Err(error) = emit_conversation_input_lifecycle_after(
        &app,
        scoped_runtime.chat_events().as_ref(),
        &identity.address,
        before.queue_revision,
    ) {
        record_gui_transport_debt("cancelled_input_lifecycle", error);
    }
    Ok(receipt)
}

/// Atomically replace one pending queued input while preserving its id/order.
/// The journal increments the input revision and rejects stale or already
/// executing identities; the UI never edits a local queue copy.
#[tauri::command]
pub async fn replace_queued_chat_input(
    state: tauri::State<'_, TauriState>,
    app: tauri::AppHandle,
    identity: ConversationInputIdentity,
    expected_queue_revision: u64,
    text: String,
    attachments: Vec<echo_agent_app_core::api::types::AttachmentData>,
    domain_plugin: Option<String>,
) -> Result<ConversationInputReceipt, IpcError> {
    let scoped_runtime = validate_queue_address(
        &state,
        &identity.address.workspace_id,
        &identity.address.conversation_id,
    )
    .await?;
    let service = scoped_runtime.conversation_inputs();
    let before = service
        .list(&identity.address)
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let receipt = service
        .replace(
            identity.clone(),
            expected_queue_revision,
            text,
            attachments,
            domain_plugin,
        )
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if let Err(error) = emit_conversation_input_lifecycle_after(
        &app,
        scoped_runtime.chat_events().as_ref(),
        &identity.address,
        before.queue_revision,
    ) {
        record_gui_transport_debt("replaced_input_lifecycle", error);
    }
    Ok(receipt)
}

#[tauri::command]
pub async fn reorder_queued_chat_inputs(
    state: tauri::State<'_, TauriState>,
    app: tauri::AppHandle,
    workspace_id: String,
    conversation_id: String,
    expected_queue_revision: u64,
    input_ids: Vec<String>,
) -> Result<u64, IpcError> {
    let scoped_runtime = validate_queue_address(&state, &workspace_id, &conversation_id).await?;
    let address = conversation_input_address(&workspace_id, &conversation_id);
    let queue_revision = scoped_runtime
        .conversation_inputs()
        .reorder(&address, expected_queue_revision, input_ids)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if let Err(error) = emit_conversation_input_lifecycle_after(
        &app,
        scoped_runtime.chat_events().as_ref(),
        &address,
        expected_queue_revision,
    ) {
        record_gui_transport_debt("reordered_input_lifecycle", error);
    }
    Ok(queue_revision)
}

/// Cancel an active chat stream.
fn request_chat_cancel(
    control: &echo_agent_app_core::api::foreground_turn::ForegroundTurnControl,
    workspace_id: &str,
    conversation_id: &str,
    root_turn_id: &str,
) -> Result<
    Option<echo_agent_app_core::api::foreground_turn::ForegroundTurnSettlementWaiter>,
    IpcError,
> {
    use echo_agent_app_core::api::foreground_turn::ForegroundTurnError;

    let snapshots = control
        .snapshots_for_conversation_scoped(workspace_id, conversation_id)
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let actual = snapshots.first().cloned();
    let mut matching = snapshots
        .into_iter()
        .filter(|snapshot| snapshot.root_turn_id == root_turn_id);
    let Some(snapshot) = matching.next() else {
        return match actual {
            Some(actual) => Err(IpcError::Validation(
                ForegroundTurnError::TurnMismatch {
                    surface: actual.surface,
                    conversation_id: conversation_id.to_string(),
                    expected_turn_id: root_turn_id.to_string(),
                    actual_turn_id: actual.root_turn_id,
                }
                .to_string(),
            )),
            None => Ok(None),
        };
    };
    if matching.next().is_some() {
        return Err(IpcError::Validation(
            "chat_cancel_ambiguous:multiple_surfaces".to_string(),
        ));
    }
    match control.request_root_cancel_scoped(
        workspace_id,
        snapshot.surface,
        conversation_id,
        root_turn_id,
    ) {
        Ok(waiter) => Ok(Some(waiter)),
        Err(ForegroundTurnError::NoActiveTurn { .. }) => Ok(None),
        Err(error) => Err(IpcError::Validation(error.to_string())),
    }
}

#[tauri::command]
pub async fn cancel_chat(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    conversation_id: String,
    expected_root_turn_id: String,
    expected_active_turn_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    if let Some(expected_active_turn_id) = expected_active_turn_id
        && let Some(snapshot) = state.app_state.session.foreground_turns.snapshot_scoped(
            &workspace_id,
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
            &conversation_id,
        )
        && snapshot.active_turn_id != expected_active_turn_id
    {
        return Err(IpcError::Validation(format!(
            "active chat turn mismatch: expected {expected_active_turn_id}, actual {}",
            snapshot.active_turn_id
        )));
    }
    let Some(waiter) = request_chat_cancel(
        &state.app_state.session.foreground_turns,
        &workspace_id,
        &conversation_id,
        &expected_root_turn_id,
    )?
    else {
        return Ok(serde_json::json!({
            "success": true,
            "turn_id": expected_root_turn_id,
            "status": "already_settled",
        }));
    };

    // Reject pending HITL before waiting so parked execution can reach its
    // terminal outcome. Ownership remains registered until that settlement.
    cancel_pending_hitl(
        &workspace_id,
        &conversation_id,
        Some(&expected_root_turn_id),
        "cancelled by user",
    )
    .await;
    let settlement = waiter
        .wait()
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;

    Ok(serde_json::json!({
        "success": true,
        "turn_id": settlement.turn_id,
        "status": settlement.outcome.status(),
    }))
}

async fn original_hitl_workspace_control(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    scope: &HitlRequestScope,
) -> Result<echo_agent_app_core::api::state::ScopedWorkspaceControl, IpcError> {
    let generation = scope.host_generation.as_deref().ok_or_else(|| {
        IpcError::Validation("original HITL workspace generation is required".into())
    })?;
    let control = state
        .workspace_access()
        .workspace_control_for_scope(workspace_id)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if control.runtime().workspace_io_receipt().host_generation() != generation {
        return Err(IpcError::Validation(
            "original HITL workspace host changed; reload before replying".into(),
        ));
    }
    Ok(control)
}

async fn validate_hitl_response_scope(
    state: &TauriState,
    workspace_id: &str,
    conversation_id: &str,
    expected_root_turn_id: Option<&str>,
    expected_active_turn_id: Option<&str>,
    identity: &HitlRequestIdentity,
) -> Result<echo_agent_app_core::api::state::ScopedWorkspaceControl, IpcError> {
    let root_turn_id = expected_root_turn_id
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| IpcError::Validation("expected_root_turn_id is required".into()))?;
    let active_turn_id = expected_active_turn_id
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| IpcError::Validation("expected_active_turn_id is required".into()))?;
    let original =
        original_hitl_workspace_control(&state.app_state, workspace_id, &identity.scope).await?;
    let execution = {
        let pending = lock_std(&PENDING_RESPONSES, "pending GUI HITL responses");
        let request = pending
            .get(&identity.response_target)
            .filter(|request| {
                request.identity == *identity
                    && !request.tx.is_closed()
                    && tokio::time::Instant::now() < request.expires_at
            })
            .ok_or_else(|| IpcError::NotFound("original HITL responder is unavailable".into()))?;
        request.execution.clone()
    };
    if let Some(execution) = execution {
        let runtime = original.runtime().clone();
        let identity = identity.clone();
        let current =
            tokio::task::spawn_blocking(move || execution.is_current(&runtime, &identity))
                .await
                .map_err(|error| IpcError::Internal(error.to_string()))?
                .map_err(|error| IpcError::Internal(error.to_string()))?;
        if current {
            return Ok(original);
        }
        return Err(IpcError::Validation(
            "HITL original Agent invocation or task claim has ended".into(),
        ));
    }
    let snapshots = state
        .app_state
        .session
        .foreground_turns
        .snapshots_for_conversation_scoped(workspace_id, conversation_id)
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    if snapshots.iter().any(|snapshot| {
        snapshot.root_turn_id == root_turn_id
            && snapshot.active_turn_id == active_turn_id
            && !snapshot.cancellation_requested
    }) {
        Ok(original)
    } else {
        Err(IpcError::Validation(
            "HITL response does not match an active original execution".into(),
        ))
    }
}

// Validate the complete pair before removal. A stale reply never cancels
// or settles another foreground owner as a side effect of validation.
#[cfg(test)]
fn take_pending_hitl(
    identity: &HitlRequestIdentity,
    expected_kind: HitlRequestKind,
    response: &PendingResponse,
) -> Result<PendingRequest, IpcError> {
    take_pending_hitl_for_runtime(identity, expected_kind, response, None)
}

fn take_pending_hitl_for_runtime(
    identity: &HitlRequestIdentity,
    expected_kind: HitlRequestKind,
    response: &PendingResponse,
    runtime: Option<&echo_agent_app_core::api::state::ScopedChatRuntime>,
) -> Result<PendingRequest, IpcError> {
    if identity.response_target.trim().is_empty()
        || identity.request_id.trim().is_empty()
        || identity.kind != expected_kind
    {
        return Err(IpcError::Validation(
            "A matching HITL target, scope and kind are required".to_string(),
        ));
    }
    let mut pending = lock_std(&PENDING_RESPONSES, "pending GUI HITL responses");
    let request = pending
        .get(&identity.response_target)
        .ok_or_else(|| IpcError::NotFound("HITL response target is expired".to_string()))?;
    if &request.identity != identity {
        return Err(IpcError::Validation(
            "HITL response does not match its original owner and kind".to_string(),
        ));
    }
    if request.tx.is_closed() || tokio::time::Instant::now() >= request.expires_at {
        return Err(IpcError::NotFound("HITL response target is expired".into()));
    }
    if let Some((journal, receipt)) = request.authority.as_ref() {
        if !journal
            .hitl_request_is_pending(receipt)
            .map_err(|error| IpcError::Internal(error.to_string()))?
        {
            return Err(IpcError::Validation(
                "The original HITL request is no longer pending".into(),
            ));
        }
        if tokio::time::Instant::now() >= request.expires_at {
            return Err(IpcError::NotFound("HITL response target is expired".into()));
        }
    }
    if let Some(execution) = request.execution.as_ref() {
        let runtime = runtime.ok_or_else(|| {
            IpcError::Validation("original HITL execution runtime is required".into())
        })?;
        if !execution
            .is_current(runtime, identity)
            .map_err(|error| IpcError::Internal(error.to_string()))?
        {
            return Err(IpcError::Validation(
                "original HITL execution ended before response submission".into(),
            ));
        }
    }
    let valid = match (expected_kind, response) {
        (HitlRequestKind::Approval, PendingResponse::Approval { scope, .. }) => {
            scope.as_deref().is_none_or(|scope| scope == "session_tool")
        }
        (HitlRequestKind::Input, PendingResponse::Input { text }) => !text.trim().is_empty(),
        (HitlRequestKind::Selection, PendingResponse::Selection { selection, .. }) => request
            .selection_options
            .as_ref()
            .is_some_and(|options| options.iter().any(|option| option == selection)),
        _ => false,
    };
    if !valid {
        return Err(IpcError::Validation(
            "HITL answer does not match the original request constraints".to_string(),
        ));
    }
    pending
        .remove(&identity.response_target)
        .ok_or_else(|| IpcError::NotFound("HITL response target is expired".to_string()))
}

fn validate_reply_coordinates(
    identity: &HitlRequestIdentity,
    workspace_id: &str,
    conversation_id: &str,
    root: Option<&str>,
    turn: Option<&str>,
) -> Result<(), IpcError> {
    if identity.scope.workspace_id.as_deref() != Some(workspace_id)
        || identity.scope.conversation_id.as_deref() != Some(conversation_id)
        || identity.scope.root_turn_id.as_deref() != root
        || identity.scope.turn_id.as_deref() != turn
    {
        return Err(IpcError::Validation(
            "HITL reply coordinates differ from the delivered scope".to_string(),
        ));
    }
    Ok(())
}

// Reply parameters are EKO IPC identity, outside framework and SDK protocols.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn send_approval_response(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    conversation_id: String,
    expected_root_turn_id: Option<String>,
    expected_active_turn_id: Option<String>,
    request_id: String,
    response_target: String,
    request_scope: HitlRequestScope,
    request_kind: HitlRequestKind,
    approved: bool,
    reason: Option<String>,
    scope: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let identity = HitlRequestIdentity {
        request_id,
        response_target,
        scope: request_scope,
        kind: request_kind,
    };
    validate_reply_coordinates(
        &identity,
        &workspace_id,
        &conversation_id,
        expected_root_turn_id.as_deref(),
        expected_active_turn_id.as_deref(),
    )?;
    let _original = validate_hitl_response_scope(
        &state,
        &workspace_id,
        &conversation_id,
        expected_root_turn_id.as_deref(),
        expected_active_turn_id.as_deref(),
        &identity,
    )
    .await?;
    let response = PendingResponse::Approval {
        approved,
        reason,
        scope,
    };
    let request = take_pending_hitl_for_runtime(
        &identity,
        HitlRequestKind::Approval,
        &response,
        Some(_original.runtime()),
    )?;
    request
        .tx
        .send(response)
        .map_err(|_| IpcError::NotFound("HITL response target is expired".to_string()))?;
    // Submission is distinct from the original provider/dispatcher winner.
    Ok(serde_json::json!({"submitted": true, "response_target": identity.response_target}))
}

// Reply parameters are EKO IPC identity, outside framework and SDK protocols.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn send_input_response(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    conversation_id: String,
    expected_root_turn_id: Option<String>,
    expected_active_turn_id: Option<String>,
    request_id: String,
    response_target: String,
    request_scope: HitlRequestScope,
    request_kind: HitlRequestKind,
    text: String,
) -> Result<serde_json::Value, IpcError> {
    let identity = HitlRequestIdentity {
        request_id,
        response_target,
        scope: request_scope,
        kind: request_kind,
    };
    validate_reply_coordinates(
        &identity,
        &workspace_id,
        &conversation_id,
        expected_root_turn_id.as_deref(),
        expected_active_turn_id.as_deref(),
    )?;
    let _original = validate_hitl_response_scope(
        &state,
        &workspace_id,
        &conversation_id,
        expected_root_turn_id.as_deref(),
        expected_active_turn_id.as_deref(),
        &identity,
    )
    .await?;
    let response = PendingResponse::Input { text };
    let request = take_pending_hitl_for_runtime(
        &identity,
        HitlRequestKind::Input,
        &response,
        Some(_original.runtime()),
    )?;
    request
        .tx
        .send(response)
        .map_err(|_| IpcError::NotFound("HITL response target is expired".to_string()))?;
    // Submission is distinct from the original provider/dispatcher winner.
    Ok(serde_json::json!({"submitted": true, "response_target": identity.response_target}))
}

// Reply parameters are EKO IPC identity, outside framework and SDK protocols.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn send_selection_response(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    conversation_id: String,
    expected_root_turn_id: Option<String>,
    expected_active_turn_id: Option<String>,
    request_id: String,
    response_target: String,
    request_scope: HitlRequestScope,
    request_kind: HitlRequestKind,
    selection: String,
    instructions: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let identity = HitlRequestIdentity {
        request_id,
        response_target,
        scope: request_scope,
        kind: request_kind,
    };
    validate_reply_coordinates(
        &identity,
        &workspace_id,
        &conversation_id,
        expected_root_turn_id.as_deref(),
        expected_active_turn_id.as_deref(),
    )?;
    let _original = validate_hitl_response_scope(
        &state,
        &workspace_id,
        &conversation_id,
        expected_root_turn_id.as_deref(),
        expected_active_turn_id.as_deref(),
        &identity,
    )
    .await?;
    let response = PendingResponse::Selection {
        selection,
        instructions,
    };
    let request = take_pending_hitl_for_runtime(
        &identity,
        HitlRequestKind::Selection,
        &response,
        Some(_original.runtime()),
    )?;
    request
        .tx
        .send(response)
        .map_err(|_| IpcError::NotFound("HITL response target is expired".to_string()))?;
    // Submission is distinct from the original provider/dispatcher winner.
    Ok(serde_json::json!({"submitted": true, "response_target": identity.response_target}))
}

/// Commits app-owned TaskRuntime events to the canonical chat journal before
/// publishing them, then derives the same tool detail used by every surface.
#[cfg(test)]
pub(crate) struct TauriExecutionProjector {
    app: Option<tauri::AppHandle>,
    projector: Arc<JournaledExecutionProjector>,
}

#[cfg(test)]
impl TauriExecutionProjector {
    pub(crate) fn emit(&self, event: ExecEvent) {
        match self.projector.project(event) {
            Ok(projected) => {
                self.emit_updates(&projected.tool_updates);
                if let Some(app) = self.app.as_ref() {
                    let _ = emit_chat_envelope(app, &projected.envelope);
                }
            }
            Err(error) => {
                tracing::error!(%error, "failed to commit TaskRuntime execution event");
            }
        }
    }

    #[cfg(test)]
    fn without_app(
        chat_events: Arc<ChatEventLog>,
        tool_executions: Arc<ToolExecutionRepository>,
        task_runtime_store: Arc<echo_agent_app_core::api::tasks::task_runtime::TaskRuntimeStore>,
    ) -> Self {
        Self {
            app: None,
            projector: Arc::new(JournaledExecutionProjector::new(
                chat_events,
                tool_executions,
                task_runtime_store,
            )),
        }
    }

    fn emit_updates(&self, updates: &[ToolExecutionProjectionUpdate]) -> bool {
        let Some(app) = self.app.as_ref() else {
            return true;
        };
        updates.iter().all(|update| {
            emit_tool_execution_summary(
                app,
                match update.kind {
                    ToolExecutionProjectionKind::Started => "started",
                    ToolExecutionProjectionKind::Finished => "finished",
                },
                &update.agent,
                &update.summary,
            )
        })
    }
}

/// GUI renderer behind the shared group-committed chat sink. The Tauri wire
/// receives the canonical application envelope unchanged; execution details
/// are secondary projections derived and committed by app-core first.
///
/// This is the GUI equivalent of the TUI/channel `ChatSink`: the whole chat
/// turn (direct work or ordinary delegation) flows through one shared driver.
struct TauriChatSink {
    emit_envelope: Arc<dyn Fn(&ChatEventEnvelope) -> bool + Send + Sync>,
    emit_tool_projection: Arc<dyn Fn(&ToolExecutionProjectionUpdate) -> bool + Send + Sync>,
    preview: Option<Arc<echo_agent_app_core::api::chat_preview::ChatPreviewHub>>,
    // Only the live surface owns this handle; producer callbacks retain a Weak.
    _preview_app_owner: Option<Arc<tauri::AppHandle>>,
}

pub(crate) fn tauri_chat_sink(
    app: tauri::AppHandle,
    workspace_id: String,
    message_key: String,
    conversation_id: Option<String>,
    tool_executions: Arc<echo_agent_app_core::api::tool_execution::ToolExecutionRepository>,
    chat_events: Arc<ChatEventLog>,
    preview_scope: Option<echo_agent_app_core::api::chat_preview::ChatPreviewScope>,
) -> Arc<dyn ChatSink> {
    let renderer = tauri_chat_renderer(app, preview_scope);
    bind_surface_chat_sink(
        ChatSurface::Gui,
        renderer,
        chat_events,
        tool_executions,
        workspace_id,
        conversation_id,
        message_key,
    )
}

pub(crate) fn tauri_scoped_chat_sink(
    app: tauri::AppHandle,
    runtime: &echo_agent_app_core::api::state::ScopedChatRuntime,
    message_key: String,
    conversation_id: Option<String>,
    preview_scope: Option<echo_agent_app_core::api::chat_preview::ChatPreviewScope>,
    lease: &echo_agent_app_core::api::foreground_turn::ForegroundTurnLease,
) -> Result<
    Arc<dyn ChatSink>,
    echo_agent_app_core::api::tool_execution_projection::ToolExecutionProjectionError,
> {
    let renderer = tauri_chat_renderer(app, preview_scope);
    let sink = bind_scoped_gui_renderer(renderer.clone(), runtime, message_key, conversation_id)?;
    renderer.bind_preview(lease);
    Ok(sink)
}

fn bind_scoped_gui_renderer(
    renderer: Arc<TauriChatSink>,
    runtime: &echo_agent_app_core::api::state::ScopedChatRuntime,
    message_key: String,
    conversation_id: Option<String>,
) -> Result<
    Arc<dyn ChatSink>,
    echo_agent_app_core::api::tool_execution_projection::ToolExecutionProjectionError,
> {
    echo_agent_app_core::api::chat_event_log::bind_scoped_surface_chat_sink(
        ChatSurface::Gui,
        renderer,
        runtime,
        conversation_id,
        message_key,
    )
}

fn tauri_chat_renderer(
    app: tauri::AppHandle,
    preview_scope: Option<echo_agent_app_core::api::chat_preview::ChatPreviewScope>,
) -> Arc<TauriChatSink> {
    let envelope_app = app.clone();
    let projection_app = app.clone();
    let preview_app_owner = preview_scope.as_ref().map(|_| Arc::new(app.clone()));
    let preview = preview_scope
        .zip(preview_app_owner.as_ref())
        .map(|(scope, owner)| {
            let app = Arc::downgrade(owner);
            Arc::new(echo_agent_app_core::api::chat_preview::ChatPreviewHub::new(
                scope,
                Arc::new(move |envelope| {
                    app.upgrade()
                        .is_some_and(|app| app.emit("chat://preview", envelope).is_ok())
                }),
            ))
        });
    Arc::new(TauriChatSink {
        emit_envelope: Arc::new(move |envelope| emit_chat_envelope(&envelope_app, envelope)),
        emit_tool_projection: Arc::new(move |update| {
            let event_name = match update.kind {
                ToolExecutionProjectionKind::Started => "started",
                ToolExecutionProjectionKind::Finished => "finished",
            };
            emit_tool_execution_summary(&projection_app, event_name, &update.agent, &update.summary)
        }),
        preview,
        _preview_app_owner: preview_app_owner,
    })
}

impl TauriChatSink {
    fn bind_preview(&self, lease: &echo_agent_app_core::api::foreground_turn::ForegroundTurnLease) {
        if let Some(preview) = &self.preview {
            lease.bind_preview(preview.clone());
        }
    }

    #[cfg(test)]
    fn without_app(emit_envelope: Arc<dyn Fn(&ChatEventEnvelope) -> bool + Send + Sync>) -> Self {
        Self::without_app_with_projection(emit_envelope, Arc::new(|_| true))
    }

    #[cfg(test)]
    fn without_app_with_projection(
        emit_envelope: Arc<dyn Fn(&ChatEventEnvelope) -> bool + Send + Sync>,
        emit_tool_projection: Arc<dyn Fn(&ToolExecutionProjectionUpdate) -> bool + Send + Sync>,
    ) -> Self {
        Self {
            emit_envelope,
            emit_tool_projection,
            preview: None,
            _preview_app_owner: None,
        }
    }
}

fn lock_std<'a, T>(mutex: &'a StdMutex<T>, label: &str) -> StdMutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        tracing::warn!(%label, "GUI tool projection lock was poisoned; recovering state");
        poisoned.into_inner()
    })
}

impl echo_agent_app_core::api::chat_driver::ChatSink for TauriChatSink {
    fn preview_sink(
        &self,
        identity: &echo_agent::agent::EventIdentity,
    ) -> Option<echo_agent::agent::AssistantPreviewSink> {
        self.preview.as_ref()?.preview_sink(identity)
    }

    fn on_event(&self, _event: ChatDriverEvent) -> bool {
        tracing::error!("TauriChatSink received an event before the ordered chat journal boundary");
        false
    }

    fn on_journaled_event(&self, envelope: ChatEventEnvelope) -> bool {
        if let Some(preview) = self.preview.as_ref() {
            preview.observe_canonical(&envelope);
        }
        (self.emit_envelope)(&envelope)
    }

    fn on_tool_execution_projection(&self, update: &ToolExecutionProjectionUpdate) -> bool {
        (self.emit_tool_projection)(update)
    }
}

#[cfg(test)]
#[path = "chat_preview_tests.rs"]
mod preview_integration_tests;

#[cfg(test)]
mod chat_sink_contract_tests {
    use super::*;
    use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity, ToolInvocation};
    use echo_agent::tools::ToolResult;
    use echo_agent_app_core::api::chat_event_log::ChatEventRetention;
    use echo_agent_app_core::api::tool_execution::ToolExecutionStatus;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RejectingChatSink;

    impl ChatSink for RejectingChatSink {
        fn on_event(&self, _event: ChatDriverEvent) -> bool {
            false
        }
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> std::io::Result<Self> {
            let path =
                std::env::temp_dir().join(format!("eko-tauri-chat-contract-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path)?;
            Ok(Self(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                eprintln!("failed to clean Tauri chat contract directory: {error}");
            }
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            requested_name: "shell".to_string(),
            requested_args: serde_json::json!({"command": "printf requested"}),
            name: "sandbox_shell".to_string(),
            args: serde_json::json!({"command": "printf effective"}),
            rewrites: Vec::new(),
        }
    }

    #[test]
    fn send_chat_request_uses_one_camel_case_wire_object() -> Result<(), Box<dyn std::error::Error>>
    {
        let request: SendChatMessageRequest = serde_json::from_value(serde_json::json!({
            "workspaceId": "workspace-1",
            "message": "hello",
            "conversationId": "conversation-1",
            "messageKey": "message-1",
            "attachments": null,
            "inputIdentity": null,
            "expectedQueueRevision": null
        }))?;
        assert_eq!(request.workspace_id, "workspace-1");
        assert_eq!(request.conversation_id.as_deref(), Some("conversation-1"));
        assert_eq!(request.message_key.as_deref(), Some("message-1"));
        Ok(())
    }

    #[test]
    fn terminal_transport_rejection_is_reported_without_panicking() {
        let sink: Arc<dyn ChatSink> = Arc::new(RejectingChatSink);
        assert!(!emit_gui_turn_status(&sink, "completed"));
    }

    #[tokio::test]
    async fn pre_driver_terminal_settlement_remains_replayable_when_not_drained()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = TestDir::new()?;
        let log = Arc::new(ChatEventLog::open(
            temp.path().join("pre-driver-ingress"),
            ChatEventRetention::default(),
        )?);
        let service =
            echo_agent_app_core::api::conversation_input::ConversationInputService::new(log);
        let address = conversation_input_address("workspace-1", "conversation-1");
        let persisted = service
            .submit(
                address.clone(),
                "input-pre-driver".to_string(),
                "retry me".to_string(),
                Vec::new(),
            )
            .await?;
        let frontier = service.list(&address).await?;
        let started = service
            .dispatch_selected(
                persisted.identity,
                frontier.queue_revision,
                "turn-pre-driver".to_string(),
            )
            .await?;
        let attempt = conversation_input_attempt(&started)?;

        settle_gui_input_attempt(
            &service,
            &attempt,
            &echo_agent_app_core::api::chat_driver::TurnOutcome::Failed(
                echo_agent::error::AgentFailure::message(
                    "pre_driver",
                    "driver preparation failed before observer invocation",
                ),
            ),
        )
        .await?;

        let settled = service.list(&address).await?;
        let receipt = settled
            .items
            .first()
            .map(|projection| &projection.receipt)
            .ok_or_else(|| std::io::Error::other("replayable input left the frontier"))?;
        assert_eq!(receipt.phase, ConversationInputPhase::TurnSettled);
        assert!(!receipt.drained);
        assert!(receipt.is_dispatchable());
        Ok(())
    }

    #[tokio::test]
    async fn exact_projector_survives_stream_eviction_and_keeps_observed_drain_non_replayable()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = TestDir::new()?;
        let root = temp.path().join("exact-projector-eviction");
        let log = Arc::new(ChatEventLog::open(&root, ChatEventRetention::default())?);
        let service = echo_agent_app_core::api::conversation_input::ConversationInputService::new(
            Arc::clone(&log),
        );
        let address = conversation_input_address("workspace-1", "conversation-held");
        let persisted = service
            .submit(
                address.clone(),
                "input-held".to_string(),
                "execute exactly once".to_string(),
                Vec::new(),
            )
            .await?;
        let frontier = service.list(&address).await?;
        let started = service
            .dispatch_selected(
                persisted.identity,
                frontier.queue_revision,
                "turn-held".to_string(),
            )
            .await?;
        let attempt = conversation_input_attempt(&started)?;
        attempt.observation.mark_drained();
        service.mailbox_accepted(attempt.clone()).await?;
        service.drained(attempt.clone()).await?;

        for index in 0..132_u32 {
            let noise_address =
                conversation_input_address("workspace-1", &format!("conversation-noise-{index}"));
            service
                .submit(
                    noise_address,
                    format!("input-noise-{index}"),
                    format!("noise {index}"),
                    Vec::new(),
                )
                .await?;
        }

        settle_gui_input_attempt(
            &service,
            &attempt,
            &echo_agent_app_core::api::chat_driver::TurnOutcome::Completed,
        )
        .await?;
        assert!(service.list(&address).await?.items.is_empty());
        drop(service);
        drop(log);

        let reopened = echo_agent_app_core::api::conversation_input::ConversationInputService::new(
            Arc::new(ChatEventLog::open(&root, ChatEventRetention::default())?),
        );
        assert!(reopened.list(&address).await?.items.is_empty());
        let duplicate = reopened
            .submit(
                address,
                "input-held".to_string(),
                "execute exactly once".to_string(),
                Vec::new(),
            )
            .await?;
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.phase, ConversationInputPhase::TurnSettled);
        assert!(duplicate.drained);
        assert!(duplicate.blocks_replay());
        Ok(())
    }

    #[tokio::test]
    async fn live_terminal_projector_commits_before_foreground_waiter_release()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = TestDir::new()?;
        let log = Arc::new(ChatEventLog::open(
            temp.path().join("live-terminal-projector"),
            ChatEventRetention::default(),
        )?);
        let service =
            echo_agent_app_core::api::conversation_input::ConversationInputService::new(log);
        let address = conversation_input_address("workspace-1", "conversation-live");
        let persisted = service
            .submit(
                address.clone(),
                "input-live".to_string(),
                "live guidance".to_string(),
                Vec::new(),
            )
            .await?;
        let frontier = service.list(&address).await?;
        let started = service
            .dispatch_selected(
                persisted.identity,
                frontier.queue_revision,
                "turn-live".to_string(),
            )
            .await?;
        let attempt = conversation_input_attempt(&started)?;
        let control = echo_agent_app_core::api::foreground_turn::ForegroundTurnControl::default();
        let lease = control.begin_scoped(
            "workspace-1",
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
            "conversation-live",
            "turn-live",
        )?;
        let waiter = control.settlement_waiter_scoped(
            "workspace-1",
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
            "conversation-live",
            "turn-live",
        )?;
        let projector_service = service.clone();
        let projector_attempt = attempt;
        let projector_entered = Arc::new(tokio::sync::Notify::new());
        let projector_release = Arc::new(tokio::sync::Notify::new());
        let entered_for_projector = Arc::clone(&projector_entered);
        let release_for_projector = Arc::clone(&projector_release);
        let projector: echo_agent_app_core::api::foreground_turn::ForegroundTerminalProjector =
            Arc::new(move |outcome| {
                let service = projector_service.clone();
                let attempt = projector_attempt.clone();
                let entered = Arc::clone(&entered_for_projector);
                let release = Arc::clone(&release_for_projector);
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    settle_gui_input_attempt(&service, &attempt, &outcome)
                        .await
                        .map(|_| ())
                })
            });
        control.supervise_input_lifecycle_scoped(
            "workspace-1",
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
            "conversation-live",
            "turn-live",
            async { Ok(()) },
            projector,
        )?;
        let settling = tokio::spawn(async move {
            lease
                .settle_after_observers(
                    echo_agent_app_core::api::chat_driver::TurnOutcome::Completed,
                )
                .await
        });
        projector_entered.notified().await;
        let mut waiting = Box::pin(waiter.wait());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        projector_release.notify_one();
        settling.await??;
        let projected = service.list(&address).await?;
        let receipt = projected
            .items
            .first()
            .map(|item| &item.receipt)
            .ok_or_else(|| std::io::Error::other("live terminal projection is missing"))?;
        assert_eq!(receipt.phase, ConversationInputPhase::TurnSettled);
        let settlement = waiting.await?;
        assert_eq!(
            settlement.outcome,
            echo_agent_app_core::api::chat_driver::TurnOutcome::Completed
        );
        Ok(())
    }

    #[tokio::test]
    async fn live_observer_failure_returns_and_shutdown_is_bounded()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = TestDir::new()?;
        let log = Arc::new(ChatEventLog::open(
            temp.path().join("live-observer-failure"),
            ChatEventRetention::default(),
        )?);
        let service =
            echo_agent_app_core::api::conversation_input::ConversationInputService::new(log);
        let address = conversation_input_address("workspace-1", "conversation-failure");
        let persisted = service
            .submit(
                address.clone(),
                "input-live-failure".to_string(),
                "ambiguous guidance".to_string(),
                Vec::new(),
            )
            .await?;
        let frontier = service.list(&address).await?;
        let started = service
            .dispatch_selected(
                persisted.identity,
                frontier.queue_revision,
                "turn-live-failure".to_string(),
            )
            .await?;
        let attempt = conversation_input_attempt(&started)?;
        let control = echo_agent_app_core::api::foreground_turn::ForegroundTurnControl::default();
        let lease = control.begin_scoped(
            "workspace-1",
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
            "conversation-failure",
            "turn-live-failure",
        )?;
        let waiter = control.settlement_waiter_scoped(
            "workspace-1",
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
            "conversation-failure",
            "turn-live-failure",
        )?;
        let observer_service = service.clone();
        let observer_attempt = attempt.clone();
        let projector_service = service.clone();
        let projector_attempt = attempt;
        let projector: echo_agent_app_core::api::foreground_turn::ForegroundTerminalProjector =
            Arc::new(move |outcome| {
                let service = projector_service.clone();
                let attempt = projector_attempt.clone();
                Box::pin(async move {
                    settle_gui_input_attempt(&service, &attempt, &outcome)
                        .await
                        .map(|_| ())
                })
            });
        control.supervise_input_lifecycle_scoped(
            "workspace-1",
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
            "conversation-failure",
            "turn-live-failure",
            async move {
                let reason = "injected permanent live observer failure".to_string();
                observer_service
                    .recovery_required_with_drain(observer_attempt, reason.clone(), false)
                    .await
                    .map_err(|error| error.to_string())?;
                Err(reason)
            },
            projector,
        )?;

        let settlement = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            lease.settle_after_observers(
                echo_agent_app_core::api::chat_driver::TurnOutcome::Completed,
            ),
        )
        .await
        .map_err(|_| std::io::Error::other("GUI observer settlement exceeded its bound"))??;
        assert!(matches!(
            settlement.outcome,
            echo_agent_app_core::api::chat_driver::TurnOutcome::Failed(_)
        ));
        let observed = tokio::time::timeout(std::time::Duration::from_secs(1), waiter.wait())
            .await
            .map_err(|_| std::io::Error::other("GUI settlement waiter exceeded its bound"))??;
        assert_eq!(observed, settlement);
        assert!(service.list(&address).await?.items.is_empty());
        tokio::time::timeout(std::time::Duration::from_secs(1), control.shutdown())
            .await
            .map_err(|_| std::io::Error::other("GUI shutdown waited forever on observer debt"))??;
        assert!(!control.has_active_turns());
        Ok(())
    }

    #[test]
    fn tauri_renderer_forwards_the_exact_journal_envelope() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = TestDir::new()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
        let log = Arc::new(ChatEventLog::open(
            temp.path().join("chat"),
            ChatEventRetention::default(),
        )?);
        let captured = Arc::new(StdMutex::new(None::<serde_json::Value>));
        let captured_for_emit = captured.clone();
        let renderer: Arc<dyn ChatSink> = Arc::new(TauriChatSink::without_app(Arc::new(
            move |envelope| match serde_json::to_value(envelope) {
                Ok(value) => {
                    *lock_std(&captured_for_emit, "captured Tauri chat envelope") = Some(value);
                    true
                }
                Err(_) => false,
            },
        )));
        let sink = bind_surface_chat_sink(
            ChatSurface::Gui,
            renderer,
            log.clone(),
            repository,
            "workspace-1",
            Some("conversation-wire".to_string()),
            "root-message",
        );
        let identity = EventIdentity::for_chat(
            Some("conversation-wire".to_string()),
            "turn-wire",
            "root-message",
            None,
        )?;
        let event = EventEnvelope::new(
            &identity,
            1,
            None,
            AgentEvent::ToolCall {
                call_id: "call-wire".to_string(),
                invocation: invocation(),
            },
        )?;

        assert!(sink.on_event(ChatDriverEvent::Agent(Box::new(event))));
        let emitted = lock_std(&captured, "captured Tauri chat envelope")
            .clone()
            .ok_or_else(|| std::io::Error::other("Tauri renderer emitted no envelope"))?;
        let replay = log.replay("workspace-1", Some("conversation-wire"), "root-message", 0)?;
        let persisted = replay
            .events
            .first()
            .ok_or_else(|| std::io::Error::other("journal replay returned no envelope"))?;
        assert_eq!(emitted, serde_json::to_value(persisted)?);
        Ok(())
    }

    #[test]
    fn failed_tool_projection_emit_preserves_terminal_hydration_and_exact_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = TestDir::new()?;
        let tool_root = temp.path().join("tools");
        let repository = Arc::new(ToolExecutionRepository::open(&tool_root)?);
        let log = Arc::new(ChatEventLog::open(
            temp.path().join("chat"),
            ChatEventRetention::default(),
        )?);
        let projection_count = Arc::new(AtomicUsize::new(0));
        let observed_projection_count = projection_count.clone();
        let envelope_count = Arc::new(AtomicUsize::new(0));
        let observed_envelope_count = envelope_count.clone();
        let renderer: Arc<dyn ChatSink> = Arc::new(TauriChatSink::without_app_with_projection(
            Arc::new(move |_| {
                observed_envelope_count.fetch_add(1, Ordering::SeqCst);
                true
            }),
            Arc::new(move |_| observed_projection_count.fetch_add(1, Ordering::SeqCst) == 0),
        ));
        let sink = bind_surface_chat_sink(
            ChatSurface::Gui,
            renderer,
            log,
            repository.clone(),
            "workspace-1",
            Some("conversation-1".to_string()),
            "message-1",
        );
        let identity = EventIdentity::for_chat(
            Some("conversation-1".to_string()),
            "turn-1",
            "message-1",
            None,
        )?;
        let original_invocation = invocation();
        let owner = echo_agent_app_core::api::tool_execution::ToolExecutionOwner::Chat {
            message_id: "message-1".into(),
        };
        // The execution producer saves the original fact before the UI observes it.
        repository.project_start(
            "workspace-1",
            owner.clone(),
            Some("conversation-1"),
            identity.run_id.as_ref().map(|run_id| run_id.as_str()),
            "call-1",
            &original_invocation,
        )?;
        let call = EventEnvelope::new(
            &identity,
            1,
            None,
            AgentEvent::ToolCall {
                call_id: "call-1".to_string(),
                invocation: original_invocation,
            },
        )?;
        assert!(sink.on_event(ChatDriverEvent::Agent(Box::new(call))));
        let original_result = ToolResult::success("complete output")
            .with_meta("duration_ms", "10")
            .with_truncated(true);
        repository.project_finish("workspace-1", &owner, "call-1", &original_result)?;
        let result = EventEnvelope::new(
            &identity,
            2,
            None,
            AgentEvent::ToolResult {
                call_id: "call-1".to_string(),
                name: "sandbox_shell".to_string(),
                result: original_result,
            },
        )?;
        assert!(sink.on_event(ChatDriverEvent::Agent(Box::new(result))));
        assert_eq!(projection_count.load(Ordering::SeqCst), 2);
        assert_eq!(envelope_count.load(Ordering::SeqCst), 2);

        let detail_ref = repository
            .summaries_for_conversation("workspace-1", "conversation-1")
            .into_iter()
            .find(|summary| summary.call_id == "call-1")
            .ok_or_else(|| std::io::Error::other("tool result projection missing"))?
            .detail_ref;
        drop(sink);
        drop(repository);

        let rebound = ToolExecutionRepository::open(tool_root)?;
        let summary = rebound
            .summaries_for_conversation("workspace-1", "conversation-1")
            .into_iter()
            .find(|summary| summary.call_id == "call-1")
            .ok_or_else(|| std::io::Error::other("tool result did not survive reopen"))?;
        assert_eq!(summary.status, ToolExecutionStatus::Succeeded);
        let detail = rebound.detail_manifest("workspace-1", &detail_ref)?;
        let result = detail
            .result
            .as_ref()
            .ok_or_else(|| std::io::Error::other("canonical result missing after reopen"))?;
        assert!(result.truncated);
        assert_eq!(
            result.metadata.get("duration_ms").map(String::as_str),
            Some("10")
        );
        Ok(())
    }

    #[test]
    fn retained_replay_observes_saved_detail_without_reconstructing_missing_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = TestDir::new()?;
        let log = ChatEventLog::open(temp.path().join("chat"), ChatEventRetention::default())?;
        let identity = EventIdentity::for_chat(
            Some("conversation-replay".to_string()),
            "turn-replay",
            "root-replay",
            None,
        )?;
        for (sequence, event) in [
            (
                1,
                AgentEvent::ToolCall {
                    call_id: "call-replay".to_string(),
                    invocation: invocation(),
                },
            ),
            (
                2,
                AgentEvent::ToolResult {
                    call_id: "call-replay".to_string(),
                    name: "sandbox_shell".to_string(),
                    result: ToolResult::success("replayed output")
                        .with_meta("artifact_path", "/tmp/replayed-output.txt"),
                },
            ),
        ] {
            let envelope = EventEnvelope::new(&identity, sequence, None, event)?;
            log.append(
                "workspace-1",
                Some("conversation-replay"),
                "root-replay",
                ChatDriverEvent::Agent(Box::new(envelope)),
            )?;
        }

        let repository = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
        let replay = log.replay("workspace-1", Some("conversation-replay"), "root-replay", 0)?;
        let owner = echo_agent_app_core::api::tool_execution::ToolExecutionOwner::Chat {
            message_id: "root-replay".into(),
        };
        // Original execution facts are seeded for this observer unit. Retained
        // UI events do not reconstruct missing business rows or execute work.
        let saved = repository.project_start(
            "workspace-1",
            owner.clone(),
            Some("conversation-replay"),
            None,
            "call-replay",
            &invocation(),
        )?;
        repository.project_finish(
            "workspace-1",
            &owner,
            "call-replay",
            &ToolResult::success("replayed output")
                .with_meta("artifact_path", "/tmp/replayed-output.txt"),
        )?;
        let canonical_before = serde_json::to_vec(&serde_json::to_value(
            repository.detail_manifest("workspace-1", &saved.summary.detail_ref)?,
        )?)?;
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        for _ in 0..2 {
            projector.rebuild_from_retained(&replay.events)?;
            assert_eq!(
                serde_json::to_vec(&serde_json::to_value(
                    repository.detail_manifest("workspace-1", &saved.summary.detail_ref)?
                )?)?,
                canonical_before,
                "retained notification replay must preserve the entire canonical value"
            );
        }
        let missing = Arc::new(ToolExecutionRepository::open(
            temp.path().join("missing-tools"),
        )?);
        let missing_projector = ToolExecutionProjector::new(missing.clone(), None);
        for _ in 0..2 {
            missing_projector.rebuild_from_retained(&replay.events)?;
            assert!(
                missing
                    .summaries_for_conversation("workspace-1", "conversation-replay")
                    .is_empty(),
                "retained events cannot rebuild a missing tool repository"
            );
        }

        let summaries = repository.summaries_for_conversation("workspace-1", "conversation-replay");
        assert_eq!(summaries.len(), 1);
        let summary = summaries
            .first()
            .ok_or_else(|| std::io::Error::other("replayed tool detail missing"))?;
        assert_eq!(summary.status, ToolExecutionStatus::Succeeded);
        let detail = repository.detail_manifest("workspace-1", &summary.detail_ref)?;
        let result = detail
            .result
            .ok_or_else(|| std::io::Error::other("replayed canonical result missing"))?;
        assert_eq!(result.output, "replayed output");
        assert_eq!(
            result.metadata.get("artifact_path").map(String::as_str),
            Some("/tmp/replayed-output.txt")
        );
        Ok(())
    }
    #[tokio::test]
    async fn unavailable_paired_gui_does_not_fail_the_original_channel_turn() -> anyhow::Result<()>
    {
        use echo_agent_app_core::api::hitl::{
            ChannelGuiHitlFactory, ChannelHumanLoopEntry, ChannelHumanLoopProvider,
            ChannelHumanLoopResolution, HitlScopeResolver,
        };
        for kind in [
            echo_agent::human_loop::HumanLoopKind::Approval,
            echo_agent::human_loop::HumanLoopKind::Input,
            echo_agent::human_loop::HumanLoopKind::Selection,
        ] {
            let temp = TestDir::new()?;
            let log = Arc::new(ChatEventLog::open(
                temp.path().join("chat"),
                ChatEventRetention::default(),
            )?);
            let repository = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
            let root = Uuid::new_v4().to_string();
            let scope = HitlRequestScope {
                workspace_id: Some("original-workspace".into()),
                conversation_id: Some("original-conversation".into()),
                root_turn_id: Some(root.clone()),
                turn_id: Some(root.clone()),
                channel_id: Some("qqbot".into()),
                ..Default::default()
            };
            let original_scope = scope.clone();
            let resolver: HitlScopeResolver = Arc::new(move || Ok(original_scope.clone()));
            let renderer: Arc<dyn ChatSink> =
                Arc::new(TauriChatSink::without_app(Arc::new(|_| false)));
            let sink = bind_surface_chat_sink(
                ChatSurface::Gui,
                renderer,
                log.clone(),
                repository,
                "original-workspace",
                Some("original-conversation".into()),
                &root,
            );
            let gui = Arc::new(
                TauriHumanLoopHandler::new(sink, root.clone(), scope.clone())
                    .with_scope_resolver(resolver.clone()),
            );
            let factory: ChannelGuiHitlFactory = Arc::new(move |_, _, _| Ok(gui.clone()));
            let im =
                Arc::new(ChannelHumanLoopProvider::new().with_scope_resolver(resolver.clone()));
            let mut prompts = im.subscribe_prompts();
            let entry = Arc::new(ChannelHumanLoopEntry::new(
                im.clone(),
                Arc::new(StdMutex::new(Some(factory))),
                resolver,
            ));
            let (request, answer) = match kind {
                echo_agent::human_loop::HumanLoopKind::Approval => (
                    HumanLoopRequest::approval("read", serde_json::json!({})),
                    "y",
                ),
                echo_agent::human_loop::HumanLoopKind::Input => {
                    (HumanLoopRequest::input("中文🙂"), "中文🙂")
                }
                echo_agent::human_loop::HumanLoopKind::Selection => (
                    HumanLoopRequest::selection("task", "choose", vec!["Continue".into()]),
                    "1",
                ),
            };
            let waiting = tokio::spawn(async move { entry.request(request).await });
            let prompt =
                tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
            // Require the actual failed GUI delivery to have committed its
            // original waiting projection before answering through the IM FIFO.
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let replay = log.replay(
                        "original-workspace",
                        Some("original-conversation"),
                        &root,
                        0,
                    )?;
                    if !replay.events.is_empty() {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await??;
            let target = prompt
                .split_whitespace()
                .skip_while(|word| *word != "/reply")
                .nth(1)
                .ok_or_else(|| anyhow::anyhow!("original response target missing"))?;
            assert!(matches!(
                im.try_resolve_message(&format!("/reply {target} {answer}")),
                ChannelHumanLoopResolution::Resolved(_)
            ));
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await???;
            assert!(matches!(
                (&kind, result),
                (
                    echo_agent::human_loop::HumanLoopKind::Approval,
                    HumanLoopResponse::Approved
                ) | (
                    echo_agent::human_loop::HumanLoopKind::Input,
                    HumanLoopResponse::Text(_)
                ) | (
                    echo_agent::human_loop::HumanLoopKind::Selection,
                    HumanLoopResponse::Selection { .. }
                )
            ));
            let replay = log.replay(
                "original-workspace",
                Some("original-conversation"),
                &root,
                0,
            )?;
            assert!(replay.events.iter().all(|event| !matches!(&event.payload,
                ChatDriverEvent::TurnStatus { status } if status == "failed")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn child_hitl_real_sql_observer_and_original_sender_complete_once()
    -> Result<(), Box<dyn std::error::Error>> {
        for (request, response) in [
            (
                HumanLoopRequest::approval("read", serde_json::json!({})),
                PendingResponse::Approval {
                    approved: true,
                    reason: None,
                    scope: None,
                },
            ),
            (
                HumanLoopRequest::input("子调用需要确认🙂"),
                PendingResponse::Input {
                    text: "原回答🙂".into(),
                },
            ),
            (
                HumanLoopRequest::selection("task", "choose", vec!["Continue".into()]),
                PendingResponse::Selection {
                    selection: "Continue".into(),
                    instructions: None,
                },
            ),
        ] {
            let temp = TestDir::new()?;
            let log = Arc::new(ChatEventLog::open(
                temp.path().join("chat"),
                ChatEventRetention::default(),
            )?);
            let tools = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
            let root = format!("child-execution-{}", Uuid::new_v4());
            let scope = HitlRequestScope {
                workspace_id: Some("child-workspace".into()),
                host_generation: Some("original-host".into()),
                conversation_id: Some("child-conversation".into()),
                root_turn_id: Some(root.clone()),
                turn_id: Some(root.clone()),
                run_id: Some("original-parent-run".into()),
                task_id: request.task_id.clone(),
                ..Default::default()
            };
            let delivered = Arc::new(StdMutex::new(Vec::<ChatEventEnvelope>::new()));
            let capture = delivered.clone();
            let renderer: Arc<dyn ChatSink> =
                Arc::new(TauriChatSink::without_app(Arc::new(move |event| {
                    lock_std(&capture, "child observer").push(event.clone());
                    true
                })));
            let sink = bind_surface_chat_sink(
                ChatSurface::Gui,
                renderer,
                log.clone(),
                tools,
                "child-workspace",
                Some("child-conversation".into()),
                &root,
            );
            let handler = Arc::new(
                TauriHumanLoopHandler::new(sink, root.clone(), scope.clone())
                    .with_journal(log.clone()),
            );
            let waiting = tokio::spawn(async move { handler.request(request).await });
            let identity = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    let identity = {
                        let pending = lock_std(&PENDING_RESPONSES, "child pending request");
                        pending
                            .values()
                            .find(|pending| pending.identity.scope == scope)
                            .map(|pending| pending.identity.clone())
                    };
                    if let Some(identity) = identity {
                        break identity;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            let mut foreign = identity.clone();
            foreign.scope.conversation_id = Some("parent-conversation".into());
            assert!(take_pending_hitl(&foreign, identity.kind, &response).is_err());
            let admitted = take_pending_hitl(&identity, identity.kind, &response)?;
            admitted
                .tx
                .send(response)
                .map_err(|_| "original child sender ended")?;
            let answer =
                tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await???;
            assert!(matches!(
                answer,
                HumanLoopResponse::Approved
                    | HumanLoopResponse::Text(_)
                    | HumanLoopResponse::Selection { .. }
            ));
            let seen = lock_std(&delivered, "child observer");
            assert!(
                seen.iter()
                    .all(|envelope| envelope.conversation_id.as_deref()
                        == Some("child-conversation"))
            );
            let replay = log.replay("child-workspace", Some("child-conversation"), &root, 0)?;
            let requests = replay
                .events
                .iter()
                .filter(|event| {
                    matches!(
                        &event.payload,
                        ChatDriverEvent::ApprovalRequest { .. }
                            | ChatDriverEvent::InputRequest { .. }
                            | ChatDriverEvent::SelectionRequest { .. }
                    )
                })
                .count();
            assert_eq!(
                requests, 1,
                "child request must have one original SQL writer"
            );
            assert!(
                log.replay("child-workspace", Some("parent-conversation"), &root, 0)?
                    .events
                    .is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn failed_durable_hitl_delivery_is_rejected_before_waiting()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = TestDir::new()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path().join("tools"))?);
        let log = Arc::new(ChatEventLog::open(
            temp.path().join("chat"),
            ChatEventRetention::default(),
        )?);
        let renderer: Arc<dyn ChatSink> = Arc::new(TauriChatSink::without_app(Arc::new(|_| false)));
        let sink = bind_surface_chat_sink(
            ChatSurface::Gui,
            renderer,
            log.clone(),
            repository,
            "workspace-1",
            Some("conversation-hitl".to_string()),
            "root-hitl",
        );

        let result = deliver_hitl_request(
            "waiting_input",
            ChatDriverEvent::InputRequest {
                request_id: "request-hitl".to_string(),
                identity: None,
                prompt: "input".to_string(),
            },
            &sink,
            true,
        );
        assert!(result.is_err());

        let replay = log.replay("workspace-1", Some("conversation-hitl"), "root-hitl", 0)?;
        let statuses = replay
            .events
            .iter()
            .filter_map(|envelope| match &envelope.payload {
                ChatDriverEvent::TurnStatus { status } => Some(status.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(statuses, vec!["waiting_input", "failed"]);
        assert!(
            replay
                .events
                .iter()
                .all(|envelope| !matches!(&envelope.payload, ChatDriverEvent::InputRequest { .. }))
        );
        Ok(())
    }
}

#[cfg(test)]
mod hitl_pending_tests {
    use super::*;

    #[derive(Default)]
    struct RequestSink(StdMutex<Vec<ChatDriverEvent>>);
    impl ChatSink for RequestSink {
        fn on_event(&self, event: ChatDriverEvent) -> bool {
            self.0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(event);
            true
        }
    }

    #[tokio::test]
    async fn gui_reply_uses_the_original_sql_pending_receipt()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let journal = Arc::new(ChatEventLog::open(
            directory.path(),
            echo_agent_app_core::api::chat_event_log::ChatEventRetention::default(),
        )?);
        for interrupt in [false, true] {
            let scope = HitlRequestScope {
                workspace_id: Some("gui-current".into()),
                conversation_id: Some("original-conversation".into()),
                root_turn_id: Some("original-root".into()),
                turn_id: Some("original-root".into()),
                ..Default::default()
            };
            let paired = pair_request(HumanLoopRequest::input("原确认内容🙂"), scope)?;
            let admission = journal.admit_hitl_request(&paired.identity, &paired.request)?;
            let (tx, mut response) = oneshot::channel();
            let _reservation = PendingResponseReservation::insert(
                PENDING_RESPONSES.clone(),
                paired.identity.response_target.clone(),
                PendingRequest {
                    expires_at: paired.deadline,
                    message_key: "original-root".into(),
                    identity: paired.identity.clone(),
                    selection_options: None,
                    authority: Some((journal.clone(), admission.receipt.clone())),
                    execution: None,
                    tx,
                },
                None,
            );
            if interrupt {
                let current = journal
                    .current_hitl_request(&paired.identity)?
                    .ok_or("current HITL request missing")?;
                assert!(journal.mark_hitl_request_unknown(&admission.receipt, current.revision)?);
                let denied = take_pending_hitl(
                    &paired.identity,
                    HitlRequestKind::Input,
                    &PendingResponse::Input {
                        text: "late answer".into(),
                    },
                );
                assert!(denied.is_err());
                assert!(matches!(
                    response.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
                assert!(
                    lock_std(&PENDING_RESPONSES, "pending GUI HITL responses")
                        .contains_key(&paired.identity.response_target)
                );
            } else {
                let pending = take_pending_hitl(
                    &paired.identity,
                    HitlRequestKind::Input,
                    &PendingResponse::Input {
                        text: "原回答🙂".into(),
                    },
                )?;
                assert!(
                    pending
                        .tx
                        .send(PendingResponse::Input {
                            text: "原回答🙂".into()
                        })
                        .is_ok()
                );
                assert!(
                    matches!(response.await?, PendingResponse::Input { text } if text == "原回答🙂")
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn direct_gui_provider_pairs_each_kind_inside_its_original_future()
    -> Result<(), Box<dyn std::error::Error>> {
        for kind in [
            HitlRequestKind::Approval,
            HitlRequestKind::Input,
            HitlRequestKind::Selection,
        ] {
            let sink = Arc::new(RequestSink::default());
            let root = Uuid::new_v4().to_string();
            let scope = HitlRequestScope {
                workspace_id: Some("workspace-original".to_string()),
                host_generation: Some("host-original".to_string()),
                conversation_id: Some("conversation-original".to_string()),
                root_turn_id: Some(root.clone()),
                turn_id: Some(root.clone()),
                ..Default::default()
            };
            let provider = Arc::new(TauriHumanLoopHandler::new(
                sink.clone(),
                root,
                scope.clone(),
            ));
            let mut request = match kind {
                HitlRequestKind::Approval => {
                    HumanLoopRequest::approval("read_file", serde_json::json!({"path":"x"}))
                }
                HitlRequestKind::Input => HumanLoopRequest::input("中文\n🙂"),
                HitlRequestKind::Selection => {
                    HumanLoopRequest::selection("task", "Choose", vec!["Continue".to_string()])
                }
            };
            let original_id = Uuid::new_v4().to_string();
            request.request_id = Some(original_id.clone());
            request.timeout = Some(std::time::Duration::from_secs(1));
            let actor = provider.clone();
            let future = tokio::spawn(async move { actor.request(request).await });
            let identity = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    let observed = sink
                        .0
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .iter()
                        .find_map(|event| match event {
                            ChatDriverEvent::ApprovalRequest { identity, .. }
                            | ChatDriverEvent::InputRequest { identity, .. }
                            | ChatDriverEvent::SelectionRequest { identity, .. } => {
                                identity.clone()
                            }
                            _ => None,
                        });
                    if let Some(identity) = observed {
                        break identity;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            assert_eq!(identity.request_id, original_id);
            assert!(!identity.response_target.is_empty());
            assert_eq!(identity.kind, kind);
            assert_eq!(identity.scope.workspace_id, scope.workspace_id);
            assert_eq!(identity.scope.host_generation, scope.host_generation);
            let answer = match kind {
                HitlRequestKind::Approval => PendingResponse::Approval {
                    approved: true,
                    reason: None,
                    scope: None,
                },
                HitlRequestKind::Input => PendingResponse::Input {
                    text: "中文\n🙂".to_string(),
                },
                HitlRequestKind::Selection => PendingResponse::Selection {
                    selection: "Continue".to_string(),
                    instructions: None,
                },
            };
            let pending = take_pending_hitl(&identity, kind, &answer)?;
            pending.tx.send(answer).map_err(|_| "provider expired")?;
            let response = future.await??;
            assert!(matches!(
                (kind, response),
                (HitlRequestKind::Approval, HumanLoopResponse::Approved)
                    | (HitlRequestKind::Input, HumanLoopResponse::Text(_))
                    | (
                        HitlRequestKind::Selection,
                        HumanLoopResponse::Selection { .. }
                    )
            ));
            assert!(sink.0.lock().unwrap_or_else(|error| error.into_inner()).iter().any(|event|
                matches!(event, ChatDriverEvent::HitlRequestReleased { identity: released, .. } if released == &identity)));
            let expected_outcome = if kind == HitlRequestKind::Approval {
                HitlRequestOutcome::Approved
            } else {
                HitlRequestOutcome::Answered
            };
            assert!(sink.0.lock().unwrap_or_else(|error| error.into_inner()).iter().any(|event|
                matches!(event, ChatDriverEvent::HitlRequestReleased { identity: released, outcome: Some(outcome) } if released == &identity && *outcome == expected_outcome)));
        }
        Ok(())
    }

    #[test]
    fn invalid_answers_leave_each_original_pending_request_available()
    -> Result<(), Box<dyn std::error::Error>> {
        for (kind, options, invalid, valid) in [
            (
                HitlRequestKind::Input,
                None,
                PendingResponse::Input {
                    text: " \n\t".to_string(),
                },
                PendingResponse::Input {
                    text: "中文\n🙂".to_string(),
                },
            ),
            (
                HitlRequestKind::Selection,
                Some(vec!["Continue".to_string()]),
                PendingResponse::Selection {
                    selection: "foreign option".to_string(),
                    instructions: None,
                },
                PendingResponse::Selection {
                    selection: "Continue".to_string(),
                    instructions: None,
                },
            ),
            (
                HitlRequestKind::Approval,
                None,
                PendingResponse::Approval {
                    approved: true,
                    reason: None,
                    scope: Some("unknown".to_string()),
                },
                PendingResponse::Approval {
                    approved: true,
                    reason: None,
                    scope: Some("session_tool".to_string()),
                },
            ),
        ] {
            let mut identity = test_identity(&Uuid::new_v4().to_string());
            identity.kind = kind;
            let (tx, mut receiver) = oneshot::channel();
            let _reservation = PendingResponseReservation::insert(
                PENDING_RESPONSES.clone(),
                identity.response_target.clone(),
                PendingRequest {
                    expires_at: tokio::time::Instant::now() + std::time::Duration::from_secs(300),
                    message_key: identity.request_id.clone(),
                    identity: identity.clone(),
                    selection_options: options,
                    authority: None,
                    execution: None,
                    tx,
                },
                None,
            );
            assert!(take_pending_hitl(&identity, kind, &invalid).is_err());
            assert!(matches!(
                receiver.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            let original = take_pending_hitl(&identity, kind, &valid)?;
            original
                .tx
                .send(valid)
                .map_err(|_| "original pending receiver expired")?;
            assert!(receiver.try_recv().is_ok());
            assert!(take_pending_hitl(&identity, kind, &invalid).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn direct_gui_input_timeout_is_not_empty_text()
    -> Result<(), echo_agent::error::ReactError> {
        let provider = TauriHumanLoopHandler::new(
            Arc::new(RequestSink::default()),
            "timeout".to_string(),
            HitlRequestScope::default(),
        );
        let mut request = HumanLoopRequest::input("input");
        request.timeout = Some(std::time::Duration::from_millis(1));
        assert!(matches!(
            provider.request(request).await?,
            HumanLoopResponse::Timeout
        ));
        Ok(())
    }

    #[test]
    fn old_target_foreign_scope_and_wrong_kind_do_not_remove_a_reused_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = Uuid::new_v4().to_string();
        let mut original = test_identity(&id);
        original.response_target = Uuid::new_v4().to_string();
        let mut current = original.clone();
        current.response_target = Uuid::new_v4().to_string();
        let (tx, mut receiver) = oneshot::channel();
        let _reservation = PendingResponseReservation::insert(
            PENDING_RESPONSES.clone(),
            current.response_target.clone(),
            PendingRequest {
                expires_at: tokio::time::Instant::now() + std::time::Duration::from_secs(300),
                message_key: id,
                identity: current.clone(),
                selection_options: None,
                authority: None,
                execution: None,
                tx,
            },
            None,
        );
        assert!(
            take_pending_hitl(
                &original,
                HitlRequestKind::Input,
                &PendingResponse::Input {
                    text: "answer".to_string()
                }
            )
            .is_err()
        );
        let mut foreign = current.clone();
        foreign.scope.host_generation = Some("another-generation".to_string());
        assert!(
            take_pending_hitl(
                &foreign,
                HitlRequestKind::Input,
                &PendingResponse::Input {
                    text: "answer".to_string()
                }
            )
            .is_err()
        );
        assert!(
            take_pending_hitl(
                &current,
                HitlRequestKind::Approval,
                &PendingResponse::Input {
                    text: "answer".to_string()
                }
            )
            .is_err()
        );
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let request = take_pending_hitl(
            &current,
            HitlRequestKind::Input,
            &PendingResponse::Input {
                text: "answer".to_string(),
            },
        )?;
        request
            .tx
            .send(PendingResponse::Input {
                text: "中文\n🙂".to_string(),
            })
            .map_err(|_| "receiver expired")?;
        assert!(
            matches!(receiver.try_recv()?, PendingResponse::Input { text } if text == "中文\n🙂")
        );
        Ok(())
    }
    #[tokio::test]
    async fn gui_reply_rejects_original_expired_deadline_before_timer_cleanup() -> anyhow::Result<()>
    {
        let mut identity = test_identity(&Uuid::new_v4().to_string());
        identity.kind = HitlRequestKind::Approval;
        let (tx, mut receiver) = oneshot::channel();
        let _reservation = PendingResponseReservation::insert(
            PENDING_RESPONSES.clone(),
            identity.response_target.clone(),
            PendingRequest {
                expires_at: tokio::time::Instant::now(),
                message_key: identity.request_id.clone(),
                identity: identity.clone(),
                selection_options: None,
                authority: None,
                execution: None,
                tx,
            },
            None,
        );
        assert!(matches!(
            take_pending_hitl(
                &identity,
                HitlRequestKind::Approval,
                &PendingResponse::Approval {
                    approved: true,
                    reason: None,
                    scope: None
                }
            ),
            Err(IpcError::NotFound(_))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        Ok(())
    }

    fn test_identity(id: &str) -> HitlRequestIdentity {
        HitlRequestIdentity {
            request_id: id.to_string(),
            response_target: id.to_string(),
            kind: HitlRequestKind::Input,
            scope: HitlRequestScope {
                workspace_id: Some("test-workspace".to_string()),
                conversation_id: Some("test-conversation".to_string()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn dropping_reservation_removes_pending_request_and_cancels_sender()
    -> Result<(), Box<dyn std::error::Error>> {
        let pending = Arc::new(StdMutex::new(HashMap::new()));
        let (sender, mut receiver) = oneshot::channel();
        let reservation = PendingResponseReservation::insert(
            pending.clone(),
            "request-1".to_string(),
            PendingRequest {
                expires_at: tokio::time::Instant::now() + std::time::Duration::from_secs(300),
                message_key: "root-message".to_string(),
                identity: test_identity("request-1"),
                selection_options: None,
                authority: None,
                execution: None,
                tx: sender,
            },
            None,
        );
        assert_eq!(
            lock_std(&pending, "test pending GUI HITL responses").len(),
            1
        );

        drop(reservation);

        assert!(lock_std(&pending, "test pending GUI HITL responses").is_empty());
        assert!(matches!(
            receiver.try_recv()?,
            PendingResponse::Cancelled { reason }
                if reason == "HITL request owner was cancelled"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn explicit_cancellation_rejects_matching_pending_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let request_id = Uuid::new_v4().to_string();
        let message_key = format!("root-{}", Uuid::new_v4());
        let (sender, receiver) = oneshot::channel();
        lock_std(&PENDING_RESPONSES, "test pending GUI HITL responses").insert(
            request_id.clone(),
            PendingRequest {
                expires_at: tokio::time::Instant::now() + std::time::Duration::from_secs(300),
                message_key: message_key.clone(),
                identity: test_identity(&request_id),
                selection_options: None,
                authority: None,
                execution: None,
                tx: sender,
            },
        );

        assert_eq!(
            cancel_pending_hitl(
                "test-workspace",
                "test-conversation",
                Some(&message_key),
                "task run paused"
            )
            .await,
            1
        );
        assert!(matches!(
            receiver.await?,
            PendingResponse::Cancelled { reason } if reason == "task run paused"
        ));
        Ok(())
    }
}

#[cfg(test)]
mod execution_projector_tests {
    use super::*;
    use echo_agent_app_core::api::tasks::task_runtime::types::RuntimeEventKind;
    use echo_agent_app_core::api::tasks::task_runtime::{
        AttendedMode, DomainProfile, TaskRuntimeStore,
    };
    use echo_agent_app_core::api::tool_execution::ToolExecutionStatus;
    use std::path::{Path, PathBuf};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!(
                "eko-task-runtime-tool-projector-{}",
                Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path)?;
            Ok(Self(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                eprintln!("failed to clean projector test directory: {error}");
            }
        }
    }

    #[test]
    fn task_runtime_tool_observer_preserves_saved_results_and_leaves_unsettled_calls_running()
    -> Result<(), Box<dyn std::error::Error>> {
        use echo_agent::agent::ToolInvocation;
        use echo_agent::tools::ToolResult;
        use echo_agent_app_core::api::tool_execution::{
            ToolExecutionDetailChannel, ToolExecutionOwner,
        };

        let temp = TestDir::new()?;
        let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
            temp.path().join("state.sqlite"),
            "tool-projector-fixture",
            "workspace-1",
        )?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "workspace-1",
        )?);
        let repository = Arc::new(ToolExecutionRepository::from_database(database.clone())?);
        let chat_events = Arc::new(ChatEventLog::from_database(database)?);
        runtime.create_run(
            "run-1",
            "workspace-1",
            "conversation-1",
            "message-1",
            DomainProfile::General,
            "analyze project",
            "",
            AttendedMode::Attended,
        )?;
        let projector =
            TauriExecutionProjector::without_app(chat_events.clone(), repository.clone(), runtime);
        let execution_id = "invocation-1";
        let owner = ToolExecutionOwner::Subagent {
            subagent_run_id: execution_id.into(),
        };
        let invocation = ToolInvocation {
            requested_name: "read_file".into(),
            requested_args: serde_json::json!({"path":"src/main.rs"}),
            name: "read_file".into(),
            args: serde_json::json!({"path":"src/main.rs"}),
            rewrites: Vec::new(),
        };
        let mut canonical = ToolResult::success("main output")
            .with_meta("source", "canonical-result")
            .with_data(serde_json::json!({"opaque":"original🙂", "integer":u64::MAX}));
        canonical.mime_type = Some("text/plain".into());
        // This is an observer unit: prepare facts through the original Repo
        // API. It does not prove production execution or physical EOF.
        let started = repository.project_start(
            "workspace-1",
            owner.clone(),
            Some("conversation-1"),
            Some("run-1"),
            "call-1",
            &invocation,
        )?;
        repository.project_stream(
            "workspace-1",
            &owner,
            "call-1",
            ToolExecutionDetailChannel::Stdout,
            "main output",
        )?;
        repository.project_finish("workspace-1", &owner, "call-1", &canonical)?;
        let before = serde_json::to_value(
            repository.detail_manifest("workspace-1", &started.summary.detail_ref)?,
        )?;

        projector.emit(
            ExecEvent::invocation(
                "workspace-1",
                "conversation-1",
                "run-1",
                execution_id,
                RuntimeEventKind::ToolStarted,
                serde_json::json!({"call_id":"call-1", "invocation":invocation}),
            )
            .with_agent("explorer"),
        );
        projector.emit(ExecEvent::invocation("workspace-1", "conversation-1", "run-1", execution_id,
            RuntimeEventKind::ToolOutput, serde_json::json!({"call_id":"call-1", "name":"read_file", "channel":"stdout", "chunk":"main output"})));
        projector.emit(ExecEvent::invocation(
            "workspace-1",
            "conversation-1",
            "run-1",
            execution_id,
            RuntimeEventKind::ToolCompleted,
            serde_json::json!({"call_id":"call-1", "name":"read_file", "result":canonical}),
        ));

        let summaries = repository.summaries_for_conversation("workspace-1", "conversation-1");
        let completed = summaries
            .iter()
            .find(|summary| summary.call_id == "call-1")
            .ok_or_else(|| "missing completed tool summary".to_string())?;
        assert_eq!(completed.status, ToolExecutionStatus::Succeeded);
        assert_eq!(completed.run_id.as_deref(), Some("run-1"));
        let detail = repository.detail_manifest("workspace-1", &completed.detail_ref)?;
        assert_eq!(
            serde_json::to_value(&detail)?,
            before,
            "notifications must not change canonical facts"
        );
        let result = detail.result.as_ref().ok_or("saved result missing")?;
        assert_eq!(
            result.metadata.get("source").map(String::as_str),
            Some("canonical-result")
        );
        assert_eq!(result.mime_type.as_deref(), Some("text/plain"));
        assert_eq!(
            result.data,
            Some(serde_json::json!({"opaque":"original🙂", "integer":u64::MAX}))
        );
        let output = repository.read_output("workspace-1", &completed.detail_ref, None, 1024)?;
        assert_eq!(
            output.chunks.len(),
            1,
            "output notification cannot append a second stream chunk"
        );
        assert_eq!(
            output.chunks.first().map(|chunk| chunk.text.as_str()),
            Some("main output")
        );
        assert_eq!(
            output.chunks.first().map(|chunk| &chunk.channel),
            Some(&ToolExecutionDetailChannel::Stdout)
        );
        assert!(output.complete);

        let pending = ToolInvocation {
            requested_name: "shell".into(),
            requested_args: serde_json::json!({"command":"sleep 1"}),
            name: "shell".into(),
            args: serde_json::json!({"command":"sleep 1"}),
            rewrites: Vec::new(),
        };
        let unsettled = repository.project_start(
            "workspace-1",
            owner.clone(),
            Some("conversation-1"),
            Some("run-1"),
            "call-2",
            &pending,
        )?;
        projector.emit(ExecEvent::invocation(
            "workspace-1",
            "conversation-1",
            "run-1",
            execution_id,
            RuntimeEventKind::ToolStarted,
            serde_json::json!({"call_id":"call-2", "invocation":pending}),
        ));
        projector.emit(ExecEvent::invocation(
            "workspace-1",
            "conversation-1",
            "run-1",
            execution_id,
            RuntimeEventKind::Completed,
            serde_json::json!({}),
        ));
        let still_running =
            repository.detail_manifest("workspace-1", &unsettled.summary.detail_ref)?;
        assert_eq!(
            still_running.status,
            ToolExecutionStatus::Running,
            "parent terminal notification cannot settle a physical tool"
        );
        assert!(still_running.result.is_none());
        assert_eq!(
            chat_events
                .replay("workspace-1", Some("conversation-1"), "message-1", 0)?
                .events
                .len(),
            5
        );

        // Only a fact saved by the original owner changes the tool's state.
        // This seed represents an unknown outcome, never a synthetic success.
        repository.terminate_orphan(
            "workspace-1",
            &owner,
            "call-2",
            ToolExecutionStatus::Unknown,
        )?;
        projector.emit(ExecEvent::invocation(
            "workspace-1",
            "conversation-1",
            "run-1",
            execution_id,
            RuntimeEventKind::Completed,
            serde_json::json!({}),
        ));
        let orphaned = repository.detail_manifest("workspace-1", &unsettled.summary.detail_ref)?;
        assert_eq!(orphaned.status, ToolExecutionStatus::Unknown);
        assert!(orphaned.result.is_none());
        assert_eq!(
            chat_events
                .replay("workspace-1", Some("conversation-1"), "message-1", 0)?
                .events
                .len(),
            6
        );
        Ok(())
    }
}
#[cfg(test)]
mod foreground_turn_command_tests {
    use super::*;
    use echo_agent_app_core::api::foreground_turn::{ForegroundTurnControl, ForegroundTurnSurface};

    #[test]
    fn side_initial_request_enables_restore_and_terminal_idempotency_only() -> Result<(), String> {
        let request = SendChatMessageRequest::side_initial(
            "workspace-1".to_string(),
            "side-1".to_string(),
            "side-start:group-1".to_string(),
            "investigate".to_string(),
        );
        assert!(request.terminal_duplicate_ok);
        assert!(request.restore_transcript_before_turn);
        assert_eq!(request.message_key.as_deref(), Some("side-start:group-1"));
        assert_eq!(request.conversation_id.as_deref(), Some("side-1"));
        let ordinary: SendChatMessageRequest = serde_json::from_value(serde_json::json!({
            "workspaceId": "workspace-1",
            "message": "hello",
            "conversationId": "conversation-1"
        }))
        .map_err(|error| error.to_string())?;
        assert!(!ordinary.terminal_duplicate_ok);
        assert!(!ordinary.restore_transcript_before_turn);
        Ok(())
    }

    #[tokio::test]
    async fn active_snapshot_returns_real_message_scope_without_product_conversation()
    -> Result<(), Box<dyn std::error::Error>> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin(ForegroundTurnSurface::Gui, "message:turn-1", "turn-1")?;
        let snapshot = select_active_chat_turn(&control, "global", None)?
            .ok_or_else(|| "missing active snapshot".to_string())?;
        assert_eq!(snapshot.conversation_id, "message:turn-1");
        assert_eq!(snapshot.root_turn_id, "turn-1");
        assert_eq!(snapshot.active_turn_id, "turn-1");
        lease
            .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Completed)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn active_snapshot_requires_scope_when_multiple_gui_turns_exist()
    -> Result<(), Box<dyn std::error::Error>> {
        let control = ForegroundTurnControl::default();
        let first = control.begin(ForegroundTurnSurface::Gui, "conversation-1", "turn-1")?;
        let second = control.begin(ForegroundTurnSurface::Gui, "conversation-2", "turn-2")?;
        assert!(matches!(
            select_active_chat_turn(&control, "global", None),
            Err(IpcError::Validation(message))
                if message == "active_chat_turn_ambiguous:conversation_id_required"
        ));
        let snapshot = select_active_chat_turn(&control, "global", Some("conversation-2"))?
            .ok_or_else(|| "missing exact active snapshot".to_string())?;
        assert_eq!(snapshot.root_turn_id, "turn-2");
        assert_eq!(snapshot.active_turn_id, "turn-2");
        first
            .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Completed)
            .await?;
        second
            .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Completed)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn stop_is_idempotent_after_the_exact_gui_turn_settles()
    -> Result<(), Box<dyn std::error::Error>> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin_scoped(
            "workspace-1",
            ForegroundTurnSurface::Gui,
            "conversation-1",
            "turn-1",
        )?;
        lease
            .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Completed)
            .await?;

        let waiter = request_chat_cancel(&control, "workspace-1", "conversation-1", "turn-1")?;

        assert!(waiter.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn exact_conversation_lookup_and_cancel_include_agent_surface_turns()
    -> Result<(), Box<dyn std::error::Error>> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin_scoped(
            "workspace-1",
            ForegroundTurnSurface::Agent,
            "side-1",
            "agent-turn-1",
        )?;
        let snapshot = select_active_chat_turn(&control, "workspace-1", Some("side-1"))?
            .ok_or_else(|| "missing Agent surface turn".to_string())?;
        assert_eq!(snapshot.surface, ForegroundTurnSurface::Agent);

        let waiter = request_chat_cancel(&control, "workspace-1", "side-1", "agent-turn-1")?
            .ok_or_else(|| "missing Agent surface cancel waiter".to_string())?;
        assert!(lease.cancellation_token().is_cancelled());
        lease
            .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Cancelled)
            .await?;
        assert_eq!(
            waiter.wait().await?.outcome,
            echo_agent_app_core::api::chat_driver::TurnOutcome::Cancelled
        );
        Ok(())
    }

    #[tokio::test]
    async fn stop_still_rejects_a_stale_root_when_another_gui_turn_is_active()
    -> Result<(), Box<dyn std::error::Error>> {
        let control = ForegroundTurnControl::default();
        let lease = control.begin_scoped(
            "workspace-1",
            ForegroundTurnSurface::Gui,
            "conversation-1",
            "current-turn",
        )?;

        assert!(matches!(
            request_chat_cancel(
                &control,
                "workspace-1",
                "conversation-1",
                "stale-turn",
            ),
            Err(IpcError::Validation(message)) if message.contains("foreground turn mismatch")
        ));
        assert!(!lease.cancellation_token().is_cancelled());
        lease
            .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Completed)
            .await?;
        Ok(())
    }
}
