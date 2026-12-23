use super::*;
use crate::agent_handle::AgentHandle;
use crate::mcp_config_runtime::McpConfigRuntime;
use crate::state::AppState;
use echo_agent::agent::ReactAgentBuilder;
use echo_agent::memory::NewConversation;
use echo_agent::testing::MockLlmClient;
use std::error::Error;
use std::sync::Arc;

#[test]
fn manual_compression_errors_preserve_typed_terminal_codes() {
    assert_eq!(
        ManualCompressionError::ConversationIdentity {
            expected: "expected".to_string(),
            actual: Some("actual".to_string()),
        }
        .code(),
        "conversation_identity"
    );
    assert_eq!(
        ManualCompressionError::Compression("failed".to_string()).code(),
        "manual_compression"
    );
    assert_eq!(
        ManualCompressionError::Journal(ChatEventLogError::InvalidIdentity("invalid".to_string(),))
            .code(),
        "chat_event_log"
    );
    assert_eq!(
        ManualCompressionError::JournalIo("failed".to_string()).code(),
        "chat_event_log"
    );
}

async fn state_fixture(
    conversation_id: &str,
) -> Result<(AppState, tempfile::TempDir), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let database = crate::state::sqlite::open_global_database_in(temp.path().join("state"))?;
    let store = crate::state::sqlite::conversation_store(database.clone())?;
    let runtime_state = crate::state::sqlite::runtime_state_store(database)?;
    let agent = ReactAgentBuilder::new()
        .model("manual-compression-test")
        .llm_client(Arc::new(MockLlmClient::new()))
        .conversation_id(conversation_id)
        .build()?;
    store
        .create_conversation(NewConversation {
            conversation_id: conversation_id.to_string(),
            user_id: "default".to_string(),
            agent_type: None,
            title: Some("Compression fixture".to_string()),
        })
        .await?;
    let mcp = Arc::new(McpConfigRuntime::new(
        temp.path().join("mcp.json"),
        Default::default(),
    ));
    let mut state = AppState::from_shared(
        AgentHandle::new(agent),
        None,
        Arc::new(crate::hitl::HitlDispatcher::new()),
        Some(store),
        Some(runtime_state),
        Default::default(),
        mcp,
        crate::product_data_io::ProductDataIoService::new(),
    )?;
    state.tasks.runtime = None;
    Ok((state, temp))
}

#[tokio::test]
async fn every_surface_focus_uses_installed_policy_and_journals_once() -> Result<(), Box<dyn Error>>
{
    use echo_agent::compression::compressor::SummaryCompressor;
    use echo_agent::llm::types::Message;
    for surface in [
        ForegroundTurnSurface::Cli,
        ForegroundTurnSurface::Tui,
        ForegroundTurnSurface::Gui,
        ForegroundTurnSurface::Channel,
    ] {
        let id = format!("focus-{}", uuid::Uuid::new_v4());
        let (state, _temp) = state_fixture(&id).await?;
        let llm = Arc::new(MockLlmClient::new().with_response("A sufficiently detailed checkpoint preserving earlier decisions, work and continuation evidence."));
        let provider = llm.clone();
        state
            .connection
            .agent
            .read_async(|agent| {
                Box::pin(async move {
                    agent
                        .set_compressor(
                            SummaryCompressor::new(provider, 20).with_recent_token_budget(12),
                        )
                        .await;
                    let mut context = agent.context().lock().await;
                    context.push(Message::user("old history ".repeat(100)));
                    context.push(Message::assistant("old result ".repeat(100)));
                    context.push(Message::user("current exact instruction🚀".to_string()));
                })
            })
            .await;
        let receipt = state
            .conversations()
            .compress_conversation_owned(ManualCompressionRequest {
                workspace_id: "global".to_string(),
                conversation_id: id.clone(),
                surface,
                focus: Some("keep exact evidence".to_string()),
            })
            .await?;
        let checkpoint = receipt
            .checkpoint
            .ok_or_else(|| std::io::Error::other("checkpoint missing"))?;
        assert_eq!(checkpoint.strategy, "Summary");
        assert_eq!(
            checkpoint.focus_instructions.as_deref(),
            Some("keep exact evidence")
        );
        assert!(
            llm.last_messages()
                .is_some_and(|messages| messages.iter().any(|message| message
                    .content
                    .as_text()
                    .is_some_and(|text| text.contains("keep exact evidence"))))
        );
        let replay = state.storage.chat_events.replay(
            "global",
            Some(&id),
            &receipt.envelope.root_turn_id,
            0,
        )?;
        assert_eq!(replay.events.len(), 1);
        assert!(
            state
                .connection
                .agent
                .read_async(|agent| Box::pin(async move {
                    agent
                        .context()
                        .lock()
                        .await
                        .messages()
                        .iter()
                        .any(|message| {
                            message.content.as_text_ref() == Some("current exact instruction🚀")
                        })
                }))
                .await
        );
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_compression_keeps_context_and_returns_typed_cancel() -> Result<(), Box<dyn Error>>
{
    let id = "manual-pre-cancel";
    let (state, _temp) = state_fixture(id).await?;
    let agent = state.connection.agent.clone();
    let before = agent
        .read_async(|agent| Box::pin(async move { agent.context().lock().await.messages().len() }))
        .await;
    let cancel = echo_agent::agent::CancellationToken::new();
    cancel.cancel();
    let result = state
        .conversations()
        .compress_conversation_with_agent(
            "global",
            id,
            id,
            "cancel-turn",
            &agent,
            None,
            crate::state::ScopedWorkspaceIoReceipt::global_for_test("."),
            Some(cancel),
        )
        .await;
    assert!(matches!(result, Err(ManualCompressionError::Cancelled)));
    let after = agent
        .read_async(|agent| Box::pin(async move { agent.context().lock().await.messages().len() }))
        .await;
    assert_eq!(before, after);
    Ok(())
}

#[tokio::test]
async fn successful_noop_compression_is_still_journaled() -> Result<(), Box<dyn Error>> {
    let id = "manual-compression-noop";
    let (state, _temp) = state_fixture(id).await?;
    let receipt = state
        .conversations()
        .compress_conversation_owned(ManualCompressionRequest {
            workspace_id: "global".to_string(),
            conversation_id: id.to_string(),
            surface: ForegroundTurnSurface::Cli,
            focus: None,
        })
        .await?;

    assert!(matches!(
        receipt.envelope.payload,
        ChatDriverEvent::ContextCompressed { .. }
    ));
    let replay =
        state
            .storage
            .chat_events
            .replay("global", Some(id), &receipt.envelope.root_turn_id, 0)?;
    assert_eq!(replay.events.len(), 1);
    assert!(
        state
            .session
            .foreground_turns
            .snapshot(ForegroundTurnSurface::Cli, id)
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn owned_cancel_settles_as_cancelled_on_every_surface() -> Result<(), Box<dyn Error>> {
    struct WaitForCancellation(std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>);
    impl echo_agent::compression::ContextCompressor for WaitForCancellation {
        fn compress(
            &self,
            input: echo_agent::compression::CompressionInput,
        ) -> futures::future::BoxFuture<
            '_,
            echo_agent::error::Result<echo_agent::compression::CompressionOutput>,
        > {
            if let Ok(mut sender) = self.0.lock()
                && let Some(sender) = sender.take()
            {
                let _sent = sender.send(());
            }
            Box::pin(async move {
                let cancel = input.cancel_token.ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "missing provider cancel token".to_string(),
                    )
                })?;
                cancel.cancelled().await;
                Err(echo_agent::error::AgentError::Cancelled("provider".to_string()).into())
            })
        }
    }
    for surface in [
        ForegroundTurnSurface::Cli,
        ForegroundTurnSurface::Tui,
        ForegroundTurnSurface::Gui,
        ForegroundTurnSurface::Channel,
    ] {
        let id = format!("owned-cancel-{}", uuid::Uuid::new_v4());
        let (state, _temp) = state_fixture(&id).await?;
        let state = Arc::new(state);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        state
            .connection
            .agent
            .read_async(|agent| {
                Box::pin(async move {
                    agent
                        .set_compressor(WaitForCancellation(std::sync::Mutex::new(Some(
                            started_tx,
                        ))))
                        .await
                })
            })
            .await;
        let operation_state = state.clone();
        let operation_id = id.clone();
        let operation = tokio::spawn(async move {
            operation_state
                .conversations()
                .compress_conversation_owned(ManualCompressionRequest {
                    workspace_id: "global".to_string(),
                    conversation_id: operation_id,
                    surface,
                    focus: None,
                })
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), started_rx).await??;
        let snapshot = state
            .session
            .foreground_turns
            .snapshot(surface, &id)
            .ok_or_else(|| std::io::Error::other("foreground root missing"))?;
        let waiter = state.session.foreground_turns.request_root_cancel(
            surface,
            &id,
            &snapshot.root_turn_id,
        )?;
        let terminal =
            tokio::time::timeout(std::time::Duration::from_secs(5), waiter.wait()).await??;
        assert!(matches!(terminal.outcome, TurnOutcome::Cancelled));
        assert!(matches!(
            operation.await?,
            Err(ManualCompressionError::Cancelled)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn mismatched_agent_identity_fails_closed_and_releases_admission()
-> Result<(), Box<dyn Error>> {
    let (state, _temp) = state_fixture("actual-conversation").await?;
    let error = state
        .conversations()
        .compress_conversation_owned(ManualCompressionRequest {
            workspace_id: "global".to_string(),
            conversation_id: "requested-conversation".to_string(),
            surface: ForegroundTurnSurface::Tui,
            focus: None,
        })
        .await
        .err()
        .ok_or_else(|| std::io::Error::other("mismatched agent identity was accepted"))?;
    assert!(matches!(
        error,
        ManualCompressionError::ConversationIdentity { .. }
    ));
    assert!(
        state
            .session
            .foreground_turns
            .snapshot(ForegroundTurnSurface::Tui, "requested-conversation")
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_after_transform_waits_for_the_journal_safe_point()
-> Result<(), Box<dyn Error>> {
    let id = "manual-compression-commit-barrier";
    let (state, _temp) = state_fixture(id).await?;
    let state = Arc::new(state);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    state.session.product_data_io.install_test_barrier(
        "persist manual compression safe point",
        entered_tx,
        release_rx,
    );
    let cancel = echo_agent::agent::CancellationToken::new();
    let operation_cancel = cancel.clone();
    let operation_state = Arc::clone(&state);
    let agent = state.connection.agent.clone();
    let operation = tokio::spawn(async move {
        operation_state
            .conversations()
            .compress_conversation_with_agent(
                "global",
                id,
                id,
                "manual-compression-barrier-turn",
                &agent,
                None,
                crate::state::ScopedWorkspaceIoReceipt::global_for_test("."),
                Some(operation_cancel),
            )
            .await
    });
    entered_rx.await?;
    cancel.cancel();
    release_tx
        .send(())
        .map_err(|_| std::io::Error::other("manual compression release receiver closed"))?;
    let receipt = operation.await??;
    let replay =
        state
            .storage
            .chat_events
            .replay("global", Some(id), &receipt.envelope.root_turn_id, 0)?;
    assert_eq!(replay.events.len(), 1);
    assert!(matches!(
        replay.events.first().map(|event| &event.payload),
        Some(ChatDriverEvent::ContextCompressed { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn caller_drop_keeps_foreground_and_flow_owned_until_safe_point() -> Result<(), Box<dyn Error>>
{
    let id = "manual-compression-caller-drop";
    let (state, _temp) = state_fixture(id).await?;
    let state = Arc::new(state);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    state.session.product_data_io.install_test_barrier(
        "persist manual compression safe point",
        entered_tx,
        release_rx,
    );
    let operation_state = Arc::clone(&state);
    let mut caller = tokio::spawn(async move {
        operation_state
            .conversations()
            .compress_conversation_owned(ManualCompressionRequest {
                workspace_id: "global".to_string(),
                conversation_id: id.to_string(),
                surface: ForegroundTurnSurface::Gui,
                focus: None,
            })
            .await
    });
    tokio::select! {
        entered = entered_rx => entered?,
        returned = &mut caller => {
            return Err(std::io::Error::other(format!(
                "compression ended before reaching its persistence safe point: {returned:?}"
            )).into());
        }
    }
    caller.abort();
    let _cancelled_waiter = caller.await;
    assert!(
        state
            .session
            .foreground_turns
            .snapshot(ForegroundTurnSurface::Gui, id)
            .is_some()
    );
    state.session.product_data_io.begin_shutdown()?;
    let shutdown_service = state.session.product_data_io.clone();
    let shutdown = tokio::spawn(async move { shutdown_service.join_shutdown().await });
    tokio::task::yield_now().await;
    assert!(!shutdown.is_finished());
    release_tx
        .send(())
        .map_err(|_| std::io::Error::other("manual compression release receiver closed"))?;
    shutdown.await?.map_err(std::io::Error::other)?;
    assert!(
        state
            .session
            .foreground_turns
            .snapshot(ForegroundTurnSurface::Gui, id)
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn append_domain_failure_is_typed_and_reported_as_shutdown_debt() -> Result<(), Box<dyn Error>>
{
    let id = "manual-compression-journal-debt";
    let (state, temp) = state_fixture(id).await?;
    let database = crate::state::sqlite::open_global_database_in(temp.path().join("state"))?;
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute_batch(
                "CREATE TRIGGER reject_manual_compression BEFORE INSERT ON echo_product_chat_change
                 BEGIN SELECT RAISE(ABORT, 'injected chat persistence failure'); END;",
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    let agent = state.connection.agent.clone();
    let result = state
        .conversations()
        .compress_conversation_with_agent(
            "global",
            id,
            id,
            "manual-compression-journal-debt-turn",
            &agent,
            None,
            crate::state::ScopedWorkspaceIoReceipt::global_for_test("."),
            None,
        )
        .await;
    assert!(matches!(
        result,
        Err(ManualCompressionError::Journal(_)) | Err(ManualCompressionError::JournalIo(_))
    ));
    let debt = state
        .session
        .product_data_io
        .join_shutdown()
        .await
        .err()
        .ok_or_else(|| std::io::Error::other("journal failure was absent from shutdown debt"))?;
    assert!(debt.contains("chat event") || debt.contains("journal"));
    Ok(())
}
