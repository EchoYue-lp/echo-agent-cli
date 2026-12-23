use std::time::Duration;

use anyhow::{Context, Result};
use echo_agent::{
    agent::{AgentPhase, ExecutionStatus, ExecutionStatusKind},
    llm::types::Message,
    memory::ConversationStore,
};

use super::*;

fn request(limit: usize) -> StoreHistoryPageRequest {
    StoreHistoryPageRequest {
        conversation_id: "chat".into(),
        snapshot: None,
        before: None,
        limit,
        byte_budget: 4096,
    }
}

#[tokio::test]
async fn compact_history_freezes_prefix_and_reads_verified_utf8() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = TranscriptStore::open(
        &directory.path().join("state.sqlite"),
        "product",
        "workspace",
    )?;
    store.create_conversation("chat", 1)?;
    store.create_conversation("other", 1)?;
    let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
    let oldest = store.append("chat", 1, "oldest", Message::user("oldest".into()))?;
    let large = "a你🧪".repeat(9_000);
    let large_id = store.append("chat", 1, "large", Message::user(large.clone()))?;
    let latest = store.append("chat", 1, "latest", Message::assistant("latest".into()))?;
    let first = store
        .get_dialogue_history_page(context, request(1), false)
        .await?;
    assert_eq!(first.messages[0].id, Some(latest));
    assert_eq!(first.messages[0].content.as_deref(), Some("latest"));
    assert_eq!(first.snapshot.frozen_head, Some(latest.to_string()));
    assert_eq!(first.snapshot.frozen_message_count, "3");

    let late = store.append("chat", 1, "late", Message::user("late".into()))?;
    let next = StoreHistoryPageRequest {
        snapshot: Some(first.snapshot.snapshot_id.clone()),
        before: first.next_before_id.clone(),
        ..request(5)
    };
    assert!(store.get_history_page(context, next.clone()).await.is_err());
    let older = store
        .get_dialogue_history_page(context, next, false)
        .await?;
    assert_eq!(
        older.messages.iter().map(|row| row.id).collect::<Vec<_>>(),
        [Some(oldest), Some(large_id)]
    );
    assert!(!older.has_more);
    let reference = older
        .content_refs
        .get(&large_id.to_string())
        .context("large body reference")?;
    assert_eq!(reference.bytes, Some(large.len() as u64));
    assert_eq!(reference.sha256.as_deref(), Some(digest(&large).as_str()));
    let exact = store
        .get_history_message(
            context,
            StoreHistoryPageRequest {
                snapshot: Some(first.snapshot.snapshot_id.clone()),
                ..request(1)
            },
            late,
        )
        .await?;
    assert!(exact.messages.is_empty());
    let mut body = StoreHistoryContentRequest {
        conversation_id: "chat".into(),
        snapshot: first.snapshot.snapshot_id,
        reference: reference.reference.clone(),
        cursor: None,
        limit: 5,
    };
    let first = store.read_history_content(context, body.clone()).await?;
    assert_eq!(first.content, "a你");
    assert_eq!(first.bytes, large.len() as u64);
    body.cursor = first.next_cursor;
    let second = store.read_history_content(context, body.clone()).await?;
    assert_eq!(second.content, "🧪a");
    assert!(!second.complete);
    body.conversation_id = "other".into();
    assert!(store.read_history_content(context, body).await.is_err());
    Ok(())
}

#[tokio::test]
async fn compact_history_internal_delivery_expires_issued_body_reference() -> Result<()> {
    use std::collections::BTreeSet;

    let directory = tempfile::tempdir()?;
    let store = TranscriptStore::open(
        &directory.path().join("state.sqlite"),
        "product",
        "workspace",
    )?;
    let archive = crate::conversation_archive::ConversationArchiveStore::from_database(
        store.database().clone(),
    )
    .map_err(anyhow::Error::msg)?;
    store.create_conversation("chat", 1)?;
    let body = "internal instruction 🧪".repeat(5_000);
    let id = store.append("chat", 1, "instruction", Message::user(body.clone()))?;
    let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
    let page = store.get_history_page(context, request(10)).await?;
    let reference = page
        .content_refs
        .get(&id.to_string())
        .context("oversized body should have a reference")?;
    let content = StoreHistoryContentRequest {
        conversation_id: "chat".into(),
        snapshot: page.snapshot.snapshot_id.clone(),
        reference: reference.reference.clone(),
        cursor: None,
        limit: 64,
    };
    let before = store.read_history_content(context, content.clone()).await?;
    assert!(body.starts_with(&before.content));
    assert!(!before.content.is_empty());

    archive
        .prepare_internal_turn("workspace", "chat", 1, "delivery", 0, &body)
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(store.get_history_page(context, request(10)).await.is_err());
    assert!(
        store
            .read_history_content(context, content.clone())
            .await
            .is_err()
    );

    archive
        .settle_internal_turn("workspace", "chat", "delivery", BTreeSet::from([id]))
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(store.read_history_content(context, content).await.is_err());
    assert!(
        store
            .validate_history_snapshot(context, "chat", &page.snapshot.snapshot_id)
            .await
            .is_err()
    );
    let after = store.get_history_page(context, request(10)).await?;
    assert!(after.messages.is_empty());
    assert!(after.content_refs.is_empty());
    assert_ne!(after.snapshot.snapshot_id, page.snapshot.snapshot_id);
    Ok(())
}

#[tokio::test]
async fn compact_history_checks_visibility_again_for_body_reads() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = TranscriptStore::open(
        &directory.path().join("state.sqlite"),
        "product",
        "workspace",
    )?;
    store.create_conversation("chat", 1)?;
    let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
    let mut message = Message::assistant("candidate".into());
    message.execution_status = Some(ExecutionStatus {
        adapter_generated: false,
        execution_id: "execution-1".into(),
        request_id: Some("response-1".into()),
        sequence: 2,
        phase: AgentPhase::Terminal,
        status: ExecutionStatusKind::Candidate,
        reason: None,
    });
    let pending_id = store.append("chat", 1, "assistant", message)?;
    let internal_id = store.append("chat", 1, "internal", Message::user("internal".into()))?;
    store.database().transaction_blocking(None, |transaction| {
        transaction
            .execute(
                "UPDATE echo_product_message SET internal_display = 1 WHERE id = ?1",
                [internal_id],
            )
            .map_err(sql_error)?;
        Ok(())
    })?;
    let full = store.get_history_page(context, request(10)).await?;
    assert_eq!(full.messages.len(), 1);
    assert_eq!(full.messages[0].id, Some(pending_id));
    assert!(full.messages[0].content.is_none());
    assert!(full.messages[0].attachments_json.is_none());
    assert!(full.content_refs.is_empty());
    let visible = store
        .get_dialogue_history_page(context, request(10), false)
        .await?;
    assert!(visible.messages.is_empty());
    let side = store
        .get_dialogue_history_page(context, request(10), true)
        .await?;
    assert_eq!(side.messages[0].content.as_deref(), Some("internal"));

    let candidate_ref = StoreHistoryContentRequest {
        conversation_id: "chat".into(),
        snapshot: full.snapshot.snapshot_id.clone(),
        reference: history_token(&Body {
            snapshot_digest: digest(&full.snapshot.snapshot_id),
            message_id: pending_id,
            bytes: 9,
            sha256: digest("candidate"),
        })?,
        cursor: None,
        limit: 16,
    };
    assert!(
        store
            .read_history_content(context, candidate_ref.clone())
            .await
            .is_err()
    );
    let internal_ref = StoreHistoryContentRequest {
        reference: history_token(&Body {
            snapshot_digest: digest(&full.snapshot.snapshot_id),
            message_id: internal_id,
            bytes: 8,
            sha256: digest("internal"),
        })?,
        ..candidate_ref.clone()
    };
    assert!(
        store
            .read_history_content(context, internal_ref)
            .await
            .is_err()
    );

    store.database().transaction_blocking(None, |transaction| {
        // Mirror the persisted final-body transition to test the store's
        // read contract independent of the product terminal writer.
        transaction
            .execute(
                "UPDATE echo_product_message
                     SET published_turn_id = 'turn', published_root_turn_id = 'root',
                         published_stream_id = 'stream', published_sequence = ?2,
                         native_settled = 1, settled_sequence = ?3, final_body_confirmed = 1,
                         confirmed_turn_id = 'turn', dialogue_visible = 1 WHERE id = ?1",
                params![
                    pending_id,
                    echo_agent::sqlite::encode_sequence(1).as_slice(),
                    echo_agent::sqlite::encode_sequence(2).as_slice()
                ],
            )
            .map_err(sql_error)?;
        transaction
            .execute(
                "UPDATE echo_product_conversation SET history_generation = 'revised'
                     WHERE conversation_id = 'chat'",
                [],
            )
            .map_err(sql_error)?;
        Ok(())
    })?;
    assert!(
        store
            .read_history_content(context, candidate_ref)
            .await
            .is_err()
    );
    let visible = store
        .get_dialogue_history_page(context, request(10), false)
        .await?;
    assert_eq!(visible.messages[0].content.as_deref(), Some("candidate"));
    Ok(())
}
