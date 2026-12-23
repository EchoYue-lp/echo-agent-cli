//! 06c：渠道入站接纳（从 `channel_runtime.rs` 原样搬移）。
//!
//! `MessageHandler` 入口、准入检查、`handle_stream_common` 分流、一次注入的
//! `ChannelAdmissionContext` / `ChannelBoundScope` 与 `AppChannelMessageHandler::admit`。

#[allow(unused_imports)]
use super::*;

#[allow(unused_imports)]
use super::commands::*;

#[allow(unused_imports)]
use super::execution::*;

#[allow(unused_imports)]
use super::recovery::*;

#[allow(unused_imports)]
use super::session::*;

/// 传输启动/重连时一次捕获的接纳上下文。
///
/// 由 `management.rs::handler()` 在创建 `ChannelSessionInstance` 时构造并
/// 经 `AppChannelMessageHandler::admit` 一次转交；之后入站、泵、恢复与退役
/// 只读这一份，不再从 GUI 焦点或当前渠道配置重读。它只承载原有的注入值，
/// 不新建注册表、队列或第二份状态。
#[cfg(feature = "channels")]
#[derive(Clone)]
pub(in crate::channel_runtime) struct ChannelAdmissionContext {
    pub(in crate::channel_runtime) app_state: Arc<crate::state::AppState>,
    pub(in crate::channel_runtime) webhook_emitter: Arc<crate::webhook::WebhookEmitter>,
    pub(in crate::channel_runtime) foreground_turns: ForegroundTurnControl,
    pub(in crate::channel_runtime) admission_gate: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(in crate::channel_runtime) notification_contacts: Arc<management::destinations::Contacts>,
    pub(in crate::channel_runtime) notification_account: Option<(String, String)>,
    pub(in crate::channel_runtime) gui_hitl_factory: Option<crate::hitl::ChannelGuiHitlFactorySlot>,
    /// 传输启动时捕获的 06b C01 作用域；仅 weixin/wecom 的绑定实例有值。
    pub(in crate::channel_runtime) bound_scope: Option<ChannelBoundScope>,
    pub(in crate::channel_runtime) weixin_identity: Option<(String, String)>,
    pub(in crate::channel_runtime) weixin_delivery:
        Option<echo_agent::channels::weixin::WeixinDeliveryHandle>,
}

/// 传输启动时捕获的 06b C01 作用域：原 runtime（含租约）+ 视图代次 + 持久坐标。
#[cfg(feature = "channels")]
#[derive(Clone)]
pub(in crate::channel_runtime) struct ChannelBoundScope {
    pub(in crate::channel_runtime) runtime: crate::state::ScopedChatRuntime,
    /// `runtime.workspace_generation()`（global 为 "global"）；与
    /// `coordinate.product_data_generation`（SQLite host generation）分开存。
    pub(in crate::channel_runtime) workspace_generation: String,
    pub(in crate::channel_runtime) coordinate: crate::state::workspace_service::ScopeCoordinate,
}

#[cfg(feature = "channels")]
impl ChannelBoundScope {
    /// 传输启动/重连时一次 capture（C01）：`WorkspaceAccess::capture(ScopeEntry::Channel, &ExpectedScope{…})`。
    pub(in crate::channel_runtime) async fn capture(
        state: &crate::state::AppState,
        workspace_id: &str,
        expected_workspace_generation: &str,
    ) -> Result<Self, crate::state::workspace_service::ScopeAccessError> {
        let expected = crate::state::workspace_service::ExpectedScope {
            workspace_id: workspace_id.to_string(),
            workspace_generation: Some(expected_workspace_generation.to_string()),
            database_id: None,
            product_data_generation: None,
            conversation_id: None,
        };
        let captured = state
            .workspace_access()
            .capture(
                crate::state::workspace_service::ScopeEntry::Channel,
                &expected,
            )
            .await?;
        let workspace_generation = captured.runtime().workspace_generation().to_string();
        let coordinate = captured.coordinate().clone();
        Ok(Self {
            runtime: captured.into_runtime(),
            workspace_generation,
            coordinate,
        })
    }

    /// 每消息/控制前复核：带 view token + database_id + product_data_generation 再 capture。
    pub(in crate::channel_runtime) async fn revalidate(
        &self,
        state: &crate::state::AppState,
    ) -> Result<crate::state::ScopedChatRuntime, crate::state::workspace_service::ScopeAccessError>
    {
        let expected = crate::state::workspace_service::ExpectedScope {
            workspace_id: self.runtime.execution_scope().workspace_id().to_string(),
            workspace_generation: Some(self.workspace_generation.clone()),
            database_id: Some(self.coordinate.database_id.clone()),
            product_data_generation: Some(self.coordinate.product_data_generation.clone()),
            conversation_id: None,
        };
        let captured = state
            .workspace_access()
            .capture(
                crate::state::workspace_service::ScopeEntry::Channel,
                &expected,
            )
            .await?;
        Ok(captured.into_runtime())
    }

    /// 旧测试夹具 `with_bound_control_runtime(runtime)` 的等价构造（坐标由 runtime 投影）。
    pub(in crate::channel_runtime) fn from_runtime(
        runtime: crate::state::ScopedChatRuntime,
    ) -> Self {
        let workspace_generation = runtime.workspace_generation().to_string();
        let coordinate = crate::state::workspace_service::ScopeCoordinate::of(&runtime);
        Self {
            runtime,
            workspace_generation,
            coordinate,
        }
    }
}

impl AppChannelMessageHandler {
    /// 传输启动/重连时的生产唯一构造入口：`management.rs::handler()` 一次转交
    /// `ChannelAdmissionContext`。状态仍来自原 coordinator，不复制、不新建。
    pub(super) fn admit(
        admission: ChannelAdmissionContext,
        session_instance: echo_agent::channels::ChannelSessionInstance,
        session_coordinator: Arc<ChannelSessionCoordinator>,
    ) -> Self {
        let runtime = admission
            .bound_scope
            .as_ref()
            .map(|scope| scope.runtime.clone())
            .unwrap_or_else(|| admission.app_state.workspace_access().global_chat_runtime());
        let registration = session_coordinator.register(&session_instance);
        let (pending_retirement, initialization_error) = match registration {
            Ok((_previous_incarnation_id, gate)) => (gate, None),
            Err(error) => (Arc::default(), Some(error)),
        };
        let surface_id = ChannelSessionCoordinator::surface_id(&session_instance);
        let hitl_scope = crate::hitl::HitlRequestScope {
            channel_id: Some(session_instance.channel_id().to_string()),
            channel_conversation_id: Some(session_instance.conversation_id().to_string()),
            sender_id: Some(session_instance.sender_id().to_string()),
            sender_incarnation: Some(session_instance.incarnation_id()),
            ..Default::default()
        };
        let conversation = Self::conversation_id(
            session_instance.channel_id(),
            session_instance.conversation_id(),
            session_instance.sender_id(),
        );
        let agent_conversation =
            Self::agent_conversation_id(&conversation, &session_instance.incarnation_id());
        let hitl_scope_resolver = channel_hitl_scope_resolver(
            &session_coordinator.active_turns,
            &admission.foreground_turns,
            surface_id.clone(),
            agent_conversation,
            hitl_scope.clone(),
        );
        let hitl = Arc::new(
            ChannelHumanLoopProvider::new()
                .with_scope(hitl_scope)
                .with_scope_resolver(hitl_scope_resolver.clone())
                .with_journal(runtime.hitl_chat_events()),
        );
        Self {
            admission,
            service_cancel: std::sync::Mutex::new(None),
            hitl,
            session_instance,
            active_turns: Arc::clone(&session_coordinator.active_turns),
            input_pump: session_coordinator.input_pump(&surface_id),
            session_coordinator,
            initialization_error,
            incarnation_fault: Arc::new(std::sync::Mutex::new(None)),
            pending_retirement,
        }
    }

    /// Capture the original channel conversation for scheduler notification
    /// defaults. This is a descriptor only; credentials and send authority stay
    /// with the current channel configuration and delivery owners.
    pub(super) async fn notification_source(
        &self,
        msg: &echo_agent::channels::InboundMessage,
        runtime: &crate::state::ScopedChatRuntime,
    ) -> Option<crate::chat_resources::ChannelNotificationSource> {
        let workspace_id = runtime.execution_scope().workspace_id();
        // 保留收到消息时的实例身份。缺少原始授权时禁止回退到 GUI 目的地。
        let (account_id, credential_generation) = self
            .admission
            .notification_account
            .clone()
            .unwrap_or_default();
        let group = matches!(msg.chat_type, echo_agent::channels::ChatType::Group);
        let peer_id =
            crate::scheduler::notifications::original_peer(msg, &account_id).unwrap_or_default();
        let source = crate::chat_resources::ChannelNotificationSource {
            channel: msg.channel_id.clone(),
            account_id,
            credential_generation,
            peer_id,
            group,
            workspace_id: workspace_id.to_string(),
        };
        if self
            .admission
            .notification_contacts
            .remember(
                &self.admission.app_state,
                runtime.workspace_generation(),
                &source,
            )
            .await
            .is_err()
        {
            tracing::warn!("本次接收会话未能加入通知列表，原消息继续处理");
        }
        Some(source)
    }

    #[cfg(test)]
    pub(crate) fn new(
        app_state: Arc<crate::state::AppState>,
        webhook_emitter: Arc<crate::webhook::WebhookEmitter>,
        foreground_turns: ForegroundTurnControl,
        session_instance: echo_agent::channels::ChannelSessionInstance,
        session_coordinator: Arc<ChannelSessionCoordinator>,
    ) -> Self {
        let bound_scope = Some(ChannelBoundScope::from_runtime(
            app_state.workspace_access().global_chat_runtime(),
        ));
        let admission = ChannelAdmissionContext {
            app_state,
            webhook_emitter,
            foreground_turns,
            admission_gate: None,
            notification_contacts: Arc::default(),
            notification_account: None,
            gui_hitl_factory: None,
            bound_scope,
            weixin_identity: None,
            weixin_delivery: None,
        };
        Self::admit(admission, session_instance, session_coordinator)
    }

    /// The transport captures its explicit original runtime at start;
    /// subsequent GUI focus changes cannot reroute controls, HITL or the pump.
    #[cfg(test)]
    pub(super) fn with_bound_control_runtime(
        mut self,
        runtime: crate::state::ScopedChatRuntime,
    ) -> Self {
        // This builder is used before the handler is published. Rebind the
        // original IM provider before installing any paired GUI entry.
        let scope = ChannelBoundScope::from_runtime(runtime);
        self.hitl = Arc::new(self.hitl.journal_view(scope.runtime.hitl_chat_events()));
        self.admission.bound_scope = Some(scope);
        self
    }

    #[cfg(test)]
    pub(super) fn with_weixin_delivery(
        mut self,
        delivery: echo_agent::channels::weixin::WeixinDeliveryHandle,
    ) -> Self {
        self.admission.weixin_delivery = Some(delivery);
        self
    }

    #[cfg(test)]
    pub(super) fn with_weixin_credential_identity(
        mut self,
        account_id: &str,
        generation: &str,
    ) -> Self {
        self.admission.weixin_identity = Some((account_id.to_string(), generation.to_string()));
        self
    }

    pub(super) fn handle_stream_common<'a>(
        &'a self,
        mut msg: echo_agent::channels::InboundMessage,
        control: Option<ControlEffectObserver>,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<ChannelHandlerResponse<'a>>> {
        // 在共用入口自身分配 future，避免准入/非交互调用的父 poll 帧再内联
        // 整个控制分发状态。原调用者、借用生命周期及物理结算语义保持一致。
        Box::pin(async move {
            if self
                .admission
                .admission_gate
                .as_ref()
                .is_some_and(|admission| !admission.load(std::sync::atomic::Ordering::Acquire))
            {
                report_channel_control(
                    &control,
                    ControlEffectOutcome::NotAdmitted {
                        reason: "Channel admission is closed before control dispatch".to_string(),
                    },
                )
                .await;
                return Ok(channel_immediate_response(
                    &msg,
                    "Channel admission is closed",
                ));
            }
            if let Some(error) = self.initialization_error.as_ref() {
                report_channel_control(
                    &control,
                    ControlEffectOutcome::NotAdmitted {
                        reason: "Channel initialization did not admit the control".to_string(),
                    },
                )
                .await;
                return Ok(channel_immediate_response(
                    &msg,
                    format!("Channel session initialization failed: {error}"),
                ));
            }
            let incarnation_fault = self
                .incarnation_fault
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(error) = incarnation_fault {
                report_channel_control(
                    &control,
                    ControlEffectOutcome::NotAdmitted {
                        reason: "The quarantined channel did not admit the control".to_string(),
                    },
                )
                .await;
                return Ok(channel_immediate_response(
                    &msg,
                    format!("Channel session is quarantined: {error}"),
                ));
            }
            if self.session_instance.channel_id() != msg.channel_id
                || self.session_instance.conversation_id() != msg.conversation_id()
                || self.session_instance.sender_id() != msg.sender_id
            {
                report_channel_control(
                    &control,
                    ControlEffectOutcome::Rejected {
                        reason: "The original channel session identity does not match".to_string(),
                    },
                )
                .await;
                return Ok(channel_immediate_response(
                    &msg,
                    "Channel session identity changed after framework routing.",
                ));
            }
            // 企微已在上游执行权限与消息去重。选择口令仅返回短期候选，不能执行任务。
            if let Some(reply) = self
                .admission
                .notification_contacts
                .wecom_command(self.admission.notification_account.as_ref(), &msg)
            {
                return Ok(channel_immediate_response(&msg, reply));
            }
            // Only the dedicated reply command bypasses ordinary control admission.
            // Existing developer/steering commands keep their original paths.
            if msg.text.split_whitespace().next() == Some("/reply") {
                match self.hitl.try_resolve_message(&msg.text) {
                    ChannelHumanLoopResolution::Resolved(message) => {
                        report_channel_control(&control, ControlEffectOutcome::Applied).await;
                        return Ok(channel_immediate_response(&msg, message));
                    }
                    ChannelHumanLoopResolution::Rejected(message) => {
                        report_channel_control(
                            &control,
                            ControlEffectOutcome::Rejected {
                                reason: "The original HITL provider rejected this response"
                                    .to_string(),
                            },
                        )
                        .await;
                        return Ok(channel_immediate_response(&msg, message));
                    }
                    ChannelHumanLoopResolution::NoPending => {}
                }
            }
            let conv =
                Self::conversation_id(&msg.channel_id, msg.conversation_id(), &msg.sender_id);
            let incarnation_id = self.session_instance.incarnation_id();
            let agent_conv = Self::agent_conversation_id(&conv, &incarnation_id);
            let active_surface_id = Self::active_surface_identity(
                &msg.channel_id,
                msg.conversation_id(),
                &msg.sender_id,
            );
            let cache_id = Self::cache_user_id(&conv, &incarnation_id);
            let extension_operation_id =
                format!("channel-extension:{}:{}", msg.channel_id, msg.message_id);
            let extension_input = match parse_channel_extension_input(
                &msg.text,
                &msg.message_id,
                &extension_operation_id,
            ) {
                Ok(input) => input,
                Err(error) => {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Rejected {
                            reason: "Invalid extension control syntax".to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(&msg, error));
                }
            };
            if let Some(extension_input) = extension_input {
                return self
                    .dispatch_channel_extension(
                        msg,
                        control,
                        (
                            conv,
                            incarnation_id,
                            agent_conv,
                            active_surface_id,
                            cache_id,
                        ),
                        extension_input,
                    )
                    .await;
            }
            let reflection_command = match crate::reflection::ReflectionCommand::parse(&msg.text) {
                Ok(command) => command,
                Err(error) => {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Rejected {
                            reason: "Invalid reflection control syntax".to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(&msg, error.to_string()));
                }
            };
            if reflection_command.is_some() {
                return self
                    .dispatch_channel_reflection(
                        msg,
                        control,
                        (
                            conv,
                            incarnation_id,
                            agent_conv,
                            active_surface_id,
                            cache_id,
                        ),
                    )
                    .await;
            }
            let developer_command = match parse_developer_command(&msg.text) {
                Ok(command) => command,
                Err(error) => {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Rejected {
                            reason: "Invalid developer control syntax".to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(&msg, error));
                }
            };
            if let Some((command, args)) = developer_command {
                return self
                    .dispatch_channel_developer(msg, control, command, args)
                    .await;
            }
            if let Some(message) = self
                .agent_router_command_response(&msg.text, &conv, control.clone())
                .await
            {
                return Ok(channel_immediate_response(&msg, message));
            }
            let mut resume_task_run = None;
            if let Some(control) = self
                .task_run_command_response(&msg.text, &conv, control.clone())
                .await
            {
                match control {
                    ChannelTaskRunControl::Reply(message) => {
                        return Ok(channel_immediate_response(&msg, message));
                    }
                    ChannelTaskRunControl::Resume {
                        expected,
                        continuation_enabled,
                        runtime,
                    } => {
                        resume_task_run = Some((expected, continuation_enabled, runtime));
                    }
                }
            }
            let explicit_steer = msg.text.trim().starts_with("/steer")
                && msg.text.split_whitespace().next() == Some("/steer");
            if explicit_steer {
                let instruction = msg
                    .text
                    .trim()
                    .strip_prefix("/steer")
                    .map(str::trim)
                    .unwrap_or_default();
                if instruction.is_empty() && msg.attachments.is_empty() {
                    report_channel_control(
                        &control,
                        ControlEffectOutcome::Rejected {
                            reason: "Steer requires a nonempty instruction or attachment"
                                .to_string(),
                        },
                    )
                    .await;
                    return Ok(channel_immediate_response(
                        &msg,
                        "Usage: /steer <additional instruction>",
                    ));
                }
                msg.text = instruction.to_string();
            }
            // Product control commands always outrank HITL parsing. `/stop` owns
            // turn cancellation; bare `/cancel` only explains the target-qualified reply.
            if !explicit_steer
                && let Some(message) = self
                    .control_command_response(
                        &msg.text,
                        &conv,
                        &agent_conv,
                        &cache_id,
                        &active_surface_id,
                        control.clone(),
                    )
                    .await
            {
                return Ok(channel_immediate_response(&msg, message));
            }
            if msg.text.split_whitespace().next() == Some("/extract") {
                return self
                    .dispatch_channel_extraction(
                        msg,
                        control,
                        (
                            conv,
                            incarnation_id,
                            agent_conv,
                            active_surface_id,
                            cache_id,
                        ),
                    )
                    .await;
            }
            if !explicit_steer && !is_agent_management_command(&msg.text) {
                match self.hitl.try_resolve_message(&msg.text) {
                    ChannelHumanLoopResolution::Resolved(message) => {
                        return Ok(channel_immediate_response(&msg, message));
                    }
                    ChannelHumanLoopResolution::Rejected(message) => {
                        return Ok(channel_immediate_response(&msg, message));
                    }
                    ChannelHumanLoopResolution::NoPending => {}
                }
            }
            // Management commands use the same exact foreground admission and
            // TaskRuntime -> pool order as chat. They do not mutate the agent when
            // any admission step fails.
            if is_agent_management_command(&msg.text) {
                return self
                    .dispatch_channel_management(
                        msg,
                        control,
                        (
                            conv,
                            incarnation_id,
                            agent_conv,
                            active_surface_id,
                            cache_id,
                        ),
                    )
                    .await;
            }

            self.dispatch_channel_chat_resume(
                msg,
                control,
                (
                    conv,
                    incarnation_id,
                    agent_conv,
                    active_surface_id,
                    cache_id,
                ),
                resume_task_run,
                explicit_steer,
            )
            .await
        })
    }
}

#[cfg(feature = "channels")]
impl Drop for AppChannelMessageHandler {
    fn drop(&mut self) {
        self.hitl
            .close_now("Channel session ended before the request settled");
    }
}

#[cfg(feature = "channels")]
#[async_trait::async_trait]
impl echo_agent::channels::MessageHandler for AppChannelMessageHandler {
    async fn handle(
        &self,
        msg: echo_agent::channels::InboundMessage,
    ) -> echo_agent::error::Result<echo_agent::channels::OutboundMessage> {
        use futures::StreamExt;

        let channel_id = msg.channel_id.clone();
        let to = msg.reply_target().to_string();
        let chat_type = msg.chat_type;
        let mut stream = self.handle_stream(msg).await?;
        let mut reply = String::new();
        while let Some(item) = stream.next().await {
            let message = item?;
            if !reply.is_empty() && !reply.ends_with('\n') {
                reply.push('\n');
            }
            reply.push_str(&message.text);
        }
        let bounded = channel_outbound_chunks(&channel_id, &ChannelOutboundDraft::ordinary(reply))
            .into_iter()
            .next()
            .unwrap_or_default();
        Ok(echo_agent::channels::OutboundMessage::new(
            channel_id, to, chat_type, bounded,
        ))
    }

    fn has_pending_work(&self) -> bool {
        // SessionHandler may call this while the coordinator is admitting an
        // input. Keep the eviction observation side-effect-free and avoid
        // synchronously touching the service JoinSet here; its completed owner
        // tasks are reaped only by the coordinator/control close boundary.
        self.input_pump.has_pending_work()
            || self
                .active_turn(&ChannelSessionCoordinator::surface_id(
                    &self.session_instance,
                ))
                .is_some()
    }

    async fn handle_stream<'a>(
        &'a self,
        msg: echo_agent::channels::InboundMessage,
    ) -> echo_agent::error::Result<
        futures::stream::BoxStream<
            'a,
            echo_agent::error::Result<echo_agent::channels::OutboundMessage>,
        >,
    > {
        self.handle_stream_common(msg, None)
            .await
            .map(ChannelHandlerResponse::into_stream)
    }

    fn bind_durable_ingress(
        &self,
        service_cancel: tokio_util::sync::CancellationToken,
    ) -> echo_agent::error::Result<()> {
        let mut owner = self.service_cancel.lock().map_err(|_| {
            echo_agent::error::ReactError::Other("channel service owner unavailable".to_string())
        })?;
        if owner.is_some() || service_cancel.is_cancelled() {
            return Err(echo_agent::error::ReactError::Other(
                "channel service is already bound or closed".to_string(),
            ));
        }
        *owner = Some(service_cancel.clone());
        drop(owner);
        // The retained wake belongs to this exact bound handler; it becomes
        // reachable only after the original service token exists.
        if let Ok(wiring) = self.pump_wiring() {
            let surface = ChannelSessionCoordinator::surface_id(&self.session_instance);
            self.session_coordinator
                .retain_session_wake(surface, Arc::new(ChannelSessionWake { wiring }));
        }
        Ok(())
    }

    async fn admit_with_ingress(
        &self,
        msg: echo_agent::channels::InboundMessage,
        cancel: tokio_util::sync::CancellationToken,
        receipt: echo_agent::channels::ChannelIngressReceipt,
    ) -> echo_agent::error::Result<()> {
        self.admit_weixin_ingress(msg, cancel, receipt).await
    }

    async fn close(&self) -> echo_agent::error::Result<()> {
        if let Some(cancel) = self
            .service_cancel
            .lock()
            .map_err(|_| {
                echo_agent::error::ReactError::Other(
                    "channel service owner unavailable".to_string(),
                )
            })?
            .as_ref()
        {
            cancel.cancel();
        }
        self.input_pump
            .begin_shutdown()
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        // Withdraw the same paired IM request before waiting for its original
        // foreground. Otherwise a provider awaiting an answer can delay close.
        self.hitl.close_now("Original channel service is closing");
        let surface = ChannelSessionCoordinator::surface_id(&self.session_instance);
        if let Some(active) = self.active_turn(&surface) {
            let result = channel_cancel_root(
                &self.admission.foreground_turns,
                active.runtime.execution_scope().workspace_id(),
                &active.conversation_id,
                &active.turn_id,
            )
            .await;
            if !channel_cancel_barrier_complete(
                &self.admission.foreground_turns,
                active.runtime.execution_scope().workspace_id(),
                &active.conversation_id,
                &active.turn_id,
                &result,
            ) {
                return Err(echo_agent::error::ReactError::Other(
                    "original channel foreground cancellation is not settled".to_string(),
                ));
            }
        }
        Ok(())
    }

    async fn reply(
        &self,
        _msg: echo_agent::channels::OutboundMessage,
    ) -> echo_agent::error::Result<()> {
        // 实际发送由插件 wrapper（QqMessageHandler / FeishuMessageHandler）的 reply 承担
        //（wrapper 拦截 reply -> send_tx -> IM API）。inner reply 保持 no-op，
        // 与原 AgentChannelHandler::reply 一致。
        Ok(())
    }
}

#[cfg(feature = "channels")]
pub(super) fn channel_immediate_response<'a>(
    message: &echo_agent::channels::InboundMessage,
    text: impl Into<String>,
) -> ChannelHandlerResponse<'a> {
    ChannelHandlerResponse::Immediate {
        correlation: input_pump::ChannelReplyCorrelation::from_inbound(message),
        text: text.into(),
    }
}
