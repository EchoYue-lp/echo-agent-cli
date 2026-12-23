//! EKO long-horizon continuation control plane.
//!
//! A finite RunTurn owns one TaskRuntime driver. This coordinator stays outside
//! that driver, waits for exact driver release, and requests the next turn only
//! when the event-folded TaskRun projection remains eligible. It does not own a
//! second task graph, executor, or completion state machine.

use echo_agent::execution::{
    ContinuationAdmission, ContinuationLeases, ContinuationSettlement as DispatchSettlement,
};
use std::collections::HashMap;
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
    active: ContinuationLeases<Result<ContinuationCompletion, crate::chat_driver::ChatTurnError>>,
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
            match state.active.admit(run_id, generation) {
                ContinuationAdmission::Joined(completion_rx) => {
                    return ContinueRequestOutcome::Running(ContinueRequest {
                        disposition: ContinueRequestDisposition::Joined,
                        completion: ContinuationCompletionWaiter { completion_rx },
                    });
                }
                ContinuationAdmission::Started(tx, rx, cancel) => (generation, tx, rx, cancel),
            }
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
            let request_now = owned_wake.is_none() && !state.active.wake(run_id);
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
                state.active.clear_wake(run_id);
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
            state.active.clear_wake(run_id);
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
            state.active.clear_wakes();
            let dispatch_cancels = state
                .active
                .iter()
                .map(|(_, active)| active.cancel.clone())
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
    let launcher = state.launchers.get(run_id).map(|entry| entry.generation);
    state
        .active
        .settle(run_id, dispatch_generation, launcher, remove_launcher)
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
        state.active.is_pending(run_id),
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
mod tests;
