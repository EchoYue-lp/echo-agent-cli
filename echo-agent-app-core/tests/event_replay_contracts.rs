//! 公开聊天入口的流身份、代次与同一快照回放。
#[path = "support/wire_fixture.rs"]
mod wire_fixture;
use echo_agent::{agent::AgentEvent, execution::replay::StreamAddress};
use echo_agent_app_core::api::{
    chat_driver::{ChatDriverEvent, ChatSink},
    chat_event_log::{
        ChatEventLog, ChatEventLogError, ChatEventRetention, ChatSurface, bind_surface_chat_sink,
    },
    state::TranscriptStore,
    tool_execution::ToolExecutionRepository,
};
use std::sync::Arc;
use wire_fixture::{agent_event, append_status};

#[test]
fn typed_round_trip_preserves_framework_envelope_and_cursor() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("events");
    let log = ChatEventLog::open(&root, Default::default())?;
    let first = log.append(
        "workspace-1",
        Some("conversation-1"),
        "turn-1",
        agent_event("turn-1", 7, "你好")?,
    )?;
    append_status(&log, "completed")?;
    drop(log);
    let reopened = ChatEventLog::open(&root, Default::default())?;
    let replay = reopened.replay("workspace-1", Some("conversation-1"), "ignored", 0)?;
    assert_eq!(replay.latest_cursor, 2);
    let event = replay
        .events
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing event"))?;
    assert_eq!(first.journal_generation, event.journal_generation);
    assert_eq!(serde_json::to_value(&first)?, serde_json::to_value(event)?);
    assert!(
        matches!(&event.payload,ChatDriverEvent::Agent(agent) if matches!(&agent.payload,AgentEvent::AssistantMessage{block} if block.delta=="你好" && block.sequence==7))
    );
    Ok(())
}

#[test]
fn replay_cap_and_retained_gap_have_distinct_cursors() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(
        temp.path(),
        ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 2,
            max_replay_events: 2,
        },
    )?;
    for sequence in 1..=4 {
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            agent_event("turn-1", sequence, "delta")?,
        )?;
    }
    append_status(&log, "completed")?;
    let replay = log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)?;
    assert!(replay.truncated);
    assert_eq!(replay.retained_earliest_cursor, Some(2));
    assert_eq!(replay.returned_earliest_cursor, Some(4));
    assert_eq!(replay.latest_cursor, 5);
    assert_eq!(replay.events.len(), 2);
    assert_eq!(
        replay.events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        [4, 5]
    );
    let empty = log.replay_for_generation(
        "workspace-1",
        Some("conversation-1"),
        "turn-1",
        5,
        replay.journal_generation.as_deref(),
    )?;
    assert!(!empty.truncated && !empty.cursor_reset);
    assert_eq!(empty.retained_earliest_cursor, Some(2));
    assert_eq!(empty.returned_earliest_cursor, None);
    Ok(())
}

#[test]
fn captured_producer_cannot_recreate_removed_stream_or_write_into_its_successor()
-> anyhow::Result<()> {
    struct Sink;
    impl ChatSink for Sink {
        fn on_event(&self, _: ChatDriverEvent) -> bool {
            true
        }
    }
    let root = tempfile::tempdir()?;
    let db = TranscriptStore::open(
        &root.path().join("state.sqlite"),
        "generation",
        "workspace-1",
    )?;
    let log = Arc::new(ChatEventLog::from_database(db.database().clone())?);
    let projector = Arc::new(ToolExecutionRepository::from_database(
        db.database().clone(),
    )?);
    let producer = bind_surface_chat_sink(
        ChatSurface::Gui,
        Arc::new(Sink),
        log.clone(),
        projector,
        "workspace-1",
        Some("conversation-1".into()),
        "turn-1",
    );
    assert!(producer.on_event(agent_event("turn-1", 1, "first")?));
    let old = log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)?;
    assert_eq!(old.latest_cursor, 1);
    log.remove_conversation("workspace-1", "conversation-1")?;
    assert!(!producer.on_event(agent_event("turn-1", 2, "late")?));
    let deleted = log.replay_for_generation(
        "workspace-1",
        Some("conversation-1"),
        "turn-1",
        1,
        old.journal_generation.as_deref(),
    )?;
    assert_eq!(deleted.journal_generation, None);
    assert!(deleted.cursor_reset && deleted.events.is_empty());
    append_status(&log, "running")?;
    assert!(!producer.on_event(agent_event("turn-1", 3, "still late")?));
    let renewed = log.replay_for_generation(
        "workspace-1",
        Some("conversation-1"),
        "turn-1",
        1,
        old.journal_generation.as_deref(),
    )?;
    assert!(renewed.cursor_reset);
    assert_ne!(old.journal_generation, renewed.journal_generation);
    assert_eq!(renewed.latest_cursor, 1);
    assert_eq!(renewed.events.len(), 1);
    assert!(
        renewed
            .events
            .iter()
            .all(|e| e.journal_generation == renewed.journal_generation)
    );
    Ok(())
}

#[test]
fn foreign_envelope_and_non_contiguous_selected_rows_are_rejected() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let db = TranscriptStore::open(
        &root.path().join("state.sqlite"),
        "generation",
        "workspace-1",
    )?;
    let log = ChatEventLog::from_database(db.database().clone())?;
    assert!(matches!(
        log.append(
            "workspace-1",
            Some("foreign"),
            "turn-1",
            agent_event("turn-1", 1, "late")?
        ),
        Err(ChatEventLogError::InvalidIdentity(_))
    ));
    let foreign = log.replay("workspace-1", Some("foreign"), "turn-1", 0)?;
    assert!(foreign.events.is_empty() && foreign.journal_generation.is_none());
    for seq in 1..=3 {
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            agent_event("turn-1", seq, "exact")?,
        )?;
    }
    db.database().transaction_blocking(None, |tx| {
        assert_eq!(
            tx.execute(
                "DELETE FROM echo_product_chat_change WHERE position=?1",
                [echo_agent::sqlite::encode_sequence(2).as_slice()]
            )
            .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?,
            1
        );
        Ok(())
    })?;
    assert!(matches!(
        log.replay("workspace-1", Some("conversation-1"), "turn-1", 0),
        Err(ChatEventLogError::Storage(_))
    ));
    let solo = log.append(
        "workspace-1",
        None,
        "root/界",
        ChatDriverEvent::TurnStatus {
            status: "running".into(),
        },
    )?;
    assert_eq!(
        StreamAddress::decode(&solo.stream_id)?,
        ("workspace-1".to_owned(), "root/界".to_owned())
    );
    Ok(())
}

#[test]
fn same_numbered_head_from_another_generation_cannot_relabel_saved_events() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let db = TranscriptStore::open(
        &root.path().join("state.sqlite"),
        "generation",
        "workspace-1",
    )?;
    let log = ChatEventLog::from_database(db.database().clone())?;
    append_status(&log, "running")?;
    let original = log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)?;
    let forged = echo_agent::execution::replay::JournalIdentity::new();
    db.database().transaction_blocking(None, |tx|{
        let reference=echo_agent::sqlite::put_json(tx,echo_agent::sqlite::CODEC_JSON,&forged)?;
        let affected=tx.execute(
            "UPDATE echo_product_chat_control SET payload_content_id=?1 WHERE control_kind='scope_generation' AND workspace_id='workspace-1' AND conversation_id='conversation-1'",
            [&reference],
        ).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(affected,1);
        Ok(())
    })?;
    let before = db.database().committed_row_transactions();
    assert!(matches!(
        log.replay_for_generation(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            1,
            original.journal_generation.as_deref()
        ),
        Err(ChatEventLogError::NativeHistoryReadChanged)
    ));
    assert!(append_status(&log, "completed").is_err());
    assert_eq!(db.database().committed_row_transactions(), before);
    Ok(())
}
