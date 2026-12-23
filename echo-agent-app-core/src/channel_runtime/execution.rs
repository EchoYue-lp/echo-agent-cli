//! 06c：输入泵适配与渠道回合执行（从 `channel_runtime.rs` 原样搬移）。
//!
//! 既有 `input_pump.rs` 的 slot/owner 状态机不变；这里只放适配器、泵接线、
//! chat/resume 执行、渲染聚合与附件准备。

#[allow(unused_imports)]
use super::*;

#[allow(unused_imports)]
use super::commands::*;

#[allow(unused_imports)]
use super::ingress::*;

#[allow(unused_imports)]
use super::recovery::*;

#[allow(unused_imports)]
use super::session::*;

/// Use the existing bounded render queue without blocking the original driver
/// (including its cancellation/GUI winner). Backpressure is not session death.
#[cfg(feature = "channels")]
pub(super) async fn drive_with_scoped_channel_prompts<F: std::future::Future>(
    drive: F,
    mut prompts: tokio::sync::broadcast::Receiver<String>,
    prompt_tx: tokio::sync::mpsc::Sender<ChannelRenderEvent>,
    hitl: &ChannelHumanLoopProvider,
    expected: Option<crate::hitl::HitlRequestScope>,
) -> F::Output {
    tokio::pin!(drive);
    let mut prompt_open = true;
    let mut renderer_available = true;
    loop {
        tokio::select! {
            result = &mut drive => return result,
            prompt = prompts.recv(), if prompt_open => match prompt {
                Ok(_) if !renderer_available => {
                    // Continue observing this same drive's later requests.
                    // They must withdraw IM immediately rather than enter an
                    // unobserved FIFO until their deadline. A later turn owns
                    // a fresh renderer and starts with normal availability.
                    hitl.reject_all("Original IM prompt observer is unavailable").await;
                }
                Ok(prompt) => {
                    let event = match hitl.prompt_guard(&prompt,expected.as_ref()) {
                        Some(guard) => ChannelRenderEvent::HitlPrompt { prompt, guard },
                        None => continue,
                    };
                    tokio::select! {
                        result = &mut drive => return result,
                        delivered = prompt_tx.send(event) => {
                            if delivered.is_err() {
                                // Withdraw only current IM deliveries. A later
                                // turn gets its own renderer on this same session.
                                hitl.reject_all("Original IM prompt observer is unavailable").await;
                                renderer_available = false;
                            }
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "channel prompt observation lagged; current IM requests withdrawn");
                    hitl.reject_all("Original IM prompt observation lagged").await;
                    renderer_available = false;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    hitl.reject_all("Original IM prompt observation closed").await;
                    prompt_open = false;
                }
            }
        }
    }
}

#[cfg(all(test, feature = "channels"))]
pub(super) async fn drive_with_channel_prompts<F: std::future::Future>(
    drive: F,
    prompts: tokio::sync::broadcast::Receiver<String>,
    tx: tokio::sync::mpsc::Sender<ChannelRenderEvent>,
    hitl: &ChannelHumanLoopProvider,
) -> F::Output {
    drive_with_scoped_channel_prompts(drive, prompts, tx, hitl, None).await
}

#[cfg(feature = "channels")]
pub(super) fn publish_channel_turn_status(
    sink: &dyn crate::chat_driver::ChatSink,
    outcome: &crate::chat_driver::TurnOutcome,
) {
    // 只有原前台执行和输入结算成功后才能确认聊天正文。手机投递独立收尾。
    if !sink.on_event(crate::chat_driver::ChatDriverEvent::TurnStatus {
        status: outcome.status().to_owned(),
    }) {
        tracing::error!(
            status = outcome.status(),
            "failed to publish settled IM turn to chat history"
        );
    }
}

#[cfg(feature = "channels")]
pub(super) async fn settle_channel_turn_after_input_observers(
    lease: crate::foreground_turn::ForegroundTurnLease,
    outcome: crate::chat_driver::TurnOutcome,
) -> Result<crate::chat_driver::TurnOutcome, String> {
    lease
        .settle_after_observers(outcome)
        .await
        .map(|settlement| settlement.outcome)
        .map_err(|error| error.to_string())
}

#[cfg(feature = "channels")]
pub(super) fn channel_live_terminal_projector(
    service: crate::conversation_input::ConversationInputService,
    attempt: crate::conversation_input::ConversationInputAttempt,
    observed_phase: Arc<
        std::sync::Mutex<Option<crate::conversation_input::ConversationInputPhase>>,
    >,
) -> crate::foreground_turn::ForegroundTerminalProjector {
    use crate::conversation_input::ConversationInputPhase;

    Arc::new(move |outcome| {
        let service = service.clone();
        let attempt = attempt.clone();
        let phase = observed_phase
            .lock()
            .map(|phase| *phase)
            .map_err(|_| "channel live input phase is unavailable".to_string());
        Box::pin(async move {
            let phase = phase?;
            match phase {
                Some(
                    ConversationInputPhase::Drained
                    | ConversationInputPhase::TurnSettled
                    | ConversationInputPhase::RecoveryRequired,
                ) => service
                    .settle_attempt(&attempt, &outcome)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
                None if attempt.observation.failed() => service
                    .settle_attempt(&attempt, &outcome)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
                _ => Ok(()),
            }
        })
    })
}

#[cfg(all(feature = "channels", test))]
pub(super) async fn project_channel_committed_events(
    log: &crate::chat_event_log::ChatEventLog,
    identity: &crate::conversation_input::ConversationInputIdentity,
    render_tx: &tokio::sync::mpsc::Sender<ChannelRenderEvent>,
    cursor: &std::sync::Mutex<u64>,
) -> Result<(), String> {
    let after_cursor = *cursor
        .lock()
        .map_err(|_| "channel input lifecycle cursor is unavailable".to_string())?;
    let replay = log
        .replay(
            &identity.address.workspace_id,
            Some(&identity.address.conversation_id),
            &identity.input_id,
            after_cursor,
        )
        .map_err(|error| error.to_string())?;
    if replay.truncated {
        return Err(format!(
            "channel committed-event replay for {} was truncated after cursor {}",
            identity.input_id, after_cursor
        ));
    }
    for envelope in replay.events {
        let sequence = envelope.sequence;
        if matches!(
            &envelope.payload,
            crate::chat_driver::ChatDriverEvent::InputLifecycle(_)
        ) {
            render_tx
                .send(ChannelRenderEvent::Driver(envelope.payload))
                .await
                .map_err(|_| "channel committed-event renderer is closed".to_string())?;
        }
        *cursor
            .lock()
            .map_err(|_| "channel input lifecycle cursor is unavailable".to_string())? = sequence;
    }
    Ok(())
}

#[cfg(feature = "channels")]
pub(super) fn channel_render_event_stream(
    driver_rx: tokio::sync::mpsc::Receiver<ChannelRenderEvent>,
    prompt_rx: tokio::sync::broadcast::Receiver<String>,
    terminal_rx: tokio::sync::oneshot::Receiver<
        Result<crate::chat_driver::TurnOutcome, crate::chat_driver::ChatTurnError>,
    >,
    stream_drop_guard: ChannelStreamDropGuard,
) -> futures::stream::BoxStream<'static, echo_agent::error::Result<ChannelRenderEvent>> {
    channel_render_event_stream_with_scope(
        driver_rx,
        prompt_rx,
        terminal_rx,
        stream_drop_guard,
        None,
    )
}

#[cfg(feature = "channels")]
pub(super) fn channel_render_event_stream_with_scope(
    mut driver_rx: tokio::sync::mpsc::Receiver<ChannelRenderEvent>,
    mut prompt_rx: tokio::sync::broadcast::Receiver<String>,
    mut terminal_rx: tokio::sync::oneshot::Receiver<
        Result<crate::chat_driver::TurnOutcome, crate::chat_driver::ChatTurnError>,
    >,
    stream_drop_guard: ChannelStreamDropGuard,
    hitl: Option<(Arc<ChannelHumanLoopProvider>, crate::hitl::HitlRequestScope)>,
) -> futures::stream::BoxStream<'static, echo_agent::error::Result<ChannelRenderEvent>> {
    use futures::StreamExt;

    async_stream::stream! {
        let _stream_drop_guard = stream_drop_guard;
        let mut driver_open = true;
        let mut prompt_open = true;
        let mut terminal_open = true;
        let mut terminal_outcome = None;
        let mut source_origin=None;
        let mut compact_cursor = None;
        let mut source: Option<futures::stream::BoxStream<'static, echo_agent::error::Result<ChannelRenderEvent>>> = None;
        loop {
            tokio::select! {
                event = driver_rx.recv(), if driver_open => match event {
                    Some(ChannelRenderEvent::Source(stream)) => source = Some(stream),
                    Some(event) => yield Ok(event),
                    None => {
                        #[cfg(test)]
                        trace_channel_boundary("renderer.driver-eof");
                        driver_open = false;
                    },
                },
                event = async { match source.as_mut() {
                    Some(stream) => stream.next().await,
                    None => futures::future::pending().await,
                } }, if source.is_some() => match event {
                    Some(Ok(ChannelRenderEvent::Origin(origin))) => {source_origin=Some(origin.clone());yield Ok(ChannelRenderEvent::Origin(origin));}
                    Some(Ok(ChannelRenderEvent::CompactOutput(cursor, output))) => {
                        compact_cursor = Some(cursor);
                        yield Ok(ChannelRenderEvent::CompactOutput(cursor, output));
                    }
                    Some(event) => yield event,
                    None => source = None,
                },
                prompt = prompt_rx.recv(), if prompt_open => match prompt {
                    Ok(prompt) => {
                        if let Some((hitl,scope))=hitl.as_ref() {
                            if let Some(guard)=hitl.prompt_guard(&prompt,Some(scope)) { yield Ok(ChannelRenderEvent::HitlPrompt {prompt,guard}); }
                        } else { yield Ok(ChannelRenderEvent::Prompt(prompt)); }
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "channel HITL prompt receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        prompt_open = false;
                    }
                },
                terminal = &mut terminal_rx, if terminal_open => {
                    terminal_open = false;
                    let terminal_error = match terminal {
                        Ok(Ok(outcome)) => {
                            #[cfg(test)]
                            if std::env::var_os("EKO_WEIXIN_A2_PHASE").is_some() {
                                eprintln!("A2_OWNER_BOUNDARY:renderer.physical-terminal senders={} queued={}", driver_rx.sender_strong_count(), driver_rx.len());
                            }
                            terminal_outcome = Some(outcome);
                            None
                        },
                        Ok(Err(error)) => Some(error.into_react_error()),
                        Err(_) => Some(echo_agent::error::ReactError::Other(
                            "channel foreground owner ended without a physical terminal receipt".to_string(),
                        )),
                    };
                    if let Some(error) = terminal_error {
                        // 原sink已接受的有限前缀先按序呈现；未结算观察不能等仍存活owner的EOF。
                        // 固定len避免活sender持续补入把错误传播变成无界drain，不新增队列或预算。
                        let accepted_events = driver_rx.len();
                        for _ in 0..accepted_events {
                            match driver_rx.try_recv() {
                                Ok(ChannelRenderEvent::Source(stream)) => source=Some(stream),
                                Ok(event) => yield Ok(event),
                                Err(_) => break,
                            }
                        }
                        // The original Source has a finite published prefix; preserve it
                        // without waiting for a still-retained driver's watch to close.
                        if source_origin.is_none() && let Some(stream)=source.as_mut() {
                            match stream.next().await {
                                Some(Ok(ChannelRenderEvent::Origin(origin)))=>source_origin=Some(origin),
                                Some(Err(source_error))=>tracing::warn!(%source_error,"original IM source unavailable while observing terminal failure"),
                                _=>{},
                            }
                        }
                        drop(source.take());
                        if let Some(origin)=source_origin.take() {
                            let mut snapshot=journal_stream::snapshot_source(origin);
                            while let Some(event)=snapshot.next().await {yield event;}
                        }
                        yield Ok(ChannelRenderEvent::ObservationFailed(error));
                        break;
                    }
                }
            }
            // The single foreground owner spans every finite continuation turn.
            // Publish its terminal receipt only after the renderer channel has
            // closed, preserving all driver events and HITL prompts before Done.
            if !driver_open && source.is_none()
                && let Some(outcome) = terminal_outcome.take()
            {
                if let Some(origin) = source_origin.as_ref() {
                    let capture = origin.clone();
                    match crate::chat_event_log::channel_io(move || capture.uses_compact_im_output()).await {
                        Ok(Ok(true)) => {
                            let mut outputs =
                                journal_stream::compact_terminal_source(origin, compact_cursor);
                            while let Some(output) = outputs.next().await {
                                yield output;
                            }
                        }
                        Ok(Ok(false)) => {}
                        Ok(Err(error)) => {
                            yield Err(echo_agent::error::ReactError::Other(error.to_string()));
                            break;
                        }
                        Err(error) => {
                            yield Err(echo_agent::error::ReactError::Other(error));
                            break;
                        }
                    }
                }
                #[cfg(test)]
                trace_channel_boundary("renderer.return-terminal");
                yield Ok(ChannelRenderEvent::Terminal(outcome));
                break;
            }
        }
    }
    .boxed()
}

#[cfg(feature = "channels")]
pub(super) async fn channel_input_response_stream(
    receiver: input_pump::ChannelInputReplyReceiver,
    tool_executions: Arc<crate::tool_execution::ToolExecutionRepository>,
    service_cancel: Option<echo_agent::agent::CancellationToken>,
) -> futures::stream::BoxStream<
    'static,
    echo_agent::error::Result<echo_agent::channels::OutboundMessage>,
> {
    let correlation = receiver.correlation;
    let delivery_scope = receiver.delivery_scope;
    let events = channel_render_event_stream(
        receiver.render_rx,
        tokio::sync::broadcast::channel(1).1,
        receiver.terminal_rx,
        ChannelStreamDropGuard(echo_agent::agent::CancellationToken::new()),
    );
    let stream = aggregate_by_sentence_with_repository(
        events,
        correlation.channel_id,
        correlation.to,
        correlation.chat_type,
        tool_executions,
        service_cancel,
    )
    .await;
    delivery::observe_stream(stream, delivery_scope)
}

#[cfg(feature = "channels")]
pub(super) async fn drive_deferred_weixin_reply(
    deferred: input_pump::DeferredWeixinReply,
    tool_executions: Arc<crate::tool_execution::ToolExecutionRepository>,
) {
    drive_weixin_reply_stream(deferred, tool_executions, None).await;
}

#[cfg(feature = "channels")]
pub(super) async fn drive_weixin_reply_stream(
    deferred: input_pump::DeferredWeixinReply,
    tool_executions: Arc<crate::tool_execution::ToolExecutionRepository>,
    recovered: Option<
        futures::stream::BoxStream<
            'static,
            echo_agent::error::Result<echo_agent::channels::OutboundMessage>,
        >,
    >,
) {
    use echo_agent::channels::weixin::WeixinSendOutcome;
    use futures::StreamExt;
    #[cfg(test)]
    trace_channel_boundary("deferred-reply.enter");
    let input_pump::DeferredWeixinReply {
        scope,
        receiver,
        delivery,
        context,
        template,
        client_id_prefix,
    } = deferred;
    let mut stream = match recovered {
        Some(stream) => stream,
        None => {
            channel_input_response_stream(
                receiver,
                tool_executions,
                Some(scope.service_cancel.clone()),
            )
            .await
        }
    };
    let mut ordinal = 0_u64;
    let mut sending = true;
    while let Some(item) = stream.next().await {
        let output = match item {
            Ok(output) => output,
            Err(_) => {
                sending = false;
                tracing::warn!(
                    "Weixin response rendering failed; original driver is still being observed"
                );
                continue;
            }
        };
        if !sending {
            continue;
        }
        if output.channel_id != template.channel_id
            || output.to != template.to
            || output.chat_type != template.chat_type
        {
            sending = false;
            tracing::warn!("Weixin original response target mismatch; output was not sent");
            continue;
        }
        let Some(next) = ordinal.checked_add(1) else {
            sending = false;
            tracing::warn!("Weixin response ordinal exhausted; output was not sent");
            continue;
        };
        ordinal = next;
        // Clone the ORIGINAL fence, never reconstruct it from an output or hold
        // a delivery permit while queued. Only the same producer admits send.
        let mut message = template.clone();
        message.text = output.text;
        message.attachments = output.attachments;
        if output
            .reply_to
            .as_ref()
            .is_some_and(|reply| template.reply_to.as_ref() != Some(reply))
        {
            sending = false;
            tracing::warn!("Weixin original provider reply identity mismatch; output was not sent");
            continue;
        }
        message.reply_to = template.reply_to.clone();
        let client_id = output
            .send_observer
            .as_ref()
            .and_then(|observer| observer.delivery_key())
            .map(|key| format!("echo:{}", hex::encode(Sha256::digest(key.as_bytes()))))
            .unwrap_or_else(|| format!("{client_id_prefix}:{ordinal}"));
        if scope.service_cancel.is_cancelled() {
            sending = false;
            continue;
        }
        let (publication, control) = match scope
            .state
            .workspace_access()
            .channel_control_for_generation(
                &scope.address.workspace_id,
                &scope.binding.workspace_generation,
            )
            .await
        {
            Ok(guard) => guard,
            Err(_) => {
                sending = false;
                tracing::warn!("Weixin workspace generation changed before send");
                continue;
            }
        };
        let _workspace_io = control.runtime().workspace_io_receipt();
        drop(publication);
        if delivery
            .validate_message_context(
                &template.to,
                &scope.binding.provider_message_id,
                context.as_ref(),
            )
            .await
            .is_err()
        {
            sending = false;
            tracing::warn!("Original Weixin message association is no longer valid");
            continue;
        }
        if scope.service_cancel.is_cancelled() {
            sending = false;
            continue;
        }
        message.send_observer = output.send_observer.clone();
        match delivery
            .send_with_context(message, context.as_ref(), &client_id)
            .await
        {
            Ok(WeixinSendOutcome::NotSent { .. }) => {}
            Ok(WeixinSendOutcome::Accepted { client_id, .. }) => {
                // 只观察原发送future返回的业务回执；不拥有恢复/重试，也不证明手机收件。
                // 原始client_id、账号、context和正文均不进入日志，只保留可关联的摘要。
                tracing::info!(
                    target: "echo_agent_app_core::channel_runtime::weixin_reply_observation",
                    parent: None,
                    local_client_id_sha256 = %format!("{:x}", Sha256::digest(client_id.as_bytes())),
                    reply_ordinal = ordinal,
                    outcome = "accepted",
                    "Weixin original reply received its platform acknowledgement"
                );
            }
            Ok(WeixinSendOutcome::Rejected { .. }) => {
                sending = false;
                tracing::warn!(
                    "Weixin rejected the original response; remaining output will be drained"
                );
            }
            Ok(WeixinSendOutcome::Unknown { .. }) | Err(_) => {
                sending = false;
                tracing::warn!(
                    "Weixin original response outcome is uncertain; no automatic resend"
                );
            }
        }
    }
    #[cfg(test)]
    trace_channel_boundary("deferred-reply.stream-eof");
}

#[cfg(feature = "channels")]
pub(super) fn channel_human_loop_for_runtime(
    channel: &Arc<ChannelHumanLoopProvider>,
    factory: Option<&crate::hitl::ChannelGuiHitlFactorySlot>,
    runtime: &crate::state::ScopedChatRuntime,
) -> Arc<dyn echo_agent::human_loop::HumanLoopProvider> {
    let scoped = Arc::new(channel.journal_view(runtime.hitl_chat_events()));
    match factory {
        Some(factory) => Arc::new(
            crate::hitl::ChannelHumanLoopEntry::new(
                scoped.clone(),
                factory.clone(),
                scoped.entry_scope_resolver(),
            )
            .with_runtime(runtime.clone()),
        ),
        None => scoped,
    }
}

#[cfg(feature = "channels")]
impl ChannelInputPumpAdapter {
    pub(super) fn human_loop_for_runtime(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
    ) -> Arc<dyn echo_agent::human_loop::HumanLoopProvider> {
        channel_human_loop_for_runtime(&self.hitl, self.gui_hitl_factory.as_ref(), runtime)
    }
    pub(super) fn captured_runtime(&self) -> crate::state::ScopedChatRuntime {
        self.bound_control_runtime
            .clone()
            .unwrap_or_else(|| self.app_state.workspace_access().global_chat_runtime())
    }
    pub(super) async fn scope_for_address(
        &self,
        address: &crate::conversation_input::ConversationInputAddress,
    ) -> Result<ChannelInputScope, String> {
        let (scopes, _) = channel_input_scopes(&self.app_state, &self.captured_runtime()).await?;
        scopes
            .into_iter()
            .find(|scope| scope.workspace_id == address.workspace_id)
            .ok_or_else(|| "original channel input storage is unavailable".into())
    }
}

#[cfg(feature = "channels")]
impl ChannelPumpWiring {
    pub(super) fn adapter(
        &self,
        address: crate::conversation_input::ConversationInputAddress,
        agent_conversation_id: String,
        cache_id: String,
    ) -> Result<ChannelInputPumpAdapter, String> {
        let app_state = self
            .app_state
            .upgrade()
            .ok_or_else(|| "original channel app state unavailable".to_string())?;
        Ok(ChannelInputPumpAdapter {
            coordinator: self.coordinator.clone(),
            retirement: self.retirement.clone(),
            weixin_identity: self.weixin_identity.clone(),
            session_instance: self.session_instance.clone(),
            reply_slot: self.reply_slot.clone(),
            service_cancel: self.service_cancel.clone(),
            weixin_delivery: self.weixin_delivery.clone(),
            bound_control_runtime: self.bound_control_runtime.clone(),
            active_turns: Arc::clone(&self.active_turns),
            surface_id: self.surface_id.clone(),
            app_state,
            foreground_turns: self.foreground_turns.clone(),
            address,
            agent_conversation_id,
            cache_id,
            hitl: Arc::clone(&self.hitl),
            gui_hitl_factory: self.gui_hitl_factory.clone(),
        })
    }
}

#[cfg(feature = "channels")]
pub(super) async fn start_channel_input_pump_with(
    coordinator: &Arc<ChannelSessionCoordinator>,
    slot: Arc<
        input_pump::ChannelInputPumpSlot<crate::conversation_input::ConversationInputIdentity>,
    >,
    wiring: &ChannelPumpWiring,
    address: crate::conversation_input::ConversationInputAddress,
    agent_conversation_id: String,
    cache_id: String,
) -> Result<&'static str, String> {
    match slot.kick().map_err(|error| error.to_string())? {
        input_pump::ChannelInputPumpKick::Notified => Ok("notified"),
        input_pump::ChannelInputPumpKick::Started(owner) => {
            coordinator.start_input_pump_task(
                slot,
                owner,
                Arc::new(wiring.adapter(address, agent_conversation_id, cache_id)?),
            )?;
            Ok("started")
        }
    }
}

#[cfg(feature = "channels")]
pub(super) fn hand_weixin_steer_to_original_owner<T>(
    sender: tokio::sync::oneshot::Sender<T>,
    result: T,
) -> Result<ChannelLiveInputRoute, String> {
    sender
        .send(result)
        .map_err(|_| "The original steer supervisor no longer owns its receiver".to_string())?;
    Ok(ChannelLiveInputRoute::WeixinAcceptedPending)
}

#[cfg(feature = "channels")]
impl input_pump::ChannelInputPumpAdapter for ChannelInputPumpAdapter {
    type Identity = crate::conversation_input::ConversationInputIdentity;
    type Item = ChannelInputPumpItem;

    fn peek_next_identity(
        &self,
    ) -> futures::future::BoxFuture<'_, Result<Option<Self::Identity>, String>> {
        Box::pin(async move {
            if self.service_cancel.is_cancelled() {
                return Ok(None);
            }
            let runtime = self.captured_runtime();
            if self.surface_id.channel_id == "weixin" {
                let (bindings, _inventory_complete) =
                    channel_input_inventory(&self.app_state, &runtime, true).await?;
                let mut addresses = Vec::new();
                for (runtime, input) in bindings {
                    let Some(binding) = input.payload.channel_binding.as_ref() else {
                        continue;
                    };
                    let target = echo_agent::channels::weixin::encode_target(
                        &binding.account_id,
                        &binding.peer_id,
                    )
                    .map_err(|error| error.to_string())?;
                    if target == self.surface_id.sender_id
                        && self
                            .weixin_identity
                            .as_ref()
                            .is_some_and(|(account, generation)| {
                                account == &binding.account_id
                                    && generation == &binding.credential_generation
                            })
                        && !addresses
                            .iter()
                            .any(|(_, address)| address == &input.receipt.identity.address)
                    {
                        addresses.push((runtime, input.receipt.identity.address));
                    }
                }
                for (runtime, address) in addresses {
                    let frontier = runtime
                        .conversation_inputs()
                        .list(&address)
                        .await
                        .map_err(|error| error.to_string())?;
                    if frontier
                        .items
                        .iter()
                        .any(|input| input.receipt.blocks_replay())
                    {
                        // Unknown ownership blocks its original address, not
                        // independently proven DATA in a different workspace.
                        continue;
                    }
                    if let Some(input) = frontier.items.first() {
                        return Ok(Some(input.receipt.identity.clone()));
                    }
                }
                return Ok(None);
            }
            self.captured_runtime()
                .conversation_inputs()
                .list(&self.address)
                .await
                .map(|frontier| {
                    frontier
                        .items
                        .first()
                        .map(|item| item.receipt.identity.clone())
                })
                .map_err(|error| error.to_string())
        })
    }

    fn recover_unroutable<'a>(
        &'a self,
        identity: &'a Self::Identity,
    ) -> futures::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let original_runtime = self.scope_for_address(&identity.address).await?;
            if self.surface_id.channel_id == "weixin" {
                use crate::conversation_input::FrozenChannelContext;
                let restored = async {
                    if self.service_cancel.is_cancelled() {
                        return Err("channel service closed during route recovery".to_string());
                    }
                    let input = original_runtime
                        .chat_events()
                        .prove_unclaimed_channel_input(identity.clone())
                        .await
                        .map_err(|error| error.to_string())?;
                    let binding = input
                        .payload
                        .channel_binding
                        .as_ref()
                        .ok_or_else(|| "original channel DATA unavailable".to_string())?;
                    if !self
                        .weixin_identity
                        .as_ref()
                        .is_some_and(|(account, generation)| {
                            account == &binding.account_id
                                && generation == &binding.credential_generation
                        })
                    {
                        return Err(
                            "saved Weixin credential generation is no longer active".to_string()
                        );
                    }
                    let (_publication, _control) = self
                        .app_state
                        .workspace_access()
                        .channel_control_for_generation(
                            &identity.address.workspace_id,
                            &binding.workspace_generation,
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    let delivery = self
                        .weixin_delivery
                        .clone()
                        .ok_or_else(|| "original Weixin delivery unavailable".to_string())?;
                    let target = echo_agent::channels::weixin::encode_target(
                        &binding.account_id,
                        &binding.peer_id,
                    )
                    .map_err(|error| error.to_string())?;
                    let context = match &binding.context {
                        FrozenChannelContext::Absent => None,
                        FrozenChannelContext::Reference(reference) => Some(
                            echo_agent::channels::weixin::WeixinContextRef::from(reference.clone()),
                        ),
                    };
                    delivery
                        .validate_message_context(
                            &target,
                            &binding.provider_message_id,
                            context.as_ref(),
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    let instance = self
                        .session_instance
                        .as_ref()
                        .ok_or_else(|| "original channel incarnation unavailable".to_string())?;
                    if instance.channel_id() != "weixin"
                        || instance.conversation_id() != target
                        || instance.sender_id() != target
                    {
                        return Err("saved channel peer does not match the original incarnation"
                            .to_string());
                    }
                    let message = echo_agent::channels::InboundMessage::new(
                        "weixin",
                        target.clone(),
                        &target,
                        echo_agent::channels::ChatType::Direct,
                        input.payload.text,
                        binding.provider_message_id.clone(),
                    );
                    let template = instance.bind_outbound(
                        echo_agent::channels::OutboundMessage::new(
                            "weixin",
                            &target,
                            echo_agent::channels::ChatType::Direct,
                            String::new(),
                        )
                        .with_reply_to(binding.provider_message_id.clone()),
                    );
                    let (mut route, receiver) = input_pump::channel_input_reply_route(&message);
                    route.deferred_weixin = Some(input_pump::DeferredWeixinReply {
                        scope: input_pump::WeixinReplyScope {
                            recovered: true,
                            state: self.app_state.clone(),
                            address: identity.address.clone(),
                            binding: binding.clone(),
                            service_cancel: self.service_cancel.clone(),
                        },
                        receiver,
                        delivery,
                        context,
                        template,
                        client_id_prefix: format!("eko-input:{}", identity.input_id),
                    });
                    self.reply_slot
                        .as_ref()
                        .ok_or_else(|| "original route slot unavailable".to_string())?
                        .restore_reply(identity.clone(), route)
                        .map_err(|error| error.to_string())
                }
                .await;
                if let Err(error) = &restored {
                    if self.service_cancel.is_cancelled() {
                        return Ok(());
                    }
                    original_runtime
                        .chat_events()
                        .mark_channel_input_uncertain(identity.clone(), error.clone())
                        .await
                        .map_err(|error| error.to_string())?;
                    // The original durable RecoveryRequired fact resolved
                    // route recovery. Other independently safe addresses may
                    // proceed; no failure is converted into a successful run.
                    return Ok(());
                }
                return restored;
            }
            match original_runtime
                .conversation_inputs()
                .cancel(identity.clone())
                .await
            {
                Ok(_) => Ok(()),
                Err(error) => {
                    let frontier = original_runtime
                        .conversation_inputs()
                        .list(&self.address)
                        .await
                        .map_err(|list_error| list_error.to_string())?;
                    if frontier
                        .items
                        .first()
                        .is_none_or(|item| item.receipt.identity != *identity)
                    {
                        Ok(())
                    } else {
                        Err(error.to_string())
                    }
                }
            }
        })
    }

    fn claim_next<'a>(
        &'a self,
        expected_identity: &'a Self::Identity,
    ) -> futures::future::BoxFuture<'a, Result<Option<Self::Item>, String>> {
        Box::pin(async move {
            let captured_runtime = self.scope_for_address(&expected_identity.address).await?;
            let frontier = captured_runtime
                .conversation_inputs()
                .list(&expected_identity.address)
                .await
                .map_err(|error| error.to_string())?;
            let Some(next) = frontier.items.first() else {
                return Ok(None);
            };
            if next.receipt.identity != *expected_identity {
                return Ok(None);
            }
            if self.service_cancel.is_cancelled() {
                return Ok(None);
            }
            let mut publication = None;
            let runtime = if let Some(binding) = next.payload.channel_binding.as_ref() {
                if binding.workspace_generation != captured_runtime.workspace_generation {
                    return Err(
                        "saved channel workspace generation differs from original storage scope"
                            .into(),
                    );
                }
                if !self
                    .weixin_identity
                    .as_ref()
                    .is_some_and(|(account, generation)| {
                        account == &binding.account_id
                            && generation == &binding.credential_generation
                    })
                {
                    return Err(
                        "saved Weixin credential generation is no longer active".to_string()
                    );
                }
                let (guard, control) = self
                    .app_state
                    .workspace_access()
                    .channel_control_for_generation(
                        &expected_identity.address.workspace_id,
                        &binding.workspace_generation,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                publication = Some(guard);
                let delivery = self
                    .weixin_delivery
                    .as_ref()
                    .ok_or_else(|| "original Weixin sender unavailable".to_string())?;
                let context = match &binding.context {
                    crate::conversation_input::FrozenChannelContext::Absent => None,
                    crate::conversation_input::FrozenChannelContext::Reference(reference) => Some(
                        echo_agent::channels::weixin::WeixinContextRef::from(reference.clone()),
                    ),
                };
                let target = echo_agent::channels::weixin::encode_target(
                    &binding.account_id,
                    &binding.peer_id,
                )
                .map_err(|error| error.to_string())?;
                delivery
                    .validate_message_context(
                        &target,
                        &binding.provider_message_id,
                        context.as_ref(),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                // The registry generation token was checked by this original
                // control acquisition. Host I/O generation has a different
                // representation and must not be compared to the opaque token.
                control.runtime().clone()
            } else {
                self.captured_runtime()
            };
            if runtime.execution_scope().workspace_id() != expected_identity.address.workspace_id {
                return Err("channel input workspace changed before claim".to_string());
            }
            // Use the SAME original retirement gate before acquiring this
            // input's foreground lease; never wait for it in short admission.
            drop(publication.take());
            // One original pump may await actual foreground capacity. Short
            // ingress calls never park here and no input-specific task exists.
            for active in self
                .foreground_turns
                .snapshots_for_workspace(&expected_identity.address.workspace_id)
                .map_err(|error| error.to_string())?
                .into_iter()
                .filter(|active| {
                    active.conversation_id == expected_identity.address.conversation_id
                })
            {
                let waiter = match self.foreground_turns.settlement_waiter_scoped(
                    &active.workspace_id,
                    active.surface,
                    &active.conversation_id,
                    &active.root_turn_id,
                ) {
                    Ok(waiter) => waiter,
                    Err(
                        ForegroundTurnError::NoActiveTurn { .. }
                        | ForegroundTurnError::TurnMismatch { .. },
                    ) => continue,
                    Err(error) => return Err(error.to_string()),
                };
                tokio::select! {
                    biased;
                    _ = self.service_cancel.cancelled() => return Ok(None),
                    result = waiter.wait() => { result.map_err(|error| error.to_string())?; }
                }
            }
            let incarnation = self
                .session_instance
                .as_ref()
                .map(|instance| instance.incarnation_id());
            let (agent_conversation_id, cache_id) = match incarnation.as_deref() {
                Some(incarnation) => (
                    AppChannelMessageHandler::agent_conversation_id(
                        &expected_identity.address.conversation_id,
                        incarnation,
                    ),
                    AppChannelMessageHandler::cache_user_id(
                        &expected_identity.address.conversation_id,
                        incarnation,
                    ),
                ),
                None => (self.agent_conversation_id.clone(), self.cache_id.clone()),
            };
            if let Some(retirement) = self.retirement.as_ref() {
                retirement
                    .settle_pending_retirement_for_runtime(
                        &runtime,
                        &expected_identity.address.conversation_id,
                        &agent_conversation_id,
                        &self.surface_id,
                        false,
                    )
                    .await?;
                retirement.record_runtime_owner(
                    &runtime,
                    &expected_identity.address.conversation_id,
                    &agent_conversation_id,
                    incarnation.as_deref().unwrap_or_default(),
                );
            }
            if let Some(binding) = next.payload.channel_binding.as_ref() {
                let (guard, _) = self
                    .app_state
                    .workspace_access()
                    .channel_control_for_generation(
                        &expected_identity.address.workspace_id,
                        &binding.workspace_generation,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                publication = Some(guard);
            }
            let recovered_channel = if next.payload.channel_binding.is_some() {
                match self.reply_slot.as_ref() {
                    Some(slot) => slot
                        .requires_channel_recovery_proof(expected_identity)
                        .map_err(|error| error.to_string())?,
                    None => true,
                }
            } else {
                false
            };
            let turn_id = format!("channel-input-turn:{}", expected_identity.input_id);
            let lease = match runtime
                .begin_turn(
                    &self.foreground_turns,
                    ForegroundTurnSurface::Channel,
                    &expected_identity.address.conversation_id,
                    turn_id.clone(),
                )
                .await
            {
                Ok(lease) => lease,
                Err(crate::conversation_deletion::ConversationDeletionError::Foreground(
                    ForegroundTurnError::Busy { .. },
                )) => {
                    return Err("channel foreground is busy; pump will retry".to_string());
                }
                Err(error) => return Err(error.to_string()),
            };
            if let Err(error) = publish_channel_active_turn(
                &self.active_turns,
                &self.surface_id,
                &expected_identity.address.conversation_id,
                &agent_conversation_id,
                &runtime,
                &turn_id,
            ) {
                settle_channel_turn_after_input_observers(
                    lease,
                    crate::chat_driver::TurnOutcome::Cancelled,
                )
                .await
                .map_err(|settle| format!("{error}; foreground settlement failed: {settle}"))?;
                return Err(error);
            }
            lease.retain(ChannelActiveTurnOwner::new(
                self.active_turns.clone(),
                self.surface_id.clone(),
                turn_id.clone(),
            ));
            let projection = match runtime
                .chat_events()
                .start_selected_conversation_input_checked(
                    expected_identity.clone(),
                    frontier.queue_revision,
                    turn_id,
                    recovered_channel,
                    Some(self.service_cancel.clone()),
                )
                .await
            {
                Ok(projection) => projection,
                Err(error) => {
                    settle_channel_turn_after_input_observers(
                        lease,
                        crate::chat_driver::TurnOutcome::Cancelled,
                    )
                    .await
                    .map_err(|settle| format!("{error}; foreground settlement failed: {settle}"))?;
                    return Err(error.to_string());
                }
            };
            let attempt = match channel_input_attempt(&projection) {
                Ok(attempt) => attempt,
                Err(error) => {
                    let failure = crate::chat_driver::TurnOutcome::Failed(
                        echo_agent::error::AgentFailure::message(
                            "conversation_input",
                            error.clone(),
                        ),
                    );
                    if let Err(settle_error) = lease.settle_after_observers(failure).await {
                        return Err(format!(
                            "{error}; malformed claim settlement failed: {settle_error}"
                        ));
                    }
                    return Err(error);
                }
            };
            drop(publication);
            Ok(Some(ChannelInputPumpItem {
                agent_conversation_id,
                cache_id,
                projection,
                attempt,
                runtime,
                lease: std::sync::Mutex::new(Some(lease)),
            }))
        })
    }

    fn identity<'a>(&self, item: &'a Self::Item) -> &'a Self::Identity {
        &item.attempt.identity
    }

    fn execute_claimed<'a>(
        &'a self,
        item: &'a Self::Item,
        reply: input_pump::ChannelInputReplyRoute,
    ) -> futures::future::BoxFuture<'a, Result<(), input_pump::ChannelInputExecutionError>> {
        Box::pin(async move {
            let cancel = match item.lease.lock() {
                Ok(lease) => match lease.as_ref() {
                    Some(lease) => lease.cancellation_token(),
                    None => {
                        return Err(input_pump::ChannelInputExecutionError::before_driver(
                            "channel input lease was already consumed",
                            reply,
                        ));
                    }
                },
                Err(_) => {
                    return Err(input_pump::ChannelInputExecutionError::before_driver(
                        "channel input lease is unavailable",
                        reply,
                    ));
                }
            };
            let _effect_publication =
                if let Some(binding) = item.projection.payload.channel_binding.as_ref() {
                    match self
                        .app_state
                        .workspace_access()
                        .channel_control_for_generation(
                            &item.attempt.identity.address.workspace_id,
                            &binding.workspace_generation,
                        )
                        .await
                    {
                        Ok((publication, _)) => Some(publication),
                        Err(error) => {
                            return Err(input_pump::ChannelInputExecutionError::before_driver(
                                error.to_string(),
                                reply,
                            ));
                        }
                    }
                } else {
                    None
                };
            if self.service_cancel.is_cancelled() {
                return Err(input_pump::ChannelInputExecutionError::before_driver(
                    "channel service closed before effect",
                    reply,
                ));
            }
            let intent = item
                .projection
                .payload
                .channel_binding
                .as_ref()
                .map(|binding| binding.execution.clone())
                .unwrap_or(crate::conversation_input::ChannelExecutionIntent::Chat);
            let resume_control = if matches!(
                &intent,
                crate::conversation_input::ChannelExecutionIntent::Resume { .. }
            ) {
                let root = format!("weixin-resume:{}", item.attempt.identity.input_id);
                let admission = item.runtime.chat_events().claim_weixin_control(
                    &item.attempt.identity.address.workspace_id,
                    &item.attempt.identity.address.conversation_id,
                    &root,
                    &item.projection.payload.payload_sha256,
                );
                match admission {
                    Ok(crate::chat_event_log::WeixinControlAdmission::Execute(lease)) => {
                        let (observer, receiver) = ControlEffectObserver::new(*lease);
                        drop(receiver);
                        Some(observer)
                    }
                    Ok(_) => {
                        return Err(input_pump::ChannelInputExecutionError::before_driver(
                            "original resume control cannot be claimed again",
                            reply,
                        ));
                    }
                    Err(error) => {
                        return Err(input_pump::ChannelInputExecutionError::before_driver(
                            error.to_string(),
                            reply,
                        ));
                    }
                }
            } else {
                None
            };
            let Some(pool) = item.runtime.pool() else {
                return Err(input_pump::ChannelInputExecutionError::before_driver(
                    "channel input runtime has no AgentPool",
                    reply,
                ));
            };
            // 所有输入与恢复均由原共享conversation driver准备本次范围。
            let prepare_in_driver = true;
            let admission = if prepare_in_driver {
                pool.acquire_for_turn(&item.agent_conversation_id).await
            } else {
                pool.acquire(&item.agent_conversation_id).await
            };
            let execution = match admission {
                Ok(execution) => execution,
                Err(error) => {
                    return Err(input_pump::ChannelInputExecutionError::before_driver(
                        error.to_string(),
                        reply,
                    ));
                }
            };
            let agent = execution.agent();
            let operation_hitl = self.human_loop_for_runtime(&item.runtime);
            configure_channel_agent(&agent, &item.cache_id, &operation_hitl, &item.runtime).await;
            let flow = match self
                .app_state
                .session
                .product_data_io
                .begin_owned_flow("prepare pumped channel input")
            {
                Ok(flow) => flow,
                Err(error) => {
                    return Err(input_pump::ChannelInputExecutionError::before_driver(
                        error.to_string(),
                        reply,
                    ));
                }
            };
            let turn = match prepare_channel_turn(
                ChannelTurnPreparation {
                    attachments: item.projection.payload.attachments.clone(),
                    uploads_dir: item.runtime.uploads_dir(),
                    user_input_spill_dir: item.runtime.user_input_spill_dir(),
                    text: channel_input_effective_text(&item.projection.payload),
                    conversation_id: item.attempt.identity.address.conversation_id.clone(),
                    turn_id: item.attempt.turn_id.clone(),
                    runtime_authored: item
                        .projection
                        .payload
                        .channel_binding
                        .as_ref()
                        .is_some_and(|binding| {
                            matches!(
                                &binding.execution,
                                crate::conversation_input::ChannelExecutionIntent::Resume { .. }
                            )
                        }),
                    workspace_io_receipt: item.runtime.workspace_io_receipt(),
                },
                &flow,
            )
            .await
            {
                Ok(turn) => {
                    flow.settle(None);
                    turn
                }
                Err(error) => {
                    flow.settle(Some(error.clone()));
                    return Err(input_pump::ChannelInputExecutionError::before_driver(
                        error, reply,
                    ));
                }
            };
            let mut reply = reply;
            *reply
                .delivery_scope
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(delivery::DeliveryScope {
                origin: Arc::new(std::sync::OnceLock::new()),
                workspace_io: item.runtime.workspace_io_receipt(),
                log: item.runtime.chat_events(),
                workspace: item.attempt.identity.address.workspace_id.clone(),
                conversation: item.attempt.identity.address.conversation_id.clone(),
                root: item.attempt.turn_id.clone(),
                owner: Some(delivery::original_service(
                    self.coordinator.clone(),
                    self.reply_slot
                        .as_ref()
                        .map(Arc::downgrade)
                        .unwrap_or_default(),
                    item.attempt.turn_id.clone(),
                )),
                service_cancel: self.service_cancel.clone(),
            });
            if let Some(scope) = reply
                .delivery_scope
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
            {
                scope.register().map_err(|error| {
                    input_pump::ChannelInputExecutionError::from_driver_error(error.into())
                })?;
            }
            let deferred_weixin = reply.deferred_weixin.take();
            let prompt_tx = reply.render_tx.clone();
            let prompts = self.hitl.subscribe_prompts();
            let (inner_sink, source_origin) = journal_stream::ChannelJournalSink::attach(
                reply.render_tx,
                item.runtime.chat_events(),
                &item.attempt.identity.address.workspace_id,
                Some(&item.attempt.identity.address.conversation_id),
                &item.attempt.turn_id,
                Some(item.attempt.identity.clone()),
                self.session_instance
                    .as_ref()
                    .map(|instance| instance.incarnation_id().to_string()),
            )
            .await
            .map_err(|error| {
                input_pump::ChannelInputExecutionError::from_driver_error(error.into())
            })?;
            if let Some(scope) = reply
                .delivery_scope
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
            {
                let _ = scope.origin.set(source_origin);
            }
            let terminal_tx = reply.terminal_tx;
            let sink = crate::chat_event_log::bind_scoped_surface_chat_sink(
                crate::chat_event_log::ChatSurface::Channel,
                inner_sink,
                &item.runtime,
                Some(item.attempt.identity.address.conversation_id.clone()),
                item.attempt.turn_id.clone(),
            )
            .map_err(|error| {
                input_pump::ChannelInputExecutionError::from_driver_error(error.to_string().into())
            })?;
            let driver_cancel = cancel.clone();
            let notification_source =
                item.projection
                    .payload
                    .channel_binding
                    .as_ref()
                    .map(|binding| crate::chat_resources::ChannelNotificationSource {
                        channel: binding.channel_id.clone(),
                        account_id: binding.account_id.clone(),
                        credential_generation: binding.credential_generation.clone(),
                        peer_id: binding.peer_id.clone(),
                        group: false,
                        workspace_id: item.runtime.execution_scope().workspace_id().to_owned(),
                    })
                    .or_else(|| {
                        reply.notification_source.map(|s| *s).filter(|s| {
                            s.workspace_id == item.runtime.execution_scope().workspace_id()
                        })
                    });
            let resources = Arc::new(crate::chat_resources::ChatResources {
                notification_source,
                execution_scope: item.runtime.execution_scope().clone(),
                workspace_io_receipt: Some(item.runtime.workspace_io_receipt()),
                pool: Some(pool),
                store: item.runtime.task_runtime(),
                sink: sink.clone(),
                webhook_emitter: None,
                conv_id: Some(item.attempt.identity.address.conversation_id.clone()),
                root_message_id: item.attempt.turn_id.clone(),
                attachments: turn.inline_attachment_refs(),
                cancel,
                review_integration: item.runtime.review_integration(),
                memory_generation: None,
                human_loop_provider: Some(operation_hitl),
            });
            let observer_service = item.runtime.conversation_inputs();
            let observer_attempt = item.attempt.clone();
            let observed_resume_control = resume_control.clone();
            let observer: crate::chat_driver::InputReceiptObserver = Arc::new(move |receipt| {
                let service = observer_service.clone();
                let observed_control = observed_resume_control.clone();
                let attempt = observer_attempt.clone();
                Box::pin(async move {
                    // This callback is invoked by the original driver AFTER
                    // its exact RunTurn claim and Domain preparation, before
                    // rendering. It supplies admission truth, not Goal outcome.
                    if let Some(control) = observed_control {
                        control.report(ControlEffectOutcome::Applied).await;
                    }
                    service
                        .observe_turn_input_through_drain(attempt, receipt)
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                })
            });
            let terminal_service = item.runtime.conversation_inputs();
            let terminal_attempt = item.attempt.clone();
            let durable_terminal = move |outcome| {
                let service = terminal_service.clone();
                let attempt = terminal_attempt.clone();
                async move {
                    service
                        .settle_attempt(&attempt, &outcome)
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(())
                }
            };
            // 先将原执行 future 放到堆上，再交给提示、取消与回复的组合 future。
            // 内联副本会放大 execute_claimed 的 poll 栈帧，耗尽正常线程栈；
            // 下方仍由同一所有者轮询并结算该操作。
            let drive = Box::pin(async move {
                // 准备投影和登记原回复消费者全部成功、开始轮询真实driver后才移交。
                // 未poll的future被丢弃时，原item仍持lease，generic恢复可保存准确失败。
                let lease = match item.lease.lock() {
                    Ok(mut lease) => match lease.take() {
                        Some(lease) => lease,
                        None => {
                            return Err(crate::chat_driver::ChatTurnError::from(
                                "channel input lease was already consumed".to_string(),
                            ));
                        }
                    },
                    Err(_) => {
                        return Err(crate::chat_driver::ChatTurnError::from(
                            "channel input lease is unavailable".to_string(),
                        ));
                    }
                };
                let target_run_id = match &intent {
                    crate::conversation_input::ChannelExecutionIntent::Chat => {
                        crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(
                            &item.attempt.turn_id,
                        )
                    }
                    crate::conversation_input::ChannelExecutionIntent::Resume {
                        expected, ..
                    } => expected.run_id.clone(),
                };
                let input_source = match self
                    .app_state
                    .conversations()
                    .bind_user_input_target(
                        &item.runtime,
                        crate::conversation_input::ConversationInputSource::Channel,
                        &item.projection,
                        &target_run_id,
                        &item.attempt.turn_id,
                    )
                    .await
                {
                    Ok(input) => input,
                    Err(error) => {
                        let service = item.runtime.conversation_inputs();
                        let admission_error = service
                            .recovery_required(item.attempt.clone(), error.clone())
                            .await
                            .err();
                        if let Some(control) = resume_control.as_ref() {
                            control
                                .report(ControlEffectOutcome::Unknown {
                                    reason: error.clone(),
                                })
                                .await;
                        }
                        drop(_effect_publication);
                        let detail = admission_error
                            .map_or(error.clone(), |failure| format!("{error}; {failure}"));
                        return lease
                            .settle_after(
                                crate::chat_driver::TurnOutcome::Failed(
                                    echo_agent::error::AgentFailure::message(
                                        "input_admission",
                                        detail,
                                    ),
                                ),
                                durable_terminal,
                            )
                            .await
                            .map(|settled| settled.outcome)
                            .map_err(|error| {
                                crate::chat_driver::ChatTurnError::from(error.to_string())
                            });
                    }
                };
                let result = match intent {
                    crate::conversation_input::ChannelExecutionIntent::Chat => {
                        let binding = item.projection.payload.domain_plugin.clone().map(|plugin| {
                            use crate::tasks::task_runtime::{
                                RunTurnBinding, RunTurnOrigin, TurnVisibility,
                            };
                            RunTurnBinding {
                                domain_plugin: Some(plugin),
                                run_id: None,
                                turn_id: item.attempt.turn_id.clone(),
                                root_message_id: item.attempt.turn_id.clone(),
                                origin: RunTurnOrigin::User,
                                transcript_visibility: TurnVisibility::Visible,
                                expected_resume: None,
                            }
                        });
                        let held_execution = Arc::new(std::sync::Mutex::new(Some(execution)));
                        lease.retain_execution(held_execution.clone());
                        drop(_effect_publication);
                        crate::chat_driver::with_foreground_pool_execution(
                            Arc::downgrade(&held_execution),
                            Box::pin(
                                crate::foreground_turn::drive_foreground_chat_with_source_ingress(
                                    lease,
                                    &agent,
                                    &turn,
                                    resources,
                                    binding,
                                    Some(input_source),
                                    observer,
                                    durable_terminal,
                                ),
                            ),
                        )
                        .await
                    }
                    crate::conversation_input::ChannelExecutionIntent::Resume {
                        expected,
                        driver_continuation_enabled,
                    } => {
                        let binding = channel_resume_dispatch(
                            expected,
                            driver_continuation_enabled,
                            &item.attempt.turn_id,
                        );

                        let held_execution = Arc::new(std::sync::Mutex::new(Some(execution)));
                        lease.retain_execution(held_execution.clone());
                        drop(_effect_publication);
                        crate::chat_driver::with_foreground_pool_execution(
                            Arc::downgrade(&held_execution),
                            Box::pin(
                                crate::foreground_turn::drive_foreground_chat_with_source_ingress(
                                    lease,
                                    &agent,
                                    &turn,
                                    resources,
                                    Some(binding),
                                    Some(input_source),
                                    observer,
                                    durable_terminal,
                                ),
                            ),
                        )
                        .await
                    }
                };
                if let Some(control) = resume_control {
                    control
                        .report(ControlEffectOutcome::Unknown {
                            reason:
                                "original resume driver did not confirm its launch/claim admission"
                                    .to_string(),
                        })
                        .await;
                }
                result
            });
            let original_driver = async {
                let driven = drive_with_scoped_channel_prompts(
                    drive,
                    prompts,
                    prompt_tx,
                    self.hitl.as_ref(),
                    Some(crate::hitl::HitlRequestScope {
                        workspace_id: Some(item.attempt.identity.address.workspace_id.clone()),
                        conversation_id: Some(
                            item.attempt.identity.address.conversation_id.clone(),
                        ),
                        root_turn_id: Some(item.attempt.turn_id.clone()),
                        ..Default::default()
                    }),
                );
                tokio::pin!(driven);
                let outcome = tokio::select! {
                    biased;
                    _ = self.service_cancel.cancelled() => {
                        driver_cancel.cancel();
                        driven.await
                    }
                    result = &mut driven => result,
                }
                .map_err(input_pump::ChannelInputExecutionError::from_driver_error)?;
                #[cfg(test)]
                trace_channel_boundary("driver.physical-terminal");
                publish_channel_turn_status(sink.as_ref(), &outcome);
                let _ = terminal_tx.send(Ok(outcome));
                Ok(())
            };
            if let Some(deferred) = deferred_weixin {
                if let Some(coordinator) = self.coordinator.upgrade() {
                    let tools = item.runtime.tool_executions();
                    let retained = self
                        .reply_slot
                        .as_ref()
                        .map(|slot| slot.retain_delivery_for(&item.attempt.turn_id));
                    coordinator
                        .input_pump_tasks
                        .lock()
                        .map_err(|_| {
                            input_pump::ChannelInputExecutionError::from_driver_error(
                                "IM service owner unavailable".to_string().into(),
                            )
                        })?
                        .tasks
                        .lock()
                        .map_err(|_| {
                            input_pump::ChannelInputExecutionError::from_driver_error(
                                "IM service task registry unavailable".to_string().into(),
                            )
                        })?
                        .spawn(async move {
                            let _retained = retained;
                            drive_deferred_weixin_reply(deferred, tools).await;
                            Ok(())
                        });
                    return original_driver.await;
                }
                // Neither side is spawned or detached. A failed send still
                // drains the renderer and observes the ORIGINAL driver terminal.
                let (result, ()) = futures::join!(
                    original_driver,
                    drive_deferred_weixin_reply(deferred, item.runtime.tool_executions())
                );
                #[cfg(test)]
                trace_channel_boundary("execute-claimed.return");
                result
            } else {
                original_driver.await
            }
        })
    }

    fn recover_claimed<'a>(
        &'a self,
        item: &'a Self::Item,
        reason: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let lease = item
                .lease
                .lock()
                .map_err(|_| "channel input lease is unavailable".to_string())?
                .take();
            let Some(lease) = lease else {
                return Err("channel input foreground terminal debt remains unresolved".to_string());
            };
            let service = item.runtime.conversation_inputs();
            let attempt = item.attempt.clone();
            let reason = reason.to_string();
            let bound_channel = item.projection.payload.channel_binding.is_some();
            lease
                .settle_after(
                    crate::chat_driver::TurnOutcome::Cancelled,
                    move |_outcome| {
                        let service = service.clone();
                        let attempt = attempt.clone();
                        let reason = reason.clone();
                        async move {
                            let receipt = if bound_channel {
                                service.recovery_required(attempt, reason).await
                            } else {
                                service.deferred(attempt, reason).await
                            };
                            receipt.map(|_| ()).map_err(|error| error.to_string())
                        }
                    },
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    }
}

impl AppChannelMessageHandler {
    pub(super) async fn start_input_pump(
        &self,
        address: crate::conversation_input::ConversationInputAddress,
        agent_conversation_id: String,
        cache_id: String,
    ) -> Result<(), String> {
        let wiring = self.pump_wiring()?;
        start_channel_input_pump_with(
            &self.session_coordinator,
            Arc::clone(&self.input_pump),
            &wiring,
            address,
            agent_conversation_id,
            cache_id,
        )
        .await
        .map(|_| ())
    }

    pub(super) fn pump_wiring(&self) -> Result<ChannelPumpWiring, String> {
        Ok(ChannelPumpWiring {
            retirement: Some(self.runtime_retirement_context()),
            weixin_identity: self.admission.weixin_identity.clone(),
            session_instance: Some(self.session_instance.clone()),
            reply_slot: Some(Arc::clone(&self.input_pump)),
            service_cancel: self
                .service_cancel
                .lock()
                .map_err(|_| "channel service owner unavailable".to_string())?
                .clone()
                .unwrap_or_default(),
            weixin_delivery: self.admission.weixin_delivery.clone(),
            bound_control_runtime: self
                .admission
                .bound_scope
                .as_ref()
                .map(|scope| scope.runtime.clone()),
            active_turns: Arc::clone(&self.active_turns),
            surface_id: ChannelSessionCoordinator::surface_id(&self.session_instance),
            coordinator: Arc::downgrade(&self.session_coordinator),
            app_state: Arc::downgrade(&self.admission.app_state),
            foreground_turns: self.admission.foreground_turns.clone(),
            hitl: Arc::clone(&self.hitl),
            gui_hitl_factory: self.admission.gui_hitl_factory.clone(),
        })
    }

    pub(super) fn human_loop_for_runtime(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
    ) -> Arc<dyn echo_agent::human_loop::HumanLoopProvider> {
        channel_human_loop_for_runtime(
            &self.hitl,
            self.admission.gui_hitl_factory.as_ref(),
            runtime,
        )
    }

    pub(super) async fn route_live_conversation_input(
        &self,
        active_surface_id: &ChannelSurfaceIdentity,
        conv: &str,
        agent_conv: &str,
        submitted: crate::conversation_input::ConversationInputReceipt,
        reply: input_pump::ChannelInputReplyRoute,
        release_weixin_after_handoff: bool,
    ) -> Result<ChannelLiveInputRoute, String> {
        use crate::conversation_input::ConversationInputPhase;

        let Some(active) = self
            .resolve_active_turn(active_surface_id, conv, agent_conv)
            .await?
        else {
            return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
        };
        let workspace_id = active.runtime.execution_scope().workspace_id().to_string();
        if submitted.identity.address.workspace_id != workspace_id {
            return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
        }
        let snapshots = self
            .admission
            .foreground_turns
            .snapshots_for_workspace(&workspace_id)
            .map_err(|error| error.to_string())?;
        let Some(snapshot) = channel_snapshot_for_conversation(snapshots, conv)? else {
            Self::clear_active_turn(&self.active_turns, active_surface_id, &active.turn_id);
            return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
        };
        if !channel_snapshot_matches_root(&snapshot, &active.turn_id) {
            Self::clear_active_turn(&self.active_turns, active_surface_id, &active.turn_id);
            return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
        }
        let active_agent_turn_id = channel_steer_target(&snapshot).to_string();
        let service = active.runtime.conversation_inputs();
        let frontier = service
            .list(&submitted.identity.address)
            .await
            .map_err(|error| error.to_string())?;
        if frontier
            .items
            .first()
            .is_none_or(|item| item.receipt.identity != submitted.identity)
        {
            return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
        }
        let projection = match service
            .dispatch_selected(
                submitted.identity.clone(),
                frontier.queue_revision,
                active_agent_turn_id.clone(),
            )
            .await
        {
            Ok(projection) => projection,
            Err(_) => return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply))),
        };
        let attempt = match channel_input_attempt(&projection) {
            Ok(attempt) => attempt,
            Err(error) => {
                let failure = crate::chat_driver::TurnOutcome::Failed(
                    echo_agent::error::AgentFailure::message("conversation_input", error.clone()),
                );
                let _ = reply
                    .render_tx
                    .send(ChannelRenderEvent::Prompt(format!(
                        "Channel input {} failed before delivery: {error}",
                        submitted.identity.input_id,
                    )))
                    .await;
                let _ = reply.terminal_tx.send(Ok(failure));
                return Ok(ChannelLiveInputRoute::Routed);
            }
        };
        let original_projection = projection.clone();
        let dispatched_input_id = projection.receipt.identity.input_id.clone();
        let steer_text = channel_input_effective_text(&projection.payload);
        let settlement_waiter = match self.admission.foreground_turns.settlement_waiter_scoped(
            &workspace_id,
            ForegroundTurnSurface::Channel,
            conv,
            &active.turn_id,
        ) {
            Ok(waiter) => waiter,
            Err(error) => {
                service
                    .deferred(attempt, error.to_string())
                    .await
                    .map_err(|settle| settle.to_string())?;
                return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
            }
        };
        let flow = match self
            .admission
            .app_state
            .session
            .product_data_io
            .begin_owned_flow("prepare active channel input")
        {
            Ok(flow) => flow,
            Err(error) => {
                service
                    .deferred(attempt, error.to_string())
                    .await
                    .map_err(|settle| settle.to_string())?;
                return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
            }
        };
        let turn = match prepare_channel_turn(
            ChannelTurnPreparation {
                attachments: projection.payload.attachments,
                uploads_dir: active.runtime.uploads_dir(),
                user_input_spill_dir: active.runtime.user_input_spill_dir(),
                text: steer_text.clone(),
                conversation_id: conv.to_string(),
                turn_id: active_agent_turn_id.clone(),
                runtime_authored: false,
                workspace_io_receipt: active.runtime.workspace_io_receipt(),
            },
            &flow,
        )
        .await
        {
            Ok(turn) => {
                flow.settle(None);
                turn
            }
            Err(error) => {
                flow.settle(Some(error.clone()));
                service
                    .deferred(attempt, error.clone())
                    .await
                    .map_err(|settle| settle.to_string())?;
                return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
            }
        };
        let Some(pool) = active.runtime.pool() else {
            service
                .deferred(attempt, "active workspace has no AgentPool".to_string())
                .await
                .map_err(|error| error.to_string())?;
            return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
        };
        let execution = match pool.lease_existing(&active.agent_conversation_id).await {
            Ok(Some(execution)) => execution,
            Ok(None) => {
                service
                    .deferred(attempt, "active channel Agent is unavailable".to_string())
                    .await
                    .map_err(|error| error.to_string())?;
                return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
            }
            Err(error) => {
                service
                    .deferred(attempt, error.to_string())
                    .await
                    .map_err(|settle| settle.to_string())?;
                return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
            }
        };
        let agent = execution.agent();
        let message = match turn.to_message() {
            Ok(message) => message,
            Err(error) => {
                drop(execution);
                service
                    .deferred(attempt, error.to_string())
                    .await
                    .map_err(|settle| settle.to_string())?;
                return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
            }
        };
        let (steer_tx, steer_rx) = tokio::sync::oneshot::channel();
        let (drain_tx, drain_rx) = tokio::sync::oneshot::channel();
        let observer_service = service.clone();
        let observer_attempt = attempt.clone();
        let observer_render_tx = reply.render_tx.clone();
        let observed_phase = Arc::new(std::sync::Mutex::new(None));
        let observer_phase = Arc::clone(&observed_phase);
        let pump_slot = Arc::clone(&self.input_pump);
        let pump_adapter = Arc::new(ChannelInputPumpAdapter {
            coordinator: Arc::downgrade(&self.session_coordinator),
            retirement: Some(self.runtime_retirement_context()),
            weixin_identity: self.admission.weixin_identity.clone(),
            session_instance: Some(self.session_instance.clone()),
            reply_slot: Some(self.input_pump.clone()),
            service_cancel: self
                .service_cancel
                .lock()
                .map_err(|_| "channel service owner unavailable".to_string())?
                .clone()
                .unwrap_or_default(),
            weixin_delivery: self.admission.weixin_delivery.clone(),
            bound_control_runtime: self
                .admission
                .bound_scope
                .as_ref()
                .map(|scope| scope.runtime.clone()),
            active_turns: self.active_turns.clone(),
            surface_id: ChannelSessionCoordinator::surface_id(&self.session_instance),
            app_state: Arc::clone(&self.admission.app_state),
            foreground_turns: self.admission.foreground_turns.clone(),
            address: submitted.identity.address.clone(),
            agent_conversation_id: agent_conv.to_string(),
            cache_id: Self::cache_user_id(conv, &self.session_instance.incarnation_id()),
            hitl: Arc::clone(&self.hitl),
            gui_hitl_factory: self.admission.gui_hitl_factory.clone(),
        });
        let terminal_projector = channel_live_terminal_projector(
            service.clone(),
            attempt.clone(),
            Arc::clone(&observed_phase),
        );
        let terminal_projector = if release_weixin_after_handoff {
            let original_projector = terminal_projector;
            let slot = pump_slot.clone();
            let adapter = pump_adapter.clone();
            let coordinator = self.session_coordinator.clone();
            let identity = submitted.identity.clone();
            let original_inputs = service.clone();
            Arc::new(move |outcome: crate::chat_driver::TurnOutcome| {
                let original = original_projector.clone();
                let slot = slot.clone();
                let adapter = adapter.clone();
                let coordinator = coordinator.clone();
                let identity = identity.clone();
                let original_inputs = original_inputs.clone();
                Box::pin(async move {
                    original(outcome).await?;
                    let replayable = original_inputs
                        .list(&identity.address)
                        .await
                        .map_err(|error| error.to_string())?
                        .items
                        .iter()
                        .find(|entry| entry.receipt.identity == identity)
                        .is_some_and(|entry| entry.receipt.is_dispatchable());
                    if !replayable {
                        slot.forget_reply(&identity)
                            .map_err(|error| error.to_string())?;
                    }
                    match slot.kick() {
                        Ok(input_pump::ChannelInputPumpKick::Started(owner)) => {
                            coordinator.start_input_pump_task(slot, owner, adapter)
                        }
                        Ok(input_pump::ChannelInputPumpKick::Notified)
                        | Err(input_pump::ChannelInputPumpError::ShuttingDown) => Ok(()),
                        Err(error) => Err(error.to_string()),
                    }
                }) as futures::future::BoxFuture<'static, Result<(), String>>
            }) as crate::foreground_turn::ForegroundTerminalProjector
        } else {
            terminal_projector
        };
        if let Err(error) = self
            .admission
            .foreground_turns
            .supervise_input_lifecycle_scoped(
                &workspace_id,
                ForegroundTurnSurface::Channel,
                conv,
                &active_agent_turn_id,
                async move {
                    let steer = match steer_rx.await {
                        Ok(steer) => steer,
                        Err(error) => {
                            observer_service
                                .recovery_required(
                                    observer_attempt,
                                    "Original tracked steer handoff ended without a result"
                                        .to_string(),
                                )
                                .await
                                .map_err(|persist| persist.to_string())?;
                            *observer_phase.lock().map_err(|_| {
                                "channel live input phase is unavailable".to_string()
                            })? = Some(ConversationInputPhase::RecoveryRequired);
                            return Err(error.to_string());
                        }
                    };
                    let observed = match observer_service
                        .observe_durable_steer_through_drain(observer_attempt, steer)
                        .await
                    {
                        Ok(observed) => observed,
                        Err(error) => {
                            *observer_phase.lock().map_err(|_| {
                                "channel live input phase is unavailable".to_string()
                            })? = Some(ConversationInputPhase::RecoveryRequired);
                            return Err(error.to_string());
                        }
                    };
                    *observer_phase
                        .lock()
                        .map_err(|_| "channel live input phase is unavailable".to_string())? =
                        Some(observed.phase);
                    let _ = observer_render_tx
                        .send(ChannelRenderEvent::Prompt(format!(
                            "Channel input {} is {}.",
                            dispatched_input_id,
                            channel_input_phase_label(observed.phase),
                        )))
                        .await;
                    let _ = drain_tx.send(observed);
                    Ok(())
                },
                terminal_projector,
            )
        {
            service
                .deferred(attempt, error.to_string())
                .await
                .map_err(|settle| settle.to_string())?;
            return Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)));
        }
        if release_weixin_after_handoff {
            match self
                .input_pump
                .register_reply(submitted.identity.clone(), reply)
            {
                Ok(()) | Err(input_pump::ChannelInputPumpError::ReplyAlreadyRegistered) => {}
                Err(error) => return Err(error.to_string()),
            }
            let steer = self
                .admission
                .app_state
                .conversations()
                .steer_user_input_for_active_turn(
                    &self.admission.foreground_turns,
                    crate::conversation_input::ConversationInputSource::Channel,
                    &original_projection,
                    &agent,
                    message,
                )
                .await;
            if matches!(&steer, Ok(Ok(_))) {
                let _ = self
                    .admission
                    .app_state
                    .conversations()
                    .record_user_steer_for_active_turn(
                        &workspace_id,
                        conv,
                        &active_agent_turn_id,
                        &steer_text,
                    )
                    .await;
            }
            drop(execution);
            // The existing supervisor now owns the exact result and records
            // MailboxAccepted/Drained/Deferred/RecoveryRequired later. Do not
            // wait for drain: the active root may be waiting for phone HITL.
            return hand_weixin_steer_to_original_owner(steer_tx, steer);
        }
        let steer = self
            .admission
            .app_state
            .conversations()
            .steer_user_input_for_active_turn(
                &self.admission.foreground_turns,
                crate::conversation_input::ConversationInputSource::Channel,
                &original_projection,
                &agent,
                message,
            )
            .await;
        if matches!(&steer, Ok(Ok(_)))
            && let Err(error) = self
                .admission
                .app_state
                .conversations()
                .record_user_steer_for_active_turn(
                    &workspace_id,
                    conv,
                    &active_agent_turn_id,
                    &steer_text,
                )
                .await
        {
            tracing::debug!(%error, "channel user steer was not bound to its TaskRun");
        }
        drop(execution);
        let _ = steer_tx.send(steer);
        let observed = drain_rx.await.map_err(|error| error.to_string())?;
        match observed.phase {
            ConversationInputPhase::Drained | ConversationInputPhase::TurnSettled => {
                self.session_coordinator.start_post_settlement_input_task(
                    settlement_waiter,
                    reply.terminal_tx,
                    pump_slot,
                    pump_adapter,
                )?;
                Ok(ChannelLiveInputRoute::Routed)
            }
            ConversationInputPhase::Deferred => {
                Ok(ChannelLiveInputRoute::PumpPending(Box::new(reply)))
            }
            ConversationInputPhase::RecoveryRequired => {
                let failure = crate::chat_driver::TurnOutcome::Failed(
                    echo_agent::error::AgentFailure::message(
                        "channel_input_recovery",
                        observed.reason.unwrap_or_else(|| {
                            "channel input requires explicit recovery".to_string()
                        }),
                    ),
                );
                let _ = reply.terminal_tx.send(Ok(failure));
                Ok(ChannelLiveInputRoute::Routed)
            }
            ConversationInputPhase::Cancelled => {
                let _ = reply
                    .terminal_tx
                    .send(Ok(crate::chat_driver::TurnOutcome::Cancelled));
                Ok(ChannelLiveInputRoute::Routed)
            }
            ConversationInputPhase::Persisted
            | ConversationInputPhase::AttemptStarted
            | ConversationInputPhase::MailboxAccepted => {
                service
                    .recovery_required(
                        attempt,
                        format!(
                            "tracked steer observer returned incomplete phase {}",
                            channel_input_phase_label(observed.phase)
                        ),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                let failure = crate::chat_driver::TurnOutcome::Failed(
                    echo_agent::error::AgentFailure::message(
                        "channel_input_recovery",
                        "channel input did not reach a safe replay boundary",
                    ),
                );
                let _ = reply.terminal_tx.send(Ok(failure));
                Ok(ChannelLiveInputRoute::Routed)
            }
        }
    }

    pub(super) fn dispatch_channel_chat_resume<'a>(
        &'a self,
        msg: echo_agent::channels::InboundMessage,
        control: Option<ControlEffectObserver>,
        identity: ChannelDispatchIdentity,
        resume_task_run: Option<(
            crate::tasks::task_runtime::TaskRunResumeIdentity,
            bool,
            Box<crate::state::ScopedChatRuntime>,
        )>,
        explicit_steer: bool,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<ChannelHandlerResponse<'a>>> {
        Box::pin(async move {
            let (conv, _incarnation_id, agent_conv, active_surface_id, cache_id) = identity;
            if msg.channel_id == "weixin"
                && msg
                    .text
                    .split_whitespace()
                    .next()
                    .is_some_and(|token| token.starts_with('/'))
                && !explicit_steer
                && resume_task_run.is_none()
            {
                report_channel_control(
                    &control,
                    ControlEffectOutcome::Rejected {
                        reason: "No supported control branch admitted this request".to_string(),
                    },
                )
                .await;
                return Ok(channel_immediate_response(
                    &msg,
                    "Unknown Weixin control command; no Agent input was admitted.",
                ));
            }

            if channel_resume_rejects_attachments(resume_task_run.is_some(), msg.attachments.len())
            {
                return Ok(channel_immediate_response(
                    &msg,
                    "TaskRun resume does not accept new attachments; send them in a separate turn.",
                ));
            }
            let retirement_runtime = match resume_task_run.as_ref() {
                Some((_, _, runtime)) => runtime.as_ref().clone(),
                None => match self.control_runtime().await {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        return Ok(channel_immediate_response(
                            &msg,
                            format!("Workspace runtime is unavailable: {error}"),
                        ));
                    }
                },
            };
            if resume_task_run.is_some()
                && let Err(error) = self
                    .settle_pending_retirement_for_runtime(
                        &retirement_runtime,
                        &conv,
                        &agent_conv,
                        &active_surface_id,
                    )
                    .await
            {
                return Ok(channel_immediate_response(&msg, error));
            }
            if resume_task_run.is_none() {
                let address = channel_input_address(
                    retirement_runtime.execution_scope().workspace_id(),
                    &conv,
                );
                let input_id = match crate::conversation_input::stable_scoped_input_id(
                    &address,
                    crate::conversation_input::ConversationInputSource::Channel,
                    &msg.message_id,
                ) {
                    Ok(input_id) => input_id,
                    Err(error) => {
                        return Ok(channel_immediate_response(
                            &msg,
                            format!("Unable to identify channel input: {error}"),
                        ));
                    }
                };
                let attachments = msg
                    .attachments
                    .iter()
                    .enumerate()
                    .map(|(index, attachment)| channel_attachment_data(index, attachment))
                    .collect::<Vec<_>>();
                let submitted = match retirement_runtime
                    .conversation_inputs()
                    .submit(address, input_id, msg.text.clone(), attachments)
                    .await
                {
                    Ok(receipt) => receipt,
                    Err(error) => {
                        return Ok(channel_immediate_response(
                            &msg,
                            format!("Unable to persist channel input: {error}"),
                        ));
                    }
                };
                if !submitted.is_dispatchable() {
                    return Ok(channel_immediate_response(
                        &msg,
                        "这条消息已接收，无需重复发送。",
                    ));
                }
                if let Err(error) = self
                    .settle_pending_retirement_for_runtime(
                        &retirement_runtime,
                        &conv,
                        &agent_conv,
                        &active_surface_id,
                    )
                    .await
                {
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Channel input remains persisted: {error}"),
                    ));
                }
                let (mut reply_route, reply_receiver) = input_pump::channel_input_reply_route(&msg);
                reply_route.notification_source =
                    Box::pin(self.notification_source(&msg, &retirement_runtime))
                        .await
                        .map(Box::new);
                if self.active_turn(&active_surface_id).is_some() {
                    match self
                        .route_live_conversation_input(
                            &active_surface_id,
                            &conv,
                            &agent_conv,
                            submitted.clone(),
                            reply_route,
                            false,
                        )
                        .await
                    {
                        Ok(ChannelLiveInputRoute::WeixinAcceptedPending) => {
                            return Err(echo_agent::error::ReactError::Other(
                                "Unexpected live input disposition".to_string(),
                            ));
                        }
                        Ok(ChannelLiveInputRoute::Routed) => {
                            return Ok(ChannelHandlerResponse::Stream(
                                channel_input_response_stream(
                                    reply_receiver,
                                    retirement_runtime.tool_executions(),
                                    None,
                                )
                                .await,
                            ));
                        }
                        Ok(ChannelLiveInputRoute::PumpPending(reply_route)) => {
                            if let Err(error) = self
                                .input_pump
                                .register_reply(submitted.identity.clone(), *reply_route)
                            {
                                return Ok(channel_immediate_response(
                                    &msg,
                                    format!(
                                        "Channel input is durable but its response route failed: {error}"
                                    ),
                                ));
                            }
                            if let Err(error) = self
                                .start_input_pump(
                                    submitted.identity.address.clone(),
                                    agent_conv.clone(),
                                    cache_id.clone(),
                                )
                                .await
                            {
                                return Ok(channel_immediate_response(
                                    &msg,
                                    format!(
                                        "Channel input is durable but its pump failed: {error}"
                                    ),
                                ));
                            }
                            return Ok(ChannelHandlerResponse::Stream(
                                channel_input_response_stream(
                                    reply_receiver,
                                    retirement_runtime.tool_executions(),
                                    None,
                                )
                                .await,
                            ));
                        }
                        Err(error) => {
                            return Ok(channel_immediate_response(
                                &msg,
                                format!("Unable to deliver durable channel input: {error}"),
                            ));
                        }
                    }
                } else {
                    if let Err(error) = self
                        .input_pump
                        .register_reply(submitted.identity.clone(), reply_route)
                    {
                        return Ok(channel_immediate_response(
                            &msg,
                            format!(
                                "Channel input is durable but its response route failed: {error}"
                            ),
                        ));
                    }
                    if let Err(error) = self
                        .start_input_pump(
                            submitted.identity.address.clone(),
                            agent_conv.clone(),
                            cache_id.clone(),
                        )
                        .await
                    {
                        return Ok(channel_immediate_response(
                            &msg,
                            format!("Channel input is durable but its pump failed: {error}"),
                        ));
                    }
                    return Ok(ChannelHandlerResponse::Stream(
                        channel_input_response_stream(
                            reply_receiver,
                            retirement_runtime.tool_executions(),
                            None,
                        )
                        .await,
                    ));
                }
            }
            let turn_id = uuid::Uuid::new_v4().to_string();
            let admission = match resume_task_run.as_ref() {
                Some((_, _, runtime)) => runtime
                    .begin_turn(
                        &self.admission.foreground_turns,
                        ForegroundTurnSurface::Channel,
                        &conv,
                        turn_id.clone(),
                    )
                    .await
                    .map(|lease| (runtime.as_ref().clone(), lease))
                    .map_err(crate::state::ScopedChatTurnError::from),
                None => {
                    self.begin_channel_turn(ForegroundTurnSurface::Channel, &conv, turn_id.clone())
                        .await
                }
            };
            let (scoped_runtime, foreground_lease) = match admission {
                Ok(admission) => admission,
                Err(crate::state::ScopedChatTurnError::Conversation(
                    crate::conversation_deletion::ConversationDeletionError::Foreground(
                        ForegroundTurnError::Busy { active_turn_id, .. },
                    ),
                )) => {
                    return Ok(channel_immediate_response(
                        &msg,
                        format!(
                            "Turn {active_turn_id} won admission; channel input remains queued."
                        ),
                    ));
                }
                Err(error) => {
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("Foreground turn admission failed: {error}"),
                    ));
                }
            };
            if let Err(message) = self.publish_active_turn(
                &active_surface_id,
                &conv,
                &agent_conv,
                &scoped_runtime,
                &turn_id,
            ) {
                let message = match settle_channel_turn_after_input_observers(
                    foreground_lease,
                    crate::chat_driver::TurnOutcome::Cancelled,
                )
                .await
                {
                    Ok(_) => message,
                    Err(error) => format!("{message}; foreground settlement failed: {error}"),
                };
                return Ok(channel_immediate_response(&msg, message));
            }
            self.record_runtime_owner(&scoped_runtime, &conv, &agent_conv);
            let Some(pool) = scoped_runtime.pool() else {
                let failure = crate::chat_driver::TurnOutcome::Failed(
                    echo_agent::error::AgentFailure::message(
                        "agent_pool",
                        "The active workspace has no AgentPool",
                    ),
                );
                let settlement =
                    settle_channel_turn_after_input_observers(foreground_lease, failure).await;
                Self::clear_active_turn(&self.active_turns, &active_surface_id, &turn_id);
                if let Err(error) = settlement {
                    return Ok(channel_immediate_response(
                        &msg,
                        format!("AgentPool unavailable and foreground settlement failed: {error}"),
                    ));
                }
                return Ok(channel_immediate_response(
                    &msg,
                    "The active workspace has no AgentPool.",
                ));
            };
            if let Some((expected, _, _)) = resume_task_run.as_ref() {
                let validation = match scoped_runtime.task_runtime() {
                    Some(store) => {
                        let expected_identity = expected.clone();
                        let run_id = expected.run_id.clone();
                        Self::task_runtime_io(store, "validate channel TaskRun resume", move |store| {
                            let snapshot = store.get_run_state(&run_id)?.ok_or_else(|| {
                                crate::tasks::task_runtime::StoreError::InvalidPlan(
                                    format!("TaskRun '{run_id}' no longer exists"),
                                )
                            })?;
                            expected_identity.validate_resumable(&snapshot).map_err(|error| {
                                crate::tasks::task_runtime::StoreError::InvalidPlan(error)
                            })
                        })
                        .await
                    }
                    None => Err("TaskRuntime store is unavailable".to_string()),
                }
                .and_then(|()| {
                    if expected.workspace_id != scoped_runtime.execution_scope().workspace_id() {
                        Err(format!(
                            "TaskRun '{}' was queued for workspace '{}', but admitted workspace is '{}'",
                            expected.run_id,
                            expected.workspace_id,
                            scoped_runtime.execution_scope().workspace_id()
                        ))
                    } else if expected.conversation_id != conv {
                        Err(format!(
                            "TaskRun '{}' was queued for conversation '{}', but channel conversation is '{}'",
                            expected.run_id, expected.conversation_id, conv
                        ))
                    } else {
                        Ok(())
                    }
                });
                if let Err(detail) = validation {
                    let settlement = settle_channel_turn_after_input_observers(
                        foreground_lease,
                        crate::chat_driver::TurnOutcome::Failed(
                            echo_agent::error::AgentFailure::message(
                                "task_run_resume",
                                detail.clone(),
                            ),
                        ),
                    )
                    .await;
                    Self::clear_active_turn(&self.active_turns, &active_surface_id, &turn_id);
                    if let Err(error) = settlement {
                        return Ok(channel_immediate_response(
                            &msg,
                            format!("{detail}; foreground settlement failed: {error}"),
                        ));
                    }
                    return Ok(channel_immediate_response(&msg, detail));
                }
            }
            let text = resume_task_run.as_ref().map_or_else(
                || msg.text.clone(),
                |(expected, _, _)| {
                    format!(
                        "Resume the existing TaskRun {} toward its unchanged Goal. Reload the authoritative TaskRuntime projection and continue the next useful work.",
                        expected.run_id
                    )
                },
            );
            let notification_source =
                Box::pin(self.notification_source(&msg, &scoped_runtime)).await;
            let uploads_dir = scoped_runtime.uploads_dir();
            let user_input_spill_dir = scoped_runtime.user_input_spill_dir();
            let captured_log = scoped_runtime.chat_events();
            let configure_runtime = scoped_runtime.clone();
            let workspace_io_receipt = scoped_runtime.workspace_io_receipt();
            // Persist IM attachments into the same durable reference contract as
            // GUI/IM under the exact immutable execution scope captured at turn
            // admission. PreparedUserTurn then promotes these staging files into
            // conversation/turn-scoped resources shared by main and Subagents.
            let runtime_authored = resume_task_run.is_some();
            let prepared_attachments = Vec::new();
            let prepared_conversation_id = conv.clone();
            let prepared_turn_id = turn_id.clone();
            let prepared_workspace_receipt = workspace_io_receipt.clone();

            let (tx, rx) =
                tokio::sync::mpsc::channel::<ChannelRenderEvent>(CHANNEL_CONTROL_QUEUE_CAPACITY);
            let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
            let store = scoped_runtime.task_runtime();
            let execution_scope = scoped_runtime.execution_scope().clone();
            let tools = scoped_runtime.tool_executions();
            let driver_runtime = scoped_runtime.clone();
            let turn_preparation_flow = match self
                .admission
                .app_state
                .session
                .product_data_io
                .begin_owned_flow("prepare channel user turn")
            {
                Ok(flow) => flow,
                Err(error) => {
                    let detail = error.to_string();
                    let failure = crate::chat_driver::TurnOutcome::Failed(
                        echo_agent::error::AgentFailure::message(
                            "product_data_admission",
                            detail.clone(),
                        ),
                    );
                    let settlement =
                        settle_channel_turn_after_input_observers(foreground_lease, failure).await;
                    Self::clear_active_turn(&self.active_turns, &active_surface_id, &turn_id);
                    if let Err(settlement_error) = settlement {
                        return Ok(channel_immediate_response(
                            &msg,
                            format!("{detail}; foreground settlement failed: {settlement_error}"),
                        ));
                    }
                    return Ok(channel_immediate_response(&msg, detail));
                }
            };
            let webhook_emitter = self.admission.webhook_emitter.clone();
            let review_integration = scoped_runtime.review_integration();
            let hitl = self.human_loop_for_runtime(&scoped_runtime);
            let prompt_rx = self.hitl.subscribe_prompts();
            let conv_owned = conv.clone();
            let agent_conv_owned = agent_conv.clone();
            let resume_dispatch =
                resume_task_run.map(|(expected_resume, continuation_enabled, _)| {
                    channel_resume_dispatch(expected_resume, continuation_enabled, &turn_id)
                });
            let explicit_binding = resume_dispatch;
            let active_turns = Arc::clone(&self.active_turns);
            let active_surface_id_for_owner = active_surface_id.clone();
            let active_turn_id = turn_id.clone();
            let active_owner = ChannelActiveTurnOwner::new(
                Arc::clone(&active_turns),
                active_surface_id_for_owner.clone(),
                active_turn_id.clone(),
            );
            let driver_turn_id = turn_id.clone();
            let output_scope = Arc::new(std::sync::Mutex::new(Some(delivery::DeliveryScope {
                origin: Arc::new(std::sync::OnceLock::new()),
                workspace_io: scoped_runtime.workspace_io_receipt(),
                log: scoped_runtime.chat_events(),
                workspace: execution_scope.workspace_id().to_string(),
                conversation: conv.clone(),
                root: turn_id.clone(),
                owner: Some(delivery::original_service(
                    Arc::downgrade(&self.session_coordinator),
                    Arc::downgrade(&self.input_pump),
                    turn_id.clone(),
                )),
                service_cancel: self
                    .service_cancel
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
                    .unwrap_or_default(),
            })));
            let source_epoch = self.session_instance.incarnation_id().to_string();
            let driver_output_scope = output_scope.clone();
            let owner_control = control.clone();
            let supervision =
                self.admission.foreground_turns
                    .supervise(foreground_lease, move |foreground_lease| async move {
                        let _active_owner = active_owner;
                        use crate::foreground_turn::drive_foreground_pooled_chat_turn;

                        let registration=driver_output_scope.lock().unwrap_or_else(|error|error.into_inner()).as_ref().ok_or_else(||"Original output scope unavailable".to_string()).and_then(|scope|scope.register());
                        let renderer = if let Err(error)=registration {Err(error)} else {journal_stream::ChannelJournalSink::attach(
                            tx, captured_log.clone(),
                            execution_scope.workspace_id(), Some(&conv_owned), &driver_turn_id,
None, Some(source_epoch),
).await};
                        let renderer = match renderer {
                            Ok((renderer, origin)) => {
                                if let Some(scope) = driver_output_scope.lock().unwrap_or_else(|error| error.into_inner()).as_ref() { let _ = scope.origin.set(origin); }
                                renderer
                            },
                            Err(error) => {
                                let outcome = crate::chat_driver::TurnOutcome::Failed(echo_agent::error::AgentFailure::message("channel_journal", error));
                                let result = settle_channel_turn_after_input_observers(foreground_lease, outcome).await.map_err(|error| error.to_string().into());
                                let _ = terminal_tx.send(result);
                                return;
                            }
                        };
                        let sink = match crate::chat_event_log::bind_scoped_surface_chat_sink(
                            crate::chat_event_log::ChatSurface::Channel,
                            renderer,
                            &driver_runtime,
                            Some(conv_owned.clone()),
                            driver_turn_id.clone(),
                        ) {
                            Ok(sink) => sink,
                            Err(error) => {
                                let outcome = crate::chat_driver::TurnOutcome::Failed(echo_agent::error::AgentFailure::message("tool_projection_owner", error.to_string()));
                                let result = settle_channel_turn_after_input_observers(foreground_lease, outcome).await.map_err(|error| error.to_string().into());
                                let _ = terminal_tx.send(result);
                                return;
                            }
                        };
                        let turn = match prepare_channel_turn(
                            ChannelTurnPreparation {
                                attachments: prepared_attachments,
                                uploads_dir,
                                user_input_spill_dir,
                                text,
                                conversation_id: prepared_conversation_id,
                                turn_id: prepared_turn_id,
                                runtime_authored,
                                workspace_io_receipt: prepared_workspace_receipt,
                            },
                            &turn_preparation_flow,
                        )
                        .await
                        {
                            Ok(turn) => {
                                turn_preparation_flow.settle(None);
                                turn
                            }
                            Err(error) => {
                                turn_preparation_flow.settle(Some(error.clone()));
                                tracing::warn!(%error, "channel user-turn preparation failed");
                                let outcome = crate::chat_driver::TurnOutcome::Failed(
                                    echo_agent::error::AgentFailure::message("prepared_turn", error),
                                );
                                let outcome = match settle_channel_turn_after_input_observers(
                                    foreground_lease,
                                    outcome,
                                )
                                .await
                                {
                                    Ok(outcome) => outcome,
                                    Err(error) => {
                                        tracing::error!(%error, "channel preparation settlement failed");
                                        return;
                                    }
                                };
                                let _delivered = terminal_tx.send(Ok(outcome));
                                return;
                            }
                        };
                        let res =
                            std::sync::Arc::new(crate::chat_resources::ChatResources {
                                notification_source,
                                execution_scope,
                                workspace_io_receipt: Some(workspace_io_receipt),
                                pool: Some(pool.clone()),
                                store,
                                sink: sink.clone(),
                                webhook_emitter: Some(webhook_emitter),
                                conv_id: Some(conv_owned.clone()),
                                root_message_id: driver_turn_id,
                                attachments: turn.inline_attachment_refs(),
                                cancel: foreground_lease.cancellation_token(),
                                review_integration,
                                memory_generation: None,
                                human_loop_provider: Some(hitl.clone()),
                            });
                        let configure_cache_id = cache_id;
                        let configure_hitl = hitl;
                        let configure = move |agent| async move {
                            configure_channel_agent(&agent, &configure_cache_id, &configure_hitl,&configure_runtime).await;
                            Ok(())
                        };
                        let outcome =
                            match explicit_binding {
                                Some(binding) => {
                                    match drive_foreground_pooled_chat_turn(
                                        foreground_lease,
                                        pool,
                                        agent_conv_owned,
                                        configure,
                                        &turn,
                                        res,
                                        binding,
                                    )
                                    .await {
                                        Ok(outcome) => outcome,
                                        Err(error) => { let _ = terminal_tx.send(Err(error)); return; }
                                    }
                                }
                                None => {
                                    let outcome = crate::chat_driver::TurnOutcome::Failed(
                                        echo_agent::error::AgentFailure::message(
                                            "task_run_resume",
                                            "TaskRun resume lost its original continuation binding",
                                        ),
                                    );
                                    match settle_channel_turn_after_input_observers(
                                        foreground_lease,
                                        outcome,
                                    )
                                    .await
                                    {
                                        Ok(outcome) => outcome,
                                        Err(error) => {
                                            tracing::error!(%error, "channel resume binding settlement failed");
                                            return;
                                        }
                                    }
                                }
                            }
                        ;
                        publish_channel_turn_status(sink.as_ref(), &outcome);
                        Self::clear_active_turn(
                            &active_turns,
                            &active_surface_id_for_owner,
                            &active_turn_id,
                        );
                        report_channel_control(&owner_control, settled_control_outcome(
                            matches!(outcome, crate::chat_driver::TurnOutcome::Completed),
                            true, // Each branch above returns only after the original foreground settlement.
                            "The original TaskRun resume did not return a completed physical outcome",
                        )).await;
                        let _delivered = terminal_tx.send(Ok(outcome));
                    });
            if let Err(error) = supervision {
                Self::clear_active_turn(&self.active_turns, &active_surface_id, &turn_id);
                return Ok(channel_immediate_response(
                    &msg,
                    format!("Unable to supervise the channel turn: {error}"),
                ));
            }
            // Project the complete shared product stream into channel text.
            // Construct the guard before the generator to release its observer
            // wait on drop. The foreground owner retains the execution token.
            let stream_drop_guard =
                ChannelStreamDropGuard(echo_agent::agent::CancellationToken::new());
            let render_scope = output_scope
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .map(|scope| crate::hitl::HitlRequestScope {
                    workspace_id: Some(scope.workspace.clone()),
                    conversation_id: Some(scope.conversation.clone()),
                    root_turn_id: Some(scope.root.clone()),
                    ..Default::default()
                });
            let event_stream = channel_render_event_stream_with_scope(
                rx,
                prompt_rx,
                terminal_rx,
                stream_drop_guard,
                render_scope.map(|scope| (self.hitl.clone(), scope)),
            );

            // 4. 聚合成逐段 OutboundMessage 流
            let channel_id = msg.channel_id.clone();
            let to = msg.reply_target().to_string();
            let chat_type = msg.chat_type;
            let stream = aggregate_by_sentence_with_repository(
                event_stream,
                channel_id,
                to,
                chat_type,
                tools,
                None,
            )
            .await;
            Ok(ChannelHandlerResponse::Stream(delivery::observe_stream(
                stream,
                output_scope,
            )))
        })
    }
}

#[cfg(feature = "channels")]
pub(super) fn channel_attachment_data(
    index: usize,
    attachment: &echo_agent::channels::MessageAttachment,
) -> crate::types::AttachmentData {
    use base64::Engine as _;
    use echo_agent::channels::AttachmentKind;

    let fallback_name = match attachment.kind {
        AttachmentKind::Image => "image.png",
        AttachmentKind::File => "attachment.bin",
        AttachmentKind::Audio => "audio.bin",
        AttachmentKind::Video => "video.bin",
    };
    let name = attachment
        .filename
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}-{fallback_name}", index.saturating_add(1)));
    let inferred = crate::attachments::infer_mime_type(&name);
    let mime_type = if inferred != "application/octet-stream" {
        inferred
    } else {
        match attachment.kind {
            AttachmentKind::Image => "image/png",
            AttachmentKind::File | AttachmentKind::Audio | AttachmentKind::Video => {
                "application/octet-stream"
            }
        }
    };
    crate::types::AttachmentData {
        name,
        mime_type: mime_type.to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(&attachment.data),
        size: u64::try_from(attachment.data.len()).unwrap_or(u64::MAX),
        source: crate::types::AttachmentSource::Channel,
    }
}

#[cfg(all(feature = "channels", test))]
pub(super) fn stage_channel_attachments(
    attachments: &[echo_agent::channels::MessageAttachment],
    execution_root: &Path,
) -> Result<Vec<crate::attachments::AttachmentRef>, String> {
    let mut staged = Vec::with_capacity(attachments.len());
    for (index, attachment) in attachments.iter().enumerate() {
        let data = channel_attachment_data(index, attachment);
        match crate::attachments::stage_attachment_data(&data, Some(execution_root)) {
            Ok(reference) => staged.push(reference),
            Err(error) => {
                let cleanup = crate::attachments::discard_staged_attachment_refs(&staged).err();
                let suffix = cleanup
                    .map(|cleanup| format!("; staged attachment cleanup failed: {cleanup}"))
                    .unwrap_or_default();
                return Err(format!("{error}{suffix}"));
            }
        }
    }
    Ok(staged)
}

#[cfg(feature = "channels")]
pub(super) fn stage_channel_attachment_data(
    attachments: &[crate::types::AttachmentData],
    uploads_dir: &Path,
) -> Result<Vec<crate::attachments::AttachmentRef>, String> {
    let mut staged = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        match crate::attachments::save_attachment(attachment, uploads_dir) {
            Ok(path) => staged.push(crate::attachments::AttachmentRef::from_saved(
                path, attachment,
            )),
            Err(error) => {
                let cleanup = crate::attachments::discard_staged_attachment_refs(&staged).err();
                let suffix = cleanup
                    .map(|cleanup| format!("; staged attachment cleanup failed: {cleanup}"))
                    .unwrap_or_default();
                return Err(format!("{error}{suffix}"));
            }
        }
    }
    Ok(staged)
}

#[cfg(feature = "channels")]
pub(super) async fn prepare_channel_turn(
    preparation: ChannelTurnPreparation,
    flow: &crate::product_data_io::ProductDataIoFlow,
) -> Result<crate::prepared_turn::PreparedUserTurn, String> {
    flow.run("prepare channel user turn", move || {
        let ChannelTurnPreparation {
            attachments,
            uploads_dir,
            user_input_spill_dir,
            text,
            conversation_id,
            turn_id,
            runtime_authored,
            workspace_io_receipt,
        } = preparation;
        let file_resolver = workspace_io_receipt
            .verified_application_file_resolver()
            .map_err(|error| error.to_string())?;
        let attachment_refs = stage_channel_attachment_data(&attachments, &uploads_dir)?;
        match crate::prepared_turn::PreparedUserTurn::build_with_resolver(
            crate::prepared_turn::UserTurnInput {
                text: &text,
                attachments: &attachment_refs,
                spill_dir: &user_input_spill_dir,
                conversation_id: Some(&conversation_id),
                turn_id: Some(&turn_id),
            },
            file_resolver.as_deref(),
        ) {
            Ok(turn) if runtime_authored => Ok(turn.runtime_authored()),
            Ok(turn) => Ok(turn),
            Err(error) => {
                let cleanup =
                    crate::attachments::discard_staged_attachment_refs(&attachment_refs).err();
                let suffix = cleanup
                    .map(|cleanup| format!("; staged attachment cleanup failed: {cleanup}"))
                    .unwrap_or_default();
                Err(format!("{error}{suffix}"))
            }
        }
    })
    .await
    .map_err(|error| error.to_string())?
}

/// 把共享 `ChatDriverEvent` 流投影为有界的内部文本 drafts。
///
/// Native assistant blocks retain their envelope and identity through the
/// channel projection. Legacy Token/Think arms are intentionally absent here;
/// generic FinalAnswer/ExecutionStatus and Terminal paths remain authoritative.
///
/// These sentence/newline boundaries do not directly release transport
/// messages. Dynamic continuation drafts are buffered up to the 252 KiB
/// ordinary-turn cap, canonically redacted once at an atomic/terminal/end
/// boundary, and only then UTF-8 chunked/rate-limited by `outbound`. Overflow
/// fails closed to a fixed omission notice. Agent terminal receipts remain in
/// their separately reserved slot and close the projection last.
///
/// 生命周期:返回流借用 'a(随 `events`),由 `try_stream!` 自然处理(宏生成的
/// future 持有 `events` 的借用)。UTF-8 安全:全用 chars() 判长和拆分
/// (AGENTS.md §1);无 unwrap/expect(§2)。
#[cfg(all(feature = "channels", test))]
pub(super) async fn aggregate_by_sentence<'a>(
    events: futures::stream::BoxStream<'a, echo_agent::error::Result<ChannelRenderEvent>>,
    channel_id: String,
    to: String,
    chat_type: echo_agent::channels::ChatType,
) -> futures::stream::BoxStream<'a, echo_agent::error::Result<echo_agent::channels::OutboundMessage>>
{
    let repository = Arc::new(
        crate::tool_execution::ToolExecutionRepository::without_initialization(
            std::env::temp_dir().join(format!("eko-channel-render-test-{}", uuid::Uuid::new_v4())),
        ),
    );
    aggregate_by_sentence_with_repository(events, channel_id, to, chat_type, repository, None).await
}

#[cfg(feature = "channels")]
pub(super) async fn aggregate_by_sentence_with_repository<'a>(
    mut events: futures::stream::BoxStream<'a, echo_agent::error::Result<ChannelRenderEvent>>,
    channel_id: String,
    to: String,
    chat_type: echo_agent::channels::ChatType,
    _tool_executions: Arc<crate::tool_execution::ToolExecutionRepository>,
    service_cancel: Option<echo_agent::agent::CancellationToken>,
) -> futures::stream::BoxStream<'a, echo_agent::error::Result<echo_agent::channels::OutboundMessage>>
{
    use crate::chat_driver::ChatDriverEvent;
    use echo_agent::agent::{AgentEvent, AssistantPhase};
    use futures::StreamExt;
    struct PendingBody {
        text: String,
        selected: Option<crate::chat_event_log::ChannelBodySelection>,
        body: Option<crate::chat_event_log::ChannelBody>,
        sequence: Option<u64>,
        phase: AssistantPhase,
        order: u64,
        omitted: bool,
    }
    impl PendingBody {
        async fn into_text(
            self,
            origin: Option<&crate::chat_event_log::ChannelEventOrigin>,
            cancel: Option<echo_agent::agent::CancellationToken>,
        ) -> echo_agent::error::Result<String> {
            if let (Some(body), Some(origin)) = (self.body, origin) {
                if cancel.as_ref().is_some_and(|cancel| cancel.is_cancelled()) {
                    return Err(echo_agent::error::ReactError::Other(
                        "IM projection cancelled before body selection".into(),
                    ));
                }
                origin
                    .ensure_current_for_delivery()
                    .await
                    .map_err(echo_agent::error::ReactError::Other)?;
                return body
                    .finish(self.phase)
                    .map_err(echo_agent::error::ReactError::Other);
            }
            match (self.selected, origin) {
                (Some(selected), Some(origin)) => origin
                    .public_body(selected, outbound::CHANNEL_PUBLIC_MESSAGE_BYTES, cancel)
                    .await
                    .map_err(echo_agent::error::ReactError::Other),
                (None, _) => Ok(self.text),
                _ => Err(echo_agent::error::ReactError::Other(
                    "IM public body has no original source".into(),
                )),
            }
        }
    }
    fn take_pending(
        pending: &mut HashMap<String, PendingBody>,
        buffered_bytes: &mut usize,
        key: &str,
    ) -> Option<PendingBody> {
        let body = pending.remove(key)?;
        if let Some(bytes) = body
            .body
            .as_ref()
            .map(crate::chat_event_log::ChannelBody::buffered_bytes)
        {
            *buffered_bytes -= bytes;
        }
        Some(body)
    }
    fn take_public(
        pending: &mut HashMap<String, PendingBody>,
        buffered_bytes: &mut usize,
        buffer_prefix: &mut bool,
    ) -> Vec<(String, PendingBody)> {
        if pending
            .values()
            .any(|body| body.phase == AssistantPhase::Unknown)
        {
            *buffer_prefix = false;
        }
        *buffered_bytes = 0;
        let mut remaining: Vec<_> = pending
            .drain()
            .filter(|(_, body)| {
                matches!(
                    body.phase,
                    AssistantPhase::Commentary | AssistantPhase::PartialAnswer
                )
            })
            .collect();
        remaining.sort_by_key(|(_, body)| body.order);
        remaining
    }
    // 同一公开消息的 transport fragments 共用原 key；不同消息从不合并。
    let body_cancel = service_cancel.clone();
    let drafts = async_stream::try_stream! {
        let mut pending = HashMap::<String, PendingBody>::new();
        let mut complete = HashSet::new();
        let mut confirmed = HashSet::new();
        let mut order = 0_u64;
        let mut origin: Option<crate::chat_event_log::ChannelEventOrigin> = None;
        let mut buffered_bytes = 0;
        let mut buffer_prefix = true;
        let mut recent_complete = std::collections::VecDeque::new();
        let mut recent_confirmed = std::collections::VecDeque::new();
        macro_rules! remember {
            ($set:ident, $recent:ident, $key:expr $(, $on_evict:expr)?) => {{
                let key=$key;
                if $set.insert(key.clone()) {
                    $recent.push_back(key);
                    if $recent.len()>256 && let Some(old)=$recent.pop_front() {
                        $set.remove(&old);
                        $($on_evict;)?
                    }
                    true
                } else { false }
            }};
        }
        while let Some(event) = events.next().await {
            let mut selected=None;
            let event = event?;
            let verified = matches!(&event, ChannelRenderEvent::JournalRead(_));
            #[cfg(test)]
            let event = match event {
                ChannelRenderEvent::Journaled(envelope) => ChannelRenderEvent::JournalRead(envelope),
                event => event,
            };
            let event = match event {
                ChannelRenderEvent::JournalRead(envelope) => {
                    if let ChatDriverEvent::Agent(agent)=&envelope.payload
                        && let AgentEvent::AssistantMessage { block }=&agent.payload
                        && matches!(block.phase,AssistantPhase::Commentary|AssistantPhase::PartialAnswer)
                    {
                        selected=Some(crate::chat_event_log::ChannelBodySelection { key: crate::chat_event_log::channel_body_key(agent,block).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?, through: envelope.sequence, event_id: envelope.event_id.clone(), content_hash: envelope.content_hash.clone() });
                    }
                    ChannelRenderEvent::Driver(envelope.payload)
                }
                event=>event,
            };
            match event {
                ChannelRenderEvent::Origin(value) => {
                    #[cfg(test)] trace_channel_boundary("render.origin");
                    // A snapshot source restarts at the captured origin. Its
                    // unfinished blocks must be assembled from that prefix.
                    pending.clear();
                    buffered_bytes = 0;
                    buffer_prefix = true;
                    origin=Some(value);
                }
                ChannelRenderEvent::CompactOutput(_, output) => {
                    let (key, text, confirmed_answer) = output.into_parts();
                    if confirmed_answer {
                        if remember!(confirmed, recent_confirmed, key.clone()) {
                            yield ChannelOutboundDraft::confirmed_answer(text).with_key(key);
                        }
                    } else if remember!(complete, recent_complete, key.clone(), buffer_prefix = false) {
                        yield ChannelOutboundDraft::ordinary(text).with_key(key);
                    }
                }
                ChannelRenderEvent::Source(_) => Err(echo_agent::error::ReactError::Other("nested IM journal source".into()))?,
                ChannelRenderEvent::HitlPrompt { prompt, guard } => {
                    let key = format!("hitl:{}", hex::encode(Sha256::digest(prompt.as_bytes())));
                    yield ChannelOutboundDraft::hitl(prompt, guard).with_key(key);
                }
                ChannelRenderEvent::Prompt(text) => {
                    let key = format!("notice:{}", hex::encode(Sha256::digest(text.as_bytes())));
                    yield ChannelOutboundDraft::ordinary(text).with_key(key);
                }
                ChannelRenderEvent::Driver(ChatDriverEvent::Agent(event)) => match event.payload {
                    AgentEvent::AssistantMessage { ref block } => {
                        let private = block.phase == AssistantPhase::Unknown;
                        if matches!(block.phase, AssistantPhase::Reasoning | AssistantPhase::FinalAnswer)
                            || (origin.is_some() && private && (!verified || !buffer_prefix)) { continue; }
                        let key = crate::chat_event_log::channel_body_key(&event, block)
                            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                        if complete.contains(&key) { continue; }
                        // A private prefix can precede a public block. Limit
                        // the number of speculative entries as well as bytes.
                        if origin.is_some() && private && !pending.contains_key(&key) && pending.len() >= 256 {
                            buffer_prefix = false;
                            continue;
                        }
                        order = order.saturating_add(1);
                        let entry = pending.entry(key.clone()).or_insert_with(|| PendingBody {
                            text: String::new(), selected: None,
                            body: (verified && origin.is_some() && buffer_prefix).then(crate::chat_event_log::ChannelBody::default),
                            sequence: None, phase: block.phase,
                            order: if private && origin.is_some() { 0 } else { order },
                            omitted: false
                        });
                        if origin.is_some() && !private {
                            entry.selected = selected;
                            if entry.order == 0 {
                                entry.order = order;
                            }
                        }
                        if let Some(body) = entry.body.as_mut() {
                            buffered_bytes -= body.buffered_bytes();
                            // A private observation after public qualification
                            // may be past the flush boundary. Use its original
                            // selection in that rare case.
                            if verified && buffer_prefix && !(private && entry.selected.is_some()) {
                                body.observe(block, outbound::CHANNEL_PUBLIC_MESSAGE_BYTES);
                                // Retain at most two message budgets across all
                                // in-flight blocks. Larger prefixes use the
                                // existing bounded original-journal lookup.
                                if body.buffered_bytes() <= (2 * outbound::CHANNEL_PUBLIC_MESSAGE_BYTES).saturating_sub(buffered_bytes) {
                                    buffered_bytes += body.buffered_bytes();
                                } else {
                                    entry.body = None;
                                }
                            } else {
                                entry.body = None;
                            }
                        }
                        if origin.is_some() {
                            // Keep the last public qualification even if a
                            // later observation is private.
                            if private {
                                continue;
                            }
                            entry.phase = block.phase;
                        }
                        // Unknown 只允许后继明确 Commentary 释放，不把空 complete 的
                        // PartialAnswer 标记倒推成原候选已取得公开资格。
                        if entry.phase == AssistantPhase::Unknown && block.phase == AssistantPhase::PartialAnswer {
                            if block.delta.is_empty() { entry.sequence = Some(entry.sequence.unwrap_or(block.sequence).max(block.sequence)); continue; }
                            entry.text.clear();
                        }
                        if entry.sequence.is_none_or(|previous| block.sequence > previous) {
                            if origin.is_none() && !entry.omitted {
                                if block.delta.len() > outbound::CHANNEL_PUBLIC_MESSAGE_BYTES.saturating_sub(entry.text.len()) {
                                    entry.text = outbound::CHANNEL_LONG_MESSAGE_NOTICE.into();
                                    entry.omitted = true;
                                } else { entry.text.push_str(&block.delta); }
                            }
                            entry.sequence = Some(block.sequence);
                        }
                        entry.phase = block.phase;
                        if block.complete && block.phase != AssistantPhase::Unknown
                            && let Some(body) = take_pending(&mut pending, &mut buffered_bytes, &key) {
                                remember!(complete,recent_complete,key.clone(), buffer_prefix = false);
                                let text=body.into_text(origin.as_ref(),body_cancel.clone()).await?;
                                if !text.is_empty() { yield ChannelOutboundDraft::ordinary(text).with_key(key); }
                        }
                    }
                    AgentEvent::FinalAnswer(ref text) => {
                        if text.trim().is_empty() { continue; }
                        for (key, body) in take_public(&mut pending, &mut buffered_bytes, &mut buffer_prefix) {
                            let text = body.into_text(origin.as_ref(), body_cancel.clone()).await?;
                            remember!(complete, recent_complete, key.clone(), buffer_prefix = false);
                            if !text.is_empty() { yield ChannelOutboundDraft::ordinary(text).with_key(key); }
                        }
                        let key = crate::chat_event_log::im_final_body_key(&event)
                            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                        if remember!(confirmed,recent_confirmed,key.clone()) { yield ChannelOutboundDraft::confirmed_answer(text.clone()).with_key(key); }
                    }
                    AgentEvent::Cancelled | AgentEvent::Error { .. } => {
                        for (key, body) in take_public(&mut pending, &mut buffered_bytes, &mut buffer_prefix) {
                            let text = body.into_text(origin.as_ref(), body_cancel.clone()).await?;
                            remember!(complete, recent_complete, key.clone(), buffer_prefix = false);
                            if !text.is_empty() { yield ChannelOutboundDraft::ordinary(text).with_key(key); }
                        }
                    }
                    _ => {}
                },
                ChannelRenderEvent::ObservationFailed(error) => {
                    // An observation loss is no message/physical boundary.
                    // Keep unfinished blocks in the original journal for a
                    // later complete replay, with the same immutable identity.
                    yield ChannelOutboundDraft::terminal("无法确认本次处理结果。请查看原会话记录。").with_key("terminal:observation-failed".into());
                    Err::<(), _>(error)?;
                }
                ChannelRenderEvent::TerminalWithoutNotice(_original_outcome) => {
                    for (key,body) in take_public(&mut pending, &mut buffered_bytes, &mut buffer_prefix) {
                        let text=body.into_text(origin.as_ref(),body_cancel.clone()).await?;
                        remember!(complete,recent_complete,key.clone(), buffer_prefix = false);
                        if !text.is_empty() { yield ChannelOutboundDraft::ordinary(text).with_key(key); }
                    }
                    break;
                }
                ChannelRenderEvent::Terminal(outcome) => {
                    for (key, body) in take_public(&mut pending, &mut buffered_bytes, &mut buffer_prefix) {
                        let text = body.into_text(origin.as_ref(), body_cancel.clone()).await?;
                        remember!(complete, recent_complete, key.clone(), buffer_prefix = false);
                        if !text.is_empty() { yield ChannelOutboundDraft::ordinary(text).with_key(key); }
                    }
                    match outcome {
                        crate::chat_driver::TurnOutcome::Completed => {},
                        crate::chat_driver::TurnOutcome::Cancelled => yield ChannelOutboundDraft::terminal("本次处理已取消。").with_key("terminal:cancelled".into()),
                        crate::chat_driver::TurnOutcome::Failed(failure) => yield ChannelOutboundDraft::terminal(format!("本次处理失败：{}", failure.message)).with_key("terminal:failed".into()),
                    }
                    break;
                }
                // 原始工具、执行状态、用量和 GUI 的审批观察均由后台记录。
                // 用户可操作的 HITL 只走原 provider 的带身份提示。
                _ => {}
            }
        }
        for (key,body) in take_public(&mut pending, &mut buffered_bytes, &mut buffer_prefix) {
            let text=body.into_text(origin.as_ref(),body_cancel.clone()).await?;
            if !text.is_empty() { yield ChannelOutboundDraft::ordinary(text).with_key(key); }
        }
    }.boxed();
    channel_outbound_transport(drafts, channel_id, to, chat_type, service_cancel)
}
