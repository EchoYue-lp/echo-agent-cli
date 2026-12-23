//! 06c：渠道会话协调（从 `channel_runtime.rs` 原样搬移）。
//!
//! `ChannelSessionCoordinator` / `ChannelRuntimeRetirementContext` / active turn /
//! 退役与取消顺序 / 会话身份派生；状态定义仍在 root。

#[allow(unused_imports)]
use super::*;

#[allow(unused_imports)]
use super::commands::*;

#[allow(unused_imports)]
use super::execution::*;

#[allow(unused_imports)]
use super::ingress::*;

#[allow(unused_imports)]
use super::recovery::*;

#[cfg(feature = "channels")]
pub(super) fn publish_channel_active_turn(
    active_turns: &ChannelActiveTurnMap,
    surface_id: &ChannelSurfaceIdentity,
    conversation_id: &str,
    agent_conversation_id: &str,
    runtime: &crate::state::ScopedChatRuntime,
    turn_id: &str,
) -> Result<(), String> {
    let mut active = active_turns
        .lock()
        .map_err(|_| "channel active owner is unavailable".to_string())?;
    if let Some(existing) = active.get(surface_id) {
        return Err(format!("Turn {} is still running.", existing.turn_id));
    }
    active.insert(
        surface_id.clone(),
        ChannelActiveTurn {
            runtime: runtime.clone(),
            agent_conversation_id: agent_conversation_id.to_string(),
            conversation_id: conversation_id.to_string(),
            turn_id: turn_id.to_string(),
        },
    );
    Ok(())
}

#[cfg(feature = "channels")]
pub(super) fn channel_hitl_scope_resolver(
    active: &ChannelActiveTurnMap,
    foreground: &ForegroundTurnControl,
    surface_id: ChannelSurfaceIdentity,
    agent_conversation_id: String,
    base: crate::hitl::HitlRequestScope,
) -> crate::hitl::HitlScopeResolver {
    let active = Arc::downgrade(active);
    let foreground = foreground.downgrade();
    Arc::new(move || {
        let unavailable = || {
            echo_agent::error::ReactError::Other(
                "Channel HITL original owner is unavailable".to_string(),
            )
        };
        let active_map = active.upgrade().ok_or_else(unavailable)?;
        // Drop the map guard before consulting the original foreground control.
        let owner = active_map
            .lock()
            .map_err(|_| unavailable())?
            .get(&surface_id)
            .cloned()
            .ok_or_else(unavailable)?;
        if owner.agent_conversation_id != agent_conversation_id {
            return Err(unavailable());
        }
        let mut scope = base.clone();
        scope.workspace_id = Some(owner.runtime.execution_scope().workspace_id().to_string());
        scope.host_generation = Some(
            owner
                .runtime
                .workspace_io_receipt()
                .host_generation()
                .to_string(),
        );
        scope.conversation_id = Some(owner.conversation_id);
        scope.root_turn_id = Some(owner.turn_id);
        scope.for_foreground_observer(&foreground, ForegroundTurnSurface::Channel)
    })
}

impl ChannelSessionCoordinator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(super) fn bind_lifecycle_retention(
        &self,
        root: std::sync::Weak<crate::runtime::ApplicationLifecycleRetention>,
    ) {
        *self
            .lifecycle_retention
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = root;
    }

    pub(super) fn surface_id(
        instance: &echo_agent::channels::ChannelSessionInstance,
    ) -> ChannelSurfaceIdentity {
        ChannelSurfaceIdentity {
            channel_id: instance.channel_id().to_string(),
            chat_id: instance.conversation_id().to_string(),
            sender_id: instance.sender_id().to_string(),
        }
    }

    pub(super) fn register(
        &self,
        instance: &echo_agent::channels::ChannelSessionInstance,
    ) -> Result<(Option<String>, ChannelSessionRetirementGate), String> {
        let surface_id = Self::surface_id(instance);
        let mut lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let record = lifecycle.entry(surface_id.clone()).or_default();
        let explicit_previous = instance.previous_incarnation_id().map(str::to_string);
        let pending_previous = record.pending_ended_incarnation_id.clone();
        let previous = match (explicit_previous, pending_previous) {
            (Some(explicit), Some(pending)) if explicit != pending => {
                return Err(format!(
                    "channel session incarnation conflict: factory replaces {explicit}, callback retained {pending}"
                ));
            }
            (Some(explicit), _) => Some(explicit),
            (None, pending) => pending,
        };
        if let Some(current) = record.current_incarnation_id.as_deref()
            && previous.as_deref() != Some(current)
        {
            return Err(format!(
                "channel session factory replaced live incarnation {current} without an exact predecessor"
            ));
        }
        record.current_incarnation_id = Some(instance.incarnation_id());
        record.pending_ended_incarnation_id = None;
        if let Some(previous) = previous.as_deref() {
            Self::mark_incarnation_pending(&record.retirement_gate, previous);
        }
        Ok((previous, Arc::clone(&record.retirement_gate)))
    }

    pub(super) fn input_pump(
        &self,
        surface_id: &ChannelSurfaceIdentity,
    ) -> Arc<input_pump::ChannelInputPumpSlot<crate::conversation_input::ConversationInputIdentity>>
    {
        Arc::clone(
            self.input_pumps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entry(surface_id.clone())
                .or_default(),
        )
    }

    pub(super) fn retain_session_wake(
        &self,
        surface_id: ChannelSurfaceIdentity,
        wake: Arc<ChannelSessionWake>,
    ) {
        self.session_wakes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(surface_id, wake);
    }

    pub(super) fn drop_session_wake(&self, surface_id: &ChannelSurfaceIdentity) {
        self.session_wakes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(surface_id);
    }

    /// Find the original handler retained for the exact product conversation.
    /// The conversation id is the same hash used by the journal address, so a
    /// current GUI project or a different account cannot select another owner.
    pub(super) fn find_session_wake(
        &self,
        channel_id: &str,
        conversation_id: &str,
    ) -> Option<(ChannelSurfaceIdentity, Arc<ChannelSessionWake>)> {
        let wakes = self
            .session_wakes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        wakes.iter().find_map(|(surface, wake)| {
            (surface.channel_id == channel_id
                && AppChannelMessageHandler::conversation_id(
                    &surface.channel_id,
                    &surface.chat_id,
                    &surface.sender_id,
                ) == conversation_id)
                .then(|| (surface.clone(), Arc::clone(wake)))
        })
    }

    pub(crate) fn record_session_end(&self, info: echo_agent::channels::SessionEndInfo) {
        let surface_id = ChannelSurfaceIdentity {
            channel_id: info.channel_id,
            chat_id: info.chat_id,
            sender_id: info.sender_id,
        };
        let mut lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let record = lifecycle.entry(surface_id.clone()).or_default();
        let ended_current =
            record.current_incarnation_id.as_deref() == Some(info.incarnation_id.as_str());
        if ended_current {
            record.current_incarnation_id = None;
            Self::mark_incarnation_pending(&record.retirement_gate, &info.incarnation_id);
            record.pending_ended_incarnation_id = Some(info.incarnation_id);
        }
        drop(lifecycle);
        if ended_current {
            self.drop_session_wake(&surface_id);
            if let Some(slot) = self
                .input_pumps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&surface_id)
            {
                let _ = slot.begin_shutdown();
            }
        }
    }

    // Use the existing service JoinSet for native controls which never owned a
    // foreground turn. It owns the operation itself, not an output-only waiter.
    // A completed task is collected into the original shutdown debt before
    // deciding whether a session is idle.
    #[cfg(test)]
    pub(super) fn has_pending_service_work(&self) -> Result<bool, String> {
        self.reap_completed_service_work()?;
        let tasks = self
            .input_pump_tasks
            .lock()
            .map_err(|_| "original channel service owner unavailable".to_string())?;
        let original = tasks
            .tasks
            .lock()
            .map_err(|_| "original channel JoinSet unavailable".to_string())?;
        Ok(!original.is_empty())
    }

    pub(super) fn reap_completed_service_work(&self) -> Result<(), String> {
        let tasks = self
            .input_pump_tasks
            .lock()
            .map_err(|_| "original channel service owner unavailable".to_string())?;
        let mut original = tasks
            .tasks
            .lock()
            .map_err(|_| "original channel JoinSet unavailable".to_string())?;
        while let Some(result) = original.try_join_next() {
            let failure = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(error) => Some(error.to_string()),
            };
            if let Some(error) = failure {
                tasks
                    .joined_failures
                    .lock()
                    .map_err(|_| "original channel service receipts unavailable".to_string())?
                    .push(error);
            }
        }
        Ok(())
    }

    pub(super) fn start_control_task<F>(
        &self,
        observer: ControlEffectObserver,
        operation: F,
    ) -> Result<(), String>
    where
        F: std::future::Future<Output = String> + Send + 'static,
    {
        self.reap_completed_service_work()?;
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            format!("native channel control requires its original Tokio runtime: {error}")
        })?;
        let cancel = self
            .ingress_service_cancel
            .lock()
            .map_err(|_| "original channel service token unavailable".to_string())?
            .clone()
            .ok_or_else(|| "original channel service is not bound".to_string())?;
        let tasks = self
            .input_pump_tasks
            .lock()
            .map_err(|_| "original channel service owner unavailable".to_string())?;
        if tasks.shutting_down || cancel.is_cancelled() {
            return Err("original channel service is closing".to_string());
        }
        tasks
            .tasks
            .lock()
            .map_err(|_| "original channel JoinSet unavailable".to_string())?
            .spawn_on(
                async move {
                    observer.defer_response();
                    if cancel.is_cancelled() {
                        observer
                            .report(ControlEffectOutcome::NotAdmitted {
                                reason: "Original service closed before the native control started"
                                    .into(),
                            })
                            .await;
                        return Ok(());
                    }
                    // Once polled, the original native owner retains its physical
                    // work through settlement; Stop never drops an accepted effect.
                    let message = operation.await;
                    observer.send_response(message).await;
                    Ok(())
                },
                &runtime,
            );
        Ok(())
    }

    pub(super) fn start_input_pump_task(
        &self,
        slot: Arc<
            input_pump::ChannelInputPumpSlot<crate::conversation_input::ConversationInputIdentity>,
        >,
        owner: input_pump::ChannelInputPumpOwner<
            crate::conversation_input::ConversationInputIdentity,
        >,
        adapter: Arc<ChannelInputPumpAdapter>,
    ) -> Result<(), String> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|error| format!("channel input pump requires a Tokio runtime: {error}"))?;
        let tasks = self
            .input_pump_tasks
            .lock()
            .map_err(|_| "channel input pump task owner is unavailable".to_string())?;
        if tasks.shutting_down {
            return Err("channel input pump admission is closed".to_string());
        }
        tasks
            .tasks
            .lock()
            .map_err(|_| "channel pump JoinSet unavailable".to_string())?
            .spawn_on(
                async move {
                    #[cfg(test)]
                    trace_channel_boundary("pump.enter");
                    let mut owner = Some(owner);
                    loop {
                        let current = owner
                            .take()
                            .ok_or_else(|| "channel pump recovery owner is missing".to_string())?;
                        match input_pump::run_channel_input_pump(current, Arc::clone(&adapter))
                            .await
                        {
                            Ok(()) | Err(input_pump::ChannelInputPumpError::ShuttingDown) => {
                                #[cfg(test)]
                                trace_channel_boundary("pump.return");
                                return Ok(());
                            }
                            Err(input_pump::ChannelInputPumpError::DurableDebt(reason)) => {
                                return Err(format!("channel input durable debt: {reason}"));
                            }
                            Err(error) => {
                                tracing::error!(%error, "channel input pump owner failed");
                                owner = slot
                                    .resume_after_owner_loss()
                                    .map_err(|resume| resume.to_string())?;
                                if owner.is_none() {
                                    return Err(error.to_string());
                                }
                            }
                        }
                    }
                },
                &runtime,
            );
        Ok(())
    }

    pub(super) fn start_post_settlement_input_task(
        &self,
        waiter: crate::foreground_turn::ForegroundTurnSettlementWaiter,
        terminal_tx: tokio::sync::oneshot::Sender<
            Result<crate::chat_driver::TurnOutcome, crate::chat_driver::ChatTurnError>,
        >,
        slot: Arc<
            input_pump::ChannelInputPumpSlot<crate::conversation_input::ConversationInputIdentity>,
        >,
        adapter: Arc<ChannelInputPumpAdapter>,
    ) -> Result<(), String> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|error| format!("channel input notifier requires a Tokio runtime: {error}"))?;
        let tasks = self
            .input_pump_tasks
            .lock()
            .map_err(|_| "channel input pump task owner is unavailable".to_string())?;
        if tasks.shutting_down {
            return Err("channel input notifier admission is closed".to_string());
        }
        tasks
            .tasks
            .lock()
            .map_err(|_| "channel pump JoinSet unavailable".to_string())?
            .spawn_on(
                async move {
                    let settlement = match waiter.wait().await {
                        Ok(settlement) => settlement,
                        Err(ForegroundTurnError::Observation {
                            run_id,
                            execution_id,
                        }) => {
                            // An observation cannot kick replay or publish a terminal.
                            let _ = terminal_tx.send(Err(
                                crate::chat_driver::ChatTurnError::Observation {
                                    run_id,
                                    execution_id,
                                },
                            ));
                            return Ok(());
                        }
                        Err(error) => return Err(error.to_string()),
                    };
                    let _ = terminal_tx.send(Ok(settlement.outcome));
                    let kick = match slot.kick() {
                        Ok(kick) => Some(kick),
                        Err(input_pump::ChannelInputPumpError::ShuttingDown) => None,
                        Err(error) => return Err(error.to_string()),
                    };
                    if let Some(input_pump::ChannelInputPumpKick::Started(owner)) = kick {
                        let mut owner = Some(owner);
                        loop {
                            let current = owner
                                .take()
                                .ok_or_else(|| "channel pump notifier lost owner".to_string())?;
                            match input_pump::run_channel_input_pump(current, Arc::clone(&adapter))
                                .await
                            {
                                Ok(()) | Err(input_pump::ChannelInputPumpError::ShuttingDown) => {
                                    break;
                                }
                                Err(input_pump::ChannelInputPumpError::DurableDebt(reason)) => {
                                    return Err(format!("channel input durable debt: {reason}"));
                                }
                                Err(error) => {
                                    owner = slot
                                        .resume_after_owner_loss()
                                        .map_err(|resume| resume.to_string())?;
                                    if owner.is_none() {
                                        return Err(error.to_string());
                                    }
                                }
                            }
                        }
                    }
                    Ok(())
                },
                &runtime,
            );
        Ok(())
    }

    pub(crate) fn begin_input_pump_shutdown(&self) -> Result<(), String> {
        self.input_pump_tasks
            .lock()
            .map_err(|_| "channel input pump task owner is unavailable".to_string())?
            .shutting_down = true;
        for slot in self
            .input_pumps
            .lock()
            .map_err(|_| "channel input pump registry is unavailable".to_string())?
            .values()
        {
            slot.begin_shutdown().map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub(super) async fn observe_input_pump_settlement(
        &self,
    ) -> Result<ChannelPumpSettlement, String> {
        use futures::FutureExt;
        self.begin_input_pump_shutdown()?;
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| error.to_string())?;
        let settlement = {
            let mut tasks = self
                .input_pump_tasks
                .lock()
                .map_err(|_| "channel input pump task owner is unavailable".to_string())?;
            if let Some(receipt) = tasks
                .physical_receipt
                .lock()
                .map_err(|_| "Original pump physical receipt unavailable".to_string())?
                .clone()
            {
                return receipt;
            }
            if let Some(settlement) = tasks.settlement.as_ref() {
                settlement.clone()
            } else {
                let owned = tasks.tasks.clone();
                let failures = tasks.joined_failures.clone();
                // Waiters observe one producer. Original registry + joined
                // failures remain in this slot even if the producer panics.
                let producer = runtime.spawn(async move {
                    loop {
                        let result = futures::future::poll_fn(|context| match owned.lock() {
                            Ok(mut original) => original.poll_join_next(context).map(Ok),
                            Err(_) => std::task::Poll::Ready(Err(
                                "original pump JoinSet is unavailable".to_string(),
                            )),
                        })
                        .await?;
                        let Some(result) = result else {
                            break;
                        };
                        let failure = match result {
                            Ok(Ok(())) => None,
                            Ok(Err(error)) => Some(error),
                            Err(error) => Some(error.to_string()),
                        };
                        if let Some(error) = failure {
                            failures
                                .lock()
                                .map_err(|_| "original pump receipts unavailable".to_string())?
                                .push(error);
                        }
                    }
                    let failures = failures
                        .lock()
                        .map_err(|_| "original pump receipts unavailable".to_string())?
                        .clone();
                    Ok(ChannelPumpSettlement { failures })
                });
                let physical_receipt = tasks.physical_receipt.clone();
                let root = self
                    .lifecycle_retention
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                let observer = runtime.spawn(async move {
                    let receipt = producer
                        .await
                        .map_err(|error| {
                            format!("channel pump drain producer unavailable: {error}")
                        })
                        .and_then(|result| result);
                    *physical_receipt
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = Some(receipt.clone());
                    if let Some(root) = root.upgrade() {
                        root.note_progress();
                    }
                    receipt
                });
                let settlement = async move {
                    observer.await.map_err(|error| {
                        format!("channel pump receipt observer unavailable: {error}")
                    })?
                }
                .boxed()
                .shared();
                tasks.settlement = Some(settlement.clone());
                settlement
            }
        };
        settlement.await
    }

    // Tests use a flattened error view. Production consumes the typed receipt
    // to distinguish completed joins with failures from unknown ownership.
    #[cfg(test)]
    pub(crate) async fn join_input_pumps(&self) -> Result<(), String> {
        let receipt = self.observe_input_pump_settlement().await?;
        if receipt.failures.is_empty() {
            Ok(())
        } else {
            Err(receipt.failures.join("; "))
        }
    }

    /// Reuse the same session/incarnation retirement authority after an explicit
    /// new transport start. Only known physical drain permits a fresh pump registry.
    pub(super) fn reopen_input_pump_admission(&self) -> Result<(), String> {
        if !self
            .active_turns
            .lock()
            .map_err(|_| "Original channel foreground map unavailable".to_string())?
            .is_empty()
        {
            return Err("Original channel foreground ownership remains unsettled".to_string());
        }
        let mut tasks = self
            .input_pump_tasks
            .lock()
            .map_err(|_| "Original pump slot unavailable".to_string())?;
        if !tasks.shutting_down
            || !tasks
                .tasks
                .lock()
                .map_err(|_| "Original pump JoinSet unavailable".to_string())?
                .is_empty()
            || !tasks
                .physical_receipt
                .lock()
                .map_err(|_| "Original pump receipt unavailable".to_string())?
                .as_ref()
                .is_some_and(Result::is_ok)
        {
            return Err("Original pump drain is not physically confirmed".to_string());
        }
        self.input_pumps
            .lock()
            .map_err(|_| "Original pump registry unavailable".to_string())?
            .clear();
        self.session_wakes
            .lock()
            .map_err(|_| "Original session wake registry unavailable".to_string())?
            .clear();
        *tasks = ChannelInputPumpTasks::default();
        Ok(())
    }

    pub(super) fn rotate(
        &self,
        surface_id: &ChannelSurfaceIdentity,
        instance: &echo_agent::channels::ChannelSessionInstance,
    ) -> Result<echo_agent::channels::ChannelSessionRotation, String> {
        let mut lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let record = lifecycle.entry(surface_id.clone()).or_default();
        let current_incarnation_id = instance.incarnation_id();
        if record.current_incarnation_id.as_deref() != Some(current_incarnation_id.as_str()) {
            return Err(
                "channel session rotation rejected a stale coordinator authority".to_string(),
            );
        }
        let rotation = instance.rotate();
        if rotation.previous_incarnation_id() != current_incarnation_id {
            return Err("framework session incarnation changed during rotation".to_string());
        }
        record.current_incarnation_id = Some(rotation.incarnation_id().to_string());
        record.pending_ended_incarnation_id = None;
        Ok(rotation)
    }

    pub(super) fn mark_incarnation_pending(
        gate: &ChannelSessionRetirementGate,
        incarnation_id: &str,
    ) {
        let mut obligations = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for obligation in obligations.values_mut() {
            if obligation.incarnation_id == incarnation_id
                && obligation.phase == ChannelRetirementPhase::Active
            {
                obligation.phase = ChannelRetirementPhase::RetirePending;
            }
        }
    }
}

#[cfg(feature = "channels")]
impl ChannelActiveTurnOwner {
    pub(super) fn new(
        active_turns: ChannelActiveTurnMap,
        surface_id: ChannelSurfaceIdentity,
        turn_id: String,
    ) -> Self {
        Self {
            active_turns,
            surface_id,
            turn_id,
        }
    }
}

#[cfg(feature = "channels")]
impl Drop for ChannelActiveTurnOwner {
    fn drop(&mut self) {
        AppChannelMessageHandler::clear_active_turn(
            &self.active_turns,
            &self.surface_id,
            &self.turn_id,
        );
    }
}

#[cfg(feature = "channels")]
pub(super) fn channel_cancel_barrier_complete(
    foreground_turns: &ForegroundTurnControl,
    workspace_id: &str,
    conversation_id: &str,
    root_turn_id: &str,
    result: &Result<crate::foreground_turn::ForegroundTurnSettlement, ForegroundTurnError>,
) -> bool {
    match result {
        Ok(_) => true,
        Err(ForegroundTurnError::NoActiveTurn { .. }) => foreground_turns
            .snapshots_for_workspace(workspace_id)
            .is_ok_and(|snapshots| {
                !snapshots.iter().any(|snapshot| {
                    snapshot.surface == ForegroundTurnSurface::Channel
                        && snapshot.conversation_id == conversation_id
                        && channel_snapshot_matches_root(snapshot, root_turn_id)
                })
            }),
        Err(_) => false,
    }
}

#[cfg(feature = "channels")]
pub(super) async fn channel_cancel_root(
    foreground_turns: &ForegroundTurnControl,
    workspace_id: &str,
    conversation_id: &str,
    root_turn_id: &str,
) -> Result<crate::foreground_turn::ForegroundTurnSettlement, ForegroundTurnError> {
    foreground_turns
        .request_root_cancel_scoped(
            workspace_id,
            ForegroundTurnSurface::Channel,
            conversation_id,
            root_turn_id,
        )?
        .wait()
        .await
}

#[cfg(feature = "channels")]
pub(super) fn channel_snapshot_matches_root(
    snapshot: &crate::foreground_turn::ForegroundTurnSnapshot,
    root_turn_id: &str,
) -> bool {
    snapshot.root_turn_id == root_turn_id
}

#[cfg(feature = "channels")]
pub(super) fn channel_snapshot_for_conversation(
    snapshots: Vec<crate::foreground_turn::ForegroundTurnSnapshot>,
    conversation_id: &str,
) -> Result<Option<crate::foreground_turn::ForegroundTurnSnapshot>, String> {
    let mut matches = snapshots.into_iter().filter(|snapshot| {
        snapshot.surface == ForegroundTurnSurface::Channel
            && snapshot.conversation_id == conversation_id
    });
    let Some(snapshot) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(format!(
            "multiple channel foreground roots exist for conversation {conversation_id}"
        ));
    }
    Ok(Some(snapshot))
}

#[cfg(feature = "channels")]
pub(super) fn channel_steer_target(
    snapshot: &crate::foreground_turn::ForegroundTurnSnapshot,
) -> &str {
    &snapshot.active_turn_id
}

#[cfg(feature = "channels")]
pub(super) fn channel_active_generation_matches(
    active_turn_id: Option<&str>,
    owner_turn_id: &str,
) -> bool {
    active_turn_id.is_some_and(|active_turn_id| active_turn_id == owner_turn_id)
}

#[cfg(feature = "channels")]
pub(super) async fn await_channel_retirement<T, RetireFuture>(
    cancel: echo_agent::agent::CancellationToken,
    retire: RetireFuture,
) -> Result<T, ChannelSessionRetirementError>
where
    RetireFuture: std::future::Future<Output = Result<T, String>>,
{
    tokio::select! {
        _ = cancel.cancelled() => Err(ChannelSessionRetirementError::Cancelled),
        result = retire => result.map_err(ChannelSessionRetirementError::Failed),
    }
}

#[cfg(feature = "channels")]
pub(super) async fn await_channel_operation<Output, OperationFuture>(
    cancel: echo_agent::agent::CancellationToken,
    operation: OperationFuture,
) -> Option<Output>
where
    OperationFuture: std::future::Future<Output = Output>,
{
    tokio::select! {
        biased;
        result = operation => Some(result),
        _ = cancel.cancelled() => None,
    }
}

#[cfg(feature = "channels")]
pub(super) fn channel_retirement_terminal(
    error: ChannelSessionRetirementError,
) -> (crate::chat_driver::TurnOutcome, String) {
    match error {
        ChannelSessionRetirementError::Cancelled => (
            crate::chat_driver::TurnOutcome::Cancelled,
            "Channel session retirement was cancelled; retry the message.".to_string(),
        ),
        ChannelSessionRetirementError::Failed(error) => (
            crate::chat_driver::TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                "channel_session_generation",
                error.clone(),
            )),
            format!("Unable to retire the previous channel session: {error}"),
        ),
    }
}

#[cfg(feature = "channels")]
impl ChannelRuntimeRetirementContext {
    pub(super) fn active_turn(
        &self,
        surface: &ChannelSurfaceIdentity,
    ) -> Option<ChannelActiveTurn> {
        self.active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(surface)
            .cloned()
    }
    pub(super) fn publish_active_turn(
        &self,
        surface: &ChannelSurfaceIdentity,
        conversation: &str,
        agent_conversation: &str,
        runtime: &crate::state::ScopedChatRuntime,
        turn: &str,
    ) -> Result<(), String> {
        publish_channel_active_turn(
            &self.active_turns,
            surface,
            conversation,
            agent_conversation,
            runtime,
            turn,
        )
    }
    pub(super) async fn settle_pending_retirement_for_runtime(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
        conversation_id: &str,
        agent_conversation_id: &str,
        surface_id: &ChannelSurfaceIdentity,
        cancel_predecessor: bool,
    ) -> Result<(), String> {
        let obligations = self.pending_runtime_obligations();
        if obligations.is_empty() {
            return Ok(());
        }
        if let Some(active) = self.active_turn(surface_id) {
            if !cancel_predecessor {
                return Err(
                    "an original control/retirement foreground still owns this channel scope"
                        .to_string(),
                );
            }
            let result = channel_cancel_root(
                &self.foreground_turns,
                active.runtime.execution_scope().workspace_id(),
                &active.conversation_id,
                &active.turn_id,
            )
            .await;
            let barrier_complete = channel_cancel_barrier_complete(
                &self.foreground_turns,
                active.runtime.execution_scope().workspace_id(),
                &active.conversation_id,
                &active.turn_id,
                &result,
            );
            if !barrier_complete {
                return Err(match result {
                    Ok(_) => "previous channel foreground did not reach its barrier".to_string(),
                    Err(error) => format!(
                        "unable to settle previous channel foreground before retirement: {error}"
                    ),
                });
            }
            AppChannelMessageHandler::clear_active_turn(
                &self.active_turns,
                surface_id,
                &active.turn_id,
            );
        }
        let retirement_turn_id = uuid::Uuid::new_v4().to_string();
        let retirement_lease = runtime
            .begin_turn(
                &self.foreground_turns,
                ForegroundTurnSurface::Channel,
                conversation_id,
                retirement_turn_id.clone(),
            )
            .await
            .map_err(|error| format!("Unable to admit channel session retirement: {error}"))?;
        if let Err(message) = self.publish_active_turn(
            surface_id,
            conversation_id,
            agent_conversation_id,
            runtime,
            &retirement_turn_id,
        ) {
            return match settle_channel_turn_after_input_observers(
                retirement_lease,
                crate::chat_driver::TurnOutcome::Cancelled,
            )
            .await
            {
                Ok(_) => Err(message),
                Err(error) => Err(format!("{message}; foreground settlement failed: {error}")),
            };
        }
        let retirement_owner = ChannelActiveTurnOwner::new(
            Arc::clone(&self.active_turns),
            surface_id.clone(),
            retirement_turn_id,
        );
        let retired = await_channel_retirement(retirement_lease.cancellation_token(), async {
            for obligation in obligations {
                let runtime = self.runtime_for_obligation(&obligation).await?;
                let pool = runtime
                    .pool()
                    .ok_or_else(|| "The recorded workspace has no AgentPool.".to_string())?;
                let retirement = pool
                    .begin_conversation_retirement(&obligation.key.runtime_state_id)
                    .map_err(|error| error.to_string())?;
                pool.drain_conversation_retirement(&retirement)
                    .await
                    .map_err(|error| error.to_string())?;
                self.set_runtime_obligation_phase(
                    &obligation.key,
                    ChannelRetirementPhase::GcPending,
                );
                AppChannelMessageHandler::clear_runtime_incarnation(
                    &runtime,
                    &obligation.product_conversation_id,
                    &obligation.key.runtime_state_id,
                )
                .await?;
                self.consume_runtime_obligation(&obligation.key);
                drop(retirement);
            }
            Ok(())
        })
        .await;
        match retired {
            Ok(()) => {
                settle_channel_turn_after_input_observers(
                    retirement_lease,
                    crate::chat_driver::TurnOutcome::Completed,
                )
                .await?;
                drop(retirement_owner);
                Ok(())
            }
            Err(error) => {
                let (outcome, message) = channel_retirement_terminal(error);
                let settlement =
                    settle_channel_turn_after_input_observers(retirement_lease, outcome).await;
                drop(retirement_owner);
                match settlement {
                    Ok(_) => Err(message),
                    Err(error) => Err(format!("{message}; foreground settlement failed: {error}")),
                }
            }
        }
    }

    pub(super) fn record_runtime_owner(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
        product_conversation_id: &str,
        runtime_state_id: &str,
        incarnation_id: &str,
    ) {
        let workspace = runtime.workspace_io_receipt();
        let key = ChannelRuntimeOwnerKey {
            workspace_id: workspace.workspace_id().to_string(),
            workspace_generation: workspace.host_generation().to_string(),
            runtime_state_id: runtime_state_id.to_string(),
        };
        let obligation = ChannelRuntimeObligation {
            key: key.clone(),
            product_conversation_id: product_conversation_id.to_string(),
            incarnation_id: incarnation_id.to_string(),
            phase: ChannelRetirementPhase::Active,
        };
        let mut obligations = self
            .pending_retirement
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match obligations.get(&key) {
            Some(existing) if existing.phase != ChannelRetirementPhase::Active => {}
            _ => {
                obligations.insert(key, obligation);
            }
        }
    }

    pub(super) fn pending_runtime_obligations(&self) -> Vec<ChannelRuntimeObligation> {
        self.pending_retirement
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .filter(|obligation| obligation.phase != ChannelRetirementPhase::Active)
            .cloned()
            .collect()
    }

    pub(super) fn set_runtime_obligation_phase(
        &self,
        key: &ChannelRuntimeOwnerKey,
        phase: ChannelRetirementPhase,
    ) {
        if let Some(obligation) = self
            .pending_retirement
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_mut(key)
        {
            obligation.phase = phase;
        }
    }

    pub(super) fn consume_runtime_obligation(&self, key: &ChannelRuntimeOwnerKey) {
        self.pending_retirement
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(key);
    }

    pub(super) async fn runtime_for_obligation(
        &self,
        obligation: &ChannelRuntimeObligation,
    ) -> Result<crate::state::ScopedChatRuntime, String> {
        let runtime = self
            .app_state
            .workspace_access()
            .chat_runtime_for_scope(&obligation.key.workspace_id)
            .await
            .map_err(|error| error.to_string())?;
        let receipt = runtime.workspace_io_receipt();
        if receipt.host_generation() != obligation.key.workspace_generation {
            return Err(format!(
                "workspace {} generation changed before channel runtime cleanup",
                obligation.key.workspace_id
            ));
        }
        Ok(runtime)
    }
}

impl AppChannelMessageHandler {
    pub(super) fn captured_runtime(&self) -> crate::state::ScopedChatRuntime {
        self.admission
            .bound_scope
            .as_ref()
            .map(|scope| scope.runtime.clone())
            .unwrap_or_else(|| {
                self.admission
                    .app_state
                    .workspace_access()
                    .global_chat_runtime()
            })
    }

    pub(super) async fn control_runtime(
        &self,
    ) -> Result<crate::state::ScopedChatRuntime, crate::state::ScopedControlError> {
        match &self.admission.bound_scope {
            Some(scope) if matches!(self.session_instance.channel_id(), "weixin" | "wecom") => {
                scope
                    .revalidate(&self.admission.app_state)
                    .await
                    .map_err(|error| crate::state::ScopedControlError::Runtime(error.to_string()))
            }
            Some(scope) => Ok(scope.runtime.clone()),
            None => Ok(self
                .admission
                .app_state
                .workspace_access()
                .global_chat_runtime()),
        }
    }

    pub(super) async fn begin_channel_turn(
        &self,
        surface: ForegroundTurnSurface,
        conversation_id: &str,
        turn_id: String,
    ) -> Result<
        (
            crate::state::ScopedChatRuntime,
            crate::foreground_turn::ForegroundTurnLease,
        ),
        crate::state::ScopedChatTurnError,
    > {
        let runtime = self.control_runtime().await?;
        let lease = runtime
            .begin_turn(
                &self.admission.foreground_turns,
                surface,
                conversation_id,
                turn_id,
            )
            .await?;
        Ok((runtime, lease))
    }

    pub(super) fn active_turn(
        &self,
        surface_id: &ChannelSurfaceIdentity,
    ) -> Option<ChannelActiveTurn> {
        self.active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(surface_id)
            .cloned()
    }

    pub(super) async fn resolve_active_turn(
        &self,
        surface_id: &ChannelSurfaceIdentity,
        conversation_id: &str,
        agent_conversation_id: &str,
    ) -> Result<Option<ChannelActiveTurn>, String> {
        if let Some(active) = self.active_turn(surface_id) {
            return Ok(Some(active));
        }
        let runtime = self
            .control_runtime()
            .await
            .map_err(|error| error.to_string())?;
        let snapshot = channel_snapshot_for_conversation(
            self.admission
                .foreground_turns
                .snapshots_for_workspace(runtime.execution_scope().workspace_id())
                .map_err(|error| error.to_string())?,
            conversation_id,
        )?;
        let Some(snapshot) = snapshot else {
            return Ok(None);
        };
        Ok(Some(ChannelActiveTurn {
            runtime,
            agent_conversation_id: agent_conversation_id.to_string(),
            conversation_id: conversation_id.to_string(),
            turn_id: snapshot.root_turn_id,
        }))
    }

    pub(super) fn publish_active_turn(
        &self,
        surface_id: &ChannelSurfaceIdentity,
        conversation_id: &str,
        agent_conversation_id: &str,
        runtime: &crate::state::ScopedChatRuntime,
        turn_id: &str,
    ) -> Result<(), String> {
        publish_channel_active_turn(
            &self.active_turns,
            surface_id,
            conversation_id,
            agent_conversation_id,
            runtime,
            turn_id,
        )
    }

    pub(super) fn clear_active_turn(
        active_turns: &std::sync::Mutex<HashMap<ChannelSurfaceIdentity, ChannelActiveTurn>>,
        surface_id: &ChannelSurfaceIdentity,
        turn_id: &str,
    ) {
        let mut active = active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if channel_active_generation_matches(
            active.get(surface_id).map(|entry| entry.turn_id.as_str()),
            turn_id,
        ) {
            active.remove(surface_id);
        }
    }

    pub(super) fn runtime_retirement_context(&self) -> Arc<ChannelRuntimeRetirementContext> {
        Arc::new(ChannelRuntimeRetirementContext {
            app_state: self.admission.app_state.clone(),
            foreground_turns: self.admission.foreground_turns.clone(),
            active_turns: self.active_turns.clone(),
            pending_retirement: self.pending_retirement.clone(),
        })
    }

    pub(super) async fn settle_pending_retirement_for_runtime(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
        conversation_id: &str,
        agent_conversation_id: &str,
        surface_id: &ChannelSurfaceIdentity,
    ) -> Result<(), String> {
        self.runtime_retirement_context()
            .settle_pending_retirement_for_runtime(
                runtime,
                conversation_id,
                agent_conversation_id,
                surface_id,
                true,
            )
            .await
    }

    pub(super) fn record_runtime_owner(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
        conversation: &str,
        runtime_state: &str,
    ) {
        self.runtime_retirement_context().record_runtime_owner(
            runtime,
            conversation,
            runtime_state,
            &self.session_instance.incarnation_id(),
        );
    }

    pub(super) fn pending_runtime_obligations(&self) -> Vec<ChannelRuntimeObligation> {
        self.runtime_retirement_context()
            .pending_runtime_obligations()
    }

    pub(super) async fn clear_runtime_incarnation(
        runtime: &crate::state::ScopedChatRuntime,
        conversation_id: &str,
        runtime_state_id: &str,
    ) -> Result<bool, String> {
        Self::clear_runtime_incarnation_stores(
            runtime.conversation_store(),
            runtime.runtime_state_store(),
            conversation_id,
            runtime_state_id,
        )
        .await
    }

    pub(super) async fn clear_runtime_incarnation_stores(
        conversation_store: Option<Arc<dyn echo_agent::memory::ConversationStore>>,
        runtime_state_store: Option<Arc<dyn echo_agent::state::RuntimeStateStore>>,
        conversation_id: &str,
        runtime_state_id: &str,
    ) -> Result<bool, String> {
        let Some(runtime_state_store) = runtime_state_store else {
            return Ok(false);
        };
        let indexed = runtime_state_store
            .runtime_state_ids(conversation_id)
            .await
            .map_err(|error| error.to_string())?;
        if !indexed
            .iter()
            .any(|indexed_id| indexed_id == runtime_state_id)
        {
            return Ok(false);
        }
        let conversation_store = conversation_store.ok_or_else(|| {
            "ConversationStore is unavailable for exact channel runtime cleanup".to_string()
        })?;
        let receipt = echo_agent::state::clear_persisted_runtime_incarnation(
            conversation_store.as_ref(),
            runtime_state_store.as_ref(),
            conversation_id,
            runtime_state_id,
        )
        .await
        .map_err(|error| error.to_string())?;
        if runtime_state_id != conversation_id {
            let authority = conversation_store
                .get_projection_authority(runtime_state_id)
                .await
                .map_err(|error| error.to_string())?;
            if let Some(authority) = authority {
                let delete = echo_agent::memory::ManagedConversationDelete::prepare(
                    runtime_state_id,
                    authority.epoch,
                )
                .map_err(|error| error.to_string())?;
                let operation_id = delete.operation_id.clone();
                let deleted = conversation_store
                    .delete_managed_conversation(delete)
                    .await
                    .map_err(|error| error.to_string())?;
                if deleted.operation_id != operation_id
                    || !matches!(
                        deleted.status,
                        echo_agent::memory::ManagedConversationDeleteStatus::Deleted
                            | echo_agent::memory::ManagedConversationDeleteStatus::AlreadyDeleted
                    )
                {
                    return Err(format!(
                        "channel runtime transcript deletion did not settle: {:?}",
                        deleted.status
                    ));
                }
            } else {
                conversation_store
                    .delete_conversation(runtime_state_id)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(receipt.checkpoint_removed)
    }

    pub(super) fn session_fingerprint(channel_id: &str, chat_id: &str, sender_id: &str) -> String {
        let identity = serde_json::json!([channel_id, chat_id, sender_id]).to_string();
        format!("{:x}", Sha256::digest(identity.as_bytes()))
    }

    /// Stable sender-scoped product identity for journal, TaskRun, and UI.
    pub(super) fn conversation_id(channel_id: &str, chat_id: &str, sender_id: &str) -> String {
        format!(
            "channel:sha256:{}",
            Self::session_fingerprint(channel_id, chat_id, sender_id)
        )
    }

    /// Ephemeral AgentPool/checkpoint identity for one model-context incarnation.
    pub(super) fn agent_conversation_id(conversation_id: &str, incarnation_id: &str) -> String {
        let identity = serde_json::json!([conversation_id, incarnation_id]).to_string();
        format!(
            "channel-runtime:sha256:{:x}",
            Sha256::digest(identity.as_bytes())
        )
    }

    /// Full control-surface identity matching the framework session boundary.
    pub(super) fn active_surface_identity(
        channel_id: &str,
        chat_id: &str,
        sender_id: &str,
    ) -> ChannelSurfaceIdentity {
        ChannelSurfaceIdentity {
            channel_id: channel_id.to_string(),
            chat_id: chat_id.to_string(),
            sender_id: sender_id.to_string(),
        }
    }

    /// Provider cache identity isolated with the model-context incarnation.
    pub(super) fn cache_user_id(conversation_id: &str, incarnation_id: &str) -> String {
        let identity = serde_json::json!([conversation_id, incarnation_id]).to_string();
        format!("im-{:x}", Sha256::digest(identity.as_bytes()))
    }
}
