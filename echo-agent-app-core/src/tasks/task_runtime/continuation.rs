//! EKO long-horizon continuation control plane.
//!
//! A finite RunTurn owns one TaskRuntime driver. This coordinator stays outside
//! that driver, waits for exact driver release, and requests the next turn only
//! when the event-folded TaskRun projection remains eligible. It does not own a
//! second task graph, executor, or completion state machine.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use echo_agent::agent::{AgentHandle, CancellationToken};
use futures::FutureExt;

use crate::chat_resources::ChatResources;
use crate::prepared_turn::PreparedUserTurn;

use super::store::TaskRuntimeStore;
use super::types::{RunTurnBinding, RunTurnOrigin, TaskRunStatus, TurnVisibility};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContinueRequestDisposition {
    Started,
    Joined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContinuationCompletionReason {
    Deferred,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContinuationCompletion {
    pub(crate) terminal: crate::chat_driver::TurnOutcome,
    pub(crate) reason: ContinuationCompletionReason,
}

#[derive(Debug)]
pub(crate) struct ContinuationCompletionWaiter {
    completion_rx: tokio::sync::watch::Receiver<
        Option<Result<ContinuationCompletion, crate::chat_driver::ChatTurnError>>,
    >,
}

impl ContinuationCompletionWaiter {
    pub(crate) async fn wait(
        mut self,
    ) -> Result<ContinuationCompletion, crate::chat_driver::ChatTurnError> {
        loop {
            if let Some(completion) = self.completion_rx.borrow().clone() {
                return completion;
            }
            self.completion_rx.changed().await.map_err(|_| {
                "continuation owner ended without publishing completion".to_string()
            })?;
        }
    }
}

#[derive(Debug)]
pub(crate) struct ContinueRequest {
    pub(crate) disposition: ContinueRequestDisposition,
    pub(crate) completion: ContinuationCompletionWaiter,
}

#[derive(Debug)]
pub(crate) enum ContinueRequestOutcome {
    Running(ContinueRequest),
    MissingLauncher,
}

#[derive(Clone)]
struct ContinuationLauncher {
    fallback_agent: AgentHandle,
    resources: Arc<ChatResources>,
    root_message_id: String,
    foreground: Option<crate::foreground_turn::ForegroundTurnProgress>,
}

impl ContinuationLauncher {
    fn detach_foreground_renderer(&self) -> Self {
        let sink = self
            .resources
            .sink
            .deferred_continuation_sink()
            .unwrap_or_else(|| Arc::new(DetachedContinuationSink));
        Self {
            fallback_agent: self.fallback_agent.clone(),
            resources: Arc::new(ChatResources {
                notification_source: None,
                execution_scope: self.resources.execution_scope.clone(),
                workspace_io_receipt: self.resources.workspace_io_receipt.clone(),
                pool: self.resources.pool.clone(),
                store: None,
                sink,
                webhook_emitter: self.resources.webhook_emitter.clone(),
                conv_id: self.resources.conv_id.clone(),
                root_message_id: self.resources.root_message_id.clone(),
                attachments: self.resources.attachments.clone(),
                cancel: CancellationToken::new(),
                review_integration: self.resources.review_integration.clone(),
                memory_generation: None,
                human_loop_provider: self.resources.human_loop_provider.clone(),
            }),
            root_message_id: self.root_message_id.clone(),
            foreground: None,
        }
    }
}

struct DetachedContinuationSink;

impl crate::chat_driver::ChatSink for DetachedContinuationSink {
    fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
        true
    }
}

#[derive(Clone)]
struct RegisteredLauncher {
    generation: u64,
    launcher: ContinuationLauncher,
}

struct ActiveDispatch {
    generation: u64,
    completion_tx: tokio::sync::watch::Sender<
        Option<Result<ContinuationCompletion, crate::chat_driver::ChatTurnError>>,
    >,
    cancel: CancellationToken,
}

struct OwnedWake {
    generation: u64,
    wake: std::sync::Weak<tokio::sync::Notify>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ContinuationGenerationCut {
    launcher: Option<u64>,
    active: Option<u64>,
    owned: Option<u64>,
}

impl ContinuationGenerationCut {
    fn contains(self, generation: u64) -> bool {
        self.launcher == Some(generation) || self.active == Some(generation)
    }
}

#[cfg(test)]
struct RetryWaitTestBarrier {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[derive(Default)]
struct ContinuationState {
    launchers: HashMap<String, RegisteredLauncher>,
    active: HashMap<String, ActiveDispatch>,
    pending_wakeups: HashSet<String>,
    owned_wakes: HashMap<String, OwnedWake>,
    next_generation: u64,
}

pub(crate) struct TaskContinuationRuntime {
    store: Weak<TaskRuntimeStore>,
    state: Mutex<ContinuationState>,
    shutdown: CancellationToken,
    #[cfg(test)]
    retry_wait_test_barrier: Mutex<Option<RetryWaitTestBarrier>>,
}

impl TaskContinuationRuntime {
    fn new(store: Weak<TaskRuntimeStore>) -> Self {
        Self {
            store,
            state: Mutex::new(ContinuationState::default()),
            shutdown: CancellationToken::new(),
            #[cfg(test)]
            retry_wait_test_barrier: Mutex::new(None),
        }
    }

    fn register_launcher(
        &self,
        run_id: &str,
        fallback_agent: AgentHandle,
        resources: Arc<ChatResources>,
        root_message_id: String,
        foreground: Option<crate::foreground_turn::ForegroundTurnProgress>,
    ) -> ContinuationGenerationCut {
        // A launcher never retains a workspace generation. While a foreground
        // chain is active it carries only the non-owning progress capability;
        // deferred launchers replace that capability and renderer atomically.
        let retained_sink = resources
            .sink
            .continuation_sink()
            .unwrap_or_else(|| resources.sink.clone());
        let retained = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: resources.execution_scope.clone(),
            workspace_io_receipt: resources.workspace_io_receipt.clone(),
            pool: resources.pool.clone(),
            store: None,
            sink: retained_sink,
            webhook_emitter: resources.webhook_emitter.clone(),
            conv_id: resources.conv_id.clone(),
            root_message_id: resources.root_message_id.clone(),
            attachments: resources.attachments.clone(),
            cancel: CancellationToken::new(),
            review_integration: resources.review_integration.clone(),
            memory_generation: None,
            human_loop_provider: resources.human_loop_provider.clone(),
        });
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.next_generation = state.next_generation.saturating_add(1).max(1);
        let generation = state.next_generation;
        state.launchers.insert(
            run_id.to_string(),
            RegisteredLauncher {
                generation,
                launcher: ContinuationLauncher {
                    fallback_agent,
                    resources: retained,
                    root_message_id,
                    foreground,
                },
            },
        );
        // 注册和回执在同一锁内完成，后继注册不能被旧回合的清理接管。
        ContinuationGenerationCut {
            launcher: Some(generation),
            active: None,
            owned: None,
        }
    }

    fn request(self: &Arc<Self>, run_id: &str, origin: RunTurnOrigin) -> ContinueRequestOutcome {
        let (generation, completion_tx, completion_rx, dispatch_cancel) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(generation) = state.launchers.get(run_id).map(|entry| entry.generation) else {
                return ContinueRequestOutcome::MissingLauncher;
            };
            if let Some(active) = state.active.get(run_id) {
                return ContinueRequestOutcome::Running(ContinueRequest {
                    disposition: ContinueRequestDisposition::Joined,
                    completion: ContinuationCompletionWaiter {
                        completion_rx: active.completion_tx.subscribe(),
                    },
                });
            }
            let (completion_tx, completion_rx) = tokio::sync::watch::channel(None);
            let dispatch_cancel = CancellationToken::new();
            state.active.insert(
                run_id.to_string(),
                ActiveDispatch {
                    generation,
                    completion_tx: completion_tx.clone(),
                    cancel: dispatch_cancel.clone(),
                },
            );
            (generation, completion_tx, completion_rx, dispatch_cancel)
        };
        self.spawn_dispatch(
            run_id.to_string(),
            origin,
            generation,
            completion_tx,
            dispatch_cancel,
        );
        ContinueRequestOutcome::Running(ContinueRequest {
            disposition: ContinueRequestDisposition::Started,
            completion: ContinuationCompletionWaiter { completion_rx },
        })
    }

    fn spawn_dispatch(
        self: &Arc<Self>,
        run_id: String,
        origin: RunTurnOrigin,
        generation: u64,
        completion_tx: tokio::sync::watch::Sender<
            Option<Result<ContinuationCompletion, crate::chat_driver::ChatTurnError>>,
        >,
        dispatch_cancel: CancellationToken,
    ) {
        let handle = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle,
            Err(error) => {
                self.finish_dispatch(
                    &run_id,
                    generation,
                    true,
                    ContinuationCompletionReason::Stopped,
                    continuation_failure("continuation_runtime", error.to_string()),
                    completion_tx,
                );
                return;
            }
        };
        let runtime = Arc::clone(self);
        handle.spawn(async move {
            let panic_runtime = Arc::clone(&runtime);
            let panic_run_id = run_id.clone();
            let panic_completion = completion_tx.clone();
            let driven = std::panic::AssertUnwindSafe(runtime.drive_until_deferred(
                run_id,
                origin,
                generation,
                completion_tx,
                dispatch_cancel,
            ))
            .catch_unwind()
            .await;
            if driven.is_err() {
                let terminal = if let Some(store) = panic_runtime.store.upgrade() {
                    store.wait_for_run_driver_idle(&panic_run_id).await;
                    stopped_terminal_for_run(
                        &store,
                        &panic_run_id,
                        continuation_failure(
                            "continuation_panic",
                            "continuation dispatch terminated unexpectedly",
                        ),
                    )
                    .await
                } else {
                    continuation_failure(
                        "continuation_panic",
                        "continuation dispatch terminated unexpectedly",
                    )
                };
                panic_runtime.finish_dispatch(
                    &panic_run_id,
                    generation,
                    true,
                    ContinuationCompletionReason::Stopped,
                    terminal,
                    panic_completion,
                );
            }
        });
    }

    async fn drive_until_deferred(
        self: Arc<Self>,
        run_id: String,
        mut origin: RunTurnOrigin,
        dispatch_generation: u64,
        completion_tx: tokio::sync::watch::Sender<
            Option<Result<ContinuationCompletion, crate::chat_driver::ChatTurnError>>,
        >,
        dispatch_cancel: CancellationToken,
    ) {
        let Some(store) = self.store.upgrade() else {
            self.finish_dispatch(
                &run_id,
                dispatch_generation,
                true,
                ContinuationCompletionReason::Stopped,
                continuation_failure("continuation_store", "TaskRuntime store is unavailable"),
                completion_tx,
            );
            return;
        };
        let mut terminal = crate::chat_driver::TurnOutcome::Completed;
        loop {
            let Some(launcher) = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .launchers
                .get(&run_id)
                .map(|entry| entry.launcher.clone())
            else {
                store.wait_for_run_driver_idle(&run_id).await;
                let terminal = stopped_terminal_for_run(&store, &run_id, terminal).await;
                self.finish_dispatch(
                    &run_id,
                    dispatch_generation,
                    false,
                    ContinuationCompletionReason::Stopped,
                    terminal,
                    completion_tx,
                );
                return;
            };
            let turn_cancel = launcher
                .foreground
                .as_ref()
                .map(crate::foreground_turn::ForegroundTurnProgress::cancellation_token)
                .unwrap_or_else(CancellationToken::new);
            if turn_cancel.is_cancelled() {
                request_continuation_cancel(&store, &run_id).await;
                store.wait_for_run_driver_idle(&run_id).await;
                drop(launcher);
                self.finish_dispatch(
                    &run_id,
                    dispatch_generation,
                    true,
                    ContinuationCompletionReason::Stopped,
                    crate::chat_driver::TurnOutcome::Cancelled,
                    completion_tx,
                );
                return;
            }
            if dispatch_cancel.is_cancelled() {
                store.wait_for_run_driver_idle(&run_id).await;
                let terminal = stopped_terminal_for_run(&store, &run_id, terminal).await;
                drop(launcher);
                self.finish_dispatch(
                    &run_id,
                    dispatch_generation,
                    true,
                    ContinuationCompletionReason::Stopped,
                    terminal,
                    completion_tx,
                );
                return;
            }
            if !store.is_run_driver_admission_open() {
                drop(launcher);
                self.finish_dispatch(
                    &run_id,
                    dispatch_generation,
                    true,
                    ContinuationCompletionReason::Stopped,
                    terminal,
                    completion_tx,
                );
                return;
            }
            tokio::select! {
                _ = turn_cancel.cancelled() => {
                    request_continuation_cancel(&store, &run_id).await;
                    store.wait_for_run_driver_idle(&run_id).await;
                    drop(launcher);
                    self.finish_dispatch(
                        &run_id,
                        dispatch_generation,
                        true,
                        ContinuationCompletionReason::Stopped,
                        crate::chat_driver::TurnOutcome::Cancelled,
                        completion_tx,
                    );
                    return;
                }
                _ = dispatch_cancel.cancelled() => {
                    store.wait_for_run_driver_idle(&run_id).await;
                    let terminal = stopped_terminal_for_run(&store, &run_id, terminal).await;
                    drop(launcher);
                    self.finish_dispatch(
                        &run_id,
                        dispatch_generation,
                        true,
                        ContinuationCompletionReason::Stopped,
                        terminal,
                        completion_tx,
                    );
                    return;
                }
                _ = self.shutdown.cancelled() => {
                    store.wait_for_run_driver_idle(&run_id).await;
                    drop(launcher);
                    self.finish_dispatch(
                        &run_id,
                        dispatch_generation,
                        true,
                        ContinuationCompletionReason::Stopped,
                        terminal,
                        completion_tx,
                    );
                    return;
                }
                _ = store.wait_for_run_driver_idle(&run_id) => {}
            }
            if !store.is_run_driver_admission_open() {
                drop(launcher);
                self.finish_dispatch(
                    &run_id,
                    dispatch_generation,
                    true,
                    ContinuationCompletionReason::Stopped,
                    terminal,
                    completion_tx,
                );
                return;
            }
            match continuation_eligibility(&store, &run_id).await {
                ContinuationEligibility::Ready => {}
                ContinuationEligibility::RetryAt(deadline) => {
                    let delay = (deadline - chrono::Utc::now()).to_std().unwrap_or_default();
                    match self
                        .wait_for_retry_deadline(delay, &turn_cancel, &dispatch_cancel)
                        .await
                    {
                        RetryWaitOutcome::RootCancelled => {
                            request_continuation_cancel(&store, &run_id).await;
                            drop(launcher);
                            self.finish_dispatch(
                                &run_id,
                                dispatch_generation,
                                true,
                                ContinuationCompletionReason::Stopped,
                                crate::chat_driver::TurnOutcome::Cancelled,
                                completion_tx,
                            );
                            return;
                        }
                        RetryWaitOutcome::DispatchCancelled => {
                            store.wait_for_run_driver_idle(&run_id).await;
                            let terminal =
                                stopped_terminal_for_run(&store, &run_id, terminal).await;
                            drop(launcher);
                            self.finish_dispatch(
                                &run_id,
                                dispatch_generation,
                                true,
                                ContinuationCompletionReason::Stopped,
                                terminal,
                                completion_tx,
                            );
                            return;
                        }
                        RetryWaitOutcome::Shutdown => {
                            drop(launcher);
                            self.finish_dispatch(
                                &run_id,
                                dispatch_generation,
                                true,
                                ContinuationCompletionReason::Stopped,
                                terminal,
                                completion_tx,
                            );
                            return;
                        }
                        RetryWaitOutcome::Deadline => {}
                    }
                    continue;
                }
                ContinuationEligibility::Deferred => {
                    drop(launcher);
                    self.finish_dispatch(
                        &run_id,
                        dispatch_generation,
                        false,
                        ContinuationCompletionReason::Deferred,
                        terminal,
                        completion_tx,
                    );
                    return;
                }
                ContinuationEligibility::Stop => {
                    let terminal = stopped_terminal_for_run(&store, &run_id, terminal).await;
                    drop(launcher);
                    self.finish_dispatch(
                        &run_id,
                        dispatch_generation,
                        true,
                        ContinuationCompletionReason::Stopped,
                        terminal,
                        completion_tx,
                    );
                    return;
                }
            }

            let turn_id = uuid::Uuid::new_v4().to_string();
            let binding = RunTurnBinding {
                domain_plugin: None,

                run_id: Some(run_id.clone()),
                turn_id: turn_id.clone(),
                root_message_id: launcher.root_message_id.clone(),
                origin,
                transcript_visibility: TurnVisibility::Internal,
                expected_resume: None,
            };
            let result = drive_continuation_turn(
                launcher,
                Arc::clone(&store),
                run_id.clone(),
                binding,
                turn_cancel,
            )
            .await;
            match result {
                Ok(crate::chat_driver::RunTurnDriveOutcome::Driven(outcome)) => {
                    terminal = outcome.outcome;
                }
                Ok(crate::chat_driver::RunTurnDriveOutcome::Deferred) => {
                    self.finish_dispatch(
                        &run_id,
                        dispatch_generation,
                        false,
                        ContinuationCompletionReason::Deferred,
                        terminal,
                        completion_tx,
                    );
                    return;
                }
                Err(error) => {
                    if error.is_observation() {
                        // Keep the exact active dispatch/launcher generation;
                        // no token step or replacement execution is admitted.
                        completion_tx.send_replace(Some(Err(error)));
                        return;
                    }
                    tracing::warn!(run_id, %error, "long-horizon continuation turn failed");
                    let terminal = if dispatch_cancel.is_cancelled() {
                        store.wait_for_run_driver_idle(&run_id).await;
                        stopped_terminal_for_run(&store, &run_id, terminal).await
                    } else {
                        continuation_failure("continuation_driver", error.to_string())
                    };
                    self.finish_dispatch(
                        &run_id,
                        dispatch_generation,
                        true,
                        ContinuationCompletionReason::Stopped,
                        terminal,
                        completion_tx,
                    );
                    return;
                }
            }
            origin = RunTurnOrigin::Continuation;
            tokio::task::yield_now().await;
        }
    }

    fn finish_dispatch(
        self: &Arc<Self>,
        run_id: &str,
        dispatch_generation: u64,
        remove_launcher: bool,
        reason: ContinuationCompletionReason,
        terminal: crate::chat_driver::TurnOutcome,
        completion_tx: tokio::sync::watch::Sender<
            Option<Result<ContinuationCompletion, crate::chat_driver::ChatTurnError>>,
        >,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let finish =
            settle_dispatch_state(&mut state, run_id, dispatch_generation, remove_launcher);
        let retired_launcher = if matches!(finish, DispatchSettlement::Complete) {
            if remove_launcher {
                state.launchers.remove(run_id)
            } else {
                state.launchers.get(run_id).cloned().and_then(|registered| {
                    state.launchers.insert(
                        run_id.to_string(),
                        RegisteredLauncher {
                            generation: registered.generation,
                            launcher: registered.launcher.detach_foreground_renderer(),
                        },
                    )
                })
            }
        } else {
            None
        };
        let restart_cancel = matches!(finish, DispatchSettlement::Restart(_))
            .then(|| state.active.get(run_id).map(|active| active.cancel.clone()))
            .flatten();
        drop(state);
        // The receipt is the renderer lifetime boundary. Drop the registry's
        // retired launcher outside the state lock and before waking waiters.
        drop(retired_launcher);
        match finish {
            DispatchSettlement::Stale => {}
            DispatchSettlement::Complete => {
                completion_tx.send_replace(Some(Ok(ContinuationCompletion { terminal, reason })));
            }
            DispatchSettlement::Restart(next_generation) => {
                if let Some(dispatch_cancel) = restart_cancel {
                    self.spawn_dispatch(
                        run_id.to_string(),
                        RunTurnOrigin::Continuation,
                        next_generation,
                        completion_tx,
                        dispatch_cancel,
                    );
                } else {
                    completion_tx.send_replace(Some(Ok(ContinuationCompletion {
                        terminal: continuation_failure(
                            "continuation_dispatch",
                            "restarted continuation lost its dispatch cancellation capability",
                        ),
                        reason: ContinuationCompletionReason::Stopped,
                    })));
                }
            }
        }
    }

    async fn wait_for_retry_deadline(
        &self,
        delay: std::time::Duration,
        root_cancel: &CancellationToken,
        dispatch_cancel: &CancellationToken,
    ) -> RetryWaitOutcome {
        let test_release = {
            #[cfg(test)]
            {
                self.retry_wait_test_barrier
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                    .map(|barrier| {
                        let _entered = barrier.entered.send(());
                        barrier.release
                    })
            }
            #[cfg(not(test))]
            {
                None::<tokio::sync::oneshot::Receiver<()>>
            }
        };
        let test_barrier_active = test_release.is_some();
        let test_release = async move {
            match test_release {
                Some(release) => {
                    let _released = release.await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let retry_deadline = async move {
            if test_barrier_active {
                std::future::pending::<()>().await;
            } else {
                tokio::time::sleep(delay).await;
            }
        };
        tokio::select! {
            _ = root_cancel.cancelled() => RetryWaitOutcome::RootCancelled,
            _ = dispatch_cancel.cancelled() => RetryWaitOutcome::DispatchCancelled,
            _ = self.shutdown.cancelled() => RetryWaitOutcome::Shutdown,
            _ = retry_deadline => RetryWaitOutcome::Deadline,
            _ = test_release => RetryWaitOutcome::Deadline,
        }
    }

    fn wake(self: &Arc<Self>, run_id: &str) {
        let (owned_wake, request_now) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let owned_wake = state
                .owned_wakes
                .get(run_id)
                .and_then(|owned| owned.wake.upgrade());
            let request_now = if owned_wake.is_some() {
                false
            } else if state.active.contains_key(run_id) {
                state.pending_wakeups.insert(run_id.to_string());
                false
            } else {
                true
            };
            (owned_wake, request_now)
        };
        if let Some(wake) = owned_wake {
            wake.notify_one();
            return;
        }
        if request_now {
            let outcome = self.request(run_id, RunTurnOrigin::Continuation);
            tracing::debug!(run_id, ?outcome, "continuation wake requested");
        }
    }

    fn capture_generation_cut(&self, run_id: &str) -> ContinuationGenerationCut {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ContinuationGenerationCut {
            launcher: state.launchers.get(run_id).map(|entry| entry.generation),
            active: state.active.get(run_id).map(|entry| entry.generation),
            owned: state.owned_wakes.get(run_id).map(|entry| entry.generation),
        }
    }

    fn clear_launcher_at_cut(&self, run_id: &str, cut: ContinuationGenerationCut) {
        let (launcher, dispatch_cancel, owned_wake) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let launcher = state
                .launchers
                .get(run_id)
                .is_some_and(|launcher| cut.contains(launcher.generation))
                .then(|| state.launchers.remove(run_id))
                .flatten();
            let dispatch_cancel = state.active.get(run_id).and_then(|active| {
                cut.contains(active.generation)
                    .then(|| active.cancel.clone())
            });
            if launcher.is_some() || dispatch_cancel.is_some() {
                state.pending_wakeups.remove(run_id);
            }
            let owned_wake = state.owned_wakes.get(run_id).and_then(|owned| {
                (cut.owned == Some(owned.generation))
                    .then(|| owned.wake.upgrade())
                    .flatten()
            });
            (launcher, dispatch_cancel, owned_wake)
        };
        drop(launcher);
        if let Some(dispatch_cancel) = dispatch_cancel {
            dispatch_cancel.cancel();
        }
        if let Some(owned_wake) = owned_wake {
            owned_wake.notify_one();
        }
    }

    fn clear_launcher_unconditional(&self, run_id: &str) {
        let (launcher, dispatch_cancel, owned_wake) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.active.get(run_id).is_some_and(|active| {
                active.completion_tx.borrow().as_ref().is_some_and(|value| {
                    value
                        .as_ref()
                        .err()
                        .is_some_and(crate::chat_driver::ChatTurnError::is_observation)
                })
            }) {
                return;
            }
            let launcher = state.launchers.remove(run_id);
            state.pending_wakeups.remove(run_id);
            let dispatch_cancel = state.active.get(run_id).map(|active| active.cancel.clone());
            let owned_wake = state
                .owned_wakes
                .get(run_id)
                .and_then(|owned| owned.wake.upgrade());
            (launcher, dispatch_cancel, owned_wake)
        };
        drop(launcher);
        if let Some(dispatch_cancel) = dispatch_cancel {
            dispatch_cancel.cancel();
        }
        if let Some(owned_wake) = owned_wake {
            owned_wake.notify_one();
        }
    }

    fn clear_all_launchers(&self) {
        self.shutdown.cancel();
        let (launchers, dispatch_cancels, owned_wakes) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let protected = state
                .active
                .iter()
                .filter(|(_, active)| {
                    active.completion_tx.borrow().as_ref().is_some_and(|value| {
                        value
                            .as_ref()
                            .err()
                            .is_some_and(crate::chat_driver::ChatTurnError::is_observation)
                    })
                })
                .map(|(id, _)| id.clone())
                .collect::<std::collections::HashSet<_>>();
            let retired_ids = state
                .launchers
                .keys()
                .filter(|id| !protected.contains(*id))
                .cloned()
                .collect::<Vec<_>>();
            let launchers = retired_ids
                .into_iter()
                .filter_map(|id| state.launchers.remove(&id))
                .collect::<Vec<_>>();
            state.pending_wakeups.clear();
            let dispatch_cancels = state
                .active
                .values()
                .map(|active| active.cancel.clone())
                .collect::<Vec<_>>();
            let owned_wakes = state
                .owned_wakes
                .values()
                .filter_map(|owned| owned.wake.upgrade())
                .collect::<Vec<_>>();
            (launchers, dispatch_cancels, owned_wakes)
        };
        drop(launchers);
        for dispatch_cancel in dispatch_cancels {
            dispatch_cancel.cancel();
        }
        for owned_wake in owned_wakes {
            owned_wake.notify_one();
        }
    }
}

/// 自动续接的输入指令：只指向权威 TaskRuntime 投影，不复制第二份 Goal、
/// 总结或完成规则，也不重放用户原文。测试复用同一措辞，避免测试与生产漂移。
pub(crate) fn continuation_turn_instruction(run_id: &str) -> String {
    format!(
        "Continue the existing TaskRun {run_id} toward its unchanged Goal. Reload the authoritative TaskRuntime projection, execute the next useful work by direct tools or ordinary delegation as needed. This is internal continuation context, not a new user request."
    )
}

async fn drive_continuation_turn(
    launcher: ContinuationLauncher,
    store: Arc<TaskRuntimeStore>,
    run_id: String,
    binding: RunTurnBinding,
    cancel: CancellationToken,
) -> Result<crate::chat_driver::RunTurnDriveOutcome, crate::chat_driver::ChatTurnError> {
    let resources = Arc::new(ChatResources {
        notification_source: None,
        execution_scope: launcher.resources.execution_scope.clone(),
        workspace_io_receipt: launcher.resources.workspace_io_receipt.clone(),
        pool: launcher.resources.pool.clone(),
        store: Some(store),
        sink: launcher.resources.sink.clone(),
        webhook_emitter: launcher.resources.webhook_emitter.clone(),
        conv_id: launcher.resources.conv_id.clone(),
        root_message_id: launcher.resources.root_message_id.clone(),
        attachments: launcher.resources.attachments.clone(),
        cancel,
        review_integration: launcher.resources.review_integration.clone(),
        memory_generation: None,
        human_loop_provider: launcher.resources.human_loop_provider.clone(),
    });
    let progress = launcher.foreground.clone();
    let execute = move |resources: Arc<ChatResources>| async move {
        let turn = PreparedUserTurn::runtime_instruction(continuation_turn_instruction(&run_id));
        let human_loop_provider = resources.human_loop_provider.clone();
        if let Some(pool) = resources.pool.clone() {
            let pool_key = resources
                .conv_id
                .clone()
                .unwrap_or_else(|| format!("__continuation__:{run_id}"));
            crate::chat_driver::drive_pooled_chat_continuation_turn(
                pool,
                &pool_key,
                move |agent| async move {
                    if let Some(provider) = human_loop_provider {
                        agent
                            .write_async(|agent| {
                                Box::pin(async move {
                                    agent.set_human_loop_provider_preserving_approvals(provider);
                                })
                            })
                            .await;
                    }
                    Ok(())
                },
                &turn,
                resources,
                binding,
            )
            .await
        } else {
            if let Some(provider) = human_loop_provider {
                launcher
                    .fallback_agent
                    .write_async(|agent| {
                        Box::pin(async move {
                            agent.set_human_loop_provider_preserving_approvals(provider);
                        })
                    })
                    .await;
            }
            crate::chat_driver::drive_chat_continuation_turn(
                &launcher.fallback_agent,
                &turn,
                resources,
                binding,
            )
            .await
        }
    };
    match progress {
        Some(progress) => progress.scope_chat(resources, execute).await,
        None => execute(resources).await,
    }
}

fn continuation_failure(code: &str, message: impl Into<String>) -> crate::chat_driver::TurnOutcome {
    crate::chat_driver::TurnOutcome::Failed(echo_agent::error::AgentFailure::message(code, message))
}

async fn stopped_terminal_for_run(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    previous: crate::chat_driver::TurnOutcome,
) -> crate::chat_driver::TurnOutcome {
    let lookup_run_id = run_id.to_string();
    let run = super::executor::TaskRuntimeOperation::new(store.clone())
        .run_store("load stopped continuation TaskRun", move |store| {
            store.get_run(&lookup_run_id)
        })
        .await;
    match run {
        Ok(Some(run)) => match run.status {
            TaskRunStatus::Cancelled => crate::chat_driver::TurnOutcome::Cancelled,
            TaskRunStatus::Failed => continuation_failure(
                "continuation_stopped",
                format!("TaskRun {run_id} stopped after entering Failed"),
            ),
            TaskRunStatus::Pending
            | TaskRunStatus::Running
            | TaskRunStatus::Paused
            | TaskRunStatus::Interrupted
            | TaskRunStatus::Completed => match previous {
                crate::chat_driver::TurnOutcome::Cancelled
                    if run.status == TaskRunStatus::Paused =>
                {
                    crate::chat_driver::TurnOutcome::Completed
                }
                other => other,
            },
        },
        Ok(None) => continuation_failure(
            "continuation_stopped",
            format!("TaskRun {run_id} disappeared before continuation completion"),
        ),
        Err(error) => continuation_failure(
            "continuation_stopped",
            format!("TaskRun {run_id} completion could not be read: {error}"),
        ),
    }
}

fn settle_dispatch_state(
    state: &mut ContinuationState,
    run_id: &str,
    dispatch_generation: u64,
    remove_launcher: bool,
) -> DispatchSettlement {
    if state.active.get(run_id).map(|active| active.generation) != Some(dispatch_generation) {
        return DispatchSettlement::Stale;
    }
    let pending_wakeup = state.pending_wakeups.remove(run_id);
    let has_newer_launcher = state
        .launchers
        .get(run_id)
        .is_some_and(|entry| entry.generation > dispatch_generation);
    let should_restart = has_newer_launcher || (pending_wakeup && !remove_launcher);
    if should_restart {
        let next_generation = state
            .launchers
            .get(run_id)
            .map(|entry| entry.generation)
            .unwrap_or(dispatch_generation);
        if let Some(active) = state.active.get_mut(run_id) {
            active.generation = next_generation;
            active.cancel = CancellationToken::new();
        }
        return DispatchSettlement::Restart(next_generation);
    }
    state.active.remove(run_id);
    DispatchSettlement::Complete
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchSettlement {
    Stale,
    Complete,
    Restart(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryWaitOutcome {
    Deadline,
    RootCancelled,
    DispatchCancelled,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContinuationEligibility {
    Ready,
    RetryAt(chrono::DateTime<chrono::Utc>),
    Deferred,
    Stop,
}

async fn continuation_eligibility(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
) -> ContinuationEligibility {
    let activity_run_id = run_id.to_string();
    let runtime_active = super::executor::TaskRuntimeOperation::new(store.clone())
        .run_store("defer active continuation runtime", move |store| {
            store.defer_continuation_if_runtime_active(&activity_run_id)
        })
        .await;
    let runtime_active = match runtime_active {
        Ok(runtime_active) => runtime_active,
        Err(error) => {
            tracing::warn!(run_id, %error, "continuation activity could not be inspected");
            return ContinuationEligibility::Stop;
        }
    };
    if runtime_active {
        return ContinuationEligibility::Deferred;
    }
    let lookup_run_id = run_id.to_string();
    let Ok(Some(snapshot)) = super::executor::TaskRuntimeOperation::new(store.clone())
        .run_store("load continuation eligibility", move |store| {
            store.get_run_state(&lookup_run_id)
        })
        .await
    else {
        return ContinuationEligibility::Stop;
    };
    if snapshot.run.status != TaskRunStatus::Running {
        return ContinuationEligibility::Stop;
    }
    let Some(continuation) = snapshot.continuation else {
        return ContinuationEligibility::Stop;
    };
    if !continuation.enabled || continuation.active_turn.is_some() {
        return ContinuationEligibility::Stop;
    }
    if continuation.deferred {
        return ContinuationEligibility::Deferred;
    }
    if let Some(retry) = continuation.provider_retry {
        if retry.exhausted {
            return ContinuationEligibility::Stop;
        }
        if retry.next_retry_at > chrono::Utc::now() {
            return ContinuationEligibility::RetryAt(retry.next_retry_at);
        }
    }
    if continuation
        .token_budget
        .is_some_and(|budget| continuation.tokens_used >= budget)
        || continuation
            .time_budget_seconds
            .is_some_and(|budget| continuation.time_used_seconds >= budget)
    {
        return ContinuationEligibility::Stop;
    }
    ContinuationEligibility::Ready
}

async fn request_continuation_cancel(store: &Arc<TaskRuntimeStore>, run_id: &str) {
    let run_id = run_id.to_string();
    if let Err(error) = super::executor::TaskRuntimeOperation::new(store.clone())
        .run_store("cancel continuation TaskRun", move |store| {
            store.request_cancel(&run_id)
        })
        .await
    {
        tracing::warn!(%error, "failed to persist continuation cancellation");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnedContinueOutcome {
    Ready,
    Stop,
    Cancelled,
    Shutdown,
}

/// Wait for the next finite turn while the current canonical driver still owns
/// its registration. This shares the detached runtime's eligibility, durable
/// provider deadline, shutdown token, and cell wake source, but owns no second
/// active/generation/pending state.
pub(crate) async fn await_owned_continue(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    cancel: &CancellationToken,
) -> OwnedContinueOutcome {
    let runtime = runtime_for(store);
    let wake = Arc::new(tokio::sync::Notify::new());
    let owned_generation = {
        let mut state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.next_generation = state.next_generation.saturating_add(1).max(1);
        let generation = state.next_generation;
        state.owned_wakes.insert(
            run_id.to_string(),
            OwnedWake {
                generation,
                wake: Arc::downgrade(&wake),
            },
        );
        generation
    };

    let outcome = loop {
        let notified = wake.notified();
        match continuation_eligibility(store, run_id).await {
            ContinuationEligibility::Ready => break OwnedContinueOutcome::Ready,
            ContinuationEligibility::Stop => break OwnedContinueOutcome::Stop,
            ContinuationEligibility::Deferred => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break OwnedContinueOutcome::Cancelled,
                    _ = runtime.shutdown.cancelled() => break OwnedContinueOutcome::Shutdown,
                    _ = notified => {}
                }
            }
            ContinuationEligibility::RetryAt(deadline) => {
                let delay = (deadline - chrono::Utc::now()).to_std().unwrap_or_default();
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break OwnedContinueOutcome::Cancelled,
                    _ = runtime.shutdown.cancelled() => break OwnedContinueOutcome::Shutdown,
                    _ = notified => {}
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    };
    let mut state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let matches_current = state.owned_wakes.get(run_id).is_some_and(|registered| {
        registered.generation == owned_generation
            && registered
                .wake
                .upgrade()
                .is_some_and(|registered| Arc::ptr_eq(&registered, &wake))
    });
    if matches_current {
        state.owned_wakes.remove(run_id);
    }
    outcome
}

fn runtime_for(store: &Arc<TaskRuntimeStore>) -> Arc<TaskContinuationRuntime> {
    store
        .continuation_runtime
        .get_or_init(|| Arc::new(TaskContinuationRuntime::new(Arc::downgrade(store))))
        .clone()
}

pub(crate) fn register_launcher(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    fallback_agent: AgentHandle,
    resources: Arc<ChatResources>,
    root_message_id: String,
    foreground: Option<crate::foreground_turn::ForegroundTurnProgress>,
) -> ContinuationGenerationCut {
    runtime_for(store).register_launcher(
        run_id,
        fallback_agent,
        resources,
        root_message_id,
        foreground,
    )
}

pub(crate) fn request_continue(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    origin: RunTurnOrigin,
) -> ContinueRequestOutcome {
    runtime_for(store).request(run_id, origin)
}

#[cfg(test)]
pub(crate) fn runtime_state_for_test(
    store: &TaskRuntimeStore,
    run_id: &str,
) -> (Option<u64>, Option<u64>, bool) {
    let Some(runtime) = store.continuation_runtime.get() else {
        return (None, None, false);
    };
    let state = runtime
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    (
        state.launchers.get(run_id).map(|entry| entry.generation),
        state.active.get(run_id).map(|entry| entry.generation),
        state.pending_wakeups.contains(run_id),
    )
}

pub(crate) fn clear_launcher(store: &TaskRuntimeStore, run_id: &str) {
    if let Some(runtime) = store.continuation_runtime.get() {
        runtime.clear_launcher_unconditional(run_id);
    }
}

pub(crate) fn capture_generation_cut(
    store: &TaskRuntimeStore,
    run_id: &str,
) -> ContinuationGenerationCut {
    store
        .continuation_runtime
        .get()
        .map(|runtime| runtime.capture_generation_cut(run_id))
        .unwrap_or_default()
}

pub(crate) fn clear_launcher_at_cut(
    store: &TaskRuntimeStore,
    run_id: &str,
    cut: ContinuationGenerationCut,
) {
    if let Some(runtime) = store.continuation_runtime.get() {
        runtime.clear_launcher_at_cut(run_id, cut);
    }
}

pub(crate) fn shutdown(store: &TaskRuntimeStore) {
    if let Some(runtime) = store.continuation_runtime.get() {
        runtime.clear_all_launchers();
    }
}

/// A completed background cell or settled ordinary invocation is a concrete wake-up,
/// not a reason to spin model turns. Only a Running run that explicitly
/// deferred (for active cells or in-flight subagent work) is resumed here,
/// and only once the runtime is quiet — no active background cells and no
/// live ordinary calls. User-paused and recovery-paused runs remain under
/// user control.
pub(crate) fn wake_deferred_when_runtime_quiet(store: &Arc<TaskRuntimeStore>, run_id: &str) {
    match store.resume_deferred_continuation_if_quiet(run_id) {
        Ok(true) => runtime_for(store).wake(run_id),
        Ok(false) => {}
        Err(error) => tracing::warn!(run_id, %error, "failed to clear continuation deferral"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 先修三处launcher根身份与driver header，再把此case作为独立surface结果RED。
    #[tokio::test]
    async fn channel_foreground_completed_retry_returns_completed_without_erasing_first_failure()
    -> anyhow::Result<()> {
        use super::super::types::RuntimeEventKind;
        use crate::chat_driver::{ChatDriverEvent, TurnOutcome};
        use crate::chat_event_log::{
            ChatEventLog, ChatEventRetention, ChatSurface, bind_surface_chat_sink,
        };
        use crate::foreground_turn::{
            ForegroundTurnControl, ForegroundTurnSurface, drive_foreground_chat,
        };
        use echo_agent::agent::{AgentConfig, AgentEvent, ExecutionStatusKind, ReactAgent};

        let directory = tempfile::tempdir()?;
        let execution_scope = test_execution_scope();
        let workspace_id = execution_scope.workspace_id().to_string();
        let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
            directory.path().join("task-state.sqlite"),
            "continuation-original-fixture",
            &workspace_id,
        )?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database,
            &workspace_id,
        )?);
        let _resource_scope = store.test_resource_scope();
        let root_message = "foreground-retry-surface-root";
        let conversation = "channel:foreground-retry-history";
        let run_id = super::super::task_tools::formal_run_id_for_turn(root_message);
        let log = Arc::new(ChatEventLog::open(
            directory.path().join("chat-events"),
            ChatEventRetention::default(),
        )?);
        let sink = bind_surface_chat_sink(
            ChatSurface::Channel,
            Arc::new(DetachedContinuationSink),
            log.clone(),
            Arc::new(crate::tool_execution::ToolExecutionRepository::open(
                directory.path().join("tools"),
            )?),
            workspace_id.clone(),
            Some(conversation.to_string()),
            root_message,
        );
        let model = Arc::new(
            echo_agent::testing::MockLlmClient::new()
                .with_network_error("original foreground retry transport failure")
                .with_response("前台真实续接完成后的回答。"),
        );
        let mut raw = ReactAgent::new(
            AgentConfig::minimal("foreground-retry", "foreground-retry").llm_max_retries(0),
        );
        raw.set_llm_client(model.clone());
        let agent = AgentHandle::new(raw);
        let foreground = ForegroundTurnControl::default();
        let lease = foreground.begin_scoped(
            workspace_id.clone(),
            ForegroundTurnSurface::Channel,
            conversation,
            root_message,
        )?;
        let cancel = lease.cancellation_token();
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope,
            workspace_io_receipt: None,
            pool: None,
            store: Some(store.clone()),
            sink,
            webhook_emitter: None,
            conv_id: Some(conversation.to_string()),
            root_message_id: root_message.to_string(),
            attachments: Vec::new(),
            cancel: cancel.clone(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let input = PreparedUserTurn {
            instruction: "经真实Channel前台owner等待原任务续接完成".into(),
            resources: Vec::new(),
            authorship: crate::prepared_turn::InstructionAuthorship::User,
            agent_input: None,
        };
        // 原foreground入口自己wait原completion；不手工drive有限turn、不换launcher资源。
        let outer = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drive_foreground_chat(lease, &agent, &input, resources),
        )
        .await??;
        // 先核真正的恢复成功及原记录，防未修root的断流RED冒充下方overlay RED。
        let state = store
            .get_run_state(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("原TaskRun丢失"))?;
        assert_eq!(
            state.run.status,
            TaskRunStatus::Completed,
            "此独立控制须先通过root/header修复"
        );
        assert_eq!(model.call_count(), 2);
        let facts = store.list_events(&run_id, 0)?;
        assert!(
            facts
                .iter()
                .any(|fact| fact.event_type == RuntimeEventKind::RunProviderRetryScheduled)
        );
        assert!(
            !facts
                .iter()
                .any(|fact| fact.event_type == RuntimeEventKind::RunCancelled)
        );
        let finished = facts
            .iter()
            .filter(|fact| fact.event_type == RuntimeEventKind::RunTurnFinished)
            .collect::<Vec<_>>();
        assert_eq!(finished.len(), 2);
        let first = finished
            .iter()
            .find(|fact| {
                fact.payload
                    .get("turn_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(root_message)
            })
            .ok_or_else(|| anyhow::anyhow!("首有限turn原记录缺失"))?;
        assert_eq!(
            first
                .payload
                .get("status")
                .and_then(serde_json::Value::as_str),
            Some("failed")
        );
        let first_failure: echo_agent::error::AgentFailure = serde_json::from_value(
            first
                .payload
                .get("agent_failure")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("首typed failure缺失"))?,
        )?;
        assert_eq!(first_failure.code, "llm_network");
        assert_eq!(
            first_failure.category,
            echo_agent::error::AgentFailureCategory::Llm
        );
        assert!(first_failure.retryable);
        let replay = log.replay(&workspace_id, Some(conversation), root_message, 0)?;
        assert!(!replay.truncated);
        let mut statuses = std::collections::BTreeMap::<String, Vec<ExecutionStatusKind>>::new();
        let mut original_failure_seen = false;
        for event in &replay.events {
            assert_eq!(event.root_turn_id, root_message);
            assert_eq!(event.message_id, root_message);
            if let ChatDriverEvent::Agent(envelope) = &event.payload {
                assert_eq!(
                    envelope.message_id.as_ref().map(|id| id.as_str()),
                    Some(root_message)
                );
                if let AgentEvent::ExecutionStatus(status) = &envelope.payload {
                    assert!(!status.adapter_generated);
                    assert_eq!(
                        envelope.execution_id.as_ref().map(|id| id.as_str()),
                        Some(status.execution_id.as_str())
                    );
                    assert_ne!(status.status, ExecutionStatusKind::Cancelled);
                    statuses
                        .entry(envelope.turn_id.as_str().to_string())
                        .or_default()
                        .push(status.status.clone());
                }
                if let AgentEvent::Error { failure, .. } = &envelope.payload {
                    assert_ne!(failure.code, "downstream_disconnect");
                    if envelope.turn_id.as_str() == root_message {
                        assert_eq!(failure, &first_failure);
                        original_failure_seen = true;
                    }
                }
            }
        }
        assert!(original_failure_seen);
        assert_eq!(statuses.len(), 2, "必须有同root但不同有限turn的原生轨迹");
        for (turn, actual) in &statuses {
            assert_eq!(actual.first(), Some(&ExecutionStatusKind::Started));
            let terminal = if turn == root_message {
                ExecutionStatusKind::Failed
            } else {
                ExecutionStatusKind::Settled
            };
            assert_eq!(actual.last(), Some(&terminal));
        }
        assert!(statuses.contains_key(root_message));
        assert!(!cancel.is_cancelled());
        assert!(
            foreground
                .snapshot_scoped(&workspace_id, ForegroundTurnSurface::Channel, conversation)
                .is_none()
        );
        store
            .shutdown_run_drivers()
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        // 这才是独立RED：实际Run与后继都成功，但旧overlay仍返回首Failed给channel Terminal。
        assert_eq!(
            outer,
            TurnOutcome::Completed,
            "原Run已Completed，手机Terminal不得沿用首有限Failed"
        );
        Ok(())
    }

    /// 走首次drive_chat自动注册的launcher，不能用手工续接资源掩盖根身份丢失。
    #[tokio::test]
    async fn channel_journal_root_survives_real_launcher_provider_retry() -> anyhow::Result<()> {
        use super::super::types::RuntimeEventKind;
        use crate::chat_driver::{ChatDriverEvent, ChatSink, TurnOutcome};
        use crate::chat_event_log::{
            ChatEventLog, ChatEventRetention, ChatSurface, bind_surface_chat_sink,
        };
        use echo_agent::agent::{AgentConfig, AgentEvent, ExecutionStatusKind, ReactAgent};

        struct LauncherCompletionProbe {
            store: Weak<TaskRuntimeStore>,
            run_id: String,
            request: Mutex<Option<tokio::sync::oneshot::Sender<ContinueRequestOutcome>>>,
        }
        impl ChatSink for LauncherCompletionProbe {
            fn on_event(&self, event: ChatDriverEvent) -> bool {
                let first_provider_failure = matches!(&event,
                    ChatDriverEvent::Agent(envelope) if matches!(&envelope.payload,
                        AgentEvent::Error { failure, .. } if failure.code == "llm_network" && failure.retryable));
                // bind_surface_chat_sink已先写原journal；只取得真实completion，
                // 不构造/修改launcher，不跳过原driver释放或provider retry期限。
                if first_provider_failure
                    && let Some(sender) = self
                        .request
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .take()
                {
                    let request = self
                        .store
                        .upgrade()
                        .map_or(ContinueRequestOutcome::MissingLauncher, |store| {
                            request_continue(&store, &self.run_id, RunTurnOrigin::Continuation)
                        });
                    let _sent = sender.send(request);
                }
                true
            }
        }

        let directory = tempfile::tempdir()?;
        let execution_scope = test_execution_scope();
        let workspace_id = execution_scope.workspace_id().to_string();
        let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
            directory.path().join("task-state.sqlite"),
            "continuation-original-fixture",
            &workspace_id,
        )?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database,
            &workspace_id,
        )?);
        let _resource_scope = store.test_resource_scope();
        let root_message = "launcher-surface-root";
        let conversation = "channel:launcher-history";
        let run_id = super::super::task_tools::formal_run_id_for_turn(root_message);
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let probe = Arc::new(LauncherCompletionProbe {
            store: Arc::downgrade(&store),
            run_id: run_id.clone(),
            request: Mutex::new(Some(request_tx)),
        });
        let log = Arc::new(ChatEventLog::open(
            directory.path().join("chat-events"),
            ChatEventRetention::default(),
        )?);
        let sink = bind_surface_chat_sink(
            ChatSurface::Channel,
            probe.clone(),
            log.clone(),
            Arc::new(crate::tool_execution::ToolExecutionRepository::open(
                directory.path().join("tools"),
            )?),
            workspace_id.clone(),
            Some(conversation.to_string()),
            root_message,
        );
        let model = Arc::new(
            echo_agent::testing::MockLlmClient::new()
                .with_network_error("original launcher retry transport failure")
                .with_response("自动续接后的原回答。"),
        );
        let mut raw = ReactAgent::new(
            AgentConfig::minimal("launcher-history", "launcher-history").llm_max_retries(0),
        );
        raw.set_llm_client(model.clone());
        let agent = AgentHandle::new(raw);
        let cancel = CancellationToken::new();
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope,
            workspace_io_receipt: None,
            pool: None,
            store: Some(store.clone()),
            sink,
            webhook_emitter: None,
            conv_id: Some(conversation.to_string()),
            root_message_id: root_message.to_string(),
            attachments: Vec::new(),
            cancel: cancel.clone(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let input = PreparedUserTurn {
            instruction: "经原launcher继续同一任务".into(),
            resources: Vec::new(),
            authorship: crate::prepared_turn::InstructionAuthorship::User,
            agent_input: None,
        };
        let operation = async {
            let observe_completion = async {
                let request = request_rx.await?;
                let ContinueRequestOutcome::Running(request) = request else {
                    return Err(anyhow::anyhow!("真实首轮已投递但自动launcher缺失"));
                };
                Ok::<_, anyhow::Error>(request.completion.wait().await?)
            };
            let (first, completion) = tokio::join!(
                crate::chat_driver::drive_chat(&agent, &input, resources),
                observe_completion
            );
            Ok::<_, anyhow::Error>((first?, completion?))
        };
        // 只作既有30秒死锁保护，不缩短/绕过任何生产retry deadline。
        let (first, completion) =
            tokio::time::timeout(std::time::Duration::from_secs(30), operation).await??;
        let TurnOutcome::Failed(first_failure) = first else {
            return Err(anyhow::anyhow!(
                "首次有限turn没有保留typed provider failure"
            ));
        };
        assert_eq!(first_failure.code, "llm_network");
        assert_eq!(
            first_failure.category,
            echo_agent::error::AgentFailureCategory::Llm
        );
        assert!(first_failure.retryable);
        assert_eq!(completion.terminal, TurnOutcome::Completed);
        assert_eq!(completion.reason, ContinuationCompletionReason::Stopped);
        assert_eq!(
            model.call_count(),
            2,
            "必须真正执行失败首轮和成功续轮各一次"
        );
        assert!(
            !cancel.is_cancelled(),
            "真实provider failure不能冒成原用户取消"
        );
        let state = store
            .get_run_state(&run_id)?
            .ok_or_else(|| anyhow::anyhow!("原TaskRun丢失"))?;
        assert_eq!(state.run.status, TaskRunStatus::Completed);
        let facts = store.list_events(&run_id, 0)?;
        assert!(
            facts
                .iter()
                .any(|fact| fact.event_type == RuntimeEventKind::RunProviderRetryScheduled)
        );
        assert!(
            !facts
                .iter()
                .any(|fact| fact.event_type == RuntimeEventKind::RunCancelled)
        );
        let finished = facts
            .iter()
            .filter(|fact| fact.event_type == RuntimeEventKind::RunTurnFinished)
            .collect::<Vec<_>>();
        assert_eq!(finished.len(), 2);
        let original_failure = finished
            .iter()
            .find(|fact| {
                fact.payload
                    .get("turn_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(root_message)
            })
            .and_then(|fact| fact.payload.get("agent_failure"))
            .ok_or_else(|| anyhow::anyhow!("首typed failure没有原样持久化"))?;
        assert_eq!(original_failure, &serde_json::to_value(&first_failure)?);
        let replay = log.replay(&workspace_id, Some(conversation), root_message, 0)?;
        assert!(!replay.truncated);
        let mut turns = std::collections::BTreeSet::new();
        let mut statuses = std::collections::BTreeMap::<String, Vec<ExecutionStatusKind>>::new();
        for event in &replay.events {
            assert_eq!(event.root_turn_id, root_message);
            assert_eq!(event.message_id, root_message);
            if let ChatDriverEvent::Agent(envelope) = &event.payload {
                turns.insert(envelope.turn_id.as_str().to_string());
                assert_eq!(
                    envelope.message_id.as_ref().map(|id| id.as_str()),
                    Some(root_message)
                );
                if let AgentEvent::ExecutionStatus(status) = &envelope.payload {
                    assert!(!status.adapter_generated);
                    assert_eq!(
                        envelope.execution_id.as_ref().map(|id| id.as_str()),
                        Some(status.execution_id.as_str())
                    );
                    assert_ne!(status.status, ExecutionStatusKind::Cancelled);
                    statuses
                        .entry(envelope.turn_id.as_str().to_string())
                        .or_default()
                        .push(status.status.clone());
                }
                if let AgentEvent::Error { failure, .. } = &envelope.payload {
                    assert_ne!(failure.code, "downstream_disconnect");
                }
            }
        }
        assert_eq!(turns.len(), 2);
        assert!(turns.contains(root_message));
        let continuation_turn = turns
            .iter()
            .find(|turn| turn.as_str() != root_message)
            .ok_or_else(|| anyhow::anyhow!("没有真实新有限turn"))?;
        for (turn, terminal) in [
            (root_message, ExecutionStatusKind::Failed),
            (continuation_turn.as_str(), ExecutionStatusKind::Settled),
        ] {
            let actual = statuses
                .get(turn)
                .ok_or_else(|| anyhow::anyhow!("原生status轨迹缺失"))?;
            assert_eq!(actual.first(), Some(&ExecutionStatusKind::Started));
            assert_eq!(actual.last(), Some(&terminal));
        }
        store
            .shutdown_run_drivers()
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        Ok(())
    }

    struct DropTrackingSink(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropTrackingSink {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl crate::chat_driver::ChatSink for DropTrackingSink {
        fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
            true
        }
    }

    struct DropOrderSink {
        entered: std::sync::mpsc::SyncSender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Drop for DropOrderSink {
        fn drop(&mut self) {
            let _entered = self.entered.send(());
            let _released = self
                .release
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .recv_timeout(std::time::Duration::from_secs(5));
        }
    }

    impl crate::chat_driver::ChatSink for DropOrderSink {
        fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
            true
        }
    }

    fn test_execution_scope() -> crate::workspace::WorkspaceExecutionScope {
        crate::workspace::WorkspaceExecutionScope::workspace(
            &crate::workspace::WorkspaceId::from_name("continuation-test"),
            ".",
        )
    }

    fn scoped_memory_store() -> anyhow::Result<TaskRuntimeStore> {
        // 与原 ChatResources 共用同一 workspace 身份，不借随机 test scope。
        let execution_scope = test_execution_scope();
        let workspace_id = execution_scope.workspace_id();
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "continuation-test-generation",
            Some(workspace_id),
        )?;
        TaskRuntimeStore::open_for_workspace_sqlite(database, workspace_id)
    }

    fn retry_wait_fixture(
        run_id: &str,
    ) -> Result<(Arc<TaskRuntimeStore>, AgentHandle, Arc<ChatResources>), String> {
        let store = Arc::new(scoped_memory_store().map_err(|error| error.to_string())?);
        store
            .create_run(
                run_id,
                &store.active_workspace_id(),
                &format!("{run_id}-conversation"),
                &format!("{run_id}-root"),
                super::super::types::DomainProfile::General,
                "wait for provider retry",
                "agent_task_plan",
                super::super::types::AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run(run_id, TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .configure_run_continuation(run_id, true, false, None, None)
            .map_err(|error| error.to_string())?;
        store
            .schedule_provider_retry_at_for_test(
                run_id,
                "retry-wait-test",
                chrono::Utc::now()
                    .checked_add_signed(chrono::Duration::minutes(1))
                    .ok_or_else(|| "retry test clock overflowed".to_string())?,
            )
            .map_err(|error| error.to_string())?;
        let agent = AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("continuation-retry-wait")
                .llm_client(Arc::new(
                    echo_agent::testing::MockLlmClient::new()
                        .with_model_name("continuation-retry-wait"),
                ))
                .build()
                .map_err(|error| error.to_string())?,
        );
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: test_execution_scope(),
            workspace_io_receipt: None,
            pool: None,
            store: Some(store.clone()),
            sink: Arc::new(DetachedContinuationSink),
            webhook_emitter: None,
            conv_id: Some(format!("{run_id}-conversation")),
            root_message_id: format!("{run_id}-root"),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        Ok((store, agent, resources))
    }

    #[tokio::test]
    async fn registered_cut_cannot_retire_replacement_renderer() -> Result<(), String> {
        let (store, agent, mut resources) = retry_wait_fixture("renderer-generation")?;
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        Arc::get_mut(&mut resources)
            .ok_or_else(|| "测试资源在注册前已有其它所有者".to_string())?
            .sink = Arc::new(DropTrackingSink(dropped.clone()));
        let first = register_launcher(
            &store,
            "renderer-generation",
            agent.clone(),
            resources.clone(),
            "renderer-generation-root".to_string(),
            None,
        );
        let replacement = register_launcher(
            &store,
            "renderer-generation",
            agent,
            resources.clone(),
            "renderer-generation-root".to_string(),
            None,
        );
        drop(resources);
        clear_launcher_at_cut(&store, "renderer-generation", first);
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
        clear_launcher_at_cut(&store, "renderer-generation", replacement);
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        Ok(())
    }

    fn install_retry_wait_barrier(
        store: &Arc<TaskRuntimeStore>,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *runtime_for(store)
            .retry_wait_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(RetryWaitTestBarrier {
            entered: entered_tx,
            release: release_rx,
        });
        (entered_rx, release_tx)
    }

    async fn hold_run_driver(
        store: &Arc<TaskRuntimeStore>,
        run_id: &str,
    ) -> Result<
        (
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<Result<(), String>>,
        ),
        String,
    > {
        let owner_cancel = CancellationToken::new();
        let admission = store
            .reserve_run_driver_admission(run_id.to_string(), owner_cancel.clone())
            .map_err(|error| error.to_string())?;
        let generation = store
            .lease_active_workspace_generation()
            .map_err(|error| error.to_string())?;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let owner_store = store.clone();
        let owner_run_id = run_id.to_string();
        let waiter = store
            .spawn_run_driver(admission, generation, move |receipt_owner| async move {
                let _started = started_tx.send(());
                release_rx.await.map_err(|error| error.to_string())?;
                let source = owner_store
                    .get_run_state(&owner_run_id)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "held original run source missing".to_string())?;
                if !source
                    .event_index
                    .physical_owner_intents
                    .iter()
                    .any(|intent| {
                        intent.owner_id == receipt_owner.execution_context_id()
                            && intent.run_id == owner_run_id
                            && !intent.physical_terminal_observed
                    })
                {
                    return Err("release did not reach the same original held driver".to_string());
                }
                // The request itself is nonterminal. Only this original owner,
                // after its actual release, acknowledges cancellation; pause
                // uses the same signal and must retain its existing Paused state.
                if owner_cancel.is_cancelled() && source.run.status == TaskRunStatus::Running {
                    owner_store
                        .finalize_run(&owner_run_id, TaskRunStatus::Cancelled, None)
                        .map_err(|error| error.to_string())?;
                }
                Ok(())
            })
            .map_err(|error| error.to_string())?;
        started_rx
            .await
            .map_err(|_| "held RunDriver did not start".to_string())?;
        Ok((release_tx, waiter))
    }

    async fn assert_dispatch_completion_waits_for_held_driver(
        run_id: &str,
        cancel: bool,
    ) -> Result<(), String> {
        let (store, agent, resources) = retry_wait_fixture(run_id)?;
        let _resource_scope = store.test_resource_scope();
        register_launcher(
            &store,
            run_id,
            agent,
            resources,
            format!("{run_id}-root"),
            None,
        );
        let (release_driver, driver_waiter) = hold_run_driver(&store, run_id).await?;
        let request = match request_continue(&store, run_id, RunTurnOrigin::Recovery) {
            ContinueRequestOutcome::Running(request) => request,
            other => return Err(format!("held-driver request was not accepted: {other:?}")),
        };
        let accepted = if cancel {
            store.request_cancel(run_id)
        } else {
            store.request_pause(run_id)
        }
        .map_err(|error| error.to_string())?;
        if !accepted {
            return Err(format!(
                "held-driver {} intent was not accepted",
                if cancel { "cancel" } else { "pause" }
            ));
        }
        let mut completion_waiter = tokio::spawn(request.completion.wait());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut completion_waiter,)
                .await
                .is_err(),
            "dispatch completion was published before the exact RunDriver released"
        );
        release_driver
            .send(())
            .map_err(|_| "held RunDriver release receiver closed".to_string())?;
        driver_waiter.await.map_err(|error| error.to_string())??;
        let completion = tokio::time::timeout(std::time::Duration::from_secs(2), completion_waiter)
            .await
            .map_err(|_| "dispatch did not complete after exact RunDriver release".to_string())?
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(completion.reason, ContinuationCompletionReason::Stopped);
        assert_eq!(
            completion.terminal,
            if cancel {
                crate::chat_driver::TurnOutcome::Cancelled
            } else {
                crate::chat_driver::TurnOutcome::Completed
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn owned_driver_waits_for_deferred_wake_without_detached_handoff() -> Result<(), String> {
        use super::super::types::{AttendedMode, DomainProfile};

        let store = Arc::new(scoped_memory_store().map_err(|error| error.to_string())?);
        store
            .create_run(
                "owned-deferred",
                &store.active_workspace_id(),
                "conversation",
                "message",
                DomainProfile::General,
                "wait for cells",
                "test",
                AttendedMode::Unattended,
            )
            .map_err(|error| error.to_string())?;
        store
            .configure_run_continuation("owned-deferred", true, true, None, None)
            .map_err(|error| error.to_string())?;
        store
            .transition_run("owned-deferred", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .set_continuation_deferred("owned-deferred", true)
            .map_err(|error| error.to_string())?;

        let waiter_store = store.clone();
        let wait = tokio::spawn(async move {
            await_owned_continue(&waiter_store, "owned-deferred", &CancellationToken::new()).await
        });
        let runtime = runtime_for(&store);
        for _ in 0..64 {
            if runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .owned_wakes
                .contains_key("owned-deferred")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .owned_wakes
                .contains_key("owned-deferred"),
            "owned waiter did not register its wake source"
        );
        store
            .set_continuation_deferred("owned-deferred", false)
            .map_err(|error| error.to_string())?;
        runtime.wake("owned-deferred");

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), wait)
            .await
            .map_err(|_| "owned deferred waiter missed its wake".to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(outcome, OwnedContinueOutcome::Ready);
        assert!(
            runtime_for(&store)
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .active
                .is_empty(),
            "owned waiter created detached active state"
        );
        Ok(())
    }

    #[tokio::test]
    async fn generation_cut_preserves_replacement_owned_waiter() -> Result<(), String> {
        let runtime = TaskContinuationRuntime::new(Weak::new());
        let old_wake = Arc::new(tokio::sync::Notify::new());
        {
            let mut state = runtime
                .state
                .lock()
                .map_err(|_| "continuation state is unavailable".to_string())?;
            state.owned_wakes.insert(
                "run".to_string(),
                OwnedWake {
                    generation: 1,
                    wake: Arc::downgrade(&old_wake),
                },
            );
        }
        let old_cut = runtime.capture_generation_cut("run");
        let replacement_wake = Arc::new(tokio::sync::Notify::new());
        {
            let mut state = runtime
                .state
                .lock()
                .map_err(|_| "continuation state is unavailable".to_string())?;
            state.owned_wakes.insert(
                "run".to_string(),
                OwnedWake {
                    generation: 2,
                    wake: Arc::downgrade(&replacement_wake),
                },
            );
        }

        runtime.clear_launcher_at_cut("run", old_cut);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                replacement_wake.notified(),
            )
            .await
            .is_err(),
            "an old control cut woke the replacement owned driver"
        );

        runtime.clear_launcher_unconditional("run");
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            replacement_wake.notified(),
        )
        .await
        .map_err(|_| "unconditional clear did not wake the current owned driver".to_string())?;
        Ok(())
    }

    #[test]
    fn pending_cell_wakeup_requeues_after_deferred_dispatch_exit() {
        let mut state = ContinuationState::default();
        let (completion_tx, _completion_rx) = tokio::sync::watch::channel(None);
        state.active.insert(
            "run".to_string(),
            ActiveDispatch {
                generation: 7,
                completion_tx,
                cancel: CancellationToken::new(),
            },
        );
        state.pending_wakeups.insert("run".to_string());

        assert_eq!(
            settle_dispatch_state(&mut state, "run", 7, false),
            DispatchSettlement::Restart(7)
        );
        assert!(state.active.contains_key("run"));
        assert!(!state.pending_wakeups.contains("run"));
    }

    #[test]
    fn replacement_generation_does_not_inherit_cancelled_dispatch_token() {
        let mut state = ContinuationState::default();
        let (completion_tx, _completion_rx) = tokio::sync::watch::channel(None);
        let old_cancel = CancellationToken::new();
        old_cancel.cancel();
        state.active.insert(
            "run".to_string(),
            ActiveDispatch {
                generation: 7,
                completion_tx,
                cancel: old_cancel,
            },
        );
        state.pending_wakeups.insert("run".to_string());

        assert_eq!(
            settle_dispatch_state(&mut state, "run", 7, false),
            DispatchSettlement::Restart(7)
        );
        let replacement_cancelled = state
            .active
            .get("run")
            .map(|active| active.cancel.is_cancelled())
            .unwrap_or(true);
        assert!(!replacement_cancelled);
    }

    #[test]
    fn terminal_dispatch_ignores_stale_pending_wakeup() {
        let mut state = ContinuationState::default();
        let (completion_tx, _completion_rx) = tokio::sync::watch::channel(None);
        state.active.insert(
            "run".to_string(),
            ActiveDispatch {
                generation: 9,
                completion_tx,
                cancel: CancellationToken::new(),
            },
        );
        state.pending_wakeups.insert("run".to_string());

        assert_eq!(
            settle_dispatch_state(&mut state, "run", 9, true),
            DispatchSettlement::Complete
        );
        assert!(!state.active.contains_key("run"));
        assert!(!state.pending_wakeups.contains("run"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_requests_join_the_same_completion_receipt() -> Result<(), String> {
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let agent = AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("continuation-join")
                .llm_client(Arc::new(
                    echo_agent::testing::MockLlmClient::new().with_model_name("continuation-join"),
                ))
                .build()
                .map_err(|error| error.to_string())?,
        );
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: test_execution_scope(),
            workspace_io_receipt: None,
            pool: None,
            store: Some(store.clone()),
            sink: Arc::new(DetachedContinuationSink),
            webhook_emitter: None,
            conv_id: Some("join-conversation".to_string()),
            root_message_id: "join-root".to_string(),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        register_launcher(
            &store,
            "missing-run",
            agent,
            resources,
            "join-root".to_string(),
            None,
        );

        let first = match request_continue(&store, "missing-run", RunTurnOrigin::Continuation) {
            ContinueRequestOutcome::Running(request) => request,
            other => {
                return Err(format!(
                    "first continuation request was not accepted: {other:?}"
                ));
            }
        };
        let second = match request_continue(&store, "missing-run", RunTurnOrigin::Continuation) {
            ContinueRequestOutcome::Running(request) => request,
            other => {
                return Err(format!(
                    "joined continuation request was not accepted: {other:?}"
                ));
            }
        };
        assert_eq!(first.disposition, ContinueRequestDisposition::Started);
        assert_eq!(second.disposition, ContinueRequestDisposition::Joined);

        let (first_completion, second_completion) =
            tokio::join!(first.completion.wait(), second.completion.wait());
        assert_eq!(
            first_completion.map_err(|error| error.to_string())?,
            second_completion.map_err(|error| error.to_string())?
        );
        Ok(())
    }

    #[tokio::test]
    async fn deferred_completion_releases_foreground_renderer_before_receipt() -> Result<(), String>
    {
        let store = Arc::new(scoped_memory_store().map_err(|error| error.to_string())?);
        store
            .create_run(
                "deferred-run",
                &store.active_workspace_id(),
                "deferred-conversation",
                "deferred-root",
                super::super::types::DomainProfile::General,
                "wait for a background cell",
                "agent_task_plan",
                super::super::types::AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("deferred-run", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .configure_run_continuation("deferred-run", true, false, None, None)
            .map_err(|error| error.to_string())?;
        store
            .set_continuation_deferred("deferred-run", true)
            .map_err(|error| error.to_string())?;
        let agent = AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("continuation-deferred")
                .llm_client(Arc::new(
                    echo_agent::testing::MockLlmClient::new()
                        .with_model_name("continuation-deferred"),
                ))
                .build()
                .map_err(|error| error.to_string())?,
        );
        let renderer_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: test_execution_scope(),
            workspace_io_receipt: None,
            pool: None,
            store: Some(store.clone()),
            sink: Arc::new(DropTrackingSink(Arc::clone(&renderer_dropped))),
            webhook_emitter: None,
            conv_id: Some("deferred-conversation".to_string()),
            root_message_id: "deferred-root".to_string(),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        register_launcher(
            &store,
            "deferred-run",
            agent,
            resources.clone(),
            "deferred-root".to_string(),
            None,
        );
        drop(resources);
        let request = match request_continue(&store, "deferred-run", RunTurnOrigin::Continuation) {
            ContinueRequestOutcome::Running(request) => request,
            other => return Err(format!("deferred request was not accepted: {other:?}")),
        };
        let completion = request
            .completion
            .wait()
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(completion.reason, ContinuationCompletionReason::Deferred);
        assert!(
            renderer_dropped.load(std::sync::atomic::Ordering::SeqCst),
            "deferred completion was published before releasing its renderer"
        );
        let runtime = runtime_for(&store);
        let state = runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            state
                .launchers
                .get("deferred-run")
                .is_some_and(|registered| registered.launcher.foreground.is_none())
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_wait_cancel_wakes_detached_dispatch_with_cancelled_completion()
    -> Result<(), String> {
        let run_id = "retry-cancel";
        let (store, agent, resources) = retry_wait_fixture(run_id)?;
        let (entered, _release) = install_retry_wait_barrier(&store);
        register_launcher(
            &store,
            run_id,
            agent,
            resources,
            format!("{run_id}-root"),
            None,
        );
        let request = match request_continue(&store, run_id, RunTurnOrigin::Recovery) {
            ContinueRequestOutcome::Running(request) => request,
            other => return Err(format!("retry cancel request was not accepted: {other:?}")),
        };
        entered
            .await
            .map_err(|_| "retry cancel dispatch never entered RetryAt".to_string())?;
        if !store
            .request_cancel(run_id)
            .map_err(|error| error.to_string())?
        {
            return Err("retry cancel intent was not accepted".to_string());
        }
        let completion =
            tokio::time::timeout(std::time::Duration::from_secs(2), request.completion.wait())
                .await
                .map_err(|_| "RetryAt cancellation did not complete dispatch".to_string())?
                .map_err(|error| error.to_string())?;
        assert_eq!(completion.reason, ContinuationCompletionReason::Stopped);
        assert_eq!(
            completion.terminal,
            crate::chat_driver::TurnOutcome::Cancelled
        );
        assert_eq!(
            store
                .get_run(run_id)
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Cancelled)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_wait_pause_wakes_detached_dispatch_with_clean_completion() -> Result<(), String>
    {
        let run_id = "retry-pause";
        let (store, agent, resources) = retry_wait_fixture(run_id)?;
        let (entered, _release) = install_retry_wait_barrier(&store);
        register_launcher(
            &store,
            run_id,
            agent,
            resources,
            format!("{run_id}-root"),
            None,
        );
        let request = match request_continue(&store, run_id, RunTurnOrigin::Recovery) {
            ContinueRequestOutcome::Running(request) => request,
            other => return Err(format!("retry pause request was not accepted: {other:?}")),
        };
        entered
            .await
            .map_err(|_| "retry pause dispatch never entered RetryAt".to_string())?;
        if !store
            .request_pause(run_id)
            .map_err(|error| error.to_string())?
        {
            return Err("retry pause intent was not accepted".to_string());
        }
        let completion =
            tokio::time::timeout(std::time::Duration::from_secs(2), request.completion.wait())
                .await
                .map_err(|_| "RetryAt pause did not complete dispatch".to_string())?
                .map_err(|error| error.to_string())?;
        assert_eq!(completion.reason, ContinuationCompletionReason::Stopped);
        assert_eq!(
            completion.terminal,
            crate::chat_driver::TurnOutcome::Completed
        );
        assert_eq!(
            store
                .get_run(run_id)
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Paused)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_completion_waits_for_held_run_driver_release() -> Result<(), String> {
        assert_dispatch_completion_waits_for_held_driver("held-cancel", true).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pause_completion_waits_for_held_run_driver_release() -> Result<(), String> {
        assert_dispatch_completion_waits_for_held_driver("held-pause", false).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deferred_receipt_waits_for_stack_and_registry_renderer_drop() -> Result<(), String> {
        let store = Arc::new(scoped_memory_store().map_err(|error| error.to_string())?);
        store
            .create_run(
                "drop-order-run",
                &store.active_workspace_id(),
                "drop-order-conversation",
                "drop-order-root",
                super::super::types::DomainProfile::General,
                "release the renderer first",
                "agent_task_plan",
                super::super::types::AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("drop-order-run", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .configure_run_continuation("drop-order-run", true, false, None, None)
            .map_err(|error| error.to_string())?;
        store
            .set_continuation_deferred("drop-order-run", true)
            .map_err(|error| error.to_string())?;
        let agent = AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("continuation-drop-order")
                .llm_client(Arc::new(
                    echo_agent::testing::MockLlmClient::new()
                        .with_model_name("continuation-drop-order"),
                ))
                .build()
                .map_err(|error| error.to_string())?,
        );
        let (drop_entered_tx, drop_entered_rx) = std::sync::mpsc::sync_channel(1);
        let (drop_release_tx, drop_release_rx) = std::sync::mpsc::sync_channel(1);
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope: test_execution_scope(),
            workspace_io_receipt: None,
            pool: None,
            store: Some(store.clone()),
            sink: Arc::new(DropOrderSink {
                entered: drop_entered_tx,
                release: Mutex::new(drop_release_rx),
            }),
            webhook_emitter: None,
            conv_id: Some("drop-order-conversation".to_string()),
            root_message_id: "drop-order-root".to_string(),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        register_launcher(
            &store,
            "drop-order-run",
            agent,
            resources.clone(),
            "drop-order-root".to_string(),
            None,
        );
        drop(resources);
        let request = match request_continue(&store, "drop-order-run", RunTurnOrigin::Continuation)
        {
            ContinueRequestOutcome::Running(request) => request,
            other => return Err(format!("drop-order request was not accepted: {other:?}")),
        };
        let mut waiter = tokio::spawn(request.completion.wait());
        tokio::task::spawn_blocking(move || {
            drop_entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())??;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut waiter)
                .await
                .is_err(),
            "completion receipt was published before renderer Drop returned"
        );
        drop_release_tx
            .send(())
            .map_err(|_| "renderer Drop release receiver closed".to_string())?;
        let completion = waiter
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(completion.reason, ContinuationCompletionReason::Deferred);
        Ok(())
    }

    /// 自动续接保原目标和单次模型请求；个人桌面设计不恢复通用 Goal 证明门禁。
    #[tokio::test]
    async fn continuation_model_request_carries_shared_goal_without_proof_gate()
    -> anyhow::Result<()> {
        use super::super::types::{AttendedMode, DomainProfile, RunTurnOrigin, TurnVisibility};
        use crate::chat_driver::{RunTurnDriveOutcome, drive_chat_continuation_turn};
        use crate::prepared_turn::PreparedUserTurn;
        use crate::tasks::task_runtime::compact_context::{
            RUNTIME_GOAL_MARKER, TaskRuntimeContextProjector, task_runtime_projection_registry,
        };
        use echo_agent::agent::{AgentHandle, ReactAgentBuilder};

        let store = Arc::new(TaskRuntimeStore::new_in_memory()?);
        let _resource_scope = store.test_resource_scope();
        let workspace_id = store.active_workspace_id();
        let execution_scope = crate::workspace::WorkspaceExecutionScope::workspace(
            &crate::workspace::WorkspaceId::from_name(&workspace_id),
            ".",
        );
        let run_id = "round-review-continuation";
        let goal = "总Goal：A 导出数据；B 补齐回归验收；C 更新发布说明";
        store.create_run(
            run_id,
            &workspace_id,
            "round-review-conversation",
            "round-review-root",
            DomainProfile::General,
            goal,
            "agent_task_plan",
            AttendedMode::Attended,
        )?;
        store.transition_run(run_id, TaskRunStatus::Running)?;
        store.configure_run_continuation(run_id, true, false, None, None)?;
        let _registration = task_runtime_projection_registry().register(run_id, store.clone());

        let model = Arc::new(
            echo_agent::testing::MockLlmClient::new().with_response("本轮推进 A，B/C 仍未完成。"),
        );
        let raw = ReactAgentBuilder::new()
            .model("round-review-continuation")
            .llm_client(model.clone())
            .build()?;
        raw.set_pre_model_context_projector(Some(Arc::new(TaskRuntimeContextProjector::new(
            task_runtime_projection_registry(),
        ))));
        let agent = AgentHandle::new(raw);
        let resources = Arc::new(ChatResources {
            notification_source: None,
            execution_scope,
            workspace_io_receipt: None,
            pool: None,
            store: Some(store.clone()),
            sink: Arc::new(DetachedContinuationSink),
            webhook_emitter: None,
            conv_id: Some("round-review-conversation".to_string()),
            root_message_id: "round-review-root".to_string(),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let turn = PreparedUserTurn::runtime_instruction(continuation_turn_instruction(run_id));
        let outcome = drive_chat_continuation_turn(
            &agent,
            &turn,
            resources,
            RunTurnBinding {
                domain_plugin: None,
                run_id: Some(run_id.to_string()),
                turn_id: "round-review-turn".to_string(),
                root_message_id: "round-review-root".to_string(),
                origin: RunTurnOrigin::Continuation,
                transcript_visibility: TurnVisibility::Internal,
                expected_resume: None,
            },
        )
        .await?;
        assert!(
            matches!(outcome, RunTurnDriveOutcome::Driven(_)),
            "续接必须真实到达模型而不是被拒绝或延后"
        );

        let calls = model.all_calls();
        assert_eq!(
            calls.len(),
            1,
            "续接只允许一次主模型请求，不能为了收尾总结再发一次调用"
        );
        let request = calls
            .first()
            .ok_or_else(|| anyhow::anyhow!("续接请求缺失"))?;
        let contracts = request
            .iter()
            .filter_map(|message| message.content.as_text_ref())
            .filter(|text| text.contains(RUNTIME_GOAL_MARKER))
            .collect::<Vec<_>>();
        assert_eq!(contracts.len(), 1, "续接请求只允许一份共享 Goal 投影");
        let contract = contracts
            .first()
            .ok_or_else(|| anyhow::anyhow!("续接请求缺少共享 Goal 合同"))?;
        assert!(contract.contains(goal), "续接必须引用当前 canonical Goal");
        // 旧四句机器验收/封存提示按已确认需求退出；实际目标与执行次数断言保留。
        for retired in [
            "read-only for you",
            "which Goal obligation this turn advanced",
            "the obligations still open",
            "does not modify the Goal",
        ] {
            assert!(
                !contract.contains(retired),
                "续接重新引入了已退役证明要求：{retired}"
            );
        }
        assert!(
            request.iter().any(|message| message
                .content
                .as_text_ref()
                .is_some_and(|text| text.contains("Continue the existing TaskRun"))),
            "续接请求必须来自原有续接指令，而不是伪造的用户输入"
        );
        store
            .shutdown_run_drivers()
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        Ok(())
    }
}
