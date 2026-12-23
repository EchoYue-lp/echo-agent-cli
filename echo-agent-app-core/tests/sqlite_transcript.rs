#![cfg(feature = "test-utils")]

use anyhow::{Context, Result};
use echo_agent::{
    agent::{
        AgentEvent, AgentPhase, AssistantMessageBlock, AssistantPhase, EventEnvelope,
        EventIdentity, ExecutionStatus, ExecutionStatusKind,
    },
    llm::types::{Message, Role},
    memory::{
        ConversationFilter, ConversationProjectionEpochStatus, ConversationStore,
        EnsureConversationProjectionRequest, ManagedConversationDelete,
        ManagedConversationDeleteStatus, ManagedConversationMetadataUpdate,
        ManagedConversationMetadataUpdateStatus, NewConversation, PersistenceCallContext,
        StoreHistoryPageRequest, TranscriptProjectionApplyStatus, TranscriptProjectionBatch,
        project_message,
    },
};
use echo_agent_app_core::api::{
    chat_driver::ChatDriverEvent, chat_event_log::ChatEventLog, state::TranscriptStore,
};

#[tokio::test]
async fn chat_terminal_commit_confirms_only_the_original_candidate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
    store.create_conversation("chat", 1)?;
    let log = ChatEventLog::from_database(store.database().clone())?;
    let status = ExecutionStatus {
        adapter_generated: false,
        execution_id: "original-execution".into(),
        request_id: Some("original-response".into()),
        sequence: 4,
        phase: AgentPhase::Terminal,
        status: ExecutionStatusKind::Settled,
        reason: None,
    };
    let mut candidate = Message::assistant("最终正文🙂".into());
    candidate.execution_status = Some(ExecutionStatus {
        status: ExecutionStatusKind::Candidate,
        ..status.clone()
    });
    let id = store.append("chat", 1, "assistant", candidate)?;
    let identity = EventIdentity::new("original-source", "turn")?
        .with_conversation_id("chat")?
        .with_message_id("turn")?
        .with_execution_id(&status.execution_id)?;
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
    let complete = || {
        log.append(
            "workspace",
            Some("chat"),
            "turn",
            ChatDriverEvent::TurnStatus {
                status: "completed".into(),
            },
        )
    };
    append(1, AgentEvent::FinalAnswer("最终正文🙂".into()))?;
    append(2, AgentEvent::ExecutionStatus(status))?;
    let context = PersistenceCallContext::with_timeout(std::time::Duration::from_secs(10))?;
    let request = StoreHistoryPageRequest {
        conversation_id: "chat".into(),
        snapshot: None,
        before: None,
        limit: 10,
        byte_budget: 32 * 1024,
    };
    let before = store.get_history_page(context, request.clone()).await?;
    assert_eq!(before.messages[0].id, Some(id));
    assert!(before.messages[0].content.is_none());
    store.database().transaction_blocking(None, |tx| {
        tx.execute_batch(
            "CREATE TRIGGER reject_final_body BEFORE UPDATE OF final_body_confirmed
             ON echo_product_message BEGIN SELECT RAISE(ABORT, 'confirmation failed'); END;",
        )
        .map_err(|error| echo_agent::error::MemoryError::IoError(error.to_string()))?;
        Ok(())
    })?;
    assert!(complete().is_err());
    let turn_status: String = store.database().read_blocking(None, |conn| {
        conn.query_row(
            "SELECT status FROM echo_product_chat_turn WHERE turn_id = 'turn'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| echo_agent::error::MemoryError::IoError(error.to_string()).into())
    })?;
    assert_eq!(turn_status, "running");
    store.database().transaction_blocking(None, |tx| {
        tx.execute_batch("DROP TRIGGER reject_final_body")
            .map_err(|error| echo_agent::error::MemoryError::IoError(error.to_string()))?;
        Ok(())
    })?;
    complete()?;
    let after = store
        .get_dialogue_history_page(context, request, false)
        .await?;
    assert_eq!(after.messages[0].id, Some(id));
    assert_eq!(after.messages[0].content.as_deref(), Some("最终正文🙂"));
    assert!(
        store
            .validate_history_snapshot(context, "chat", &before.snapshot.snapshot_id)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn conversation_store_appends_and_fences_a_managed_transcript() -> Result<()> {
    let root = tempfile::tempdir()?;
    let transcript =
        TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
    let store: &dyn ConversationStore = &transcript;
    let create = NewConversation {
        conversation_id: "chat".into(),
        user_id: "local".into(),
        agent_type: Some("root".into()),
        title: Some("new".into()),
    };
    let opened = store
        .ensure_projection_epoch(EnsureConversationProjectionRequest {
            conversation: create.clone(),
            expected_tombstone_epoch: None,
        })
        .await?;
    assert_eq!(opened.status, ConversationProjectionEpochStatus::Created);
    let epoch = opened.authority.epoch;
    let mut message = project_message("chat", &Message::user("stored".into()))?;
    let mut meta: serde_json::Value = serde_json::from_str(
        message
            .attachments_json
            .as_deref()
            .context("typed metadata")?,
    )?;
    meta["application_detail"] =
        serde_json::from_str(r#"{"exact":18446744073709551616,"other":null}"#)?;
    message.attachments_json = Some(serde_json::to_string(&meta)?);
    let batch =
        TranscriptProjectionBatch::prepare("chat", epoch, "runtime", 0, vec![message.clone()])?;
    let applied = store.apply_transcript_projection(batch.clone()).await?;
    assert_eq!(applied.status, TranscriptProjectionApplyStatus::Applied);
    assert_eq!(
        store
            .apply_transcript_projection(batch.clone())
            .await?
            .status,
        TranscriptProjectionApplyStatus::AlreadyApplied
    );
    let mut stored = store
        .get_messages("chat")
        .await?
        .pop()
        .context("committed row")?;
    let boundary = stored.id.context("stable message id")?;
    stored.id = None;
    assert_eq!(stored, message);
    let metadata = ManagedConversationMetadataUpdate::prepare(
        "chat",
        epoch,
        applied.authority.revision,
        Some("updated".into()),
        None,
        Some(boundary),
    )?;
    assert_eq!(
        store.update_managed_conversation(metadata).await?.status,
        ManagedConversationMetadataUpdateStatus::Updated
    );
    let listed = store
        .list_conversations(ConversationFilter {
            user_id: Some("local".into()),
            ..Default::default()
        })
        .await?;
    assert_eq!(listed[0].title.as_deref(), Some("updated"));
    assert_eq!(listed[0].message_count, 1);

    let deletion = ManagedConversationDelete::prepare("chat", epoch)?;
    assert_eq!(
        store
            .delete_managed_conversation(deletion.clone())
            .await?
            .status,
        ManagedConversationDeleteStatus::Deleted
    );
    assert!(store.get_conversation("chat").await?.is_none());
    let reopened = store
        .ensure_projection_epoch(EnsureConversationProjectionRequest {
            conversation: create,
            expected_tombstone_epoch: Some(epoch),
        })
        .await?;
    assert_eq!(
        reopened.status,
        ConversationProjectionEpochStatus::Recreated
    );
    assert_eq!(
        store.delete_managed_conversation(deletion).await?.status,
        ManagedConversationDeleteStatus::AlreadyDeleted
    );
    assert!(matches!(
        store.apply_transcript_projection(batch).await?.status,
        TranscriptProjectionApplyStatus::Fenced { .. }
    ));
    assert_eq!(store.count_messages("chat").await?, 0);
    Ok(())
}

#[test]
fn compact_transcript_preserves_both_views_and_reuses_large_payload() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("state.sqlite");
    let store = TranscriptStore::open(&path, "product", "workspace")?;
    store.create_conversation("chat", 1)?;
    let shared = AssistantMessageBlock {
        provider_source: None,
        block_id: "block".to_string(),
        request_id: "native-source".to_string(),
        sequence: u64::MAX,
        phase: AssistantPhase::FinalAnswer,
        delta: "完成".to_string(),
        complete: true,
        provider: None,
        reasoning: None,
    };
    let message = Message {
        role: Role::Assistant,
        assistant_blocks: Some(vec![shared.clone(), shared.clone()]),
        approved_assistant_blocks: Some(vec![shared]),
        ..Message::default()
    };
    let message_id = store.append("chat", 1, "first", message.clone())?;
    assert_eq!(
        store.append("chat", 1, "first", message.clone())?,
        message_id
    );
    let restored = store.load("chat", 1, "first")?.context("stored message")?;
    assert_eq!(message.assistant_blocks, restored.assistant_blocks);
    assert_eq!(
        message.approved_assistant_blocks,
        restored.approved_assistant_blocks
    );
    assert!(
        store
            .append("chat", 1, "first", Message::user("different".into()))
            .is_err()
    );
    assert!(store.append("chat", 2, "late", message).is_err());

    let large = Message::user("大".repeat(30_000));
    store.append("chat", 1, "second", large.clone())?;
    store.append("chat", 1, "third", large.clone())?;
    let empty_approved = Message {
        approved_assistant_blocks: Some(Vec::new()),
        ..Message::default()
    };
    store.append("chat", 1, "fourth", empty_approved)?;
    store.database().read_blocking(None, |connection| {
        let (small, all, head): (i64, i64, i64) = connection.query_row(
            "SELECT COUNT(*) FILTER (WHERE text_content_id IS NULL), COUNT(*), MAX(canonical_ordinal) FROM echo_product_message",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).map_err(|error| echo_agent::error::MemoryError::IoError(error.to_string()))?;
        assert_eq!((small, all, head), (2, 4, 3));
        let large_payloads: i64 = connection.query_row(
            "SELECT COUNT(*) FROM echo_agent_content_blob",
            [], |row| row.get(0),
        ).map_err(|error| echo_agent::error::MemoryError::IoError(error.to_string()))?;
        assert_eq!(large_payloads, 1);
        Ok(())
    })?;
    let backup = root.path().join("backup.sqlite");
    assert_eq!(store.database().backup_to(&backup)?.format_version, 12);
    let recovered = TranscriptStore::open(&backup, "product", "workspace")?;
    let loaded = recovered
        .load("chat", 1, "third")?
        .context("spilled message")?;
    assert_eq!(loaded.content.as_text(), large.content.as_text());
    let loaded = recovered
        .load("chat", 1, "fourth")?
        .context("empty approved message")?;
    assert_eq!(loaded.approved_assistant_blocks, Some(Vec::new()));
    assert_eq!(loaded.assistant_blocks, None);
    Ok(())
}

#[test]
fn history_pages_freeze_the_head_and_continue_large_utf8_text() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = TranscriptStore::open(&root.path().join("main.sqlite"), "product", "workspace")?;
    store.create_conversation("chat", 1)?;
    store.create_conversation("other", 1)?;
    store.append("chat", 1, "oldest", Message::user("older".into()))?;
    let large = "a你🧪".repeat(12_000);
    let large_id = store.append("chat", 1, "large", Message::user(large.clone()))?;
    let inline = "\"\n".repeat(400);
    let inline_id = store.append("chat", 1, "inline", Message::user(inline.clone()))?;

    let first = store.read_page("chat", 1, None, 1, 1024)?;
    assert!(serde_json::to_vec(&first)?.len() <= 1024);
    assert_eq!(first.messages[0].id, inline_id);
    assert!(first.messages[0].text.is_none());
    let inline_chunk = store
        .read_text("chat", 1, &first.snapshot, inline_id, 0, 800)?
        .context("inline text")?;
    assert_eq!(inline_chunk.text, inline);
    assert!(inline_chunk.next_offset.is_none());

    let cursor = first
        .next_cursor
        .as_deref()
        .context("older history cursor")?;
    let later = store.append("chat", 1, "later", Message::user("later".into()))?;
    assert!(
        store
            .read_text("chat", 1, &first.snapshot, later, 0, 4)?
            .is_none()
    );
    let older = store.read_page("chat", 1, Some(cursor), 10, 1024)?;
    assert_eq!(
        older
            .messages
            .iter()
            .map(|row| row.key.as_str())
            .collect::<Vec<_>>(),
        ["oldest", "large"]
    );
    assert!(older.messages[1].text.is_none());
    assert_eq!(older.messages[1].text_bytes, Some(large.len() as i64));
    assert!(older.next_cursor.is_none());
    assert_eq!(older.snapshot, first.snapshot);
    assert!(store.read_page("other", 1, Some(cursor), 10, 1024).is_err());
    assert!(
        store
            .read_text("other", 1, &first.snapshot, large_id, 0, 4)
            .is_err()
    );
    assert!(
        store
            .read_text("chat", 1, &first.snapshot, large_id, 2, 4)
            .is_err()
    );

    let chunk = store
        .read_text("chat", 1, &older.snapshot, large_id, 0, 5)?
        .context("first text chunk")?;
    assert_eq!(chunk.text, "a你");
    let offset = chunk.next_offset.context("next UTF-8 boundary")?;
    let chunk = store
        .read_text("chat", 1, &older.snapshot, large_id, offset, 4)?
        .context("second text chunk")?;
    assert_eq!(chunk.text, "🧪");
    assert_eq!(chunk.bytes, large.len() as u64);

    assert!(store.retire_conversation("chat", 1)?);
    store.create_conversation("chat", 2)?;
    assert!(store.read_page("chat", 2, Some(cursor), 10, 1024).is_err());
    assert!(
        store
            .read_text("chat", 2, &older.snapshot, large_id, 0, 4)
            .is_err()
    );
    Ok(())
}

#[test]
fn format_twelve_refuses_old_mixed_and_incomplete_databases_without_rewriting() -> Result<()> {
    use echo_agent::sqlite::rusqlite::Connection;
    use echo_agent_app_core::api::application_backup::inspect_application_snapshot;

    for mutation in [
        "UPDATE echo_agent_database_metadata SET format_version=11",
        "CREATE TABLE echo_agent_chat_turn(id TEXT)",
        "CREATE TABLE echo_agent_message(id TEXT)",
        "DROP TABLE echo_product_task_goal",
        "DROP INDEX idx_exec_recovery",
        "DROP INDEX idx_tool_execution_identity",
    ] {
        let root = tempfile::tempdir()?;
        let path = root.path().join("synthetic.sqlite");
        let transcript = TranscriptStore::open(&path, "g", "w")?;
        transcript.create_conversation("thread", 1)?;
        drop(transcript);
        assert_eq!(inspect_application_snapshot(&path)?.format_version, 12);
        {
            let db = Connection::open(&path)?;
            db.execute_batch(mutation)?;
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        }
        let bytes = std::fs::read(&path)?;
        assert!(
            TranscriptStore::open(&path, "g", "w").is_err(),
            "{mutation}"
        );
        assert!(inspect_application_snapshot(&path).is_err(), "{mutation}");
        assert_eq!(std::fs::read(&path)?, bytes);
    }
    Ok(())
}

#[test]
fn execution_snapshot_verifies_tool_body_scope_and_raw_bytes_without_recovery() -> Result<()> {
    use echo_agent::{
        agent::ToolInvocation,
        execution::{ExecutionAdmission, ExecutionKind, ExecutionStore, OutputChunk, OutputCursor},
        sqlite::{SqliteExecutionStore, rusqlite::Connection},
        tools::ToolResult,
    };
    use echo_agent_app_core::api::{
        application_backup::inspect_application_snapshot,
        tool_execution::{ToolExecutionOwner, ToolExecutionRepository},
    };
    let root = tempfile::tempdir()?;
    let transcript = TranscriptStore::open(&root.path().join("state.sqlite"), "g", "w")?;
    let database = transcript.database();
    let exec = SqliteExecutionStore::new(database.clone());
    let lease = exec.admit(ExecutionAdmission {
        execution_id: "raw".into(),
        scope_id: "w".into(),
        parent_execution_id: None,
        kind: ExecutionKind::Model,
        payload_ref: None,
    })?;
    exec.mark_started(&lease)?;
    exec.append_output(
        &lease,
        OutputChunk {
            cursor: &OutputCursor {
                execution_id: "raw".into(),
                stream_id: "binary".into(),
                position: 0,
                byte_offset: 0,
            },
            bytes: &[0, 255, 42, 0],
            is_terminal: true,
        },
    )?;
    let owner = ToolExecutionOwner::Chat {
        message_id: "m".into(),
    };
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    repository.project_start(
        "w",
        owner.clone(),
        Some("chat"),
        None,
        "original",
        &ToolInvocation {
            name: "read_file".into(),
            requested_name: "read_file".into(),
            args: serde_json::json!({"path":"文字"}),
            requested_args: serde_json::json!({"path":"文字"}),
            rewrites: vec![],
        },
    )?;
    repository.project_finish(
        "w",
        &owner,
        "original",
        &ToolResult::success("界".repeat(10_000)),
    )?;
    let live = exec.receipt("raw")?;
    for (index, mutation) in [
        "UPDATE echo_exec_execution SET scope_id='foreign' WHERE kind='tool'",
        "UPDATE echo_exec_tool_call SET effect_state='unknown'",
        "UPDATE echo_exec_tool_call SET invocation_id='wrong'",
        "UPDATE echo_exec_output_chunk SET byte_offset=1 WHERE stream_id='binary'",
        "DELETE FROM echo_exec_output_chunk WHERE stream_id='output'",
        "DELETE FROM echo_exec_lease WHERE execution_id='raw'",
        "DELETE FROM echo_product_tool_execution",
    ]
    .into_iter()
    .enumerate()
    {
        let path = root.path().join(format!("snapshot-{index}.sqlite"));
        database.backup_to(&path)?;
        let receipt = inspect_application_snapshot(&path)?;
        assert_eq!(receipt.database_id, database.database_id());
        assert_eq!(exec.receipt("raw")?, live);
        {
            let db = Connection::open(&path)?;
            assert!(db.execute(mutation, [])? > 0);
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        }
        let bytes = std::fs::read(&path)?;
        assert!(inspect_application_snapshot(&path).is_err(), "{mutation}");
        assert_eq!(std::fs::read(&path)?, bytes);
    }
    Ok(())
}
