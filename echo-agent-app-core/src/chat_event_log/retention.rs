// Maintenance of the chat business tables: retention pruning, scope removal and
// deletion. Range reads stay in `chat_event_store.rs`; writes stay in
// `journal.rs` / `chat_event_store.rs`. This file is `include!`d into the
// `chat_event_log` module so existing callers keep the same inherent methods.
//
// Invariants:
// - Retention only prunes `chat_change` and `chat_usage`. `chat_control`
//   (including derived witnesses and the scope generation), `chat_publication`
//   and `chat_turn` are removed only by whole-conversation deletion.
// - A prune computes its boundary and floor inside the same `BEGIN IMMEDIATE`
//   transaction that performs the deletes; the caller never re-reads the floor
//   in a later transaction.

use echo_agent::sqlite::rusqlite::OptionalExtension as _;

impl ChatEventLog {
    pub fn remove_conversation(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<(), ChatEventLogError> {
        if workspace_id.trim().is_empty() || conversation_id.trim().is_empty() {
            return Err(ChatEventLogError::InvalidIdentity(
                "workspace_id and conversation_id must not be empty".to_string(),
            ));
        }
        let selected_stream_id = stream_id(workspace_id, Some(conversation_id), conversation_id)?;
        let write_gate = self.conversation_write_gate(&selected_stream_id)?;
        let _write = write_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.forget_stream(&selected_stream_id);
        self.store
            .get()?
            .delete_conversation(workspace_id, conversation_id)?;
        Ok(())
    }

    pub fn remove_workspace(&self, workspace_id: &str) -> Result<(), ChatEventLogError> {
        if workspace_id.trim().is_empty() {
            return Err(ChatEventLogError::InvalidIdentity(
                "workspace_id must not be empty".to_string(),
            ));
        }
        self.store.get()?.delete_workspace(workspace_id)?;
        let mut access = self
            .stream_access
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        access.clear();
        drop(access);
        let cached_streams = self
            .streams
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect::<Vec<_>>();
        for cached in cached_streams {
            *lock_cached_stream(&cached) = None;
        }
        self.streams.clear();
        Ok(())
    }

    /// Table retention: bound the retained change and usage rows per conversation.
    ///
    /// The derived native-history anchors are materialised for the current head
    /// *before* any change row is deleted. A conversation whose history was never
    /// read therefore still has a current `chat_control` checkpoint when the
    /// oldest rows go away, so a later cold read serves the bounded retained
    /// prefix instead of reporting an unexplained `NativeHistoryGap`. If the
    /// checkpoint cannot be written, nothing is pruned: rows may not be dropped
    /// without the derived coverage that explains the gap.
    fn maintain_retention(&self, authority: &mut StreamAuthority, stream_id: &str) {
        let Ok(store) = self.store.get() else {
            return;
        };
        let head = authority.journal.last_sequence();
        let floor = authority.journal.retained_floor();
        let retained_rows = head.saturating_sub(floor).saturating_add(1);
        let budget = u64::try_from(self.retention.retained_change_rows()).unwrap_or(u64::MAX);
        if retained_rows <= budget {
            return;
        }
        // A live channel reader pins the prefix it has not consumed yet: pruning
        // (and the derived checkpoint that explains the gap) waits until every
        // reader is past the boundary that would be deleted.
        #[cfg(any(feature = "channels", test))]
        {
            let next_floor = head.saturating_sub(budget).saturating_add(1);
            let earliest_reader = authority
                .channel_readers
                .earliest()
                .map(|after| after.saturating_add(1));
            if earliest_reader.is_some_and(|pinned| pinned < next_floor) {
                return;
            }
        }
        if let Err(error) = advance_native_publication_projection_with_coverage(authority, head) {
            tracing::warn!(
                %error,
                %stream_id,
                "chat native publication anchor could not be written; keeping change rows"
            );
            return;
        }
        match store.prune_conversation_retention(
            &authority.workspace_id,
            &authority.conversation_id,
            self.retention.retained_change_rows(),
            self.retention.retained_usage_rows(),
        ) {
            Ok(prune) => {
                if let Some(floor) = prune.retained_floor {
                    authority.journal.set_retained_floor(floor);
                    authority.pins.discard_before(floor);
                }
            }
            Err(error) => {
                tracing::warn!(%error, %stream_id, "chat retention prune failed");
            }
        }
    }
}

fn validate_retention(retention: ChatEventRetention) -> Result<(), ChatEventLogError> {
    if retention.segment_rollover_bytes == 0
        || retention.max_segments == 0
        || retention.max_replay_events == 0
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "retention limits must be positive".to_string(),
        ));
    }
    Ok(())
}

impl ChatEventStore {
    /// Bound the retained change log of one conversation to its newest rows.
    ///
    /// This replaces the segment/byte retention of the file journal: the old
    /// policy kept `max_segments` segments of `segment_rollover_bytes`; the table
    /// policy keeps the newest `max_rows` changes (see
    /// [`ChatEventRetention::retained_change_rows`]). Pruning is a bounded
    /// deletion by position, never a whole-table rewrite.
    #[cfg(test)]
    pub(crate) fn retain_recent_changes(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        max_rows: usize,
    ) -> Result<usize, ChatEventLogError> {
        if max_rows == 0 {
            return Err(ChatEventLogError::InvalidIdentity(
                "chat change retention must keep at least one row".to_string(),
            ));
        }
        let keep_from = read_business(&self.database, |connection| {
            let total: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_chat_change
                     WHERE workspace_id = ?1 AND conversation_id = ?2",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                    |row| row.get(0),
                )
                .map_err(|error| storage_error("count chat changes", error))?;
            let max_rows = i64::try_from(max_rows).unwrap_or(i64::MAX);
            if total <= max_rows {
                return Ok(None);
            }
            let offset = total - max_rows;
            let mut statement = connection
                .prepare(
                    "SELECT position FROM echo_agent_chat_change
                     WHERE workspace_id = ?1 AND conversation_id = ?2
                     ORDER BY position ASC LIMIT 1 OFFSET ?3",
                )
                .map_err(|error| storage_error("prepare change floor read", error))?;
            let mut rows = statement
                .query(echo_agent::sqlite::rusqlite::params![
                    workspace_id,
                    conversation_id,
                    offset
                ])
                .map_err(|error| storage_error("query change floor", error))?;
            match rows
                .next()
                .map_err(|error| storage_error("read change floor row", error))?
            {
                Some(row) => {
                    let bytes: Vec<u8> = row
                        .get(0)
                        .map_err(|error| storage_error("read change floor", error))?;
                    Ok(Some(decode_sequence_bytes(&bytes)?))
                }
                None => Ok(None),
            }
        })?;
        let Some(keep_from) = keep_from else {
            return Ok(0);
        };
        write_business(&self.database, |transaction| {
            let deleted = transaction
                .execute(
                    "DELETE FROM echo_agent_chat_change
                     WHERE workspace_id = ?1 AND conversation_id = ?2 AND position < ?3",
                    echo_agent::sqlite::rusqlite::params![
                        workspace_id,
                        conversation_id,
                        echo_agent::sqlite::encode_sequence(keep_from).to_vec(),
                    ],
                )
                .map_err(|error| storage_error("prune chat changes", error))?;
            Ok(deleted)
        })
    }

    /// Delete every current row of one conversation in a single transaction.
    ///
    /// Order is forced by the foreign keys: usage and publication reference the
    /// turn, controls reference the turn, and changes stand alone. Content blobs
    /// are shared and reference-counted, so they are left to the owning garbage
    /// collection pass.
    pub(crate) fn delete_conversation(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<usize, ChatEventLogError> {
        write_business(&self.database, |transaction| {
            let mut deleted = 0_usize;
            if self
                .database
                .uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT)
            {
                deleted += transaction
                    .execute(
                        "DELETE FROM echo_agent_im_output
                         WHERE workspace_id = ?1 AND conversation_id = ?2",
                        echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                    )
                    .map_err(|error| storage_error("delete conversation IM output", error))?;
            }
            deleted += transaction
                .execute(
                    "DELETE FROM echo_agent_chat_usage WHERE turn_id IN (
                         SELECT turn_id FROM echo_agent_chat_turn
                         WHERE workspace_id = ?1 AND conversation_id = ?2)",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                )
                .map_err(|error| storage_error("delete chat usage", error))?;
            deleted += transaction
                .execute(
                    "DELETE FROM echo_agent_chat_publication
                     WHERE workspace_id = ?1 AND conversation_id = ?2",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                )
                .map_err(|error| storage_error("delete chat publication", error))?;
            deleted += transaction
                .execute(
                    "DELETE FROM echo_agent_chat_control
                     WHERE workspace_id = ?1 AND conversation_id = ?2",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                )
                .map_err(|error| storage_error("delete chat control", error))?;
            deleted += transaction
                .execute(
                    "DELETE FROM echo_agent_chat_change
                     WHERE workspace_id = ?1 AND conversation_id = ?2",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                )
                .map_err(|error| storage_error("delete chat change", error))?;
            deleted += transaction
                .execute(
                    "DELETE FROM echo_agent_chat_turn
                     WHERE workspace_id = ?1 AND conversation_id = ?2",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                )
                .map_err(|error| storage_error("delete chat turn", error))?;
            Ok(deleted)
        })
    }

    /// Delete every current row of one workspace in a single transaction.
    pub(crate) fn delete_workspace(&self, workspace_id: &str) -> Result<usize, ChatEventLogError> {
        write_business(&self.database, |transaction| {
            let mut deleted = 0_usize;
            if self
                .database
                .uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT)
            {
                deleted += transaction
                    .execute(
                        "DELETE FROM echo_agent_im_output WHERE workspace_id = ?1",
                        [workspace_id],
                    )
                    .map_err(|error| storage_error("delete workspace IM output", error))?;
            }
            deleted += transaction
                .execute(
                    "DELETE FROM echo_agent_chat_usage WHERE turn_id IN (
                         SELECT turn_id FROM echo_agent_chat_turn WHERE workspace_id = ?1)",
                    echo_agent::sqlite::rusqlite::params![workspace_id],
                )
                .map_err(|error| storage_error("delete chat usage", error))?;
            for statement in [
                "DELETE FROM echo_agent_chat_publication WHERE workspace_id = ?1",
                "DELETE FROM echo_agent_chat_control WHERE workspace_id = ?1",
                "DELETE FROM echo_agent_chat_change WHERE workspace_id = ?1",
                "DELETE FROM echo_agent_chat_turn WHERE workspace_id = ?1",
            ] {
                deleted += transaction
                    .execute(
                        statement,
                        echo_agent::sqlite::rusqlite::params![workspace_id],
                    )
                    .map_err(|error| storage_error("delete chat workspace rows", error))?;
            }
            Ok(deleted)
        })
    }

    /// Retained usage rows of one conversation, oldest turn first.
    ///
    /// The join is against the current turn rows, so a usage fact whose turn was
    /// deleted with its conversation cannot be served as a live total.
    pub(crate) fn usage_rows_for_conversation(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<Vec<(String, ChatUsageSnapshot)>, ChatEventLogError> {
        let turn_ids = self.turn_ids_for_conversation(workspace_id, conversation_id)?;
        let mut rows = Vec::new();
        for turn_id in turn_ids {
            for usage in self.usage_for_turn(&turn_id)? {
                rows.push((turn_id.clone(), usage));
            }
        }
        Ok(rows)
    }
}

/// Result of one retention maintenance transaction for one conversation.
/// The counts are returned for diagnostics and tests; maintenance itself only
/// needs `retained_floor` to refresh the retained-pin boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct ChatRetentionPrune {
    pub deleted_changes: usize,
    pub deleted_usage: usize,
    pub retained_changes: usize,
    pub retained_usage: usize,
    /// `MIN(position)` after pruning, read in the same transaction.
    /// `None` when no change row remains for the conversation.
    pub retained_floor: Option<u64>,
}

impl ChatEventStore {
    /// Bound the retained change and usage rows of one conversation in a
    /// single `BEGIN IMMEDIATE` transaction.
    ///
    /// The boundary (`OFFSET total - max_rows`), both deletes and the resulting
    /// floor are computed and read under the same transaction. The caller can
    /// therefore publish the returned floor without a follow-up read, and a
    /// failed write never leaves only one of the two tables pruned.
    pub(crate) fn prune_conversation_retention(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        max_change_rows: usize,
        max_usage_rows: usize,
    ) -> Result<ChatRetentionPrune, ChatEventLogError> {
        if max_change_rows == 0 {
            return Err(ChatEventLogError::InvalidIdentity(
                "chat change retention must keep at least one row".to_string(),
            ));
        }
        write_business(&self.database, |transaction| {
            let change_total: i64 = transaction
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_chat_change
                     WHERE workspace_id = ?1 AND conversation_id = ?2",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                    |row| row.get(0),
                )
                .map_err(|error| storage_error("count chat changes", error))?;
            let keep = i64::try_from(max_change_rows).unwrap_or(i64::MAX);
            let mut deleted_changes = 0_usize;
            if change_total > keep {
                let offset = change_total - keep;
                let boundary: Option<Vec<u8>> = transaction
                    .query_row(
                        "SELECT position FROM echo_agent_chat_change
                         WHERE workspace_id = ?1 AND conversation_id = ?2
                         ORDER BY position ASC LIMIT 1 OFFSET ?3",
                        echo_agent::sqlite::rusqlite::params![
                            workspace_id,
                            conversation_id,
                            offset
                        ],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|error| storage_error("read chat change prune boundary", error))?;
                if let Some(bytes) = boundary {
                    let keep_from = decode_sequence_bytes(&bytes)?;
                    deleted_changes = transaction
                        .execute(
                            "DELETE FROM echo_agent_chat_change
                             WHERE workspace_id = ?1 AND conversation_id = ?2 AND position < ?3",
                            echo_agent::sqlite::rusqlite::params![
                                workspace_id,
                                conversation_id,
                                echo_agent::sqlite::encode_sequence(keep_from).to_vec(),
                            ],
                        )
                        .map_err(|error| storage_error("prune chat changes", error))?;
                }
            }

            let usage_total: i64 = transaction
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_chat_usage WHERE turn_id IN (
                         SELECT turn_id FROM echo_agent_chat_turn
                         WHERE workspace_id = ?1 AND conversation_id = ?2)",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                    |row| row.get(0),
                )
                .map_err(|error| storage_error("count chat usage", error))?;
            let mut deleted_usage = 0_usize;
            if max_usage_rows > 0 {
                let keep_usage = i64::try_from(max_usage_rows).unwrap_or(i64::MAX);
                if usage_total > keep_usage {
                    deleted_usage = transaction
                        .execute(
                            "DELETE FROM echo_agent_chat_usage WHERE rowid IN (
                                 SELECT rowid FROM echo_agent_chat_usage WHERE turn_id IN (
                                     SELECT turn_id FROM echo_agent_chat_turn
                                     WHERE workspace_id = ?1 AND conversation_id = ?2)
                                 ORDER BY rowid ASC LIMIT ?3)",
                            echo_agent::sqlite::rusqlite::params![
                                workspace_id,
                                conversation_id,
                                usage_total - keep_usage
                            ],
                        )
                        .map_err(|error| storage_error("prune chat usage", error))?;
                }
            }

            let retained_changes: i64 = transaction
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_chat_change
                     WHERE workspace_id = ?1 AND conversation_id = ?2",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                    |row| row.get(0),
                )
                .map_err(|error| storage_error("count retained chat changes", error))?;
            let retained_usage: i64 = transaction
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_chat_usage WHERE turn_id IN (
                         SELECT turn_id FROM echo_agent_chat_turn
                         WHERE workspace_id = ?1 AND conversation_id = ?2)",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                    |row| row.get(0),
                )
                .map_err(|error| storage_error("count retained chat usage", error))?;
            let floor_bytes: Option<Vec<u8>> = transaction
                .query_row(
                    "SELECT position FROM echo_agent_chat_change
                     WHERE workspace_id = ?1 AND conversation_id = ?2
                     ORDER BY position ASC LIMIT 1",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| storage_error("read retained chat change floor", error))?;
            let retained_floor = floor_bytes
                .as_deref()
                .map(decode_sequence_bytes)
                .transpose()?;
            Ok(ChatRetentionPrune {
                deleted_changes,
                deleted_usage,
                retained_changes: usize::try_from(retained_changes).unwrap_or(usize::MAX),
                retained_usage: usize::try_from(retained_usage).unwrap_or(usize::MAX),
                retained_floor,
            })
        })
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;

    const WORKSPACE: &str = "retention-workspace";
    const CONVERSATION: &str = "retention-conversation";
    const TURN: &str = "retention-turn";

    fn append_status(log: &ChatEventLog) -> Result<(), String> {
        log.append(
            WORKSPACE,
            Some(CONVERSATION),
            TURN,
            ChatDriverEvent::TurnStatus {
                status: "running".to_string(),
            },
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn append_usage(
        log: &ChatEventLog,
        sequence: u64,
        call: &str,
        attempt: &str,
    ) -> Result<(), String> {
        use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity};
        let payload = AgentEvent::LlmUsage {
            model: "fixture-model".into(),
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
            cached_prompt_tokens: 0,
            cache_creation_prompt_tokens: 0,
            usage_reported: true,
            observation: Some(echo_agent::agent::ModelCallObservation {
                call_id: call.into(),
                attempt_id: attempt.into(),
                outcome: echo_agent::agent::ModelCallOutcome::Completed,
                request_duration_ms: 1200,
                first_output_ms: Some(400),
                last_output_ms: Some(1200),
                output_samples: 2,
                timing_comparable: true,
            }),
        };
        let identity = EventIdentity::for_chat(Some(CONVERSATION.to_string()), TURN, TURN, None)
            .and_then(|identity| identity.with_execution_id("retention-execution"))
            .map_err(|error| error.to_string())?;
        let envelope = EventEnvelope::new(&identity, sequence, None, payload)
            .map_err(|error| error.to_string())?;
        log.append(
            WORKSPACE,
            Some(CONVERSATION),
            TURN,
            ChatDriverEvent::Agent(Box::new(envelope)),
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn table_count(store: &ChatEventStore, table: &str) -> Result<usize, String> {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        read_business(store.database(), |connection| {
            connection
                .query_row(&sql, [], |row| row.get::<_, i64>(0))
                .map_err(|error| storage_error("count retention test table", error))
        })
        .map(|count| usize::try_from(count).unwrap_or(0))
        .map_err(|error| error.to_string())
    }

    fn usage_row_count(store: &ChatEventStore) -> Result<usize, String> {
        table_count(store, "echo_agent_chat_usage")
    }

    #[test]
    fn prune_conversation_retention_is_one_transaction_and_returns_floor() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for _ in 0..8 {
            append_status(&log)?;
        }
        let store = log.store.get().map_err(|error| error.to_string())?;
        let before_generation = store
            .current_generation(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?;
        let before_head = store
            .latest_change_position(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?;
        assert_eq!(before_head, 8);

        let prune = store
            .prune_conversation_retention(WORKSPACE, CONVERSATION, 3, 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(prune.deleted_changes, 5);
        assert_eq!(prune.retained_changes, 3);
        assert_eq!(prune.retained_floor, Some(6));
        assert_eq!(prune.deleted_usage, 0);

        // Pruning neither advances the authoritative head nor rotates generation.
        assert_eq!(
            store
                .latest_change_position(WORKSPACE, CONVERSATION)
                .map_err(|error| error.to_string())?,
            before_head
        );
        assert_eq!(
            store
                .current_generation(WORKSPACE, CONVERSATION)
                .map_err(|error| error.to_string())?,
            before_generation
        );
        let events = store
            .read_changes(WORKSPACE, CONVERSATION, 0, 100)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![6, 7, 8]
        );

        // A second prune sees the truthful floor from the table, not a cached count.
        let again = store
            .prune_conversation_retention(WORKSPACE, CONVERSATION, 3, 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(again.deleted_changes, 0);
        assert_eq!(again.retained_changes, 3);
        assert_eq!(again.retained_floor, Some(6));
        Ok(())
    }

    #[test]
    fn retention_prune_failure_rolls_back_changes_and_usage_together() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for _ in 0..6 {
            append_status(&log)?;
        }
        for index in 1..=4_u64 {
            append_usage(
                &log,
                index,
                &format!("retention-call-{index}"),
                &format!("retention-attempt-{index}"),
            )?;
        }
        let store = log.store.get().map_err(|error| error.to_string())?;
        let before_sequences = store
            .read_changes(WORKSPACE, CONVERSATION, 0, 100)
            .map_err(|error| error.to_string())?
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>();
        let usage_before = usage_row_count(store)?;
        assert!(usage_before > 0, "fixture must write usage rows");

        let database = store.database().clone();
        database
            .transaction_blocking(None, |transaction| {
                transaction
                    .execute_batch(
                        "CREATE TRIGGER reject_chat_usage_prune BEFORE DELETE ON echo_agent_chat_usage
                         BEGIN SELECT RAISE(ABORT, 'usage prune rejected'); END;",
                    )
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                Ok(())
            })
            .map_err(|error| error.to_string())?;

        // The change delete runs first inside the transaction; the usage delete
        // aborts it. Nothing may remain partially pruned.
        assert!(
            store
                .prune_conversation_retention(WORKSPACE, CONVERSATION, 2, 1)
                .is_err(),
            "the aborted usage delete must fail the whole prune"
        );
        let after_failure = store
            .read_changes(WORKSPACE, CONVERSATION, 0, 100)
            .map_err(|error| error.to_string())?
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>();
        assert_eq!(after_failure, before_sequences);
        assert_eq!(usage_row_count(store)?, usage_before);
        assert_eq!(
            store
                .latest_change_position(WORKSPACE, CONVERSATION)
                .map_err(|error| error.to_string())?,
            before_sequences.len() as u64
        );

        database
            .transaction_blocking(None, |transaction| {
                transaction
                    .execute_batch("DROP TRIGGER reject_chat_usage_prune")
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                Ok(())
            })
            .map_err(|error| error.to_string())?;

        let prune = store
            .prune_conversation_retention(WORKSPACE, CONVERSATION, 3, 1)
            .map_err(|error| error.to_string())?;
        assert_eq!(prune.retained_changes, 3);
        assert_eq!(prune.deleted_changes, before_sequences.len() - 3);
        assert_eq!(prune.retained_usage, 1);
        assert_eq!(prune.deleted_usage, usage_before - 1);
        assert_eq!(
            prune.retained_floor,
            Some(before_sequences[before_sequences.len() - 3])
        );
        Ok(())
    }

    #[test]
    fn retention_prune_keeps_publication_control_and_turn_rows() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for _ in 0..6 {
            append_status(&log)?;
        }
        let store = log.store.get().map_err(|error| error.to_string())?;
        let tables = [
            "echo_agent_chat_publication",
            "echo_agent_chat_control",
            "echo_agent_chat_turn",
        ];
        let before = tables
            .iter()
            .map(|table| table_count(store, table))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(
            before.iter().all(|count| *count > 0),
            "fixture must hold publication/control/turn rows: {before:?}"
        );
        store
            .prune_conversation_retention(WORKSPACE, CONVERSATION, 2, 0)
            .map_err(|error| error.to_string())?;
        let after = tables
            .iter()
            .map(|table| table_count(store, table))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            after, before,
            "retention only prunes chat_change/chat_usage; publication, control and turn stay"
        );
        assert!(
            store
                .publication(WORKSPACE, CONVERSATION, "coverage")
                .map_err(|error| error.to_string())?
                .is_some(),
            "the coverage position authority must survive retention"
        );
        Ok(())
    }
}
