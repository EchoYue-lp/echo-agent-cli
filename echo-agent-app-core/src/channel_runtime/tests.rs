//! 06c：`channel_runtime::tests` 原样搬移（模块名与选择器不变；测试体不改）。

#[cfg(feature = "channels")]
use super::{
    ChannelHumanLoopProvider, ChannelHumanLoopResolution, ChannelRenderEvent,
    drive_with_channel_prompts,
};
#[cfg(feature = "channels")]
use std::sync::Arc;
#[cfg(feature = "channels")]
struct SessionIdentityProbe;

#[cfg(feature = "channels")]
fn native_commentary_block(
    text: impl Into<String>,
    sequence: u64,
) -> echo_agent::agent::AgentEvent {
    echo_agent::agent::AgentEvent::AssistantMessage {
        block: echo_agent::agent::AssistantMessageBlock {
            provider_source: None,
            block_id: format!("native-consumer-block-{sequence}"),
            request_id: "native-consumer-request".to_string(),
            sequence,
            phase: echo_agent::agent::AssistantPhase::Commentary,
            delta: text.into(),
            complete: true,
            provider: Some("native-consumer-fixture".to_string()),
            reasoning: None,
        },
    }
}

#[cfg(feature = "channels")]
fn native_commentary_event(
    sequence: u64,
    text: impl Into<String>,
) -> echo_agent::error::Result<crate::chat_driver::ChatDriverEvent> {
    let identity =
        echo_agent::agent::EventIdentity::new("native-consumer-stream", "native-consumer-turn")?;
    Ok(crate::chat_driver::ChatDriverEvent::Agent(Box::new(
        echo_agent::agent::EventEnvelope::new(
            &identity,
            sequence,
            None,
            native_commentary_block(text, sequence),
        )?,
    )))
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn completed_service_work_is_idle_and_preserves_original_failure() -> Result<(), String> {
    let coordinator = super::ChannelSessionCoordinator::new();
    let (completed, observed) = tokio::sync::oneshot::channel();
    coordinator
        .input_pump_tasks
        .lock()
        .map_err(|_| "service owner unavailable")?
        .tasks
        .lock()
        .map_err(|_| "service JoinSet unavailable")?
        .spawn(async move {
            let _ = completed.send(());
            Err("original service failure".to_string())
        });
    observed.await.map_err(|error| error.to_string())?;
    // 空闲观察收割已完成的原任务，无需等待调用者尚未发起的 shutdown。
    assert!(!coordinator.has_pending_service_work()?);
    let receipt = coordinator.observe_input_pump_settlement().await?;
    assert_eq!(receipt.failures, vec!["original service failure"]);
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn recovery_claims_have_one_owner_per_transport_epoch() -> Result<(), String> {
    let claims = std::sync::Mutex::new(super::ChannelRecoveryClaims::default());
    let identity = crate::conversation_input::ConversationInputIdentity {
        address: crate::conversation_input::ConversationInputAddress {
            workspace_id: "global".to_string(),
            conversation_id: "conversation".to_string(),
        },
        input_id: "input".to_string(),
        revision: 1,
        payload_sha256: "payload".to_string(),
    };
    assert!(super::ChannelSessionCoordinator::claim_recovery_identity(
        &claims, 7, &identity,
    )?);
    assert!(!super::ChannelSessionCoordinator::claim_recovery_identity(
        &claims, 7, &identity,
    )?);
    assert!(super::ChannelSessionCoordinator::claim_recovery_identity(
        &claims, 8, &identity,
    )?);
    Ok(())
}

#[cfg(feature = "channels")]
#[async_trait::async_trait]
impl echo_agent::channels::MessageHandler for SessionIdentityProbe {
    async fn handle(
        &self,
        message: echo_agent::channels::InboundMessage,
    ) -> echo_agent::error::Result<echo_agent::channels::OutboundMessage> {
        Ok(echo_agent::channels::OutboundMessage::new(
            &message.channel_id,
            message.reply_target(),
            message.chat_type,
            "ok",
        ))
    }

    async fn reply(
        &self,
        _message: echo_agent::channels::OutboundMessage,
    ) -> echo_agent::error::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "channels")]
struct ChannelTestSink;

#[cfg(feature = "channels")]
impl crate::chat_driver::ChatSink for ChannelTestSink {
    fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
        true
    }
}

#[cfg(feature = "channels")]
struct SharedChannelHandler(Arc<super::AppChannelMessageHandler>);

#[cfg(feature = "channels")]
#[async_trait::async_trait]
impl echo_agent::channels::MessageHandler for SharedChannelHandler {
    async fn handle(
        &self,
        msg: echo_agent::channels::InboundMessage,
    ) -> echo_agent::error::Result<echo_agent::channels::OutboundMessage> {
        echo_agent::channels::MessageHandler::handle(self.0.as_ref(), msg).await
    }
    async fn reply(
        &self,
        msg: echo_agent::channels::OutboundMessage,
    ) -> echo_agent::error::Result<()> {
        echo_agent::channels::MessageHandler::reply(self.0.as_ref(), msg).await
    }
    fn has_pending_work(&self) -> bool {
        echo_agent::channels::MessageHandler::has_pending_work(self.0.as_ref())
    }
    fn bind_durable_ingress(
        &self,
        cancel: echo_agent::agent::CancellationToken,
    ) -> echo_agent::error::Result<()> {
        echo_agent::channels::MessageHandler::bind_durable_ingress(self.0.as_ref(), cancel)
    }
    async fn close(&self) -> echo_agent::error::Result<()> {
        echo_agent::channels::MessageHandler::close(self.0.as_ref()).await
    }
    async fn admit_with_ingress(
        &self,
        msg: echo_agent::channels::InboundMessage,
        cancel: echo_agent::agent::CancellationToken,
        receipt: echo_agent::channels::ChannelIngressReceipt,
    ) -> echo_agent::error::Result<()> {
        echo_agent::channels::MessageHandler::admit_with_ingress(
            self.0.as_ref(),
            msg,
            cancel,
            receipt,
        )
        .await
    }
}

#[cfg(feature = "channels")]
async fn seed_absent_weixin_context(
    store: &dyn echo_agent::memory::Store,
    generation: &str,
    message_id: &str,
) -> anyhow::Result<()> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    let account = URL_SAFE_NO_PAD.encode("account");
    let generation = URL_SAFE_NO_PAD.encode(generation);
    let key = format!(
        "message-context:{:x}",
        Sha256::digest(serde_json::to_vec(&("peer", message_id))?)
    );
    store
        .put(
            &["weixin-protocol-v1", &account, &generation],
            &key,
            serde_json::json!({"peer":"peer", "message_id":message_id, "context":null}),
        )
        .await?;
    Ok(())
}

#[cfg(feature = "channels")]
struct DurableAdmissionSink;
#[cfg(feature = "channels")]
impl crate::chat_driver::ChatSink for DurableAdmissionSink {
    fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
        true
    }
}

#[cfg(feature = "channels")]
struct DurableAdmissionRouteFixture {
    _directory: tempfile::TempDir,
    _resource_scope: Arc<crate::runtime::ApplicationLifecycleRetention>,
    state: Arc<crate::state::AppState>,
    store: Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
    llm: Arc<ChannelCancellationBarrierLlmClient>,
    agent: echo_agent::agent::AgentHandle,
    foreground: crate::foreground_turn::ForegroundTurnControl,
    sessions: echo_agent::channels::SessionHandler,
    coordinator: Arc<super::ChannelSessionCoordinator>,
    root: tokio::task::JoinHandle<
        Result<crate::chat_driver::TurnOutcome, crate::chat_driver::ChatTurnError>,
    >,
    cancel: echo_agent::agent::CancellationToken,
    conversation: String,
    root_turn: String,
    run_id: String,
    target: String,
    protocol_store: Arc<echo_agent::memory::InMemoryStore>,
    _channel: echo_agent::channels::weixin::WeixinChannel,
}

#[cfg(feature = "channels")]
impl DurableAdmissionRouteFixture {
    async fn new(surface: crate::foreground_turn::ForegroundTurnSurface) -> anyhow::Result<Self> {
        use echo_agent::channels::{
            ChatType, InboundMessage, MessageHandler, SessionConfig, SessionHandler,
            channel_ingress_receipt,
        };
        let directory = tempfile::tempdir()?;
        let llm = Arc::new(ChannelCancellationBarrierLlmClient::new());
        let (conversations, runtime_state) = super::test_channel_stores(directory.path())?;
        let primary = echo_agent::agent::AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("durable-admission-root")
                .llm_client(llm.clone())
                .conversation_store(conversations.clone())
                .state_store(runtime_state.clone())
                .build()?,
        );
        let pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(primary.clone(), None, None, 4, false).await,
        );
        pool.set_llm_client_override_for_test(llm.clone()).await;
        let store = Arc::new(
            crate::tasks::task_runtime::TaskRuntimeStore::open_for_workspace(
                directory.path().join("tasks"),
                "global",
            )?,
        );
        let mut state = crate::state::AppState::from_shared(
            primary,
            None,
            Arc::new(crate::hitl::HitlDispatcher::new()),
            Some(conversations),
            Some(runtime_state),
            Default::default(),
            Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
                directory.path().join("mcp.json"),
                Default::default(),
            )),
            crate::product_data_io::ProductDataIoService::new(),
        )?;
        state.tasks.runtime = Some(store.clone());
        state.storage.chat_events = Arc::new(crate::chat_event_log::ChatEventLog::open(
            directory.path().join("chat"),
            Default::default(),
        )?);
        state.workspace.global_execution_root = directory.path().join("product-data");
        std::fs::create_dir_all(&state.workspace.global_execution_root)?;
        state.set_pool(pool.clone());
        let resource_scope =
            crate::runtime::ApplicationLifecycleRetention::resource_scope_for_test();
        store.bind_lifecycle_retention(&resource_scope);
        pool.bind_lifecycle_retention(&resource_scope);
        state
            .workspace
            .runtimes
            .bind_lifecycle_retention(&resource_scope);
        state
            .session
            .foreground_turns
            .bind_lifecycle_retention(&resource_scope);
        let state = Arc::new(state);
        let runtime = state.workspace_access().current_control_runtime().await?;
        let foreground = state.session.foreground_turns.clone();
        let coordinator = Arc::new(super::ChannelSessionCoordinator::new());
        coordinator.bind_lifecycle_retention(Arc::downgrade(&resource_scope));
        let original_service = echo_agent::agent::CancellationToken::new();
        *coordinator
            .ingress_service_cancel
            .lock()
            .map_err(|_| anyhow::anyhow!("原service binding不可用"))? =
            Some(original_service.clone());
        let protocol_store = Arc::new(echo_agent::memory::InMemoryStore::new());
        let target = echo_agent::channels::weixin::encode_target("account", "peer")?;
        let channel = echo_agent::channels::weixin::WeixinChannel::new(
            echo_agent::channels::weixin::WeixinConfig {
                credentials: echo_agent::channels::weixin::WeixinCredentials {
                    account_id: "account".into(),
                    bot_token: "offline-fixture".into(),
                    base_url: "https://example.invalid".into(),
                    user_id: "peer".into(),
                    generation: "durable-admission-generation".into(),
                },
                store: protocol_store.clone(),
            },
        )?;
        let delivery = channel
            .delivery_handle()
            .ok_or_else(|| anyhow::anyhow!("原Weixin producer handle缺失"))?;
        let captured = Arc::new(std::sync::Mutex::new(None));
        let factory_capture = captured.clone();
        let factory_state = state.clone();
        let factory_foreground = foreground.clone();
        let factory_coordinator = coordinator.clone();
        let factory_runtime = runtime.clone();
        let sessions = SessionHandler::new(
            SessionConfig::default().with_reset_commands(Vec::new()),
            move |instance: &echo_agent::channels::ChannelSessionInstance| {
                let handler = Arc::new(
                    super::AppChannelMessageHandler::new(
                        factory_state.clone(),
                        Arc::new(crate::webhook::WebhookEmitter::new()),
                        factory_foreground.clone(),
                        instance.clone(),
                        factory_coordinator.clone(),
                    )
                    .with_bound_control_runtime(factory_runtime.clone())
                    .with_weixin_delivery(delivery.clone())
                    .with_weixin_credential_identity("account", "durable-admission-generation"),
                );
                *factory_capture
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(handler.clone());
                Box::new(SharedChannelHandler(handler)) as Box<dyn MessageHandler>
            },
        )
        .with_durable_ingress();
        sessions.bind_durable_ingress(original_service)?;
        let (publisher, receipt) = channel_ingress_receipt();
        sessions
            .admit_with_ingress(
                InboundMessage::new(
                    "weixin",
                    &target,
                    &target,
                    ChatType::Direct,
                    "",
                    "bootstrap-empty",
                ),
                echo_agent::agent::CancellationToken::new(),
                publisher,
            )
            .await?;
        let bootstrap = tokio::time::timeout(std::time::Duration::from_secs(2), receipt)
            .await
            .map_err(|error| {
                anyhow::anyhow!("durable fixture original bootstrap receipt deadline: {error}")
            })??;
        if bootstrap != echo_agent::channels::ChannelIngressDisposition::TerminalRejected {
            sessions.close().await?;
            return Err(anyhow::anyhow!("空初始化消息没有按真实入口拒绝"));
        }
        let handler = captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| anyhow::anyhow!("原SessionHandler未构造应用handler"))?;
        let conversation =
            super::AppChannelMessageHandler::conversation_id("weixin", &target, &target);
        let agent_conversation = super::AppChannelMessageHandler::agent_conversation_id(
            &conversation,
            &handler.session_instance.incarnation_id(),
        );
        let execution = pool
            .acquire(&agent_conversation)
            .await
            .map_err(anyhow::Error::msg)?;
        let agent = execution.agent();
        // GUI/Channel 夹具默认并行运行，共享进程 turn registry，原轮次必须各有身份。
        let root_turn = format!("durable-admission-original-root:{}", uuid::Uuid::new_v4());
        let run_id = crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(&root_turn);
        let lease = runtime
            .begin_turn(&foreground, surface, &conversation, root_turn.clone())
            .await?;
        let cancel = lease.cancellation_token();
        let input_service = runtime.conversation_inputs();
        let input_address = crate::conversation_input::ConversationInputAddress {
            workspace_id: runtime.execution_scope().workspace_id().to_owned(),
            conversation_id: conversation.clone(),
        };
        let initial_text = "原根轮次仅等取消";
        let initial_input_id = format!("durable-admission-initial:{}", uuid::Uuid::new_v4());
        let source = if surface == crate::foreground_turn::ForegroundTurnSurface::Channel {
            crate::conversation_input::ConversationInputSource::Channel
        } else {
            crate::conversation_input::ConversationInputSource::Gui
        };
        let submitted = if source == crate::conversation_input::ConversationInputSource::Channel {
            seed_absent_weixin_context(
                protocol_store.as_ref(),
                "durable-admission-generation",
                &initial_input_id,
            )
            .await?;
            input_service
                .submit_channel(
                    input_address.clone(),
                    initial_input_id.clone(),
                    initial_text.to_owned(),
                    Vec::new(),
                    None,
                    crate::conversation_input::ChannelInputBinding {
                        version: 1,
                        channel_id: "weixin".into(),
                        account_id: "account".into(),
                        credential_generation: "durable-admission-generation".into(),
                        peer_id: "peer".into(),
                        provider_message_id: initial_input_id,
                        workspace_generation: runtime.workspace_generation().to_string(),
                        context: crate::conversation_input::FrozenChannelContext::Absent,
                        execution: crate::conversation_input::ChannelExecutionIntent::Chat,
                    },
                )
                .await?
        } else {
            input_service
                .submit(
                    input_address.clone(),
                    initial_input_id,
                    initial_text.to_owned(),
                    Vec::new(),
                )
                .await?
        };
        let initial_projection = input_service
            .dispatch_selected(
                submitted.identity.clone(),
                submitted.queue_revision,
                root_turn.clone(),
            )
            .await?;
        let initial_attempt = initial_projection
            .active_attempt
            .clone()
            .ok_or_else(|| anyhow::anyhow!("原初始输入attempt缺失"))?;
        let input_source = state
            .conversations()
            .bind_user_input_target(&runtime, source, &initial_projection, &run_id, &root_turn)
            .await
            .map_err(anyhow::Error::msg)?;
        let observed_service = input_service.clone();
        let observed_attempt = initial_attempt.clone();
        let observer: crate::chat_driver::InputReceiptObserver = Arc::new(move |receipt| {
            let service = observed_service.clone();
            let attempt = observed_attempt.clone();
            Box::pin(async move {
                service
                    .observe_turn_input_through_drain(attempt, receipt)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
        });
        let terminal_service = input_service.clone();
        let terminal_attempt = initial_attempt;
        let terminal = move |outcome| {
            let service = terminal_service.clone();
            let attempt = terminal_attempt.clone();
            async move {
                service
                    .settle_attempt(&attempt, &outcome)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            }
        };
        let resources = Arc::new(crate::chat_resources::ChatResources {
            notification_source: None,
            execution_scope: runtime.execution_scope().clone(),
            workspace_io_receipt: Some(runtime.workspace_io_receipt()),
            pool: Some(pool),
            store: Some(store.clone()),
            sink: Arc::new(DurableAdmissionSink),
            webhook_emitter: None,
            conv_id: Some(conversation.clone()),
            root_message_id: root_turn.clone(),
            attachments: Vec::new(),
            cancel: cancel.clone(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        });
        let root_agent = agent.clone();
        let root = tokio::spawn(async move {
            let held = Arc::new(std::sync::Mutex::new(Some(execution)));
            lease.retain_execution(held.clone());
            let turn = crate::prepared_turn::PreparedUserTurn {
                instruction: "原根轮次仅等取消".into(),
                resources: Vec::new(),
                authorship: crate::prepared_turn::InstructionAuthorship::User,
                agent_input: None,
            };
            crate::chat_driver::with_foreground_pool_execution(
                Arc::downgrade(&held),
                crate::foreground_turn::drive_foreground_chat_with_source_ingress(
                    lease,
                    &root_agent,
                    &turn,
                    resources,
                    None,
                    Some(input_source),
                    observer,
                    terminal,
                ),
            )
            .await
        });
        let ready = async {
            llm.wait_started().await;
            // Drain the actual initial input before injecting the following
            // steer fault; use the original model-start deadline for both.
            loop {
                let frontier = input_service.list(&input_address).await?;
                if !frontier
                    .items
                    .iter()
                    .any(|item| item.receipt.identity == submitted.identity)
                {
                    break Ok::<_, crate::conversation_input::ConversationInputError>(());
                }
                tokio::task::yield_now().await;
            }
        };
        let ready_result = tokio::time::timeout(std::time::Duration::from_secs(3), ready).await;
        if !matches!(&ready_result, Ok(Ok(()))) {
            let error = format!("{ready_result:?}");
            let source_started = llm.started.load(std::sync::atomic::Ordering::Acquire);
            let model_calls = llm.calls.load(std::sync::atomic::Ordering::Acquire);
            let driver_finished = root.is_finished();
            let foreground_present = foreground
                .snapshot_scoped(
                    runtime.execution_scope().workspace_id(),
                    surface,
                    &conversation,
                )
                .is_some();
            let run_active = store.is_run_active(&run_id);
            cancel.cancel();
            let original_outcome = root.await;
            let original_close = sessions.close().await;
            return Err(anyhow::anyhow!(
                "durable fixture original model-start deadline: {error}; started={source_started}; calls={model_calls}; driver_finished={driver_finished}; foreground_present={foreground_present}; run_active={run_active}; root={original_outcome:?}; close={original_close:?}"
            ));
        }
        if surface == crate::foreground_turn::ForegroundTurnSurface::Channel {
            let surface_id =
                super::ChannelSessionCoordinator::surface_id(&handler.session_instance);
            if let Err(error) = handler.publish_active_turn(
                &surface_id,
                &conversation,
                &agent_conversation,
                &runtime,
                &root_turn,
            ) {
                cancel.cancel();
                let _ = root.await;
                let _ = sessions.close().await;
                return Err(anyhow::anyhow!(error));
            }
        }
        Ok(Self {
            _directory: directory,
            _resource_scope: resource_scope,
            state,
            store,
            llm,
            agent,
            foreground,
            sessions,
            coordinator,
            root,
            cancel,
            conversation,
            root_turn,
            run_id,
            target,
            protocol_store,
            _channel: channel,
        })
    }

    async fn close(self) -> anyhow::Result<()> {
        use echo_agent::channels::MessageHandler;
        self.cancel.cancel();
        let root = self.root.await;
        let sessions = self.sessions.close().await;
        let admission = self.coordinator.begin_input_pump_shutdown();
        let pumps = self.coordinator.observe_input_pump_settlement().await;
        root?.map_err(|error| anyhow::anyhow!(error.to_string()))?;
        sessions?;
        admission.map_err(anyhow::Error::msg)?;
        pumps.map_err(anyhow::Error::msg)?;
        Ok(())
    }
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn actual_gui_shared_consumer_barrier_fault_never_calls_mailbox_and_retains_original_target()
-> anyhow::Result<()> {
    use crate::conversation_input::{
        ConversationInputAddress, ConversationInputPhase, ConversationInputSource,
    };
    use crate::tasks::task_runtime::RuntimeEventKind;
    let fixture =
        DurableAdmissionRouteFixture::new(crate::foreground_turn::ForegroundTurnSurface::Gui)
            .await?;
    let result = async {
        let service = fixture.state.storage.conversation_inputs();
        let address = ConversationInputAddress {
            workspace_id: "global".into(),
            conversation_id: fixture.conversation.clone(),
        };
        let saved = service
            .submit(
                address.clone(),
                "gui-barrier-input".into(),
                "原GUI追加输入不得丢失🧭".into(),
                Vec::new(),
            )
            .await?;
        let started = service
            .dispatch_selected(
                saved.identity,
                saved.queue_revision,
                fixture.root_turn.clone(),
            )
            .await?;
        let attempt = started
            .active_attempt
            .clone()
            .ok_or_else(|| anyhow::anyhow!("原GUI attempt缺失"))?;
        fixture
            .store
            .fail_next_input_acceptance_commit_for_test(&fixture.run_id)?;
        let delivered = fixture
            .state
            .conversations()
            .steer_user_input_for_active_turn(
                &fixture.foreground,
                ConversationInputSource::Gui,
                &started,
                &fixture.agent,
                echo_agent::prelude::Message::user("原GUI追加输入不得丢失🧭".to_string()),
            )
            .await;
        let rejected = delivered.is_err();
        let observed = service
            .observe_durable_steer_through_drain(attempt.clone(), delivered)
            .await?;
        let again = fixture
            .state
            .conversations()
            .steer_user_input_for_active_turn(
                &fixture.foreground,
                ConversationInputSource::Gui,
                &started,
                &fixture.agent,
                echo_agent::prelude::Message::user("原GUI追加输入不得丢失🧭".to_string()),
            )
            .await;
        let frontier = service.list(&address).await?;
        let item = frontier
            .items
            .first()
            .ok_or_else(|| anyhow::anyhow!("原GUI输入丢失"))?;
        Ok::<_, anyhow::Error>((
            rejected,
            again.is_err(),
            observed.phase,
            item.payload.text.clone(),
            item.task_target.clone(),
            attempt.observation.mailbox_invocations(),
            fixture.llm.calls.load(std::sync::atomic::Ordering::Acquire),
            fixture
                .store
                .list_events(&fixture.run_id, 0)?
                .iter()
                .filter(|event| event.event_type == RuntimeEventKind::RunInputAccepted)
                .count(),
        ))
    }
    .await;
    let expected_run = fixture.run_id.clone();
    let cleanup = fixture.close().await;
    let (rejected, retry_rejected, phase, text, target, mailbox, models, accepted) = result?;
    cleanup?;
    assert!(rejected && retry_rejected);
    assert_eq!(phase, ConversationInputPhase::RecoveryRequired);
    assert_eq!(text, "原GUI追加输入不得丢失🧭");
    assert_eq!(
        target.as_ref().map(|target| target.run_id.as_str()),
        Some(expected_run.as_str())
    );
    assert_eq!(mailbox, 0);
    assert_eq!(models, 1);
    assert_eq!(accepted, 1);
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn actual_session_handler_barrier_fault_retains_input_without_new_model_or_mailbox_acceptance()
-> anyhow::Result<()> {
    use crate::conversation_input::{ConversationInputAddress, ConversationInputPhase};
    use crate::tasks::task_runtime::RuntimeEventKind;
    use echo_agent::channels::{ChatType, InboundMessage, MessageHandler, channel_ingress_receipt};
    let fixture =
        DurableAdmissionRouteFixture::new(crate::foreground_turn::ForegroundTurnSurface::Channel)
            .await?;
    let result=async {
            fixture.store.fail_next_input_acceptance_commit_for_test(&fixture.run_id)?;
            seed_absent_weixin_context(fixture.protocol_store.as_ref(),"durable-admission-generation","im-barrier-input").await?;
            let message=InboundMessage::new("weixin",&fixture.target,&fixture.target,ChatType::Direct,"/steer 真实IM追加输入🧭","im-barrier-input");
            let (publisher,receipt)=channel_ingress_receipt();
            fixture.sessions.admit_with_ingress(message.clone(),echo_agent::agent::CancellationToken::new(),publisher).await?;
            let source_receipt=tokio::time::timeout(std::time::Duration::from_secs(2),receipt).await??;
            let address=ConversationInputAddress {workspace_id:"global".into(),conversation_id:fixture.conversation.clone()};
            let item=tokio::time::timeout(std::time::Duration::from_secs(3),async {
                loop {
                    let frontier=fixture.state.storage.conversation_inputs().list(&address).await?;
                    if let Some(item)=frontier.items.into_iter().find(|item|item.receipt.phase==ConversationInputPhase::RecoveryRequired) {
                        break Ok::<_,crate::conversation_input::ConversationInputError>(item);
                    }
                    tokio::task::yield_now().await;
                }
            }).await??;
            let (duplicate,receipt)=channel_ingress_receipt();
            fixture.sessions.admit_with_ingress(message,echo_agent::agent::CancellationToken::new(),duplicate).await?;
            let duplicate_source=tokio::time::timeout(std::time::Duration::from_secs(2),receipt).await??;
            let log=fixture.state.storage.chat_events.replay("global",Some(&fixture.conversation),&fixture.root_turn,0)?;
            let run_events = fixture.store.list_events(&fixture.run_id, 0)?;
            let initial_input: crate::tasks::task_runtime::RunInputSnapshot = serde_json::from_value(
                run_events.iter().find(|event| event.event_type == RuntimeEventKind::RunInputAccepted)
                    .and_then(|event| event.payload.get("input_snapshot")).cloned()
                    .ok_or_else(|| anyhow::anyhow!("原初始输入准入快照缺失"))?
            )?;
            // The original root is now a real accepted input. Count only the
            // rejected steer against zero, and verify that root's own one fact.
            let mailbox=log.events.iter().filter(|event|matches!(&event.payload,crate::chat_driver::ChatDriverEvent::InputLifecycle(fact)
                if matches!(fact.as_ref(),crate::conversation_input::ConversationInputFact::MailboxAccepted{attempt,..}
                    if attempt.identity == item.receipt.identity))).count();
            let initial_mailbox=log.events.iter().filter(|event|matches!(&event.payload,crate::chat_driver::ChatDriverEvent::InputLifecycle(fact)
                if matches!(fact.as_ref(),crate::conversation_input::ConversationInputFact::MailboxAccepted{attempt,..}
                    if attempt.identity == initial_input.identity && attempt.turn_id == fixture.root_turn))).count();
            let all_mailboxes=log.events.iter().filter(|event|matches!(&event.payload,crate::chat_driver::ChatDriverEvent::InputLifecycle(fact)
                if matches!(fact.as_ref(),crate::conversation_input::ConversationInputFact::MailboxAccepted{..}))).count();
            let physical_mailbox=item.active_attempt.as_ref().ok_or_else(||anyhow::anyhow!("原IM attempt观察缺失"))?.observation.mailbox_invocations();
            Ok::<_,anyhow::Error>((item.payload.text,item.task_target,mailbox,initial_mailbox,all_mailboxes,physical_mailbox,source_receipt,duplicate_source,
                fixture.llm.calls.load(std::sync::atomic::Ordering::Acquire),
                fixture.store.list_events(&fixture.run_id,0)?.iter().filter(|event|event.event_type==RuntimeEventKind::RunInputAccepted).count()))
        }.await;
    let expected_run = fixture.run_id.clone();
    let cleanup = fixture.close().await;
    let (
        text,
        target,
        mailbox,
        initial_mailbox,
        all_mailboxes,
        physical_mailbox,
        source_receipt,
        duplicate_source,
        models,
        accepted,
    ) = result?;
    cleanup?;
    assert_eq!(
        source_receipt,
        echo_agent::channels::ChannelIngressDisposition::DurableInput
    );
    assert_eq!(
        duplicate_source,
        echo_agent::channels::ChannelIngressDisposition::DurableInput
    );
    assert_eq!(physical_mailbox, 0);
    assert_eq!(text, "/steer 真实IM追加输入🧭");
    assert_eq!(
        target.as_ref().map(|target| target.run_id.as_str()),
        Some(expected_run.as_str())
    );
    assert_eq!(mailbox, 0);
    assert_eq!(initial_mailbox, 1);
    assert_eq!(all_mailboxes, initial_mailbox);
    assert_eq!(models, 1);
    assert_eq!(accepted, 1);
    Ok(())
}

#[cfg(feature = "channels")]
struct WeixinEffectFixture {
    _directory: tempfile::TempDir,
    _sessions: echo_agent::channels::SessionHandler,
    state: Arc<crate::state::AppState>,
    runtime: crate::state::ScopedChatRuntime,
    foreground: crate::foreground_turn::ForegroundTurnControl,
    coordinator: Arc<super::ChannelSessionCoordinator>,
    target: String,
    conversation: String,
}

#[cfg(feature = "channels")]
impl WeixinEffectFixture {
    async fn new() -> anyhow::Result<Self> {
        Self::from_directory(tempfile::tempdir()?).await
    }

    async fn from_directory(directory: tempfile::TempDir) -> anyhow::Result<Self> {
        Self::with_agent(
            directory,
            channel_test_agent(std::time::Duration::ZERO).map_err(anyhow::Error::msg)?,
            false,
        )
        .await
    }

    async fn with_agent(
        directory: tempfile::TempDir,
        agent: echo_agent::agent::AgentHandle,
        reflection: bool,
    ) -> anyhow::Result<Self> {
        use echo_agent::channels::{
            ChatType, InboundMessage, MessageHandler, SessionConfig, SessionHandler,
        };
        let (conversations, runtime_state) = super::test_channel_stores(directory.path())?;
        agent
            .write(|agent| {
                agent.set_conversation_store(conversations.clone());
                agent.set_state_store(runtime_state.clone());
            })
            .await;
        let mut state = crate::state::AppState::from_shared(
            agent,
            None,
            Arc::new(crate::hitl::HitlDispatcher::new()),
            Some(conversations),
            Some(runtime_state),
            Default::default(),
            Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
                directory.path().join("mcp.json"),
                echo_agent::mcp::McpConfigFile::default(),
            )),
            crate::product_data_io::ProductDataIoService::new(),
        )?;
        state.storage.chat_events = Arc::new(crate::chat_event_log::ChatEventLog::open(
            directory.path().join("chat-events"),
            crate::chat_event_log::ChatEventRetention::default(),
        )?);
        // Every management command in this fixture uses a private data
        // root; native file effects never touch checkout/user artifacts.
        state.workspace.global_execution_root = directory.path().join("product-data");
        std::fs::create_dir_all(&state.workspace.global_execution_root)?;
        if reflection {
            state = state.with_review_integration(Some(Arc::new(
                crate::evolution::ReviewIntegration::new_scoped(
                    echo_agent::evolution::ReviewConfig::default(),
                    directory.path().join("review"),
                    Arc::new(echo_agent::memory::InMemoryStore::new()),
                    "global".into(),
                    "global".into(),
                ),
            )));
        }
        let state = Arc::new(state);
        let factory_state = state.clone();
        let runtime = state.workspace_access().current_control_runtime().await?;
        let captured = Arc::new(std::sync::Mutex::new(None));
        let captured_for_factory = captured.clone();
        let foreground = crate::foreground_turn::ForegroundTurnControl::default();
        let foreground_for_factory = foreground.clone();
        let bound = runtime.clone();
        let coordinator = Arc::new(super::ChannelSessionCoordinator::new());
        let original_service = echo_agent::agent::CancellationToken::new();
        *coordinator
            .ingress_service_cancel
            .lock()
            .map_err(|_| anyhow::anyhow!("service binding unavailable"))? =
            Some(original_service.clone());
        let factory_coordinator = coordinator.clone();
        let sessions = SessionHandler::new(
            SessionConfig::default().with_reset_commands(Vec::new()),
            move |instance: &echo_agent::channels::ChannelSessionInstance| {
                let handler = Arc::new(
                    super::AppChannelMessageHandler::new(
                        factory_state.clone(),
                        Arc::new(crate::webhook::WebhookEmitter::new()),
                        foreground_for_factory.clone(),
                        instance.clone(),
                        factory_coordinator.clone(),
                    )
                    .with_bound_control_runtime(bound.clone())
                    .with_weixin_credential_identity("account", "effect-generation"),
                );
                *captured_for_factory
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(handler.clone());
                Box::new(SharedChannelHandler(handler)) as Box<dyn MessageHandler>
            },
        )
        .with_durable_ingress();
        sessions.bind_durable_ingress(original_service)?;
        let target = echo_agent::channels::weixin::encode_target("account", "peer")?;
        {
            let (publisher, receipt) = echo_agent::channels::channel_ingress_receipt();
            sessions
                .admit_with_ingress(
                    InboundMessage::new(
                        "weixin",
                        &target,
                        &target,
                        ChatType::Direct,
                        "",
                        "fixture",
                    ),
                    echo_agent::agent::CancellationToken::new(),
                    publisher,
                )
                .await?;
            assert_eq!(
                receipt.await?,
                echo_agent::channels::ChannelIngressDisposition::TerminalRejected
            );
        }
        let _handler = captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| anyhow::anyhow!("real handler missing"))?;
        let conversation =
            super::AppChannelMessageHandler::conversation_id("weixin", &target, &target);
        Ok(Self {
            _directory: directory,
            _sessions: sessions,
            state,
            runtime,
            foreground,
            coordinator,
            target,
            conversation,
        })
    }

    async fn reopen(self) -> anyhow::Result<Self> {
        use echo_agent::channels::MessageHandler;
        self._sessions.close().await?;
        self.coordinator
            .begin_input_pump_shutdown()
            .map_err(anyhow::Error::msg)?;
        self.coordinator
            .observe_input_pump_settlement()
            .await
            .map_err(anyhow::Error::msg)?;
        let Self {
            _directory,
            _sessions,
            state,
            runtime,
            foreground,
            coordinator,
            target: _,
            conversation: _,
        } = self;
        drop(_sessions);
        drop(state);
        drop(runtime);
        drop(foreground);
        drop(coordinator);
        Self::from_directory(_directory).await
    }

    async fn control(
        &self,
        text: &str,
        provider_id: &str,
    ) -> anyhow::Result<Option<echo_agent::channels::ChannelIngressDisposition>> {
        let receipt = self.admit(text, provider_id).await?;
        // Diagnostic text and EOF are deliberately ignored. Only the
        // original effect owner's typed receipt is the test oracle.
        Ok(
            tokio::time::timeout(std::time::Duration::from_secs(2), receipt)
                .await?
                .ok(),
        )
    }

    async fn admit(
        &self,
        text: &str,
        provider_id: &str,
    ) -> anyhow::Result<
        tokio::sync::oneshot::Receiver<echo_agent::channels::ChannelIngressDisposition>,
    > {
        use echo_agent::channels::{
            ChatType, InboundMessage, MessageHandler, channel_ingress_receipt,
        };
        let (publisher, receipt) = channel_ingress_receipt();
        self._sessions
            .admit_with_ingress(
                InboundMessage::new(
                    "weixin",
                    &self.target,
                    &self.target,
                    ChatType::Direct,
                    text,
                    provider_id,
                ),
                echo_agent::agent::CancellationToken::new(),
                publisher,
            )
            .await?;
        Ok(receipt)
    }

    async fn close(&self) -> anyhow::Result<()> {
        use echo_agent::channels::MessageHandler;
        self._sessions.close().await?;
        self.coordinator
            .begin_input_pump_shutdown()
            .map_err(anyhow::Error::msg)?;
        self.coordinator
            .observe_input_pump_settlement()
            .await
            .map_err(anyhow::Error::msg)?;
        self.foreground.shutdown().await?;
        Ok(())
    }
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn durable_reflect_admits_before_llm_and_close_joins_original_effect() -> anyhow::Result<()> {
    use echo_agent::channels::ChannelIngressDisposition;
    let llm = Arc::new(
        echo_agent::testing::MockLlmClient::new()
            .with_response("A durable reflection")
            .with_delay(std::time::Duration::from_secs(3)),
    );
    let agent = echo_agent::agent::AgentHandle::new(
        echo_agent::agent::ReactAgentBuilder::new()
            .model("native-reflection")
            .llm_client(llm.clone())
            .build()?,
    );
    let fixture =
        Arc::new(WeixinEffectFixture::with_agent(tempfile::tempdir()?, agent, true).await?);
    let mut receipt = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        fixture.admit("/reflect", "owned-reflection"),
    )
    .await??;
    assert!(matches!(
        receipt.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while llm.call_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(
        fixture
            .coordinator
            .has_pending_service_work()
            .map_err(anyhow::Error::msg)?
    );
    let closer = fixture.clone();
    let first_close = tokio::spawn(async move { closer.close().await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let started = fixture
                .coordinator
                .input_pump_tasks
                .lock()
                .map_err(|_| anyhow::anyhow!("service settlement unavailable"))?
                .settlement
                .is_some();
            if started {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    // Drop an actual close observer after the original producer is owned.
    // The retry joins that SAME producer and native memory write.
    first_close.abort();
    assert!(matches!(first_close.await, Err(error) if error.is_cancelled()));
    assert!(
        fixture
            .coordinator
            .has_pending_service_work()
            .map_err(anyhow::Error::msg)?
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), fixture.close()).await??;
    assert_eq!(receipt.await?, ChannelIngressDisposition::ControlHandled);
    assert_eq!(llm.call_count(), 1);
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn retired_workflow_control_rejects_without_catalog_or_execution_and_replays()
-> anyhow::Result<()> {
    use echo_agent::channels::ChannelIngressDisposition;
    let directory = tempfile::tempdir()?;
    let catalog = directory.path().join("workflows.json");
    let original_catalog = b"{retired application catalog must remain untouched";
    std::fs::write(&catalog, original_catalog)?;
    let model = Arc::new(
        echo_agent::testing::MockLlmClient::new()
            .with_model_name("retired-workflow-control")
            .with_response("must not execute a retired workflow"),
    );
    let agent = echo_agent::agent::AgentHandle::new(
        echo_agent::agent::ReactAgentBuilder::new()
            .model("retired-workflow-control")
            .llm_client(model.clone())
            .enable_tools()
            .build()?,
    );
    fn execution_counts(
        database: &echo_agent::sqlite::SqliteDatabase,
    ) -> echo_agent::error::Result<(i64, i64)> {
        database.read_blocking(None, |connection| {
            let runs = connection
                .query_row("SELECT COUNT(*) FROM echo_product_task_run", [], |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            let tools = connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_product_tool_execution",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok((runs, tools))
        })
    }
    let fixture = WeixinEffectFixture::with_agent(directory, agent, false).await?;
    let before = execution_counts(&fixture.state.storage.business_database)?;
    let run = "/workflow run retired-router {\"original_input\":true}";
    for (command, provider_id) in [
        ("/workflow", "retired-workflow"),
        ("/workflow list", "retired-workflow-list"),
        (
            "/workflow create route @missing-definition.yaml",
            "retired-workflow-create",
        ),
        ("/workflow show retired-router", "retired-workflow-show"),
        ("/workflow delete retired-router", "retired-workflow-delete"),
        (run, "owned-workflow"),
    ] {
        assert_eq!(
            fixture.control(command, provider_id).await?,
            Some(ChannelIngressDisposition::TerminalRejected)
        );
        assert_eq!(
            fixture.control(command, provider_id).await?,
            Some(ChannelIngressDisposition::TerminalRejected)
        );
        assert!(
            !fixture
                .coordinator
                .has_pending_service_work()
                .map_err(anyhow::Error::msg)?
        );
    }
    assert_eq!(model.call_count(), 0);
    assert_eq!(
        execution_counts(&fixture.state.storage.business_database)?,
        before
    );
    assert_eq!(std::fs::read(&catalog)?, original_catalog);
    let reopened = fixture.reopen().await?;
    assert_eq!(
        reopened.control(run, "owned-workflow").await?,
        Some(ChannelIngressDisposition::TerminalRejected)
    );
    assert!(
        !reopened
            .coordinator
            .has_pending_service_work()
            .map_err(anyhow::Error::msg)?
    );
    assert_eq!(
        execution_counts(&reopened.state.storage.business_database)?,
        before
    );
    assert_eq!(std::fs::read(&catalog)?, original_catalog);
    reopened.close().await?;
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn reset_and_compact_busy_are_not_handled_and_same_provider_id_can_retry()
-> anyhow::Result<()> {
    for command in ["/reset", "/compact"] {
        let fixture = WeixinEffectFixture::new().await?;
        // The original channel inspector excludes GUI turns, but actual
        // foreground admission is cross-surface. This deterministically reaches
        // the REAL reset/compact Busy branches without cancellation first.
        let gui = fixture.foreground.begin_scoped(
            fixture.runtime.execution_scope().workspace_id(),
            crate::foreground_turn::ForegroundTurnSurface::Gui,
            &fixture.conversation,
            "gui-still-running",
        )?;
        let provider_id = format!("busy:{command}");
        assert!(fixture.control(command, &provider_id).await?.is_none());
        // If the first diagnostic/EOF were incorrectly Handled or Unknown,
        // replay would produce Handled/RecoveryRequired instead of another
        // proven no-admission deferral of this exact ID.
        assert!(fixture.control(command, &provider_id).await?.is_none());
        assert!(!gui.cancellation_token().is_cancelled());
        gui.settle_after_observers(crate::chat_driver::TurnOutcome::Completed)
            .await?;
    }
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn reset_cancel_observation_is_recovery_required_and_never_handled() -> anyhow::Result<()> {
    use echo_agent::channels::ChannelIngressDisposition;
    let fixture = WeixinEffectFixture::new().await?;
    let lease = fixture.foreground.begin_scoped(
        fixture.runtime.execution_scope().workspace_id(),
        crate::foreground_turn::ForegroundTurnSurface::Channel,
        &fixture.conversation,
        "original-not-settled",
    )?;
    lease.retain_observation(crate::chat_driver::ChatTurnError::Observation {
        run_id: "original-run".to_string(),
        execution_id: Some("physical-execution".to_string()),
    });
    assert_eq!(
        fixture.control("/reset", "reset-after-observation").await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    assert_eq!(
        fixture.control("/reset", "reset-after-observation").await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    assert!(lease.cancellation_token().is_cancelled());
    assert!(
        fixture
            .foreground
            .snapshot_scoped(
                fixture.runtime.execution_scope().workspace_id(),
                crate::foreground_turn::ForegroundTurnSurface::Channel,
                &fixture.conversation
            )
            .is_some()
    );
    assert!(matches!(
        lease
            .settle_after_observers(crate::chat_driver::TurnOutcome::Cancelled)
            .await,
        Err(crate::foreground_turn::ForegroundTurnError::DriverSettlement(_))
    ));
    assert!(
        fixture
            .foreground
            .snapshot_scoped(
                fixture.runtime.execution_scope().workspace_id(),
                crate::foreground_turn::ForegroundTurnSurface::Channel,
                &fixture.conversation,
            )
            .is_some()
    );
    let reopened = fixture.reopen().await?;
    assert_eq!(
        reopened
            .control("/reset", "reset-after-observation")
            .await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn successful_control_replays_original_result_after_real_session_reopen() -> anyhow::Result<()>
{
    use echo_agent::channels::ChannelIngressDisposition;
    let fixture = WeixinEffectFixture::new().await?;
    assert_eq!(
        fixture
            .control("/tools list", "original-read-success")
            .await?,
        Some(ChannelIngressDisposition::ControlHandled)
    );
    let reopened = fixture.reopen().await?;
    assert_eq!(
        reopened
            .control("/tools list", "original-read-success")
            .await?,
        Some(ChannelIngressDisposition::ControlHandled)
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn developer_registry_error_is_not_a_successful_control_eof() -> anyhow::Result<()> {
    use echo_agent::channels::ChannelIngressDisposition;
    let fixture = WeixinEffectFixture::new().await?;
    // The actual registry rejects this action without creating a terminal.
    // Its flat error contract still cannot certify no admission generally.
    assert_eq!(
        fixture
            .control("/terminal invalid-fixture-action", "developer-error")
            .await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    assert_eq!(
        fixture
            .control("/terminal invalid-fixture-action", "developer-error")
            .await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn real_session_flat_control_failures_keep_typed_receipts_on_replay() -> anyhow::Result<()> {
    use echo_agent::channels::ChannelIngressDisposition;
    let fixture = WeixinEffectFixture::new().await?;
    for (command, message_id) in [
        ("/tools enable", "tool-usage"),
        ("/workflow show", "workflow-usage"),
        ("/agent-send missing", "agent-send-usage"),
        ("/agent-group create incomplete", "agent-group-usage"),
        ("/task-goal", "task-goal-usage"),
    ] {
        assert_eq!(
            fixture.control(command, message_id).await?,
            Some(ChannelIngressDisposition::TerminalRejected)
        );
        assert_eq!(
            fixture.control(command, message_id).await?,
            Some(ChannelIngressDisposition::TerminalRejected)
        );
    }
    // The native setter error may follow policy publication, so its generic
    // error contract is not a safe-retry proof. Do not inspect error text.
    assert_eq!(
        fixture
            .control(
                "/tools enable fixture-unregistered-tool",
                "tool-native-error"
            )
            .await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    assert_eq!(
        fixture
            .control(
                "/tools enable fixture-unregistered-tool",
                "tool-native-error"
            )
            .await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    // Missing TaskRuntime is proven pre-admission and returns Retryable;
    // the original Result closes normally without an effect ACK/EOF wait.
    assert!(
        fixture
            .control("/task-status", "task-unavailable")
            .await?
            .is_none()
    );
    assert!(
        fixture
            .control("/task-status", "task-unavailable")
            .await?
            .is_none()
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn real_session_management_rejections_and_original_owner_refusal_never_complete()
-> anyhow::Result<()> {
    use echo_agent::channels::{
        ChannelIngressDisposition, ChatType, InboundMessage, MessageHandler,
        channel_ingress_receipt,
    };
    let fixture = WeixinEffectFixture::new().await?;
    for (text, id) in [
        ("/analysis invalid", "management-invalid"),
        ("/analysis create unsupported title", "management-language"),
        ("/analysis save id invalid-json", "management-json"),
        ("/papers delete-source", "management-papers-usage"),
        (
            "/analysis show missing-original",
            "management-analysis-read",
        ),
        ("/papers show missing-original", "management-papers-read"),
    ] {
        assert_eq!(
            fixture.control(text, id).await?,
            Some(ChannelIngressDisposition::TerminalRejected)
        );
    }
    let fixture = fixture.reopen().await?;
    for (text, id) in [
        ("/analysis invalid", "management-invalid"),
        ("/analysis create unsupported title", "management-language"),
        ("/analysis save id invalid-json", "management-json"),
        ("/papers delete-source", "management-papers-usage"),
        (
            "/analysis show missing-original",
            "management-analysis-read",
        ),
        ("/papers show missing-original", "management-papers-read"),
    ] {
        assert_eq!(
            fixture.control(text, id).await?,
            Some(ChannelIngressDisposition::TerminalRejected)
        );
    }
    fixture
        .runtime
        .primary_agent()
        .write_async(|agent| {
            Box::pin(async move {
                agent.run_store = None;
            })
        })
        .await;
    // The captured SQL Trace owner is reinstalled during normal Agent
    // configuration. Refuse through the original foreground admission,
    // rather than pretending the mutable Agent cache is that authority.
    let trace_owner = fixture.foreground.begin_scoped(
        fixture.runtime.execution_scope().workspace_id(),
        crate::foreground_turn::ForegroundTurnSurface::Gui,
        &fixture.conversation,
        "original-trace-owner-busy",
    )?;
    assert!(
        fixture
            .control("/trace original-run", "trace-store-unavailable")
            .await?
            .is_none()
    );
    assert!(
        fixture
            .control("/trace original-run", "trace-store-unavailable")
            .await?
            .is_none()
    );
    assert!(!trace_owner.cancellation_token().is_cancelled());
    trace_owner
        .settle_after_observers(crate::chat_driver::TurnOutcome::Completed)
        .await?;
    // The same provider identity may retry after proven no admission.
    // Its missing run is rejected by the actual restored SQL Trace store.
    assert_eq!(
        fixture
            .control("/trace original-run", "trace-store-unavailable")
            .await?,
        Some(ChannelIngressDisposition::TerminalRejected)
    );
    assert_eq!(
        fixture
            .control("/trace original-run", "trace-store-unavailable")
            .await?,
        Some(ChannelIngressDisposition::TerminalRejected)
    );
    let expected_trace_store = fixture.runtime.trace_store();
    let installed_trace_store = fixture
        .runtime
        .primary_agent()
        .read(|agent| agent.run_store.clone())
        .await;
    assert!(
        installed_trace_store
            .as_ref()
            .is_some_and(|store| Arc::ptr_eq(store, &expected_trace_store))
    );
    // The real supervisor refuses before publishing a run. No Python/R
    // process or synthetic command executor is introduced by this fixture.
    fixture.state.session.analysis_runs.begin_shutdown();
    assert!(
        fixture
            .control("/analysis run original-analysis", "analysis-start-closed")
            .await?
            .is_none()
    );
    assert!(
        fixture
            .control("/analysis run original-analysis", "analysis-start-closed")
            .await?
            .is_none()
    );
    let sources_before =
        crate::research::list_sources(fixture.runtime.execution_scope().root(), None, None)?;
    let history_before = fixture.state.storage.chat_events.replay(
        fixture.runtime.execution_scope().workspace_id(),
        Some(&fixture.conversation),
        "papers-io-closed",
        0,
    )?;
    // Current scope discovery uses the same original I/O owner and can
    // refuse before a command effect is admitted. Observe both that Err
    // and the original unpublished receipt; neither is a completion.
    fixture
        .state
        .session
        .product_data_io
        .begin_shutdown()
        .map_err(anyhow::Error::msg)?;
    for _ in 0..2 {
        let (publisher, receipt) = channel_ingress_receipt();
        let admitted = fixture
            ._sessions
            .admit_with_ingress(
                InboundMessage::new(
                    "weixin",
                    &fixture.target,
                    &fixture.target,
                    ChatType::Direct,
                    "/papers add-source refused before write",
                    "papers-io-closed",
                ),
                echo_agent::agent::CancellationToken::new(),
                publisher,
            )
            .await;
        assert!(admitted.is_err());
        let completion = tokio::time::timeout(std::time::Duration::from_secs(2), receipt)
            .await?
            .ok();
        assert!(completion.is_none());
        let history_after = fixture.state.storage.chat_events.replay(
            fixture.runtime.execution_scope().workspace_id(),
            Some(&fixture.conversation),
            "papers-io-closed",
            0,
        )?;
        assert_eq!(history_after.latest_cursor, history_before.latest_cursor);
        assert_eq!(
            serde_json::to_value(history_after.events)?,
            serde_json::to_value(&history_before.events)?
        );
        assert_eq!(
            serde_json::to_value(crate::research::list_sources(
                fixture.runtime.execution_scope().root(),
                None,
                None,
            )?)?,
            serde_json::to_value(&sources_before)?
        );
    }
    let fixture = fixture.reopen().await?;
    assert_eq!(
        fixture
            .control(
                "/papers add-source refused before write",
                "papers-io-closed"
            )
            .await?,
        Some(ChannelIngressDisposition::ControlHandled)
    );
    assert_eq!(
        crate::research::list_sources(fixture.runtime.execution_scope().root(), None, None)?.len(),
        1
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn real_session_management_native_errors_and_success_survive_original_journal_reopen()
-> anyhow::Result<()> {
    use echo_agent::channels::ChannelIngressDisposition;
    let fixture = WeixinEffectFixture::new().await?;
    let create = "/papers add-source original controlled paper";
    assert_eq!(
        fixture.control(create, "papers-real-create").await?,
        Some(ChannelIngressDisposition::ControlHandled)
    );
    let fixture = fixture.reopen().await?;
    assert_eq!(
        fixture.control(create, "papers-real-create").await?,
        Some(ChannelIngressDisposition::ControlHandled)
    );
    let root = fixture.runtime.execution_scope().root().to_path_buf();
    let sources = crate::research::list_sources(&root, None, None)?;
    assert_eq!(
        sources.len(),
        1,
        "completed provider replay must not execute create twice"
    );
    let source = sources
        .first()
        .ok_or_else(|| anyhow::anyhow!("actual created source missing"))?;
    let source_path = root
        .join("research")
        .join("sources")
        .join(format!("{}.json", source.id));
    let original_bytes = std::fs::read(&source_path)?;
    std::fs::remove_file(&source_path)?;
    let delete = format!("/papers delete-source {}", source.id);
    // Reach delete_source's actual native Err, not a mock/usage renderer.
    assert_eq!(
        fixture.control(&delete, "papers-real-error").await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    // Restore the target as an observable witness: replaying the original
    // mutation would delete it. The same unknown identity must not do so.
    std::fs::write(&source_path, &original_bytes)?;
    let analysis_root = root.join("analysis");
    std::fs::write(&analysis_root, "original native I/O refusal")?;
    assert_eq!(
        fixture
            .control(
                "/analysis create python real failure",
                "analysis-real-io-error"
            )
            .await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    let fixture = fixture.reopen().await?;
    assert_eq!(
        fixture.control(&delete, "papers-real-error").await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    assert_eq!(
        std::fs::read(&source_path)?,
        original_bytes,
        "unknown provider replay must not run delete again"
    );
    assert_eq!(
        fixture
            .control(
                "/analysis create python real failure",
                "analysis-real-io-error"
            )
            .await?,
        Some(ChannelIngressDisposition::ControlRecoveryRequired)
    );
    assert_eq!(
        std::fs::read_to_string(&analysis_root)?,
        "original native I/O refusal"
    );
    assert_eq!(crate::research::list_sources(&root, None, None)?.len(), 1);
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn reset_partial_effect_and_failed_settlement_cannot_report_applied() {
    assert!(matches!(
        super::reset_pre_effect_outcome(false, "busy"),
        super::ControlEffectOutcome::NotAdmitted { .. }
    ));
    assert!(matches!(
        super::reset_pre_effect_outcome(true, "busy after cancel"),
        super::ControlEffectOutcome::Unknown { .. }
    ));
    assert!(matches!(
        super::settled_control_outcome(true, false, "failed physical settlement"),
        super::ControlEffectOutcome::Unknown { .. }
    ));
    assert!(matches!(
        super::settled_control_outcome(false, true, "failed operation"),
        super::ControlEffectOutcome::Unknown { .. }
    ));
    assert!(matches!(
        super::settled_control_outcome(true, true, "completed"),
        super::ControlEffectOutcome::Applied
    ));
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn twenty_four_weixin_steers_return_before_the_original_drain() -> Result<(), String> {
    use crate::foreground_turn::{ForegroundTurnControl, ForegroundTurnSurface};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let foreground = ForegroundTurnControl::default();
    let lease = foreground
        .begin_scoped(
            "weixin-steer-workspace",
            ForegroundTurnSurface::Channel,
            "conversation",
            "original-root",
        )
        .map_err(|error| error.to_string())?;
    let observed = Arc::new(AtomicUsize::new(0));
    let mut releases = Vec::new();
    for ordinal in 0..24_usize {
        let (steer_tx, steer_rx) = tokio::sync::oneshot::channel();
        let (drain_tx, drain_rx) = tokio::sync::oneshot::channel::<()>();
        releases.push(drain_tx);
        let observed = observed.clone();
        // This is the same original supervisor used by the real live input
        // path. Its drain remains unavailable (as while phone HITL waits).
        foreground
            .supervise_input_lifecycle_scoped(
                "weixin-steer-workspace",
                ForegroundTurnSurface::Channel,
                "conversation",
                "original-root",
                async move {
                    let received = steer_rx.await.map_err(|error| error.to_string())?;
                    if received != ordinal {
                        return Err("original handoff identity changed".to_string());
                    }
                    drain_rx.await.map_err(|error| error.to_string())?;
                    observed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                Arc::new(|_| Box::pin(async { Ok(()) })),
            )
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            super::hand_weixin_steer_to_original_owner(steer_tx, ordinal)?,
            super::ChannelLiveInputRoute::WeixinAcceptedPending
        ));
    }
    assert_eq!(observed.load(Ordering::SeqCst), 0);
    for release in releases {
        release
            .send(())
            .map_err(|_| "original drain receiver was dropped".to_string())?;
    }
    lease
        .settle_after_observers(crate::chat_driver::TurnOutcome::Completed)
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(observed.load(Ordering::SeqCst), 24);
    Ok(())
}

#[cfg(feature = "channels")]
async fn channel_model_start_diagnostics(
    runtime: &crate::state::ScopedChatRuntime,
    coordinator: &super::ChannelSessionCoordinator,
    conversation: &str,
) -> String {
    let address =
        super::channel_input_address(runtime.execution_scope().workspace_id(), conversation);
    let frontier = runtime.conversation_inputs().list(&address).await;
    let bindings = runtime
        .chat_events()
        .channel_input_bindings()
        .await
        .map(|(items, complete)| {
            (
                items
                    .into_iter()
                    .filter(|item| item.receipt.identity.address == address)
                    .collect::<Vec<_>>(),
                complete,
            )
        });
    let mut turns = std::collections::BTreeSet::from([conversation.to_owned()]);
    if let Ok((items, _)) = &bindings {
        for item in items
            .iter()
            .filter(|item| item.receipt.identity.address == address)
        {
            turns.insert(item.receipt.identity.input_id.clone());
            if let Some(turn) = &item.receipt.turn_id {
                turns.insert(turn.clone());
            }
            if let Some(target) = &item.task_target {
                turns.insert(target.turn_id.clone());
            }
        }
    }
    let runs = runtime.task_runtime().map(|store| {
        store.list_runs_for_conversation(conversation).map(|runs| {
            runs.into_iter()
                .map(|run| {
                    turns.insert(run.root_message_id.clone());
                    let current = store.get_run_state(&run.run_id);
                    let events = store.list_events(&run.run_id, 0);
                    format!(
                        "run_id={}; current={current:?}; events={events:?}",
                        run.run_id
                    )
                })
                .collect::<Vec<_>>()
        })
    });
    let journal = turns
        .into_iter()
        .map(|turn| {
            let replay =
                runtime
                    .chat_events()
                    .replay(&address.workspace_id, Some(conversation), &turn, 0);
            format!("turn={turn}; replay={replay:?}")
        })
        .collect::<Vec<_>>();
    let failures = coordinator
        .input_pump_tasks
        .lock()
        .map(|tasks| tasks.joined_failures.clone())
        .map_err(|error| error.to_string());
    let pump_failures = failures.and_then(|failures| {
        failures
            .lock()
            .map(|failures| failures.clone())
            .map_err(|error| error.to_string())
    });
    format!(
        "frontier={frontier:?}; current_bindings={bindings:?}; runs={runs:?}; journal={journal:?}; pump_joined_failures={pump_failures:?}"
    )
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn saved_binding_reopens_into_real_session_and_stale_generation_starts_no_model()
-> anyhow::Result<()> {
    use crate::conversation_input::{
        ChannelExecutionIntent, ChannelInputBinding, ConversationInputPayload, FrozenChannelContext,
    };
    use echo_agent::channels::weixin::{
        WeixinChannel, WeixinConfig, WeixinCredentials, encode_target,
    };
    use echo_agent::channels::{
        ChannelIngressDisposition, ChatType, InboundMessage, MessageHandler, SessionConfig,
        SessionHandler, channel_ingress_receipt,
    };
    for (workspace_generation, should_start) in [("global", true), ("stale-generation", false)] {
        let temporary = tempfile::tempdir()?;
        let target = encode_target("account", "peer")?;
        let conversation =
            super::AppChannelMessageHandler::conversation_id("weixin", &target, &target);
        let address = super::channel_input_address("global", &conversation);
        let provider_identity =
            serde_json::to_string(&("weixin", "account", "generation", "peer", "saved-provider"))?;
        let input_id = crate::conversation_input::stable_scoped_input_id(
            &address,
            crate::conversation_input::ConversationInputSource::Channel,
            &provider_identity,
        )?;
        let (original_database_id, original_identity) = {
            // Persist DATA in the same global database the normal AppState
            // reopens; this block drops the original live journal owner.
            let database = crate::state::sqlite::open_global_database_in(
                temporary.path().join("sqlite-runtime"),
            )?;
            let database_id = database.database_id().to_owned();
            let log = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
                database,
            )?);
            let payload = ConversationInputPayload::new_for_channel(
                &address,
                "saved original input".into(),
                Vec::new(),
                None,
                ChannelInputBinding {
                    version: 1,
                    channel_id: "weixin".into(),
                    account_id: "account".into(),
                    credential_generation: "generation".into(),
                    peer_id: "peer".into(),
                    provider_message_id: "saved-provider".into(),
                    workspace_generation: workspace_generation.into(),
                    context: FrozenChannelContext::Absent,
                    execution: ChannelExecutionIntent::Chat,
                },
            )?;
            let identity = log
                .submit_conversation_input(address.clone(), input_id, payload)
                .await?
                .identity;
            (database_id, identity)
        };
        // Reopen the real App journal with fresh runtime/session ownership.
        // Only LLM output is held; the original submit/claim/pool path runs.
        let llm = Arc::new(ChannelCancellationBarrierLlmClient::new());
        let (conversations, runtime_state) = super::test_channel_stores(temporary.path())?;
        let primary = echo_agent::agent::AgentHandle::new(
            echo_agent::agent::ReactAgentBuilder::new()
                .model("channel-cancellation-barrier")
                .llm_client(llm.clone())
                .conversation_store(conversations.clone())
                .state_store(runtime_state.clone())
                .build()?,
        );
        let pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(primary.clone(), None, None, 4, false).await,
        );
        pool.set_llm_client_override_for_test(llm.clone()).await;
        let mut state = crate::state::AppState::from_shared(
            primary,
            None,
            Arc::new(crate::hitl::HitlDispatcher::new()),
            Some(conversations),
            Some(runtime_state),
            Default::default(),
            Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
                temporary.path().join("mcp.json"),
                Default::default(),
            )),
            crate::product_data_io::ProductDataIoService::new(),
        )?;
        let resource_scope =
            crate::runtime::ApplicationLifecycleRetention::resource_scope_for_test();
        // Keep the original AppState SQLite TaskRuntime paired with its conversation owner.
        state.workspace.global_execution_root = temporary.path().join("product-data");
        std::fs::create_dir_all(&state.workspace.global_execution_root)?;
        state
            .tasks
            .runtime
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("fixture store missing"))?
            .bind_lifecycle_retention(&resource_scope);
        pool.bind_lifecycle_retention(&resource_scope);
        state
            .workspace
            .runtimes
            .bind_lifecycle_retention(&resource_scope);
        state
            .session
            .foreground_turns
            .bind_lifecycle_retention(&resource_scope);
        state.set_pool(pool);
        assert_eq!(
            state.storage.business_database.database_id(),
            original_database_id
        );
        let state = Arc::new(state);
        let runtime = state.workspace_access().current_control_runtime().await?;
        assert!(
            runtime
                .chat_events()
                .sqlite_database()?
                .same_owner(&runtime.business_database())
        );
        assert!(
            runtime
                .task_runtime()
                .and_then(|store| store.sqlite_database())
                .is_some_and(|database| database.same_owner(&runtime.business_database()))
        );
        let diagnostic_runtime = runtime.clone();
        let protocol_store = Arc::new(echo_agent::memory::InMemoryStore::new());
        seed_absent_weixin_context(protocol_store.as_ref(), "generation", "saved-provider").await?;
        let channel = WeixinChannel::new(WeixinConfig {
            credentials: WeixinCredentials {
                account_id: "account".into(),
                bot_token: "offline-fixture".into(),
                base_url: "https://example.invalid".into(),
                user_id: "peer".into(),
                generation: "generation".into(),
            },
            store: protocol_store,
        })?;
        let delivery = channel
            .delivery_handle()
            .ok_or_else(|| anyhow::anyhow!("original sender unavailable"))?;
        let coordinator = Arc::new(super::ChannelSessionCoordinator::new());
        coordinator.bind_lifecycle_retention(Arc::downgrade(&resource_scope));
        let factory_coordinator = coordinator.clone();
        let factory_state = state.clone();
        let sessions = SessionHandler::new(
            SessionConfig::default().with_reset_commands(Vec::new()),
            move |instance: &echo_agent::channels::ChannelSessionInstance| {
                Box::new(
                    super::AppChannelMessageHandler::new(
                        factory_state.clone(),
                        Arc::new(crate::webhook::WebhookEmitter::new()),
                        factory_state.session.foreground_turns.clone(),
                        instance.clone(),
                        factory_coordinator.clone(),
                    )
                    .with_bound_control_runtime(runtime.clone())
                    .with_weixin_delivery(delivery.clone())
                    .with_weixin_credential_identity("account", "generation"),
                ) as Box<dyn MessageHandler>
            },
        )
        .with_durable_ingress();
        let service = echo_agent::agent::CancellationToken::new();
        sessions.bind_durable_ingress(service.child_token())?;
        let message = InboundMessage::new(
            "weixin",
            &target,
            &target,
            ChatType::Direct,
            "saved original input",
            "saved-provider",
        );
        let original_before = state
            .storage
            .chat_events
            .channel_input_by_id(&address, &original_identity.input_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("original saved current input missing"))?;
        let history_before = state.storage.chat_events.replay(
            &address.workspace_id,
            Some(&address.conversation_id),
            &original_identity.input_id,
            0,
        )?;
        let (receipt, observed) = channel_ingress_receipt();
        let admitted = sessions
            .admit_with_ingress(message.clone(), service.child_token(), receipt)
            .await;
        if should_start {
            admitted?;
            assert_eq!(observed.await?, ChannelIngressDisposition::DurableInput);
            if let Err(error) =
                tokio::time::timeout(std::time::Duration::from_secs(5), llm.wait_started()).await
            {
                let diagnostic = channel_model_start_diagnostics(
                    &diagnostic_runtime,
                    coordinator.as_ref(),
                    &conversation,
                )
                .await;
                service.cancel();
                let original_close = sessions.close().await;
                let original_admission = coordinator.begin_input_pump_shutdown();
                let original_settlement = coordinator
                    .observe_input_pump_settlement()
                    .await
                    .map(|settled| settled.failures);
                return Err(anyhow::anyhow!(
                    "saved binding original model-start deadline: {error}; {diagnostic}; routing={}; main={}; original_close={original_close:?}; original_admission={original_admission:?}; original_settlement={original_settlement:?}",
                    llm.routing_calls.load(std::sync::atomic::Ordering::Acquire),
                    llm.calls.load(std::sync::atomic::Ordering::Acquire)
                ));
            }
            let (again, observed_again) = channel_ingress_receipt();
            sessions
                .admit_with_ingress(message, service.child_token(), again)
                .await?;
            assert_eq!(
                observed_again.await?,
                ChannelIngressDisposition::DurableInput
            );
            let (inputs, complete) = state.storage.chat_events.channel_input_bindings().await?;
            assert!(complete);
            assert_eq!(
                inputs.len(),
                1,
                "saved provider must reuse its original DATA"
            );
            let original = inputs
                .iter()
                .find(|input| input.receipt.identity == original_identity)
                .ok_or_else(|| anyhow::anyhow!("saved identity lost"))?;
            assert_eq!(original.receipt.attempt, Some(1));
            assert_eq!(llm.calls.load(std::sync::atomic::Ordering::Acquire), 1);
        } else {
            assert!(admitted.is_err());
            assert!(observed.await.is_err());
            assert_eq!(llm.calls.load(std::sync::atomic::Ordering::Acquire), 0);
            let original = state
                .storage
                .chat_events
                .prove_unclaimed_channel_input(original_identity.clone())
                .await?;
            assert_eq!(original.receipt.attempt, None);
            assert_eq!(
                serde_json::to_value(&original)?,
                serde_json::to_value(&original_before)?
            );
            let (inputs, complete) = state.storage.chat_events.channel_input_bindings().await?;
            assert!(complete);
            assert_eq!(
                inputs.len(),
                1,
                "stale binding must not create fresh global DATA"
            );
            assert_eq!(inputs[0].receipt.identity, original_identity);
            let history_after = state.storage.chat_events.replay(
                &address.workspace_id,
                Some(&address.conversation_id),
                &original_identity.input_id,
                0,
            )?;
            assert_eq!(history_after.latest_cursor, history_before.latest_cursor);
            assert_eq!(
                serde_json::to_value(history_after.events)?,
                serde_json::to_value(history_before.events)?
            );
        }
        service.cancel();
        sessions.close().await?;
        coordinator
            .begin_input_pump_shutdown()
            .map_err(anyhow::Error::msg)?;
        let settlement = coordinator
            .observe_input_pump_settlement()
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(settlement.failures.is_empty());
    }
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn real_session_twenty_four_steers_keep_phone_reply_admissible() -> anyhow::Result<()> {
    run_real_session_steer_recovery_contract(false).await
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn real_session_projection_owner_refusal_saves_original_claim_without_model()
-> anyhow::Result<()> {
    run_real_session_steer_recovery_contract(true).await
}

#[cfg(feature = "channels")]
async fn run_real_session_steer_recovery_contract(
    inject_foreign_projection_journal: bool,
) -> anyhow::Result<()> {
    use echo_agent::channels::weixin::{
        WeixinChannel, WeixinConfig, WeixinCredentials, encode_target,
    };
    use echo_agent::channels::{
        ChannelIngressDisposition, ChatType, InboundMessage, MessageHandler, SessionConfig,
        SessionHandler, channel_ingress_receipt,
    };
    use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
    let temporary = tempfile::tempdir()?;
    let llm = Arc::new(ChannelCancellationBarrierLlmClient::after_intent_router());
    let (conversations, runtime_state) = super::test_channel_stores(temporary.path())?;
    let primary = echo_agent::agent::AgentHandle::new(
        echo_agent::agent::ReactAgentBuilder::new()
            .model("channel-cancellation-barrier")
            .llm_client(llm.clone())
            .conversation_store(conversations.clone())
            .state_store(runtime_state.clone())
            .build()?,
    );
    let pool = Arc::new(
        crate::agent_pool::AgentPool::new_for_test(primary.clone(), None, None, 4, false).await,
    );
    pool.set_llm_client_override_for_test(llm.clone()).await;
    let mut state = crate::state::AppState::from_shared(
        primary,
        None,
        Arc::new(crate::hitl::HitlDispatcher::new()),
        Some(conversations),
        Some(runtime_state),
        Default::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            temporary.path().join("mcp.json"),
            echo_agent::mcp::McpConfigFile::default(),
        )),
        crate::product_data_io::ProductDataIoService::new(),
    )?;
    let resource_scope = crate::runtime::ApplicationLifecycleRetention::resource_scope_for_test();
    // Keep the original AppState SQLite TaskRuntime paired with its conversation owner.
    state.workspace.global_execution_root = temporary.path().join("product-data");
    std::fs::create_dir_all(&state.workspace.global_execution_root)?;
    state
        .tasks
        .runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("fixture store missing"))?
        .bind_lifecycle_retention(&resource_scope);
    pool.bind_lifecycle_retention(&resource_scope);
    state
        .workspace
        .runtimes
        .bind_lifecycle_retention(&resource_scope);
    state
        .session
        .foreground_turns
        .bind_lifecycle_retention(&resource_scope);
    state.set_pool(pool);
    if inject_foreign_projection_journal {
        // Explicit negative control: the normal state is complete, but its
        // journal is deliberately replaced by another real task-owned DB.
        // The original production projection-owner check must refuse it.
        let foreign = crate::state::sqlite::open_global_database_in(
            temporary.path().join("projection-refusal-journal"),
        )?;
        state.storage.chat_events =
            Arc::new(crate::chat_event_log::ChatEventLog::from_database(foreign)?);
    }
    let state = Arc::new(state);
    let runtime = state.workspace_access().current_control_runtime().await?;
    assert_eq!(
        runtime
            .chat_events()
            .sqlite_database()?
            .same_owner(&runtime.business_database()),
        !inject_foreign_projection_journal,
    );
    assert!(
        runtime
            .task_runtime()
            .and_then(|store| store.sqlite_database())
            .is_some_and(|database| database.same_owner(&runtime.business_database()))
    );
    let bound = runtime.clone();
    let protocol_store = Arc::new(echo_agent::memory::InMemoryStore::new());
    let channel = WeixinChannel::new(WeixinConfig {
        credentials: WeixinCredentials {
            account_id: "account".to_string(),
            bot_token: "offline-fixture".to_string(),
            base_url: "https://example.invalid".to_string(),
            user_id: "peer".to_string(),
            generation: "generation".to_string(),
        },
        store: protocol_store.clone(),
    })?;
    let delivery = channel
        .delivery_handle()
        .ok_or_else(|| anyhow::anyhow!("original delivery handle missing"))?;
    let foreground = crate::foreground_turn::ForegroundTurnControl::default();
    foreground.bind_lifecycle_retention(&resource_scope);
    let coordinator = Arc::new(super::ChannelSessionCoordinator::new());
    coordinator.bind_lifecycle_retention(Arc::downgrade(&resource_scope));
    let captured = Arc::new(std::sync::Mutex::new(None));
    let factory_captured = captured.clone();
    let factory_state = state.clone();
    let factory_foreground = foreground.clone();
    let factory_coordinator = coordinator.clone();
    let sessions = SessionHandler::new(
        SessionConfig::default().with_reset_commands(Vec::new()),
        move |instance: &echo_agent::channels::ChannelSessionInstance| {
            let handler = Arc::new(
                super::AppChannelMessageHandler::new(
                    factory_state.clone(),
                    Arc::new(crate::webhook::WebhookEmitter::new()),
                    factory_foreground.clone(),
                    instance.clone(),
                    factory_coordinator.clone(),
                )
                .with_bound_control_runtime(bound.clone())
                .with_weixin_delivery(delivery.clone())
                .with_weixin_credential_identity("account", "generation"),
            );
            *factory_captured
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(handler.clone());
            Box::new(SharedChannelHandler(handler)) as Box<dyn MessageHandler>
        },
    )
    .with_durable_ingress();
    sessions.bind_durable_ingress(echo_agent::agent::CancellationToken::new())?;
    let target = encode_target("account", "peer")?;
    seed_absent_weixin_context(protocol_store.as_ref(), "generation", "root-input").await?;
    let (publisher, receipt) = channel_ingress_receipt();
    let ingress = async {
        sessions
            .admit_with_ingress(
                InboundMessage::new(
                    "weixin",
                    &target,
                    &target,
                    ChatType::Direct,
                    "begin original root",
                    "root-input",
                ),
                echo_agent::agent::CancellationToken::new(),
                publisher,
            )
            .await?;
        receipt.await.map_err(anyhow::Error::from)
    };
    if inject_foreign_projection_journal {
        let conversation =
            super::AppChannelMessageHandler::conversation_id("weixin", &target, &target);
        let address =
            super::channel_input_address(runtime.execution_scope().workspace_id(), &conversation);
        let provider_identity =
            serde_json::to_string(&("weixin", "account", "generation", "peer", "root-input"))?;
        let input_id = crate::conversation_input::stable_scoped_input_id(
            &address,
            crate::conversation_input::ConversationInputSource::Channel,
            &provider_identity,
        )?;
        let deadline = tokio::time::Instant::now()
            .checked_add(std::time::Duration::from_secs(5))
            .ok_or_else(|| anyhow::anyhow!("original input observation deadline overflow"))?;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        // Use the existing operation barrier after the actual claim. Its
        // live cached attempt still owns the original observation Arc.
        state.session.product_data_io.install_test_barrier(
            "prepare channel user turn",
            entered_tx,
            release_rx,
        );
        let mut release_original = Some(release_tx);
        let observed = async {
            let disposition = tokio::time::timeout_at(deadline, ingress).await??;
            anyhow::ensure!(
                disposition == ChannelIngressDisposition::DurableInput,
                "original negative-control input was not durably admitted: {disposition:?}"
            );
            tokio::time::timeout_at(deadline, entered_rx).await??;
            let frontier =
                tokio::time::timeout_at(deadline, runtime.conversation_inputs().list(&address))
                    .await??;
            let live = frontier
                .items
                .iter()
                .find(|item| item.receipt.identity.input_id == input_id)
                .ok_or_else(|| {
                    anyhow::anyhow!("original live claim is absent from captured runtime frontier")
                })?;
            anyhow::ensure!(
                live.receipt.phase
                    == crate::conversation_input::ConversationInputPhase::AttemptStarted,
                "original claim reached unexpected phase before preparation: {:?}",
                live.receipt.phase
            );
            let attempt = live.active_attempt.clone().ok_or_else(|| {
                anyhow::anyhow!("captured live claim has no original active attempt observation")
            })?;
            let original_input = tokio::time::timeout_at(
                deadline,
                runtime
                    .chat_events()
                    .channel_input_by_id(&address, &input_id),
            )
            .await??
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "public ingress did not persist the original negative-control input"
                )
            })?;
            release_original
                .take()
                .ok_or_else(|| {
                    anyhow::anyhow!("original preparation barrier release was consumed")
                })?
                .send(())
                .map_err(|_| {
                    anyhow::anyhow!("original preparation producer stopped before release")
                })?;
            let input = tokio::time::timeout_at(deadline, async {
                loop {
                    if let Some(input) = runtime
                        .chat_events()
                        .channel_input_by_id(&address, &input_id)
                        .await?
                        && input.receipt.phase
                            == crate::conversation_input::ConversationInputPhase::RecoveryRequired
                    {
                        break Ok::<_, crate::chat_event_log::ChatEventLogError>(input);
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await??;
            Ok::<_, anyhow::Error>((original_input, attempt, input))
        }
        .await;
        // Every error before explicit release still lets the same producer
        // continue, then closes its original SessionHandler and pump owner.
        if let Some(release) = release_original.take() {
            let _ = release.send(());
        }
        let diagnostic =
            channel_model_start_diagnostics(&runtime, coordinator.as_ref(), &conversation).await;
        let original_close = sessions.close().await;
        let original_admission = coordinator.begin_input_pump_shutdown();
        let original_settlement = coordinator
            .observe_input_pump_settlement()
            .await
            .map(|settled| settled.failures);
        let (original_input, attempt, input) = observed.map_err(|error| anyhow::anyhow!(
                "projection-owner refusal did not preserve the same live claim and RecoveryRequired within original deadline: {error}; {diagnostic}; original_close={original_close:?}; original_admission={original_admission:?}; original_settlement={original_settlement:?}"
            ))?;
        original_close?;
        original_admission.map_err(anyhow::Error::msg)?;
        let failures = original_settlement.map_err(anyhow::Error::msg)?;
        assert!(
            failures.is_empty(),
            "original foreground recovery must not leave generic terminal debt: {failures:?}"
        );
        assert_eq!(input.receipt.identity.input_id, input_id);
        assert_eq!(input.receipt.identity, original_input.receipt.identity);
        assert_eq!(
            serde_json::to_value(&input.payload)?,
            serde_json::to_value(&original_input.payload)?
        );
        assert_eq!(input.receipt.attempt, Some(1));
        assert!(
            input.receipt.reason.as_deref().is_some_and(|reason| reason
                .contains("captured tool projection journal belongs to another database")),
            "RecoveryRequired must retain the actual original owner refusal: {:?}",
            input.receipt.reason
        );
        assert_eq!(
            llm.routing_calls.load(std::sync::atomic::Ordering::Acquire),
            0
        );
        assert_eq!(llm.calls.load(std::sync::atomic::Ordering::Acquire), 0);
        assert!(
            input.task_target.is_none(),
            "the failure precedes TaskRun admission"
        );
        assert!(
            runtime
                .task_runtime()
                .ok_or_else(|| anyhow::anyhow!("original TaskRuntime missing"))?
                .list_runs_for_conversation(&conversation)?
                .is_empty()
        );
        assert!(
            input.active_attempt.is_none(),
            "persistent projections do not reconstruct live attempt observations"
        );
        assert_eq!(attempt.identity, input.receipt.identity);
        assert_eq!(Some(attempt.attempt), input.receipt.attempt);
        assert_eq!(
            Some(attempt.attempt_id.as_str()),
            input.receipt.attempt_id.as_deref()
        );
        assert_eq!(
            Some(attempt.turn_id.as_str()),
            input.receipt.turn_id.as_deref()
        );
        assert_eq!(attempt.observation.mailbox_invocations(), 0);
        let log = runtime.chat_events().replay(
            &address.workspace_id,
            Some(&conversation),
            &attempt.turn_id,
            0,
        )?;
        assert!(!log.events.iter().any(|event| matches!(&event.payload,
                crate::chat_driver::ChatDriverEvent::InputLifecycle(fact)
                    if matches!(fact.as_ref(),crate::conversation_input::ConversationInputFact::MailboxAccepted{attempt,..}
                        if attempt.identity == input.receipt.identity))));
        assert!(
            foreground
                .snapshot_scoped(
                    runtime.execution_scope().workspace_id(),
                    crate::foreground_turn::ForegroundTurnSurface::Channel,
                    &conversation
                )
                .is_none(),
            "the original foreground lease must physically settle after refusing model admission"
        );
        return Ok(());
    }
    assert_eq!(ingress.await?, ChannelIngressDisposition::DurableInput);
    // The real original pump drives a real pooled AgentHandle. The only
    // substituted boundary is LLM output, held until its actual cancel token.
    if let Err(error) =
        tokio::time::timeout(std::time::Duration::from_secs(5), llm.wait_started()).await
    {
        let conversation =
            super::AppChannelMessageHandler::conversation_id("weixin", &target, &target);
        let diagnostic =
            channel_model_start_diagnostics(&runtime, coordinator.as_ref(), &conversation).await;
        let original_close = sessions.close().await;
        let original_admission = coordinator.begin_input_pump_shutdown();
        let original_settlement = coordinator
            .observe_input_pump_settlement()
            .await
            .map(|settled| settled.failures);
        return Err(anyhow::anyhow!(
            "24-steer main-stream start deadline: {error}; {diagnostic}; routing={}; main={}; original_close={original_close:?}; original_admission={original_admission:?}; original_settlement={original_settlement:?}",
            llm.routing_calls.load(std::sync::atomic::Ordering::Acquire),
            llm.calls.load(std::sync::atomic::Ordering::Acquire)
        ));
    }
    eprintln!(
        "CHANNEL24_PHASE:original-main-stream-started routing={} main={}",
        llm.routing_calls.load(std::sync::atomic::Ordering::Acquire),
        llm.calls.load(std::sync::atomic::Ordering::Acquire)
    );
    let handler = captured
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .ok_or_else(|| anyhow::anyhow!("actual handler missing"))?;
    let conversation = super::AppChannelMessageHandler::conversation_id("weixin", &target, &target);
    let address =
        super::channel_input_address(runtime.execution_scope().workspace_id(), &conversation);
    let mut prompts = handler.hitl.subscribe_prompts();
    let provider = handler.hitl.clone();
    let pending = tokio::spawn(async move {
        provider
            .request(HumanLoopRequest::input(
                "Original active root requests phone confirmation",
            ))
            .await
    });
    let prompt = tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv())
        .await
        .map_err(|error| anyhow::anyhow!("24-steer HITL prompt deadline: {error}"))??;
    eprintln!("CHANNEL24_PHASE:original-hitl-prompt");
    let response_target = prompt
        .split("Use /reply ")
        .nth(1)
        .and_then(|text| text.split_whitespace().next())
        .ok_or_else(|| anyhow::anyhow!("original phone target missing"))?;
    for ordinal in 0..24_u32 {
        seed_absent_weixin_context(
            protocol_store.as_ref(),
            "generation",
            &format!("steer-{ordinal}"),
        )
        .await?;
        let (publisher, receipt) = channel_ingress_receipt();
        sessions
            .admit_with_ingress(
                InboundMessage::new(
                    "weixin",
                    &target,
                    &target,
                    ChatType::Direct,
                    format!("/steer actual instruction {ordinal}"),
                    format!("steer-{ordinal}"),
                ),
                echo_agent::agent::CancellationToken::new(),
                publisher,
            )
            .await?;
        // First live input reaches route_live_conversation_input and real
        // AgentHandle::steer_input_tracked. Ordered successors may remain in
        // the existing durable frontier, with no per-request output waiter.
        assert_eq!(receipt.await?, ChannelIngressDisposition::DurableInput);
    }
    assert!(
        !pending.is_finished(),
        "all SessionHandler ingress calls must finish before phone HITL is answered"
    );
    let original_tracked_identity =
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let frontier = state.storage.conversation_inputs().list(&address).await?;
                if let Some(tracked) = frontier.items.iter().find(|input| {
                    super::channel_input_effective_text(&input.payload)
                        .starts_with("actual instruction ")
                        && input.receipt.phase
                            == crate::conversation_input::ConversationInputPhase::MailboxAccepted
                }) {
                    let steers = frontier
                        .items
                        .iter()
                        .filter(|input| {
                            super::channel_input_effective_text(&input.payload)
                                .starts_with("actual instruction ")
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        steers.len(),
                        24,
                        "all real ingress inputs must remain durably represented"
                    );
                    assert!(
                        steers.iter().all(|input| !input.receipt.drained),
                        "durable ingress ACK cannot invent model drain"
                    );
                    break Ok::<_, crate::conversation_input::ConversationInputError>(
                        tracked.receipt.identity.clone(),
                    );
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "24-steer original mailbox acceptance deadline: {error}; routing={}, main={}",
                llm.routing_calls.load(std::sync::atomic::Ordering::Acquire),
                llm.calls.load(std::sync::atomic::Ordering::Acquire)
            )
        })??;
    eprintln!("CHANNEL24_PHASE:all-24-durable-original-mailbox-accepted");
    seed_absent_weixin_context(
        protocol_store.as_ref(),
        "generation",
        "phone-after-24-steers",
    )
    .await?;
    let (publisher, receipt) = channel_ingress_receipt();
    sessions
        .admit_with_ingress(
            InboundMessage::new(
                "weixin",
                &target,
                &target,
                ChatType::Direct,
                format!("/reply {response_target} continue"),
                "phone-after-24-steers",
            ),
            echo_agent::agent::CancellationToken::new(),
            publisher,
        )
        .await?;
    assert_eq!(receipt.await?, ChannelIngressDisposition::ControlHandled);
    assert!(matches!(pending.await??, HumanLoopResponse::Text(text) if text == "continue"));
    let root = foreground
        .snapshot_scoped(
            runtime.execution_scope().workspace_id(),
            crate::foreground_turn::ForegroundTurnSurface::Channel,
            &conversation,
        )
        .ok_or_else(|| {
            anyhow::anyhow!("original foreground disappeared before physical cancellation")
        })?
        .root_turn_id;
    coordinator
        .begin_input_pump_shutdown()
        .map_err(anyhow::Error::msg)?;
    foreground
        .request_root_cancel_scoped(
            runtime.execution_scope().workspace_id(),
            crate::foreground_turn::ForegroundTurnSurface::Channel,
            &conversation,
            &root,
        )?
        .wait()
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        // The original SessionHandler owns durable service cancellation and stream retirement.
        // Close that admission before observing the coordinator's original pump EOF.
        sessions.close().await?;
        coordinator
            .join_input_pumps()
            .await
            .map_err(anyhow::Error::msg)
    })
    .await
    .map_err(|error| {
        anyhow::anyhow!("24-steer original session close/pump join deadline: {error}")
    })??;
    let after = state.storage.conversation_inputs().list(&address).await?;
    let original_tracked = after
        .items
        .iter()
        .find(|input| input.receipt.identity == original_tracked_identity)
        .ok_or_else(|| anyhow::anyhow!("original tracked input lost after physical settlement"))?;
    assert!(
        matches!(
            original_tracked.receipt.phase,
            crate::conversation_input::ConversationInputPhase::TurnSettled
                | crate::conversation_input::ConversationInputPhase::RecoveryRequired
        ),
        "original supervisor must record actual settlement/recovery after cancellation"
    );
    if original_tracked.receipt.phase
        == crate::conversation_input::ConversationInputPhase::TurnSettled
    {
        assert_eq!(
            original_tracked.receipt.outcome,
            Some(crate::conversation_input::ConversationInputOutcome::Cancelled)
        );
        assert!(
            !original_tracked.receipt.drained,
            "the held LLM never consumed its mailbox before root cancellation"
        );
    }
    assert_eq!(
        after
            .items
            .iter()
            .filter(|input| super::channel_input_effective_text(&input.payload)
                .starts_with("actual instruction "))
            .count(),
        24
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn forty_deferred_weixin_inputs_release_ingress_and_phone_reply_still_resolves()
-> anyhow::Result<()> {
    use echo_agent::channels::weixin::{
        WeixinChannel, WeixinConfig, WeixinCredentials, encode_target,
    };
    use echo_agent::channels::{
        ChannelIngressDisposition, ChatType, InboundMessage, MessageHandler, SessionConfig,
        SessionHandler, channel_ingress_receipt,
    };
    use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
    let temporary = tempfile::tempdir()?;
    let mut state = crate::state::AppState::from_shared(
        channel_test_agent(std::time::Duration::ZERO).map_err(anyhow::Error::msg)?,
        None,
        Arc::new(crate::hitl::HitlDispatcher::new()),
        None,
        None,
        Default::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            temporary.path().join("mcp.json"),
            echo_agent::mcp::McpConfigFile::default(),
        )),
        crate::product_data_io::ProductDataIoService::new(),
    )?;
    state.storage.chat_events = Arc::new(crate::chat_event_log::ChatEventLog::open(
        temporary.path().join("chat-events"),
        crate::chat_event_log::ChatEventRetention::default(),
    )?);
    let state = Arc::new(state);
    let original = state.workspace_access().current_control_runtime().await?;
    let bound = original.clone();
    // Construct the real producer handle without start: the test never
    // authenticates, polls or sends, and queued values create no HTTP work.
    let protocol_store = Arc::new(echo_agent::memory::InMemoryStore::new());
    let channel = WeixinChannel::new(WeixinConfig {
        credentials: WeixinCredentials {
            account_id: "account".to_string(),
            bot_token: "offline-fixture".to_string(),
            base_url: "https://example.invalid".to_string(),
            user_id: "peer".to_string(),
            generation: "original-generation".to_string(),
        },
        store: protocol_store.clone(),
    })?;
    let delivery = channel
        .delivery_handle()
        .ok_or_else(|| anyhow::anyhow!("original producer handle missing"))?;
    let captured = Arc::new(std::sync::Mutex::new(None));
    let factory_captured = captured.clone();
    let pump_owner = Arc::new(std::sync::Mutex::new(None));
    let factory_pump_owner = pump_owner.clone();
    let factory_state = state.clone();
    let coordinator = Arc::new(super::ChannelSessionCoordinator::new());
    let factory_coordinator = coordinator.clone();
    let foreground = crate::foreground_turn::ForegroundTurnControl::default();
    let factory_foreground = foreground.clone();
    let sessions = SessionHandler::new(
        SessionConfig::default(),
        move |instance: &echo_agent::channels::ChannelSessionInstance| {
            let handler = Arc::new(
                super::AppChannelMessageHandler::new(
                    factory_state.clone(),
                    Arc::new(crate::webhook::WebhookEmitter::new()),
                    factory_foreground.clone(),
                    instance.clone(),
                    factory_coordinator.clone(),
                )
                .with_bound_control_runtime(bound.clone())
                .with_weixin_delivery(delivery.clone())
                .with_weixin_credential_identity("account", "original-generation"),
            );
            if let Ok(super::input_pump::ChannelInputPumpKick::Started(owner)) =
                handler.input_pump.kick()
            {
                *factory_pump_owner
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(owner);
            }
            *factory_captured
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(handler.clone());
            Box::new(SharedChannelHandler(handler)) as Box<dyn MessageHandler>
        },
    )
    .with_durable_ingress();
    sessions.bind_durable_ingress(echo_agent::agent::CancellationToken::new())?;
    let target = encode_target("account", "peer")?;
    // Every message goes through the REAL lazy SessionHandler wrapper.
    // The factory holds the original elected pump owner before first input.
    for ordinal in 0..40_u32 {
        seed_absent_weixin_context(
            protocol_store.as_ref(),
            "original-generation",
            &format!("provider-{ordinal}"),
        )
        .await?;
        let (receipt, received) = channel_ingress_receipt();
        sessions
            .admit_with_ingress(
                InboundMessage::new(
                    "weixin",
                    &target,
                    &target,
                    ChatType::Direct,
                    format!("queued {ordinal}"),
                    format!("provider-{ordinal}"),
                ),
                echo_agent::agent::CancellationToken::new(),
                receipt,
            )
            .await?;
        assert_eq!(received.await?, ChannelIngressDisposition::DurableInput);
    }
    let handler = captured
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .ok_or_else(|| anyhow::anyhow!("actual handler missing"))?;
    assert!(
        pump_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    );
    assert!(handler.has_pending_work());
    assert!(
        coordinator
            .input_pump_tasks
            .lock()
            .map_err(|_| anyhow::anyhow!("task owner poisoned"))?
            .tasks
            .lock()
            .map_err(|_| anyhow::anyhow!("join set poisoned"))?
            .is_empty(),
        "queued responses must not create tasks"
    );
    let conv = super::AppChannelMessageHandler::conversation_id("weixin", &target, &target);
    let address = super::channel_input_address(original.execution_scope().workspace_id(), &conv);
    assert_eq!(
        state
            .storage
            .conversation_inputs()
            .list(&address)
            .await?
            .items
            .len(),
        40
    );
    let agent_conv = super::AppChannelMessageHandler::agent_conversation_id(
        &conv,
        &handler.session_instance.incarnation_id(),
    );
    let surface = super::ChannelSessionCoordinator::surface_id(&handler.session_instance);
    let lease = foreground.begin_scoped(
        original.execution_scope().workspace_id(),
        crate::foreground_turn::ForegroundTurnSurface::Channel,
        &conv,
        "original-phone-request",
    )?;
    handler
        .publish_active_turn(
            &surface,
            &conv,
            &agent_conv,
            &original,
            "original-phone-request",
        )
        .map_err(anyhow::Error::msg)?;
    lease.retain(super::ChannelActiveTurnOwner::new(
        coordinator.active_turns.clone(),
        surface,
        "original-phone-request".to_string(),
    ));
    let mut prompts = handler.hitl.subscribe_prompts();
    let provider = handler.hitl.clone();
    let pending = tokio::spawn(async move {
        provider
            .request(HumanLoopRequest::input("Continue original request?"))
            .await
    });
    let prompt = tokio::time::timeout(std::time::Duration::from_secs(2), prompts.recv()).await??;
    let response_target = prompt
        .split("Use /reply ")
        .nth(1)
        .and_then(|suffix| suffix.split_whitespace().next())
        .ok_or_else(|| anyhow::anyhow!("original HITL response target missing"))?;
    seed_absent_weixin_context(
        protocol_store.as_ref(),
        "original-generation",
        "phone-reply-after-forty",
    )
    .await?;
    let (receipt, received) = channel_ingress_receipt();
    sessions
        .admit_with_ingress(
            InboundMessage::new(
                "weixin",
                &target,
                &target,
                ChatType::Direct,
                format!("/reply {response_target} accepted"),
                "phone-reply-after-forty",
            ),
            echo_agent::agent::CancellationToken::new(),
            receipt,
        )
        .await?;
    assert_eq!(received.await?, ChannelIngressDisposition::ControlHandled);
    assert!(
        matches!(tokio::time::timeout(std::time::Duration::from_secs(2), pending).await???, HumanLoopResponse::Text(ref answer) if answer == "accepted")
    );
    assert_eq!(
        state
            .storage
            .conversation_inputs()
            .list(&address)
            .await?
            .items
            .len(),
        40
    );
    handler
        .input_pump
        .begin_shutdown()
        .map_err(anyhow::Error::msg)?;
    drop(
        pump_owner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take(),
    );
    lease
        .settle_after_observers(crate::chat_driver::TurnOutcome::Cancelled)
        .await?;
    assert!(!handler.has_pending_work());
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn weixin_captured_runtime_survives_gui_focus_transition() -> anyhow::Result<()> {
    use echo_agent::channels::{
        ChatType, InboundMessage, MessageHandler, SessionConfig, SessionHandler,
    };
    let temporary = tempfile::tempdir()?;
    let state = Arc::new(crate::state::AppState::from_shared(
        channel_test_agent(std::time::Duration::ZERO).map_err(anyhow::Error::msg)?,
        None,
        Arc::new(crate::hitl::HitlDispatcher::new()),
        None,
        None,
        Default::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            temporary.path().join("mcp.json"),
            echo_agent::mcp::McpConfigFile::default(),
        )),
        crate::product_data_io::ProductDataIoService::new(),
    )?);
    let original = state.workspace_access().current_control_runtime().await?;
    let expected = original.execution_scope().workspace_id().to_string();
    let captured = Arc::new(std::sync::Mutex::new(None));
    let factory_captured = captured.clone();
    let factory_state = state.clone();
    let sessions = SessionHandler::new(
        SessionConfig::default(),
        move |instance: &echo_agent::channels::ChannelSessionInstance| {
            let handler = super::AppChannelMessageHandler::new(
                factory_state.clone(),
                Arc::new(crate::webhook::WebhookEmitter::new()),
                crate::foreground_turn::ForegroundTurnControl::default(),
                instance.clone(),
                Arc::new(super::ChannelSessionCoordinator::new()),
            );
            *factory_captured
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(handler);
            Box::new(SessionIdentityProbe) as Box<dyn MessageHandler>
        },
    );
    sessions
        .handle(InboundMessage::new(
            "weixin",
            "peer",
            "account-peer",
            ChatType::Direct,
            "fixture",
            "fixture",
        ))
        .await?;
    let handler = captured
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
        .ok_or_else(|| anyhow::anyhow!("channel handler was not constructed"))?;
    // During GUI publication the global resolver deliberately fails closed;
    // the already-admitted channel keeps its original generation receipt.
    state.workspace.set_workspace_transition_for_test(true);
    assert!(state.workspace.workspace_transition_in_progress());
    assert!(
        state
            .workspace_access()
            .current_control_runtime()
            .await
            .is_err()
    );
    assert_eq!(
        handler
            .control_runtime()
            .await?
            .execution_scope()
            .workspace_id(),
        expected
    );
    state.workspace.set_workspace_transition_for_test(false);
    assert!(!state.workspace.workspace_transition_in_progress());
    Ok(())
}

#[cfg(feature = "channels")]
fn channel_test_agent(
    delay: std::time::Duration,
) -> Result<echo_agent::agent::AgentHandle, String> {
    let llm = std::sync::Arc::new(
        echo_agent::testing::MockLlmClient::new()
            .with_model_name("channel-scope-test")
            .with_response("done")
            .with_delay(delay),
    );
    echo_agent::agent::ReactAgentBuilder::new()
        .model("channel-scope-test")
        .llm_client(llm)
        .build()
        .map(echo_agent::agent::AgentHandle::new)
        .map_err(|error| error.to_string())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn channel_pump_and_attachment_preparation_keep_the_captured_physical_owner()
-> anyhow::Result<()> {
    use super::input_pump::ChannelInputPumpAdapter as _;
    async fn state(root: &std::path::Path) -> anyhow::Result<Arc<crate::state::AppState>> {
        let (conversations, runtime_state) = super::test_channel_stores(root)?;
        let agent = channel_test_agent(std::time::Duration::ZERO).map_err(anyhow::Error::msg)?;
        agent
            .write(|agent| {
                agent.set_conversation_store(conversations.clone());
                agent.set_state_store(runtime_state.clone());
            })
            .await;
        let mut state = crate::state::AppState::from_shared(
            agent,
            None,
            Arc::new(crate::hitl::HitlDispatcher::new()),
            Some(conversations),
            Some(runtime_state),
            Default::default(),
            Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
                root.join("mcp.json"),
                Default::default(),
            )),
            crate::product_data_io::ProductDataIoService::new(),
        )?
        .with_config_path(root.join("eko.yaml"));
        state.workspace.global_execution_root = root.into();
        Ok(Arc::new(state))
    }
    let root = tempfile::tempdir()?;
    let source = state(&root.path().join("source")).await?;
    let default = state(&root.path().join("default")).await?;
    let captured = source.workspace_access().global_chat_runtime();
    let current = default.workspace_access().global_chat_runtime();
    assert_ne!(
        captured
            .sqlite_database()
            .map_err(anyhow::Error::msg)?
            .database_id(),
        current
            .sqlite_database()
            .map_err(anyhow::Error::msg)?
            .database_id()
    );
    let address = crate::conversation_input::ConversationInputAddress {
        workspace_id: "global".into(),
        conversation_id: "same-address".into(),
    };
    let original = captured
        .conversation_inputs()
        .submit(
            address.clone(),
            "original".into(),
            "original source input".into(),
            Vec::new(),
        )
        .await?;
    let other = current
        .conversation_inputs()
        .submit(
            address.clone(),
            "other".into(),
            "different default input".into(),
            Vec::new(),
        )
        .await?;
    let hitl =
        Arc::new(super::ChannelHumanLoopProvider::new().with_journal(captured.chat_events()));
    let adapter = super::ChannelInputPumpAdapter {
        coordinator: std::sync::Weak::new(),
        retirement: None,
        weixin_identity: None,
        session_instance: None,
        reply_slot: None,
        service_cancel: tokio_util::sync::CancellationToken::new(),
        weixin_delivery: None,
        bound_control_runtime: Some(captured.clone()),
        active_turns: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        surface_id: super::ChannelSurfaceIdentity {
            channel_id: "qq".into(),
            chat_id: "peer".into(),
            sender_id: "peer".into(),
        },
        app_state: default.clone(),
        foreground_turns: Default::default(),
        address: address.clone(),
        agent_conversation_id: "agent".into(),
        cache_id: "cache".into(),
        hitl: hitl.clone(),
        gui_hitl_factory: None,
    };
    default.workspace.set_workspace_transition_for_test(true);
    assert!(
        default
            .workspace_access()
            .current_control_runtime()
            .await
            .is_err()
    );
    assert_eq!(
        adapter
            .peek_next_identity()
            .await
            .map_err(anyhow::Error::msg)?,
        Some(original.identity.clone())
    );
    assert_ne!(original.identity, other.identity);
    let attachment = crate::types::AttachmentData {
        name: "captured.txt".into(),
        mime_type: "text/plain".into(),
        data: base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b"captured bytes",
        ),
        size: 14,
        source: crate::types::AttachmentSource::Channel,
    };
    let flow = default
        .session
        .product_data_io
        .begin_owned_flow("captured IM fixture")?;
    let prepared = super::prepare_channel_turn(
        super::ChannelTurnPreparation {
            attachments: vec![attachment],
            uploads_dir: captured.uploads_dir(),
            user_input_spill_dir: captured.user_input_spill_dir(),
            text: "source attachment".into(),
            conversation_id: address.conversation_id,
            turn_id: "turn".into(),
            runtime_authored: false,
            workspace_io_receipt: captured.workspace_io_receipt(),
        },
        &flow,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    flow.settle(None);
    assert!(!prepared.resources.is_empty());
    assert!(
        prepared
            .resources
            .iter()
            .all(|resource| resource.path.starts_with(captured.user_input_spill_dir()))
    );
    assert!(!current.uploads_dir().exists());
    assert!(!current.user_input_spill_dir().exists());
    default.workspace.set_workspace_transition_for_test(false);
    Ok(())
}

#[cfg(feature = "channels")]
struct ChannelCancellationBarrierLlmClient {
    calls: std::sync::atomic::AtomicUsize,
    routing_calls: std::sync::atomic::AtomicUsize,
    complete_intent_classification: bool,
    started: std::sync::atomic::AtomicBool,
    started_notify: tokio::sync::Notify,
}

#[cfg(feature = "channels")]
impl ChannelCancellationBarrierLlmClient {
    fn new() -> Self {
        Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            routing_calls: std::sync::atomic::AtomicUsize::new(0),
            complete_intent_classification: false,
            started: std::sync::atomic::AtomicBool::new(false),
            started_notify: tokio::sync::Notify::new(),
        }
    }

    fn after_intent_router() -> Self {
        Self {
            complete_intent_classification: true,
            ..Self::new()
        }
    }

    async fn wait_started(&self) {
        if self.complete_intent_classification {
            let notified = self.started_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.started.load(std::sync::atomic::Ordering::Acquire) {
                notified.await;
            }
        } else {
            if self.started.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            self.started_notify.notified().await;
        }
    }

    async fn wait_for_cancel(
        &self,
        request: &echo_agent::llm::ChatRequest,
    ) -> echo_agent::error::Result<()> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.started
            .store(true, std::sync::atomic::Ordering::Release);
        self.started_notify.notify_waiters();
        request
            .cancel_token
            .clone()
            .unwrap_or_default()
            .cancelled()
            .await;
        Err(echo_agent::error::ReactError::Agent(Box::new(
            echo_agent::error::AgentError::Cancelled(
                "channel cancellation barrier observed root cancel".to_string(),
            ),
        )))
    }
}

#[cfg(feature = "channels")]
impl echo_agent::llm::LlmClient for ChannelCancellationBarrierLlmClient {
    fn chat(
        &self,
        request: echo_agent::llm::ChatRequest,
    ) -> futures::future::BoxFuture<'_, echo_agent::error::Result<echo_agent::llm::ChatResponse>>
    {
        Box::pin(async move {
            if !self.complete_intent_classification {
                self.wait_for_cancel(&request).await?;
                return Err(echo_agent::error::ReactError::Other(
                    "channel cancellation barrier returned unexpectedly".to_string(),
                ));
            }
            // Only the 24-steer fixture completes intent before parking its original ReAct stream.
            let classifier = request.messages.len() == 1
                && request.messages.first().is_some_and(|message| {
                    message.role == echo_agent::llm::types::Role::User
                        && message.text_content().is_some_and(|text| {
                            text.starts_with("You are an intent classifier for an AI agent system.")
                        })
                });
            if classifier {
                self.routing_calls
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                return echo_agent::testing::MockLlmClient::new()
                    .with_response(r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#)
                    .chat(request)
                    .await;
            }
            Err(echo_agent::error::ReactError::Other(
                "unexpected non-classifier chat request before the held original stream closes"
                    .to_string(),
            ))
        })
    }

    fn chat_stream(
        &self,
        request: echo_agent::llm::ChatRequest,
    ) -> futures::future::BoxFuture<
        '_,
        echo_agent::error::Result<
            futures::stream::BoxStream<
                'static,
                echo_agent::error::Result<echo_agent::llm::ChatChunk>,
            >,
        >,
    > {
        Box::pin(async move {
            self.wait_for_cancel(&request).await?;
            Err(echo_agent::error::ReactError::Other(
                "channel cancellation barrier returned unexpectedly".to_string(),
            ))
        })
    }

    fn model_name(&self) -> &str {
        "channel-cancellation-barrier"
    }
}

#[cfg(feature = "channels")]
#[test]
fn channel_budget_parser_accepts_positive_or_unbounded() {
    assert_eq!(super::parse_channel_budget("42", "token"), Ok(Some(42)));
    assert_eq!(super::parse_channel_budget("unbounded", "time"), Ok(None));
    assert!(super::parse_channel_budget("0", "time").is_err());
}

#[cfg(feature = "channels")]
#[test]
fn resume_dispatch_keeps_one_original_conversation_authority() -> Result<(), String> {
    use crate::tasks::task_runtime::{RunTurnOrigin, TaskRunResumeIdentity};

    let identity = TaskRunResumeIdentity {
        run_id: "run-a".to_string(),
        workspace_id: "workspace-a".to_string(),
        conversation_id: "conversation-a".to_string(),
        root_message_id: "root-a".to_string(),
        created_at: chrono::Utc::now(),
        goal_revision: 3,
        journal_sequence: 11,
        continuation_enabled: true,
        execution_profile: crate::tasks::task_runtime::TaskRunExecutionProfile::conversation_turn(),
        project_binding: None,
    };
    let binding = super::channel_resume_dispatch(identity.clone(), true, "surface-turn");
    let without_auto_continue =
        super::channel_resume_dispatch(identity.clone(), false, "surface-turn");
    assert_eq!(binding, without_auto_continue);
    assert_eq!(binding.run_id.as_deref(), Some("run-a"));
    assert_eq!(binding.turn_id, "surface-turn");
    assert_eq!(binding.root_message_id, "root-a");
    assert_eq!(binding.origin, RunTurnOrigin::Resume);
    assert_eq!(binding.expected_resume.as_ref(), Some(&identity));
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn resume_rejects_new_attachments_before_admission() {
    assert!(!super::channel_resume_rejects_attachments(false, 0));
    assert!(!super::channel_resume_rejects_attachments(false, 2));
    assert!(!super::channel_resume_rejects_attachments(true, 0));
    assert!(super::channel_resume_rejects_attachments(true, 1));
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn completed_channel_operation_wins_simultaneous_cancel_safe_point() {
    let cancel = echo_agent::agent::CancellationToken::new();
    cancel.cancel();
    let outcome = super::await_channel_operation(cancel, async { "committed" }).await;
    assert_eq!(outcome, Some("committed"));
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn reset_gc_removes_only_the_exact_sender_incarnation() -> Result<(), String> {
    use echo_agent::memory::{ConversationStore, FileConversationStore, NewConversation};
    use echo_agent::state::{AgentCheckpoint, FileRuntimeStateStore, RuntimeStateStore};

    let temp = std::env::temp_dir().join(format!("eko-channel-reset-gc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp).map_err(|error| error.to_string())?;
    let conversations: std::sync::Arc<dyn ConversationStore> = std::sync::Arc::new(
        FileConversationStore::new(temp.join("conversations"))
            .map_err(|error| error.to_string())?,
    );
    let runtime_state: std::sync::Arc<dyn RuntimeStateStore> = std::sync::Arc::new(
        FileRuntimeStateStore::new(temp.join("runtime")).map_err(|error| error.to_string())?,
    );
    let product_id = "channel-product-alice";
    let retired_id = "channel-runtime-alice-a";
    let retained_id = "channel-runtime-alice-b";
    let other_product_id = "channel-product-bob";
    let other_runtime_id = "channel-runtime-bob-a";
    for conversation_id in [
        product_id,
        retired_id,
        retained_id,
        other_product_id,
        other_runtime_id,
    ] {
        conversations
            .create_conversation(NewConversation {
                conversation_id: conversation_id.to_string(),
                user_id: "default".to_string(),
                agent_type: None,
                title: None,
            })
            .await
            .map_err(|error| error.to_string())?;
    }
    for (scope_id, runtime_id) in [
        (product_id, retired_id),
        (product_id, retained_id),
        (other_product_id, other_runtime_id),
    ] {
        let mut checkpoint = AgentCheckpoint::new(runtime_id);
        checkpoint.payload = AgentCheckpoint::prepare_payload(Vec::new(), None)
            .map_err(|error| error.to_string())?;
        runtime_state
            .save_checkpoint_for_scope(scope_id, &checkpoint)
            .await
            .map_err(|error| error.to_string())?;
    }

    assert!(
        super::AppChannelMessageHandler::clear_runtime_incarnation_stores(
            Some(conversations.clone()),
            Some(runtime_state.clone()),
            product_id,
            retired_id,
        )
        .await?
    );
    assert!(
        conversations
            .get_conversation(product_id)
            .await
            .map_err(|error| error.to_string())?
            .is_some()
    );
    assert!(
        conversations
            .get_conversation(retired_id)
            .await
            .map_err(|error| error.to_string())?
            .is_none()
    );
    assert!(
        runtime_state
            .get_checkpoint(retired_id)
            .await
            .map_err(|error| error.to_string())?
            .is_none()
    );
    assert!(
        runtime_state
            .get_checkpoint(retained_id)
            .await
            .map_err(|error| error.to_string())?
            .is_some()
    );
    assert!(
        runtime_state
            .get_checkpoint(other_runtime_id)
            .await
            .map_err(|error| error.to_string())?
            .is_some()
    );
    let _cleanup = std::fs::remove_dir_all(temp);
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn session_retirement_marks_every_exact_workspace_owner_for_the_incarnation() {
    let gate = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let obligation = |workspace_id: &str,
                      workspace_generation: &str,
                      runtime_state_id: &str,
                      incarnation_id: &str| {
        let key = super::ChannelRuntimeOwnerKey {
            workspace_id: workspace_id.to_string(),
            workspace_generation: workspace_generation.to_string(),
            runtime_state_id: runtime_state_id.to_string(),
        };
        (
            key.clone(),
            super::ChannelRuntimeObligation {
                key,
                product_conversation_id: "stable-product".to_string(),
                incarnation_id: incarnation_id.to_string(),
                phase: super::ChannelRetirementPhase::Active,
            },
        )
    };
    {
        let mut obligations = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        obligations.extend([
            obligation("workspace-a", "generation-a", "agent-runtime", "inc-a"),
            obligation("workspace-b", "generation-b", "agent-runtime", "inc-a"),
            obligation("workspace-c", "generation-c", "agent-runtime", "inc-b"),
        ]);
    }

    super::ChannelSessionCoordinator::mark_incarnation_pending(&gate, "inc-a");

    let obligations = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let pending = obligations
        .values()
        .filter(|obligation| obligation.phase == super::ChannelRetirementPhase::RetirePending)
        .map(|obligation| {
            (
                obligation.key.workspace_id.as_str(),
                obligation.key.workspace_generation.as_str(),
            )
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        pending,
        std::collections::BTreeSet::from([
            ("workspace-a", "generation-a"),
            ("workspace-b", "generation-b"),
        ])
    );
    assert!(obligations.values().any(|obligation| {
        obligation.incarnation_id == "inc-b"
            && obligation.phase == super::ChannelRetirementPhase::Active
    }));
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn handler_gc_failure_and_cancel_keep_the_exact_obligation_for_retry() -> Result<(), String> {
    let key = super::ChannelRuntimeOwnerKey {
        workspace_id: "workspace-a".to_string(),
        workspace_generation: "generation-a".to_string(),
        runtime_state_id: "runtime-a".to_string(),
    };
    let gate = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::from([(
        key.clone(),
        super::ChannelRuntimeObligation {
            key: key.clone(),
            product_conversation_id: "product-a".to_string(),
            incarnation_id: "incarnation-a".to_string(),
            phase: super::ChannelRetirementPhase::RetirePending,
        },
    )])));

    let failed =
        super::await_channel_retirement(echo_agent::agent::CancellationToken::new(), async {
            Err::<(), _>("injected GC failure".to_string())
        })
        .await;
    assert!(matches!(
        failed,
        Err(super::ChannelSessionRetirementError::Failed(_))
    ));
    assert!(
        gate.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&key)
    );

    let cancel = echo_agent::agent::CancellationToken::new();
    cancel.cancel();
    let cancelled = super::await_channel_retirement(cancel, async {
        futures::future::pending::<Result<(), String>>().await
    })
    .await;
    assert_eq!(
        cancelled,
        Err(super::ChannelSessionRetirementError::Cancelled)
    );
    let mut obligations = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let retained = obligations
        .get_mut(&key)
        .ok_or_else(|| "cancelled GC consumed the exact obligation".to_string())?;
    retained.phase = super::ChannelRetirementPhase::GcPending;
    obligations.remove(&key);
    assert!(obligations.is_empty());
    Ok::<(), String>(())
}

#[cfg(feature = "channels")]
#[test]
fn product_identity_is_stable_while_agent_and_cache_follow_incarnation() {
    let alice = super::AppChannelMessageHandler::conversation_id("qqbot", "shared-group", "alice");
    let alice_again =
        super::AppChannelMessageHandler::conversation_id("qqbot", "shared-group", "alice");
    let bob = super::AppChannelMessageHandler::conversation_id("qqbot", "shared-group", "bob");
    let other_chat = super::AppChannelMessageHandler::conversation_id("qqbot", "other", "alice");
    let other_channel =
        super::AppChannelMessageHandler::conversation_id("feishu", "shared-group", "alice");
    assert_eq!(alice, alice_again);
    assert!(alice.starts_with("channel:sha256:"));
    assert_ne!(alice, bob);
    assert_ne!(alice, other_chat);
    assert_ne!(alice, other_channel);

    let alice_agent_a =
        super::AppChannelMessageHandler::agent_conversation_id(&alice, "incarnation-a");
    let alice_agent_b =
        super::AppChannelMessageHandler::agent_conversation_id(&alice, "incarnation-b");
    let bob_agent = super::AppChannelMessageHandler::agent_conversation_id(&bob, "incarnation-a");
    assert!(alice_agent_a.starts_with("channel-runtime:sha256:"));
    assert_ne!(alice_agent_a, alice_agent_b);
    assert_ne!(alice_agent_a, bob_agent);

    let alice_cache_a = super::AppChannelMessageHandler::cache_user_id(&alice, "incarnation-a");
    let alice_cache_b = super::AppChannelMessageHandler::cache_user_id(&alice, "incarnation-b");
    assert!(alice_cache_a.starts_with("im-"));
    assert_ne!(alice_cache_a, alice_cache_b);
}

#[cfg(feature = "channels")]
#[test]
fn session_end_replaces_only_the_exact_surface_pump_slot() -> Result<(), String> {
    let coordinator = super::ChannelSessionCoordinator::new();
    let alice = super::ChannelSurfaceIdentity {
        channel_id: "qq".to_string(),
        chat_id: "group".to_string(),
        sender_id: "alice".to_string(),
    };
    let bob = super::ChannelSurfaceIdentity {
        sender_id: "bob".to_string(),
        ..alice.clone()
    };
    let alice_old = coordinator.input_pump(&alice);
    let bob_slot = coordinator.input_pump(&bob);
    coordinator
        .lifecycle
        .lock()
        .map_err(|_| "channel lifecycle test registry is unavailable".to_string())?
        .entry(alice.clone())
        .or_default()
        .current_incarnation_id = Some("ended-incarnation".to_string());
    coordinator.record_session_end(echo_agent::channels::SessionEndInfo {
        channel_id: alice.channel_id.clone(),
        chat_id: alice.chat_id.clone(),
        sender_id: alice.sender_id.clone(),
        incarnation_id: "ended-incarnation".to_string(),
        reason: echo_agent::channels::SessionEndReason::TimeoutReplaced,
    });
    let alice_new = coordinator.input_pump(&alice);
    assert!(!Arc::ptr_eq(&alice_old, &alice_new));
    assert!(Arc::ptr_eq(&bob_slot, &coordinator.input_pump(&bob)));
    assert!(alice_old.kick().is_err());
    assert!(alice_new.kick().is_ok());
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn stale_session_end_does_not_shutdown_the_replacement_pump() -> Result<(), String> {
    let coordinator = super::ChannelSessionCoordinator::new();
    let surface = super::ChannelSurfaceIdentity {
        channel_id: "qq".to_string(),
        chat_id: "group".to_string(),
        sender_id: "alice".to_string(),
    };
    coordinator
        .lifecycle
        .lock()
        .map_err(|_| "channel lifecycle test registry is unavailable".to_string())?
        .entry(surface.clone())
        .or_default()
        .current_incarnation_id = Some("replacement".to_string());
    let replacement = coordinator.input_pump(&surface);

    coordinator.record_session_end(echo_agent::channels::SessionEndInfo {
        channel_id: surface.channel_id.clone(),
        chat_id: surface.chat_id.clone(),
        sender_id: surface.sender_id.clone(),
        incarnation_id: "retired".to_string(),
        reason: echo_agent::channels::SessionEndReason::TimeoutReplaced,
    });

    assert!(Arc::ptr_eq(&replacement, &coordinator.input_pump(&surface)));
    assert!(replacement.kick().is_ok());
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn active_surface_identity_is_typed_and_delimiter_safe() {
    let left = super::AppChannelMessageHandler::active_surface_identity("qq", "a:sender:b", "c");
    let right = super::AppChannelMessageHandler::active_surface_identity("qq", "a", "b:sender:c");
    assert_ne!(left, right);
    let identities = std::collections::HashSet::from([left, right]);
    assert_eq!(identities.len(), 2);
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn late_framework_end_callback_cannot_clear_registered_replacement() -> Result<(), String> {
    use echo_agent::channels::{
        ChatType, InboundMessage, MessageHandler, SessionConfig, SessionHandler,
    };

    let coordinator = std::sync::Arc::new(super::ChannelSessionCoordinator::new());
    let factory_coordinator = std::sync::Arc::clone(&coordinator);
    let end_coordinator = std::sync::Arc::clone(&coordinator);
    let instances = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory_instances = std::sync::Arc::clone(&instances);
    let handler = SessionHandler::new(
        SessionConfig::default(),
        move |instance: &echo_agent::channels::ChannelSessionInstance| {
            let registration = factory_coordinator.register(instance);
            match factory_instances.lock() {
                Ok(mut instances) => instances.push((instance.clone(), registration)),
                Err(poisoned) => poisoned.into_inner().push((instance.clone(), registration)),
            }
            Box::new(SessionIdentityProbe) as Box<dyn MessageHandler>
        },
    )
    .with_on_session_end(move |info| end_coordinator.record_session_end(info));
    let message = |text: &str, id: &str| {
        InboundMessage::new(
            "channel",
            "sender",
            "conversation",
            ChatType::Direct,
            text,
            id,
        )
    };

    handler
        .handle(message("first", "m1"))
        .await
        .map_err(|error| error.to_string())?;
    handler
        .handle(message("reset chat", "m2"))
        .await
        .map_err(|error| error.to_string())?;
    let captured = match instances.lock() {
        Ok(instances) => instances.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    if captured.len() != 2 || captured.iter().any(|(_, result)| result.is_err()) {
        return Err("framework replacement did not register both incarnations".to_string());
    }
    let replacement = captured
        .get(1)
        .map(|(instance, _)| instance.clone())
        .ok_or_else(|| "replacement instance is missing".to_string())?;
    let surface_id = super::ChannelSessionCoordinator::surface_id(&replacement);
    let lifecycle = coordinator
        .lifecycle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let record = lifecycle
        .get(&surface_id)
        .ok_or_else(|| "replacement lifecycle record is missing".to_string())?;
    if record.current_incarnation_id.as_deref() != Some(replacement.incarnation_id().as_str())
        || record.pending_ended_incarnation_id.is_some()
    {
        return Err("late end callback cleared the replacement incarnation".to_string());
    }
    Ok(())
}

#[cfg(feature = "channels")]
type SessionRegistrations =
    std::sync::Arc<std::sync::Mutex<Vec<(String, Result<Option<String>, String>)>>>;

#[cfg(feature = "channels")]
fn coordinator_session_handler(
    coordinator: &std::sync::Arc<super::ChannelSessionCoordinator>,
    registrations: &SessionRegistrations,
) -> echo_agent::channels::SessionHandler {
    use echo_agent::channels::{MessageHandler, SessionConfig, SessionHandler};

    let factory_coordinator = std::sync::Arc::clone(coordinator);
    let end_coordinator = std::sync::Arc::clone(coordinator);
    let factory_registrations = std::sync::Arc::clone(registrations);
    SessionHandler::new(
        SessionConfig::default(),
        move |instance: &echo_agent::channels::ChannelSessionInstance| {
            let registration = factory_coordinator
                .register(instance)
                .map(|(previous, _gate)| previous);
            match factory_registrations.lock() {
                Ok(mut entries) => entries.push((instance.incarnation_id(), registration)),
                Err(poisoned) => poisoned
                    .into_inner()
                    .push((instance.incarnation_id(), registration)),
            }
            Box::new(SessionIdentityProbe) as Box<dyn MessageHandler>
        },
    )
    .with_on_session_end(move |info| end_coordinator.record_session_end(info))
}

#[cfg(feature = "channels")]
fn registered_previous(
    registrations: &SessionRegistrations,
    index: usize,
) -> Result<(String, Result<Option<String>, String>), String> {
    let entries = registrations
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    entries
        .get(index)
        .cloned()
        .ok_or_else(|| format!("session registration {index} is missing"))
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn shutdown_end_releases_the_coordinator_for_the_same_surface() -> Result<(), String> {
    use echo_agent::channels::{ChatType, InboundMessage, MessageHandler};

    let coordinator = std::sync::Arc::new(super::ChannelSessionCoordinator::new());
    let registrations = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let surface = super::ChannelSurfaceIdentity {
        channel_id: "channel".to_string(),
        chat_id: "conversation".to_string(),
        sender_id: "sender".to_string(),
    };
    let message = |text: &str, id: &str| {
        InboundMessage::new(
            "channel",
            "sender",
            "conversation",
            ChatType::Direct,
            text,
            id,
        )
    };

    let first = coordinator_session_handler(&coordinator, &registrations);
    first
        .handle(message("first", "m1"))
        .await
        .map_err(|error| error.to_string())?;
    let (first_incarnation, first_registration) = registered_previous(&registrations, 0)?;
    let first_previous = first_registration.clone()?;
    if first_previous.is_some() {
        return Err(format!(
            "first admission did not register a fresh incarnation: {first_previous:?}"
        ));
    }

    // Replacing a live incarnation without an exact predecessor stays refused.
    let premature = coordinator_session_handler(&coordinator, &registrations);
    premature
        .handle(message("early", "m2"))
        .await
        .map_err(|error| error.to_string())?;
    let (_, premature_registration) = registered_previous(&registrations, 1)?;
    if premature_registration.is_ok() {
        return Err("a live incarnation was replaced without a predecessor".to_string());
    }

    first.close().await.map_err(|error| error.to_string())?;
    {
        let lifecycle = coordinator
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let record = lifecycle
            .get(&surface)
            .ok_or_else(|| "closed session lifecycle record is missing".to_string())?;
        if record.current_incarnation_id.is_some()
            || record.pending_ended_incarnation_id.as_deref() != Some(first_incarnation.as_str())
        {
            return Err("a successful shutdown did not release the exact incarnation".to_string());
        }
    }

    let reopened = coordinator_session_handler(&coordinator, &registrations);
    reopened
        .handle(message("second", "m3"))
        .await
        .map_err(|error| error.to_string())?;
    let (reopened_incarnation, reopened_registration) = registered_previous(&registrations, 2)?;
    let reopened_previous = reopened_registration.clone()?;
    if reopened_previous.as_deref() != Some(first_incarnation.as_str()) {
        return Err(format!(
            "reopened admission did not carry the closed predecessor: {reopened_previous:?}"
        ));
    }
    if reopened_incarnation == first_incarnation {
        return Err("reopened admission reused the closed incarnation".to_string());
    }
    let lifecycle = coordinator
        .lifecycle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let record = lifecycle
        .get(&surface)
        .ok_or_else(|| "reopened lifecycle record is missing".to_string())?;
    if record.current_incarnation_id.as_deref() != Some(reopened_incarnation.as_str()) {
        return Err("reopened session did not become the current incarnation".to_string());
    }
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn stale_coordinator_rejects_rotation_without_changing_framework_instance()
-> Result<(), String> {
    use echo_agent::channels::{ChatType, InboundMessage, MessageHandler, SessionHandler};

    let instance_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let factory_slot = std::sync::Arc::clone(&instance_slot);
    let handler = SessionHandler::with_defaults(
        move |instance: &echo_agent::channels::ChannelSessionInstance| {
            match factory_slot.lock() {
                Ok(mut slot) => *slot = Some(instance.clone()),
                Err(poisoned) => *poisoned.into_inner() = Some(instance.clone()),
            }
            Box::new(SessionIdentityProbe) as Box<dyn MessageHandler>
        },
    );
    handler
        .handle(InboundMessage::new(
            "channel",
            "sender",
            "conversation",
            ChatType::Direct,
            "first",
            "m1",
        ))
        .await
        .map_err(|error| error.to_string())?;
    let instance = match instance_slot.lock() {
        Ok(slot) => slot.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
    .ok_or_else(|| "framework instance is missing".to_string())?;
    let coordinator = super::ChannelSessionCoordinator::new();
    coordinator.register(&instance)?;
    let surface_id = super::ChannelSessionCoordinator::surface_id(&instance);
    {
        let mut lifecycle = coordinator
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let record = lifecycle.entry(surface_id.clone()).or_default();
        record.current_incarnation_id = Some("stale-incarnation".to_string());
    }
    let before = instance.incarnation_id();
    if coordinator.rotate(&surface_id, &instance).is_ok() || instance.incarnation_id() != before {
        return Err("stale coordinator mutated the framework incarnation".to_string());
    }
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn task_dispatcher_does_not_intercept_pinned_foreground_controls() {
    assert!(super::is_task_run_control_command("/task-resume"));
    assert!(super::is_task_run_control_command("/subagent-message"));
    assert!(super::is_task_run_control_command("/subagent-wait"));
    assert!(!super::is_task_run_control_command("/stop"));
    assert!(!super::is_task_run_control_command("/reset"));
    assert!(!super::is_task_run_control_command("/steer"));
}

#[cfg(feature = "channels")]
#[test]
fn cancellation_barrier_preserves_pin_while_root_snapshot_is_valid() -> Result<(), String> {
    use crate::foreground_turn::{
        ForegroundTurnControl, ForegroundTurnError, ForegroundTurnSettlement, ForegroundTurnSurface,
    };

    let control = ForegroundTurnControl::default();
    let settled = Ok(ForegroundTurnSettlement {
        workspace_id: "workspace-a".to_string(),
        surface: ForegroundTurnSurface::Channel,
        conversation_id: "conversation-a".to_string(),
        turn_id: "root-turn".to_string(),
        outcome: crate::chat_driver::TurnOutcome::Completed,
    });
    assert!(super::channel_cancel_barrier_complete(
        &control,
        "workspace-a",
        "conversation-a",
        "root-turn",
        &settled,
    ));
    let no_active = Err(ForegroundTurnError::NoActiveTurn {
        surface: ForegroundTurnSurface::Channel,
        conversation_id: "conversation-a".to_string(),
    });
    assert!(super::channel_cancel_barrier_complete(
        &control,
        "workspace-a",
        "conversation-a",
        "root-turn",
        &no_active,
    ));

    let lease = control
        .begin_scoped(
            "workspace-a",
            ForegroundTurnSurface::Channel,
            "conversation-a",
            "root-turn",
        )
        .map_err(|error| error.to_string())?;
    assert!(!super::channel_cancel_barrier_complete(
        &control,
        "workspace-a",
        "conversation-a",
        "root-turn",
        &no_active,
    ));
    assert!(super::channel_cancel_barrier_complete(
        &control,
        "workspace-a",
        "conversation-a",
        "stale-root",
        &no_active,
    ));
    assert!(!super::channel_cancel_barrier_complete(
        &control,
        "workspace-a",
        "conversation-a",
        "root-turn",
        &Err(ForegroundTurnError::StateUnavailable),
    ));
    drop(lease);
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn retirement_foreground_root_remains_stoppable_until_settlement() -> Result<(), String> {
    use crate::foreground_turn::{ForegroundTurnControl, ForegroundTurnSurface};

    let control = std::sync::Arc::new(ForegroundTurnControl::default());
    let lease = control
        .begin_scoped(
            "workspace-b",
            ForegroundTurnSurface::Channel,
            "stable-product",
            "retirement-root",
        )
        .map_err(|error| error.to_string())?;
    let cancel = lease.cancellation_token();
    let cancel_control = std::sync::Arc::clone(&control);
    let stop = tokio::spawn(async move {
        super::channel_cancel_root(
            cancel_control.as_ref(),
            "workspace-b",
            "stable-product",
            "retirement-root",
        )
        .await
    });
    cancel.cancelled().await;
    assert!(
        control
            .snapshot_scoped(
                "workspace-b",
                ForegroundTurnSurface::Channel,
                "stable-product",
            )
            .is_some()
    );
    lease
        .settle_after_observers(crate::chat_driver::TurnOutcome::Cancelled)
        .await
        .map_err(|error| error.to_string())?;
    stop.await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    assert!(
        control
            .snapshot_scoped(
                "workspace-b",
                ForegroundTurnSurface::Channel,
                "stable-product",
            )
            .is_none()
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn run_resume_settlement_waits_for_live_steer_terminal_projection() -> Result<(), String> {
    use crate::foreground_turn::{
        ForegroundTerminalProjector, ForegroundTurnControl, ForegroundTurnSurface,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    let control = ForegroundTurnControl::default();
    let lease = control
        .begin_scoped(
            "workspace-planned-resume",
            ForegroundTurnSurface::Channel,
            "conversation-planned-resume",
            "planned-resume-root",
        )
        .map_err(|error| error.to_string())?;
    let (release_observer, observer_release) = tokio::sync::oneshot::channel();
    let projected = Arc::new(AtomicBool::new(false));
    let projected_for_callback = Arc::clone(&projected);
    let projector: ForegroundTerminalProjector = Arc::new(move |_outcome| {
        let projected = Arc::clone(&projected_for_callback);
        Box::pin(async move {
            projected.store(true, Ordering::SeqCst);
            Ok(())
        })
    });
    control
        .supervise_input_lifecycle_scoped(
            "workspace-planned-resume",
            ForegroundTurnSurface::Channel,
            "conversation-planned-resume",
            "planned-resume-root",
            async move {
                observer_release.await.map_err(|error| error.to_string())?;
                Ok(())
            },
            projector,
        )
        .map_err(|error| error.to_string())?;
    let settling = tokio::spawn(async move {
        super::settle_channel_turn_after_input_observers(
            lease,
            crate::chat_driver::TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                "planned_resume",
                "injected planned resume failure",
            )),
        )
        .await
    });
    tokio::task::yield_now().await;

    assert!(!settling.is_finished());
    assert!(!projected.load(Ordering::SeqCst));
    assert!(
        control
            .snapshot_scoped(
                "workspace-planned-resume",
                ForegroundTurnSurface::Channel,
                "conversation-planned-resume",
            )
            .is_some()
    );
    release_observer
        .send(())
        .map_err(|_| "planned resume observer already ended".to_string())?;
    let outcome = settling
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;

    assert!(matches!(
        outcome,
        crate::chat_driver::TurnOutcome::Failed(_)
    ));
    assert!(projected.load(Ordering::SeqCst));
    assert!(
        control
            .snapshot_scoped(
                "workspace-planned-resume",
                ForegroundTurnSurface::Channel,
                "conversation-planned-resume",
            )
            .is_none()
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn live_observer_failure_cancels_exact_recovery_without_poisoning_frontier()
-> Result<(), String> {
    use crate::chat_event_log::{ChatEventLog, ChatEventRetention};
    use crate::conversation_input::{
        ConversationInputAddress, ConversationInputPhase, ConversationInputService,
    };
    use crate::foreground_turn::{ForegroundTurnControl, ForegroundTurnSurface};

    let temporary = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = ConversationInputService::new(Arc::new(
        ChatEventLog::open(temporary.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?,
    ));
    let address = ConversationInputAddress {
        workspace_id: "workspace-observer-failure".to_string(),
        conversation_id: "conversation-observer-failure".to_string(),
    };
    service
        .submit(
            address.clone(),
            "observer-failure-input".to_string(),
            "recover me".to_string(),
            Vec::new(),
        )
        .await
        .map_err(|error| error.to_string())?;
    let projection = service
        .dispatch_next(&address, "observer-failure-turn".to_string())
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "observer failure input was not dispatched".to_string())?;
    let attempt = super::channel_input_attempt(&projection)?;
    service
        .recovery_required(attempt.clone(), "injected observer failure".to_string())
        .await
        .map_err(|error| error.to_string())?;
    let observed_phase = Arc::new(std::sync::Mutex::new(Some(
        ConversationInputPhase::RecoveryRequired,
    )));
    let projector =
        super::channel_live_terminal_projector(service.clone(), attempt, observed_phase);
    let control = ForegroundTurnControl::default();
    let lease = control
        .begin_scoped(
            &address.workspace_id,
            ForegroundTurnSurface::Channel,
            &address.conversation_id,
            "observer-failure-turn",
        )
        .map_err(|error| error.to_string())?;
    control
        .supervise_input_lifecycle_scoped(
            &address.workspace_id,
            ForegroundTurnSurface::Channel,
            &address.conversation_id,
            "observer-failure-turn",
            async { Err("injected observer runtime failure".to_string()) },
            projector,
        )
        .map_err(|error| error.to_string())?;

    let settlement = lease
        .settle_after_observers(crate::chat_driver::TurnOutcome::Completed)
        .await
        .map_err(|error| error.to_string())?;
    assert!(matches!(
        settlement.outcome,
        crate::chat_driver::TurnOutcome::Failed(_)
    ));
    let frontier = service
        .list(&address)
        .await
        .map_err(|error| error.to_string())?;
    assert!(frontier.items.is_empty());
    let terminal = service
        .submit(
            address,
            "observer-failure-input".to_string(),
            "recover me".to_string(),
            Vec::new(),
        )
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(terminal.phase, ConversationInputPhase::Cancelled);
    assert!(!terminal.drained);
    assert_eq!(
        terminal.reason.as_deref(),
        Some("injected observer failure")
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn continuation_uses_stable_root_for_control_and_current_turn_for_steer() {
    use crate::foreground_turn::{ForegroundTurnSnapshot, ForegroundTurnSurface};

    let snapshot = ForegroundTurnSnapshot {
        workspace_id: "workspace-a".to_string(),
        surface: ForegroundTurnSurface::Channel,
        conversation_id: "conversation-a".to_string(),
        root_turn_id: "root-turn".to_string(),
        active_turn_id: "continuation-turn".to_string(),
        run_id: Some("conversation-run".to_string()),
        cancellation_requested: false,
    };
    assert!(super::channel_snapshot_matches_root(&snapshot, "root-turn"));
    assert!(!super::channel_snapshot_matches_root(
        &snapshot,
        "continuation-turn"
    ));
    assert_eq!(super::channel_steer_target(&snapshot), "continuation-turn");
}

#[cfg(feature = "channels")]
#[test]
fn framework_owned_channel_root_is_resolved_without_local_pin() -> Result<(), String> {
    use crate::foreground_turn::{ForegroundTurnSnapshot, ForegroundTurnSurface};

    let unrelated = ForegroundTurnSnapshot {
        workspace_id: "workspace-a".to_string(),
        surface: ForegroundTurnSurface::Gui,
        conversation_id: "sender-conversation".to_string(),
        root_turn_id: "gui-root".to_string(),
        active_turn_id: "gui-root".to_string(),
        run_id: None,
        cancellation_requested: false,
    };
    let extraction = ForegroundTurnSnapshot {
        workspace_id: "workspace-a".to_string(),
        surface: ForegroundTurnSurface::Channel,
        conversation_id: "sender-conversation".to_string(),
        root_turn_id: "extract-root".to_string(),
        active_turn_id: "extract-root".to_string(),
        run_id: None,
        cancellation_requested: false,
    };
    let resolved = super::channel_snapshot_for_conversation(
        vec![unrelated, extraction],
        "sender-conversation",
    )?
    .ok_or_else(|| "framework-owned channel root was not resolved".to_string())?;
    assert_eq!(resolved.root_turn_id, "extract-root");
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn old_supervisor_cannot_clear_new_active_generation() {
    assert!(super::channel_active_generation_matches(
        Some("turn-2"),
        "turn-2"
    ));
    assert!(!super::channel_active_generation_matches(
        Some("turn-2"),
        "turn-1"
    ));
    assert!(!super::channel_active_generation_matches(None, "turn-1"));
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn foreground_continuation_steers_current_turn_and_root_cancel_settles() -> Result<(), String>
{
    use crate::chat_driver::TurnOutcome;
    use crate::foreground_turn::{ForegroundTurnControl, ForegroundTurnSurface};
    use crate::tasks::task_runtime::{
        RunTurnBinding, RunTurnOrigin, TaskRuntimeStore, TurnVisibility,
    };

    let temporary =
        std::env::temp_dir().join(format!("eko-channel-foreground-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temporary).map_err(|error| error.to_string())?;
    let store =
        std::sync::Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
    // Keep the original application owner alive through driver settlement.
    let mut lifecycle =
        crate::runtime::ApplicationLifecycleOwner::new(echo_agent::agent::CancellationToken::new());
    lifecycle.bind_task_runtime(store.clone());
    let workspace_id = store.active_workspace_id();
    let foreground_turns = ForegroundTurnControl::default();
    let lease = foreground_turns
        .begin_scoped(
            &workspace_id,
            ForegroundTurnSurface::Channel,
            "conversation-a",
            "root-turn",
        )
        .map_err(|error| error.to_string())?;
    let cancel = lease.cancellation_token();
    let llm = std::sync::Arc::new(ChannelCancellationBarrierLlmClient::new());
    let agent = echo_agent::agent::ReactAgentBuilder::new()
        .model("channel-cancellation-barrier")
        .llm_client(llm.clone())
        .build()
        .map(echo_agent::agent::AgentHandle::new)
        .map_err(|error| error.to_string())?;
    let agent_for_steer = agent.clone();
    let turn = crate::prepared_turn::PreparedUserTurn::build(crate::prepared_turn::UserTurnInput {
        text: "continue",
        attachments: &[],
        spill_dir: &temporary,
        conversation_id: Some("conversation-a"),
        turn_id: Some("root-turn"),
    })
    .map_err(|error| error.to_string())?;
    let resources = std::sync::Arc::new(crate::chat_resources::ChatResources {
        notification_source: None,
        execution_scope: crate::workspace::WorkspaceExecutionScope::workspace(
            &crate::workspace::WorkspaceId::from_raw(workspace_id.clone()),
            &temporary,
        ),
        workspace_io_receipt: None,
        pool: None,
        store: Some(store),
        sink: std::sync::Arc::new(ChannelTestSink),
        webhook_emitter: None,
        conv_id: Some("conversation-a".to_string()),
        root_message_id: "root-turn".to_string(),
        attachments: Vec::new(),
        cancel,
        review_integration: None,
        memory_generation: None,
        human_loop_provider: None,
    });
    let binding = RunTurnBinding {
        domain_plugin: None,

        run_id: None,
        turn_id: "continuation-turn".to_string(),
        root_message_id: "root-turn".to_string(),
        origin: RunTurnOrigin::Continuation,
        transcript_visibility: TurnVisibility::Visible,
        expected_resume: None,
    };
    let driver = tokio::spawn(async move {
        crate::foreground_turn::drive_foreground_chat_turn(lease, &agent, &turn, resources, binding)
            .await
    });
    if tokio::time::timeout(std::time::Duration::from_secs(2), llm.wait_started())
        .await
        .is_err()
    {
        if driver.is_finished() {
            let outcome = driver.await.map_err(|error| error.to_string())?;
            return Err(format!(
                "channel driver ended before reaching model cancellation barrier: {outcome:?}"
            ));
        }
        return Err("channel model request did not reach cancellation barrier".to_string());
    }
    let snapshot_wait = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if let Some(snapshot) = foreground_turns.snapshot_scoped(
                &workspace_id,
                ForegroundTurnSurface::Channel,
                "conversation-a",
            ) && snapshot.active_turn_id == "continuation-turn"
            {
                return snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    let snapshot = match snapshot_wait {
        Ok(snapshot) => snapshot,
        Err(_) if driver.is_finished() => {
            let outcome = driver.await.map_err(|error| error.to_string())?;
            return Err(format!(
                "channel driver ended before publishing continuation identity: {outcome:?}"
            ));
        }
        Err(_) => {
            let observed = foreground_turns.snapshot_scoped(
                &workspace_id,
                ForegroundTurnSurface::Channel,
                "conversation-a",
            );
            return Err(format!(
                "continuation turn identity was not published; observed={observed:?}"
            ));
        }
    };
    assert!(super::channel_snapshot_matches_root(&snapshot, "root-turn"));
    let steer_target = super::channel_steer_target(&snapshot).to_string();
    let mut steer_receipt = agent_for_steer
        .steer_input_tracked(
            Some(&steer_target),
            echo_agent::prelude::Message::user("steer continuation".to_string()),
        )
        .await
        .map_err(|error| error.to_string())?;
    assert!(matches!(
        steer_receipt.state(),
        echo_agent::agent::AgentSteerState::Accepted | echo_agent::agent::AgentSteerState::Drained
    ));
    assert_eq!(steer_receipt.turn_id(), "continuation-turn");
    let accepted_but_not_settled = foreground_turns
        .snapshot_scoped(
            &workspace_id,
            ForegroundTurnSurface::Channel,
            "conversation-a",
        )
        .ok_or_else(|| "accepted channel steer released the foreground slot".to_string())?;
    assert_eq!(accepted_but_not_settled.active_turn_id, "continuation-turn");
    assert!(!accepted_but_not_settled.cancellation_requested);

    let settlement = super::channel_cancel_root(
        &foreground_turns,
        &workspace_id,
        "conversation-a",
        "root-turn",
    )
    .await
    .map_err(|error| error.to_string())?;
    assert_eq!(settlement.turn_id, "root-turn");
    if !matches!(settlement.outcome, TurnOutcome::Cancelled) {
        return Err(format!(
            "channel root cancellation settled with {:?}",
            settlement.outcome
        ));
    }
    let settled = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        steer_receipt.wait_for_turn_settled(),
    )
    .await
    .map_err(|_| "tracked channel steer did not settle".to_string())?;
    assert!(matches!(
        settled,
        echo_agent::agent::AgentSteerState::TurnSettled { .. }
    ));
    let _driver_outcome = tokio::time::timeout(std::time::Duration::from_secs(2), driver)
        .await
        .map_err(|_| "cancelled channel driver did not settle".to_string())?
        .map_err(|error| error.to_string())?;
    assert!(
        foreground_turns
            .snapshot_scoped(
                &workspace_id,
                ForegroundTurnSurface::Channel,
                "conversation-a",
            )
            .is_none()
    );
    lifecycle
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .into_result()
        .map_err(|error| error.to_string())?;
    let _cleanup = std::fs::remove_dir_all(&temporary);
    Ok(())
}

#[tokio::test]
async fn full_prompt_queue_recovers_without_poisoning_the_original_session() -> anyhow::Result<()> {
    use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
    let hitl = Arc::new(ChannelHumanLoopProvider::new());
    for attempt in 0..2 {
        let prompts = hitl.subscribe_prompts();
        let mut admitted = hitl.subscribe_prompts();
        let (render, mut output) = tokio::sync::mpsc::channel(1);
        render
            .send(ChannelRenderEvent::Prompt("occupied".into()))
            .await
            .map_err(|_| anyhow::anyhow!("fixture queue unavailable"))?;
        let original = hitl.clone();
        let waiting = tokio::spawn(async move {
            let drive = original.request(HumanLoopRequest::input("original input"));
            drive_with_channel_prompts(drive, prompts, render, original.as_ref()).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), admitted.recv()).await??;
        for _ in 0..3 {
            tokio::task::yield_now().await;
        }
        assert!(!waiting.is_finished());
        assert!(
            matches!(output.recv().await, Some(ChannelRenderEvent::Prompt(text)) if text == "occupied")
        );
        let prompt = tokio::time::timeout(std::time::Duration::from_secs(2), output.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("original prompt missing"))?;
        let ChannelRenderEvent::HitlPrompt { prompt, guard } = prompt else {
            return Err(anyhow::anyhow!("unexpected render event"));
        };
        assert!(guard.started().await?);
        let target = prompt
            .split_whitespace()
            .skip_while(|word| *word != "/reply")
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("original target missing"))?;
        assert!(matches!(
            hitl.try_resolve_message(&format!("/reply {target} answer-{attempt}")),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        assert!(
            matches!(tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await???,
                HumanLoopResponse::Text(text) if text == format!("answer-{attempt}"))
        );
    }
    Ok(())
}

#[tokio::test]
async fn closed_prompt_observer_withdraws_current_im_only_and_gui_can_still_win()
-> anyhow::Result<()> {
    use crate::hitl::{ChannelHumanLoopEntry, PairedHumanLoopProvider, PairedHumanLoopRequest};
    use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
    struct Gui {
        first_gate: Arc<tokio::sync::Notify>,
        second_gate: Arc<tokio::sync::Notify>,
        calls: std::sync::atomic::AtomicUsize,
        second_available: bool,
    }
    impl PairedHumanLoopProvider for Gui {
        fn request_paired(
            &self,
            paired: PairedHumanLoopRequest,
        ) -> futures::future::BoxFuture<'_, echo_agent::error::Result<HumanLoopResponse>> {
            Box::pin(async move {
                paired.validate()?;
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    self.first_gate.notified().await;
                    Ok(HumanLoopResponse::Text("GUI answer".into()))
                } else if self.second_available {
                    self.second_gate.notified().await;
                    Ok(HumanLoopResponse::Text("GUI followup answer".into()))
                } else {
                    Err(echo_agent::error::ReactError::Other(
                        "GUI observer unavailable".into(),
                    ))
                }
            })
        }
    }
    for second_available in [false, true] {
        let hitl = Arc::new(ChannelHumanLoopProvider::new());
        let prompts = hitl.subscribe_prompts();
        let mut admitted = hitl.subscribe_prompts();
        let first_gate = Arc::new(tokio::sync::Notify::new());
        let second_gate = Arc::new(tokio::sync::Notify::new());
        let gui = Arc::new(Gui {
            first_gate: first_gate.clone(),
            second_gate: second_gate.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
            second_available,
        });
        let factory: crate::hitl::ChannelGuiHitlFactory = Arc::new(move |_, _, _| Ok(gui.clone()));
        let entry = Arc::new(ChannelHumanLoopEntry::new(
            hitl.clone(),
            Arc::new(std::sync::Mutex::new(Some(factory))),
            Arc::new(|| Ok(Default::default())),
        ));
        let (render, output) = tokio::sync::mpsc::channel(1);
        drop(output);
        let original = hitl.clone();
        let waiting = tokio::spawn(async move {
            let drive = async move {
                let first = entry
                    .request(HumanLoopRequest::input("paired input"))
                    .await?;
                let mut request = HumanLoopRequest::input("second request in same drive");
                request.timeout = Some(std::time::Duration::from_secs(60));
                let second = entry.request(request).await?;
                Ok::<_, echo_agent::error::ReactError>((first, second))
            };
            drive_with_channel_prompts(drive, prompts, render, original.as_ref()).await
        });
        let first_prompt =
            tokio::time::timeout(std::time::Duration::from_secs(2), admitted.recv()).await??;
        let old_target = first_prompt
            .split_whitespace()
            .skip_while(|word| *word != "/reply")
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("first target missing"))?
            .to_string();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(
                    hitl.try_resolve_message("ordinary text"),
                    ChannelHumanLoopResolution::NoPending
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await?;
        first_gate.notify_one();
        let second_prompt =
            tokio::time::timeout(std::time::Duration::from_secs(2), admitted.recv()).await??;
        assert!(!second_prompt.contains(&old_target));
        assert!(!matches!(
            hitl.try_resolve_message(&format!("/reply {old_target} late")),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        // Require the actual same-drive followup to withdraw IM before
        // allowing its GUI response. Neither path waits the60s deadline.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if matches!(
                    hitl.try_resolve_message("ordinary text"),
                    ChannelHumanLoopResolution::NoPending
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await?;
        second_gate.notify_one();
        let (first, second) =
            tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await???;
        assert!(matches!(first, HumanLoopResponse::Text(text) if text == "GUI answer"));
        if second_available {
            assert!(
                matches!(second, HumanLoopResponse::Text(text) if text == "GUI followup answer")
            );
        } else {
            assert!(matches!(second, HumanLoopResponse::Rejected { .. }));
        }
        // Same original provider, actual fresh independent renderer/helper.
        let prompts = hitl.subscribe_prompts();
        let (render, mut output) = tokio::sync::mpsc::channel(1);
        let original = hitl.clone();
        let next = tokio::spawn(async move {
            drive_with_channel_prompts(
                original.request(HumanLoopRequest::input("next turn")),
                prompts,
                render,
                original.as_ref(),
            )
            .await
        });
        let prompt = tokio::time::timeout(std::time::Duration::from_secs(2), output.recv())
            .await?
            .ok_or_else(|| anyhow::anyhow!("fresh renderer prompt missing"))?;
        let ChannelRenderEvent::HitlPrompt { prompt, guard } = prompt else {
            return Err(anyhow::anyhow!("unexpected fresh renderer event"));
        };
        assert!(guard.started().await?);
        let target = prompt
            .split_whitespace()
            .skip_while(|word| *word != "/reply")
            .nth(1)
            .ok_or_else(|| anyhow::anyhow!("next target missing"))?;
        assert!(matches!(
            hitl.try_resolve_message(&format!("/reply {target} next")),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        assert!(
            matches!(tokio::time::timeout(std::time::Duration::from_secs(2), next).await???, HumanLoopResponse::Text(text) if text == "next")
        );
    }
    Ok(())
}

#[tokio::test]
async fn original_pump_drain_survives_waiter_drop_and_keeps_failure_receipt() -> anyhow::Result<()>
{
    use std::sync::atomic::{AtomicUsize, Ordering};
    let coordinator = Arc::new(super::ChannelSessionCoordinator::new());
    let finished = Arc::new(AtomicUsize::new(0));
    let (release, held) = tokio::sync::oneshot::channel();
    let actor_finished = finished.clone();
    {
        let tasks = coordinator
            .input_pump_tasks
            .lock()
            .map_err(|_| anyhow::anyhow!("pump owner lock"))?;
        let mut original = tasks
            .tasks
            .lock()
            .map_err(|_| anyhow::anyhow!("original pump set unavailable"))?;
        original.spawn(async { Err("original pump failure".to_string()) });
        original.spawn(async move {
            held.await.map_err(|error| error.to_string())?;
            actor_finished.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
    }
    let observer = coordinator.clone();
    let first_waiter = tokio::spawn(async move { observer.join_input_pumps().await });
    // Establish that the drain has actually consumed the first Err while
    // the second original task remains held. Task startup alone is not proof.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let consumed = {
                let tasks = coordinator
                    .input_pump_tasks
                    .lock()
                    .map_err(|_| anyhow::anyhow!("pump owner lock"))?;
                let failed = !tasks
                    .joined_failures
                    .lock()
                    .map_err(|_| anyhow::anyhow!("failure receipts unavailable"))?
                    .is_empty();
                tasks.settlement.is_some() && failed
            };
            if consumed {
                break Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    assert!(coordinator.reopen_input_pump_admission().is_err());
    let observer = coordinator.clone();
    let second_waiter = tokio::spawn(async move { observer.join_input_pumps().await });
    tokio::task::yield_now().await;
    first_waiter.abort();
    assert!(first_waiter.await.is_err());
    assert!(!second_waiter.is_finished());
    assert_eq!(finished.load(Ordering::SeqCst), 0);
    release
        .send(())
        .map_err(|_| anyhow::anyhow!("original task was aborted by waiter drop"))?;
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), second_waiter).await??;
    let second = coordinator.join_input_pumps().await;
    assert_eq!(first, Err("original pump failure".to_string()));
    assert_eq!(second, first);
    assert_eq!(
        coordinator
            .observe_input_pump_settlement()
            .await
            .map_err(anyhow::Error::msg)?
            .failures,
        vec!["original pump failure".to_string()]
    );
    assert_eq!(finished.load(Ordering::SeqCst), 1);
    // The completed diagnostic is an error, but every original task really
    // joined. Only now may explicit reconnect reopen the same coordinator.
    coordinator
        .reopen_input_pump_admission()
        .map_err(anyhow::Error::msg)?;
    assert!(coordinator.join_input_pumps().await.is_ok());
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn actual_cancel_command_cannot_reject_successor_with_reused_request_id() -> anyhow::Result<()>
{
    use crate::hitl::ChannelHumanLoopResolution;
    use echo_agent::channels::{
        ChatType, InboundMessage, MessageHandler, SessionConfig, SessionHandler,
    };
    use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};

    let temporary = tempfile::tempdir()?;
    let state = Arc::new(crate::state::AppState::from_shared(
        channel_test_agent(std::time::Duration::ZERO).map_err(anyhow::Error::msg)?,
        None,
        Arc::new(crate::hitl::HitlDispatcher::new()),
        None,
        None,
        Default::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            temporary.path().join("mcp.json"),
            echo_agent::mcp::McpConfigFile::default(),
        )),
        crate::product_data_io::ProductDataIoService::new(),
    )?);
    let coordinator = Arc::new(super::ChannelSessionCoordinator::new());
    let captured = Arc::new(std::sync::Mutex::new(None));
    let factory_captured = captured.clone();
    let factory_state = state.clone();
    let factory_coordinator = coordinator.clone();
    let foreground = crate::foreground_turn::ForegroundTurnControl::default();
    let factory_foreground = foreground.clone();
    let sessions = SessionHandler::new(
        SessionConfig::default(),
        move |instance: &echo_agent::channels::ChannelSessionInstance| {
            let handler = Arc::new(super::AppChannelMessageHandler::new(
                factory_state.clone(),
                Arc::new(crate::webhook::WebhookEmitter::new()),
                factory_foreground.clone(),
                instance.clone(),
                factory_coordinator.clone(),
            ));
            *factory_captured
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(handler);
            Box::new(SessionIdentityProbe) as Box<dyn MessageHandler>
        },
    );
    sessions
        .handle(InboundMessage::new(
            "test-channel",
            "sender",
            "chat",
            ChatType::Direct,
            "fixture",
            "fixture",
        ))
        .await?;
    let handler = captured
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .ok_or_else(|| anyhow::anyhow!("actual channel handler was not constructed"))?;
    let conv = super::AppChannelMessageHandler::conversation_id("test-channel", "chat", "sender");
    let agent_conv = super::AppChannelMessageHandler::agent_conversation_id(
        &conv,
        &handler.session_instance.incarnation_id(),
    );
    let surface = super::ChannelSessionCoordinator::surface_id(&handler.session_instance);
    let runtime = state.workspace_access().current_control_runtime().await?;
    let lease = foreground.begin_scoped(
        runtime.execution_scope().workspace_id(),
        crate::foreground_turn::ForegroundTurnSurface::Channel,
        &conv,
        "original-root",
    )?;
    handler
        .publish_active_turn(&surface, &conv, &agent_conv, &runtime, "original-root")
        .map_err(anyhow::Error::msg)?;
    lease.retain(super::ChannelActiveTurnOwner::new(
        coordinator.active_turns.clone(),
        surface.clone(),
        "original-root".to_string(),
    ));
    let mut prompts = handler.hitl.subscribe_prompts();
    let mut request = HumanLoopRequest::input("中文\n🙂");
    request.request_id = Some("reusable-id".to_string());
    request.timeout = Some(std::time::Duration::from_secs(2));
    let first_provider = handler.hitl.clone();
    let first_request = request.clone();
    let first = tokio::spawn(async move { first_provider.request(first_request).await });
    let _first_prompt =
        tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv()).await??;
    first.abort();
    let _cancelled = first.await;
    let next_provider = handler.hitl.clone();
    let next = tokio::spawn(async move { next_provider.request(request).await });
    let prompt = tokio::time::timeout(std::time::Duration::from_secs(1), prompts.recv()).await??;
    let target = prompt
        .split("Use /reply ")
        .nth(1)
        .and_then(|suffix| suffix.split_whitespace().next())
        .ok_or_else(|| anyhow::anyhow!("successor target missing"))?;
    let response = handler
        .control_command_response(
            "/cancel",
            &conv,
            &agent_conv,
            "fixture-cache",
            &surface,
            None,
        )
        .await
        .ok_or_else(|| anyhow::anyhow!("actual cancel command was not handled"))?;
    assert!(response.contains(target));
    assert!(!next.is_finished());
    assert!(!lease.cancellation_token().is_cancelled());
    assert!(matches!(
        handler
            .hitl
            .try_resolve_message(&format!("/reply {target} 中文\n🙂")),
        ChannelHumanLoopResolution::Resolved(_)
    ));
    assert!(matches!(next.await??, HumanLoopResponse::Text(text) if text == "中文\n🙂"));
    lease
        .settle_after_observers(crate::chat_driver::TurnOutcome::Completed)
        .await?;
    assert!(
        handler
            .hitl
            .request(HumanLoopRequest::input("owner missing"))
            .await
            .is_err()
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn dropped_old_owner_keeps_replacement_in_real_active_map() -> Result<(), String> {
    let temporary =
        std::env::temp_dir().join(format!("eko-channel-owner-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temporary).map_err(|error| error.to_string())?;
    let agent = channel_test_agent(std::time::Duration::ZERO)?;
    let mcp_runtime =
        std::sync::Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            temporary.join("mcp.json"),
            echo_agent::mcp::McpConfigFile::default(),
        ));
    let state = crate::state::AppState::from_shared(
        agent,
        None,
        std::sync::Arc::new(crate::hitl::HitlDispatcher::new()),
        None,
        None,
        Default::default(),
        mcp_runtime,
        crate::product_data_io::ProductDataIoService::new(),
    )
    .map_err(|error| error.to_string())?;
    let runtime = state
        .workspace_access()
        .current_control_runtime()
        .await
        .map_err(|error| error.to_string())?;
    let active_turns: super::ChannelActiveTurnMap =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let surface =
        super::AppChannelMessageHandler::active_surface_identity("qq", "chat-a", "sender-a");
    {
        let mut active = active_turns
            .lock()
            .map_err(|_| "active turn map lock poisoned".to_string())?;
        active.insert(
            surface.clone(),
            super::ChannelActiveTurn {
                runtime: runtime.clone(),
                agent_conversation_id: "agent-conversation-a".to_string(),
                conversation_id: "conversation-a".to_string(),
                turn_id: "turn-1".to_string(),
            },
        );
    }
    let old_owner = super::ChannelActiveTurnOwner::new(
        std::sync::Arc::clone(&active_turns),
        surface.clone(),
        "turn-1".to_string(),
    );
    {
        let mut active = active_turns
            .lock()
            .map_err(|_| "active turn map lock poisoned".to_string())?;
        active.insert(
            surface.clone(),
            super::ChannelActiveTurn {
                runtime,
                agent_conversation_id: "agent-conversation-a".to_string(),
                conversation_id: "conversation-a".to_string(),
                turn_id: "turn-2".to_string(),
            },
        );
    }
    drop(old_owner);
    let retained_turn = active_turns
        .lock()
        .map_err(|_| "active turn map lock poisoned".to_string())?
        .get(&surface)
        .map(|active| active.turn_id.clone());
    assert_eq!(retained_turn.as_deref(), Some("turn-2"));
    let _cleanup = std::fs::remove_dir_all(&temporary);
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn management_commands_are_classified_exactly() {
    assert!(super::is_agent_management_command("/trace run-1"));
    for command in ["/analysis", "/papers"] {
        assert!(super::is_agent_management_command(command));
    }
    assert!(!super::is_agent_management_command(" /skills list "));
    assert!(!super::is_agent_management_command("/hooks list"));
    assert!(!super::is_agent_management_command("/stop"));
    assert!(!super::is_agent_management_command("/traceable"));
}

#[cfg(feature = "channels")]
#[test]
fn typed_extension_parser_claims_all_families_before_the_model() -> Result<(), String> {
    assert!(
        super::parse_channel_extension_input("/lsp status", "retired-request", "retired-operation")
            .is_err_and(|message| message.contains("retired"))
    );

    for command in ["/skills list", "/plugins list", "/mcp list", "/hooks list"] {
        let parsed = super::parse_channel_extension_input(command, "request-1", "operation-1")?
            .ok_or_else(|| format!("{command} was not claimed by the Extension parser"))?;
        if !matches!(parsed, super::ChannelExtensionInput::Request(_)) {
            return Err(format!("{command} did not produce a typed request"));
        }
    }
    let invalid =
        super::parse_channel_extension_input("/hooks unknown", "request-2", "operation-2")?
            .ok_or_else(|| "invalid Hook command was sent to the model".to_string())?;
    assert!(matches!(
        invalid,
        super::ChannelExtensionInput::ParseFailure {
            kind: crate::extension_commands::ExtensionKind::Hooks,
            ..
        }
    ));
    assert!(
        super::parse_channel_extension_input("ordinary prompt", "request-3", "operation-3")?
            .is_none()
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn non_global_extension_scope_uses_product_data_generation() -> Result<(), String> {
    let temporary = std::env::temp_dir().join(format!(
        "eko-channel-extension-scope-{}",
        uuid::Uuid::new_v4()
    ));
    let workspace_root = temporary.join("workspace");
    std::fs::create_dir_all(&workspace_root).map_err(|error| error.to_string())?;
    let registry =
        crate::workspace::registry::WorkspaceRegistry::with_base_dir(temporary.join("registry"))
            .map_err(|error| error.to_string())?;
    let workspace = registry
        .create_at(
            "channel-extension-scope",
            crate::workspace::WorkspaceKind::General,
            workspace_root,
        )
        .map_err(|error| error.to_string())?;
    let product_data_generation = workspace.opaque_product_data_generation();
    let host_generation = workspace
        .created_at
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);

    let scope = super::channel_extension_scope_from_product_data(
        workspace.id.as_str(),
        product_data_generation.clone(),
        "sender-a",
        "incarnation-a",
    )?;

    assert_ne!(workspace.id.as_str(), "global");
    assert_eq!(scope.workspace_id, workspace.id.as_str());
    assert_eq!(scope.workspace_generation, product_data_generation);
    assert_ne!(scope.workspace_generation, host_generation);
    let decoded: (String, String, u64) =
        serde_json::from_str(&scope.workspace_generation).map_err(|error| error.to_string())?;
    assert_eq!(decoded.0, workspace.id.as_str());
    let _cleanup = std::fs::remove_dir_all(&temporary);
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn shared_developer_catalog_is_parsed_before_chat() -> Result<(), String> {
    for descriptor in crate::developer_commands::DeveloperCommandRegistry::commands() {
        let parsed = super::parse_developer_command(&format!("/{} status", descriptor.name))?
            .ok_or_else(|| format!("/{} was not recognized", descriptor.name))?;
        assert_eq!(parsed.0, descriptor.name);
        assert_eq!(parsed.1, vec!["status"]);
    }
    let alias = super::parse_developer_command("/term list")?
        .ok_or_else(|| "/term was not recognized".to_string())?;
    assert_eq!(alias.0, "terminal");
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn tasks_immediate_response_redacts_and_bounds_multi_megabyte_text() -> Result<(), String> {
    use echo_agent::channels::{ChatType, InboundMessage};
    use futures::StreamExt;

    let secret = "ghp_abcdefghijklmnopqrstuvwxyz1234567890";
    let message = InboundMessage::new(
        "qq",
        "user",
        "conversation",
        ChatType::Direct,
        "/tasks",
        "message-1",
    );
    let huge = format!("Task list token={secret}\n{}", "任务🙂".repeat(500_000));
    let mut stream = super::channel_immediate_response(&message, huge).into_stream();
    let mut texts = Vec::new();
    while let Some(item) = stream.next().await {
        texts.push(item.map_err(|error| error.to_string())?.text);
    }
    let joined = texts.join("\n");
    assert!(!joined.contains(secret));
    assert_eq!(
        texts,
        vec![super::outbound::CHANNEL_LONG_MESSAGE_NOTICE.to_string()]
    );
    assert!(texts.iter().all(|text| text.len() <= 1_800));
    assert!(texts.len() <= super::TEST_OUTPUT_MESSAGE_COUNT);
    Ok(())
}

#[cfg(all(feature = "channels", unix))]
#[tokio::test]
async fn terminal_stream_keeps_fast_output_from_pre_dispatch_subscription() -> Result<(), String> {
    use echo_agent::channels::{ChatType, InboundMessage};
    use futures::StreamExt;

    let terminal = crate::terminal::TerminalService::new();
    let receiver = terminal.subscribe();
    terminal
        .create_with_shell_for_test(
            "channel-fast".to_string(),
            None,
            24,
            80,
            "/bin/sh".to_string(),
        )
        .await?;
    terminal
        .write("channel-fast", b"printf channel-fast-output; exit\n")
        .await?;
    let message = InboundMessage::new(
        "qq",
        "user",
        "conversation",
        ChatType::Direct,
        "/terminal create channel-fast",
        "message-1",
    );
    let mut stream = super::channel_terminal_stream(
        &message,
        "created".to_string(),
        receiver,
        "channel-fast".to_string(),
    );
    let texts = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut texts = Vec::new();
        while let Some(message) = stream.next().await {
            let message = message.map_err(|error| error.to_string())?;
            let exited = message.text.contains("exited:");
            texts.push(message.text);
            if exited {
                break;
            }
        }
        Ok::<_, String>(texts)
    })
    .await
    .map_err(|_| "channel terminal stream did not observe exit".to_string())??;
    assert!(
        texts
            .iter()
            .any(|text| text.contains("channel-fast-output"))
    );
    if !texts.iter().any(|text| text.contains("exited:")) {
        return Err(format!(
            "channel terminal stream ended without exit receipt: {texts:?}"
        ));
    }
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn terminal_stream_accepts_bursty_pty_chunks_until_total_budget() -> Result<(), String> {
    use crate::terminal::{TerminalEvent, TerminalExitReason};
    use echo_agent::channels::{ChatType, InboundMessage};
    use futures::StreamExt;

    let (sender, receiver) = tokio::sync::broadcast::channel(128);
    for _ in 0..64 {
        sender
            .send(TerminalEvent::Output {
                id: "bursty-terminal".to_string(),
                bytes: vec![b'x'],
            })
            .map_err(|error| error.to_string())?;
    }
    sender
        .send(TerminalEvent::Exited {
            id: "bursty-terminal".to_string(),
            reason: TerminalExitReason::ProcessExited,
            exit_code: 0,
            signal: None,
        })
        .map_err(|error| error.to_string())?;
    let message = InboundMessage::new(
        "qq",
        "user",
        "conversation",
        ChatType::Direct,
        "/terminal create bursty-terminal",
        "message-1",
    );
    let mut stream = super::channel_terminal_stream(
        &message,
        "created".to_string(),
        receiver,
        "bursty-terminal".to_string(),
    );
    let mut texts = Vec::new();
    while let Some(item) = stream.next().await {
        texts.push(item.map_err(|error| error.to_string())?.text);
    }
    let joined = texts.join("");
    assert!(joined.contains(&"x".repeat(64)));
    assert!(joined.contains("exited:"));
    assert!(!joined.contains("forwarding detached"));
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn terminal_stream_preserves_utf8_split_at_every_byte() -> Result<(), String> {
    use crate::terminal::{TerminalEvent, TerminalExitReason};
    use echo_agent::channels::{ChatType, InboundMessage};
    use futures::StreamExt;

    let (sender, receiver) = tokio::sync::broadcast::channel(32);
    let expected = "中文🙂";
    for byte in expected.as_bytes() {
        sender
            .send(TerminalEvent::Output {
                id: "utf8-terminal".to_string(),
                bytes: vec![*byte],
            })
            .map_err(|error| error.to_string())?;
    }
    sender
        .send(TerminalEvent::Exited {
            id: "utf8-terminal".to_string(),
            reason: TerminalExitReason::ProcessExited,
            exit_code: 0,
            signal: None,
        })
        .map_err(|error| error.to_string())?;
    let message = InboundMessage::new(
        "qq",
        "user",
        "conversation",
        ChatType::Direct,
        "/terminal create utf8-terminal",
        "message-1",
    );
    let mut stream = super::channel_terminal_stream(
        &message,
        "created".to_string(),
        receiver,
        "utf8-terminal".to_string(),
    );
    let mut joined = String::new();
    while let Some(item) = stream.next().await {
        joined.push_str(&item.map_err(|error| error.to_string())?.text);
    }
    assert!(joined.contains(expected));
    assert!(!joined.contains('\u{fffd}'));
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn terminal_stream_strips_split_csi_and_osc_at_every_byte() -> Result<(), String> {
    use crate::terminal::{TerminalEvent, TerminalExitReason};
    use echo_agent::channels::{ChatType, InboundMessage};
    use futures::StreamExt;

    let (sender, receiver) = tokio::sync::broadcast::channel(32);
    let encoded = b"\x1b[31m\xe4\xb8\xad\xf0\x9f\x99\x82\x1b[0m|\x1b]x\x07\xe6\x96\x87";
    for byte in encoded {
        sender
            .send(TerminalEvent::Output {
                id: "ansi-terminal".to_string(),
                bytes: vec![*byte],
            })
            .map_err(|error| error.to_string())?;
    }
    sender
        .send(TerminalEvent::Exited {
            id: "ansi-terminal".to_string(),
            reason: TerminalExitReason::ProcessExited,
            exit_code: 0,
            signal: None,
        })
        .map_err(|error| error.to_string())?;
    let message = InboundMessage::new(
        "qq",
        "user",
        "conversation",
        ChatType::Direct,
        "/terminal create ansi-terminal",
        "message-1",
    );
    let mut stream = super::channel_terminal_stream(
        &message,
        "created".to_string(),
        receiver,
        "ansi-terminal".to_string(),
    );
    let mut joined = String::new();
    while let Some(item) = stream.next().await {
        joined.push_str(&item.map_err(|error| error.to_string())?.text);
    }
    assert!(joined.contains("中🙂|文"));
    assert!(!joined.contains('\u{1b}'));
    assert!(!joined.contains("31m"));
    assert!(!joined.contains("]x"));
    Ok(())
}

#[cfg(all(feature = "channels", unix))]
#[tokio::test]
async fn terminal_stream_detaches_secret_multi_megabyte_process_at_budget() -> Result<(), String> {
    use echo_agent::channels::{ChatType, InboundMessage};
    use futures::StreamExt;

    let secret = "ghp_abcdefghijklmnopqrstuvwxyz1234567890";
    let terminal = crate::terminal::TerminalService::new();
    let receiver = terminal.subscribe();
    terminal
        .create("channel-budget".to_string(), None, 24, 80)
        .await?;
    terminal
        .write(
            "channel-budget",
            format!(
                "printf 'Bearer {secret} '; head -c 2000000 /dev/zero | tr '\\000' x; sleep 30\r"
            )
            .as_bytes(),
        )
        .await?;
    let message = InboundMessage::new(
        "qq",
        "user",
        "conversation",
        ChatType::Direct,
        "/terminal create channel-budget",
        "message-1",
    );
    let mut stream = super::channel_terminal_stream(
        &message,
        "created".to_string(),
        receiver,
        "channel-budget".to_string(),
    );
    let texts = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let mut texts = Vec::new();
        while let Some(item) = stream.next().await {
            texts.push(item.map_err(|error| error.to_string())?.text);
        }
        Ok::<_, String>(texts)
    })
    .await
    .map_err(|_| "budgeted channel terminal did not settle".to_string())??;
    let joined = texts.join("\n");
    assert!(!joined.contains(secret));
    assert!(!joined.contains("Bearer ghp_"));
    assert!(
        joined.contains("forwarding detached") || joined.contains("exited:"),
        "terminal had no reserved settlement: {joined}"
    );
    if joined.contains("forwarding detached") {
        assert!(terminal.contains("channel-budget"));
    }
    assert!(texts.iter().all(|text| text.len() <= 1_800));
    assert!(texts.len() <= super::TEST_OUTPUT_MESSAGE_COUNT);
    let _closed = terminal.close("channel-budget").await?;
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn downstream_drop_cancels_same_token_without_releasing_registry()
-> Result<(), crate::foreground_turn::ForegroundTurnError> {
    use crate::chat_driver::TurnOutcome;
    use crate::foreground_turn::{ForegroundTurnControl, ForegroundTurnSurface};

    let control = ForegroundTurnControl::default();
    let lease = control.begin(ForegroundTurnSurface::Channel, "channel:test", "turn-1")?;
    let token = lease.cancellation_token();
    let guard = super::ChannelStreamDropGuard(token.clone());
    drop(guard);
    assert!(token.is_cancelled());
    assert!(
        control
            .snapshot(ForegroundTurnSurface::Channel, "channel:test")
            .is_some(),
        "stream disconnect requests cancellation but settlement owns registry release"
    );
    lease.settle_after_observers(TurnOutcome::Cancelled).await?;
    assert!(
        control
            .snapshot(ForegroundTurnSurface::Channel, "channel:test")
            .is_none()
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn channel_observation_preserves_identity_without_terminal() -> Result<(), String> {
    use crate::chat_driver::ChatTurnError;
    use crate::foreground_turn::{ForegroundTurnControl, ForegroundTurnSurface};
    use echo_agent::error::ReactError;
    use futures::StreamExt;

    let temporary = tempfile::tempdir().map_err(|error| error.to_string())?;
    let state = crate::state::AppState::from_shared(
        channel_test_agent(std::time::Duration::ZERO)?,
        None,
        Arc::new(crate::hitl::HitlDispatcher::new()),
        None,
        None,
        Default::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            temporary.path().join("mcp.json"),
            echo_agent::mcp::McpConfigFile::default(),
        )),
        crate::product_data_io::ProductDataIoService::new(),
    )
    .map_err(|error| error.to_string())?;
    let control = ForegroundTurnControl::default();
    let lease = control
        .begin_scoped(
            "workspace-observed",
            ForegroundTurnSurface::Channel,
            "conversation-observed",
            "turn-observed",
        )
        .map_err(|error| error.to_string())?;
    let waiter = control
        .settlement_waiter_scoped(
            "workspace-observed",
            ForegroundTurnSurface::Channel,
            "conversation-observed",
            "turn-observed",
        )
        .map_err(|error| error.to_string())?;
    let coordinator = super::ChannelSessionCoordinator::new();
    let adapter = Arc::new(super::ChannelInputPumpAdapter {
        coordinator: std::sync::Weak::new(),
        retirement: None,
        weixin_identity: None,
        session_instance: None,
        reply_slot: None,
        service_cancel: tokio_util::sync::CancellationToken::new(),
        weixin_delivery: None,
        bound_control_runtime: None,
        active_turns: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        surface_id: super::ChannelSurfaceIdentity {
            channel_id: "test".to_string(),
            chat_id: "test".to_string(),
            sender_id: "test".to_string(),
        },
        app_state: Arc::new(state),
        foreground_turns: control.clone(),
        address: crate::conversation_input::ConversationInputAddress {
            workspace_id: "workspace-observed".to_string(),
            conversation_id: "conversation-observed".to_string(),
        },
        agent_conversation_id: "agent-conversation-observed".to_string(),
        cache_id: "observed-cache".to_string(),
        hitl: Arc::new(super::ChannelHumanLoopProvider::new()),
        gui_hitl_factory: None,
    });
    let (_driver_tx, driver_rx) = tokio::sync::mpsc::channel(1);
    let (_prompt_tx, prompt_rx) = tokio::sync::broadcast::channel::<String>(1);
    let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
    coordinator.start_post_settlement_input_task(
        waiter,
        terminal_tx,
        Arc::new(super::input_pump::ChannelInputPumpSlot::default()),
        adapter,
    )?;
    lease.retain_observation(ChatTurnError::Observation {
        run_id: "channel-original-run".to_string(),
        execution_id: Some("channel-original-execution".to_string()),
    });
    let notifier = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        coordinator.join_input_pumps(),
    )
    .await
    .map_err(|_| "channel observation notifier did not return".to_string())?;
    drop(lease);
    let mut stream = super::channel_render_event_stream(
        driver_rx,
        prompt_rx,
        terminal_rx,
        super::ChannelStreamDropGuard(echo_agent::agent::CancellationToken::new()),
    );
    let observed = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next())
        .await
        .map_err(|_| "channel observation did not return".to_string())?
        .ok_or_else(|| "channel ended without observation".to_string())?;
    assert!(matches!(
        observed,
        Ok(super::ChannelRenderEvent::ObservationFailed(ReactError::ExecutionNotSettled { run_id, execution_id }))
            if run_id == "channel-original-run"
                && execution_id.as_deref() == Some("channel-original-execution")
    ));
    assert!(stream.next().await.is_none());
    assert!(
        notifier.is_ok(),
        "observation is not notifier failure: {notifier:?}"
    );
    assert!(
        control
            .snapshot_scoped(
                "workspace-observed",
                ForegroundTurnSurface::Channel,
                "conversation-observed"
            )
            .is_some()
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn terminal_drains_accepted_final_answer_before_publication() -> Result<(), String> {
    use crate::chat_driver::{ChatDriverEvent, TurnOutcome};
    use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity};
    use futures::StreamExt;

    // Fill the only ordinary data slot; terminal still arrives through its
    // independent oneshot receipt and cannot be displaced by this event.
    let (driver_tx, driver_rx) = tokio::sync::mpsc::channel(1);
    let identity = EventIdentity::new("channel-driver", "channel-conversation")
        .map_err(|error| error.to_string())?;
    let final_answer = EventEnvelope::new(
        &identity,
        1,
        None,
        AgentEvent::FinalAnswer("complete answer".to_string()),
    )
    .map_err(|error| error.to_string())?;
    driver_tx
        .try_send(super::ChannelRenderEvent::Driver(ChatDriverEvent::Agent(
            Box::new(final_answer),
        )))
        .map_err(|_| "channel driver receiver closed".to_string())?;
    let (_prompt_tx, prompt_rx) = tokio::sync::broadcast::channel::<String>(1);
    let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
    terminal_tx
        .send(Ok(TurnOutcome::Completed))
        .map_err(|_| "channel terminal receiver closed".to_string())?;
    drop(driver_tx);
    let cancellation = echo_agent::agent::CancellationToken::new();
    let mut stream = super::channel_render_event_stream(
        driver_rx,
        prompt_rx,
        terminal_rx,
        super::ChannelStreamDropGuard(cancellation.clone()),
    );

    let first = stream
        .next()
        .await
        .ok_or_else(|| "missing queued final answer".to_string())?
        .map_err(|error| error.to_string())?;
    let final_answer_first = matches!(
        first,
        super::ChannelRenderEvent::Driver(ChatDriverEvent::Agent(envelope))
            if matches!(envelope.payload, AgentEvent::FinalAnswer(ref answer) if answer == "complete answer")
    );
    if !final_answer_first {
        return Err("terminal was published before the queued final answer".to_string());
    }
    let second = stream
        .next()
        .await
        .ok_or_else(|| "missing terminal receipt".to_string())?
        .map_err(|error| error.to_string())?;
    if !matches!(
        second,
        super::ChannelRenderEvent::Terminal(TurnOutcome::Completed)
    ) {
        return Err("queued driver event was not followed by terminal receipt".to_string());
    }
    if stream.next().await.is_some() {
        return Err("channel stream continued after terminal receipt".to_string());
    }
    assert!(cancellation.is_cancelled());
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn observation_drains_accepted_body_before_error_without_waiting_for_owner_eof()
-> Result<(), String> {
    use crate::chat_driver::{ChatDriverEvent, ChatTurnError};
    use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity};
    use futures::StreamExt;

    // 原owner仍持有sender：非终态观察不能等待其EOF，也不能丢弃sink已接受的正文。
    for terminal_error in [
        Some(ChatTurnError::Observation {
            run_id: "original-run".into(),
            execution_id: Some("original-execution".into()),
        }),
        Some(ChatTurnError::Error("original renderer failure".into())),
        None,
    ] {
        for _ in 0..32 {
            let (driver_tx, driver_rx) = tokio::sync::mpsc::channel(1);
            let identity = EventIdentity::new("observation-stream", "observation-turn")
                .map_err(|error| error.to_string())?;
            let body = EventEnvelope::new(
                &identity,
                1,
                None,
                AgentEvent::FinalAnswer("accepted body".to_string()),
            )
            .map_err(|error| error.to_string())?;
            driver_tx
                .try_send(super::ChannelRenderEvent::Driver(ChatDriverEvent::Agent(
                    Box::new(body),
                )))
                .map_err(|_| "observation driver receiver closed".to_string())?;
            let (prompt_tx, prompt_rx) = tokio::sync::broadcast::channel::<String>(1);
            drop(prompt_tx);
            let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
            match terminal_error.clone() {
                Some(error) => terminal_tx
                    .send(Err(error))
                    .map_err(|_| "observation receipt receiver closed".to_string())?,
                None => drop(terminal_tx),
            }
            let mut stream = super::channel_render_event_stream(
                driver_rx,
                prompt_rx,
                terminal_rx,
                super::ChannelStreamDropGuard(echo_agent::agent::CancellationToken::new()),
            );
            let first = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next())
                .await
                .map_err(|_| "observation waited for live producer EOF".to_string())?
                .ok_or_else(|| "missing accepted body".to_string())?
                .map_err(|error| format!("observation overtook accepted body: {error}"))?;
            assert!(matches!(first,
                super::ChannelRenderEvent::Driver(ChatDriverEvent::Agent(envelope))
                    if matches!(envelope.payload, AgentEvent::FinalAnswer(ref text) if text == "accepted body")));
            let second = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next())
                .await
                .map_err(|_| "observation waited for live producer EOF".to_string())?
                .ok_or_else(|| "missing original observation".to_string())?;
            match &terminal_error {
                Some(ChatTurnError::Observation { .. }) => assert!(matches!(second,
                    Ok(super::ChannelRenderEvent::ObservationFailed(echo_agent::error::ReactError::ExecutionNotSettled { run_id, execution_id }))
                        if run_id == "original-run" && execution_id.as_deref() == Some("original-execution"))),
                Some(_) => assert!(matches!(second,
                    Ok(super::ChannelRenderEvent::ObservationFailed(echo_agent::error::ReactError::Other(message)))
                        if message == "original renderer failure")),
                None => assert!(matches!(second,
                    Ok(super::ChannelRenderEvent::ObservationFailed(echo_agent::error::ReactError::Other(message)))
                        if message == "channel foreground owner ended without a physical terminal receipt")),
            }
            assert!(stream.next().await.is_none());
            // sender在两个投影之后才释放，证明没有以物理收尾替代原观察。
            drop(driver_tx);
        }
    }
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn continuation_prompt_is_delivered_before_foreground_terminal() -> Result<(), String> {
    use crate::chat_driver::TurnOutcome;
    use futures::StreamExt;

    let (driver_tx, driver_rx) = tokio::sync::mpsc::channel(4);
    let (prompt_tx, prompt_rx) = tokio::sync::broadcast::channel::<String>(2);
    let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
    let cancellation = echo_agent::agent::CancellationToken::new();
    let mut stream = super::channel_render_event_stream(
        driver_rx,
        prompt_rx,
        terminal_rx,
        super::ChannelStreamDropGuard(cancellation),
    );
    terminal_tx
        .send(Ok(TurnOutcome::Completed))
        .map_err(|_| "channel terminal receiver closed".to_string())?;
    prompt_tx
        .send("Approve continuation?".to_string())
        .map_err(|error| error.to_string())?;

    let first = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next())
        .await
        .map_err(|_| "continuation prompt timed out".to_string())?
        .ok_or_else(|| "continuation stream closed before prompt".to_string())?
        .map_err(|error| error.to_string())?;
    if !matches!(
        first,
        super::ChannelRenderEvent::Prompt(ref prompt) if prompt == "Approve continuation?"
    ) {
        return Err("foreground terminal overtook the continuation prompt".to_string());
    }
    drop(driver_tx);
    let second = stream
        .next()
        .await
        .ok_or_else(|| "missing delayed terminal receipt".to_string())?
        .map_err(|error| error.to_string())?;
    if !matches!(
        second,
        super::ChannelRenderEvent::Terminal(TurnOutcome::Completed)
    ) {
        return Err("continuation sink closure did not publish terminal".to_string());
    }
    Ok(())
}

#[cfg(feature = "channels")]
mod durable_ingress {
    use super::super::{
        ChannelRenderEvent, channel_input_address, channel_input_attempt,
        project_channel_committed_events,
    };
    use crate::chat_event_log::{ChatEventLog, ChatEventRetention};
    use crate::conversation_input::{
        ConversationInputPhase, ConversationInputService, ConversationInputSource,
        stable_scoped_input_id,
    };
    use std::sync::Arc;

    struct TestDirectory(std::path::PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Result<Self, String> {
            let path =
                std::env::temp_dir().join(format!("eko-channel-{label}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).map_err(|error| error.to_string())?;
            Ok(Self(path))
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn address() -> crate::conversation_input::ConversationInputAddress {
        channel_input_address("channel-workspace", "channel-conversation")
    }

    #[tokio::test]
    async fn duplicate_transport_message_id_has_one_durable_input() -> Result<(), String> {
        let temp = TestDirectory::new("duplicate-input")?;
        let service = ConversationInputService::new(Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        ));
        let inbound = echo_agent::channels::InboundMessage::new(
            "qq",
            "sender-1",
            "chat-1",
            echo_agent::channels::ChatType::Direct,
            "hello",
            "transport-message-1",
        );
        let input_id = stable_scoped_input_id(
            &address(),
            ConversationInputSource::Channel,
            &inbound.message_id,
        )
        .map_err(|error| error.to_string())?;
        let first = service
            .submit(
                address(),
                input_id.clone(),
                inbound.text.clone(),
                Vec::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
        let duplicate = service
            .submit(address(), input_id, "hello".to_string(), Vec::new())
            .await
            .map_err(|error| error.to_string())?;
        assert!(!first.duplicate);
        assert_eq!(first.phase, ConversationInputPhase::Persisted);
        assert!(first.attempt.is_none());
        assert!(duplicate.duplicate);
        assert_eq!(
            service
                .list(&address())
                .await
                .map_err(|error| error.to_string())?
                .items
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn persisted_channel_input_survives_restart_frontier() -> Result<(), String> {
        let temp = TestDirectory::new("restart-input")?;
        let root = temp.path().join("channel-ingress");
        let service = ConversationInputService::new(Arc::new(
            ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        ));
        let input_id = stable_scoped_input_id(
            &address(),
            ConversationInputSource::Channel,
            "transport-restart",
        )
        .map_err(|error| error.to_string())?;
        service
            .submit(
                address(),
                input_id.clone(),
                "survive restart".to_string(),
                Vec::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
        drop(service);
        let reopened = ConversationInputService::new(Arc::new(
            ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        ));
        let frontier = reopened
            .list(&address())
            .await
            .map_err(|error| error.to_string())?;
        let recovered = frontier
            .items
            .first()
            .ok_or_else(|| "restart frontier lost channel input".to_string())?;
        assert_eq!(recovered.receipt.identity.input_id, input_id);
        assert_eq!(recovered.payload.text, "survive restart");
        assert_eq!(recovered.receipt.phase, ConversationInputPhase::Persisted);
        Ok(())
    }

    #[tokio::test]
    async fn drained_channel_input_settles_once_and_never_reenters_fifo() -> Result<(), String> {
        let temp = TestDirectory::new("drained-input")?;
        let service = ConversationInputService::new(Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        ));
        let input_id = stable_scoped_input_id(
            &address(),
            ConversationInputSource::Channel,
            "transport-drained",
        )
        .map_err(|error| error.to_string())?;
        service
            .submit(address(), input_id, "consume once".to_string(), Vec::new())
            .await
            .map_err(|error| error.to_string())?;
        let started = service
            .dispatch_next(&address(), "channel-root-turn".to_string())
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "channel input was not dispatched".to_string())?;
        let attempt = channel_input_attempt(&started)?;
        service
            .mailbox_accepted(attempt.clone())
            .await
            .map_err(|error| error.to_string())?;
        service
            .drained(attempt.clone())
            .await
            .map_err(|error| error.to_string())?;
        let settled = service
            .settle_attempt(&attempt, &crate::chat_driver::TurnOutcome::Completed)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(settled.phase, ConversationInputPhase::TurnSettled);
        assert!(settled.drained);
        assert!(
            service
                .list(&address())
                .await
                .map_err(|error| error.to_string())?
                .items
                .is_empty()
        );
        assert!(
            service
                .settle_attempt(&attempt, &crate::chat_driver::TurnOutcome::Completed,)
                .await
                .map_err(|error| error.to_string())?
                .duplicate
        );
        Ok(())
    }

    #[tokio::test]
    async fn canonical_pump_receipts_reach_channel_renderer_in_commit_order() -> Result<(), String>
    {
        use crate::chat_driver::ChatDriverEvent;
        use crate::conversation_input::ConversationInputFact;
        use crate::tasks::task_runtime::RuntimeEventKind;
        use crate::tasks::task_runtime::executor::ExecEvent;

        let temp = TestDirectory::new("pump-renderer")?;
        let log = Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let service = ConversationInputService::new(Arc::clone(&log));
        let submitted = service
            .submit(
                address(),
                "render-completed".to_string(),
                "render completed input".to_string(),
                Vec::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
        let started = service
            .dispatch_next(&address(), "render-completed-turn".to_string())
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "completed render input was not dispatched".to_string())?;
        let attempt = channel_input_attempt(&started)?;
        service
            .mailbox_accepted(attempt.clone())
            .await
            .map_err(|error| error.to_string())?;
        service
            .drained(attempt.clone())
            .await
            .map_err(|error| error.to_string())?;
        log.append(
            "channel-workspace",
            Some("channel-conversation"),
            &submitted.identity.input_id,
            ChatDriverEvent::Execution(Box::new(
                ExecEvent::invocation(
                    "channel-workspace",
                    "channel-conversation",
                    "",
                    "background-execution",
                    RuntimeEventKind::Started,
                    serde_json::json!({"task": "background review"}),
                )
                .with_agent("reviewer"),
            )),
        )
        .map_err(|error| error.to_string())?;
        let message = echo_agent::channels::InboundMessage::new(
            "qq",
            "sender",
            "chat",
            echo_agent::channels::ChatType::Direct,
            "render",
            "render-completed",
        );
        let (route, mut receiver) = super::super::input_pump::channel_input_reply_route(&message);
        project_channel_committed_events(
            log.as_ref(),
            &submitted.identity,
            &route.render_tx,
            route.lifecycle_cursor.as_ref(),
        )
        .await?;
        service
            .settle_attempt(&attempt, &crate::chat_driver::TurnOutcome::Completed)
            .await
            .map_err(|error| error.to_string())?;
        project_channel_committed_events(
            log.as_ref(),
            &submitted.identity,
            &route.render_tx,
            route.lifecycle_cursor.as_ref(),
        )
        .await?;

        let mut completed_phases = Vec::new();
        let mut saw_background_execution = false;
        while let Ok(event) = receiver.render_rx.try_recv() {
            match event {
                ChannelRenderEvent::Driver(ChatDriverEvent::InputLifecycle(fact)) => {
                    completed_phases.push(match fact.as_ref() {
                        ConversationInputFact::Persisted { .. } => "persisted",
                        ConversationInputFact::AttemptStarted { .. } => "attempt_started",
                        ConversationInputFact::TaskRunTargetBound { .. } => continue,
                        ConversationInputFact::MailboxAccepted { .. } => "mailbox_accepted",
                        ConversationInputFact::Drained { .. }
                        | ConversationInputFact::DriverAccepted { .. } => "drained",
                        ConversationInputFact::TurnSettled { .. } => "turn_settled",
                        ConversationInputFact::Deferred { .. } => "deferred",
                        ConversationInputFact::Reordered { .. } => "reordered",
                        ConversationInputFact::RecoveryRequired { .. }
                        | ConversationInputFact::RecoveryUncertain { .. } => "recovery_required",
                        ConversationInputFact::Cancelled { .. } => "cancelled",
                    });
                }
                ChannelRenderEvent::Driver(ChatDriverEvent::Execution(event)) => {
                    saw_background_execution =
                        event.execution_id.as_deref() == Some("background-execution");
                }
                _ => {}
            }
        }
        assert!(
            !saw_background_execution,
            "internal execution was forwarded to IM rendering"
        );
        let original = log
            .replay(
                "channel-workspace",
                Some("channel-conversation"),
                &submitted.identity.input_id,
                0,
            )
            .map_err(|error| error.to_string())?;
        assert!(original.events.iter().any(|event| matches!(&event.payload,
                ChatDriverEvent::Execution(event) if event.execution_id.as_deref() == Some("background-execution"))),
                "filtering the IM projection lost the original execution fact");
        assert_eq!(
            completed_phases,
            vec![
                "persisted",
                "attempt_started",
                "mailbox_accepted",
                "drained",
                "turn_settled",
            ]
        );

        let recovery = service
            .submit(
                address(),
                "render-cancelled".to_string(),
                "render cancelled input".to_string(),
                Vec::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
        let recovery_started = service
            .dispatch_next(&address(), "render-cancelled-turn".to_string())
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "cancelled render input was not dispatched".to_string())?;
        let recovery_attempt = channel_input_attempt(&recovery_started)?;
        service
            .recovery_required(
                recovery_attempt.clone(),
                "injected renderer recovery".to_string(),
            )
            .await
            .map_err(|error| error.to_string())?;
        let recovery_message = echo_agent::channels::InboundMessage::new(
            "qq",
            "sender",
            "chat",
            echo_agent::channels::ChatType::Direct,
            "recover",
            "render-cancelled",
        );
        let (recovery_route, mut recovery_receiver) =
            super::super::input_pump::channel_input_reply_route(&recovery_message);
        project_channel_committed_events(
            log.as_ref(),
            &recovery.identity,
            &recovery_route.render_tx,
            recovery_route.lifecycle_cursor.as_ref(),
        )
        .await?;
        service
            .settle_attempt(
                &recovery_attempt,
                &crate::chat_driver::TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                    "observer",
                    "injected observer failure",
                )),
            )
            .await
            .map_err(|error| error.to_string())?;
        project_channel_committed_events(
            log.as_ref(),
            &recovery.identity,
            &recovery_route.render_tx,
            recovery_route.lifecycle_cursor.as_ref(),
        )
        .await?;
        let mut saw_cancelled = false;
        while let Ok(event) = recovery_receiver.render_rx.try_recv() {
            if matches!(
                event,
                ChannelRenderEvent::Driver(ChatDriverEvent::InputLifecycle(fact))
                    if matches!(fact.as_ref(), ConversationInputFact::Cancelled { .. })
            ) {
                saw_cancelled = true;
            }
        }
        assert!(saw_cancelled);
        Ok(())
    }
}

// ── channel attachment transport tests ──────────────────────────────
#[cfg(feature = "channels")]
mod multimodal {
    use super::super::{
        ChannelTurnPreparation, channel_attachment_data, prepare_channel_turn,
        stage_channel_attachments,
    };
    use echo_agent::channels::{AttachmentKind, MessageAttachment};
    use std::path::{Path, PathBuf};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Result<Self, String> {
            let path =
                std::env::temp_dir().join(format!("eko-channel-{label}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).map_err(|error| error.to_string())?;
            Ok(Self(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _cleanup = std::fs::remove_dir_all(&self.0);
        }
    }

    fn prepare_scoped_attachment(
        root: &Path,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<(PathBuf, PathBuf), String> {
        let attachment = MessageAttachment::new(AttachmentKind::File, b"workspace note".to_vec())
            .with_filename("notes.txt");
        let staged = stage_channel_attachments(&[attachment], root)?;
        let staged_path = staged
            .first()
            .map(|attachment| attachment.path.clone())
            .ok_or_else(|| "channel attachment was not staged".to_string())?;
        let spill_dir = crate::prepared_turn::resolve_user_input_spill_dir(Some(root));
        let turn =
            crate::prepared_turn::PreparedUserTurn::build(crate::prepared_turn::UserTurnInput {
                text: "inspect the attachment",
                attachments: &staged,
                spill_dir: &spill_dir,
                conversation_id: Some(conversation_id),
                turn_id: Some(turn_id),
            })
            .map_err(|error| error.to_string())?;
        let main_refs = turn.inline_attachment_refs();
        let subagent_refs = turn.inline_attachment_refs();
        let main_path = main_refs
            .first()
            .map(|attachment| attachment.path.clone())
            .ok_or_else(|| "main Agent attachment ref is missing".to_string())?;
        let subagent_path = subagent_refs
            .first()
            .map(|attachment| attachment.path.clone())
            .ok_or_else(|| "Subagent attachment ref is missing".to_string())?;
        if main_path != subagent_path {
            return Err("main Agent and Subagent received different artifact refs".to_string());
        }
        Ok((staged_path, main_path))
    }

    #[test]
    fn image_attachment_keeps_name_and_image_mime() {
        let att =
            MessageAttachment::new(AttachmentKind::Image, vec![1, 2, 3]).with_filename("photo.png");
        let data = channel_attachment_data(0, &att);
        assert_eq!(data.name, "photo.png");
        assert_eq!(data.mime_type, "image/png");
        assert_eq!(data.size, 3);
    }

    #[test]
    fn file_attachment_keeps_inferred_text_mime() {
        let att =
            MessageAttachment::new(AttachmentKind::File, vec![9, 9, 9]).with_filename("notes.txt");
        let data = channel_attachment_data(0, &att);
        assert_eq!(data.name, "notes.txt");
        assert_eq!(data.mime_type, "text/plain");
        assert_eq!(data.size, 3);
    }

    #[tokio::test]
    async fn bounded_prepare_retires_staging_into_exact_turn_scope() -> Result<(), String> {
        let temporary = TestDirectory::new("bounded-prepare")?;
        let workspace = temporary.path().join("workspace");
        let attachment = MessageAttachment::new(AttachmentKind::File, b"workspace note".to_vec())
            .with_filename("notes.txt");
        let product_data_io = crate::product_data_io::ProductDataIoService::new();
        let flow = product_data_io
            .begin_owned_flow("prepare channel user turn fixture")
            .map_err(|error| error.to_string())?;
        let turn = prepare_channel_turn(
            ChannelTurnPreparation {
                attachments: vec![channel_attachment_data(0, &attachment)],
                uploads_dir: crate::workspace::layout::WorkspaceLayout::uploads(&workspace),
                user_input_spill_dir:
                    crate::workspace::layout::WorkspaceLayout::user_input_artifacts(&workspace),
                text: "inspect the attachment".to_string(),
                conversation_id: "conversation-a".to_string(),
                turn_id: "turn-a".to_string(),
                runtime_authored: false,
                workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt::global_for_test(
                    workspace.clone(),
                ),
            },
            &flow,
        )
        .await?;
        flow.settle(None);
        let resource = turn
            .resources
            .first()
            .ok_or_else(|| "prepared attachment resource is missing".to_string())?;
        assert!(
            resource.path.starts_with(
                workspace
                    .join(".echo/artifacts/user-input")
                    .join("conversation-a")
                    .join("turn-a")
            )
        );
        let uploads = workspace.join(".echo/uploads");
        let staging_is_empty = match std::fs::read_dir(&uploads) {
            Ok(mut entries) => entries.next().is_none(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.to_string()),
        };
        assert!(staging_is_empty);
        Ok(())
    }

    #[test]
    fn attachments_follow_exact_workspace_and_conversation_scope() -> Result<(), String> {
        let temporary = TestDirectory::new("attachments")?;
        let workspace_a = temporary.path().join("workspace-a");
        let workspace_b = temporary.path().join("workspace-b");
        let (staged_a1, scoped_a1) =
            prepare_scoped_attachment(&workspace_a, "conversation-a", "turn-1")?;
        let (staged_a2, scoped_a2) =
            prepare_scoped_attachment(&workspace_a, "conversation-b", "turn-1")?;
        let (staged_b1, scoped_b1) =
            prepare_scoped_attachment(&workspace_b, "conversation-a", "turn-1")?;

        assert!(staged_a1.starts_with(workspace_a.join(".echo/uploads")));
        assert!(staged_a2.starts_with(workspace_a.join(".echo/uploads")));
        assert!(staged_b1.starts_with(workspace_b.join(".echo/uploads")));
        assert!(!staged_a1.exists(), "prepared turn retires staging file");
        assert!(!staged_a2.exists(), "prepared turn retires staging file");
        assert!(!staged_b1.exists(), "prepared turn retires staging file");

        let spill_a = crate::prepared_turn::resolve_user_input_spill_dir(Some(&workspace_a));
        let spill_b = crate::prepared_turn::resolve_user_input_spill_dir(Some(&workspace_b));
        assert!(scoped_a1.starts_with(spill_a.join("conversation-a").join("turn-1")));
        assert!(scoped_a2.starts_with(spill_a.join("conversation-b").join("turn-1")));
        assert!(scoped_b1.starts_with(spill_b.join("conversation-a").join("turn-1")));
        assert_ne!(scoped_a1, scoped_a2);
        assert_ne!(scoped_a1, scoped_b1);
        Ok(())
    }

    #[test]
    fn long_text_spill_isolated_across_workspace_and_conversation() -> Result<(), String> {
        let temporary = TestDirectory::new("long-text")?;
        let workspace_a = temporary.path().join("workspace-a");
        let workspace_b = temporary.path().join("workspace-b");
        let long_text = "中文🙂tool-output\n".repeat(3_000);

        let prepare = |root: &Path, conversation_id: &str| -> Result<PathBuf, String> {
            let spill_dir = crate::prepared_turn::resolve_user_input_spill_dir(Some(root));
            let turn = crate::prepared_turn::PreparedUserTurn::build(
                crate::prepared_turn::UserTurnInput {
                    text: &long_text,
                    attachments: &[],
                    spill_dir: &spill_dir,
                    conversation_id: Some(conversation_id),
                    turn_id: Some("turn-1"),
                },
            )
            .map_err(|error| error.to_string())?;
            turn.resources
                .first()
                .map(|resource| resource.path.clone())
                .ok_or_else(|| "long channel text did not spill".to_string())
        };

        let a1 = prepare(&workspace_a, "conversation-a")?;
        let a2 = prepare(&workspace_a, "conversation-b")?;
        let b1 = prepare(&workspace_b, "conversation-a")?;
        assert!(
            a1.starts_with(workspace_a.join(".echo/artifacts/user-input/conversation-a/turn-1"))
        );
        assert!(
            a2.starts_with(workspace_a.join(".echo/artifacts/user-input/conversation-b/turn-1"))
        );
        assert!(
            b1.starts_with(workspace_b.join(".echo/artifacts/user-input/conversation-a/turn-1"))
        );
        assert_ne!(a1, a2);
        assert_ne!(a1, b1);
        Ok(())
    }
}

// ── aggregate_by_sentence 测试(需 channels feature)──────────────────────
#[cfg(feature = "channels")]
mod aggregate {
    use super::super::{
        CHANNEL_TOOL_OUTPUT_CHARS, ChannelBufferOutcome, ChannelOutboundDraft, ChannelRenderEvent,
        ChannelStreamingSanitizer, ChannelToolAddress, ChannelToolObserveOutcome,
        ChannelToolRenderState, ChannelToolTerminal, FLUSH_THRESHOLD, aggregate_by_sentence,
        channel_outbound_transport, channel_outbound_transport_unpaced, channel_rate_deadline,
        channel_rate_policy, channel_tool_args_preview,
    };
    use crate::tool_execution::{ToolExecutionOwner, ToolExecutionStatus, ToolExecutionSummary};
    use crate::tool_execution_projection::{
        ToolExecutionProjectionKind, ToolExecutionProjectionUpdate,
    };
    use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity, ToolInvocation};
    use echo_agent::channels::{ChatType, OutboundMessage};
    use echo_agent::error::Result;
    use echo_agent::tools::{ToolFailureCategory, ToolOutputChannel, ToolResult, ToolStreamEvent};
    use futures::stream::{BoxStream, StreamExt};
    use std::path::{Path, PathBuf};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> std::result::Result<Self, String> {
            let path = std::env::temp_dir().join(format!(
                "eko-channel-render-{label}-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).map_err(|error| error.to_string())?;
            Ok(Self(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _cleanup = std::fs::remove_dir_all(&self.0);
        }
    }

    fn events_to_stream(
        events: Vec<Result<AgentEvent>>,
    ) -> BoxStream<'static, Result<ChannelRenderEvent>> {
        let identity = match EventIdentity::new("channel-test-stream", "channel-test") {
            Ok(identity) => identity,
            Err(error) => return futures::stream::once(async { Err(error) }).boxed(),
        };
        futures::stream::iter(events.into_iter().enumerate().map(move |(index, event)| {
            event.and_then(|payload| {
                let sequence = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
                EventEnvelope::new(&identity, sequence, None, payload).map(|envelope| {
                    ChannelRenderEvent::Driver(crate::chat_driver::ChatDriverEvent::Agent(
                        Box::new(envelope),
                    ))
                })
            })
        }))
        .boxed()
    }

    fn agent_render_event(sequence: u64, payload: AgentEvent) -> Result<ChannelRenderEvent> {
        let identity = EventIdentity::new("channel-tool-stream", "channel-tool-turn")?;
        EventEnvelope::new(&identity, sequence, None, payload).map(|envelope| {
            ChannelRenderEvent::Driver(crate::chat_driver::ChatDriverEvent::Agent(Box::new(
                envelope,
            )))
        })
    }

    fn projection_event(
        call_id: &str,
        name: &str,
        args_preview: &str,
        status: ToolExecutionStatus,
        kind: ToolExecutionProjectionKind,
    ) -> ChannelRenderEvent {
        ChannelRenderEvent::ToolProjection(ToolExecutionProjectionUpdate {
            kind,
            agent: "echo-assistant".to_string(),
            summary: ToolExecutionSummary {
                database_id: "fixture-database".into(),
                id: format!("tool-{call_id}"),
                call_id: call_id.to_string(),
                owner: ToolExecutionOwner::Chat {
                    message_id: "message-1".to_string(),
                },
                workspace_id: "workspace-a".to_string(),
                conversation_id: Some("conversation-a".to_string()),
                run_id: None,
                name: name.to_string(),
                args_preview: args_preview.to_string(),
                display_detail: None,
                status,
                started_at: 1,
                finished_at: (status != ToolExecutionStatus::Running).then_some(2),
                duration_ms: (status != ToolExecutionStatus::Running).then_some(1),
                detail_ref: format!("chat/message-1/{call_id}"),
            },
        })
    }

    fn render_events_to_stream(
        events: Vec<Result<ChannelRenderEvent>>,
    ) -> BoxStream<'static, Result<ChannelRenderEvent>> {
        futures::stream::iter(events).boxed()
    }

    async fn collect_texts(s: BoxStream<'_, Result<OutboundMessage>>) -> Vec<String> {
        let mut out = Vec::new();
        let mut s = s;
        while let Some(item) = s.next().await {
            match item {
                Ok(m) => out.push(m.text),
                Err(_) => break,
            }
        }
        out
    }

    #[tokio::test]
    async fn input_target_binding_metadata_does_not_render_as_reordered() -> Result<()> {
        use crate::conversation_input::{
            ConversationInputAddress, ConversationInputAttempt, ConversationInputFact,
            ConversationInputIdentity, ConversationInputObservation,
        };
        let identity = ConversationInputIdentity {
            address: ConversationInputAddress {
                workspace_id: "renderer-workspace".to_string(),
                conversation_id: "renderer-conversation".to_string(),
            },
            input_id: "metadata-only".to_string(),
            revision: 1,
            payload_sha256: "a".repeat(64),
        };
        let attempt = ConversationInputAttempt {
            identity: identity.clone(),
            attempt: 1,
            attempt_id: "renderer-attempt".to_string(),
            turn_id: "renderer-turn".to_string(),
            observation: ConversationInputObservation::default(),
        };
        let reordered_identity = ConversationInputIdentity {
            input_id: "queue-control".to_string(),
            ..identity
        };
        let events = render_events_to_stream(vec![
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::InputLifecycle(Box::new(
                    ConversationInputFact::TaskRunTargetBound {
                        attempt,
                        run_id: "renderer-run".to_string(),
                        bound_at_ms: 1,
                    },
                )),
            )),
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::InputLifecycle(Box::new(
                    ConversationInputFact::Reordered {
                        anchor: reordered_identity,
                        input_ids: vec!["queue-control".to_string()],
                        reordered_at_ms: 2,
                    },
                )),
            )),
        ]);
        let mut output =
            aggregate_by_sentence(events, "qq".into(), "u1".into(), ChatType::Direct).await;
        let mut texts = Vec::new();
        while let Some(message) = output.next().await {
            texts.push(message?.text);
        }
        assert!(
            texts.is_empty(),
            "内部输入绑定和排队事实保留在journal，不主动发送到IM"
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_blocks_keep_newlines_and_order() {
        // 原生块保留换行与顺序；不再依赖匿名token的切句边界。
        let evs = events_to_stream(vec![
            Ok(super::native_commentary_block("a", 1)),
            Ok(super::native_commentary_block("b\n", 2)),
            Ok(super::native_commentary_block("c", 3)),
            Ok(AgentEvent::FinalAnswer(String::new())),
        ]);
        let out = aggregate_by_sentence(evs, "qq".into(), "u1".into(), ChatType::Direct).await;
        let texts = collect_texts(out).await;
        assert_eq!(texts.concat(), "ab\nc");
    }

    #[tokio::test]
    async fn native_block_completion_keeps_cjk_sentence_text() {
        // complete原生块保留中文句末标点。
        let evs = events_to_stream(vec![
            Ok(super::native_commentary_block("你好。", 1)),
            Ok(super::native_commentary_block("再见", 2)),
            Ok(AgentEvent::FinalAnswer(String::new())),
        ]);
        let out = aggregate_by_sentence(evs, "qq".into(), "u1".into(), ChatType::Direct).await;
        let texts = collect_texts(out).await;
        assert_eq!(texts.concat(), "你好。再见");
    }

    #[tokio::test]
    async fn native_long_block_keeps_complete_body() {
        // 完整原生块超过旧字符阈值时仍原样投影。
        let n = FLUSH_THRESHOLD + 10;
        let long: String = "x".repeat(n);
        let evs = events_to_stream(vec![
            Ok(super::native_commentary_block(long.clone(), 1)),
            Ok(AgentEvent::FinalAnswer(String::new())),
        ]);
        let out = aggregate_by_sentence(evs, "qq".into(), "u1".into(), ChatType::Direct).await;
        let texts = collect_texts(out).await;
        assert_eq!(texts.len(), 1, "threshold flush yields 1");
        assert_eq!(texts.first().map(|text| text.chars().count()), Some(n));
    }

    #[tokio::test]
    async fn runtime_final_notification_flushes_incomplete_native_block() {
        // 真实FinalAnswer通知仍可冲刷尚未complete的原生公开块。
        let mut pending = super::native_commentary_block("hi", 1);
        if let AgentEvent::AssistantMessage { block } = &mut pending {
            block.complete = false;
        }
        let evs = events_to_stream(vec![
            Ok(pending),
            Ok(AgentEvent::FinalAnswer(String::new())),
        ]);
        let out = aggregate_by_sentence(evs, "qq".into(), "u1".into(), ChatType::Direct).await;
        let texts = collect_texts(out).await;
        assert_eq!(texts, vec!["hi".to_string()]);
    }

    #[tokio::test]
    async fn empty_buf_finalanswer_no_yield() {
        // 无原生正文的空FinalAnswer不生成消息。
        let evs = events_to_stream(vec![Ok(AgentEvent::FinalAnswer(String::new()))]);
        let out = aggregate_by_sentence(evs, "qq".into(), "u1".into(), ChatType::Direct).await;
        let texts = collect_texts(out).await;
        assert!(
            texts.is_empty(),
            "empty runtime final without native text yields nothing"
        );
    }

    #[tokio::test]
    async fn cancelled_terminal_is_user_visible() {
        let driver = events_to_stream(vec![
            Ok(super::native_commentary_block("partial", 1)),
            Ok(AgentEvent::Cancelled),
        ]);
        let terminal = futures::stream::once(async {
            Ok(ChannelRenderEvent::Terminal(
                crate::chat_driver::TurnOutcome::Cancelled,
            ))
        });
        let evs = driver.chain(terminal).boxed();
        let out = aggregate_by_sentence(evs, "qq".into(), "u1".into(), ChatType::Direct).await;
        let texts = collect_texts(out).await;
        assert_eq!(
            texts,
            vec!["partial".to_string(), "本次处理已取消。".to_string()]
        );
    }

    #[tokio::test]
    async fn failed_terminal_is_typed_and_user_visible() -> std::result::Result<(), String> {
        let driver = events_to_stream(vec![
            Ok(super::native_commentary_block("partial", 1)),
            Ok(AgentEvent::error_message("llm", "boom")),
        ]);
        let terminal = futures::stream::once(async {
            Ok(ChannelRenderEvent::Terminal(
                crate::chat_driver::TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                    "llm_network",
                    "boom",
                )),
            ))
        });
        let evs = driver.chain(terminal).boxed();
        let out = aggregate_by_sentence(evs, "qq".into(), "u1".into(), ChatType::Direct).await;
        let mut s = out;
        let first = s
            .next()
            .await
            .ok_or_else(|| "missing partial output".to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(first.text, "partial");
        let second = s
            .next()
            .await
            .ok_or_else(|| "missing typed terminal output".to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(second.text, "本次处理失败：boom");
        Ok(())
    }

    #[tokio::test]
    async fn tool_lifecycle_stays_internal_and_physical_terminal_is_public()
    -> std::result::Result<(), String> {
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz1234567890";
        let args = serde_json::json!({
            "path": "src/main.rs",
            "token": secret,
            "query": "中文🙂".repeat(120)
        });
        let invocation = ToolInvocation {
            requested_name: "grep".to_string(),
            requested_args: args.clone(),
            name: "grep".to_string(),
            args: args.clone(),
            rewrites: Vec::new(),
        };
        let args_preview = channel_tool_args_preview(&args);
        let success = ToolResult::success("成功🙂".repeat(300))
            .with_truncated(true)
            .with_artifact(echo_agent::tools::artifact::ToolOutputArtifactRef {
                path: "/tmp/channel-tool-full.log".into(),
                artifact_bytes: 8_192,
                payload_bytes: 8_192,
                sha256: "unverified-artifact".to_string(),
                retention: "temporary_1h".to_string(),
            });
        let complete_failure = ToolResult::failure(
            ToolFailureCategory::Timeout,
            "token=secretvalue123456，请重试🙂",
        );
        let terminal_failure = ToolResult::failure(
            ToolFailureCategory::InvalidArguments,
            "password=secretvalue123456，参数错误🙂",
        );

        let events = render_events_to_stream(vec![
            Ok(projection_event(
                "call-1",
                "grep",
                &args_preview,
                ToolExecutionStatus::Running,
                ToolExecutionProjectionKind::Started,
            )),
            agent_render_event(
                1,
                AgentEvent::ToolCall {
                    call_id: "call-1".to_string(),
                    invocation,
                },
            ),
            agent_render_event(
                2,
                AgentEvent::ToolStream {
                    call_id: "call-1".to_string(),
                    name: "grep".to_string(),
                    event: ToolStreamEvent::Progress {
                        message: format!("正在搜索🙂 Bearer {secret}"),
                        percent: Some(25),
                    },
                },
            ),
            agent_render_event(
                3,
                AgentEvent::ToolStream {
                    call_id: "call-1".to_string(),
                    name: "grep".to_string(),
                    event: ToolStreamEvent::Output {
                        channel: ToolOutputChannel::Stdout,
                        chunk: "stdout🙂".to_string(),
                    },
                },
            ),
            agent_render_event(
                4,
                AgentEvent::ToolStream {
                    call_id: "call-1".to_string(),
                    name: "grep".to_string(),
                    event: ToolStreamEvent::Output {
                        channel: ToolOutputChannel::Stderr,
                        chunk: "stderr🙂".to_string(),
                    },
                },
            ),
            agent_render_event(
                5,
                AgentEvent::ToolStream {
                    call_id: "call-1".to_string(),
                    name: "grep".to_string(),
                    event: ToolStreamEvent::Output {
                        channel: ToolOutputChannel::Log,
                        chunk: "日志🙂".to_string(),
                    },
                },
            ),
            agent_render_event(
                6,
                AgentEvent::ToolStream {
                    call_id: "call-1".to_string(),
                    name: "grep".to_string(),
                    event: ToolStreamEvent::Output {
                        channel: ToolOutputChannel::Stdout,
                        chunk: "长输出🙂".repeat(CHANNEL_TOOL_OUTPUT_CHARS),
                    },
                },
            ),
            Ok(projection_event(
                "call-1",
                "grep",
                &args_preview,
                ToolExecutionStatus::Succeeded,
                ToolExecutionProjectionKind::Finished,
            )),
            agent_render_event(
                7,
                AgentEvent::ToolResult {
                    call_id: "call-1".to_string(),
                    name: "grep".to_string(),
                    result: success,
                },
            ),
            Ok(projection_event(
                "call-2",
                "shell",
                "{\"command\":\"false\"}",
                ToolExecutionStatus::Running,
                ToolExecutionProjectionKind::Started,
            )),
            agent_render_event(
                8,
                AgentEvent::ToolCall {
                    call_id: "call-2".to_string(),
                    invocation: ToolInvocation {
                        requested_name: "shell".to_string(),
                        requested_args: serde_json::json!({"command": "false"}),
                        name: "shell".to_string(),
                        args: serde_json::json!({"command": "false"}),
                        rewrites: Vec::new(),
                    },
                },
            ),
            agent_render_event(
                9,
                AgentEvent::ToolStream {
                    call_id: "call-2".to_string(),
                    name: "shell".to_string(),
                    event: ToolStreamEvent::Complete(complete_failure),
                },
            ),
            Ok(projection_event(
                "call-2",
                "shell",
                "{\"command\":\"false\"}",
                ToolExecutionStatus::TimedOut,
                ToolExecutionProjectionKind::Finished,
            )),
            agent_render_event(
                10,
                AgentEvent::ToolResult {
                    call_id: "call-2".to_string(),
                    name: "shell".to_string(),
                    result: ToolResult::failure(
                        ToolFailureCategory::Timeout,
                        "token=secretvalue123456，请重试🙂",
                    ),
                },
            ),
            Ok(projection_event(
                "call-3",
                "read_file",
                "{\"path\":\"missing\"}",
                ToolExecutionStatus::Running,
                ToolExecutionProjectionKind::Started,
            )),
            agent_render_event(
                10,
                AgentEvent::ToolCall {
                    call_id: "call-3".to_string(),
                    invocation: ToolInvocation {
                        requested_name: "read_file".to_string(),
                        requested_args: serde_json::json!({"path": "missing"}),
                        name: "read_file".to_string(),
                        args: serde_json::json!({"path": "missing"}),
                        rewrites: Vec::new(),
                    },
                },
            ),
            Ok(projection_event(
                "call-3",
                "read_file",
                "{\"path\":\"missing\"}",
                ToolExecutionStatus::Failed,
                ToolExecutionProjectionKind::Finished,
            )),
            agent_render_event(
                11,
                AgentEvent::ToolResult {
                    call_id: "call-3".to_string(),
                    name: "read_file".to_string(),
                    result: terminal_failure,
                },
            ),
            agent_render_event(12, AgentEvent::Cancelled),
            Ok(ChannelRenderEvent::Terminal(
                crate::chat_driver::TurnOutcome::Cancelled,
            )),
        ]);
        let output =
            aggregate_by_sentence(events, "qq".into(), "u1".into(), ChatType::Direct).await;
        let texts = collect_texts(output).await;
        assert_eq!(texts, vec!["本次处理已取消。"]);
        Ok(())
    }

    #[tokio::test]
    async fn verified_artifact_stays_in_original_details_without_automatic_im_output()
    -> std::result::Result<(), String> {
        let temporary = TestDirectory::new("verified-artifact")?;
        let artifact_config = echo_agent::tools::artifact::ToolOutputArtifactConfig::new(
            temporary.path().join("artifacts"),
            "conversation_or_30d",
        )
        .threshold_bytes(1);
        let mut writer = echo_agent::tools::artifact::ToolOutputArtifactWriter::new(
            artifact_config.clone(),
            echo_agent::tools::artifact::ToolOutputArtifactIdentity {
                conversation_id: Some("conversation-a".to_string()),
                run_id: Some("turn-a".to_string()),
                call_id: "call-artifact".to_string(),
                tool_name: "shell".to_string(),
            },
        );
        writer
            .push_raw("complete artifact output")
            .map_err(|error| error.to_string())?;
        let artifact = writer
            .finish()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "artifact writer did not spill".to_string())?;
        let result = ToolResult::success("bounded preview").with_artifact(artifact.clone());
        let repository = std::sync::Arc::new(
            crate::tool_execution::ToolExecutionRepository::open(
                temporary.path().join("tool-details"),
            )
            .map_err(|error| error.to_string())?,
        );
        repository.register_artifact_config(artifact_config);
        let owner = ToolExecutionOwner::Chat {
            message_id: "message-1".to_string(),
        };
        let invocation = ToolInvocation {
            requested_name: "shell".to_string(),
            requested_args: serde_json::json!({"command": "echo ok"}),
            name: "shell".to_string(),
            args: serde_json::json!({"command": "echo ok"}),
            rewrites: Vec::new(),
        };
        let started = repository
            .project_start(
                "workspace-a",
                owner,
                Some("conversation-a"),
                None,
                "call-artifact",
                &invocation,
            )
            .map_err(|error| error.to_string())?
            .summary;
        let finished = repository
            .project_finish("workspace-a", &started.owner, "call-artifact", &result)
            .map_err(|error| error.to_string())?
            .summary;
        let verified = repository
            .verified_artifact_reference("workspace-a", &finished.detail_ref)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "registered artifact was not recovered from detail".to_string())?;
        assert_eq!(verified, artifact);
        let events = render_events_to_stream(vec![
            Ok(ChannelRenderEvent::ToolProjection(
                ToolExecutionProjectionUpdate {
                    kind: ToolExecutionProjectionKind::Started,
                    agent: "echo-assistant".to_string(),
                    summary: started,
                },
            )),
            agent_render_event(
                1,
                AgentEvent::ToolCall {
                    call_id: "call-artifact".to_string(),
                    invocation,
                },
            ),
            Ok(ChannelRenderEvent::ToolProjection(
                ToolExecutionProjectionUpdate {
                    kind: ToolExecutionProjectionKind::Finished,
                    agent: "echo-assistant".to_string(),
                    summary: finished,
                },
            )),
            agent_render_event(
                2,
                AgentEvent::ToolResult {
                    call_id: "call-artifact".to_string(),
                    name: "shell".to_string(),
                    result,
                },
            ),
            Ok(ChannelRenderEvent::Terminal(
                crate::chat_driver::TurnOutcome::Completed,
            )),
        ]);
        let output = super::super::aggregate_by_sentence_with_repository(
            events,
            "qq".to_string(),
            "u1".to_string(),
            ChatType::Direct,
            repository,
            None,
        )
        .await;
        let joined = collect_texts(output).await.join("\n");
        assert!(
            joined.is_empty(),
            "tool artifacts belong to original details, not automatic IM text"
        );
        let bytes = std::fs::read(&artifact.path).map_err(|error| error.to_string())?;
        use sha2::Digest;
        assert_eq!(hex::encode(sha2::Sha256::digest(&bytes)), artifact.sha256);
        Ok(())
    }

    #[tokio::test]
    async fn main_and_subagent_tool_details_do_not_enter_im() -> std::result::Result<(), String> {
        use crate::tasks::task_runtime::RuntimeEventKind;
        use crate::tasks::task_runtime::executor::ExecEvent;

        let invocation = ToolInvocation {
            requested_name: "read_file".to_string(),
            requested_args: serde_json::json!({"path": "shared.txt"}),
            name: "read_file".to_string(),
            args: serde_json::json!({"path": "shared.txt"}),
            rewrites: Vec::new(),
        };
        let subagent_summary = |status| ToolExecutionSummary {
            database_id: "fixture-database".into(),
            id: "tool-subagent-shared".to_string(),
            call_id: "shared-call".to_string(),
            owner: ToolExecutionOwner::Subagent {
                subagent_run_id: "subagent-1".to_string(),
            },
            workspace_id: "workspace-a".to_string(),
            conversation_id: Some("conversation-a".to_string()),
            run_id: Some("run-1".to_string()),
            name: "read_file".to_string(),
            args_preview: "{\"path\":\"shared.txt\"}".to_string(),
            display_detail: Some("shared.txt".to_string()),
            status,
            started_at: 1,
            finished_at: (status != ToolExecutionStatus::Running).then_some(2),
            duration_ms: (status != ToolExecutionStatus::Running).then_some(1),
            detail_ref: "subagent/subagent-1/shared-call".to_string(),
        };
        let events = render_events_to_stream(vec![
            Ok(projection_event(
                "shared-call",
                "read_file",
                "{\"path\":\"shared.txt\"}",
                ToolExecutionStatus::Running,
                ToolExecutionProjectionKind::Started,
            )),
            Ok(ChannelRenderEvent::ToolProjection(
                ToolExecutionProjectionUpdate {
                    kind: ToolExecutionProjectionKind::Started,
                    agent: "reviewer".to_string(),
                    summary: subagent_summary(ToolExecutionStatus::Running),
                },
            )),
            agent_render_event(
                1,
                AgentEvent::ToolCall {
                    call_id: "shared-call".to_string(),
                    invocation: invocation.clone(),
                },
            ),
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::Execution(Box::new(
                    ExecEvent::invocation(
                        "workspace-a",
                        "conversation-a",
                        "run-1",
                        "subagent-1",
                        RuntimeEventKind::ToolStarted,
                        serde_json::json!({
                            "call_id": "shared-call",
                            "invocation": invocation,
                        }),
                    )
                    .with_agent("reviewer"),
                )),
            )),
            agent_render_event(
                2,
                AgentEvent::ToolStream {
                    call_id: "shared-call".to_string(),
                    name: "read_file".to_string(),
                    event: ToolStreamEvent::Output {
                        channel: ToolOutputChannel::Stdout,
                        chunk: "{\"password\":\"main-supersecret".to_string(),
                    },
                },
            ),
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::Execution(Box::new(
                    ExecEvent::invocation(
                        "workspace-a",
                        "conversation-a",
                        "run-1",
                        "subagent-1",
                        RuntimeEventKind::ToolOutput,
                        serde_json::json!({
                            "call_id": "shared-call",
                            "name": "read_file",
                            "channel": "stdout",
                            "chunk": "{\"password\":\"subagent-supersecret",
                        }),
                    )
                    .with_agent("reviewer"),
                )),
            )),
            Ok(projection_event(
                "shared-call",
                "read_file",
                "{\"path\":\"shared.txt\"}",
                ToolExecutionStatus::Succeeded,
                ToolExecutionProjectionKind::Finished,
            )),
            agent_render_event(
                3,
                AgentEvent::ToolResult {
                    call_id: "shared-call".to_string(),
                    name: "read_file".to_string(),
                    result: ToolResult::success("main-result"),
                },
            ),
            Ok(ChannelRenderEvent::ToolProjection(
                ToolExecutionProjectionUpdate {
                    kind: ToolExecutionProjectionKind::Finished,
                    agent: "reviewer".to_string(),
                    summary: subagent_summary(ToolExecutionStatus::Succeeded),
                },
            )),
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::Execution(Box::new(
                    ExecEvent::invocation(
                        "workspace-a",
                        "conversation-a",
                        "run-1",
                        "subagent-1",
                        RuntimeEventKind::ToolCompleted,
                        serde_json::json!({
                            "call_id": "shared-call",
                            "name": "read_file",
                            "result": ToolResult::success("subagent-result"),
                        }),
                    )
                    .with_agent("reviewer"),
                )),
            )),
            Ok(ChannelRenderEvent::Terminal(
                crate::chat_driver::TurnOutcome::Completed,
            )),
        ]);
        let joined = collect_texts(
            aggregate_by_sentence(events, "qq".to_string(), "u1".to_string(), ChatType::Direct)
                .await,
        )
        .await
        .join("\n");
        assert!(
            joined.is_empty(),
            "main and Subagent tool streams stay in their original details"
        );
        Ok(())
    }

    #[tokio::test]
    async fn every_outbound_surface_is_redacted_chunked_and_terminal_reserved()
    -> std::result::Result<(), String> {
        use crate::tasks::task_runtime::RuntimeEventKind;
        use crate::tasks::task_runtime::executor::ExecEvent;

        let secret = "ghp_abcdefghijklmnopqrstuvwxyz1234567890";
        let sensitive = format!("Bearer {secret}");
        let mut events = vec![
            Ok(ChannelRenderEvent::Prompt(format!("prompt {sensitive}"))),
            Ok(ChannelRenderEvent::Driver(
                super::native_commentary_event(
                    4,
                    format!("huge native block {sensitive} {}", "中文🙂".repeat(5_000)),
                )
                .map_err(|error| error.to_string())?,
            )),
            agent_render_event(
                1,
                AgentEvent::BudgetDecision {
                    decision: serde_json::from_value(serde_json::json!("wind_down"))
                        .map_err(|error| error.to_string())?,
                    reason: format!("budget {sensitive}"),
                    iteration: 1,
                    reported_model_tokens: 1,
                    usage_complete: true,
                },
            ),
            agent_render_event(
                2,
                AgentEvent::GuardTriggered {
                    guard: format!("guard {sensitive}"),
                    blocked: true,
                },
            ),
            agent_render_event(
                3,
                AgentEvent::SafetyNotice {
                    action: format!("action {sensitive}"),
                    reason: format!("reason {sensitive}"),
                    risk: format!("risk {sensitive}"),
                    permission: format!("permission {sensitive}"),
                },
            ),
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::Execution(Box::new(ExecEvent::run(
                    "workspace-a",
                    "conversation-a",
                    "run-a",
                    RuntimeEventKind::RunFailed,
                    serde_json::json!({"token": secret}),
                ))),
            )),
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::Interrupt {
                    run_id: format!("run-{sensitive}"),
                    goal: format!("goal {sensitive}"),
                    new_message: format!("message {sensitive}"),
                },
            )),
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::ApprovalRequest {
                    request_id: format!("approval-{sensitive}"),
                    identity: None,
                    tool_name: format!("tool-{sensitive}"),
                    args: serde_json::json!({"token": secret}),
                    prompt: format!("approve {sensitive}"),
                },
            )),
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::InputRequest {
                    request_id: format!("input-{sensitive}"),
                    identity: None,
                    prompt: format!("input {sensitive}"),
                },
            )),
            Ok(ChannelRenderEvent::Driver(
                crate::chat_driver::ChatDriverEvent::SelectionRequest {
                    request_id: format!("selection-{sensitive}"),
                    identity: None,
                    prompt: format!("select {sensitive}"),
                    options: vec![format!("option {sensitive}")],
                    task_id: None,
                    context: None,
                    phase: None,
                },
            )),
        ];
        for index in 0..5 {
            events.push(Ok(ChannelRenderEvent::Prompt(format!(
                "rate-{index} {sensitive}"
            ))));
        }
        events.push(Ok(ChannelRenderEvent::Terminal(
            crate::chat_driver::TurnOutcome::Failed(echo_agent::error::AgentFailure::message(
                "terminal_failure",
                format!("terminal {sensitive}"),
            )),
        )));

        let output = aggregate_by_sentence(
            render_events_to_stream(events),
            "qq".into(),
            "u1".into(),
            ChatType::Direct,
        )
        .await;
        let texts = collect_texts(output).await;
        let joined = texts.join("\n");
        assert!(!joined.contains(secret));
        assert!(joined.contains("[REDACTED]"));
        assert!(texts.iter().all(|text| text.len() <= 1_800));
        assert!(texts.len() <= super::super::TEST_OUTPUT_MESSAGE_COUNT);
        let terminal = texts
            .last()
            .ok_or_else(|| "terminal output is missing".to_string())?;
        assert!(terminal.starts_with("本次处理失败："));
        assert!(terminal.contains("[REDACTED]"));
        Ok(())
    }

    #[tokio::test]
    async fn outbound_message_count_never_discards_body_or_terminal()
    -> std::result::Result<(), String> {
        let mut drafts = (0..300)
            .map(|index| Ok(ChannelOutboundDraft::ordinary(format!("message-{index}"))))
            .collect::<Vec<_>>();
        drafts.push(Ok(ChannelOutboundDraft::terminal("terminal")));
        let texts = collect_texts(channel_outbound_transport_unpaced(
            futures::stream::iter(drafts).boxed(),
            "qq".to_string(),
            "u1".to_string(),
            ChatType::Direct,
        ))
        .await;
        assert_eq!(texts.len(), 301);
        assert_eq!(texts.last().map(String::as_str), Some("terminal"));
        assert!(texts.iter().any(|text| text == "message-299"));
        assert!(!texts.iter().any(|text| text.contains("additional output")));
        Ok(())
    }

    #[tokio::test]
    async fn streaming_redaction_covers_cross_draft_boundaries() -> std::result::Result<(), String>
    {
        let drafts = futures::stream::iter(vec![
            Ok(ChannelOutboundDraft::stream("gh")),
            Ok(ChannelOutboundDraft::stream(
                "p_abcdefghijklmnopqrstuvwxyz1234567890 ",
            )),
            Ok(ChannelOutboundDraft::stream("Bearer cross")),
            Ok(ChannelOutboundDraft::stream("boundarytoken ")),
            Ok(ChannelOutboundDraft::stream("password=secret")),
            Ok(ChannelOutboundDraft::stream("value123456 ")),
            Ok(ChannelOutboundDraft::terminal("\nterminal done")),
        ])
        .boxed();
        let texts = collect_texts(channel_outbound_transport(
            drafts,
            "qq".to_string(),
            "u1".to_string(),
            ChatType::Direct,
            None,
        ))
        .await;
        let joined = texts.join("\n");
        assert!(!joined.contains("ghp_abcdefghijklmnopqrstuvwxyz1234567890"));
        assert!(!joined.contains("crossboundarytoken"));
        assert!(!joined.contains("secretvalue123456"));
        assert!(joined.matches("[REDACTED]").count() >= 3);
        assert!(
            texts
                .last()
                .is_some_and(|text| text.contains("terminal done"))
        );
        Ok(())
    }

    #[test]
    fn streaming_redaction_covers_every_canonical_pattern_at_every_split()
    -> std::result::Result<(), String> {
        let secrets = [
            "AKIA1234567890ABCDEF",
            "ghp_abcdefghijklmnopqrstuvwxyz1234567890",
            "github_pat_abcdefghijklmnopqrstuv",
            "sk-ant-abcdefghijklmnopqrst",
            "sk-abcdefghijklmnopqrst",
            "eyJabcdefghij.abcdefghijk.abcdefghijkl",
            "xoxb-abcdefghij",
            "hf_abcdefghijklmnopqrstuvwxyz12345678",
            "AIza1234567890abcdefghijklmnopqrstuvwxy",
            "glpat-abcdefghijklmnopqrstuvwxyz",
            "Bearer abcdefghijklmnopqrstuvwxyz",
            "password=secretvalue123456",
            "{\"password\"\n: \"secretvalue123456\"}",
            "postgresql://user:secret_password@localhost/db",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
        ];
        for secret in secrets {
            let character_count = secret.chars().count();
            for split in 1..character_count {
                let first = secret.chars().take(split).collect::<String>();
                let second = secret.chars().skip(split).collect::<String>();
                let mut sanitizer = ChannelStreamingSanitizer::default();
                assert_eq!(sanitizer.push(&first), ChannelBufferOutcome::Buffered);
                assert_eq!(
                    sanitizer.push(&format!("{second} ")),
                    ChannelBufferOutcome::Buffered
                );
                let rendered = sanitizer.finish().unwrap_or_default();
                if rendered.contains(secret) || !rendered.contains("[REDACTED") {
                    return Err(format!(
                        "secret pattern escaped at split {split}: {secret} -> {rendered}"
                    ));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn streaming_redaction_holds_long_unclosed_json_secret_until_escaped_close()
    -> std::result::Result<(), String> {
        let secret_fragment = "秘密🙂A".repeat(700);
        let drafts = [
            "{\"password\"\n: \"".to_string(),
            secret_fragment.clone(),
            "escaped\\\"quote".to_string(),
            "\",\"visible\":true}".to_string(),
        ];
        let mut sanitizer = ChannelStreamingSanitizer::default();
        for draft in drafts {
            assert_eq!(sanitizer.push(&draft), ChannelBufferOutcome::Buffered);
        }
        let rendered = sanitizer.finish().unwrap_or_default();
        assert!(!rendered.contains("秘密"));
        assert!(!rendered.contains("escaped"));
        assert!(!rendered.contains("quote"));
        assert_eq!(rendered.matches("[REDACTED]").count(), 1);
        assert!(rendered.contains("\"visible\":true"));
        Ok(())
    }

    #[test]
    fn buffered_redaction_covers_long_db_jwt_and_nested_json_candidates()
    -> std::result::Result<(), String> {
        let db_password = "A".repeat(5_000);
        let jwt_segment = "B".repeat(5_000);
        let nested_secret = "秘密🙂".repeat(1_500);
        let candidates = [
            (
                format!("postgresql://user:{db_password}"),
                "@localhost/db ".to_string(),
                db_password,
            ),
            (
                format!("eyJ{jwt_segment}"),
                ".abcdefghijk.abcdefghijkl ".to_string(),
                jwt_segment,
            ),
            (
                "{\"password\":{\"nested\":[\"".to_string(),
                format!("{nested_secret}\",\"other\"]}},\"after\":\"ok\"}}"),
                nested_secret,
            ),
        ];
        for (first, second, secret) in candidates {
            let mut sanitizer = ChannelStreamingSanitizer::default();
            assert_eq!(sanitizer.push(&first), ChannelBufferOutcome::Buffered);
            assert_eq!(sanitizer.push(&second), ChannelBufferOutcome::Buffered);
            let rendered = sanitizer.finish().unwrap_or_default();
            assert!(!rendered.contains(&secret));
            assert!(rendered.contains("[REDACTED]"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn buffered_safe_content_preserves_100k_before_transport_cap()
    -> std::result::Result<(), String> {
        let safe = "safe-中文🙂\n".repeat(7_000);
        assert!(safe.len() > 100_000);
        let mut buffer = ChannelStreamingSanitizer::default();
        assert_eq!(buffer.push(&safe), ChannelBufferOutcome::Buffered);
        assert_eq!(buffer.finish().as_deref(), Some(safe.as_str()));
        let mut drafts = Vec::new();
        let mut chunk = String::new();
        for character in safe.chars() {
            if !chunk.is_empty() && chunk.len().saturating_add(character.len_utf8()) > 4_000 {
                drafts.push(Ok(ChannelOutboundDraft::stream(std::mem::take(&mut chunk))));
            }
            chunk.push(character);
        }
        if !chunk.is_empty() {
            drafts.push(Ok(ChannelOutboundDraft::stream(chunk)));
        }
        drafts.push(Ok(ChannelOutboundDraft::terminal("terminal")));
        let texts = collect_texts(channel_outbound_transport_unpaced(
            futures::stream::iter(drafts).boxed(),
            "qq".to_string(),
            "u1".to_string(),
            ChatType::Direct,
        ))
        .await;
        let terminal = texts.last().cloned().unwrap_or_default();
        let recovered = texts
            .iter()
            .take(texts.len().saturating_sub(1))
            .cloned()
            .collect::<String>();
        assert_eq!(recovered, safe);
        assert_eq!(terminal, "terminal");
        Ok(())
    }

    #[tokio::test]
    async fn buffered_overflow_and_literal_marker_are_typed_not_inferred()
    -> std::result::Result<(), String> {
        let drafts = futures::stream::iter(vec![
            Ok(ChannelOutboundDraft::stream("literal [REDACTED]foo")),
            Ok(ChannelOutboundDraft::stream("visible123 ")),
            Ok(ChannelOutboundDraft::terminal("terminal")),
        ])
        .boxed();
        let literal = collect_texts(channel_outbound_transport_unpaced(
            drafts,
            "qq".to_string(),
            "u1".to_string(),
            ChatType::Direct,
        ))
        .await
        .join("");
        assert!(literal.contains("literal [REDACTED]foovisible123 "));

        let overflow = futures::stream::iter(vec![
            Ok(ChannelOutboundDraft::stream("x".repeat(600 * 1024))),
            Ok(ChannelOutboundDraft::terminal("terminal")),
        ])
        .boxed();
        let texts = collect_texts(channel_outbound_transport_unpaced(
            overflow,
            "qq".to_string(),
            "u1".to_string(),
            ChatType::Direct,
        ))
        .await;
        assert!(texts.iter().any(|text| text.contains("retention limit")));
        assert_eq!(texts.last().map(String::as_str), Some("terminal"));
        assert!(!texts.join("").contains(&"x".repeat(128)));
        Ok(())
    }

    #[test]
    fn outbound_rate_fake_clock_allows_burst_then_paces_sustained_messages() {
        let policy = channel_rate_policy("qq");
        let started = tokio::time::Instant::now();
        let mut remaining_burst = policy.burst;
        let mut next_sustained = started + policy.sustained_interval;
        for _ in 0..4 {
            assert_eq!(
                channel_rate_deadline(&mut remaining_burst, &mut next_sustained, started, policy,),
                None
            );
        }
        assert_eq!(
            channel_rate_deadline(&mut remaining_burst, &mut next_sustained, started, policy,),
            Some(started + std::time::Duration::from_millis(250))
        );
        assert_eq!(
            channel_rate_deadline(
                &mut remaining_burst,
                &mut next_sustained,
                started + std::time::Duration::from_millis(250),
                policy,
            ),
            Some(started + std::time::Duration::from_millis(500))
        );
    }

    #[test]
    fn channel_preserves_canonical_cli_tui_tool_fields() -> std::result::Result<(), String> {
        let args = serde_json::json!({"path": "src/lib.rs", "offset": 12});
        let preview = channel_tool_args_preview(&args);
        let mut state = ChannelToolRenderState::default();
        let update = match projection_event(
            "call-shared",
            "read_file",
            &preview,
            ToolExecutionStatus::Running,
            ToolExecutionProjectionKind::Started,
        ) {
            ChannelRenderEvent::ToolProjection(update) => update,
            _ => return Err("fixture did not produce a tool projection".to_string()),
        };
        assert_eq!(state.observe(update), ChannelToolObserveOutcome::Accepted);
        let entry = state
            .entries
            .get("tool-call-shared")
            .ok_or_else(|| "channel tool state did not preserve call id".to_string())?;

        // CLI and TUI consume these exact canonical AgentEvent/product
        // fields too; only their presentation differs from channel text.
        assert_eq!(entry.summary.call_id, "call-shared");
        assert_eq!(entry.summary.name, "read_file");
        assert_eq!(entry.summary.args_preview, preview);
        assert_eq!(entry.summary.status, ToolExecutionStatus::Running);
        assert_eq!(entry.summary.detail_ref, "chat/message-1/call-shared");
        Ok(())
    }

    #[test]
    fn active_tools_are_bounded_and_owner_qualified() -> std::result::Result<(), String> {
        let mut literal_state = ChannelToolRenderState::default();
        let literal = match projection_event(
            "literal-marker",
            "shell",
            "{}",
            ToolExecutionStatus::Running,
            ToolExecutionProjectionKind::Started,
        ) {
            ChannelRenderEvent::ToolProjection(update) => update,
            _ => return Err("fixture did not produce literal marker projection".to_string()),
        };
        let literal_address = ChannelToolAddress::from_summary(&literal.summary);
        assert_eq!(
            literal_state.observe(literal),
            ChannelToolObserveOutcome::Accepted
        );
        let fixed = literal_state
            .output_preview(&literal_address, "ok...[TRUNCATED]")
            .ok_or_else(|| "fixed output notice is missing".to_string())?;
        assert!(!fixed.contains("ok...[TRUNCATED]"));
        assert!(fixed.contains("output available in detail"));
        let later = literal_state
            .output_preview(&literal_address, "later")
            .ok_or_else(|| "second fixed output notice is missing".to_string())?;
        assert!(!later.contains("later"));

        let mut state = ChannelToolRenderState::default();
        for index in 0..super::super::CHANNEL_ACTIVE_TOOL_LIMIT {
            let update = match projection_event(
                &format!("call-{index}"),
                "read_file",
                "{}",
                ToolExecutionStatus::Running,
                ToolExecutionProjectionKind::Started,
            ) {
                ChannelRenderEvent::ToolProjection(update) => update,
                _ => return Err("fixture did not produce a tool projection".to_string()),
            };
            assert_eq!(state.observe(update), ChannelToolObserveOutcome::Accepted);
        }
        let overflow = match projection_event(
            "overflow",
            "read_file",
            "{}",
            ToolExecutionStatus::Running,
            ToolExecutionProjectionKind::Started,
        ) {
            ChannelRenderEvent::ToolProjection(update) => update,
            _ => return Err("fixture did not produce overflow projection".to_string()),
        };
        assert_eq!(state.observe(overflow), ChannelToolObserveOutcome::Capacity);
        assert_eq!(state.entries.len(), super::super::CHANNEL_ACTIVE_TOOL_LIMIT);

        let main = ChannelToolAddress::chat(
            "workspace-a",
            Some("conversation-a"),
            None,
            "message-1",
            "call-0",
        );
        let subagent_summary = ToolExecutionSummary {
            database_id: "fixture-database".into(),
            id: "tool-subagent-collision".to_string(),
            call_id: "call-0".to_string(),
            owner: ToolExecutionOwner::Subagent {
                subagent_run_id: "subagent-1".to_string(),
            },
            workspace_id: "workspace-a".to_string(),
            conversation_id: Some("conversation-a".to_string()),
            run_id: Some("run-1".to_string()),
            name: "read_file".to_string(),
            args_preview: "{}".to_string(),
            display_detail: None,
            status: ToolExecutionStatus::Running,
            started_at: 1,
            finished_at: None,
            duration_ms: None,
            detail_ref: "subagent/subagent-1/call-0".to_string(),
        };
        let _removed = state.finish(&main);
        assert_eq!(
            state.observe(ToolExecutionProjectionUpdate {
                kind: ToolExecutionProjectionKind::Started,
                agent: "reviewer".to_string(),
                summary: subagent_summary,
            }),
            ChannelToolObserveOutcome::Accepted
        );
        let subagent = ChannelToolAddress::subagent(
            "workspace-a",
            "conversation-a",
            "run-1",
            "subagent-1",
            "call-0",
        );
        assert!(state.entry(&subagent).is_some());
        assert!(state.entry(&main).is_none());
        let _removed = state.finish(&subagent);
        assert!(state.entry(&subagent).is_none());
        assert!(state.recent_terminals.len() <= super::super::CHANNEL_RECENT_TOOL_TERMINALS);

        let mut collisions = ChannelToolRenderState::default();
        let first = match projection_event(
            "collision",
            "read_file",
            "{}",
            ToolExecutionStatus::Running,
            ToolExecutionProjectionKind::Started,
        ) {
            ChannelRenderEvent::ToolProjection(update) => update,
            _ => return Err("fixture did not produce first collision projection".to_string()),
        };
        let original_summary = first.summary.clone();
        let original_address = ChannelToolAddress::from_summary(&original_summary);
        assert_eq!(
            collisions.observe(first),
            ChannelToolObserveOutcome::Accepted
        );

        let independent = ToolExecutionSummary {
            database_id: original_summary.database_id.clone(),
            id: "independent-canonical-id".to_string(),
            call_id: "independent".to_string(),
            detail_ref: "chat/message-1/independent".to_string(),
            ..original_summary.clone()
        };
        let independent_address = ChannelToolAddress::from_summary(&independent);
        assert_eq!(
            collisions.observe(ToolExecutionProjectionUpdate {
                kind: ToolExecutionProjectionKind::Started,
                agent: "echo-assistant".to_string(),
                summary: independent,
            }),
            ChannelToolObserveOutcome::Accepted
        );

        let mut same_address_other_id = original_summary.clone();
        same_address_other_id.id = "other-canonical-id".to_string();
        assert_eq!(
            collisions.observe(ToolExecutionProjectionUpdate {
                kind: ToolExecutionProjectionKind::Started,
                agent: "echo-assistant".to_string(),
                summary: same_address_other_id,
            }),
            ChannelToolObserveOutcome::IdentityConflict
        );
        assert!(collisions.entry(&original_address).is_none());
        assert!(collisions.detail_ref(&original_address).is_none());
        assert!(matches!(
            collisions.finish(&original_address),
            ChannelToolTerminal::IdentityConflict
        ));
        assert!(collisions.entry(&independent_address).is_some());
        assert!(matches!(
            collisions.finish(&independent_address),
            ChannelToolTerminal::Render(Some(_))
        ));

        let mut canonical_collision = ChannelToolRenderState::default();
        let first = ToolExecutionProjectionUpdate {
            kind: ToolExecutionProjectionKind::Started,
            agent: "echo-assistant".to_string(),
            summary: original_summary.clone(),
        };
        assert_eq!(
            canonical_collision.observe(first),
            ChannelToolObserveOutcome::Accepted
        );
        let mut same_id_other_address = original_summary.clone();
        same_id_other_address.workspace_id = "workspace-b".to_string();
        same_id_other_address.detail_ref = "workspace-b/collision".to_string();
        let other_address = ChannelToolAddress::from_summary(&same_id_other_address);
        assert_eq!(
            canonical_collision.observe(ToolExecutionProjectionUpdate {
                kind: ToolExecutionProjectionKind::Finished,
                agent: "echo-assistant".to_string(),
                summary: same_id_other_address,
            }),
            ChannelToolObserveOutcome::IdentityConflict
        );
        assert!(canonical_collision.entry(&original_address).is_none());
        assert!(canonical_collision.entry(&other_address).is_none());
        assert!(matches!(
            canonical_collision.finish(&other_address),
            ChannelToolTerminal::IdentityConflict
        ));

        let mut terminal_canonical_collision = ChannelToolRenderState::default();
        assert_eq!(
            terminal_canonical_collision.observe(ToolExecutionProjectionUpdate {
                kind: ToolExecutionProjectionKind::Started,
                agent: "echo-assistant".to_string(),
                summary: original_summary.clone(),
            }),
            ChannelToolObserveOutcome::Accepted
        );
        assert!(matches!(
            terminal_canonical_collision.finish(&original_address),
            ChannelToolTerminal::Render(Some(_))
        ));
        let mut terminal_same_id_other_address = original_summary.clone();
        terminal_same_id_other_address.workspace_id = "workspace-after-terminal".to_string();
        terminal_same_id_other_address.detail_ref =
            "workspace-after-terminal/collision".to_string();
        let terminal_other_address =
            ChannelToolAddress::from_summary(&terminal_same_id_other_address);
        assert_eq!(
            terminal_canonical_collision.observe(ToolExecutionProjectionUpdate {
                kind: ToolExecutionProjectionKind::Started,
                agent: "echo-assistant".to_string(),
                summary: terminal_same_id_other_address,
            }),
            ChannelToolObserveOutcome::IdentityConflict
        );
        assert!(
            terminal_canonical_collision
                .entry(&original_address)
                .is_none()
        );
        assert!(
            terminal_canonical_collision
                .entry(&terminal_other_address)
                .is_none()
        );
        assert!(matches!(
            terminal_canonical_collision.finish(&terminal_other_address),
            ChannelToolTerminal::IdentityConflict
        ));

        let mut replay = ChannelToolRenderState::default();
        assert_eq!(
            replay.observe(ToolExecutionProjectionUpdate {
                kind: ToolExecutionProjectionKind::Started,
                agent: "echo-assistant".to_string(),
                summary: original_summary.clone(),
            }),
            ChannelToolObserveOutcome::Accepted
        );
        assert!(matches!(
            replay.finish(&original_address),
            ChannelToolTerminal::Render(Some(_))
        ));
        assert_eq!(
            replay.observe(ToolExecutionProjectionUpdate {
                kind: ToolExecutionProjectionKind::Started,
                agent: "echo-assistant".to_string(),
                summary: original_summary.clone(),
            }),
            ChannelToolObserveOutcome::Duplicate
        );
        assert!(matches!(
            replay.finish(&original_address),
            ChannelToolTerminal::Duplicate
        ));
        let mut replayed_different_id = original_summary;
        replayed_different_id.id = "replayed-different-id".to_string();
        assert_eq!(
            replay.observe(ToolExecutionProjectionUpdate {
                kind: ToolExecutionProjectionKind::Started,
                agent: "echo-assistant".to_string(),
                summary: replayed_different_id,
            }),
            ChannelToolObserveOutcome::IdentityConflict
        );
        assert!(matches!(
            replay.finish(&original_address),
            ChannelToolTerminal::IdentityConflict
        ));
        Ok(())
    }

    #[tokio::test]
    async fn multibyte_no_panic() {
        // 原生中文与emoji保留，空final不制造第二份正文。
        let evs = events_to_stream(vec![
            Ok(super::native_commentary_block("你好🦀世界", 1)),
            Ok(AgentEvent::FinalAnswer(String::new())),
        ]);
        let out = aggregate_by_sentence(evs, "qq".into(), "u1".into(), ChatType::Direct).await;
        let texts = collect_texts(out).await;
        assert_eq!(texts, vec!["你好🦀世界".to_string()]);
    }

    #[tokio::test]
    async fn native_fullwidth_text_preserves_unicode() {
        // Native blocks preserve fullwidth punctuation and Unicode text.
        let evs = events_to_stream(vec![
            Ok(super::native_commentary_block("第一句！", 1)),
            Ok(super::native_commentary_block("第二句？", 2)),
            Ok(AgentEvent::FinalAnswer(String::new())),
        ]);
        let out = aggregate_by_sentence(evs, "qq".into(), "u1".into(), ChatType::Direct).await;
        let texts = collect_texts(out).await;
        assert_eq!(texts.concat(), "第一句！第二句？");
    }
}
