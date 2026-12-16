//! One bounded, lossless stream buffer shared by product adapters.
//! Admission is not a Chat cursor or publication. Only committed envelopes leave
//! the original Journaled sink; every semantic boundary waits for that commit.

use super::*;
use echo_agent::error::{AgentFailure, ReactError};
use echo_agent::runtime::SinkControl;
use echo_agent::tools::InvocationResourceGuard;
use futures::FutureExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(super) const MAX_EVENTS: usize = 64;
pub(super) const MAX_BYTES: usize = 256 * 1024;
const MAX_DELAY: std::time::Duration = std::time::Duration::from_millis(16);

pub(super) fn is_batchable_stream_event(event: &ChatDriverEvent) -> bool {
    matches!(event, ChatDriverEvent::Agent(envelope)
        if matches!(&envelope.payload, echo_agent::agent::AgentEvent::AssistantMessage { block }
            if !block.complete))
}

/// Optional original Task/cron observation committed once for the same flush group.
/// It does not claim atomicity between distinct physical databases.
pub type ChatJournalBatchObserver = Arc<
    dyn Fn(
            Vec<ChatDriverEvent>,
        ) -> futures::future::BoxFuture<'static, echo_agent::error::Result<()>>
        + Send
        + Sync,
>;

/// The original physical drain result, independent of session admission and its
/// I/O resources. Keeping this ticket cannot keep a database, sink or guard alive.
pub(crate) type ChatJournalCompletion =
    futures::future::Shared<futures::future::BoxFuture<'static, Result<(), AgentFailure>>>;
type Ack = oneshot::Sender<Result<SinkControl, AgentFailure>>;

#[expect(
    clippy::large_enum_variant,
    reason = "event is the hot queue variant, kept inline to avoid an allocation per journal event"
)]
enum Request {
    Event {
        event: ChatDriverEvent,
        bytes: usize,
        admitted_at: tokio::time::Instant,
        permit: OwnedSemaphorePermit,
        ack: Ack,
    },
    Flush(Ack),
    Close,
}

struct Pending {
    event: ChatDriverEvent,
    _permit: OwnedSemaphorePermit,
}

struct SessionHandle {
    sender: mpsc::Sender<Request>,
    bytes: Arc<Semaphore>,
    failure: Arc<Mutex<Option<AgentFailure>>>,
    completion: ChatJournalCompletion,
    cancel: CancellationToken,
}

/// Cloneable admission handle for one original finite execution's journal sink.
/// Clones share their bounded buffer, first-item deadline and completion receipt.
#[derive(Clone)]
pub struct ChatJournalSession {
    handle: Arc<SessionHandle>,
}

impl ChatJournalSession {
    pub fn new(
        sink: Arc<dyn crate::chat_driver::ChatSink>,
        guards: Vec<InvocationResourceGuard>,
        cancel: CancellationToken,
    ) -> Self {
        Self::new_with_delay(sink, guards, cancel, MAX_DELAY)
    }

    fn new_with_delay(
        sink: Arc<dyn crate::chat_driver::ChatSink>,
        guards: Vec<InvocationResourceGuard>,
        cancel: CancellationToken,
        max_delay: std::time::Duration,
    ) -> Self {
        Self::new_internal(sink, guards, cancel, max_delay, None)
    }

    fn new_internal(
        sink: Arc<dyn crate::chat_driver::ChatSink>,
        guards: Vec<InvocationResourceGuard>,
        cancel: CancellationToken,
        max_delay: std::time::Duration,
        observer: Option<ChatJournalBatchObserver>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(MAX_EVENTS);
        let (finished, received) = oneshot::channel();
        let completion = async move {
            received.await.unwrap_or_else(|_| {
                Err(AgentFailure::message(
                    "chat_projection_closed",
                    "chat journal owner ended without its flush receipt",
                ))
            })
        }
        .boxed()
        .shared();
        let failure = Arc::new(Mutex::new(None));
        let handle_failure = failure.clone();
        let worker_failure = failure.clone();
        let worker_cancel = cancel.clone();
        // Dropping an admission future/handle does not abort the accepted work.
        // Receiver EOF itself drains the buffer before releasing these guards.
        tokio::spawn(async move {
            run_session(
                receiver,
                sink,
                guards,
                worker_failure,
                worker_cancel,
                max_delay,
                observer,
            )
            .await;
            let outcome = failure_result(&failure);
            let _ = finished.send(outcome);
        });
        Self {
            handle: Arc::new(SessionHandle {
                sender,
                bytes: Arc::new(Semaphore::new(MAX_BYTES)),
                failure: handle_failure,
                completion,
                cancel,
            }),
        }
    }

    /// Ordinary observations return after bounded ownership transfer. Boundaries
    /// return only after all preceding observations and this event have committed.
    pub async fn on_event(&self, event: ChatDriverEvent) -> echo_agent::error::Result<SinkControl> {
        self.check_failure()?;
        let bytes = encoded_bytes(&event).map_err(|error| {
            let failure = self.record_failure("chat_event_encoding", error);
            failure_error(&failure)
        })?;
        let weight = u32::try_from(bytes.clamp(1, MAX_BYTES))
            .map_err(|error| failure_error(&self.record_failure("chat_event_encoding", error)))?;
        let permit = self
            .handle
            .bytes
            .clone()
            .acquire_many_owned(weight)
            .await
            .map_err(|error| ReactError::Other(format!("chat stream admission closed: {error}")))?;
        self.check_failure()?;
        let (ack, receiver) = oneshot::channel();
        self.handle
            .sender
            .send(Request::Event {
                event,
                bytes,
                admitted_at: tokio::time::Instant::now(),
                permit,
                ack,
            })
            .await
            .map_err(|_| self.owner_closed())?;
        receiver
            .await
            .map_err(|_| self.owner_closed())?
            .map_err(|failure| failure_error(&failure))
    }

    pub async fn flush(&self) -> echo_agent::error::Result<()> {
        if let Some(outcome) = self.handle.completion.peek() {
            return outcome.clone().map_err(|failure| failure_error(&failure));
        }
        self.check_failure()?;
        let (ack, receiver) = oneshot::channel();
        if self.handle.sender.send(Request::Flush(ack)).await.is_err() {
            // Close may have stopped admission while its final physical write
            // is still running. Only that original result can answer this flush.
            return self
                .handle
                .completion
                .clone()
                .await
                .map_err(|failure| failure_error(&failure));
        }
        match receiver.await {
            Ok(outcome) => outcome
                .map(|_| ())
                .map_err(|failure| failure_error(&failure)),
            Err(_) => self
                .handle
                .completion
                .clone()
                .await
                .map_err(|failure| failure_error(&failure)),
        }
    }

    pub(crate) fn completion_receipt(&self) -> ChatJournalCompletion {
        self.handle.completion.clone()
    }

    /// Stop admission and wait for actual drain, including previously queued
    /// requests. Repeated/concurrent closes share the same physical completion.
    pub async fn close(&self) -> echo_agent::error::Result<()> {
        let _ = self.handle.sender.send(Request::Close).await;
        self.handle
            .completion
            .clone()
            .await
            .map_err(|failure| failure_error(&failure))
    }

    pub fn failure(&self) -> Option<AgentFailure> {
        self.handle
            .failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn check_failure(&self) -> echo_agent::error::Result<()> {
        self.failure()
            .map_or(Ok(()), |failure| Err(failure_error(&failure)))
    }

    fn record_failure(&self, code: &str, error: impl std::fmt::Display) -> AgentFailure {
        record_failure(
            &self.handle.failure,
            &self.handle.cancel,
            AgentFailure::message(code, error.to_string()),
        )
    }

    fn owner_closed(&self) -> ReactError {
        let failure = self.failure().unwrap_or_else(|| {
            self.record_failure("chat_projection_closed", "chat journal session is closed")
        });
        failure_error(&failure)
    }
}

fn failure_error(failure: &AgentFailure) -> ReactError {
    ReactError::Other(format!("{}: {}", failure.code, failure.message))
}

fn failure_result(failure: &Mutex<Option<AgentFailure>>) -> Result<(), AgentFailure> {
    failure
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .map_or(Ok(()), Err)
}

fn record_failure(
    failures: &Mutex<Option<AgentFailure>>,
    cancel: &CancellationToken,
    failure: AgentFailure,
) -> AgentFailure {
    let first = failures
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get_or_insert(failure)
        .clone();
    cancel.cancel();
    first
}

async fn run_session(
    mut receiver: mpsc::Receiver<Request>,
    sink: Arc<dyn crate::chat_driver::ChatSink>,
    guards: Vec<InvocationResourceGuard>,
    failure: Arc<Mutex<Option<AgentFailure>>>,
    cancel: CancellationToken,
    max_delay: std::time::Duration,
    observer: Option<ChatJournalBatchObserver>,
) {
    let mut pending = Vec::with_capacity(MAX_EVENTS);
    let mut bytes = 0usize;
    let mut deadline = None;
    loop {
        let request = if let Some(at) = deadline {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(at) => {
                    flush_pending(&mut pending, &sink, &guards, observer.as_ref(), &failure, &cancel).await;
                    bytes = 0;
                    deadline = None;
                    continue;
                }
                request = receiver.recv() => request,
            }
        } else {
            receiver.recv().await
        };
        match request {
            Some(Request::Event {
                event,
                bytes: size,
                admitted_at,
                permit,
                ack,
            }) => {
                if let Err(error) = failure_result(&failure) {
                    let _ = ack.send(Err(error));
                    continue;
                }
                if !is_batchable_stream_event(&event) {
                    flush_pending(
                        &mut pending,
                        &sink,
                        &guards,
                        observer.as_ref(),
                        &failure,
                        &cancel,
                    )
                    .await;
                    bytes = 0;
                    deadline = None;
                    if failure_result(&failure).is_ok() {
                        let mut boundary = vec![Pending {
                            event,
                            _permit: permit,
                        }];
                        flush_pending(
                            &mut boundary,
                            &sink,
                            &guards,
                            observer.as_ref(),
                            &failure,
                            &cancel,
                        )
                        .await;
                    }
                    let _ = ack.send(failure_result(&failure).map(|_| SinkControl::Continue));
                    continue;
                }
                if bytes.saturating_add(size) > MAX_BYTES && !pending.is_empty() {
                    flush_pending(
                        &mut pending,
                        &sink,
                        &guards,
                        observer.as_ref(),
                        &failure,
                        &cancel,
                    )
                    .await;
                    bytes = 0;
                    deadline = None;
                }
                if let Err(error) = failure_result(&failure) {
                    let _ = ack.send(Err(error));
                    continue;
                }
                if pending.is_empty() {
                    deadline = Some(admitted_at + max_delay);
                }
                pending.push(Pending {
                    event,
                    _permit: permit,
                });
                bytes = bytes.saturating_add(size);
                if pending.len() == MAX_EVENTS || bytes >= MAX_BYTES {
                    flush_pending(
                        &mut pending,
                        &sink,
                        &guards,
                        observer.as_ref(),
                        &failure,
                        &cancel,
                    )
                    .await;
                    bytes = 0;
                    deadline = None;
                }
                let _ = ack.send(failure_result(&failure).map(|_| SinkControl::Continue));
            }
            Some(Request::Flush(ack)) => {
                flush_pending(
                    &mut pending,
                    &sink,
                    &guards,
                    observer.as_ref(),
                    &failure,
                    &cancel,
                )
                .await;
                bytes = 0;
                deadline = None;
                let _ = ack.send(failure_result(&failure).map(|_| SinkControl::Continue));
            }
            Some(Request::Close) => receiver.close(),
            None => {
                flush_pending(
                    &mut pending,
                    &sink,
                    &guards,
                    observer.as_ref(),
                    &failure,
                    &cancel,
                )
                .await;
                break;
            }
        }
    }
}

async fn flush_pending(
    pending: &mut Vec<Pending>,
    sink: &Arc<dyn crate::chat_driver::ChatSink>,
    guards: &[InvocationResourceGuard],
    observer: Option<&ChatJournalBatchObserver>,
    failure: &Mutex<Option<AgentFailure>>,
    cancel: &CancellationToken,
) {
    if pending.is_empty() {
        return;
    }
    let accepted = std::mem::take(pending);
    if failure_result(failure).is_err() {
        return;
    }
    if let Some(observe) = observer {
        let events = accepted.iter().map(|item| item.event.clone()).collect();
        if let Err(error) = observe(events).await {
            record_failure(
                failure,
                cancel,
                AgentFailure::message("task_native_projection", error.to_string()),
            );
            return;
        }
    }
    let sink = sink.clone();
    let held_guards = guards.to_vec();
    let result = tokio::task::spawn_blocking(move || {
        let _guards = held_guards;
        let (events, permits): (Vec<_>, Vec<_>) = accepted
            .into_iter()
            .map(|item| (item.event, item._permit))
            .unzip();
        let _permits = permits;
        if sink.on_events(events) {
            Ok(())
        } else {
            Err(sink.rejection_failure().unwrap_or_else(|| {
                AgentFailure::message(
                    "downstream_disconnect",
                    "chat consumer rejected a committed stream group",
                )
            }))
        }
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            record_failure(failure, cancel, error);
        }
        Err(error) => {
            record_failure(
                failure,
                cancel,
                AgentFailure::message("chat_projection_join", error.to_string()),
            );
        }
    }
}

pub(super) fn encoded_bytes(event: &ChatDriverEvent) -> Result<usize, serde_json::Error> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .ok_or_else(|| std::io::Error::other("chat event length overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, event)?;
    Ok(counter.0)
}

struct OwnedRunJournalSink {
    log: Arc<ChatEventLog>,
    workspace: String,
    conversation: String,
    root: String,
    generation: Result<JournalIdentity, String>,
    failure: Mutex<Option<AgentFailure>>,
}

impl crate::chat_driver::ChatSink for OwnedRunJournalSink {
    fn on_event(&self, event: ChatDriverEvent) -> bool {
        let result = self
            .generation
            .as_ref()
            .map_err(|error| error.clone())
            .and_then(|generation| {
                self.log
                    .append_internal(
                        &self.workspace,
                        Some(&self.conversation),
                        &self.root,
                        event,
                        Some(generation),
                    )
                    .map_err(|error| error.to_string())
            });
        self.deliver(result.map(|event| vec![event]))
    }
    fn on_events(&self, events: Vec<ChatDriverEvent>) -> bool {
        if !events.iter().all(is_batchable_stream_event) {
            return events.into_iter().all(|event| self.on_event(event));
        }
        let result = self
            .generation
            .as_ref()
            .map_err(|error| error.clone())
            .and_then(|generation| {
                self.log
                    .append_stream_batch(
                        &self.workspace,
                        Some(&self.conversation),
                        &self.root,
                        generation,
                        events,
                    )
                    .map_err(|error| error.to_string())
            });
        self.deliver(result)
    }
    fn rejection_failure(&self) -> Option<AgentFailure> {
        self.failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl OwnedRunJournalSink {
    fn deliver(&self, result: Result<Vec<ChatEventEnvelope>, String>) -> bool {
        match result {
            Ok(events) => {
                for event in events {
                    // Preserve owned Run publication: a renderer disconnect does
                    // not roll back the original durable Task/Chat observation.
                    if !self.log.deliver_projected_event(&event, &[]) {
                        tracing::warn!("owned Run publication committed; live delivery rejected");
                    }
                }
                true
            }
            Err(error) => {
                self.failure
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get_or_insert_with(|| AgentFailure::message("chat_event_storage", error));
                false
            }
        }
    }
}

/// Task/cron adapters use their captured original Chat owner and live registry.
pub fn bind_owned_run_chat_session(
    log: Arc<ChatEventLog>,
    workspace_id: String,
    conversation_id: String,
    root_turn_id: String,
    guards: Vec<InvocationResourceGuard>,
    cancel: CancellationToken,
) -> ChatJournalSession {
    bind_owned_run_chat_session_internal(
        log,
        workspace_id,
        conversation_id,
        root_turn_id,
        guards,
        cancel,
        None,
    )
}

pub fn bind_owned_run_chat_session_with_observer(
    log: Arc<ChatEventLog>,
    workspace_id: String,
    conversation_id: String,
    root_turn_id: String,
    guards: Vec<InvocationResourceGuard>,
    cancel: CancellationToken,
    observer: ChatJournalBatchObserver,
) -> ChatJournalSession {
    bind_owned_run_chat_session_internal(
        log,
        workspace_id,
        conversation_id,
        root_turn_id,
        guards,
        cancel,
        Some(observer),
    )
}

fn bind_owned_run_chat_session_internal(
    log: Arc<ChatEventLog>,
    workspace_id: String,
    conversation_id: String,
    root_turn_id: String,
    guards: Vec<InvocationResourceGuard>,
    cancel: CancellationToken,
    observer: Option<ChatJournalBatchObserver>,
) -> ChatJournalSession {
    let generation = log
        .bind_stream_generation(&workspace_id, Some(&conversation_id), &root_turn_id)
        .map_err(|error| error.to_string());
    ChatJournalSession::new_internal(
        Arc::new(OwnedRunJournalSink {
            log,
            workspace: workspace_id,
            conversation: conversation_id,
            root: root_turn_id,
            generation,
            failure: Mutex::new(None),
        }),
        guards,
        cancel,
        MAX_DELAY,
        observer,
    )
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
