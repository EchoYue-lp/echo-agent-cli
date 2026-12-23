//! Per-sender HumanLoopProvider for text-based IM channels.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::{
    HitlRequestIdentity, HitlRequestScope, PairedHumanLoopProvider, PairedHumanLoopRequest,
    pair_request,
};
use echo_agent::human_loop::{
    ApprovalScope, HumanLoopKind, HumanLoopProvider, HumanLoopRequest, HumanLoopResponse,
};
use futures::future::BoxFuture;
use tokio::sync::{broadcast, oneshot};

struct PendingChannelRequest {
    request_id: String,
    // Immutable original wire rendering/options for this sender. Eligibility
    // comes from its canonical SQL receipt, not this transport copy.
    request: HumanLoopRequest,
    identity: HitlRequestIdentity,
    response_tx: oneshot::Sender<Result<HumanLoopResponse, echo_agent::error::ReactError>>,
    expires_at: tokio::time::Instant,
    cancelled: Arc<AtomicBool>,
    canonical: Option<CanonicalRequest>,
}

/// An immutable original-generation locator, not a pending-state mirror.
#[derive(Clone)]
struct CanonicalRequest {
    log: Arc<crate::chat_event_log::ChatEventLog>,
    receipt: crate::chat_event_log::HitlRequestReceipt,
}
impl CanonicalRequest {
    fn is_pending(&self) -> echo_agent::error::Result<bool> {
        self.log
            .hitl_request_is_pending(&self.receipt)
            .map_err(|error| {
                echo_agent::error::ReactError::Other(format!(
                    "original canonical HITL wait unavailable: {error}"
                ))
            })
    }
}
impl PendingChannelRequest {
    fn canonical_is_pending(&self) -> echo_agent::error::Result<bool> {
        self.canonical
            .as_ref()
            .map(CanonicalRequest::is_pending)
            .transpose()
            .map(|pending| pending.unwrap_or(true))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelHumanLoopResolution {
    NoPending,
    Resolved(String),
    Rejected(String),
}

struct ChannelHumanLoopState {
    accepting: bool,
    close_reason: Option<String>,
    pending: VecDeque<PendingChannelRequest>,
    reserved_ids: HashSet<String>,
    // Keep the original transport token until the paired owner's outcome
    // callback, which runs after the response sender leaves the queue.
    canonical_receipts: HashMap<String, CanonicalRequest>,
}

struct ChannelRequestReservation {
    state: Arc<Mutex<ChannelHumanLoopState>>,
    prompt_tx: broadcast::Sender<String>,
    request_id: String,
    active: bool,
}

impl ChannelRequestReservation {
    fn release(&mut self) {
        if !self.active {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let was_front = state
            .pending
            .front()
            .is_some_and(|request| request.request_id == self.request_id);
        if let Some(position) = state
            .pending
            .iter()
            .position(|request| request.request_id == self.request_id)
        {
            state.pending.remove(position);
        }
        state.reserved_ids.remove(&self.request_id);
        if was_front {
            ChannelHumanLoopProvider::publish_front_with(&self.prompt_tx, &state.pending);
        }
        self.active = false;
    }
}

impl Drop for ChannelRequestReservation {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(feature = "channels")]
struct ChannelPromptGuard {
    state: Arc<Mutex<ChannelHumanLoopState>>,
    identity: HitlRequestIdentity,
}
#[cfg(feature = "channels")]
impl std::fmt::Debug for ChannelPromptGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChannelPromptGuard")
    }
}
#[async_trait::async_trait]
#[cfg(feature = "channels")]
impl echo_agent::channels::OutboundSendObserver for ChannelPromptGuard {
    fn is_control(&self) -> bool {
        true
    }
    async fn started(&self) -> echo_agent::error::Result<bool> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let pending = state.pending.iter().find(|pending| {
            pending.identity == self.identity
                && !pending.response_tx.is_closed()
                && tokio::time::Instant::now() < pending.expires_at
        });
        match pending {
            Some(pending) if state.accepting => pending.canonical_is_pending(),
            _ => Ok(false),
        }
    }
    async fn before_network(&self) -> echo_agent::error::Result<bool> {
        self.started().await
    }
    async fn finished(
        &self,
        _outcome: echo_agent::channels::OutboundSendOutcome,
    ) -> echo_agent::error::Result<()> {
        Ok(())
    }
}

pub struct ChannelHumanLoopProvider {
    state: Arc<Mutex<ChannelHumanLoopState>>,
    prompt_tx: broadcast::Sender<String>,
    scope: HitlRequestScope,
    scope_resolver: Option<super::HitlScopeResolver>,
    journal: Option<Arc<crate::chat_event_log::ChatEventLog>>,
}

impl ChannelHumanLoopProvider {
    /// 从原 provider 的确切提示取得资格；不从文本重建 request/scope。
    #[cfg(feature = "channels")]
    pub(crate) fn prompt_guard(
        &self,
        prompt: &str,
        expected: Option<&super::HitlRequestScope>,
    ) -> Option<Arc<dyn echo_agent::channels::OutboundSendObserver>> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state
            .pending
            .iter()
            .find(|pending| {
                format_prompt(&pending.identity.response_target, &pending.request) == prompt
                    && expected.is_none_or(|scope| {
                        pending.identity.scope.workspace_id == scope.workspace_id
                            && pending.identity.scope.conversation_id == scope.conversation_id
                            && pending.identity.scope.root_turn_id == scope.root_turn_id
                    })
            })
            .filter(|pending| pending.canonical_is_pending().unwrap_or(false))
            .map(|pending| {
                Arc::new(ChannelPromptGuard {
                    state: self.state.clone(),
                    identity: pending.identity.clone(),
                }) as Arc<dyn echo_agent::channels::OutboundSendObserver>
            })
    }
    pub fn new() -> Self {
        let (prompt_tx, _) = broadcast::channel(8);
        Self {
            state: Arc::new(Mutex::new(ChannelHumanLoopState {
                accepting: true,
                close_reason: None,
                pending: VecDeque::new(),
                reserved_ids: HashSet::new(),
                canonical_receipts: HashMap::new(),
            })),
            prompt_tx,
            scope: HitlRequestScope::default(),
            scope_resolver: None,
            journal: None,
        }
    }

    pub fn with_scope(mut self, scope: HitlRequestScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_journal(mut self, journal: Arc<crate::chat_event_log::ChatEventLog>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Reuse the original pending requests and prompt transport while one
    /// admitted operation keeps its own immutable publication store.
    #[cfg(any(feature = "channels", test))]
    pub(crate) fn journal_view(&self, journal: Arc<crate::chat_event_log::ChatEventLog>) -> Self {
        Self {
            state: self.state.clone(),
            prompt_tx: self.prompt_tx.clone(),
            scope: self.scope.clone(),
            scope_resolver: self.scope_resolver.clone(),
            journal: Some(journal),
        }
    }

    #[cfg(feature = "channels")]
    pub(crate) fn entry_scope_resolver(&self) -> super::HitlScopeResolver {
        self.scope_resolver.clone().unwrap_or_else(|| {
            let scope = self.scope.clone();
            Arc::new(move || Ok(scope.clone()))
        })
    }

    pub fn with_scope_resolver(mut self, resolver: super::HitlScopeResolver) -> Self {
        self.scope_resolver = Some(resolver);
        self
    }

    fn request_scope(&self) -> Result<HitlRequestScope, echo_agent::error::ReactError> {
        let scope = match self.scope_resolver.as_ref() {
            Some(resolve) => resolve()?,
            None => self.scope.clone().with_current_runtime(),
        };
        super::invocation_request_scope(scope)
    }

    pub fn subscribe_prompts(&self) -> broadcast::Receiver<String> {
        self.prompt_tx.subscribe()
    }

    pub async fn reject_front(&self, reason: impl Into<String>) -> ChannelHumanLoopResolution {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_closed(&mut state.pending);
        if let Some(request) = state.pending.front() {
            match request.canonical_is_pending() {
                Ok(true) => {}
                Ok(false) => {
                    return ChannelHumanLoopResolution::Rejected(
                        "The original canonical request is no longer pending.".into(),
                    );
                }
                Err(error) => return ChannelHumanLoopResolution::Rejected(error.to_string()),
            }
        }
        let Some(request) = state.pending.pop_front() else {
            return ChannelHumanLoopResolution::NoPending;
        };
        let request_id = request.request_id;
        let delivered = request
            .response_tx
            .send(Ok(HumanLoopResponse::Rejected {
                reason: Some(reason.into()),
            }))
            .is_ok();
        self.publish_front(&state.pending);
        if delivered {
            ChannelHumanLoopResolution::Resolved(format!("Rejected request {request_id}."))
        } else {
            ChannelHumanLoopResolution::Rejected(
                "The pending request already expired; advanced to the next request.".to_string(),
            )
        }
    }

    pub async fn reject_all(&self, reason: impl Into<String>) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_closed(&mut state.pending);
        let reason = reason.into();
        let mut rejected = 0usize;
        while let Some(request) = state.pending.pop_front() {
            if !matches!(request.canonical_is_pending(), Ok(true)) {
                let _ = request
                    .response_tx
                    .send(Err(echo_agent::error::ReactError::Other(
                        "original canonical HITL wait is unavailable".into(),
                    )));
                continue;
            }
            request.cancelled.store(true, Ordering::Release);
            if request
                .response_tx
                .send(Err(echo_agent::error::ReactError::Other(reason.clone())))
                .is_ok()
            {
                rejected = rejected.saturating_add(1);
            }
        }
        rejected
    }

    /// Permanently close this per-session provider and reject every accepted
    /// request. Reservations remain live until each request future observes
    /// the rejection, so a duplicate ID cannot race channel teardown.
    pub fn close_now(&self, reason: impl Into<String>) -> usize {
        let reason = reason.into();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.accepting = false;
        state.close_reason = Some(reason.clone());
        Self::prune_closed(&mut state.pending);
        let mut rejected = 0usize;
        while let Some(request) = state.pending.pop_front() {
            if !matches!(request.canonical_is_pending(), Ok(true)) {
                let _ = request
                    .response_tx
                    .send(Err(echo_agent::error::ReactError::Other(
                        "original canonical HITL wait is unavailable".into(),
                    )));
                continue;
            }
            request.cancelled.store(true, Ordering::Release);
            if request
                .response_tx
                .send(Err(echo_agent::error::ReactError::Other(reason.clone())))
                .is_ok()
            {
                rejected = rejected.saturating_add(1);
            }
        }
        rejected
    }

    /// Resolve one channel message against the current request under a single
    /// lock acquisition. `NoPending` is the only result that permits the caller
    /// to route the same message into ordinary conversation ingress.
    pub fn try_resolve_message(&self, message: &str) -> ChannelHumanLoopResolution {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if Self::prune_closed(&mut state.pending) {
            self.publish_front(&state.pending);
        }
        let reply = parse_targeted_reply(message);
        let Some(request) = state.pending.front() else {
            if reply.is_some() {
                return ChannelHumanLoopResolution::Rejected(
                    "This reply target is expired or unavailable.".to_string(),
                );
            }
            return ChannelHumanLoopResolution::NoPending;
        };
        let Some(Ok((target, answer))) = reply else {
            return ChannelHumanLoopResolution::Rejected(format!(
                "Reply using /reply {} <answer>; bare text does not answer a pending request.",
                request.identity.response_target
            ));
        };
        match request.canonical_is_pending() {
            Ok(true) => {}
            Ok(false) => {
                return ChannelHumanLoopResolution::Rejected(
                    "This original canonical reply target is no longer pending.".into(),
                );
            }
            Err(error) => return ChannelHumanLoopResolution::Rejected(error.to_string()),
        }
        if target != request.identity.response_target
            || request.identity.request_id != request.request_id
            || request.identity.kind != super::HitlRequestKind::from(&request.request.kind)
        {
            return ChannelHumanLoopResolution::Rejected(
                "Reply does not match the current request target and kind.".to_string(),
            );
        }
        let response = match parse_response(&request.request, answer) {
            Ok(response) => response,
            Err(reason) => {
                return ChannelHumanLoopResolution::Rejected(format!(
                    "{reason}\n\n{}",
                    format_prompt(&request.identity.response_target, &request.request)
                ));
            }
        };
        let Some(request) = state.pending.pop_front() else {
            return ChannelHumanLoopResolution::NoPending;
        };
        request
            .cancelled
            .store(is_cancel_reply(answer), Ordering::Release);
        let request_id = request.request_id;
        let delivered = request.response_tx.send(Ok(response)).is_ok();
        self.publish_front(&state.pending);
        if !delivered {
            return ChannelHumanLoopResolution::Rejected(
                "The pending request already expired; advanced to the next request.".to_string(),
            );
        }
        ChannelHumanLoopResolution::Resolved(format!(
            "Submitted response for request {request_id}."
        ))
    }

    fn prune_closed(pending: &mut VecDeque<PendingChannelRequest>) -> bool {
        let previous_front = pending.front().map(|request| request.request_id.clone());
        let now = tokio::time::Instant::now();
        for _ in 0..pending.len() {
            let Some(request) = pending.pop_front() else {
                break;
            };
            if request.response_tx.is_closed() {
                continue;
            }
            if now >= request.expires_at {
                // Admission enforces the original deadline even if the timer
                // future has not been polled since the reactor was delayed.
                let _ = request.response_tx.send(Ok(HumanLoopResponse::Timeout));
            } else {
                pending.push_back(request);
            }
        }
        let current_front = pending.front().map(|request| request.request_id.clone());
        previous_front != current_front
    }

    fn publish_front(&self, pending: &VecDeque<PendingChannelRequest>) {
        Self::publish_front_with(&self.prompt_tx, pending);
    }

    fn publish_front_with(
        prompt_tx: &broadcast::Sender<String>,
        pending: &VecDeque<PendingChannelRequest>,
    ) {
        if let Some(request) = pending.front() {
            if !matches!(request.canonical_is_pending(), Ok(true)) {
                return;
            }
            let _ = prompt_tx.send(format_prompt(
                &request.identity.response_target,
                &request.request,
            ));
        }
    }
}

impl Default for ChannelHumanLoopProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl HumanLoopProvider for ChannelHumanLoopProvider {
    fn request(
        &self,
        request: HumanLoopRequest,
    ) -> BoxFuture<'_, Result<HumanLoopResponse, echo_agent::error::ReactError>> {
        Box::pin(async move {
            let paired = pair_request(request, self.request_scope()?)?;
            let mut guard =
                super::HitlOutcomeGuard::new(paired.identity.clone(), |identity, outcome| {
                    self.observe_outcome(identity, outcome).map(|_| ())
                });
            let (response, outcome) = self.request_observed(paired).await.into_parts();
            guard.finish(outcome);
            response
        })
    }
}

impl PairedHumanLoopProvider for ChannelHumanLoopProvider {
    fn observe_outcome(
        &self,
        identity: &HitlRequestIdentity,
        outcome: super::HitlRequestOutcome,
    ) -> echo_agent::error::Result<bool> {
        let canonical = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state
                .canonical_receipts
                .get(&identity.response_target)
                .is_some_and(|request| request.receipt.identity == *identity)
            {
                state.canonical_receipts.remove(&identity.response_target)
            } else {
                None
            }
        };
        if let Some(canonical) = canonical {
            super::outcome::observe_journal_outcome(&canonical.log, &canonical.receipt, outcome)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn request_paired(
        &self,
        paired: PairedHumanLoopRequest,
    ) -> BoxFuture<'_, Result<HumanLoopResponse, echo_agent::error::ReactError>> {
        Box::pin(async move { self.request_observed(paired).await.into_parts().0 })
    }

    fn request_observed(
        &self,
        paired: PairedHumanLoopRequest,
    ) -> BoxFuture<'_, super::ObservedHumanLoopResult> {
        let cancelled = Arc::new(AtomicBool::new(false));
        Box::pin(async move {
            let response = self
                .request_with_observation(paired, cancelled.clone())
                .await;
            super::ObservedHumanLoopResult::new(response, cancelled.load(Ordering::Acquire))
        })
    }
}

impl ChannelHumanLoopProvider {
    fn request_with_observation(
        &self,
        paired: PairedHumanLoopRequest,
        cancelled: Arc<AtomicBool>,
    ) -> BoxFuture<'_, Result<HumanLoopResponse, echo_agent::error::ReactError>> {
        Box::pin(async move {
            paired.validate()?;
            if !self.request_scope()?.accepts(&paired.identity.scope) {
                return Err(echo_agent::error::ReactError::Other(
                    "Channel HITL owner scope mismatch".to_string(),
                ));
            }
            let identity = paired.identity;
            let request = paired.request;
            if request.kind == HumanLoopKind::Selection
                && request.options.as_ref().is_none_or(Vec::is_empty)
            {
                return Err(echo_agent::error::ReactError::Other(
                    "Selection request has no options".to_string(),
                ));
            }

            let (response_tx, response_rx) = oneshot::channel();
            let expires_at = paired.deadline;
            let request_id = identity.request_id.clone();
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if Self::prune_closed(&mut state.pending) {
                    self.publish_front(&state.pending);
                }
                if !state.accepting {
                    return Err(echo_agent::error::ReactError::Other(format!(
                        "channel human-loop provider is closed: {}",
                        state
                            .close_reason
                            .as_deref()
                            .unwrap_or("channel session ended")
                    )));
                }
                if !state.reserved_ids.insert(request_id.clone()) {
                    return Err(echo_agent::error::ReactError::Other(format!(
                        "duplicate channel human-loop request id: {request_id}"
                    )));
                }
                if state
                    .canonical_receipts
                    .contains_key(&identity.response_target)
                {
                    state.reserved_ids.remove(&request_id);
                    return Err(echo_agent::error::ReactError::Other("original HITL request receipt is already owned by its paired outcome observer".into()));
                }
            }
            let mut reservation = ChannelRequestReservation {
                state: Arc::clone(&self.state),
                prompt_tx: self.prompt_tx.clone(),
                request_id: request_id.clone(),
                active: true,
            };

            let committed = self
                .journal
                .as_ref()
                .map(|journal| {
                    super::outcome::observe_journal_request(journal, &identity, &request)
                })
                .transpose()?
                .flatten();
            let canonical = match (self.journal.as_ref(), committed.as_ref()) {
                (Some(log), Some(admission)) => Some(CanonicalRequest {
                    log: log.clone(),
                    receipt: admission.receipt.clone(),
                }),
                _ => None,
            };
            if let Some(canonical) = canonical.as_ref() {
                self.state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .canonical_receipts
                    .insert(identity.response_target.clone(), canonical.clone());
                if !canonical.is_pending()? {
                    return Err(echo_agent::error::ReactError::Other(
                        "original canonical HITL request was not admitted as pending".into(),
                    ));
                }
            }
            let publish = {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                if !state.accepting {
                    return Err(echo_agent::error::ReactError::Other(format!(
                        "channel human-loop provider is closed: {}",
                        state
                            .close_reason
                            .as_deref()
                            .unwrap_or("channel session ended")
                    )));
                }
                if tokio::time::Instant::now() >= expires_at {
                    return Ok(HumanLoopResponse::Timeout);
                }
                let publish = state.pending.is_empty();
                state.pending.push_back(PendingChannelRequest {
                    request_id: request_id.clone(),
                    request: request.clone(),
                    identity: identity.clone(),
                    cancelled,
                    response_tx,
                    expires_at,
                    canonical,
                });
                publish
            };
            if let (Some(journal), Some(envelope)) = (self.journal.as_ref(), committed.as_ref()) {
                // The original prompt guard must exist when committed live
                // observers see the request, and only after its SQL commit.
                super::outcome::publish_committed_observation(
                    journal,
                    &identity,
                    &envelope.envelope,
                );
            }
            if publish {
                let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                self.publish_front(&state.pending);
            }

            let response = match tokio::time::timeout_at(expires_at, response_rx).await {
                Ok(Ok(response)) => response,
                Ok(Err(_)) => Err(echo_agent::error::ReactError::Other(
                    "Channel response was dropped".to_string(),
                )),
                Err(_) => Ok(HumanLoopResponse::Timeout),
            };
            reservation.release();
            response
        })
    }
}

/// Keep the answer suffix intact, including UTF-8 and subsequent newlines.
fn parse_targeted_reply(message: &str) -> Option<Result<(&str, &str), &'static str>> {
    let message = message.trim_start();
    let (command, rest) = message
        .split_once(char::is_whitespace)
        .unwrap_or((message, ""));
    if command != "/reply" {
        return None;
    }
    let Some((target, answer)) = rest.split_once(char::is_whitespace) else {
        return Some(Err("Reply requires a target and answer"));
    };
    if target.is_empty() || answer.trim().is_empty() {
        return Some(Err("Reply requires a target and answer"));
    }
    Some(Ok((target, answer)))
}

fn is_cancel_reply(message: &str) -> bool {
    let value = message.trim();
    value.eq_ignore_ascii_case("/cancel") || value == "取消"
}

fn parse_response(request: &HumanLoopRequest, message: &str) -> Result<HumanLoopResponse, String> {
    let value = message.trim();
    if is_cancel_reply(value) {
        return Ok(HumanLoopResponse::Rejected {
            reason: Some("Cancelled by user".to_string()),
        });
    }
    match request.kind {
        HumanLoopKind::Input => {
            if value.is_empty() {
                Err("Input cannot be empty.".to_string())
            } else {
                Ok(HumanLoopResponse::Text(message.to_string()))
            }
        }
        HumanLoopKind::Approval => parse_approval(value),
        HumanLoopKind::Selection => parse_selection(request, value),
    }
}

fn parse_approval(value: &str) -> Result<HumanLoopResponse, String> {
    let mut parts = value.splitn(2, char::is_whitespace);
    let command = parts.next().unwrap_or_default().to_ascii_lowercase();
    let detail = parts.next().map(str::trim).filter(|text| !text.is_empty());
    match command.as_str() {
        "y" | "yes" | "approve" | "同意" => Ok(HumanLoopResponse::Approved),
        "a" | "all" | "全部同意" => Ok(HumanLoopResponse::ApprovedWithScope {
            scope: ApprovalScope::SessionTool,
        }),
        "n" | "no" | "reject" | "拒绝" => Ok(HumanLoopResponse::Rejected {
            reason: detail.map(str::to_string),
        }),
        "m" | "modify" | "修改" => Ok(HumanLoopResponse::Rejected {
            reason: Some(format!(
                "Modification requested: {}",
                detail.unwrap_or("please revise the arguments")
            )),
        }),
        _ => Err("Reply y, a, n [reason], m [feedback], or /cancel.".to_string()),
    }
}

fn parse_selection(request: &HumanLoopRequest, value: &str) -> Result<HumanLoopResponse, String> {
    let options = request.options.as_deref().unwrap_or_default();
    let by_number = value
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| options.get(index));
    let selection = by_number.or_else(|| {
        options
            .iter()
            .find(|option| option.eq_ignore_ascii_case(value))
    });
    match selection {
        Some(selection) => Ok(HumanLoopResponse::Selection {
            selection: selection.clone(),
            instructions: None,
        }),
        None => Err("Reply with an option number/name, or /cancel.".to_string()),
    }
}

fn format_prompt(response_target: &str, request: &HumanLoopRequest) -> String {
    let request_id = request.request_id.as_deref().unwrap_or(response_target);
    match request.kind {
        HumanLoopKind::Approval => format!(
            "[approval:{request_id}] {}\nUse /reply {response_target} <answer>: y, a (all), n [reason], m [feedback], or /reply {response_target} /cancel.",
            request.prompt
        ),
        HumanLoopKind::Input => format!(
            "[input:{request_id}] {}\nUse /reply {response_target} <text>, or /reply {response_target} /cancel.",
            request.prompt
        ),
        HumanLoopKind::Selection => {
            let options = request
                .options
                .as_deref()
                .unwrap_or_default()
                .iter()
                .enumerate()
                .map(|(index, option)| format!("{}. {option}", index.saturating_add(1)))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "[selection:{request_id}] {}\n{options}\nUse /reply {response_target} <option number/name>, or /reply {response_target} /cancel.",
                request.prompt
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical_sql_fixture() -> anyhow::Result<(
        echo_agent::sqlite::SqliteDatabase,
        Arc<crate::chat_event_log::ChatEventLog>,
    )> {
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "strict-hitl-owner",
            Some("w"),
        )?;
        let log = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
            database.clone(),
        )?);
        Ok((database, log))
    }

    fn sql_trigger(database: &echo_agent::sqlite::SqliteDatabase, sql: &str) -> anyhow::Result<()> {
        database.transaction_blocking(None, |transaction| {
            transaction
                .execute_batch(sql)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        Ok(())
    }

    fn complete_scope() -> HitlRequestScope {
        HitlRequestScope {
            workspace_id: Some("w".into()),
            conversation_id: Some("c".into()),
            root_turn_id: Some("root".into()),
            turn_id: Some("turn".into()),
            host_generation: Some("strict-hitl-owner".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn canonical_request_sql_rejection_never_publishes_or_queues_a_wait() -> anyhow::Result<()>
    {
        let mut selection = HumanLoopRequest::input("choose original option");
        selection.kind = HumanLoopKind::Selection;
        selection.options = Some(vec!["original".into()]);
        for mut request in [
            HumanLoopRequest::approval("read", serde_json::json!({})),
            HumanLoopRequest::input("original input"),
            selection,
        ] {
            let (database, log) = canonical_sql_fixture()?;
            sql_trigger(
                &database,
                "CREATE TRIGGER reject_canonical_hitl_request BEFORE INSERT ON echo_product_chat_change WHEN NEW.change_kind IN ('approval_request','input_request','selection_request') BEGIN SELECT RAISE(ABORT,'original canonical HITL request rejected'); END;",
            )?;
            request.timeout = Some(std::time::Duration::from_secs(2));
            let scope = complete_scope();
            let paired = pair_request(request, scope.clone())?;
            let provider = Arc::new(
                ChannelHumanLoopProvider::new()
                    .with_scope(scope)
                    .with_journal(log),
            );
            let mut prompts = provider.subscribe_prompts();
            let result = provider.request_paired(paired.clone()).await;
            assert!(
                result.is_err_and(|error| error
                    .to_string()
                    .contains("original canonical HITL request rejected")),
                "persistence rejection cannot become a prompt, timeout or approved response"
            );
            assert!(matches!(
                prompts.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
            {
                let state = provider
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                assert!(state.pending.is_empty() && state.reserved_ids.is_empty());
                assert!(
                    state.accepting,
                    "a rejected write must not close the original provider"
                );
            }
            let (changes,turns,waits,activities):(i64,i64,i64,i64)=database.read_blocking(None,|connection| {
                connection.query_row("SELECT (SELECT COUNT(*) FROM echo_product_chat_change),(SELECT COUNT(*) FROM echo_product_chat_turn WHERE workspace_id='w' AND conversation_id='c'),(SELECT COUNT(*) FROM echo_product_chat_control WHERE control_kind='hitl' AND status IN ('active','pending','waiting')),(SELECT COUNT(*) FROM echo_product_chat_control WHERE control_kind='native_display_activity')",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))
                    .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))
            })?;
            assert_eq!(
                (changes, turns, waits, activities),
                (0, 0, 0, 0),
                "failed append must roll back current wait and its original request facts"
            );
            // The exact reserved identity can be retried after storage repair;
            // the original deadline is retained rather than resetting a budget.
            sql_trigger(&database, "DROP TRIGGER reject_canonical_hitl_request;")?;
            let actor = provider.clone();
            let identity = paired.identity.clone();
            let task = tokio::spawn(async move { actor.request_paired(paired).await });
            tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
            let answer = match identity.kind {
                super::super::HitlRequestKind::Approval => "y",
                super::super::HitlRequestKind::Selection => "1",
                super::super::HitlRequestKind::Input => "original reply",
            };
            assert!(matches!(
                provider
                    .try_resolve_message(&format!("/reply {} {answer}", identity.response_target)),
                ChannelHumanLoopResolution::Resolved(_)
            ));
            let response = task.await??;
            match identity.kind {
                super::super::HitlRequestKind::Approval => {
                    assert!(matches!(response, HumanLoopResponse::Approved))
                }
                super::super::HitlRequestKind::Selection => assert!(
                    matches!(response,HumanLoopResponse::Selection{selection,..} if selection=="original")
                ),
                super::super::HitlRequestKind::Input => assert!(
                    matches!(response,HumanLoopResponse::Text(text) if text=="original reply")
                ),
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn sql_pending_controls_reply_reject_and_prompt_while_cleanup_is_nonterminal()
    -> anyhow::Result<()> {
        let (_, log) = canonical_sql_fixture()?;
        let provider = Arc::new(
            ChannelHumanLoopProvider::new()
                .with_scope(complete_scope())
                .with_journal(log.clone()),
        );
        let mut prompts = provider.subscribe_prompts();
        let scope = complete_scope();
        let paired = pair_request(
            HumanLoopRequest::approval("read", serde_json::json!({})),
            scope,
        )?;
        let identity = paired.identity.clone();
        let actor = provider.clone();
        let task = tokio::spawn(async move { actor.request_paired(paired).await });
        let prompt =
            tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
        let canonical = provider
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .front()
            .and_then(|pending| pending.canonical.clone())
            .ok_or_else(|| anyhow::anyhow!("original canonical transport receipt absent"))?;
        log.observe_hitl_outcome(&canonical.receipt, None)?;
        assert!(
            log.hitl_request_is_pending(&canonical.receipt)?,
            "observer cleanup is not a terminal choice"
        );
        #[cfg(feature = "channels")]
        {
            let guard = provider
                .prompt_guard(&prompt, None)
                .ok_or_else(|| anyhow::anyhow!("original prompt guard absent"))?;
            assert!(guard.started().await?);
        }
        #[cfg(not(feature = "channels"))]
        let _ = prompt;
        // A different paired endpoint has selected the original request's
        // terminal observation. The stale RAM sender cannot authorize another.
        log.observe_hitl_outcome(
            &canonical.receipt,
            Some(super::super::HitlRequestOutcome::Rejected),
        )?;
        assert!(matches!(
            provider.try_resolve_message(&format!("/reply {} y", identity.response_target)),
            ChannelHumanLoopResolution::Rejected(_)
        ));
        assert!(matches!(
            provider.reject_front("late rejection").await,
            ChannelHumanLoopResolution::Rejected(_)
        ));
        #[cfg(feature = "channels")]
        assert!(provider.prompt_guard(&prompt, None).is_none());
        provider.close_now("original transport closed");
        assert!(task.await?.is_err());
        assert!(!log.hitl_request_is_pending(&canonical.receipt)?);
        Ok(())
    }

    #[tokio::test]
    async fn old_generation_reply_and_outcome_never_recreate_forgotten_scope() -> anyhow::Result<()>
    {
        let (database, log) = canonical_sql_fixture()?;
        let provider = Arc::new(
            ChannelHumanLoopProvider::new()
                .with_scope(complete_scope())
                .with_journal(log.clone()),
        );
        let mut prompts = provider.subscribe_prompts();
        let paired = pair_request(
            HumanLoopRequest::approval("read", serde_json::json!({})),
            complete_scope(),
        )?;
        let identity = paired.identity.clone();
        let actor = provider.clone();
        let task = tokio::spawn(async move { actor.request_paired(paired).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
        log.remove_conversation("w", "c")?;
        assert!(matches!(
            provider.try_resolve_message(&format!("/reply {} y", identity.response_target)),
            ChannelHumanLoopResolution::Rejected(_)
        ));
        assert!(
            provider.observe_outcome(&identity, super::super::HitlRequestOutcome::Approved)?,
            "the old observer attempted its original token; this must not create a new scope or approval"
        );
        assert!(log.replay("w", Some("c"), "root", 0)?.events.is_empty());
        let counts:(i64,i64)=database.read_blocking(None,|connection|connection.query_row("SELECT (SELECT COUNT(*) FROM echo_product_chat_turn WHERE workspace_id='w' AND conversation_id='c'),(SELECT COUNT(*) FROM echo_product_chat_control WHERE workspace_id='w' AND conversation_id='c')",[],|row|Ok((row.get(0)?,row.get(1)?))).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
        assert_eq!(
            counts,
            (0, 0),
            "late original-generation observation must not recreate current rows"
        );
        provider.close_now("forgotten original scope");
        assert!(task.await?.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn selected_answer_survives_sql_rejection_of_outcome_observation() -> anyhow::Result<()> {
        let (database, log) = canonical_sql_fixture()?;
        sql_trigger(
            &database,
            "CREATE TRIGGER reject_hitl_outcome BEFORE INSERT ON echo_product_chat_change WHEN NEW.change_kind='hitl_request_released' BEGIN SELECT RAISE(ABORT,'original outcome observation rejected'); END;",
        )?;
        let provider = Arc::new(
            ChannelHumanLoopProvider::new()
                .with_scope(complete_scope())
                .with_journal(log.clone()),
        );
        let mut prompts = provider.subscribe_prompts();
        let actor = provider.clone();
        let task = tokio::spawn(async move {
            actor
                .request(HumanLoopRequest::approval("read", serde_json::json!({})))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
        let identity = provider
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .front()
            .map(|pending| pending.identity.clone())
            .ok_or_else(|| anyhow::anyhow!("original committed wait missing"))?;
        assert!(matches!(
            provider.try_resolve_message(&format!("/reply {} y", identity.response_target)),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        assert!(
            matches!(task.await??, HumanLoopResponse::Approved),
            "outcome observation must not change an already chosen answer"
        );
        let events = log.replay("w", Some("c"), "root", 0)?.events;
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0].payload,
            crate::chat_driver::ChatDriverEvent::ApprovalRequest { .. }
        ));
        assert!(
            provider
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .pending
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_journal_scope_does_not_block_the_original_standalone_request()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let log = Arc::new(crate::chat_event_log::ChatEventLog::open(
            directory.path(),
            crate::chat_event_log::ChatEventRetention::default(),
        )?);
        let provider = Arc::new(ChannelHumanLoopProvider::new().with_journal(log));
        let mut prompts = provider.subscribe_prompts();
        let actor = provider.clone();
        let task = tokio::spawn(async move {
            actor
                .request(HumanLoopRequest::approval("read", serde_json::json!({})))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
        let identity = provider
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .front()
            .map(|request| request.identity.clone())
            .ok_or_else(|| anyhow::anyhow!("original request absent"))?;
        assert!(identity.scope.workspace_id.is_none());
        assert!(matches!(
            provider.try_resolve_message(&format!("/reply {} y", identity.response_target)),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        assert!(matches!(task.await??, HumanLoopResponse::Approved));
        Ok(())
    }

    #[tokio::test]
    async fn journal_view_keeps_original_pending_request_and_operation_store() -> anyhow::Result<()>
    {
        use crate::chat_driver::ChatDriverEvent;
        let directory = tempfile::tempdir()?;
        let original = Arc::new(crate::chat_event_log::ChatEventLog::open(
            directory.path().join("original"),
            Default::default(),
        )?);
        let other = Arc::new(crate::chat_event_log::ChatEventLog::open(
            directory.path().join("other"),
            Default::default(),
        )?);
        let manager = Arc::new(
            ChannelHumanLoopProvider::new()
                .with_scope(HitlRequestScope {
                    workspace_id: Some("w".into()),
                    conversation_id: Some("c".into()),
                    root_turn_id: Some("root".into()),
                    turn_id: Some("turn".into()),
                    ..Default::default()
                })
                .with_journal(other.clone()),
        );
        let scoped = Arc::new(manager.journal_view(original.clone()));
        let mut prompts = manager.subscribe_prompts();
        let task = tokio::spawn(async move {
            scoped
                .request(HumanLoopRequest::approval("read", serde_json::json!({})))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
        let replay = original.replay("w", Some("c"), "root", 0)?;
        let identity = replay
            .events
            .iter()
            .find_map(|event| match &event.payload {
                ChatDriverEvent::ApprovalRequest {
                    identity: Some(identity),
                    ..
                } => Some(identity.clone()),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("original request not recorded in captured store"))?;
        assert!(matches!(
            manager.try_resolve_message(&format!("/reply {} y", identity.response_target)),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        assert!(matches!(task.await??, HumanLoopResponse::Approved));
        assert_eq!(original.replay("w", Some("c"), "root", 0)?.events.len(), 2);
        assert!(other.replay("w", Some("c"), "root", 0)?.events.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn journal_records_im_request_and_outcome_without_changing_reply_semantics()
    -> anyhow::Result<()> {
        use crate::chat_driver::ChatDriverEvent;
        use crate::chat_event_log::{ChatEventLog, ChatEventRetention};
        use crate::hitl::HitlRequestOutcome;
        for (answer, expected) in [
            ("y", HitlRequestOutcome::Approved),
            ("n", HitlRequestOutcome::Rejected),
            ("/cancel", HitlRequestOutcome::Cancelled),
            ("close", HitlRequestOutcome::Cancelled),
            ("timeout", HitlRequestOutcome::TimedOut),
        ] {
            let directory = tempfile::tempdir()?;
            let log = Arc::new(ChatEventLog::open(
                directory.path(),
                ChatEventRetention::default(),
            )?);
            let provider = Arc::new(
                ChannelHumanLoopProvider::new()
                    .with_scope(HitlRequestScope {
                        workspace_id: Some("w".into()),
                        conversation_id: Some("c".into()),
                        root_turn_id: Some("root".into()),
                        turn_id: Some("turn".into()),
                        ..Default::default()
                    })
                    .with_journal(log.clone()),
            );
            let mut prompts = provider.subscribe_prompts();
            let mut request = HumanLoopRequest::approval("read", serde_json::json!({}));
            request.timeout = Some(std::time::Duration::from_millis(if answer == "timeout" {
                20
            } else {
                2000
            }));
            let actor = provider.clone();
            let task = tokio::spawn(async move { actor.request(request).await });
            tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
            let replay = log.replay("w", Some("c"), "root", 0)?;
            let identity = replay
                .events
                .iter()
                .find_map(|event| match &event.payload {
                    ChatDriverEvent::ApprovalRequest {
                        identity: Some(identity),
                        ..
                    } => Some(identity.clone()),
                    _ => None,
                })
                .ok_or_else(|| anyhow::anyhow!("missing original journal request"))?;
            if answer == "close" {
                assert_eq!(provider.close_now("original close error"), 1);
            } else if answer != "timeout" {
                assert!(matches!(
                    provider.try_resolve_message(&format!(
                        "/reply {} {answer}",
                        identity.response_target
                    )),
                    ChannelHumanLoopResolution::Resolved(_)
                ));
            }
            let response = task.await?;
            match answer {
                "y" => assert!(matches!(response?, HumanLoopResponse::Approved)),
                "n" | "/cancel" => assert!(matches!(response?, HumanLoopResponse::Rejected { .. })),
                "close" => assert!(
                    response
                        .err()
                        .is_some_and(|error| error.to_string().contains("original close error"))
                ),
                _ => assert!(matches!(response?, HumanLoopResponse::Timeout)),
            }
            drop(provider);
            drop(log);
            let reopened = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
            let replay = reopened.replay("w", Some("c"), "root", 0)?;
            assert_eq!(replay.events.len(), 2);
            assert!(
                matches!(replay.events.last().map(|event| &event.payload), Some(ChatDriverEvent::HitlRequestReleased {
                identity: original, outcome: Some(actual),
            }) if original == &identity && *actual == expected)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_id_reuse_never_accepts_an_old_target_bare_text_or_foreign_scope()
    -> Result<(), String> {
        for kind in [
            HumanLoopKind::Approval,
            HumanLoopKind::Input,
            HumanLoopKind::Selection,
        ] {
            let scope = HitlRequestScope {
                workspace_id: Some("w".to_string()),
                host_generation: Some("generation-a".to_string()),
                sender_incarnation: Some("sender-a".to_string()),
                ..Default::default()
            };
            let provider = Arc::new(ChannelHumanLoopProvider::new().with_scope(scope.clone()));
            let mut prompts = provider.subscribe_prompts();
            let mut request = match kind {
                HumanLoopKind::Approval => {
                    HumanLoopRequest::approval("read_file", serde_json::json!({"path":"x"}))
                }
                HumanLoopKind::Input => HumanLoopRequest::input("中文输入"),
                HumanLoopKind::Selection => {
                    HumanLoopRequest::selection("task", "Choose", vec!["Continue".to_string()])
                }
            };
            request.request_id = Some("reusable".to_string());
            let a =
                pair_request(request.clone(), scope.clone()).map_err(|error| error.to_string())?;
            let old_target = a.identity.response_target.clone();
            let actor = provider.clone();
            let old = tokio::spawn(async move { actor.request_paired(a).await });
            tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
            old.abort();
            let _ = old.await;
            let b = pair_request(request, scope.clone()).map_err(|error| error.to_string())?;
            let target = b.identity.response_target.clone();
            assert_ne!(old_target, target);
            let mut foreign = b.clone();
            foreign.identity.scope.host_generation = Some("generation-b".to_string());
            assert!(provider.request_paired(foreign).await.is_err());
            let actor = provider.clone();
            let current = tokio::spawn(async move { actor.request_paired(b).await });
            tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
            for invalid in [
                format!("/reply {old_target} y"),
                "/reply".to_string(),
                "y".to_string(),
                "/reply  y".to_string(),
            ] {
                assert!(matches!(
                    provider.try_resolve_message(&invalid),
                    ChannelHumanLoopResolution::Rejected(_)
                ));
            }
            let answer = match kind {
                HumanLoopKind::Approval => "y",
                HumanLoopKind::Input => "  中文\n🙂",
                HumanLoopKind::Selection => "1",
            };
            assert!(matches!(
                provider.try_resolve_message(&format!("/reply {target} {answer}")),
                ChannelHumanLoopResolution::Resolved(_)
            ));
            let response = current
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
            match kind {
                HumanLoopKind::Approval => assert!(matches!(response, HumanLoopResponse::Approved)),
                HumanLoopKind::Input => {
                    assert!(matches!(response, HumanLoopResponse::Text(text) if text == answer))
                }
                HumanLoopKind::Selection => assert!(
                    matches!(response, HumanLoopResponse::Selection { selection, .. } if selection == "Continue")
                ),
            }
            assert!(matches!(
                provider.try_resolve_message(&format!("/reply {target} y")),
                ChannelHumanLoopResolution::Rejected(_)
            ));
            assert!(matches!(
                provider.try_resolve_message("ordinary new chat"),
                ChannelHumanLoopResolution::NoPending
            ));
        }
        Ok(())
    }
    fn front_target(provider: &ChannelHumanLoopProvider) -> String {
        provider
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .front()
            .map(|request| request.identity.response_target.clone())
            .unwrap_or_default()
    }
    fn reply_front(
        provider: &ChannelHumanLoopProvider,
        answer: &str,
    ) -> ChannelHumanLoopResolution {
        provider.try_resolve_message(&format!("/reply {} {answer}", front_target(provider)))
    }

    #[tokio::test]
    async fn elapsed_deadline_rejects_reply_before_timeout_future_is_polled() -> anyhow::Result<()>
    {
        let provider = ChannelHumanLoopProvider::new();
        let mut request = HumanLoopRequest::approval("shell", serde_json::json!({}));
        request.timeout = Some(std::time::Duration::from_millis(30));
        let mut waiting = provider.request(request);
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        let target = front_target(&provider);
        let deadline = provider
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .front()
            .map(|request| request.expires_at)
            .ok_or_else(|| anyhow::anyhow!("original pending request missing"))?;
        // Deliberately leave the original timer future unpolled during a reactor stall.
        std::thread::sleep(
            deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .saturating_add(std::time::Duration::from_millis(1)),
        );
        assert!(matches!(
            provider.try_resolve_message(&format!("/reply {target} y")),
            ChannelHumanLoopResolution::Rejected(_)
        ));
        assert!(matches!(waiting.await?, HumanLoopResponse::Timeout));
        assert!(matches!(
            provider.try_resolve_message(&format!("/reply {target} y")),
            ChannelHumanLoopResolution::Rejected(_)
        ));
        assert!(matches!(
            provider.try_resolve_message("ordinary chat"),
            ChannelHumanLoopResolution::NoPending
        ));
        Ok(())
    }

    #[tokio::test]
    async fn late_reply_promotes_and_publishes_the_next_original_request() -> anyhow::Result<()> {
        let provider = ChannelHumanLoopProvider::new();
        let mut prompts = provider.subscribe_prompts();
        let mut first = HumanLoopRequest::approval("first", serde_json::json!({}));
        first.timeout = Some(std::time::Duration::from_millis(30));
        let mut a = provider.request(first);
        assert!(futures::poll!(a.as_mut()).is_pending());
        let target = front_target(&provider);
        let _first_prompt = prompts.try_recv()?;
        let mut next = HumanLoopRequest::approval("second", serde_json::json!({}));
        next.timeout = Some(std::time::Duration::from_secs(5));
        let mut b = provider.request(next);
        assert!(futures::poll!(b.as_mut()).is_pending());
        let deadline = provider
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .front()
            .map(|request| request.expires_at)
            .ok_or_else(|| anyhow::anyhow!("original request missing"))?;
        std::thread::sleep(
            deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .saturating_add(std::time::Duration::from_millis(1)),
        );
        assert!(matches!(
            provider.try_resolve_message(&format!("/reply {target} y")),
            ChannelHumanLoopResolution::Rejected(_)
        ));
        let published = prompts.try_recv()?;
        assert!(published.contains(&front_target(&provider)) && published.contains("second"));
        assert!(matches!(
            reply_front(&provider, "y"),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        assert!(matches!(a.await?, HumanLoopResponse::Timeout));
        assert!(matches!(b.await?, HumanLoopResponse::Approved));
        Ok(())
    }

    #[tokio::test]
    async fn resolves_input_from_next_message() -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let request_provider = provider.clone();
        let task = tokio::spawn(async move {
            request_provider
                .request(HumanLoopRequest::input("Describe the change"))
                .await
        });
        let prompt = tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;
        assert!(prompt.contains("[input:"));
        assert!(matches!(
            reply_front(&provider, "Use file storage"),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        let response = task
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        match response {
            HumanLoopResponse::Text(text) if text == "Use file storage" => Ok(()),
            other => Err(format!("unexpected response: {other:?}")),
        }
    }

    #[tokio::test]
    async fn selection_rejects_invalid_then_accepts_number() -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let request_provider = provider.clone();
        let task = tokio::spawn(async move {
            request_provider
                .request(HumanLoopRequest::selection(
                    "task-1",
                    "Choose",
                    vec!["Retry".to_string(), "Skip".to_string()],
                ))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            reply_front(&provider, "9"),
            ChannelHumanLoopResolution::Rejected(_)
        ));
        assert!(matches!(
            reply_front(&provider, "2"),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        let response = task
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        match response {
            HumanLoopResponse::Selection { selection, .. } if selection == "Skip" => Ok(()),
            other => Err(format!("unexpected response: {other:?}")),
        }
    }

    #[tokio::test]
    async fn concurrent_requests_preserve_ids_and_advance_fifo() -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let mut first_request = HumanLoopRequest::input("First input");
        first_request.request_id = Some("framework-first".to_string());
        let first_provider = provider.clone();
        let first = tokio::spawn(async move { first_provider.request(first_request).await });

        let first_prompt = tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "first prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;
        assert!(first_prompt.contains("[input:framework-first]"));

        let mut second_request = HumanLoopRequest::input("Second input");
        second_request.request_id = Some("framework-second".to_string());
        let second_provider = provider.clone();
        let second = tokio::spawn(async move { second_provider.request(second_request).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if provider
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pending
                    .len()
                    == 2
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "second request did not enter the queue".to_string())?;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), prompts.recv())
                .await
                .is_err(),
            "only the queue front may publish a prompt"
        );

        assert!(matches!(
            reply_front(&provider, "first answer"),
            ChannelHumanLoopResolution::Resolved(message)
                if message.contains("framework-first")
        ));
        let second_prompt = tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "second prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;
        assert!(second_prompt.contains("[input:framework-second]"));
        assert!(matches!(
            reply_front(&provider, "second answer"),
            ChannelHumanLoopResolution::Resolved(message)
                if message.contains("framework-second")
        ));

        let first_response = first
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let second_response = second
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(first_response, HumanLoopResponse::Text(text) if text == "first answer"));
        assert!(
            matches!(second_response, HumanLoopResponse::Text(text) if text == "second answer")
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_front_is_pruned_without_cleanup_task() -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let mut first_request = HumanLoopRequest::input("First input");
        first_request.request_id = Some("cancelled-first".to_string());
        let first_provider = provider.clone();
        let first = tokio::spawn(async move { first_provider.request(first_request).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "first prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;

        let mut second_request = HumanLoopRequest::input("Second input");
        second_request.request_id = Some("next-second".to_string());
        let second_provider = provider.clone();
        let second = tokio::spawn(async move { second_provider.request(second_request).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if provider
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pending
                    .len()
                    == 2
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "second request did not enter the queue".to_string())?;
        first.abort();
        let _ = first.await;

        assert!(matches!(
            provider.try_resolve_message(""),
            ChannelHumanLoopResolution::Rejected(_)
        ));
        let next_prompt = tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "next prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;
        assert!(next_prompt.contains("[input:next-second]"));
        assert!(matches!(
            provider.reject_front("Cancelled by user").await,
            ChannelHumanLoopResolution::Resolved(message) if message.contains("next-second")
        ));
        let response = second
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            response,
            HumanLoopResponse::Rejected { reason: Some(reason) } if reason == "Cancelled by user"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_non_empty_request_id_is_rejected() -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let mut first_request = HumanLoopRequest::input("First input");
        first_request.request_id = Some("same-framework-id".to_string());
        let first_provider = provider.clone();
        let first = tokio::spawn(async move { first_provider.request(first_request).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "first prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;

        let mut duplicate = HumanLoopRequest::input("Duplicate input");
        duplicate.request_id = Some("same-framework-id".to_string());
        let error = provider
            .request(duplicate)
            .await
            .err()
            .ok_or_else(|| "duplicate request id was accepted".to_string())?;
        assert!(error.to_string().contains("same-framework-id"));
        assert!(matches!(
            reply_front(&provider, "first answer"),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        let first_response = first
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            first_response,
            HumanLoopResponse::Text(text) if text == "first answer"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn request_id_stays_reserved_until_original_future_settles() -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let mut original = HumanLoopRequest::input("Original input");
        original.request_id = Some("reserved-until-settlement".to_string());
        let original_provider = provider.clone();
        let original_task = tokio::spawn(async move { original_provider.request(original).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "original prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;

        assert!(matches!(
            reply_front(&provider, "original answer"),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        let mut duplicate = HumanLoopRequest::input("Duplicate input");
        duplicate.request_id = Some("reserved-until-settlement".to_string());
        let duplicate_error =
            provider.request(duplicate).await.err().ok_or_else(|| {
                "duplicate request entered before original settlement".to_string()
            })?;
        assert!(
            duplicate_error
                .to_string()
                .contains("reserved-until-settlement")
        );

        let response = original_task
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(response, HumanLoopResponse::Text(text) if text == "original answer"));
        Ok(())
    }

    #[tokio::test]
    async fn aborted_request_releases_exact_id_without_cleanup_task() -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let mut first_request = HumanLoopRequest::input("First input");
        first_request.request_id = Some("reusable-after-abort".to_string());
        let first_provider = provider.clone();
        let first = tokio::spawn(async move { first_provider.request(first_request).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "first prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;
        first.abort();
        let _ = first.await;

        let mut replacement = HumanLoopRequest::input("Replacement input");
        replacement.request_id = Some("reusable-after-abort".to_string());
        let replacement_provider = provider.clone();
        let replacement_task =
            tokio::spawn(async move { replacement_provider.request(replacement).await });
        let replacement_prompt =
            tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
                .await
                .map_err(|_| "replacement prompt timeout".to_string())?
                .map_err(|error| error.to_string())?;
        assert!(replacement_prompt.contains("[input:reusable-after-abort]"));
        assert!(matches!(
            reply_front(&provider, "replacement answer"),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        let response = replacement_task
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            response,
            HumanLoopResponse::Text(text) if text == "replacement answer"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn close_drains_accepted_requests_and_rejects_future_admission() -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let mut request = HumanLoopRequest::input("Pending input");
        request.request_id = Some("closing-request".to_string());
        let request_provider = provider.clone();
        let task = tokio::spawn(async move { request_provider.request(request).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "pending prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;

        assert_eq!(provider.close_now("channel session stopped"), 1);
        let error = task
            .await
            .map_err(|error| error.to_string())?
            .err()
            .ok_or_else(|| "closed provider returned a human answer".to_string())?;
        assert!(error.to_string().contains("channel session stopped"));

        let error = provider
            .request(HumanLoopRequest::input("Late input"))
            .await
            .err()
            .ok_or_else(|| "closed provider accepted a new request".to_string())?;
        assert!(error.to_string().contains("channel session stopped"));
        Ok(())
    }

    #[tokio::test]
    async fn front_timeout_removes_exact_request_and_promotes_next() -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let mut first_request = HumanLoopRequest::input("Expiring input");
        first_request.request_id = Some("expiring-first".to_string());
        first_request.timeout = Some(std::time::Duration::from_millis(250));
        let first_provider = provider.clone();
        let first = tokio::spawn(async move { first_provider.request(first_request).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "first prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;

        let mut second_request = HumanLoopRequest::input("Persistent input");
        second_request.request_id = Some("persistent-second".to_string());
        let second_provider = provider.clone();
        let second = tokio::spawn(async move { second_provider.request(second_request).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if provider
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pending
                    .len()
                    == 2
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "second request did not enter the queue".to_string())?;

        let first_response = first
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(first_response, HumanLoopResponse::Timeout));
        let next_prompt = tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "next prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;
        assert!(next_prompt.contains("[input:persistent-second]"));
        assert!(matches!(
            reply_front(&provider, "second answer"),
            ChannelHumanLoopResolution::Resolved(message)
                if message.contains("persistent-second")
        ));
        let second_response = second
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            second_response,
            HumanLoopResponse::Text(text) if text == "second answer"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_targeted_messages_linearize_one_submission_and_one_rejection()
    -> Result<(), String> {
        let provider = Arc::new(ChannelHumanLoopProvider::new());
        let mut prompts = provider.subscribe_prompts();
        let request_provider = Arc::clone(&provider);
        let request = tokio::spawn(async move {
            request_provider
                .request(HumanLoopRequest::input("Resolve exactly once"))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv())
            .await
            .map_err(|_| "race prompt timeout".to_string())?
            .map_err(|error| error.to_string())?;

        let start = Arc::new(std::sync::Barrier::new(3));
        let mut threads = Vec::new();
        for message in ["first", "second"] {
            let provider = Arc::clone(&provider);
            let start = Arc::clone(&start);
            threads.push(std::thread::spawn(move || {
                start.wait();
                reply_front(&provider, message)
            }));
        }
        start.wait();
        let mut resolutions = Vec::new();
        for thread in threads {
            resolutions.push(
                thread
                    .join()
                    .map_err(|_| "HITL resolution race thread failed".to_string())?,
            );
        }
        assert_eq!(
            resolutions
                .iter()
                .filter(|resolution| {
                    matches!(resolution, ChannelHumanLoopResolution::Resolved(_))
                })
                .count(),
            1
        );
        assert_eq!(
            resolutions
                .iter()
                .filter(|resolution| {
                    matches!(resolution, ChannelHumanLoopResolution::Rejected(_))
                })
                .count(),
            1
        );
        let response = request
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(response, HumanLoopResponse::Text(_)));
        Ok(())
    }
}
