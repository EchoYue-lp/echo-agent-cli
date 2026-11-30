//! Echo conversation visibility and retained Handoff receipts.
//!
//! Policy adapters use the original runtime's SQLite owner. Transcript and
//! model state remain owned by their existing stores.

use chrono::{DateTime, Utc};
use echo_agent::memory::StoredMessage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

mod sqlite;
pub use sqlite::ConversationArchiveStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConversationHandoffPhase {
    Prepared,
    TargetImported,
    SourceRetired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ConversationHandoffIntent {
    pub operation_id: String,
    pub source_workspace_id: String,
    pub destination_workspace_id: String,
    pub conversation_id: String,
    pub source_epoch: u64,
    pub source_database_id: String,
    pub destination_database_id: String,
    pub target_base_epoch: u64,
    pub source_fingerprint: String,
    pub follow_up: Option<String>,
    pub phase: ConversationHandoffPhase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CompletedConversationHandoff {
    pub operation_id: String,
    pub source_epoch: u64,
    pub source_database_id: String,
    pub destination_database_id: String,
    pub follow_up: Option<String>,
    pub message_count: usize,
    pub follow_up_delivered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VisibilityTransfer {
    pub expected_epoch: u64,
    pub hidden_rows: Vec<(usize, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InternalTurnIntent {
    pub start_index: usize,
    pub instruction_digest: String,
}

pub(crate) fn committed_internal_turn_ids(
    messages: &[StoredMessage],
    intent: &InternalTurnIntent,
    instruction: &str,
    effect_cutoff: DateTime<Utc>,
) -> Result<Option<BTreeSet<i64>>, String> {
    let digest = format!("{:x}", Sha256::digest(instruction.as_bytes()));
    if digest != intent.instruction_digest {
        return Err("internal turn instruction differs from durable intent".to_string());
    }
    let mut matching = Vec::new();
    for (index, message) in messages.iter().enumerate().skip(intent.start_index) {
        if message.role != "user" {
            continue;
        }
        let canonical =
            echo_agent::memory::restore_message(message).map_err(|error| error.to_string())?;
        let source = crate::prepared_turn::persisted_agent_input(&canonical)
            .map_err(|error| error.to_string())?;
        let matches_intent = match source {
            Some(input) => crate::state::render_agent_delivery_instruction(&input) == instruction,
            None => message.content.as_deref() == Some(instruction),
        };
        if !matches_intent {
            continue;
        }
        let created_at = DateTime::parse_from_rfc3339(&message.created_at)
            .map_err(|error| format!("internal turn message timestamp is invalid: {error}"))?;
        if created_at <= effect_cutoff {
            matching.push(index);
        }
    }
    let Some(start) = matching.first().copied() else {
        return Ok(None);
    };
    if matching.len() > 1 {
        return Err("internal turn transcript boundary is ambiguous".to_string());
    }
    let end = messages
        .iter()
        .enumerate()
        .skip(start.saturating_add(1))
        .find_map(|(index, message)| (message.role == "user").then_some(index))
        .unwrap_or(messages.len());
    let ids = messages
        .iter()
        .skip(start)
        .take(end.saturating_sub(start))
        .map(|message| {
            message
                .id
                .filter(|id| *id > 0)
                .ok_or_else(|| "committed internal message has no stable ID".to_string())
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(Some(ids))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sqlite_visibility_archive_and_empty_settlement_reopen_in_original_owner()
    -> Result<(), String> {
        use echo_agent::memory::{
            ConversationStore, EnsureConversationProjectionRequest, NewConversation,
            SqliteConversationStore,
        };

        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let database = crate::state::sqlite::open_global_database_in(root.path())
            .map_err(|error| error.to_string())?;
        let conversations = SqliteConversationStore::from_database(database.clone())
            .map_err(|error| error.to_string())?;
        let authority = conversations
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: NewConversation {
                    conversation_id: "visible-conversation".into(),
                    user_id: "test".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await
            .map_err(|error| error.to_string())?
            .authority;
        assert_eq!(authority.epoch, 1);
        assert_eq!(
            std::fs::read(database.path()).map_err(|error| error.to_string())?[..16],
            *b"SQLite format 3\0",
            "fixture must already be a valid current SQLite database"
        );
        let database_path = database.path().to_path_buf();
        let archive = ConversationArchiveStore::open(database_path.clone())?;
        archive
            .set_archived("global", "visible-conversation", true)
            .await?;
        archive
            .prepare_internal_turn(
                "global",
                "visible-conversation",
                authority.epoch,
                "empty-delivery",
                0,
                "internal instruction",
            )
            .await?;
        archive
            .settle_internal_turn(
                "global",
                "visible-conversation",
                "empty-delivery",
                BTreeSet::new(),
            )
            .await?;
        assert!(
            archive
                .internal_turn_is_settled("global", "visible-conversation", "empty-delivery")
                .await?
        );
        let archived = database
            .read_blocking(None, |connection| {
                connection
                    .query_row(
                        "SELECT archived FROM echo_agent_conversation_visibility WHERE conversation_id=?1",
                        ["visible-conversation"],
                        |row| row.get::<_, i64>(0),
                    )
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
            })
            .map_err(|error| error.to_string())?;
        assert_eq!(archived, 1);
        drop(archive);
        drop(conversations);
        drop(database);
        let reopened = ConversationArchiveStore::open(database_path)?;
        assert_eq!(
            reopened.archived_ids("global").await?,
            vec!["visible-conversation"]
        );
        assert!(
            reopened
                .internal_turn_is_settled("global", "visible-conversation", "empty-delivery")
                .await?
        );
        assert!(!root.path().join("conversation-archives.json").exists());
        Ok(())
    }

    use echo_agent::memory::{
        ConversationStore, EnsureConversationProjectionRequest, ManagedConversationDelete,
        NewConversation, SqliteConversationStore, TranscriptProjectionBatch,
    };
    use echo_agent::sqlite::SqliteDatabase;
    use std::collections::BTreeMap;

    fn row(
        conversation: &str,
        role: &str,
        content: &str,
        created_at: &str,
    ) -> Result<StoredMessage, String> {
        let message = if role == "user" {
            echo_agent::llm::types::Message::user(content.to_string())
        } else {
            echo_agent::llm::types::Message::assistant(content.to_string())
        };
        let mut result = echo_agent::memory::project_message(conversation, &message)
            .map_err(|e| e.to_string())?;
        result.created_at = created_at.to_string();
        Ok(result)
    }

    async fn scope_fixture(
        path: &std::path::Path,
        workspace: &str,
        conversations: Vec<(&str, Vec<StoredMessage>)>,
    ) -> Result<
        (
            ConversationArchiveStore,
            BTreeMap<String, Vec<StoredMessage>>,
        ),
        String,
    > {
        let database = SqliteDatabase::open_workspace(path, "visibility-tests", workspace)
            .map_err(|e| e.to_string())?;
        crate::state::sqlite::ensure_workspace_schema(&database).map_err(|e| e.to_string())?;
        let canonical =
            SqliteConversationStore::from_database(database.clone()).map_err(|e| e.to_string())?;
        let mut saved = BTreeMap::new();
        for (id, rows) in conversations {
            let acquired = canonical
                .ensure_projection_epoch(EnsureConversationProjectionRequest {
                    conversation: NewConversation {
                        conversation_id: id.into(),
                        user_id: "test".into(),
                        agent_type: None,
                        title: None,
                    },
                    expected_tombstone_epoch: None,
                })
                .await
                .map_err(|e| e.to_string())?;
            if !rows.is_empty() {
                let batch = TranscriptProjectionBatch::prepare(
                    id,
                    acquired.authority.epoch,
                    format!("fixture:{id}"),
                    0,
                    rows,
                )
                .map_err(|e| e.to_string())?;
                let applied = canonical
                    .apply_transcript_projection(batch)
                    .await
                    .map_err(|e| e.to_string())?;
                assert!(matches!(
                    applied.status,
                    echo_agent::memory::TranscriptProjectionApplyStatus::Applied
                ));
            }
            saved.insert(
                id.to_string(),
                canonical
                    .get_messages(id)
                    .await
                    .map_err(|e| e.to_string())?,
            );
        }
        Ok((ConversationArchiveStore::from_database(database)?, saved))
    }

    fn reopen(path: &std::path::Path, workspace: &str) -> Result<ConversationArchiveStore, String> {
        ConversationArchiveStore::from_database(
            SqliteDatabase::open_workspace(path, "visibility-tests", workspace)
                .map_err(|e| e.to_string())?,
        )
    }

    async fn advance_epoch(
        store: &ConversationArchiveStore,
        conversation: &str,
    ) -> Result<(), String> {
        let canonical = SqliteConversationStore::from_database(store.database().clone())
            .map_err(|e| e.to_string())?;
        canonical
            .delete_managed_conversation(
                ManagedConversationDelete::prepare(conversation, 1).map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        let acquired = canonical
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: NewConversation {
                    conversation_id: conversation.into(),
                    user_id: "test".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: Some(1),
            })
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(acquired.authority.epoch, 2);
        Ok(())
    }

    #[tokio::test]
    async fn history_page_visibility_is_scoped_read_only_and_pending_is_not_guessed()
    -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let rows = (0..9)
            .map(|_| row("conversation", "user", "visible", "2026-01-01T00:00:00Z"))
            .collect::<Result<Vec<_>, _>>()?;
        let (store, _) = scope_fixture(
            &root.path().join("workspace.sqlite"),
            "workspace",
            vec![("conversation", rows)],
        )
        .await?;
        store
            .prepare_internal_turn("workspace", "conversation", 1, "delivery", 0, "instruction")
            .await?;
        store
            .settle_internal_turn(
                "workspace",
                "conversation",
                "delivery",
                BTreeSet::from([1, 2, 9]),
            )
            .await?;
        // Distinct receipts can retain the same canonical message.
        store
            .prepare_internal_turn(
                "workspace",
                "conversation",
                1,
                "second",
                0,
                "second instruction",
            )
            .await?;
        store
            .settle_internal_turn("workspace", "conversation", "second", BTreeSet::from([2]))
            .await?;
        let before = store
            .database()
            .read(None, |c| Ok(c.total_changes()))
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(
            store
                .internal_message_ids_for_page("workspace", "conversation", Some(1), &[2, 3])
                .await?,
            BTreeSet::from([2])
        );
        let (other, _) = scope_fixture(
            &root.path().join("other.sqlite"),
            "other",
            vec![("conversation", vec![])],
        )
        .await?;
        assert!(
            other
                .internal_message_ids_for_page("other", "conversation", Some(1), &[2])
                .await?
                .is_empty()
        );
        assert!(
            store
                .internal_message_ids_for_page("other", "conversation", Some(1), &[2])
                .await
                .is_err()
        );
        assert!(
            store
                .internal_message_ids_for_page("workspace", "conversation", Some(2), &[2])
                .await
                .is_err()
        );
        assert_eq!(
            before,
            store
                .database()
                .read(None, |c| Ok(c.total_changes()))
                .await
                .map_err(|e| e.to_string())?
        );
        store
            .prepare_internal_turn(
                "workspace",
                "conversation",
                1,
                "pending",
                3,
                "pending instruction",
            )
            .await?;
        let before = store
            .database()
            .read(None, |c| Ok(c.total_changes()))
            .await
            .map_err(|e| e.to_string())?;
        assert!(
            store
                .internal_message_ids_for_page("workspace", "conversation", Some(1), &[2])
                .await
                .is_err()
        );
        assert!(
            store
                .pending_internal_turns("workspace", "conversation")
                .await?
                .contains_key("pending")
        );
        assert_eq!(
            before,
            store
                .database()
                .read(None, |c| Ok(c.total_changes()))
                .await
                .map_err(|e| e.to_string())?
        );
        assert!(!root.path().join("archive.json").exists());
        Ok(())
    }

    #[tokio::test]
    async fn archive_updates_are_workspace_scoped_and_durable() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let a = root.path().join("a.sqlite");
        let b = root.path().join("b.sqlite");
        let (store_a, _) =
            scope_fixture(&a, "workspace-a", vec![("conversation-1", vec![])]).await?;
        let (store_b, _) =
            scope_fixture(&b, "workspace-b", vec![("conversation-1", vec![])]).await?;
        store_a
            .set_archived("workspace-a", "conversation-1", true)
            .await?;
        store_b
            .set_archived("workspace-b", "conversation-1", true)
            .await?;
        assert_eq!(
            store_a.archived_ids("workspace-a").await?,
            vec!["conversation-1"]
        );
        assert_eq!(
            store_b.archived_ids("workspace-b").await?,
            vec!["conversation-1"]
        );
        let database_id = store_a.database().database_id().to_string();
        drop(store_a);
        let reopened = reopen(&a, "workspace-a")?;
        assert_eq!(reopened.database().database_id(), database_id);
        assert_eq!(
            reopened.archived_ids("workspace-a").await?,
            vec!["conversation-1"]
        );
        reopened.remove("workspace-a", "conversation-1").await?;
        assert!(reopened.archived_ids("workspace-a").await?.is_empty());
        assert_eq!(
            store_b.archived_ids("workspace-b").await?,
            vec!["conversation-1"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn internal_turn_intent_recovers_exact_rows_and_survives_child_removal()
    -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = root.path().join("visibility.sqlite");
        let instruction = "[eko_agent_message] private delivery";
        let (store, rows) = scope_fixture(
            &path,
            "workspace",
            vec![
                (
                    "primary",
                    vec![
                        row("primary", "user", instruction, "2026-01-01T00:00:00Z")?,
                        row(
                            "primary",
                            "assistant",
                            "internal reply",
                            "2026-01-01T00:00:01Z",
                        )?,
                        row("primary", "user", instruction, "2026-01-01T00:02:00Z")?,
                    ],
                ),
                (
                    "side",
                    vec![row("side", "user", "side", "2026-01-01T00:00:00Z")?],
                ),
            ],
        )
        .await?;
        store
            .prepare_internal_turn("workspace", "primary", 1, "delivery-1", 0, instruction)
            .await?;
        drop(store);
        let reopened = reopen(&path, "workspace")?;
        let intent = reopened
            .pending_internal_turns("workspace", "primary")
            .await?
            .remove("delivery-1")
            .ok_or_else(|| "durable intent missing".to_string())?;
        let cutoff = DateTime::parse_from_rfc3339("2026-01-01T00:01:00Z")
            .map_err(|e| e.to_string())?
            .with_timezone(&Utc);
        let primary = rows
            .get("primary")
            .ok_or_else(|| "primary rows missing".to_string())?;
        let ids = committed_internal_turn_ids(primary, &intent, instruction, cutoff)?
            .ok_or_else(|| "committed rows missing".to_string())?;
        assert_eq!(ids, BTreeSet::from([1, 2]));
        reopened
            .settle_internal_turn("workspace", "primary", "delivery-1", ids.clone())
            .await?;
        reopened
            .settle_internal_turn("workspace", "primary", "delivery-1", ids)
            .await?;
        assert!(
            reopened
                .settle_internal_turn("workspace", "primary", "delivery-1", BTreeSet::from([1]))
                .await
                .is_err()
        );
        reopened
            .prepare_internal_turn("workspace", "side", 1, "delivery-2", 0, instruction)
            .await?;
        reopened
            .settle_internal_turn("workspace", "side", "delivery-2", BTreeSet::from([4]))
            .await?;
        reopened.remove("workspace", "side").await?;
        drop(reopened);
        let restarted = reopen(&path, "workspace")?;
        assert_eq!(
            restarted
                .internal_message_ids("workspace", "primary")
                .await?,
            BTreeSet::from([1, 2])
        );
        assert!(
            restarted
                .internal_message_ids("workspace", "side")
                .await?
                .is_empty()
        );
        advance_epoch(&restarted, "primary").await?;
        restarted
            .ensure_internal_epoch("workspace", "primary", Some(2))
            .await?;
        assert!(
            restarted
                .internal_message_ids("workspace", "primary")
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn corrupt_visibility_file_fails_closed() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = root.path().join("visibility.sqlite");
        std::fs::write(&path, b"not json").map_err(|e| e.to_string())?;
        assert!(ConversationArchiveStore::open(&path).is_err());
        assert_eq!(std::fs::read(path).map_err(|e| e.to_string())?, b"not json");
        Ok(())
    }

    #[tokio::test]
    async fn settlement_write_failure_reopens_with_pending_intent() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = root.path().join("visibility.sqlite");
        let (store, _) = scope_fixture(
            &path,
            "workspace",
            vec![(
                "primary",
                vec![
                    row("primary", "user", "one", "2026-01-01T00:00:00Z")?,
                    row("primary", "assistant", "two", "2026-01-01T00:00:01Z")?,
                ],
            )],
        )
        .await?;
        store
            .prepare_internal_turn("workspace", "primary", 1, "delivery-1", 0, "instruction")
            .await?;
        store.fail_next_persist_for_test();
        assert!(
            store
                .settle_internal_turn("workspace", "primary", "delivery-1", BTreeSet::from([1, 2]))
                .await
                .is_err()
        );
        assert!(
            store
                .internal_message_ids("workspace", "primary")
                .await?
                .is_empty()
        );
        drop(store);
        let reopened = reopen(&path, "workspace")?;
        assert!(
            reopened
                .pending_internal_turns("workspace", "primary")
                .await?
                .contains_key("delivery-1")
        );
        reopened
            .settle_internal_turn("workspace", "primary", "delivery-1", BTreeSet::from([1, 2]))
            .await?;
        assert_eq!(
            reopened
                .internal_message_ids("workspace", "primary")
                .await?,
            BTreeSet::from([1, 2])
        );
        Ok(())
    }

    #[tokio::test]
    async fn handoff_transfer_recovers_new_ids_only_after_exact_import_epoch() -> Result<(), String>
    {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = root.path().join("visibility.sqlite");
        let noise = (0..9)
            .map(|_| row("noise", "user", "other", "2026-01-01T00:00:00Z"))
            .collect::<Result<Vec<_>, _>>()?;
        let (store, _) = scope_fixture(
            &path,
            "target-workspace",
            vec![("noise", noise), ("conversation", vec![])],
        )
        .await?;
        let source = row("source", "user", "internal turn", "2026-01-01T00:00:00Z")?;
        let digest = echo_agent::memory::transcript_projection_message_digest(&source)
            .map_err(|e| e.to_string())?;
        store
            .prepare_visibility_transfer(
                "target-workspace",
                "conversation",
                VisibilityTransfer {
                    expected_epoch: 2,
                    hidden_rows: vec![(0, digest)],
                },
            )
            .await?;
        drop(store);
        let reopened = reopen(&path, "target-workspace")?;
        assert!(
            reopened
                .ensure_internal_epoch("target-workspace", "conversation", Some(1))
                .await
                .is_err()
        );
        advance_epoch(&reopened, "conversation").await?;
        let canonical = SqliteConversationStore::from_database(reopened.database().clone())
            .map_err(|e| e.to_string())?;
        let target = row(
            "conversation",
            "user",
            "internal turn",
            "2026-01-01T00:00:00Z",
        )?;
        canonical
            .apply_transcript_projection(
                TranscriptProjectionBatch::prepare(
                    "conversation",
                    2,
                    "target-import",
                    0,
                    vec![target],
                )
                .map_err(|e| e.to_string())?,
            )
            .await
            .map_err(|e| e.to_string())?;
        let rows = canonical
            .get_messages("conversation")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(rows[0].id, Some(10));
        reopened
            .ensure_internal_epoch("target-workspace", "conversation", Some(2))
            .await?;
        reopened
            .settle_visibility_transfer("target-workspace", "conversation", 2, &rows)
            .await?;
        assert_eq!(
            reopened
                .internal_message_ids("target-workspace", "conversation")
                .await?,
            BTreeSet::from([10])
        );
        assert!(
            reopened
                .pending_visibility_transfer("target-workspace", "conversation")
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn visibility_content_corruption_is_rejected() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let (store, _) = scope_fixture(
            &root.path().join("visibility.sqlite"),
            "workspace",
            vec![("conversation", vec![])],
        )
        .await?;
        store
            .prepare_visibility_transfer(
                "workspace",
                "conversation",
                VisibilityTransfer {
                    expected_epoch: 1,
                    hidden_rows: vec![],
                },
            )
            .await?;
        store.database().transaction(None,|connection| {connection.execute("UPDATE echo_agent_content_blob SET payload=CAST(REPLACE(CAST(payload AS TEXT),'1','2') AS BLOB) WHERE content_id=(SELECT transfer_content_id FROM echo_agent_conversation_visibility WHERE conversation_id='conversation')",[]).map_err(|e|echo_agent::error::ReactError::Other(e.to_string()))?;Ok(())}).await.map_err(|e|e.to_string())?;
        assert!(
            store
                .pending_visibility_transfer("workspace", "conversation")
                .await
                .is_err()
        );
        Ok(())
    }
}
