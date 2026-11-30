//! Application-owned manual compression settlement shared by every surface.

use crate::chat_driver::{ChatDriverEvent, TurnOutcome};
use crate::chat_event_log::{ChatEventEnvelope, ChatEventLogError};
use crate::conversation_deletion::ConversationDeletionError;
use crate::foreground_turn::ForegroundTurnSurface;
use crate::state::AppState;
use echo_agent::error::AgentFailure;
use serde::Serialize;
use thiserror::Error;

type ManagedCompressionStores = Option<(
    std::sync::Arc<dyn echo_agent::memory::ConversationStore>,
    std::sync::Arc<dyn echo_agent::state::RuntimeStateStore>,
)>;

#[derive(Debug, Clone)]
pub struct ManualCompressionRequest {
    pub workspace_id: String,
    pub conversation_id: String,
    pub surface: ForegroundTurnSurface,
    pub focus: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ManualCompressionReceipt {
    pub conversation_id: String,
    pub messages_before: usize,
    pub messages_after: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub checkpoint: Option<echo_agent::compression::CompressionCheckpoint>,
    pub envelope: ChatEventEnvelope,
}

impl ManualCompressionReceipt {
    pub fn tokens_saved(&self) -> usize {
        self.tokens_before.saturating_sub(self.tokens_after)
    }
}

#[derive(Debug, Error)]
pub enum ManualCompressionError {
    #[error("conversation id must not be empty")]
    EmptyConversationId,
    #[error("manual compression admission failed: {0}")]
    Admission(#[from] ConversationDeletionError),
    #[error("manual compression agent admission failed: {0}")]
    AgentPool(#[from] crate::agent_pool::PoolError),
    #[error("manual compression resolved conversation {actual:?}, expected {expected:?}")]
    ConversationIdentity {
        expected: String,
        actual: Option<String>,
    },
    #[error("manual compression failed: {0}")]
    Compression(String),
    #[error("manual compression was cancelled before the context transform committed")]
    Cancelled,
    #[error("context was compressed but its journal safe point failed: {0}")]
    Journal(#[from] ChatEventLogError),
    #[error("manual compression journal I/O failed: {0}")]
    JournalIo(String),
}

impl ManualCompressionError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyConversationId => "manual_compression_input",
            Self::Admission(_) => "manual_compression_admission",
            Self::AgentPool(_) => "agent_pool",
            Self::ConversationIdentity { .. } => "conversation_identity",
            Self::Compression(_) => "manual_compression",
            Self::Cancelled => "manual_compression_cancelled",
            Self::Journal(_) | Self::JournalIo(_) => "chat_event_log",
        }
    }

    fn is_durable_settlement_debt(&self) -> bool {
        matches!(self, Self::Journal(_) | Self::JournalIo(_))
    }
}

impl AppState {
    pub async fn compress_conversation_owned(
        &self,
        request: ManualCompressionRequest,
    ) -> Result<ManualCompressionReceipt, ManualCompressionError> {
        let conversation_id = request.conversation_id.trim().to_string();
        if conversation_id.is_empty() {
            return Err(ManualCompressionError::EmptyConversationId);
        }
        let workspace_id = request.workspace_id.trim().to_string();
        if workspace_id.is_empty() {
            return Err(ManualCompressionError::Compression(
                "workspace id must not be empty".to_string(),
            ));
        }
        let runtime = self
            .chat_runtime_for_scope(&workspace_id)
            .await
            .map_err(|error| ManualCompressionError::Compression(error.to_string()))?;
        let turn_id = format!("manual-compression:{}", uuid::Uuid::new_v4());
        let lease = runtime
            .begin_turn(
                &self.session.foreground_turns,
                request.surface,
                &conversation_id,
                turn_id.clone(),
            )
            .await?;
        let execution = match runtime.agent_for(&conversation_id).await {
            Ok(execution) => execution,
            Err(error) => {
                let detail = error.to_string();
                lease
                    .settle_after_observers(TurnOutcome::Failed(AgentFailure::message(
                        "agent_pool",
                        detail.clone(),
                    )))
                    .await
                    .map_err(|settlement| {
                        ManualCompressionError::Compression(format!(
                            "{detail}; foreground settlement failed: {settlement}"
                        ))
                    })?;
                return Err(error.into());
            }
        };
        let agent = execution.agent();
        let workspace_io_receipt = runtime.workspace_io_receipt();
        let stores = runtime
            .conversation_store()
            .zip(runtime.runtime_state_store());
        let product_data_io = self.session.product_data_io.clone();
        let chat_events = self.storage.chat_events.clone();
        let focus = request.focus;
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        self.session
            .foreground_turns
            .supervise(lease, move |lease| async move {
                let mut result = start_manual_compression_owned(
                    product_data_io,
                    chat_events,
                    workspace_id,
                    conversation_id.clone(),
                    conversation_id,
                    turn_id,
                    agent,
                    focus,
                    workspace_io_receipt,
                    stores,
                    Some(lease.cancellation_token()),
                )
                .await;
                drop(execution);
                let outcome = match &result {
                    Ok(_) => TurnOutcome::Completed,
                    Err(ManualCompressionError::Cancelled) => TurnOutcome::Cancelled,
                    Err(error) => {
                        TurnOutcome::Failed(AgentFailure::message(error.code(), error.to_string()))
                    }
                };
                if let Err(error) = lease.settle_after_observers(outcome).await {
                    result = Err(ManualCompressionError::Compression(format!(
                        "foreground settlement failed: {error}"
                    )));
                }
                let _delivered = result_tx.send(result);
            })
            .map_err(|error| {
                ManualCompressionError::Compression(format!(
                    "manual compression supervision failed: {error}"
                ))
            })?;
        result_rx.await.map_err(|_| {
            ManualCompressionError::Compression(
                "manual compression foreground owner ended without a typed result".to_string(),
            )
        })?
    }

    /// Execute compression and journal its safe point using a caller-owned
    /// runtime admission and exact pooled Agent receipt.
    ///
    /// Surface adapters that must publish their own foreground root use this
    /// method to avoid a second admission authority. The caller owns terminal
    /// settlement and must retain its pool execution receipt until this future
    /// returns or is cancelled.
    #[allow(clippy::too_many_arguments)]
    pub async fn compress_conversation_with_agent(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        agent_conversation_id: &str,
        turn_id: &str,
        agent: &crate::agent_handle::AgentHandle,
        focus: Option<String>,
        workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt,
        cancel: Option<echo_agent::agent::CancellationToken>,
    ) -> Result<ManualCompressionReceipt, ManualCompressionError> {
        if workspace_io_receipt.workspace_id() != workspace_id {
            return Err(ManualCompressionError::Compression(
                "manual compression receipt belongs to another workspace".into(),
            ));
        }
        // The caller already owns this exact Agent and workspace receipt.
        // Clone its attached stores rather than resolving a current host again.
        let attached = agent
            .read(|agent| {
                (
                    agent.conversation_store().clone(),
                    agent.state_store().clone(),
                )
            })
            .await;
        let stores = match attached {
            (Some(conversations), Some(runtime_state)) => {
                if let Some(sqlite) = conversations.transaction_participant().and_then(|value| {
                    value.downcast_ref::<echo_agent::memory::SqliteConversationStore>()
                }) && sqlite.database().workspace_id() != Some(workspace_id)
                {
                    return Err(ManualCompressionError::Compression(
                        "manual compression attached database belongs to another workspace".into(),
                    ));
                }
                Some((conversations, runtime_state))
            }
            (None, None) => None,
            _ => {
                return Err(ManualCompressionError::Compression(
                    "manual compression has an incomplete managed store binding".into(),
                ));
            }
        };
        start_manual_compression_owned(
            self.session.product_data_io.clone(),
            self.storage.chat_events.clone(),
            workspace_id.to_string(),
            conversation_id.to_string(),
            agent_conversation_id.to_string(),
            turn_id.to_string(),
            agent.clone(),
            focus,
            workspace_io_receipt,
            stores,
            cancel,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_manual_compression_owned(
    product_data_io: crate::product_data_io::ProductDataIoService,
    chat_events: std::sync::Arc<crate::chat_event_log::ChatEventLog>,
    workspace_id: String,
    conversation_id: String,
    agent_conversation_id: String,
    turn_id: String,
    agent: crate::agent_handle::AgentHandle,
    focus: Option<String>,
    workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt,
    stores: ManagedCompressionStores,
    cancel: Option<echo_agent::agent::CancellationToken>,
) -> Result<ManualCompressionReceipt, ManualCompressionError> {
    let actual = agent
        .read(|agent| agent.conversation_id().map(str::to_string))
        .await;
    if actual.as_deref() != Some(agent_conversation_id.as_str()) {
        return Err(ManualCompressionError::ConversationIdentity {
            expected: agent_conversation_id,
            actual,
        });
    }

    let flow = product_data_io
        .begin_owned_flow("manual context compression")
        .map_err(|error| ManualCompressionError::JournalIo(error.to_string()))?;
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let result = run_manual_compression_flow(
            &flow,
            chat_events,
            workspace_id,
            conversation_id,
            agent_conversation_id,
            turn_id,
            agent,
            focus,
            workspace_io_receipt,
            stores,
            cancel,
        )
        .await;
        let durable_failure = result
            .as_ref()
            .err()
            .filter(|error| error.is_durable_settlement_debt())
            .map(ToString::to_string);
        let _delivered = result_tx.send(result);
        flow.settle(durable_failure);
    });
    result_rx.await.map_err(|_| {
        ManualCompressionError::JournalIo(
            "manual compression owner ended without a typed result".to_string(),
        )
    })?
}

#[allow(clippy::too_many_arguments)]
async fn run_manual_compression_flow(
    flow: &crate::product_data_io::ProductDataIoFlow,
    chat_events: std::sync::Arc<crate::chat_event_log::ChatEventLog>,
    workspace_id: String,
    conversation_id: String,
    agent_conversation_id: String,
    turn_id: String,
    agent: crate::agent_handle::AgentHandle,
    focus: Option<String>,
    workspace_io_receipt: crate::state::ScopedWorkspaceIoReceipt,
    stores: ManagedCompressionStores,
    cancel: Option<echo_agent::agent::CancellationToken>,
) -> Result<ManualCompressionReceipt, ManualCompressionError> {
    let focus = focus.filter(|value| !value.trim().is_empty());
    let selected_runtime = if agent_conversation_id == conversation_id {
        match stores.as_ref() {
            Some((conversations, state)) => {
                crate::managed_conversation::prepare_ordinary_runtime_for_execution(
                    conversations.as_ref(),
                    state.as_ref(),
                    &agent,
                    &agent_conversation_id,
                )
                .await
                .map_err(|error| ManualCompressionError::Compression(error.to_string()))?
            }
            None => agent_conversation_id.clone(),
        }
    } else {
        agent_conversation_id.clone()
    };
    let provider_cancel = cancel.clone();
    let compression = agent.read_async(|agent| {
        Box::pin(async move {
            if selected_runtime == agent_conversation_id {
                // Preserve existing default/manual embeddings, including their
                // legitimate locally edited, not-yet-persisted context.
                return agent
                    .force_compress_context_with_options(focus.as_deref(), provider_cancel)
                    .await;
            }
            // A newly acquired pooled Agent may not have loaded this saved
            // incarnation. Only an empty conversation window can be restored
            // automatically; a nonempty foreign/unhydrated window must be
            // rejected by the explicit Framework API, never overwritten here.
            let empty = !agent
                .get_messages()
                .await
                .iter()
                .any(|message| message.role != echo_agent::llm::types::Role::System);
            if empty {
                let checkpoint = agent
                    .resume_from_state_store_for_runtime(&selected_runtime)
                    .await?;
                if checkpoint.is_none() {
                    return Err(echo_agent::error::ReactError::Other(
                        "manual compression requires the recreated conversation's saved checkpoint"
                            .into(),
                    ));
                }
            }
            let invocation = echo_agent::agent::AgentInvocationContext {
                runtime_state_id: Some(selected_runtime.clone()),
                transcript_generation_id: Some(selected_runtime),
                cancel: provider_cancel,
                ..Default::default()
            };
            agent
                .force_compress_context_with_invocation(focus.as_deref(), &invocation)
                .await
        })
    });
    // Await the framework owner even on cancellation; dropping this future
    // could abandon provider cleanup or an accepted context transform.
    let compression = compression.await;
    let (stats, checkpoint) = match compression {
        Ok(result) => result,
        Err(error) => {
            if cancel.as_ref().is_some_and(|cancel| cancel.is_cancelled()) {
                return Err(ManualCompressionError::Cancelled);
            }
            let detail = error.to_string();
            return Err(ManualCompressionError::Compression(detail));
        }
    };

    let event = ChatDriverEvent::ContextCompressed {
        before_count: stats.before_count,
        after_count: stats.after_count,
        before_tokens: stats.before_tokens,
        after_tokens: stats.after_tokens,
    };
    let append_conversation_id = conversation_id.clone();
    let appended = flow
        .run("persist manual compression safe point", move || {
            let _workspace_receipt = workspace_io_receipt;
            chat_events.append(
                &workspace_id,
                Some(&append_conversation_id),
                &turn_id,
                event,
            )
        })
        .await
        .map_err(|error| ManualCompressionError::JournalIo(error.to_string()));
    let envelope = match appended {
        Ok(Ok(envelope)) => envelope,
        Err(error) => return Err(error),
        Ok(Err(error)) => return Err(error.into()),
    };
    Ok(ManualCompressionReceipt {
        conversation_id,
        messages_before: stats.before_count,
        messages_after: stats.after_count,
        tokens_before: stats.before_tokens,
        tokens_after: stats.after_tokens,
        checkpoint,
        envelope,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_handle::AgentHandle;
    use crate::mcp_config_runtime::McpConfigRuntime;
    use echo_agent::agent::ReactAgentBuilder;
    use echo_agent::memory::{ConversationStore, NewConversation, SqliteConversationStore};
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
            ManualCompressionError::Journal(ChatEventLogError::InvalidIdentity(
                "invalid".to_string(),
            ))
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
        let store: Arc<dyn ConversationStore> =
            Arc::new(SqliteConversationStore::from_database(database.clone())?);
        let runtime_state: Arc<dyn echo_agent::state::RuntimeStateStore> = Arc::new(
            echo_agent::state::SqliteRuntimeStateStore::from_database(database)?,
        );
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
    async fn every_surface_focus_uses_installed_policy_and_journals_once()
    -> Result<(), Box<dyn Error>> {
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
    async fn cancelled_compression_keeps_context_and_returns_typed_cancel()
    -> Result<(), Box<dyn Error>> {
        let id = "manual-pre-cancel";
        let (state, _temp) = state_fixture(id).await?;
        let agent = state.connection.agent.clone();
        let before = agent
            .read_async(|agent| {
                Box::pin(async move { agent.context().lock().await.messages().len() })
            })
            .await;
        let cancel = echo_agent::agent::CancellationToken::new();
        cancel.cancel();
        let result = state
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
            .read_async(|agent| {
                Box::pin(async move { agent.context().lock().await.messages().len() })
            })
            .await;
        assert_eq!(before, after);
        Ok(())
    }

    #[tokio::test]
    async fn successful_noop_compression_is_still_journaled() -> Result<(), Box<dyn Error>> {
        let id = "manual-compression-noop";
        let (state, _temp) = state_fixture(id).await?;
        let receipt = state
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
        let replay = state.storage.chat_events.replay(
            "global",
            Some(id),
            &receipt.envelope.root_turn_id,
            0,
        )?;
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
        let replay = state.storage.chat_events.replay(
            "global",
            Some(id),
            &receipt.envelope.root_turn_id,
            0,
        )?;
        assert_eq!(replay.events.len(), 1);
        assert!(matches!(
            replay.events.first().map(|event| &event.payload),
            Some(ChatDriverEvent::ContextCompressed { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn caller_drop_keeps_foreground_and_flow_owned_until_safe_point()
    -> Result<(), Box<dyn Error>> {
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
    async fn append_domain_failure_is_typed_and_reported_as_shutdown_debt()
    -> Result<(), Box<dyn Error>> {
        let id = "manual-compression-journal-debt";
        let (state, temp) = state_fixture(id).await?;
        let database = crate::state::sqlite::open_global_database_in(temp.path().join("state"))?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute_batch(
                "CREATE TRIGGER reject_manual_compression BEFORE INSERT ON echo_agent_chat_change
                 BEGIN SELECT RAISE(ABORT, 'injected chat persistence failure'); END;",
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        let agent = state.connection.agent.clone();
        let result = state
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
            .ok_or_else(|| {
                std::io::Error::other("journal failure was absent from shutdown debt")
            })?;
        assert!(debt.contains("chat event") || debt.contains("journal"));
        Ok(())
    }
}
