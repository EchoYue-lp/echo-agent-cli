//! Agent 投递及失主核对。后台任务持有原应用代次，唤醒只捕获弱引用。

use super::*;

pub struct AgentDeliveryService<'a> {
    owner: &'a Arc<AppState>,
}
impl<'a> AgentDeliveryService<'a> {
    pub(super) fn new(state: &'a Arc<AppState>) -> Self {
        Self { owner: state }
    }

    pub async fn recover_pending_conversation_handoffs(&self) -> Result<(), String> {
        let pending = self
            .owner
            .storage
            .conversation_archive
            .pending_handoffs()
            .await?;
        for intent in pending {
            let operation_id = intent.operation_id.clone();
            let request = crate::agent_control::AgentHandoffRequest {
                workspace_id: intent.source_workspace_id,
                destination_workspace_id: intent.destination_workspace_id,
                conversation_id: intent.conversation_id,
                follow_up: intent.follow_up,
            };
            let result = crate::agent_control::AgentControlAppOps::handoff_conversation(
                &AppStateAgentControlOps::new(self.owner),
                request,
            )
            .await;
            if let Err(error) = result
                && self
                    .owner
                    .storage
                    .conversation_archive
                    .handoff(&operation_id)
                    .await?
                    .is_some()
            {
                return Err(format!("handoff {operation_id} recovery failed: {error}"));
            }
        }
        Ok(())
    }

    /// Validate both endpoints, then durably queue the message before any
    /// target wake or Agent execution occurs. The shared AgentRouter facade
    /// persists through its framework-backed DeliveryLedger; AppState remains
    /// the EKO owner for endpoint validation and wake scheduling.
    pub async fn send_agent_message_owned(
        &self,
        message: crate::agent_router::AgentMessage,
    ) -> Result<crate::agent_router::AgentDeliveryReceipt, AgentMessageSendError> {
        if let Some(source) = message.from.as_ref() {
            self.owner
                .agent_directory()
                .validate_agent_address(source)
                .await?;
        }
        self.owner
            .agent_directory()
            .validate_agent_address(&message.to)
            .await?;
        let target = message.to.clone();
        let receipt = self.owner.agent_router.enqueue(message).await?;
        self.kick_agent_delivery(target)?;
        Ok(receipt)
    }

    pub(super) fn kick_agent_delivery(
        &self,
        target: crate::agent_router::AgentAddress,
    ) -> Result<(), AgentMessageSendError> {
        let state = Arc::clone(self.owner);
        let supervisor = Arc::clone(&self.owner.agent_deliveries);
        let operation_target = target.clone();
        let delivery_cancel = supervisor.cancellation_token();
        let recovery_state = Arc::downgrade(self.owner);
        let recover: Arc<dyn Fn(crate::agent_router::AgentAddress) + Send + Sync> = Arc::new(
            move |target: crate::agent_router::AgentAddress| {
                if let Some(state) = recovery_state.upgrade()
                    && let Err(error) = state.agent_delivery().kick_agent_delivery(target.clone())
                {
                    tracing::error!(conversation = %target.conversation_id, %error, "Agent delivery recovery wake failed");
                }
            },
        );
        supervisor.supervise(target, recover, move |cycle| async move {
            loop {
                state
                    .agent_delivery()
                    .drain_agent_target(&operation_target, delivery_cancel.clone())
                    .await;
                match cycle.complete() {
                    Ok(true) => continue,
                    Ok(false) => return,
                    Err(error) => {
                        tracing::error!(
                            target = %operation_target.conversation_id,
                            %error,
                            "Agent delivery supervisor failed to settle target cycle"
                        );
                        return;
                    }
                }
            }
        })?;
        Ok(())
    }

    pub(super) async fn drain_agent_target(
        &self,
        target: &crate::agent_router::AgentAddress,
        shutdown: CancellationToken,
    ) {
        loop {
            if shutdown.is_cancelled() {
                return;
            }
            let pending = match self.owner.agent_router.pending(target).await {
                Ok(pending) => pending,
                Err(error) => {
                    tracing::error!(
                        workspace = %target.workspace_id,
                        conversation = %target.conversation_id,
                        %error,
                        "Agent inbox replay failed"
                    );
                    return;
                }
            };
            if pending.is_empty() {
                return;
            }
            if let Some(next_attempt_at) =
                match self.owner.agent_router.next_attempt_at(target).await {
                    Ok(deadline) => deadline,
                    Err(error) => {
                        tracing::error!(%error, "Agent inbox retry deadline could not be read");
                        return;
                    }
                }
            {
                let delay = next_attempt_at
                    .signed_duration_since(chrono::Utc::now())
                    .to_std()
                    .unwrap_or(std::time::Duration::ZERO);
                if !delay.is_zero() {
                    tokio::select! {
                        _ = shutdown.cancelled() => return,
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }
            }
            let active = match self
                .owner
                .session
                .foreground_turns
                .snapshots_for_conversation_scoped(
                    target.workspace_id.as_str(),
                    &target.conversation_id,
                ) {
                Ok(active) => active,
                Err(error) => {
                    tracing::error!(%error, "Agent delivery could not inspect target activity");
                    return;
                }
            };
            match self
                .reconcile_agent_delivery_in_flight(target, &active, &shutdown)
                .await
            {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, "in-flight Agent delivery reconciliation failed");
                    return;
                }
            }
            let delivered = if active.is_empty() {
                self.deliver_agent_message_cold(target, &shutdown).await
            } else {
                self.deliver_agent_message_live(target, &active, &shutdown)
                    .await
            };
            match delivered {
                Ok(true) => {}
                Ok(false) => {
                    // A typed steer rejection records Deferred with a bounded
                    // retry deadline. Re-enter the loop so that deadline, not
                    // the whole foreground turn settlement, controls the next
                    // attempt. Paths that did not create a deferred receipt
                    // still wait for activity to change and cannot busy-loop.
                    match self.owner.agent_router.next_attempt_at(target).await {
                        Ok(Some(_)) => continue,
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(%error, "Agent delivery retry deadline could not be read");
                            return;
                        }
                    }
                    let next_active = self
                        .owner
                        .session
                        .foreground_turns
                        .snapshots_for_conversation_scoped(
                            target.workspace_id.as_str(),
                            &target.conversation_id,
                        )
                        .unwrap_or_default();
                    if let Some(snapshot) = next_active.first()
                        && let Ok(waiter) = self
                            .owner
                            .session
                            .foreground_turns
                            .settlement_waiter_scoped(
                                target.workspace_id.as_str(),
                                snapshot.surface,
                                &target.conversation_id,
                                &snapshot.root_turn_id,
                            )
                    {
                        tokio::select! {
                            _ = shutdown.cancelled() => return,
                            _ = waiter.wait() => {}
                        }
                    } else {
                        tokio::select! {
                            _ = shutdown.cancelled() => return,
                            _ = tokio::time::sleep(AGENT_DELIVERY_RETRY_DELAY) => {}
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        workspace = %target.workspace_id,
                        conversation = %target.conversation_id,
                        %error,
                        "Agent inbox delivery paused"
                    );
                    return;
                }
            }
        }
    }

    pub(super) async fn reconcile_agent_delivery_in_flight(
        &self,
        target: &crate::agent_router::AgentAddress,
        active: &[crate::foreground_turn::ForegroundTurnSnapshot],
        shutdown: &CancellationToken,
    ) -> Result<bool, AgentMessageSendError> {
        let Some(in_flight) = self.owner.agent_router.in_flight_claim(target).await? else {
            return Ok(false);
        };
        if !in_flight.effect_started {
            self.reconcile_in_flight_visibility(target, &in_flight.claim.payload, true)
                .await?;
            self.owner
                .agent_router
                .turn_settled(
                    &in_flight.claim,
                    Some(in_flight.turn_id.clone()),
                    crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                    false,
                    agent_delivery_unknown_reason("effect started state was not durably observed"),
                    false,
                    None,
                )
                .await?;
            return Ok(true);
        }
        let exact = active
            .iter()
            .find(|snapshot| snapshot.active_turn_id == in_flight.turn_id);
        let Some(snapshot) = exact else {
            self.reconcile_owner_lost_transcript(target).await?;
            self.reconcile_in_flight_visibility(target, &in_flight.claim.payload, true)
                .await?;
            self.owner.agent_router
                .turn_settled(
                    &in_flight.claim,
                    Some(in_flight.turn_id),
                    crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                    in_flight.phase == crate::agent_router::AgentDeliveryPhase::Drained,
                    agent_delivery_unknown_reason(
                        "Agent delivery side effect started before owner loss; automatic replay is blocked",
                    ),
                    false,
                    None,
                )
                .await?;
            return Ok(true);
        };
        let waiter = self
            .owner
            .session
            .foreground_turns
            .settlement_waiter_scoped(
                target.workspace_id.as_str(),
                snapshot.surface,
                &target.conversation_id,
                &snapshot.root_turn_id,
            )
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?;
        let Some(settlement) = wait_for_live_delivery_or_shutdown(shutdown, waiter.wait()).await
        else {
            return Ok(true);
        };
        let settlement =
            settlement.map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?;
        self.reconcile_in_flight_visibility(target, &in_flight.claim.payload, true)
            .await?;
        match settlement.outcome {
            crate::chat_driver::TurnOutcome::Completed
                if !in_flight.claim.payload.expects_reply() =>
            {
                self.owner
                    .agent_router
                    .turn_settled(
                        &in_flight.claim,
                        Some(in_flight.turn_id),
                        crate::agent_router::AgentDeliveryOutcome::Completed,
                        true,
                        None,
                        false,
                        None,
                    )
                    .await?;
            }
            crate::chat_driver::TurnOutcome::Completed => {
                self.owner.agent_router
                    .turn_settled(
                        &in_flight.claim,
                        Some(in_flight.turn_id),
                        crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                        true,
                        agent_delivery_unknown_reason(
                            "turn completed after owner loss without a delivery-owned reply terminal",
                        ),
                        false,
                        None,
                    )
                    .await?;
            }
            crate::chat_driver::TurnOutcome::Cancelled => {
                self.owner
                    .agent_router
                    .turn_settled(
                        &in_flight.claim,
                        Some(in_flight.turn_id),
                        crate::agent_router::AgentDeliveryOutcome::Cancelled,
                        true,
                        Some("target turn was cancelled after injection".to_string()),
                        false,
                        None,
                    )
                    .await?;
            }
            crate::chat_driver::TurnOutcome::Failed(failure) => {
                self.owner
                    .agent_router
                    .turn_settled(
                        &in_flight.claim,
                        Some(in_flight.turn_id),
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        true,
                        Some(format!("{}: {}", failure.code, failure.message)),
                        false,
                        None,
                    )
                    .await?;
            }
        }
        Ok(true)
    }

    pub(super) async fn reconcile_owner_lost_transcript(
        &self,
        target: &crate::agent_router::AgentAddress,
    ) -> Result<(), AgentMessageSendError> {
        let runtime = self
            .owner
            .workspace_access()
            .chat_runtime_for_agent(target)
            .await?;
        let store = runtime.conversation_store().ok_or_else(|| {
            AgentMessageSendError::Conversation(
                "target conversation store is unavailable".to_string(),
            )
        })?;
        let runtime_state = runtime.runtime_state_store().ok_or_else(|| {
            AgentMessageSendError::Conversation(
                "target runtime state store is unavailable".to_string(),
            )
        })?;
        if runtime_state
            .load_runtime_state(&target.conversation_id, &target.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?
            .is_some()
        {
            let context = echo_agent::memory::PersistenceCallContext::with_timeout(
                std::time::Duration::from_secs(30),
            )
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
            let settlement = echo_agent::state::settle_pending_transcript_projection(
                store.as_ref(),
                runtime_state.as_ref(),
                &target.conversation_id,
                &target.conversation_id,
                context,
            )
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
            if settlement.status
                != echo_agent::memory::TranscriptProjectionSettlementStatus::Settled
            {
                return Err(AgentMessageSendError::Conversation(
                    "owner-lost transcript projection remains unsettled".to_string(),
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn reconcile_in_flight_visibility(
        &self,
        target: &crate::agent_router::AgentAddress,
        payload: &crate::agent_router::AgentMessage,
        allow_empty: bool,
    ) -> Result<(), AgentMessageSendError> {
        let workspace_id = target.workspace_id.as_str();
        let conversation_id = &target.conversation_id;
        let runtime = self
            .owner
            .workspace_access()
            .chat_runtime_for_agent(target)
            .await?;
        let pending = runtime
            .conversation_visibility()
            .map_err(AgentMessageSendError::Conversation)?
            .pending_internal_turns(workspace_id, conversation_id)
            .await
            .map_err(AgentMessageSendError::Conversation)?;
        let Some(intent) = pending.get(&payload.message_id) else {
            return Ok(());
        };
        let instruction = render_agent_delivery_instruction(payload);
        self.settle_internal_delivery_visibility(
            &runtime,
            target,
            &payload.message_id,
            Some(intent.start_index),
            &instruction,
            chrono::Utc::now(),
            allow_empty,
        )
        .await
    }

    pub(super) async fn deliver_agent_message_live(
        &self,
        target: &crate::agent_router::AgentAddress,
        active: &[crate::foreground_turn::ForegroundTurnSnapshot],
        shutdown: &CancellationToken,
    ) -> Result<bool, AgentMessageSendError> {
        let runtime = self
            .owner
            .workspace_access()
            .chat_runtime_for_agent(target)
            .await?;
        let pool = runtime.pool().ok_or_else(|| {
            AgentMessageSendError::Workspace(
                "target workspace AgentPool is not available".to_string(),
            )
        })?;
        let Some(execution) = pool
            .lease_existing(&target.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?
        else {
            return Ok(false);
        };
        let Some(claim) = self.owner.agent_router.claim_next(target).await? else {
            return Ok(true);
        };
        if claim.payload.expects_reply() {
            self.owner
                .agent_router
                .defer(
                    &claim,
                    "reply-bearing Agent delivery waits for a delivery-owned cold turn",
                )
                .await?;
            return Ok(false);
        }
        if claim.payload.origin != crate::agent_router::AgentMessageOrigin::User
            && self
                .agent_delivery_involves_side_conversation(&claim.payload)
                .await?
        {
            self.owner
                .agent_router
                .defer(
                    &claim,
                    "internal Agent messages wait for a delivery-owned cold turn",
                )
                .await?;
            return Ok(false);
        }
        let agent = execution.agent();
        let instruction = render_agent_delivery_instruction(&claim.payload);
        let Some(snapshot) = exact_live_delivery_candidate(active) else {
            self.owner
                .agent_router
                .defer(
                    &claim,
                    "foreground projection has no unique candidate for the Agent active turn",
                )
                .await?;
            return Ok(false);
        };
        let waiter = match self
            .owner
            .session
            .foreground_turns
            .settlement_waiter_scoped(
                target.workspace_id.as_str(),
                snapshot.surface,
                &target.conversation_id,
                &snapshot.root_turn_id,
            ) {
            Ok(waiter) => waiter,
            Err(_) => {
                self.owner
                    .agent_router
                    .defer(
                        &claim,
                        "exact foreground candidate settled before steer admission",
                    )
                    .await?;
                return Ok(false);
            }
        };
        let input = (|| -> std::io::Result<echo_agent::llm::types::Message> {
            let spill_dir = runtime.user_input_spill_dir();
            let mut prepared =
                crate::prepared_turn::PreparedUserTurn::runtime_instruction(instruction.clone());
            prepared.bind_agent_input(
                &claim.payload,
                &spill_dir,
                &target.conversation_id,
                &snapshot.active_turn_id,
            )?;
            prepared.to_message()
        })();
        let input = match input {
            Ok(input) => input,
            Err(error) => {
                self.owner
                    .agent_router
                    .turn_settled(
                        &claim,
                        None,
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        false,
                        Some(format!(
                            "Agent input preparation failed before injection: {error}"
                        )),
                        false,
                        None,
                    )
                    .await?;
                return Ok(true);
            }
        };
        self.owner
            .agent_router
            .begin_injection(&claim, snapshot.active_turn_id.clone())
            .await?;
        match agent
            .steer_input_tracked(Some(&snapshot.active_turn_id), input)
            .await
        {
            Ok(mut receipt) => {
                let turn_id = receipt.turn_id().to_string();
                if claim.payload.origin == crate::agent_router::AgentMessageOrigin::User
                    && let Err(error) = self
                        .owner
                        .conversations()
                        .record_user_steer_for_active_turn(
                            target.workspace_id.as_str(),
                            &target.conversation_id,
                            &snapshot.active_turn_id,
                            claim.payload.text(),
                        )
                        .await
                {
                    tracing::debug!(%error, "user steer constraint was not bound to a TaskRun");
                }
                self.owner
                    .agent_router
                    .mailbox_accepted(&claim, turn_id.clone())
                    .await?;
                let drained = tokio::select! {
                    _ = shutdown.cancelled() => {
                        let reason = agent_delivery_unknown_reason("delivery shutdown while waiting for model-context drain");
                        self.owner.agent_router
                            .turn_settled(
                                &claim,
                                Some(turn_id.clone()),
                                crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                                false,
                                reason,
                                false,
                                None,
                            )
                            .await?;
                        return Ok(true);
                    }
                    state = receipt.wait_for_drained() => state,
                };
                if !drained.was_drained() {
                    self.owner.agent_router
                        .turn_settled(
                            &claim,
                            Some(turn_id.clone()),
                            crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                            false,
                            agent_delivery_unknown_reason(
                                "live Agent delivery mailbox did not confirm consumption before the target turn settled",
                            ),
                            false,
                            None,
                        )
                        .await?;
                    return Ok(true);
                }
                self.owner
                    .agent_router
                    .drained(&claim, turn_id.clone())
                    .await?;
                let Some(settlement) =
                    wait_for_live_delivery_or_shutdown(shutdown, waiter.wait()).await
                else {
                    self.owner
                        .agent_router
                        .turn_settled(
                            &claim,
                            Some(turn_id.clone()),
                            crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                            true,
                            agent_delivery_unknown_reason(
                                "delivery shutdown while waiting for target turn settlement",
                            ),
                            false,
                            None,
                        )
                        .await?;
                    return Ok(true);
                };
                let settlement =
                    settlement.map_err(|error| AgentMessageSendError::Workspace(error.to_string()));
                let (outcome, reason) = match settlement {
                    Ok(settlement) => (
                        agent_delivery_outcome(&settlement.outcome),
                        agent_delivery_reason(&settlement.outcome),
                    ),
                    Err(error) => (
                        crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                        agent_delivery_unknown_reason(error.to_string()),
                    ),
                };
                self.owner
                    .agent_router
                    .turn_settled(&claim, None, outcome, true, reason, false, None)
                    .await?;
                Ok(true)
            }
            Err(error) if is_explicit_live_steer_rejection(&error) => {
                self.owner
                    .agent_router
                    .defer(&claim, error.to_string())
                    .await?;
                Ok(false)
            }
            Err(error) => {
                self.owner
                    .agent_router
                    .turn_settled(
                        &claim,
                        None,
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        false,
                        Some(error.to_string()),
                        false,
                        None,
                    )
                    .await?;
                Ok(true)
            }
        }
    }

    pub(super) fn retain_cold_delivery_execution(
        lease: &crate::foreground_turn::ForegroundTurnLease,
        execution: crate::agent_pool::AgentPoolExecutionLease,
    ) -> Arc<std::sync::Mutex<Option<crate::agent_pool::AgentPoolExecutionLease>>> {
        // This cell only has synchronous take/observation operations. It must
        // share the exact lease hook used by GUI, not silently miss a busy lock.
        let execution = Arc::new(std::sync::Mutex::new(Some(execution)));
        lease.retain_execution(execution.clone());
        execution
    }

    pub(super) async fn deliver_agent_message_cold(
        &self,
        target: &crate::agent_router::AgentAddress,
        shutdown: &CancellationToken,
    ) -> Result<bool, AgentMessageSendError> {
        let runtime = self
            .owner
            .workspace_access()
            .chat_runtime_for_agent(target)
            .await?;
        self.owner
            .conversations()
            .prepare_side_conversation_model(target.workspace_id.as_str(), &target.conversation_id)
            .await
            .map_err(AgentMessageSendError::Workspace)?;
        let Some(claim) = self.owner.agent_router.claim_next(target).await? else {
            return Ok(true);
        };
        let side_delivery = self
            .agent_delivery_involves_side_conversation(&claim.payload)
            .await?;
        let root_turn_id = claim.payload.delivery_turn_id();
        let lease = match runtime
            .begin_turn(
                &self.owner.session.foreground_turns,
                crate::foreground_turn::ForegroundTurnSurface::Agent,
                &target.conversation_id,
                root_turn_id.clone(),
            )
            .await
        {
            Ok(lease) => lease,
            Err(crate::conversation_deletion::ConversationDeletionError::Foreground(
                crate::foreground_turn::ForegroundTurnError::Busy { .. },
            )) => {
                self.owner
                    .agent_router
                    .defer(
                        &claim,
                        "target conversation became busy before cold delivery",
                    )
                    .await?;
                return Ok(false);
            }
            Err(error) => return Err(AgentMessageSendError::Conversation(error.to_string())),
        };
        if shutdown.is_cancelled() {
            let _settled = self
                .owner
                .agent_router
                .turn_settled(
                    &claim,
                    Some(root_turn_id.clone()),
                    crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                    false,
                    agent_delivery_unknown_reason("shutdown before cold delivery effect admission"),
                    false,
                    None,
                )
                .await?;
            drop(lease);
            return Ok(true);
        }
        let transcript_count_before = if side_delivery
            && claim.payload.origin != crate::agent_router::AgentMessageOrigin::User
        {
            Some(
                runtime
                    .conversation_store()
                    .ok_or_else(|| {
                        AgentMessageSendError::Conversation(
                            "target conversation store is unavailable".to_string(),
                        )
                    })?
                    .count_messages(&target.conversation_id)
                    .await
                    .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?,
            )
        } else {
            None
        };
        let instruction = render_agent_delivery_instruction(&claim.payload);
        if let Some(start_index) = transcript_count_before {
            let epoch = runtime
                .conversation_store()
                .ok_or_else(|| {
                    AgentMessageSendError::Conversation(
                        "target conversation store is unavailable".to_string(),
                    )
                })?
                .get_projection_authority(&target.conversation_id)
                .await
                .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?
                .ok_or_else(|| {
                    AgentMessageSendError::Conversation(
                        "internal turn has no managed conversation epoch".to_string(),
                    )
                })?
                .epoch;
            runtime
                .conversation_visibility()
                .map_err(AgentMessageSendError::Conversation)?
                .prepare_internal_turn(
                    target.workspace_id.as_str(),
                    &target.conversation_id,
                    epoch,
                    &claim.payload.message_id,
                    start_index,
                    &instruction,
                )
                .await
                .map_err(AgentMessageSendError::Conversation)?;
        }
        let execution = match runtime.agent_for(&target.conversation_id).await {
            Ok(execution) => execution,
            Err(error) => {
                let detail = format!("AgentPool admission failed: {error}");
                self.settle_internal_delivery_visibility(
                    &runtime,
                    target,
                    &claim.payload.message_id,
                    transcript_count_before,
                    &instruction,
                    chrono::Utc::now(),
                    true,
                )
                .await?;
                self.owner
                    .agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        false,
                        Some(detail),
                        claim.attempt < MAX_AGENT_DELIVERY_ATTEMPTS,
                        None,
                    )
                    .await?;
                return Ok(true);
            }
        };
        let spill_dir = runtime.user_input_spill_dir();
        let mut turn = match runtime
            .verified_application_file_resolver()
            .and_then(|resolver| {
                crate::prepared_turn::PreparedUserTurn::build_with_resolver(
                    crate::prepared_turn::UserTurnInput {
                        text: &instruction,
                        attachments: &[],
                        spill_dir: &spill_dir,
                        conversation_id: Some(&target.conversation_id),
                        turn_id: Some(&root_turn_id),
                    },
                    resolver.as_deref(),
                )
                .map_err(|error| error.to_string())
            })
            .and_then(|mut turn| {
                turn.bind_agent_input(
                    &claim.payload,
                    &spill_dir,
                    &target.conversation_id,
                    &root_turn_id,
                )
                .map_err(|error| error.to_string())?;
                Ok(turn)
            }) {
            Ok(turn) => turn,
            Err(error) => {
                let detail = format!("Agent message preparation failed: {error}");
                self.settle_internal_delivery_visibility(
                    &runtime,
                    target,
                    &claim.payload.message_id,
                    transcript_count_before,
                    &instruction,
                    chrono::Utc::now(),
                    true,
                )
                .await?;
                self.owner
                    .agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        false,
                        Some(detail),
                        false,
                        None,
                    )
                    .await?;
                return Ok(true);
            }
        };
        if claim.payload.origin != crate::agent_router::AgentMessageOrigin::User
            || matches!(
                &claim.payload.payload,
                crate::agent_router::AgentMessagePayload::Reply { .. }
            )
        {
            turn.authorship = crate::prepared_turn::InstructionAuthorship::Runtime;
        }
        let capture = Arc::new(AgentDeliveryCaptureSink::default());
        let sink: Arc<dyn crate::chat_driver::ChatSink> = if side_delivery {
            crate::chat_event_log::bind_surface_chat_sink(
                crate::chat_event_log::ChatSurface::Agent,
                capture.clone(),
                runtime.chat_events(),
                runtime.tool_executions(),
                target.workspace_id.to_string(),
                Some(target.conversation_id.clone()),
                root_turn_id.clone(),
            )
        } else {
            capture.clone()
        };
        let resources = Arc::new(crate::chat_resources::ChatResources {
            notification_source: None,
            execution_scope: runtime.execution_scope().clone(),
            workspace_io_receipt: Some(runtime.workspace_io_receipt()),
            pool: runtime.pool(),
            store: runtime.task_runtime(),
            sink,
            webhook_emitter: Some(self.owner.webhook.emitter.clone()),
            conv_id: Some(target.conversation_id.clone()),
            root_message_id: root_turn_id.clone(),
            attachments: turn.inline_attachment_refs(),
            cancel: lease.cancellation_token(),
            review_integration: runtime.review_integration(),
            memory_generation: None,
            human_loop_provider: Some(Arc::new(crate::hitl::HitlDispatcher::new())),
        });
        let agent = execution.agent();
        let turn_cancel = lease.cancellation_token();
        self.owner
            .agent_router
            .begin_injection(&claim, root_turn_id.clone())
            .await?;
        let (observation_tx, observation_rx) = tokio::sync::oneshot::channel();
        let observation_tx = Arc::new(Mutex::new(Some(observation_tx)));
        let router = Arc::clone(&self.owner.agent_router);
        let observed_claim = claim.clone();
        let observed_turn_id = root_turn_id.clone();
        let input_observer: crate::chat_driver::InputReceiptObserver = Arc::new(
            move |mut receipt| {
                let observation_tx = Arc::clone(&observation_tx);
                let router = Arc::clone(&router);
                let claim = observed_claim.clone();
                let expected_turn_id = observed_turn_id.clone();
                Box::pin(async move {
                    let observation = if receipt.turn_id() != expected_turn_id {
                        Err(format!(
                            "cold Agent delivery receipt turn mismatch: expected {expected_turn_id}, got {}",
                            receipt.turn_id()
                        ))
                    } else {
                        let accepted = receipt
                            .wait_for_accepted()
                            .await
                            .map_err(|error| error.to_string())?;
                        let drained_state = match accepted {
                            echo_agent::runtime::TurnInputState::Accepted => receipt
                                .wait_for_drained()
                                .await
                                .map_err(|error| error.to_string())?,
                            state => state,
                        };
                        match drained_state {
                            echo_agent::runtime::TurnInputState::Drained
                            | echo_agent::runtime::TurnInputState::TurnSettled {
                                drained: true,
                                ..
                            } => {
                                router
                                    .mailbox_accepted(&claim, expected_turn_id.clone())
                                    .await
                                    .map_err(|error| error.to_string())?;
                                router
                                    .drained(&claim, expected_turn_id.clone())
                                    .await
                                    .map(|_| true)
                                    .map_err(|error| error.to_string())
                            }
                            echo_agent::runtime::TurnInputState::Pending
                            | echo_agent::runtime::TurnInputState::Accepted
                            | echo_agent::runtime::TurnInputState::TurnSettled {
                                drained: false,
                                ..
                            } => Ok(false),
                        }
                    };
                    if let Some(sender) = observation_tx.lock().await.take() {
                        let _ = sender.send(observation);
                    }
                    Ok(())
                })
            },
        );
        let execution = Self::retain_cold_delivery_execution(&lease, execution);
        let driver = crate::foreground_turn::drive_foreground_chat_with_input_observer(
            lease,
            &agent,
            &turn,
            resources,
            input_observer,
        );
        tokio::pin!(driver);
        let outcome = tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                turn_cancel.cancel();
                driver.await
            }
            outcome = &mut driver => outcome,
        };
        if let Some(error) = outcome
            .as_ref()
            .err()
            .filter(|error| error.is_observation())
        {
            return Err(AgentMessageSendError::Workspace(error.to_string()));
        }
        let effect_cutoff = chrono::Utc::now();
        let input_drained = observation_rx.await.unwrap_or_else(|_| {
            Err("cold Agent delivery input observer ended without a receipt".to_string())
        });
        let input_drained = match input_drained {
            Ok(drained) => drained,
            Err(error) => {
                let outcome_detail = cold_delivery_outcome_detail(&outcome);
                self.settle_internal_delivery_visibility(
                    &runtime,
                    target,
                    &claim.payload.message_id,
                    transcript_count_before,
                    &instruction,
                    effect_cutoff,
                    true,
                )
                .await?;
                self.owner.agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                        false,
                        agent_delivery_unknown_reason(format!(
                            "cold Agent delivery receipt projection failed: {error}; {outcome_detail}"
                        )),
                        false,
                        None,
                    )
                    .await?;
                return Ok(true);
            }
        };
        if !input_drained {
            let outcome_detail = cold_delivery_outcome_detail(&outcome);
            self.settle_internal_delivery_visibility(
                &runtime,
                target,
                &claim.payload.message_id,
                transcript_count_before,
                &instruction,
                effect_cutoff,
                true,
            )
            .await?;
            self.owner.agent_router
                .turn_settled(
                    &claim,
                    Some(root_turn_id.clone()),
                    match &outcome {
                        Ok(crate::chat_driver::TurnOutcome::Cancelled) => {
                            crate::agent_router::AgentDeliveryOutcome::Cancelled
                        }
                        Ok(crate::chat_driver::TurnOutcome::Failed(_)) => {
                            crate::agent_router::AgentDeliveryOutcome::Failed
                        }
                        Ok(crate::chat_driver::TurnOutcome::Completed) | Err(_) => {
                            crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown
                        }
                    },
                    false,
                    agent_delivery_unknown_reason(format!(
                        "cold Agent delivery turn settled before its input reached model context; {outcome_detail}"
                    )),
                    false,
                    None,
                )
                .await?;
            return Ok(true);
        }
        execution
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        self.settle_internal_delivery_visibility(
            &runtime,
            target,
            &claim.payload.message_id,
            transcript_count_before,
            &instruction,
            effect_cutoff,
            false,
        )
        .await?;
        match outcome {
            Ok(crate::chat_driver::TurnOutcome::Completed) => {
                let reply_message_id = self
                    .queue_agent_delivery_reply(&claim.payload, capture.final_answer())
                    .await;
                if claim.payload.expects_reply() && reply_message_id.is_none() {
                    self.owner
                        .agent_router
                        .turn_settled(
                            &claim,
                            Some(root_turn_id.clone()),
                            crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                            true,
                            agent_delivery_unknown_reason(
                                "Agent delivery completed without a durable correlated reply",
                            ),
                            false,
                            None,
                        )
                        .await?;
                } else {
                    self.owner
                        .agent_router
                        .turn_settled(
                            &claim,
                            Some(root_turn_id.clone()),
                            crate::agent_router::AgentDeliveryOutcome::Completed,
                            true,
                            None,
                            false,
                            reply_message_id,
                        )
                        .await?;
                }
            }
            Ok(crate::chat_driver::TurnOutcome::Failed(failure)) => {
                let detail = format!("{}: {}", failure.code, failure.message);
                self.owner
                    .agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::Failed,
                        true,
                        Some(detail),
                        false,
                        None,
                    )
                    .await?;
            }
            Ok(crate::chat_driver::TurnOutcome::Cancelled) => {
                self.owner
                    .agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id.clone()),
                        crate::agent_router::AgentDeliveryOutcome::Cancelled,
                        true,
                        Some("Agent delivery turn was cancelled".to_string()),
                        false,
                        None,
                    )
                    .await?;
            }
            Err(error) => {
                self.owner
                    .agent_router
                    .turn_settled(
                        &claim,
                        Some(root_turn_id),
                        crate::agent_router::AgentDeliveryOutcome::OutcomeUnknown,
                        true,
                        agent_delivery_unknown_reason(error.to_string()),
                        false,
                        None,
                    )
                    .await?;
            }
        }
        Ok(true)
    }

    // The cutoff and empty-row policy distinguish effect-started recovery from live settlement.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn settle_internal_delivery_visibility(
        &self,
        runtime: &ScopedChatRuntime,
        target: &crate::agent_router::AgentAddress,
        delivery_id: &str,
        start_index: Option<usize>,
        instruction: &str,
        effect_cutoff: chrono::DateTime<chrono::Utc>,
        allow_empty: bool,
    ) -> Result<(), AgentMessageSendError> {
        let Some(start_index) = start_index else {
            return Ok(());
        };
        let workspace_id = target.workspace_id.as_str();
        let conversation_id = &target.conversation_id;
        if runtime
            .conversation_visibility()
            .map_err(AgentMessageSendError::Conversation)?
            .internal_turn_is_settled(workspace_id, conversation_id, delivery_id)
            .await
            .map_err(AgentMessageSendError::Conversation)?
        {
            return Ok(());
        }
        let intent = runtime
            .conversation_visibility()
            .map_err(AgentMessageSendError::Conversation)?
            .pending_internal_turns(workspace_id, conversation_id)
            .await
            .map_err(AgentMessageSendError::Conversation)?
            .remove(delivery_id)
            .ok_or_else(|| {
                AgentMessageSendError::Conversation(
                    "internal turn lost its durable visibility intent".to_string(),
                )
            })?;
        if intent.start_index != start_index {
            return Err(AgentMessageSendError::Conversation(
                "internal turn visibility intent changed its transcript boundary".to_string(),
            ));
        }
        let store = runtime.conversation_store().ok_or_else(|| {
            AgentMessageSendError::Conversation(
                "target conversation store is unavailable".to_string(),
            )
        })?;
        let messages = store
            .get_messages(conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
        let ids = crate::conversation_archive::committed_internal_turn_ids(
            &messages,
            &intent,
            instruction,
            effect_cutoff,
        )
        .map_err(AgentMessageSendError::Conversation)?;
        let ids = match ids {
            Some(ids) => ids,
            None if allow_empty => std::collections::BTreeSet::new(),
            None => {
                return Err(AgentMessageSendError::Conversation(
                    "internal turn transcript is not yet settled for visibility".to_string(),
                ));
            }
        };
        runtime
            .conversation_visibility()
            .map_err(AgentMessageSendError::Conversation)?
            .settle_internal_turn(workspace_id, conversation_id, delivery_id, ids)
            .await
            .map_err(AgentMessageSendError::Conversation)
    }

    pub(super) async fn agent_delivery_involves_side_conversation(
        &self,
        message: &crate::agent_router::AgentMessage,
    ) -> Result<bool, AgentMessageSendError> {
        let service = crate::side_conversation::SideConversationService::new(Arc::clone(
            &self.owner.agent_router,
        ));
        if service
            .is_side_conversation(
                message.to.workspace_id.as_str(),
                &message.to.conversation_id,
            )
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?
        {
            return Ok(true);
        }
        let Some(source) = message.from.as_ref() else {
            return Ok(false);
        };
        service
            .is_side_conversation(source.workspace_id.as_str(), &source.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))
    }

    pub(super) async fn queue_agent_delivery_reply(
        &self,
        message: &crate::agent_router::AgentMessage,
        answer: Option<String>,
    ) -> Option<String> {
        if !message.expects_reply() {
            return None;
        }
        let (Some(source), Some(answer)) = (message.from.clone(), answer) else {
            return None;
        };
        let correlation_id = message
            .correlation_id
            .clone()
            .unwrap_or_else(|| message.message_id.clone());
        let reply = crate::agent_router::AgentMessage::agent_reply(
            message.to.clone(),
            source.clone(),
            answer,
            correlation_id,
            message.message_id.clone(),
        );
        let reply_message_id = reply.message_id.clone();
        match self.owner.agent_router.enqueue(reply).await {
            Ok(_) => {
                if let Err(error) = self.kick_agent_delivery(source) {
                    tracing::warn!(%error, "Agent reply was queued but could not be scheduled");
                }
                Some(reply_message_id)
            }
            Err(error) => {
                tracing::error!(%error, "Agent reply could not be queued");
                None
            }
        }
    }

    /// Resume every durable inbox that was accepted or left in-flight before
    /// the previous process exited. Call once after the application pool is
    /// installed and before user-facing surfaces start accepting input.
    pub async fn recover_agent_deliveries(&self) -> Result<usize, AgentMessageSendError> {
        let endpoints = self
            .owner
            .agent_directory()
            .discover_agent_endpoints()
            .await?;
        self.recover_agent_endpoint_deliveries(endpoints).await
    }

    pub(super) async fn recover_agent_endpoint_deliveries(
        &self,
        endpoints: Vec<crate::agent_router::AgentEndpoint>,
    ) -> Result<usize, AgentMessageSendError> {
        let mut resumed = 0usize;
        for endpoint in endpoints {
            match self.owner.agent_router.pending(&endpoint.address).await {
                Ok(pending) if !pending.is_empty() => {
                    if let Err(error) = self.kick_agent_delivery(endpoint.address.clone()) {
                        tracing::warn!(workspace = %endpoint.address.workspace_id, conversation = %endpoint.address.conversation_id, %error, "Agent delivery recovery could not schedule one endpoint");
                        continue;
                    }
                    resumed = resumed.saturating_add(1);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(workspace = %endpoint.address.workspace_id, conversation = %endpoint.address.conversation_id, %error, "Agent delivery recovery skipped one corrupt inbox");
                }
            }
        }
        Ok(resumed)
    }
}

pub(super) async fn wait_for_live_delivery_or_shutdown<F>(
    shutdown: &CancellationToken,
    settlement: F,
) -> Option<F::Output>
where
    F: std::future::Future,
{
    tokio::pin!(settlement);
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => None,
        settlement = &mut settlement => Some(settlement),
    }
}
