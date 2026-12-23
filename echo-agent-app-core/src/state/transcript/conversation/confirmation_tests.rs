use std::time::Duration;

use anyhow::Result;
use echo_agent::{
    agent::{
        AgentEvent, AgentPhase, EventEnvelope, EventIdentity, ExecutionStatus, ExecutionStatusKind,
    },
    llm::types::Message,
    memory::{ConversationStore, PersistenceCallContext, StoreHistoryPageRequest},
};

use super::*;
use crate::chat_driver::ChatDriverEvent;
use crate::chat_event_log::ChatEventLog;

/// A completed-looking candidate whose turn ends `cancelled` must stay
/// unconfirmed: its body is withheld from the history page and no
/// `confirmed_answer` is exposed. This is the 07b "取消与未确认内容不会
/// 显示成功" persistence-side assertion.
#[tokio::test]
async fn cancelled_turn_does_not_confirm_candidate_body_in_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
    store.create_conversation("chat", 1)?;
    let log = ChatEventLog::from_database(store.database().clone())?;
    let settled = ExecutionStatus {
        adapter_generated: false,
        execution_id: "cancelled-execution".into(),
        request_id: Some("cancelled-request".into()),
        sequence: 2,
        phase: AgentPhase::Terminal,
        status: ExecutionStatusKind::Settled,
        reason: None,
    };
    let mut candidate = Message::assistant("取消的候选正文".into());
    candidate.execution_status = Some(ExecutionStatus {
        status: ExecutionStatusKind::Candidate,
        ..settled.clone()
    });
    let id = store.append("chat", 1, "assistant", candidate)?;
    let identity = EventIdentity::new("cancelled-source", "turn")?
        .with_conversation_id("chat")?
        .with_message_id("turn")?
        .with_execution_id("cancelled-execution")?;
    let append = |sequence, payload| -> Result<()> {
        let event = EventEnvelope::new(&identity, sequence, None, payload)?;
        log.append(
            "workspace",
            Some("chat"),
            "turn",
            ChatDriverEvent::Agent(Box::new(event)),
        )?;
        Ok(())
    };
    append(1, AgentEvent::FinalAnswer("取消的候选正文".into()))?;
    append(2, AgentEvent::ExecutionStatus(settled))?;
    log.append(
        "workspace",
        Some("chat"),
        "turn",
        ChatDriverEvent::TurnStatus {
            status: "cancelled".into(),
        },
    )?;

    let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
    let request = StoreHistoryPageRequest {
        conversation_id: "chat".into(),
        snapshot: None,
        before: None,
        limit: 10,
        byte_budget: 32 * 1024,
    };
    let full = store.get_history_page(context, request.clone()).await?;
    assert_eq!(full.messages.len(), 1);
    assert_eq!(full.messages[0].id, Some(id));
    assert!(
        full.messages[0].content.is_none(),
        "a cancelled candidate body must not be shown as confirmed content"
    );
    assert!(
        full.message_info
            .values()
            .all(|info| info.confirmed_answer.is_none()),
        "a cancelled turn must not expose confirmed_answer coordinates"
    );
    let dialogue = store
        .get_dialogue_history_page(context, request, false)
        .await?;
    assert!(
        dialogue.messages.is_empty(),
        "a cancelled candidate must not enter the confirmed dialogue view"
    );
    Ok(())
}
