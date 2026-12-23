//! Representative headless GUI transport test: actual foreground/ReAct/journal
//! composition, controlled provider and real critic, and the original Tauri sink.
//! This does not operate an OS window or call a live model provider.

use super::*;
use anyhow::{Context, Result, ensure};
use echo_agent::{
    agent::{AgentEvent, AgentHandle, AssistantPreviewEvent, AssistantPreviewResetReason},
    guard::GuardManager,
    llm::{ChatRequest, ChatResponse, LlmClient, types::DeltaMessage},
    memory::NewConversation,
    testing::{MockLlmClient, StreamChunk},
};
use echo_agent_app_core::api::{
    self, AppState,
    chat_driver::{InputReceiptObserver, TurnOutcome},
    chat_preview::{ChatPreviewEnvelope, ChatPreviewHub, ChatPreviewScope},
    chat_resources::ChatResources,
    config::{ConfiguredModel, EkoConfig, ModelProviderConfig},
    conversation_input::ConversationInputPhase,
    foreground_turn::ForegroundTurnSurface,
    hitl::HitlDispatcher,
    infra::{self, AgentCreateParams},
    mcp_config_runtime::McpConfigRuntime,
    prepared_turn::{PreparedUserTurn, UserTurnInput},
    product_data_io::ProductDataIoService,
    runtime::{ApplicationLifecycleOwner, ApplicationLifecycleReason},
    tasks::task_runtime::{RunTurnBinding, RunTurnOrigin, TaskRunStatus, TurnVisibility},
};
use futures::{StreamExt, stream::BoxStream};
use serde::Serialize;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::AtomicUsize,
    time::Duration,
};
use tokio::sync::Notify;

const TEXT: &str = "预览先到🙂，规范正文等待原 EOF 与 critic。";
const CONVERSATION: &str = "gui-preview-conversation";
const TURN: &str = "gui-preview-turn";
const RUN: &str = "gui-preview-run";

#[derive(Default)]
struct ProviderBarriers {
    eof_entered: Notify,
    release_eof: Notify,
    critic_entered: Notify,
    release_critic: Notify,
    stream_calls: AtomicUsize,
    critic_calls: AtomicUsize,
}

/// Only transport completion is held. The original ReAct loop and real
/// LlmCritic still consume the Mock client's responses and strict critic JSON.
struct BarrierClient {
    inner: MockLlmClient,
    barriers: Arc<ProviderBarriers>,
}

impl LlmClient for BarrierClient {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        Box::pin(async move {
            assert!(
                request.response_format.is_some(),
                "real critic lost its schema request"
            );
            self.barriers.critic_calls.fetch_add(1, Ordering::SeqCst);
            self.barriers.critic_entered.notify_one();
            self.barriers.release_critic.notified().await;
            self.inner.chat(request).await
        })
    }

    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<
            BoxStream<'static, echo_agent::error::Result<echo_agent::llm::ChatChunk>>,
        >,
    > {
        Box::pin(async move {
            self.barriers.stream_calls.fetch_add(1, Ordering::SeqCst);
            let stream = self.inner.chat_stream(request).await?;
            let barriers = self.barriers.clone();
            Ok(stream
                .then(move |chunk| {
                    let barriers = barriers.clone();
                    async move {
                        if chunk
                            .as_ref()
                            .is_ok_and(|chunk| chunk.finish_reason.is_some())
                        {
                            barriers.eof_entered.notify_one();
                            barriers.release_eof.notified().await;
                        }
                        chunk
                    }
                })
                .boxed())
        })
    }

    fn model_name(&self) -> &str {
        self.inner.model_name()
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "channel", content = "payload")]
#[expect(
    clippy::large_enum_variant,
    reason = "keep the captured preview and canonical wire packets inline in the test"
)]
enum WirePacket {
    #[serde(rename = "chat://preview")]
    Preview(ChatPreviewEnvelope),
    #[serde(rename = "chat://event")]
    Canonical(#[serde(serialize_with = "serialize_canonical_packet")] ChatEventEnvelope),
}

fn serialize_canonical_packet<S: serde::Serializer>(
    envelope: &ChatEventEnvelope,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    canonical_chat_wire(envelope)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

#[derive(Default)]
struct WireCapture {
    packets: StdMutex<Vec<WirePacket>>,
    changed: Notify,
}

impl WireCapture {
    fn packets(&self) -> Vec<WirePacket> {
        self.packets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn push(&self, packet: WirePacket) {
        self.packets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(packet);
        self.changed.notify_one();
    }

    fn preview_text(&self) -> String {
        self.packets()
            .iter()
            .filter_map(|packet| match packet {
                WirePacket::Preview(ChatPreviewEnvelope {
                    preview: AssistantPreviewEvent::Text { delta, .. },
                    ..
                }) => Some(delta.as_str()),
                _ => None,
            })
            .collect()
    }
}

fn publishes_text(envelope: &ChatEventEnvelope) -> bool {
    matches!(&envelope.payload, ChatDriverEvent::Agent(event) if matches!(
        &event.payload, AgentEvent::AssistantMessage { .. } | AgentEvent::FinalAnswer(_)
    ))
}

fn preview_config() -> EkoConfig {
    let mut config = EkoConfig::default();
    config.agent.name = "gui-preview-fixture".into();
    config.model.default_model_id = Some("preview-model".into());
    config.model_providers.insert(
        "preview".into(),
        ModelProviderConfig {
            name: "Controlled preview transport".into(),
            base_url: Some("http://127.0.0.1:9/v1".into()),
            requires_api_key: false,
            ..Default::default()
        },
    );
    config.configured_models.push(ConfiguredModel {
        id: "preview-model".into(),
        display_name: "Controlled preview".into(),
        provider: "preview".into(),
        model: "preview".into(),
        ..Default::default()
    });
    config
}

fn isolated_root() -> Result<PathBuf> {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("superproject root")?;
    let evidence = repository.join(".echo-semantic/local");
    let user_override = PathBuf::from(std::env::var_os("EKO_DATA_DIR").context(
        "runner must select an isolated EKO_DATA_DIR; test never changes process environment",
    )?);
    ensure!(
        user_override.is_absolute() && user_override.starts_with(&evidence),
        "runner EKO_DATA_DIR must be inside this workspace's evidence area"
    );
    let parent =
        evidence.join("sqlite-goal-20261113-r01/finalization-r01/fresh-validation/gui-preview-r01");
    fs::create_dir_all(&parent)?;
    // Retain this test-created root on both success and failure for the runner.
    Ok(tempfile::Builder::new()
        .prefix("runtime-")
        .tempdir_in(parent)?
        .keep())
}

async fn reached(notify: &Notify, label: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), notify.notified())
        .await
        .with_context(|| format!("original {label} barrier was not reached within 5s"))?;
    Ok(())
}

/// Preserve the actual RPC read results for each cursor the frontend may have
/// reached. Never fill gaps by filtering/renumbering the live capture in JS.
fn replay_wire_reads(log: &ChatEventLog, workspace: &str) -> Result<serde_json::Value> {
    let first = log.replay(workspace, Some(CONVERSATION), TURN, 0)?;
    let mut reads = serde_json::Map::new();
    for after in 0..=first.latest_cursor {
        reads.insert(
            after.to_string(),
            serde_json::to_value(log.replay(workspace, Some(CONVERSATION), TURN, after)?)?,
        );
    }
    Ok(serde_json::Value::Object(reads))
}

fn assert_no_application_dag(database: &echo_agent::sqlite::SqliteDatabase) -> Result<()> {
    let retired_tables: i64 = database.read_blocking(None, |connection| {
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')",
            [],
            |row| row.get(0),
        ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    ensure!(
        retired_tables == 0,
        "ordinary preview created retired application DAG tables"
    );
    Ok(())
}

#[tokio::test]
async fn real_provider_preview_reaches_tauri_before_eof_and_critic() -> Result<()> {
    real_preview_wire(false).await
}

#[tokio::test]
async fn real_workspace_provider_preview_reaches_tauri_before_eof_and_critic() -> Result<()> {
    real_preview_wire(true).await
}

async fn real_preview_wire(workspace_case: bool) -> Result<()> {
    let root = isolated_root()?;
    eprintln!("gui-preview-test-root={}", root.display());
    let user = root.join("user");
    let cwd = root.join("execution-cwd");
    fs::create_dir_all(&cwd)?;
    let conversations = infra::create_conversation_store_in(&user)?;
    let runtime = infra::create_runtime_state_store_in(&user)?;
    let product_io = ProductDataIoService::new();
    let config = preview_config();
    let params = || AgentCreateParams {
        model: Some("preview-model".into()),
        system_prompt: Some("Return the controlled provider answer directly without tools.".into()),
        conversation_store: Some(conversations.clone()),
        state_store: Some(runtime.clone()),
        conversation_id: Some(CONVERSATION.into()),
        working_dir: Some(cwd.clone()),
        workspace_data_root: Some(user.clone()),
        product_data_io: Some(product_io.clone()),
        ..Default::default()
    };
    // Workspace coverage must enter through the actual bootstrap/host/pool,
    // never install an artificial runtime, Workspace DTO or generation.
    let workspace_bootstrap = if workspace_case {
        Some(api::runtime::AgentRuntime::bootstrap(&config, params(), root.join("mcp.json")).await?)
    } else {
        None
    };
    let (primary, model_consumers, command_runtime, hitl) =
        if let Some(runtime) = &workspace_bootstrap {
            (
                runtime.agent_handle.clone(),
                runtime.model_consumers.clone(),
                runtime.command_cell_runtime.clone(),
                runtime.hitl_dispatcher.clone(),
            )
        } else {
            let created = infra::create_agent_with_diagnostics(&params(), &config)
                .await
                .map_err(anyhow::Error::msg)?;
            (
                AgentHandle::new(created.agent),
                created.model_consumers,
                created.command_cell_runtime,
                Arc::new(HitlDispatcher::new()),
            )
        };
    let mcp_runtime = workspace_bootstrap.as_ref().map_or_else(
        || {
            Arc::new(McpConfigRuntime::from_snapshot(
                root.join("mcp.json"),
                Default::default(),
            ))
        },
        |runtime| runtime.mcp_config_runtime.clone(),
    );
    let mut state = AppState::from_shared(
        primary.clone(),
        Some(model_consumers),
        hitl,
        Some(conversations.clone()),
        Some(runtime.clone()),
        config,
        mcp_runtime,
        product_io,
    )?
    .with_config_path(root.join("eko.yaml"))
    .with_command_cell_runtime(command_runtime.clone())?;
    state.workspace.registry = Arc::new(
        api::workspace::registry::WorkspaceRegistry::with_base_dir(root.join("registry"))?,
    );
    state.workspace.global_execution_root = cwd.clone();
    let pool = if let Some(runtime) = &workspace_bootstrap {
        // Reuse the same extension owners as the original global bootstrap.
        state = state
            .with_plugin_runtime(Some(runtime.plugin_runtime.clone()))
            .with_extension_control(runtime.extension_control.clone());
        let pool = runtime
            .init_pool(
                api::agent_pool::PoolConfig {
                    enable_background_agent: false,
                    ..Default::default()
                },
                None,
            )
            .await?;
        state.set_pool(pool.clone());
        Some(pool)
    } else {
        None
    };
    let state = Arc::new(state);
    let mut lifecycle = if let Some(runtime) = &workspace_bootstrap {
        runtime.lifecycle_owner(echo_agent::agent::CancellationToken::new())?
    } else {
        ApplicationLifecycleOwner::new(echo_agent::agent::CancellationToken::new())
    };
    lifecycle.bind_command_cell_runtime(command_runtime.clone());
    lifecycle.bind_primary_agent(primary.clone());
    lifecycle.bind_task_runtime(
        state
            .tasks
            .runtime
            .as_ref()
            .context("real TaskRuntime")?
            .clone(),
    );
    lifecycle.bind_app_state(state.clone());
    if let Some(pool) = &pool {
        lifecycle.bind_pool(pool.clone());
        let (workspace, created) = state
            .workspace_service()
            .create_workspace_owned(
                "Current preview workspace",
                api::workspace::WorkspaceKind::General,
                Some(cwd.clone()),
            )
            .await?;
        ensure!(
            created,
            "fresh workspace was not created by its original registry"
        );
        let transition = state
            .workspace_service()
            .switch_workspace_registered(workspace.id)
            .await?;
        ensure!(
            transition.status == api::state::WorkspaceTransitionStatus::Committed
                && transition.degraded_subsystems.is_empty(),
            "original workspace transition did not settle its services: {transition:?}"
        );
    }
    let workspace_dto = state.workspace_access().current_workspace().await;
    ensure!(
        workspace_dto.is_some() == workspace_case,
        "actual current Workspace does not match this carrier"
    );
    let workspace_id = workspace_dto
        .as_ref()
        .map_or("global", |workspace| workspace.id.as_str());
    let inactive_foreground = select_active_chat_turn(
        &state.session.foreground_turns,
        workspace_id,
        Some(CONVERSATION),
    )?;
    ensure!(
        inactive_foreground.is_none(),
        "fresh root already owns a foreground turn"
    );
    let (captured, foreground) = state
        .conversations()
        .begin_scoped_chat_turn_owned(ForegroundTurnSurface::Gui, CONVERSATION, TURN)
        .await?;
    let scope =
        ChatPreviewScope::capture(&captured, CONVERSATION.into()).map_err(anyhow::Error::msg)?;
    ensure!(
        captured
            .sqlite_database()
            .map_err(anyhow::Error::msg)?
            .path()
            .starts_with(if workspace_case { &root } else { &user }),
        "captured database escaped new test root"
    );
    ensure!(
        captured.pool().is_some() == workspace_case,
        "actual original scope lost its pool/primary-direct binding"
    );
    if let Some(workspace) = &workspace_dto {
        ensure!(
            scope.workspace_id == workspace.id.as_str()
                && scope.workspace_generation == workspace.opaque_product_data_generation(),
            "preview did not retain the original host Workspace product generation"
        );
        let original_host = captured.workspace_io_receipt();
        let reply_scope = HitlRequestScope {
            workspace_id: Some(workspace_id.into()),
            host_generation: Some(original_host.host_generation().into()),
            ..Default::default()
        };
        let control = original_hitl_workspace_control(&state, workspace_id, &reply_scope)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        ensure!(
            control.runtime().workspace_io_receipt().host_generation()
                == original_host.host_generation(),
            "HITL reply did not retain the original workspace host"
        );
        let wrong_generation = HitlRequestScope {
            host_generation: Some(workspace.opaque_product_data_generation()),
            ..reply_scope
        };
        ensure!(
            original_hitl_workspace_control(&state, workspace_id, &wrong_generation)
                .await
                .is_err(),
            "HITL reply accepted a product-data token in place of the original host"
        );
    } else {
        ensure!(
            scope.workspace_id == "global" && scope.workspace_generation == "global",
            "global preview changed its original product scope"
        );
    }
    let conversations = captured
        .conversation_store()
        .context("original scoped conversation store")?;
    let runtime = captured
        .runtime_state_store()
        .context("original scoped runtime state store")?;
    conversations
        .create_conversation(NewConversation {
            conversation_id: CONVERSATION.into(),
            user_id: "preview-fixture".into(),
            agent_type: None,
            title: Some("Actual preview barriers".into()),
        })
        .await?;
    let inputs = captured.conversation_inputs();
    let address = ConversationInputAddress {
        workspace_id: scope.workspace_id.clone(),
        conversation_id: CONVERSATION.into(),
    };
    let frontier_before_admission = inputs.list(&address).await?;
    let replay_before_admission =
        replay_wire_reads(captured.chat_events().as_ref(), &scope.workspace_id)?;
    let hitl_before_admission = current_gui_hitl_page(
        &captured,
        &scope.workspace_generation,
        CONVERSATION,
        None,
        50,
    )?;
    let saved = inputs
        .submit(
            address.clone(),
            "gui-preview-input".into(),
            "Show the controlled preview answer.".into(),
            Vec::new(),
        )
        .await?;
    let started = inputs
        .dispatch_selected(saved.identity, saved.queue_revision, TURN.into())
        .await?;
    let attempt = started
        .active_attempt
        .clone()
        .context("original active input attempt")?;
    let (binding, source) = state
        .conversations()
        .bind_initial_user_input(
            &captured,
            ConversationInputSource::Gui,
            &started,
            Some(RunTurnBinding {
                domain_plugin: None,
                run_id: Some(RUN.into()),
                turn_id: TURN.into(),
                root_message_id: TURN.into(),
                origin: RunTurnOrigin::User,
                transcript_visibility: TurnVisibility::Visible,
                expected_resume: None,
            }),
        )
        .await
        .map_err(anyhow::Error::msg)?;
    let prepared = PreparedUserTurn::build(UserTurnInput {
        text: "Show the controlled preview answer.",
        attachments: &[],
        spill_dir: &captured.user_input_spill_dir(),
        conversation_id: Some(CONVERSATION),
        turn_id: Some(TURN),
    })?;
    // Preserve the exact production admission response, not a fixture-written
    // success object. The public input service and foreground owner above are
    // the same original admitted attempt that the response names.
    let admitted_response = started_gui_chat_response(&started, TURN);
    let admitted_foreground = select_active_chat_turn(
        &state.session.foreground_turns,
        &scope.workspace_id,
        Some(CONVERSATION),
    )?
    .context("original admitted foreground snapshot")?;
    ensure!(
        started.receipt.identity.address == address
            && started.receipt.turn_id.as_deref() == Some(TURN)
            && admitted_foreground.workspace_id == scope.workspace_id
            && admitted_foreground.conversation_id == CONVERSATION
            && admitted_foreground.root_turn_id == TURN
            && admitted_foreground.active_turn_id == TURN,
        "production response does not name the original physical admission"
    );
    let barriers = Arc::new(ProviderBarriers::default());
    let model = Arc::new(BarrierClient {
        inner: MockLlmClient::new().with_stream_script(vec![
            StreamChunk::Delta(Box::new(DeltaMessage { role: Some("assistant".into()), content: Some(TEXT.into()), ..Default::default() })),
            StreamChunk::Terminal { finish_reason: Some("stop".into()), usage: None },
        ]).with_response(r#"{"score":9.0,"passed":true,"feedback":"Original controlled answer accepted","suggestions":[]}"#),
        barriers: barriers.clone(),
    });
    let configured_model = model.clone();
    let pool_execution = if workspace_case {
        Some(captured.agent_for_turn(CONVERSATION).await?)
    } else {
        None
    };
    let agent = pool_execution
        .as_ref()
        .map_or_else(|| captured.primary_agent(), |execution| execution.agent());
    agent
        .write(move |agent| -> Result<()> {
            let owner = "preview-fixture-critic";
            let mut critic = echo_agent::agent::critic::LlmCritic::new(configured_model.clone())
                .with_pass_threshold(7.0);
            if let Some(user) = agent.config().get_cache_user_id() {
                critic = critic.with_cache_user_id(user);
            }
            agent.set_owned_critic(owner, Arc::new(critic));
            agent.config_mut().set_verifier_enabled(true);
            agent.set_llm_client(configured_model);
            // This representative allowed-plaintext configuration is intentional.
            // Nonempty guard / JSON / opaque suppression belongs to Framework tests.
            agent.set_guard_manager(GuardManager::new());
            // 本夹具显式启用 Framework Critic，保留等待校验期间的预览断言。
            Ok(())
        })
        .await?;
    let wire = Arc::new(WireCapture::default());
    let previews = wire.clone();
    let preview_hub = Arc::new(ChatPreviewHub::new(
        scope.clone(),
        Arc::new(move |envelope| {
            previews.push(WirePacket::Preview(envelope.clone()));
            true
        }),
    ));
    let canonical = wire.clone();
    let tauri_sink: Arc<dyn ChatSink> = Arc::new(TauriChatSink {
        emit_envelope: Arc::new(move |envelope| {
            canonical.push(WirePacket::Canonical(envelope.clone()));
            true
        }),
        emit_tool_projection: Arc::new(|_| true),
        preview: Some(preview_hub.clone()),
        _preview_app_owner: None,
    });
    let journal = captured.chat_events();
    let sink = bind_surface_chat_sink(
        ChatSurface::Gui,
        tauri_sink,
        journal.clone(),
        captured.tool_executions(),
        scope.workspace_id.clone(),
        Some(CONVERSATION.into()),
        TURN,
    );
    let terminal_status_sink = sink.clone();
    let resources = Arc::new(ChatResources {
        execution_scope: captured.execution_scope().clone(),
        workspace_io_receipt: Some(captured.workspace_io_receipt()),
        pool: captured.pool(),
        store: captured.task_runtime(),
        sink,
        webhook_emitter: None,
        conv_id: Some(CONVERSATION.into()),
        root_message_id: TURN.into(),
        attachments: prepared.inline_attachment_refs(),
        cancel: foreground.cancellation_token(),
        review_integration: captured.review_integration(),
        memory_generation: None,
        human_loop_provider: None,
        notification_source: None,
    });
    let observed_inputs = inputs.clone();
    let observed_attempt = attempt.clone();
    let observer: InputReceiptObserver = Arc::new(move |receipt| {
        let inputs = observed_inputs.clone();
        let attempt = observed_attempt.clone();
        Box::pin(async move {
            inputs
                .observe_turn_input_through_drain(attempt, receipt)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    });
    let terminal_inputs = inputs.clone();
    let expected_terminal_attempt = attempt.clone();
    let terminal_calls = Arc::new(AtomicUsize::new(0));
    let terminal_receipts = Arc::new(StdMutex::new(Vec::<ConversationInputReceipt>::new()));
    let observed_terminal_calls = terminal_calls.clone();
    let observed_terminal_receipts = terminal_receipts.clone();
    let held_execution = pool_execution.map(|execution| Arc::new(StdMutex::new(Some(execution))));
    if let Some(held) = &held_execution {
        foreground.retain_execution(held.clone());
    }
    let drive = tokio::spawn(async move {
        let original_drive = api::foreground_turn::drive_foreground_chat_with_source_ingress(
            foreground,
            &agent,
            &prepared,
            resources,
            Some(binding),
            Some(source),
            observer,
            move |outcome| {
                let inputs = terminal_inputs.clone();
                let attempt = attempt.clone();
                let calls = observed_terminal_calls.clone();
                let receipts = observed_terminal_receipts.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let receipt = inputs
                        .settle_attempt(&attempt, &outcome)
                        .await
                        .map_err(|error| error.to_string())?;
                    receipts
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(receipt);
                    Ok(())
                }
            },
        );
        let outcome = if let Some(held) = &held_execution {
            api::chat_driver::with_foreground_pool_execution(Arc::downgrade(held), original_drive)
                .await
        } else {
            original_drive.await
        };
        if !outcome
            .as_ref()
            .err()
            .is_some_and(|error| error.is_observation())
            && let Some(held) = held_execution
        {
            held.lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
        }
        outcome
    });

    reached(&barriers.eof_entered, "provider EOF").await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let changed = wire.changed.notified();
            if wire.preview_text() == TEXT {
                break;
            }
            changed.await;
        }
    })
    .await
    .context("permitted preview did not cross the actual Tauri sink before provider EOF")?;
    let replay_before_eof = journal.replay(&scope.workspace_id, Some(CONVERSATION), TURN, 0)?;
    let replay_reads_before_eof = replay_wire_reads(journal.as_ref(), &scope.workspace_id)?;
    let frontier_before_eof = inputs.list(&address).await?;
    let hitl_before_eof = current_gui_hitl_page(
        &captured,
        &scope.workspace_generation,
        CONVERSATION,
        None,
        50,
    )?;
    ensure!(
        barriers.critic_calls.load(Ordering::SeqCst) == 0,
        "critic ran before EOF release"
    );
    let before_eof_wire_count = wire.packets().len();
    ensure!(
        !wire.packets().iter().any(
            |packet| matches!(packet, WirePacket::Canonical(envelope) if publishes_text(envelope))
        ),
        "canonical assistant text escaped before EOF"
    );
    ensure!(
        !journal
            .replay(&scope.workspace_id, Some(CONVERSATION), TURN, 0)?
            .events
            .iter()
            .any(publishes_text),
        "preview reached the durable journal before EOF"
    );

    barriers.release_eof.notify_one();
    reached(&barriers.critic_entered, "real LlmCritic").await?;
    let replay_before_critic_release =
        journal.replay(&scope.workspace_id, Some(CONVERSATION), TURN, 0)?;
    let replay_reads_before_critic_release =
        replay_wire_reads(journal.as_ref(), &scope.workspace_id)?;
    let frontier_before_critic_release = inputs.list(&address).await?;
    let hitl_before_critic_release = current_gui_hitl_page(
        &captured,
        &scope.workspace_generation,
        CONVERSATION,
        None,
        50,
    )?;
    let before_critic_release_wire_count = wire.packets().len();
    ensure!(
        wire.preview_text() == TEXT,
        "preview changed while real critic is pending"
    );
    ensure!(
        !wire.packets().iter().any(
            |packet| matches!(packet, WirePacket::Canonical(envelope) if publishes_text(envelope))
        ),
        "canonical assistant text escaped before critic decision"
    );
    ensure!(
        !journal
            .replay(&scope.workspace_id, Some(CONVERSATION), TURN, 0)?
            .events
            .iter()
            .any(publishes_text),
        "critic-pending text was persisted as canonical"
    );
    barriers.release_critic.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(5), drive)
        .await
        .context("original foreground did not settle after both barriers")???;
    ensure!(
        matches!(outcome, TurnOutcome::Completed),
        "real foreground outcome was {outcome:?}"
    );
    // Production send publishes this status only after the original input and
    // lease have settled. Exercise that same producer, never synthesize Done.
    ensure!(
        emit_gui_turn_status(&terminal_status_sink, outcome.status()),
        "original settled turn status was not delivered"
    );
    let settled_foreground = select_active_chat_turn(
        &state.session.foreground_turns,
        &scope.workspace_id,
        Some(CONVERSATION),
    )?;
    ensure!(
        settled_foreground.is_none(),
        "settled original foreground lease remains active"
    );
    ensure!(
        barriers.stream_calls.load(Ordering::SeqCst) == 1
            && barriers.critic_calls.load(Ordering::SeqCst) == 1
            && model.inner.call_count() == 2,
        "fixture must exercise exactly one provider stream and one real critic call"
    );
    let tasks = captured.task_runtime().context("captured TaskRuntime")?;
    tasks.wait_for_run_driver_idle(RUN).await;
    let terminal_run = tasks.get_run(RUN)?.context("real admitted run")?;
    ensure!(
        terminal_run.status == TaskRunStatus::Completed,
        "ordinary chat lost its real SQL terminal or created a Plan"
    );
    assert_no_application_dag(&captured.sqlite_database().map_err(anyhow::Error::msg)?)?;
    // The frontier intentionally excludes drained terminal inputs. Verify the
    // original settlement's actual returned receipt before checking its removal.
    let terminal_receipts = terminal_receipts
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    ensure!(
        terminal_calls.load(Ordering::SeqCst) == 1 && terminal_receipts.len() == 1,
        "original terminal owner must perform exactly one successful settlement"
    );
    let terminal = terminal_receipts
        .into_iter()
        .next()
        .context("original settlement did not return its durable receipt")?;
    ensure!(
        terminal.identity == expected_terminal_attempt.identity
            && terminal.attempt == Some(expected_terminal_attempt.attempt)
            && terminal.attempt_id.as_deref()
                == Some(expected_terminal_attempt.attempt_id.as_str())
            && terminal.turn_id.as_deref() == Some(expected_terminal_attempt.turn_id.as_str())
            && terminal.turn_id.as_deref() == Some(TURN)
            && terminal.phase == ConversationInputPhase::TurnSettled
            && terminal.drained
            && terminal.outcome
                == Some(api::conversation_input::ConversationInputOutcome::Completed),
        "original input did not reach its durable terminal receipt"
    );
    let input_frontier = inputs.list(&address).await?;
    ensure!(
        input_frontier.items.is_empty(),
        "completed drained input remains in the pending frontier"
    );
    let input_replay = journal.replay(&scope.workspace_id, Some(CONVERSATION), TURN, 0)?;
    ensure!(
        input_replay.events.iter().filter(|envelope| matches!(
            &envelope.payload,
            ChatDriverEvent::InputLifecycle(fact) if matches!(
                fact.as_ref(),
                api::conversation_input::ConversationInputFact::TurnSettled {
                    attempt, outcome: api::conversation_input::ConversationInputOutcome::Completed,
                    drained: true, ..
                } if attempt.identity == expected_terminal_attempt.identity
                    && attempt.attempt == expected_terminal_attempt.attempt
                    && attempt.attempt_id == expected_terminal_attempt.attempt_id
                    && attempt.turn_id == expected_terminal_attempt.turn_id
            )
        )).count() == 1,
        "original input terminal receipt lacks its unique typed journal source"
    );
    let checkpoint = runtime
        .get_checkpoint(CONVERSATION)
        .await?
        .context("real terminal checkpoint")?;
    let payload = checkpoint.restore_runtime_payload()?;
    ensure!(
        payload
            .messages
            .iter()
            .filter(
                |message| message.role == echo_agent::llm::types::Role::Assistant
                    && message.content.as_text_ref() == Some(TEXT)
            )
            .count()
            == 1,
        "terminal checkpoint duplicated or lost the approved body"
    );
    let packets = wire.packets();
    let canonical: Vec<_> = packets
        .iter()
        .filter_map(|packet| match packet {
            WirePacket::Canonical(envelope) => Some(envelope),
            _ => None,
        })
        .collect();
    let assistant: String = canonical
        .iter()
        .filter_map(|envelope| match &envelope.payload {
            ChatDriverEvent::Agent(event) => match &event.payload {
                AgentEvent::AssistantMessage { block } => Some(block.delta.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let answers: Vec<_> = canonical
        .iter()
        .filter_map(|envelope| match &envelope.payload {
            ChatDriverEvent::Agent(event) => match &event.payload {
                AgentEvent::FinalAnswer(answer) => Some(answer.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    ensure!(
        assistant == TEXT && answers == [TEXT],
        "canonical body was duplicated or changed after preview"
    );
    let replay = journal.replay(&scope.workspace_id, Some(CONVERSATION), TURN, 0)?;
    let replay_reads_final = replay_wire_reads(journal.as_ref(), &scope.workspace_id)?;
    let hitl_final = current_gui_hitl_page(
        &captured,
        &scope.workspace_generation,
        CONVERSATION,
        None,
        50,
    )?;
    ensure!(
        !replay.truncated
            && replay
                .events
                .first()
                .is_some_and(|event| event.sequence == 1)
            && replay
                .events
                .windows(2)
                .all(|events| events[1].sequence == events[0].sequence + 1),
        "complete canonical replay lost original sequence continuity"
    );
    for envelope in &canonical {
        ensure!(
            replay
                .events
                .iter()
                .any(|persisted| persisted.event_id == envelope.event_id
                    && persisted.content_hash == envelope.content_hash),
            "Tauri canonical packet lacks its original durable source"
        );
    }
    let mut observed_reset = false;
    for packet in &packets {
        if let WirePacket::Preview(envelope) = packet {
            ensure!(
                envelope.workspace_id == scope.workspace_id
                    && envelope.workspace_generation == scope.workspace_generation
                    && envelope.database_id == scope.database_id
                    && envelope.conversation_id == CONVERSATION
                    && envelope
                        .identity
                        .conversation_id
                        .as_ref()
                        .map(|value| value.as_str())
                        == Some(CONVERSATION)
                    && envelope.identity.turn_id.as_str() == TURN,
                "preview retargeted the original captured identity"
            );
            ensure!(
                canonical.iter().any(|canonical| match &canonical.payload {
                    ChatDriverEvent::Agent(event) => {
                        event.stream_id == envelope.identity.stream_id
                            && event.turn_id == envelope.identity.turn_id
                            && event.run_id == envelope.identity.run_id
                            && event.conversation_id == envelope.identity.conversation_id
                    }
                    _ => false,
                }),
                "preview did not originate from the actual canonical invocation"
            );
            let bytes = serde_json::to_vec(envelope)?;
            ensure!(
                serde_json::from_slice::<ChatPreviewEnvelope>(&bytes)? == *envelope,
                "actual preview wire changed identity or text"
            );
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            ensure!(
                value.get("event_id").is_none()
                    && value.get("content_hash").is_none()
                    && value.get("sequence").is_none(),
                "transient preview impersonated a canonical envelope"
            );
            observed_reset |= matches!(
                &envelope.preview,
                AssistantPreviewEvent::Reset {
                    reason: AssistantPreviewResetReason::Finished,
                    ..
                }
            );
        }
    }
    ensure!(
        observed_reset,
        "completed original preview did not retire its draft"
    );

    let fixture_env = if workspace_case {
        "ECHO_PREVIEW_WORKSPACE_WIRE_FIXTURE_PATH"
    } else {
        "ECHO_PREVIEW_WIRE_FIXTURE_PATH"
    };
    if let Some(path) = std::env::var_os(fixture_env) {
        let path = PathBuf::from(path);
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .context("superproject root")?;
        ensure!(
            path.is_absolute() && path.starts_with(repository.join(".echo-semantic/local")),
            "wire fixture destination must be an absolute workspace evidence path"
        );
        let bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version":2,
            "qualification":"controlled Mock provider plus real LlmCritic/public foreground/admission/AgentTurnDriver/Journaled/Cancellation/Tauri sink and original response constructor; no AppHandle command invocation, OS GUI or live provider",
            "expected_text":TEXT,"captured_scope":scope,
            "workspace":workspace_dto,
            "input_text":"Show the controlled preview answer.",
            "admitted_response":admitted_response,"admitted_foreground":admitted_foreground,
            "input_admission":started.receipt,
            "inactive_foreground":inactive_foreground,
            "settled_foreground":settled_foreground,
            "frontier_before_admission":frontier_before_admission,
            "hitl_before_admission":hitl_before_admission,"hitl_before_eof":hitl_before_eof,
            "replay_reads_before_admission":replay_before_admission,
            "replay_before_eof":replay_before_eof,"frontier_before_eof":frontier_before_eof,
            "replay_reads_before_eof":replay_reads_before_eof,
            "replay_before_critic_release":replay_before_critic_release,
            "replay_reads_before_critic_release":replay_reads_before_critic_release,
            "frontier_before_critic_release":frontier_before_critic_release,
            "hitl_before_critic_release":hitl_before_critic_release,"hitl_final":hitl_final,
            "replay_final":replay,"replay_reads_final":replay_reads_final,
            "before_eof_wire_count":before_eof_wire_count,
            "before_critic_release_wire_count":before_critic_release_wire_count,
            "packets":packets,"input_terminal":terminal,"input_frontier":input_frontier,
            "input_terminal_settle_calls":terminal_calls.load(Ordering::SeqCst),"task_terminal":terminal_run.status,
        }))?;
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        eprintln!(
            "actual-preview-wire-fixture={} bytes={}",
            path.display(),
            bytes.len()
        );
    }
    let shutdown = lifecycle
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    ensure!(
        shutdown.is_clean(),
        "real application lifecycle failed to settle: {shutdown:?}"
    );
    drop(shutdown);
    drop(preview_hub);
    drop(captured);
    drop(state);
    drop(command_runtime);
    drop(pool);
    drop(workspace_bootstrap);
    Ok(())
}

/// V01 recovery is a separate correctness scenario. The successful preview
/// producer above retains its original bytes and budgets.
mod cancelled_preview_recovery {
    use super::*;
    use echo_agent::{
        memory::{ConversationStore, restore_messages},
        sqlite::SqliteDatabase,
        state::RuntimeStateStore,
        trace::{RunStatus, RunStore, SqliteRunStore},
    };
    use echo_agent_app_core::api::{
        agent_router::AgentRouter,
        conversation_input::{
            ConversationInputAttempt, ConversationInputFact, ConversationInputOutcome,
        },
        prepared_turn::InputResourceRef,
        tasks::task_runtime::TaskRuntimeStore,
    };
    use serde::Deserialize;
    use sha2::{Digest, Sha256};

    const CONVERSATION: &str = "gui-cancelled-preview-conversation";
    const TURN: &str = "gui-cancelled-preview-turn";
    const RUN: &str = "gui-cancelled-preview-run";
    const INPUT: &str = "gui-cancelled-preview-input";
    const DRAFT: &str = "临时预览必须在取消后保持未批准🙂PREVIEW-RECOVERY-V01";
    const CHILD: &str = "tauri::commands::chat::preview_integration_tests::cancelled_preview_recovery::cancelled_preview_backup_child";
    const MANIFEST_ENV: &str = "ECHO_PREVIEW_RECOVERY_MANIFEST";

    #[derive(Clone, Serialize, Deserialize)]
    struct ResourceManifest {
        resource: InputResourceRef,
        bundle_path: PathBuf,
        sha256: String,
    }

    #[derive(Serialize, Deserialize)]
    struct RecoveryManifest {
        source_database: PathBuf,
        source_user: PathBuf,
        retained_source: PathBuf,
        restored_database: PathBuf,
        backup_sha256: String,
        scope: ChatPreviewScope,
        schema: serde_json::Value,
        authority: serde_json::Value,
        input_attempt: ConversationInputAttempt,
        resources: Vec<ResourceManifest>,
        original_resource_parts: Vec<serde_json::Value>,
    }

    fn digest(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn value_digest(value: &impl Serialize) -> Result<String> {
        Ok(digest(
            &echo_agent::utils::canonical_json::canonical_json_bytes(value)?,
        ))
    }

    fn io_error(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
        echo_agent::error::ReactError::Other(error.to_string())
    }

    fn schema(
        connection: &echo_agent::sqlite::rusqlite::Connection,
    ) -> echo_agent::error::Result<serde_json::Value> {
        let mut statement = connection.prepare("SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name").map_err(io_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok(serde_json::json!({
                    "type":row.get::<_,String>(0)?,"name":row.get::<_,String>(1)?,
                    "table":row.get::<_,String>(2)?,"sql":row.get::<_,Option<String>>(3)?,
                }))
            })
            .map_err(io_error)?;
        Ok(serde_json::Value::Array(
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(io_error)?,
        ))
    }

    fn verify_foreign_keys(
        connection: &echo_agent::sqlite::rusqlite::Connection,
    ) -> echo_agent::error::Result<()> {
        let mut statement = connection
            .prepare("PRAGMA foreign_key_check")
            .map_err(io_error)?;
        if statement
            .query([])
            .map_err(io_error)?
            .next()
            .map_err(io_error)?
            .is_some()
        {
            return Err(io_error(
                "cancelled-preview backup has a foreign-key violation",
            ));
        }
        Ok(())
    }

    fn resource_parts(message: &echo_agent::llm::types::Message) -> Result<Vec<serde_json::Value>> {
        match &message.content {
            echo_agent::llm::types::MessageContent::Parts(parts) => parts
                .iter()
                .filter(|part| {
                    matches!(
                        part,
                        echo_agent::llm::types::ContentPart::ResourceLink { .. }
                    )
                })
                .map(|part| serde_json::to_value(part).map_err(Into::into))
                .collect(),
            _ => Ok(Vec::new()),
        }
    }

    async fn assert_unapproved_message(
        log: &Arc<ChatEventLog>,
        scope: &ChatPreviewScope,
        message: &echo_agent::llm::types::Message,
    ) -> Result<()> {
        if message.role != echo_agent::llm::types::Role::Assistant {
            return Ok(());
        }
        let approved = message
            .approved_assistant_blocks
            .as_deref()
            .unwrap_or_default();
        ensure!(
            approved.iter().all(|block| !block.delta.contains(DRAFT)),
            "preview acquired an approved assistant witness"
        );
        let publications = log
            .native_history_publications_async(
                &scope.workspace_id,
                CONVERSATION,
                message,
                &echo_agent::agent::CancellationToken::new(),
            )
            .await?;
        ensure!(
            !publications.iter().any(publishes_text),
            "cancelled preview acquired a canonical publication source"
        );
        let view = api::conversation_projection::project_native_history_publication(
            message,
            &scope.workspace_id,
            CONVERSATION,
            &publications,
        )
        .map_err(anyhow::Error::msg)?;
        if let Some(view) = view {
            ensure!(
                !view.final_answer_confirmed
                    && view.final_answer_source.is_none()
                    && view
                        .content
                        .as_deref()
                        .is_none_or(|body| !body.contains(DRAFT))
                    && view
                        .blocks
                        .iter()
                        .all(|block| !block.content.contains(DRAFT)),
                "cold display promoted unapproved preview to chat body"
            );
        } else {
            ensure!(
                message
                    .content
                    .as_text()
                    .is_none_or(|body| !body.contains(DRAFT)),
                "legacy display would fall back to an unapproved preview body"
            );
        }
        Ok(())
    }

    /// Capture original current owners and checked source facts. Provider raw
    /// telemetry is preserved verbatim; only publication/completion surfaces
    /// below are prohibited from gaining the unapproved draft.
    #[expect(
        clippy::too_many_arguments,
        reason = "the same explicit owners are checked before backup and after independent restore"
    )]
    async fn authority_snapshot(
        database: &SqliteDatabase,
        conversations: &dyn ConversationStore,
        runtime: &dyn RuntimeStateStore,
        tasks: &TaskRuntimeStore,
        log: &Arc<ChatEventLog>,
        trace: &dyn RunStore,
        router: &AgentRouter,
        scope: &ChatPreviewScope,
        attempt: &ConversationInputAttempt,
        original_resource_parts: &[serde_json::Value],
    ) -> Result<serde_json::Value> {
        let run = tasks
            .get_run(RUN)?
            .context("cancelled preview lost original TaskRun")?;
        ensure!(
            run.status == TaskRunStatus::Cancelled
                && run.conversation_id == CONVERSATION
                && run.workspace_id == scope.workspace_id,
            "cancelled preview became a completed/planned or foreign TaskRun"
        );
        assert_no_application_dag(database)?;
        let replay = log.replay(&scope.workspace_id, Some(CONVERSATION), TURN, 0)?;
        ensure!(
            !replay.truncated && !replay.events.iter().any(publishes_text),
            "cancelled preview appeared in approved canonical chat"
        );
        ensure!(
            !replay.events.iter().any(|event| matches!(&event.payload,
            ChatDriverEvent::TurnStatus { status } if status == "completed")),
            "preview cancellation gained a product Completed event"
        );
        ensure!(replay.events.iter().filter(|event| matches!(&event.payload,
            ChatDriverEvent::InputLifecycle(fact) if matches!(fact.as_ref(),
                ConversationInputFact::TurnSettled { attempt: original, outcome: ConversationInputOutcome::Cancelled, drained: true, .. }
                if original.identity == attempt.identity && original.attempt == attempt.attempt
                    && original.attempt_id == attempt.attempt_id && original.turn_id == attempt.turn_id))).count() == 1,
            "cancelled preview lacks its unique original cancelled/drained input source");
        let frontier = log
            .conversation_input_frontier(&attempt.identity.address)
            .await?;
        ensure!(
            frontier.items.is_empty(),
            "cancelled drained preview input became runnable after reopen"
        );
        let rows = conversations.get_messages(CONVERSATION).await?;
        let messages = restore_messages(&rows)?;
        ensure!(
            messages
                .iter()
                .any(|message| message.role == echo_agent::llm::types::Role::User),
            "cancelled preview lost its accepted user transcript"
        );
        let checkpoint_frame = runtime
            .get_checkpoint(CONVERSATION)
            .await?
            .context("cancelled producer did not save its original checkpoint")?;
        let checkpoint = checkpoint_frame.restore_runtime_payload()?;
        let mut durable_parts = Vec::new();
        for message in messages.iter().chain(checkpoint.messages.iter()) {
            assert_unapproved_message(log, scope, message).await?;
            durable_parts.extend(resource_parts(message)?);
        }
        ensure!(
            !original_resource_parts.is_empty()
                && original_resource_parts
                    .iter()
                    .all(|part| durable_parts.contains(part)),
            "original registered input resource was not retained by typed messages/checkpoint"
        );
        let mut traces = trace.list_by_parent_run(RUN).await?;
        traces.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        ensure!(
            !traces.is_empty(),
            "actual cancelled producer did not reach the enabled Trace owner"
        );
        let mut trace_values = Vec::new();
        for header in traces {
            let run = trace
                .load(&header.run_id)
                .await?
                .context("cancelled Trace header lost its body")?;
            ensure!(
                run.agent_name == "Echo"
                    && run.parent_run_id.as_deref() == Some(RUN)
                    && run.turn_id.as_deref() == Some(TURN)
                    && run.status == RunStatus::Cancelled
                    && run.final_output.is_none(),
                "preview became Trace completed/final output or changed default identity"
            );
            for event in &run.events {
                if let echo_agent::trace::RunEvent::ToolResult { output_preview, .. } = event {
                    ensure!(
                        output_preview
                            .as_deref()
                            .is_none_or(|body| !body.contains(DRAFT)),
                        "preview became public Trace tool output"
                    );
                }
            }
            trace_values.push(serde_json::to_value(run)?);
        }
        let targets = router.list_targets().await?;
        for target in &targets {
            ensure!(
                router.pending(target).await?.is_empty(),
                "preview created an Agent inbox message"
            );
        }
        let delivery_counts = database.read_blocking(None, |connection| {
            verify_foreign_keys(connection)?;
            let deliveries: i64 = connection.query_row("SELECT count(*) FROM echo_product_notification_obligation", [], |row|row.get(0)).map_err(io_error)?;
            let completed: i64 = connection.query_row("SELECT count(*) FROM echo_product_task_run WHERE conversation_id=?1 AND status='completed'", [CONVERSATION], |row|row.get(0)).map_err(io_error)?;
            Ok((deliveries, completed))
        })?;
        ensure!(
            delivery_counts == (0, 0),
            "preview created delivery work or a completed TaskRun"
        );
        let row_digests = rows
            .iter()
            .map(echo_agent::memory::transcript_projection_message_digest)
            .collect::<echo_agent::error::Result<Vec<_>>>()?;
        Ok(serde_json::json!({
            "task_run":run,"frontier":frontier,"chat_events":replay.events,
            "chat_source_sha256":value_digest(&replay.events)?,
            "raw_messages":messages,"stored_rows":rows,"transcript_projection_digests":row_digests,
            "checkpoint":checkpoint_frame,"restored_checkpoint_messages":checkpoint.messages,
            "restored_transcript_projection":checkpoint.transcript_projection,
            "traces":trace_values,"agent_targets":targets,
            "delivery_count":delivery_counts.0,"completed_task_count":delivery_counts.1,
        }))
    }

    fn copy_resource_new(source: &Path, destination: &Path, expected_sha256: &str) -> Result<()> {
        let bytes = fs::read(source)?;
        ensure!(
            digest(&bytes) == expected_sha256,
            "registered backup resource hash mismatch"
        );
        fs::create_dir_all(
            destination
                .parent()
                .context("resource destination parent")?,
        )?;
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(destination)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        ensure!(
            digest(&fs::read(destination)?) == expected_sha256,
            "copied registered resource hash mismatch"
        );
        Ok(())
    }

    async fn make_cancelled_backup(root: &Path) -> Result<RecoveryManifest> {
        let user = root.join("user");
        let cwd = root.join("execution-cwd");
        fs::create_dir_all(&cwd)?;
        let conversations = infra::create_conversation_store_in(&user)?;
        let runtime = infra::create_runtime_state_store_in(&user)?;
        let product_io = ProductDataIoService::new();
        // Retain actual application identity defaults; configure only the
        // controlled transport and never replace the product's agent name.
        let mut config = EkoConfig::default();
        let transport_config = preview_config();
        config.model = transport_config.model;
        config.model_providers = transport_config.model_providers;
        config.configured_models = transport_config.configured_models;
        ensure!(
            config.agent.name == "Echo",
            "product default agent identity is not Echo"
        );
        let created = infra::create_agent_with_diagnostics(
            &AgentCreateParams {
                model: Some("preview-model".into()),
                system_prompt: Some(
                    "Return the controlled provider text directly; do not call tools.".into(),
                ),
                conversation_store: Some(conversations.clone()),
                state_store: Some(runtime.clone()),
                conversation_id: Some(CONVERSATION.into()),
                working_dir: Some(cwd),
                workspace_data_root: Some(user.clone()),
                product_data_io: Some(product_io.clone()),
                ..Default::default()
            },
            &config,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        ensure!(
            created.agent.config().get_agent_name() == "Echo",
            "real factory changed the default agent name"
        );
        let command_runtime = created.command_cell_runtime;
        let primary = AgentHandle::new(created.agent);
        let state = AppState::from_shared(
            primary.clone(),
            Some(created.model_consumers),
            Arc::new(HitlDispatcher::new()),
            Some(conversations.clone()),
            Some(runtime.clone()),
            config,
            Arc::new(McpConfigRuntime::from_snapshot(
                root.join("mcp.json"),
                Default::default(),
            )),
            product_io,
        )?
        .with_config_path(root.join("eko.yaml"))
        .with_command_cell_runtime(command_runtime.clone())?;
        let mut lifecycle =
            ApplicationLifecycleOwner::new(echo_agent::agent::CancellationToken::new());
        lifecycle.bind_primary_agent(primary.clone());
        lifecycle.bind_command_cell_runtime(command_runtime.clone());
        lifecycle.bind_task_runtime(
            state
                .tasks
                .runtime
                .as_ref()
                .context("original TaskRuntime lifecycle owner")?
                .clone(),
        );
        let (captured, foreground) = state
            .conversations()
            .begin_scoped_chat_turn_owned(ForegroundTurnSurface::Gui, CONVERSATION, TURN)
            .await?;
        let scope = ChatPreviewScope::capture(&captured, CONVERSATION.into())
            .map_err(anyhow::Error::msg)?;
        let database = captured.sqlite_database().map_err(anyhow::Error::msg)?;
        ensure!(
            database.path().starts_with(&user) && captured.pool().is_none(),
            "cancelled preview lost its new-root primary-direct owner"
        );
        ensure!(
            echo_agent::utils::fs::try_exclusive_file_lease(database.path())
                .err()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock),
            "active SQLite owner lacked its lifetime lease"
        );
        conversations
            .create_conversation(NewConversation {
                conversation_id: CONVERSATION.into(),
                user_id: "preview-cancel-fixture".into(),
                agent_type: None,
                title: Some("Unapproved preview recovery".into()),
            })
            .await?;
        let text = format!(
            "Preserve this original user input resource while cancelling the unapproved answer.\n{}",
            "原始已接纳输入资源🌱\n".repeat(1800)
        );
        let prepared = PreparedUserTurn::build(UserTurnInput {
            text: &text,
            attachments: &[],
            spill_dir: &captured.user_input_spill_dir(),
            conversation_id: Some(CONVERSATION),
            turn_id: Some(TURN),
        })?;
        ensure!(
            prepared.resources.len() == 1 && prepared.instruction != text,
            "real PreparedUserTurn did not produce the required input spill"
        );
        let original_resource_parts = resource_parts(&prepared.to_message()?)?;
        let prepared_resources = prepared.resources.clone();
        let inputs = captured.conversation_inputs();
        let address = ConversationInputAddress {
            workspace_id: scope.workspace_id.clone(),
            conversation_id: CONVERSATION.into(),
        };
        let saved = inputs
            .submit(address, INPUT.into(), text, Vec::new())
            .await?;
        let started = inputs
            .dispatch_selected(saved.identity, saved.queue_revision, TURN.into())
            .await?;
        let attempt = started
            .active_attempt
            .clone()
            .context("original cancelled-preview input attempt")?;
        let (binding, source) = state
            .conversations()
            .bind_initial_user_input(
                &captured,
                ConversationInputSource::Gui,
                &started,
                Some(RunTurnBinding {
                    domain_plugin: None,
                    run_id: Some(RUN.into()),
                    turn_id: TURN.into(),
                    root_message_id: TURN.into(),
                    origin: RunTurnOrigin::User,
                    transcript_visibility: TurnVisibility::Visible,
                    expected_resume: None,
                }),
            )
            .await
            .map_err(anyhow::Error::msg)?;
        let barriers = Arc::new(ProviderBarriers::default());
        let model = Arc::new(BarrierClient { inner:MockLlmClient::new().with_stream_script(vec![
            StreamChunk::Delta(Box::new(DeltaMessage {role:Some("assistant".into()),content:Some(DRAFT.into()),..Default::default()})),
            StreamChunk::Terminal {finish_reason:Some("stop".into()),usage:None},
        ]).with_response(r#"{"score":9.0,"passed":true,"feedback":"Must remain unconsumed after original cancellation","suggestions":[]}"#), barriers:barriers.clone() });
        let configured_model = model.clone();
        let agent = captured.primary_agent();
        agent
            .write(move |agent| -> Result<()> {
                let owner = "preview-fixture-critic";
                let mut critic =
                    echo_agent::agent::critic::LlmCritic::new(configured_model.clone())
                        .with_pass_threshold(7.0);
                if let Some(cache) = agent.config().get_cache_user_id() {
                    critic = critic.with_cache_user_id(cache);
                }
                agent.set_owned_critic(owner, Arc::new(critic));
                agent.config_mut().set_verifier_enabled(true);
                agent.set_llm_client(configured_model);
                agent.set_guard_manager(GuardManager::new());
                Ok(())
            })
            .await?;
        let wire = Arc::new(WireCapture::default());
        let previews = wire.clone();
        let canonical = wire.clone();
        let hub = Arc::new(ChatPreviewHub::new(
            scope.clone(),
            Arc::new(move |envelope| {
                previews.push(WirePacket::Preview(envelope.clone()));
                true
            }),
        ));
        let tauri_sink: Arc<dyn ChatSink> = Arc::new(TauriChatSink {
            emit_envelope: Arc::new(move |envelope| {
                canonical.push(WirePacket::Canonical(envelope.clone()));
                true
            }),
            emit_tool_projection: Arc::new(|_| true),
            preview: Some(hub.clone()),
            _preview_app_owner: None,
        });
        let log = captured.chat_events();
        let sink = bind_surface_chat_sink(
            ChatSurface::Gui,
            tauri_sink,
            log.clone(),
            captured.tool_executions(),
            scope.workspace_id.clone(),
            Some(CONVERSATION.into()),
            TURN,
        );
        let resources = Arc::new(ChatResources {
            execution_scope: captured.execution_scope().clone(),
            workspace_io_receipt: Some(captured.workspace_io_receipt()),
            pool: captured.pool(),
            store: captured.task_runtime(),
            sink,
            webhook_emitter: None,
            conv_id: Some(CONVERSATION.into()),
            root_message_id: TURN.into(),
            attachments: prepared.inline_attachment_refs(),
            cancel: foreground.cancellation_token(),
            review_integration: captured.review_integration(),
            memory_generation: None,
            human_loop_provider: None,
            notification_source: None,
        });
        let observed_inputs = inputs.clone();
        let observed_attempt = attempt.clone();
        let observer: InputReceiptObserver = Arc::new(move |receipt| {
            let inputs = observed_inputs.clone();
            let attempt = observed_attempt.clone();
            Box::pin(async move {
                inputs
                    .observe_turn_input_through_drain(attempt, receipt)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
        });
        let terminal_calls = Arc::new(AtomicUsize::new(0));
        let terminal_receipts = Arc::new(StdMutex::new(Vec::<ConversationInputReceipt>::new()));
        let terminal_inputs = inputs.clone();
        let terminal_attempt = attempt.clone();
        let observed_calls = terminal_calls.clone();
        let observed_receipts = terminal_receipts.clone();
        let drive = tokio::spawn(async move {
            api::foreground_turn::drive_foreground_chat_with_source_ingress(
                foreground,
                &agent,
                &prepared,
                resources,
                Some(binding),
                Some(source),
                observer,
                move |outcome| {
                    let inputs = terminal_inputs.clone();
                    let attempt = terminal_attempt.clone();
                    let calls = observed_calls.clone();
                    let receipts = observed_receipts.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let receipt = inputs
                            .settle_attempt(&attempt, &outcome)
                            .await
                            .map_err(|error| error.to_string())?;
                        receipts
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .push(receipt);
                        Ok(())
                    }
                },
            )
            .await
        });
        reached(&barriers.eof_entered, "cancelled preview provider EOF").await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let changed = wire.changed.notified();
                if wire.preview_text() == DRAFT {
                    break;
                }
                changed.await;
            }
        })
        .await
        .context("cancelled preview never reached the original Tauri sink before EOF")?;
        ensure!(
            !log.replay(&scope.workspace_id, Some(CONVERSATION), TURN, 0)?
                .events
                .iter()
                .any(publishes_text),
            "preview was canonical before original EOF"
        );
        barriers.release_eof.notify_one();
        reached(&barriers.critic_entered, "cancelled preview real critic").await?;
        ensure!(
            !wire.packets().iter().any(
                |packet| matches!(packet,WirePacket::Canonical(event)if publishes_text(event))
            ) && !log
                .replay(&scope.workspace_id, Some(CONVERSATION), TURN, 0)?
                .events
                .iter()
                .any(publishes_text),
            "preview was approved while original critic is held"
        );
        let cancelled = tokio::time::timeout(
            Duration::from_secs(5),
            state.session.foreground_turns.cancel_and_wait_scoped(
                &scope.workspace_id,
                ForegroundTurnSurface::Gui,
                CONVERSATION,
                TURN,
            ),
        )
        .await
        .context("original scoped preview cancellation did not physically settle")??;
        ensure!(
            matches!(cancelled.outcome, TurnOutcome::Cancelled),
            "original scoped foreground did not return Cancelled: {cancelled:?}"
        );
        let outcome = tokio::time::timeout(Duration::from_secs(5), drive)
            .await
            .context("original cancelled driver did not return")???;
        ensure!(
            matches!(outcome, TurnOutcome::Cancelled),
            "original cancelled driver returned {outcome:?}"
        );
        ensure!(
            barriers.stream_calls.load(Ordering::SeqCst) == 1
                && barriers.critic_calls.load(Ordering::SeqCst) == 1
                && model.inner.call_count() == 1,
            "cancelled critic transport consumed a reply or restarted the model"
        );
        let terminal = terminal_receipts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        ensure!(
            terminal_calls.load(Ordering::SeqCst) == 1 && terminal.len() == 1,
            "cancelled foreground did not settle the original input once"
        );
        let terminal = &terminal[0];
        ensure!(
            terminal.identity == attempt.identity
                && terminal.attempt == Some(attempt.attempt)
                && terminal.attempt_id.as_deref() == Some(attempt.attempt_id.as_str())
                && terminal.turn_id.as_deref() == Some(TURN)
                && terminal.phase == ConversationInputPhase::TurnSettled
                && terminal.drained
                && terminal.outcome == Some(ConversationInputOutcome::Cancelled),
            "original cancelled input terminal receipt changed identity/outcome"
        );
        let packets = wire.packets();
        ensure!(
            packets.iter().any(|packet| matches!(
                packet,
                WirePacket::Preview(ChatPreviewEnvelope {
                    preview: AssistantPreviewEvent::Reset {
                        reason: AssistantPreviewResetReason::Cancelled,
                        ..
                    },
                    ..
                })
            )),
            "original cancelled preview did not reset"
        );
        ensure!(
            !packets.iter().any(
                |packet| matches!(packet,WirePacket::Canonical(event)if publishes_text(event))
            ),
            "cancelled preview became a canonical assistant/final message"
        );
        fs::write(
            root.join("original-preview-wire.json"),
            serde_json::to_vec_pretty(&packets)?,
        )?;
        let tasks = captured
            .task_runtime()
            .context("cancelled original TaskRuntime")?;
        tasks.wait_for_run_driver_idle(RUN).await;
        let shutdown = tokio::time::timeout(Duration::from_secs(5), async {
            lifecycle
                .settle(ApplicationLifecycleReason::Shutdown, None)
                .await
                .wait_final()
                .await
        })
        .await
        .context("original cancelled application did not close within 5s")?;
        ensure!(
            shutdown.is_clean(),
            "original cancelled application did not cleanly drain: {shutdown:?}"
        );
        drop(shutdown);
        let authority = authority_snapshot(
            &database,
            conversations.as_ref(),
            runtime.as_ref(),
            tasks.as_ref(),
            &log,
            captured.trace_store().as_ref(),
            state.agent_router.as_ref(),
            &scope,
            &attempt,
            &original_resource_parts,
        )
        .await?;
        let source_database = database.path().to_path_buf();
        let bundle = root.join("bundle");
        fs::create_dir_all(bundle.join("resources"))?;
        let mut resources = Vec::new();
        for (index, resource) in prepared_resources.into_iter().enumerate() {
            ensure!(
                resource.path.starts_with(&user),
                "real input spill escaped the original data root"
            );
            let hash = resource
                .sha256
                .clone()
                .context("real input resource has no original SHA256")?;
            ensure!(
                fs::metadata(&resource.path)?.len() == resource.bytes,
                "original resource byte count changed"
            );
            let bundle_path = bundle.join("resources").join(format!("{index}.bin"));
            copy_resource_new(&resource.path, &bundle_path, &hash)?;
            resources.push(ResourceManifest {
                resource,
                bundle_path,
                sha256: hash,
            });
        }
        let schema = database.read_blocking(None, schema)?;
        let backup_path = bundle.join("state.sqlite");
        let backup_database = database.clone();
        let receipt =
            tokio::task::spawn_blocking(move || backup_database.backup_to(backup_path)).await??;
        ensure!(
            receipt.database_id == scope.database_id,
            "consistent backup changed the original owner identity"
        );
        let backup_sha256 = digest(&fs::read(&receipt.path)?);
        // All strong source owners are local to this function and drop before
        // the caller proves the same-path exclusive leases and retains source.
        Ok(RecoveryManifest {
            source_database,
            source_user: user,
            retained_source: root.join("source-retained"),
            restored_database: root.join("restore/state.sqlite"),
            backup_sha256,
            scope,
            schema,
            authority,
            input_attempt: attempt,
            resources,
            original_resource_parts,
        })
    }

    #[tokio::test]
    async fn unapproved_preview_cancel_backup_and_independent_restore_never_promote_business_state()
    -> Result<()> {
        let root = isolated_root()?;
        eprintln!("gui-preview-cancel-recovery-root={}", root.display());
        let manifest = make_cancelled_backup(&root).await?;
        let source_lease =
            echo_agent::utils::fs::try_exclusive_file_lease(&manifest.source_database)
                .context("original cancelled SQLite owners have not all dropped")?;
        let mut name = manifest
            .source_database
            .file_name()
            .context("source database filename")?
            .to_os_string();
        name.push(format!(
            ".business-runtime-{:x}",
            Sha256::digest(manifest.scope.workspace_id.as_bytes())
        ));
        let business_lease = echo_agent::utils::fs::try_exclusive_file_lease(
            &manifest.source_database.with_file_name(name),
        )
        .context("original business producer owner has not dropped")?;
        fs::rename(&manifest.source_user, &manifest.retained_source)?;
        ensure!(
            !manifest.source_database.exists(),
            "source DB remained reachable after retaining it"
        );
        for resource in &manifest.resources {
            ensure!(
                !resource.resource.path.exists(),
                "original registered resource was not moved with source"
            );
            let retained = manifest
                .retained_source
                .join(resource.resource.path.strip_prefix(&manifest.source_user)?);
            ensure!(
                digest(&fs::read(retained)?) == resource.sha256,
                "retained original input resource changed"
            );
            copy_resource_new(
                &resource.bundle_path,
                &resource.resource.path,
                &resource.sha256,
            )?;
        }
        copy_resource_new(
            &root.join("bundle/state.sqlite"),
            &manifest.restored_database,
            &manifest.backup_sha256,
        )?;
        ensure!(
            !manifest.source_database.exists(),
            "resource restoration recreated the source database"
        );
        let manifest_path = root.join("recovery-manifest.json");
        let mut manifest_file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&manifest_path)?;
        manifest_file.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
        manifest_file.sync_all()?;
        drop(manifest_file);
        let stdout_path = root.join("independent-restore.stdout.log");
        let stderr_path = root.join("independent-restore.stderr.log");
        let stdout = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&stdout_path)?;
        let stderr = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&stderr_path)?;
        let mut command = tokio::process::Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                CHILD,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(MANIFEST_ENV, &manifest_path)
            .env(
                "EKO_DATA_DIR",
                manifest
                    .restored_database
                    .parent()
                    .context("restore user root")?,
            )
            .env_remove("ECHO_PREVIEW_WIRE_FIXTURE_PATH")
            .stdout(std::process::Stdio::from(stdout))
            .stderr(std::process::Stdio::from(stderr))
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        // Internal child has one bounded cold-restore allowance; the original
        // producer's EOF/critic/cancellation 5s budgets remain unchanged.
        let observed = tokio::time::timeout(Duration::from_secs(30), child.wait()).await;
        let (status, timed_out) = match observed {
            Ok(status) => (status?, false),
            Err(_) => {
                child.kill().await?;
                (child.wait().await?, true)
            }
        };
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            status.signal()
        };
        #[cfg(not(unix))]
        let signal: Option<i32> = None;
        let child_report_path = root.join("independent-restore.report.json");
        let child_report = fs::read(&child_report_path).ok();
        let receipt = serde_json::json!({"selector":CHILD,"manifest":manifest_path,"exit_code":status.code(),"signal":signal,"timed_out":timed_out,"child_budget_seconds":30,
            "stdout":stdout_path,"stdout_sha256":digest(&fs::read(&stdout_path)?),"stderr":stderr_path,"stderr_sha256":digest(&fs::read(&stderr_path)?),
            "child_report":child_report_path,"child_report_sha256":child_report.as_ref().map(|bytes|digest(bytes)),
            "qualification":"independent process and restored DB; original DB unavailable; registered input resource copied from bundle to its original absolute path; OS caches not cleared; no GUI/live provider"});
        fs::write(
            root.join("independent-restore.receipt.json"),
            serde_json::to_vec_pretty(&receipt)?,
        )?;
        ensure!(
            !timed_out && status.success(),
            "independent cancelled-preview restore failed; original raw and natural exit retained: {receipt}"
        );
        let child_report: serde_json::Value = serde_json::from_slice(
            &child_report.context("exact independent child did not publish a completion report; a zero-test exit is insufficient")?,
        )?;
        ensure!(
            child_report
                .get("result")
                .and_then(serde_json::Value::as_str)
                == Some("verified")
                && child_report
                    .get("authority_sha256")
                    .and_then(serde_json::Value::as_str)
                    == Some(value_digest(&manifest.authority)?.as_str()),
            "independent child report does not verify this exact original authority"
        );
        ensure!(
            digest(&fs::read(root.join("bundle/state.sqlite"))?) == manifest.backup_sha256,
            "independent restore changed the original backup"
        );
        drop(business_lease);
        drop(source_lease);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "internal independent-process V01 preview recovery probe; ordinary parent must invoke this exact selector with its retained manifest"]
    async fn cancelled_preview_backup_child() -> Result<()> {
        let manifest_path = PathBuf::from(
            std::env::var_os(MANIFEST_ENV)
                .context("parent-owned preview recovery manifest is required")?,
        );
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .context("superproject root")?;
        ensure!(
            manifest_path.is_absolute()
                && manifest_path.starts_with(repository.join(".echo-semantic/local")),
            "child manifest is outside the isolated workspace evidence root"
        );
        let manifest: RecoveryManifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;
        ensure!(
            !manifest.source_database.exists() && manifest.retained_source.is_dir(),
            "original source must be retained but unavailable to cold business readers"
        );
        ensure!(
            digest(&fs::read(&manifest.restored_database)?) == manifest.backup_sha256,
            "restored DB differs from consistent backup"
        );
        {
            let connection = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
                &manifest.restored_database,
                echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            ensure!(
                schema(&connection)? == manifest.schema,
                "complete business schema/index manifest differs before any initializer"
            );
            verify_foreign_keys(&connection)?;
        }
        let inspected = echo_agent_app_core::api::application_backup::inspect_application_snapshot(
            &manifest.restored_database,
        )?;
        ensure!(
            inspected.database_id == manifest.scope.database_id
                && inspected.product_data_generation == manifest.scope.workspace_generation
                && inspected.workspace_id.as_deref() == Some(manifest.scope.workspace_id.as_str()),
            "restored DB physical/logical identity changed"
        );
        let restore_root = manifest
            .restored_database
            .parent()
            .context("restore DB root")?;
        let conversations = infra::create_conversation_store_in(restore_root)?;
        let runtime = infra::create_runtime_state_store_in(restore_root)?;
        let database =
            echo_agent::memory::SqliteConversationTransaction::for_store(conversations.as_ref())
                .context("restored real factory store lost SQL owner")?
                .database()
                .clone();
        let tasks = TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            &manifest.scope.workspace_id,
        )?;
        let log = Arc::new(ChatEventLog::from_database(database.clone())?);
        let trace = SqliteRunStore::for_database(database.clone())?;
        let router =
            AgentRouter::with_database(restore_root.join("agent-router"), database.clone())?;
        for resource in &manifest.resources {
            ensure!(
                resource.resource.path.starts_with(&manifest.source_user)
                    && resource.bundle_path.starts_with(
                        manifest_path
                            .parent()
                            .context("manifest root")?
                            .join("bundle")
                    ),
                "registered resource is outside the parent-created roots"
            );
            let bytes = fs::read(&resource.resource.path)?;
            ensure!(
                bytes.len() as u64 == resource.resource.bytes
                    && digest(&bytes) == resource.sha256
                    && digest(&fs::read(&resource.bundle_path)?) == resource.sha256,
                "cold registered resource differs from actual bundle bytes"
            );
        }
        ensure!(
            !manifest.resources.is_empty(),
            "actual prepared input resource manifest is empty"
        );
        let restored = authority_snapshot(
            &database,
            conversations.as_ref(),
            runtime.as_ref(),
            &tasks,
            &log,
            &trace,
            &router,
            &manifest.scope,
            &manifest.input_attempt,
            &manifest.original_resource_parts,
        )
        .await?;
        ensure!(
            restored == manifest.authority,
            "cold current/source/raw/approved/Trace/delivery snapshot differs from original cancelled authority"
        );
        fs::write(
            manifest_path.with_file_name("independent-restore.report.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "result":"verified","source_database_unavailable":true,"database_id":inspected.database_id,
                "registered_resources":manifest.resources,"authority_sha256":value_digest(&restored)?,
                "verified":["read-only complete schema and FK before constructors","original current TaskRun Cancelled/noPlan","canonical chat has no draft approval/final/Completed","input original exact Cancelled/drained source","raw transcript/checkpoint bytes and approved publication views","Trace Cancelled/None final output, default Echo name; original raw telemetry retained","no Agent delivery work","registered external input resource restored from bundle"],
                "not_exercised":["preview consumer crash at other phases","all external resource discovery","asset relocation","OS GUI/live Provider","physical cold OS cache"]
            }))?,
        )?;
        tasks
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }
}
