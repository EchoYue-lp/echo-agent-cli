//! Focused tests for the SQLite chat business-table authority.
//!
//! These tests exercise the real tables on a real `SqliteDatabase` (in-memory
//! and file-backed) rather than a mock, and they cover the five behaviours the
//! vertical slice must guarantee:
//!
//! (a) current state is restored from the tables after a real reopen, without
//!     replaying an event history;
//! (b) publication `None` / explicit empty / non-empty round-trip distinctly;
//! (c) revision compare-and-swap rejects a late writer;
//! (d) `chat_change` reads are bounded by position and identity is stable;
//! (e) usage is committed in the same transaction as its change.

use super::*;
#[cfg(test)]
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};
#[cfg(test)]
use serde_json::json;

#[cfg(test)]
mod existing_chat_constructor_tests {
    use super::*;

    fn schema(database: &SqliteDatabase) -> anyhow::Result<Vec<(String, String)>> {
        Ok(read_business(database, |connection| {
            let mut query = connection
                .prepare("SELECT name,COALESCE(sql,'') FROM sqlite_schema ORDER BY type,name")
                .map_err(|error| storage_error("inspect strict-existing fixture schema", error))?;
            query
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(|error| storage_error("query strict-existing fixture schema", error))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| storage_error("read strict-existing fixture schema", error))
        })?)
    }

    fn checkpoint(database: &SqliteDatabase) -> anyhow::Result<()> {
        database.read_blocking(None, |connection| {
            connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        Ok(())
    }

    fn bytes(path: &std::path::Path) -> anyhow::Result<Vec<(String, u64, String)>> {
        let mut values = Vec::new();
        for candidate in [
            path.to_path_buf(),
            PathBuf::from(format!("{}-wal", path.display())),
        ] {
            match std::fs::read(&candidate) {
                Ok(body) => values.push((
                    candidate.to_string_lossy().into_owned(),
                    u64::try_from(body.len())?,
                    format!("{:x}", Sha256::digest(&body)),
                )),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(values)
    }

    fn fixture() -> anyhow::Result<(tempfile::TempDir, PathBuf, SqliteDatabase)> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("state.sqlite");
        let database =
            SqliteDatabase::open_workspace_core(&path, "existing-chat-generation", WORKSPACE)?;
        drop(ChatEventLog::from_database(database.clone())?);
        Ok((directory, path, database))
    }

    #[tokio::test]
    async fn existing_chat_constructor_reads_legitimate_current_input_without_schema_or_scope_writes()
    -> anyhow::Result<()> {
        let (_directory, path, database) = fixture()?;
        let initialized = Arc::new(ChatEventLog::from_database(database.clone())?);
        let address = ConversationInputAddress {
            workspace_id: WORKSPACE.into(),
            conversation_id: CONVERSATION.into(),
        };
        let original = initialized
            .submit_conversation_input(
                address.clone(),
                "original-input".into(),
                ConversationInputPayload::new("原输入，不重建历史".into(), Vec::new())?,
            )
            .await?;
        let original = initialized
            .cancel_conversation_input(original.identity)
            .await?;
        checkpoint(&database)?;
        let before_schema = schema(&database)?;
        let before_bytes = bytes(&path)?;
        let log = Arc::new(ChatEventLog::from_existing_database(database.clone())?);
        assert!(log.sqlite_database()?.same_owner(&database));
        assert!(log.streams.is_empty());
        let restored = log
            .channel_input_by_id(&address, "original-input")
            .await?
            .expect("existing original current input");
        assert_eq!(restored.receipt.identity, original.identity);
        assert_eq!(restored.receipt.phase, ConversationInputPhase::Cancelled);
        assert_eq!(restored.receipt.queue_revision, original.queue_revision);
        let absent = ConversationInputAddress {
            workspace_id: WORKSPACE.into(),
            conversation_id: "never-created".into(),
        };
        assert!(
            log.channel_input_by_id(&absent, "never-admitted")
                .await?
                .is_none()
        );
        assert!(!log.store.get()?.scope_exists(WORKSPACE, "never-created")?);
        assert!(
            log.streams.is_empty(),
            "existing constructor/current reads must not recover or materialise cached authority"
        );
        assert_eq!(schema(&database)?, before_schema);
        assert_eq!(
            bytes(&path)?,
            before_bytes,
            "read-only existing admission must not rewrite DB or WAL bytes"
        );
        Ok(())
    }

    #[test]
    fn existing_chat_constructor_rejects_missing_or_reshaped_domain_schema_without_repair()
    -> anyhow::Result<()> {
        let mut mutations = [
            "DROP TABLE echo_product_chat_control",
            "DROP TABLE echo_product_notification_attempt; DROP TABLE echo_product_notification_obligation",
            "DROP TABLE echo_product_notification_attempt",
            "ALTER TABLE echo_product_chat_control RENAME COLUMN payload_content_id TO incompatible_payload",
            "ALTER TABLE echo_product_notification_obligation RENAME COLUMN target_key TO incompatible_target",
            "DROP INDEX idx_chat_control_active_scope",
            "DROP INDEX idx_delivery_target",
            "DROP INDEX idx_chat_control_pending; CREATE INDEX idx_chat_control_pending ON echo_product_chat_control(control_kind)",
        ].into_iter().map(str::to_string).collect::<Vec<_>>();
        // Same current field names do not qualify when a semantic CHECK was
        // altered. SQLite typeof returns 'blob', so literal case matters here.
        mutations.push(format!(
            "DROP TABLE echo_product_chat_control; {}",
            CHAT_EVENT_DDL.replace(
                "CHECK (typeof(revision) = 'blob' AND length(revision) = 8)",
                "CHECK (typeof(revision) = 'BLOB' AND length(revision) = 8)"
            )
        ));
        for mutation in mutations {
            let (_directory, path, database) = fixture()?;
            // Cache a valid original log first: an existing physical owner is
            // not evidence that its mutable domain catalog is still complete.
            let cached = ChatEventLog::from_existing_database(database.clone())?;
            assert!(cached.sqlite_database()?.same_owner(&database));
            write_business(&database, |connection| {
                connection
                    .execute_batch(&mutation)
                    .map_err(|error| storage_error("mutate strict-existing domain fixture", error))
            })?;
            checkpoint(&database)?;
            let before_schema = schema(&database)?;
            let before_bytes = bytes(&path)?;
            let result = ChatEventLog::from_existing_database(database.clone());
            assert!(
                result.is_err(),
                "missing/current shape corruption must reject, never repair: {mutation}"
            );
            assert_eq!(
                schema(&database)?,
                before_schema,
                "rejected constructor cannot replace authoritative schema: {mutation}"
            );
            assert_eq!(
                bytes(&path)?,
                before_bytes,
                "rejected constructor cannot rewrite original bytes: {mutation}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
const WORKSPACE: &str = "chat-workspace";
#[cfg(test)]
const CONVERSATION: &str = "chat-conversation";
#[cfg(test)]
const EPOCH: u64 = 3;

#[cfg(test)]
fn scope() -> ChatEventScope {
    ChatEventScope::new(WORKSPACE, CONVERSATION, EPOCH)
}

/// Test-only SQL view of the chat business rows.
///
/// The removed file journal exposed segment/directory helpers to observe and
/// perturb its durable state. The current authority is `echo_product_chat_*`,
/// so tests inspect and corrupt exactly the same durable state through SQL
/// instead of through a file that no longer exists.
pub(super) fn chat_database(
    log: &ChatEventLog,
) -> Result<echo_agent::sqlite::SqliteDatabase, String> {
    let store = log.store.get().map_err(|error| error.to_string())?;
    Ok(store.database().clone())
}

#[cfg(test)]
pub(super) fn change_row_count(
    log: &ChatEventLog,
    workspace_id: &str,
    conversation_id: &str,
) -> Result<usize, String> {
    let database = chat_database(log)?;
    read_business(&database, |connection| {
        connection
            .query_row(
                "SELECT COUNT(*) FROM echo_product_chat_change
                 WHERE workspace_id = ?1 AND conversation_id = ?2",
                echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| ChatEventLogError::Storage(error.to_string()))
    })
    .map(|count| usize::try_from(count).unwrap_or(0))
    .map_err(|error| error.to_string())
}

fn original_anchor_key(name: &str) -> bool {
    [
        "block-",
        "scope-",
        "final-",
        "terminal-",
        "product-",
        "tool-request-v1-",
        "usage-",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}
/// Drop one current control row (the table replacement for deleting a
/// checkpoint/anchor file).
pub(super) fn delete_control_row(
    log: &ChatEventLog,
    workspace_id: &str,
    conversation_id: &str,
    control_id: &str,
) -> Result<(), String> {
    let database = chat_database(log)?;
    write_business(&database, |transaction| {
        if control_id.starts_with("presentation-"){
            transaction.execute("DELETE FROM echo_product_chat_control WHERE workspace_id=?1 AND conversation_id=?2 AND control_id=?3",echo_agent::sqlite::rusqlite::params![workspace_id,conversation_id,control_id]).map_err(|error|storage_error("remove current activity root",error))?;return Ok(());
        }
        if original_anchor_key(control_id){return native_anchor_refs::test_remove(transaction,&chat_event_scope(workspace_id,conversation_id),control_id);}
        transaction.execute(
            "DELETE FROM echo_product_chat_projection WHERE workspace_id=?1 AND conversation_id=?2 AND publication_key=?3",
            echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id, control_id],
        ).map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
        Ok(())
    }).map_err(|error| error.to_string())
}

/// Overwrite one `native_checkpoint` control row with an arbitrary payload.
pub(super) fn put_checkpoint_row(
    log: &ChatEventLog,
    workspace_id: &str,
    conversation_id: &str,
    name: &str,
    payload: serde_json::Value,
    position: Option<u64>,
) -> Result<(), String> {
    let store = log.store.get().map_err(|error| error.to_string())?;
    let scope = chat_event_scope(workspace_id, conversation_id);
    let _ = position;
    write_business(store.database(), |connection| {
        if original_anchor_key(name) {
            return native_anchor_refs::test_put_payload(connection, &scope, name, payload);
        }
        let current = read_publication(connection, &scope, name)?;
        write_publication(
            connection,
            &scope,
            &ChatPublicationWrite {
                publication_key: name,
                turn_id: None,
                source: payload,
                selection: ChatPublicationSelection::Absent,
                expected_revision: current.as_ref().map(|row| row.revision),
            },
        )?;
        Ok(())
    })
    .map_err(|error| error.to_string())
}

/// The stored checkpoint payload of one native-history projection row.
pub(super) fn checkpoint_payload(
    log: &ChatEventLog,
    workspace_id: &str,
    conversation_id: &str,
    name: &str,
) -> Result<Option<serde_json::Value>, String> {
    let store = log.store.get().map_err(|error| error.to_string())?;
    if name.starts_with("presentation-") {
        return read_business(store.database(), |connection| {
            let Some(generation) =
                read_chat_generation(connection, &chat_event_scope(workspace_id, conversation_id))?
            else {
                return Ok(None);
            };
            let head = current_chat_position(
                connection,
                &chat_event_scope(workspace_id, conversation_id),
            )?;
            native_display_activity::load_native_display_activity_checkpoint(
                connection,
                workspace_id,
                conversation_id,
                name,
                &generation,
                head,
            )
        })
        .map_err(|error| error.to_string());
    }
    if original_anchor_key(name) {
        return read_business(store.database(), |connection| {
            native_anchor_refs::test_payload(
                connection,
                &chat_event_scope(workspace_id, conversation_id),
                name,
            )
        })
        .map_err(|error| error.to_string());
    }
    store
        .publication(workspace_id, conversation_id, name)
        .map(|row| row.map(|row| row.source))
        .map_err(|error| error.to_string())
}

/// `chat_control` row count of one kind (used as the table replacement for the
/// removed derived-file existence assertions).
#[cfg(test)]
pub(super) fn control_row_count(
    log: &ChatEventLog,
    workspace_id: &str,
    conversation_id: &str,
    control_kind: &str,
) -> Result<usize, String> {
    let store = log.store.get().map_err(|error| error.to_string())?;
    if control_kind == CHAT_CONTROL_NATIVE_CHECKPOINT {
        return read_business(store.database(), |connection| {
            connection.query_row("SELECT COUNT(*) FROM echo_product_chat_projection WHERE workspace_id=?1 AND conversation_id=?2",
                echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id], |row| row.get::<_, i64>(0))
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))
        }).map(|rows| usize::try_from(rows).unwrap_or(0)).map_err(|error| error.to_string());
    }
    store
        .controls(workspace_id, conversation_id, control_kind, None)
        .map(|rows| rows.len())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
fn in_memory_store() -> anyhow::Result<(SqliteDatabase, ChatEventStore)> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "chat-store-generation",
        Some(WORKSPACE),
    )?;
    ensure_chat_event_schema(&database)?;
    let store = ChatEventStore::new(database.clone());
    Ok((database, store))
}

#[cfg(test)]
fn status_change<'a>(status: &'a str) -> ChatChangeWrite<'a> {
    let event = ChatDriverEvent::TurnStatus {
        status: status.to_string(),
    };
    ChatChangeWrite {
        workspace_id: WORKSPACE,
        conversation_id: CONVERSATION,
        root_turn_id: "root-turn",
        turn_id: "root-turn",
        message_id: "root-turn",
        timestamp: Utc::now(),
        change_kind: chat_driver_event_kind(&event),
        payload: event,
    }
}

#[cfg(test)]
fn append_status(
    store: &ChatEventStore,
    status: &str,
) -> Result<ChatEventEnvelope, ChatEventLogError> {
    store.append_change(&scope(), status_change(status), ChatChangeCommit::default())
}

#[cfg(test)]
fn turn_write<'a>(status: &'a str, expected_revision: Option<u64>) -> ChatTurnWrite<'a> {
    ChatTurnWrite {
        turn_id: "root-turn",
        root_turn_id: "root-turn",
        status,
        payload: json!({ "status": status }),
        expected_revision,
    }
}

/// (a) 写回合/控制/接纳/usage/变更后真实重开文件库，直接从当前表恢复。
#[test]
fn current_state_restores_from_tables_after_reopen_without_replay() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("state.sqlite");
    let committed = {
        let database = SqliteDatabase::open_workspace(&path, "chat-reopen", WORKSPACE)?;
        ensure_chat_event_schema(&database)?;
        // Idempotent: registering the domain twice must not fail.
        ensure_chat_event_schema(&database)?;
        let store = ChatEventStore::new(database.clone());

        let turn = store.begin_turn(&scope(), turn_write("running", None))?;
        assert_eq!(turn.revision, 1);
        store.put_control(
            &scope(),
            ChatControlWrite {
                control_id: "hitl-1",
                turn_id: Some("root-turn"),
                control_kind: CHAT_CONTROL_HITL,
                status: "pending",
                payload: json!({ "request_id": "hitl-1", "prompt": "批准？" }),
                position: None,
                expected_revision: None,
            },
        )?;
        store.put_publication(
            &scope(),
            ChatPublicationWrite {
                publication_key: "publication-1",
                turn_id: Some("root-turn"),
                source: json!({ "execution_id": "execution-1", "message_id": "message-1" }),
                selection: ChatPublicationSelection::Selected(vec![
                    json!({ "block_id": "block-1" }),
                ]),
                expected_revision: None,
            },
        )?;
        let envelope = store.append_change(
            &scope(),
            status_change("completed"),
            ChatChangeCommit {
                expected_head: None,
                expected_generation: None,
                turn_payload_from_change: false,
                turn: Some(turn_write("completed", Some(1))),
                turn_status: None,
                usage: vec![ChatUsageFact {
                    attempt_key: "usage-1".to_string(),
                    // 与生产一致：一行的 payload 是 `{usage, main}`。
                    payload: json!({
                        "usage": { "input_tokens": 12, "output_tokens": 3 },
                        "main": true
                    }),
                }],
                controls: Vec::new(),
                enqueue_controls: false,
            },
        )?;
        (turn.turn_id, envelope.sequence, envelope.event_id)
    };

    // Real reopen of the same file with a fresh owner handle.
    let database = SqliteDatabase::open_workspace(&path, "chat-reopen", WORKSPACE)?;
    ensure_chat_event_schema(&database)?;
    let store = ChatEventStore::new(database);

    let turn = store.turn("root-turn")?.expect("turn row restored");
    assert_eq!(turn.status, "completed");
    assert_eq!(turn.revision, 2);
    assert_eq!(turn.conversation_epoch, EPOCH);
    assert_eq!(turn.payload, json!({ "status": "completed" }));

    let control = store
        .control(WORKSPACE, CONVERSATION, "hitl-1")?
        .expect("control row restored");
    assert_eq!(control.control_kind, CHAT_CONTROL_HITL);
    assert_eq!(control.status, "pending");

    let publication = store
        .publication(WORKSPACE, CONVERSATION, "publication-1")?
        .expect("publication row restored");
    assert_eq!(
        publication.selection,
        ChatPublicationSelection::Selected(vec![json!({ "block_id": "block-1" })])
    );
    assert_eq!(
        publication.source.get("execution_id"),
        Some(&json!("execution-1"))
    );

    let usage = store.usage_for_turn("root-turn")?;
    assert_eq!(usage.len(), 1);
    // 存储 id 是 “attempt_key@提交位置”：同一 attempt 的重复传输可被识别。
    assert_eq!(usage[0].usage_id, "usage-1@1");
    assert_eq!(
        usage[0]
            .payload
            .get("usage")
            .and_then(|usage| usage.get("input_tokens")),
        Some(&json!(12))
    );

    // The change log is read from its own rows, in position order.
    let changes = store.read_changes(WORKSPACE, CONVERSATION, 0, 16)?;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].sequence, committed.1);
    assert_eq!(changes[0].event_id, committed.2);
    Ok(())
}

/// (b) None / 显式空集 / 非空接纳三态往返；未读不能被猜成空，空集不能回退成原始块。
#[test]
fn publication_selection_round_trips_none_empty_and_non_empty() -> anyhow::Result<()> {
    let (database, store) = in_memory_store()?;
    let key = "publication-tristate";

    store.put_publication(
        &scope(),
        ChatPublicationWrite {
            publication_key: key,
            turn_id: None,
            source: json!({ "kind": "raw" }),
            selection: ChatPublicationSelection::Absent,
            expected_revision: None,
        },
    )?;
    let absent = store
        .publication(WORKSPACE, CONVERSATION, key)?
        .expect("absent row");
    assert_eq!(absent.selection, ChatPublicationSelection::Absent);
    assert!(absent.selection_content_id.is_none());
    // The stored flag must really be 0: a reader may rely on it.
    let flag: i64 = database.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT selection_present FROM echo_product_chat_projection
                 WHERE workspace_id = ?1 AND conversation_id = ?2 AND publication_key = ?3",
                echo_agent::sqlite::rusqlite::params![WORKSPACE, CONVERSATION, key],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    assert_eq!(flag, 0, "absent selection must not be stored as present");

    // Explicit empty set: present = 1 with a real empty array body.
    store.put_publication(
        &scope(),
        ChatPublicationWrite {
            publication_key: key,
            turn_id: None,
            source: json!({ "kind": "raw" }),
            selection: ChatPublicationSelection::Selected(Vec::new()),
            expected_revision: Some(1),
        },
    )?;
    let empty = store
        .publication(WORKSPACE, CONVERSATION, key)?
        .expect("empty row");
    assert_eq!(
        empty.selection,
        ChatPublicationSelection::Selected(Vec::new())
    );
    assert!(
        empty.selection_content_id.is_some(),
        "explicit empty selection must keep a real content reference"
    );
    let (flag, content): (i64, Option<String>) = database.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT selection_present, selection_content_id FROM echo_product_chat_projection
                 WHERE workspace_id = ?1 AND conversation_id = ?2 AND publication_key = ?3",
                echo_agent::sqlite::rusqlite::params![WORKSPACE, CONVERSATION, key],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    assert_eq!(flag, 1);
    let bytes =
        database.read_blocking(None, |connection| {
            match echo_agent::sqlite::get_content(
                connection,
                content.as_deref().unwrap_or_default(),
            )? {
                Some((_codec, bytes)) => Ok(bytes),
                None => Err(echo_agent::error::ReactError::Other(
                    "selection content is missing".to_string(),
                )),
            }
        })?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes)?,
        json!([]),
        "explicit empty selection must store an empty array, not nothing"
    );

    // Non-empty projection.
    store.put_publication(
        &scope(),
        ChatPublicationWrite {
            publication_key: key,
            turn_id: None,
            source: json!({ "kind": "raw" }),
            selection: ChatPublicationSelection::Selected(vec![
                json!({ "block_id": "a" }),
                json!({ "block_id": "b" }),
            ]),
            expected_revision: Some(2),
        },
    )?;
    let selected = store
        .publication(WORKSPACE, CONVERSATION, key)?
        .expect("selected row");
    assert_eq!(selected.revision, 3);
    assert_eq!(
        selected.selection,
        ChatPublicationSelection::Selected(vec![
            json!({ "block_id": "a" }),
            json!({ "block_id": "b" }),
        ])
    );

    // A stale revision must not silently replace the accepted projection.
    let stale = store.put_publication(
        &scope(),
        ChatPublicationWrite {
            publication_key: key,
            turn_id: None,
            source: json!({ "kind": "raw" }),
            selection: ChatPublicationSelection::Absent,
            expected_revision: Some(1),
        },
    );
    assert!(
        matches!(stale, Err(ChatEventLogError::StaleRevision { .. })),
        "late publication write must be rejected, got {stale:?}"
    );
    Ok(())
}

/// (c) revision/CAS 与迟到写拒绝（回合与随同变更都不落库）。
#[test]
fn turn_revision_cas_rejects_late_writer_and_rolls_back_the_change() -> anyhow::Result<()> {
    let (_database, store) = in_memory_store()?;
    let started = store.begin_turn(&scope(), turn_write("running", None))?;
    assert_eq!(started.revision, 1);
    // Idempotent start returns the current row instead of bumping the revision.
    let again = store.begin_turn(&scope(), turn_write("running", None))?;
    assert_eq!(again.revision, 1);

    let advanced = store.advance_turn(&scope(), turn_write("completed", Some(1)))?;
    assert_eq!(advanced.revision, 2);
    assert_eq!(advanced.status, "completed");

    let late = store.advance_turn(&scope(), turn_write("failed", Some(1)));
    assert!(
        matches!(
            late,
            Err(ChatEventLogError::StaleRevision {
                expected: 1,
                actual: 2,
                ..
            })
        ),
        "late turn write must report the observed and stored revisions, got {late:?}"
    );

    let before = store.latest_change_position(WORKSPACE, CONVERSATION)?;
    let rejected = store.append_change(
        &scope(),
        status_change("failed"),
        ChatChangeCommit {
            expected_head: None,
            expected_generation: None,
            turn_payload_from_change: false,
            turn: Some(turn_write("failed", Some(1))),
            turn_status: None,
            usage: vec![ChatUsageFact {
                attempt_key: "late-usage".to_string(),
                payload: json!({ "usage": { "input_tokens": 99 }, "main": true }),
            }],
            controls: Vec::new(),
            enqueue_controls: false,
        },
    );
    assert!(
        matches!(rejected, Err(ChatEventLogError::StaleRevision { .. })),
        "append carrying a stale turn revision must be rejected, got {rejected:?}"
    );
    assert_eq!(
        store.latest_change_position(WORKSPACE, CONVERSATION)?,
        before,
        "a rejected append must not commit a change row"
    );
    assert!(
        store.usage_for_turn("root-turn")?.is_empty(),
        "a rejected append must not commit usage in another transaction"
    );
    let turn = store.turn("root-turn")?.expect("turn row");
    assert_eq!(turn.status, "completed");
    assert_eq!(turn.revision, 2);
    Ok(())
}

/// (d) chat_change 按 position 有界补读，顺序与身份稳定；订阅只读未送达部分。
#[test]
fn changes_are_read_bounded_by_position_with_stable_identity() -> anyhow::Result<()> {
    let (_database, store) = in_memory_store()?;
    let mut committed = Vec::new();
    // Statuses must be values the persisted chat event contract accepts; the
    // sequence/identity assertions below only need five distinct commits.
    for status in ["idle", "running", "thinking", "using_tool", "completed"] {
        committed.push(append_status(&store, status)?);
    }
    assert_eq!(
        committed
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    assert_eq!(store.latest_change_position(WORKSPACE, CONVERSATION)?, 5);
    assert_eq!(
        store.earliest_change_position(WORKSPACE, CONVERSATION)?,
        Some(1)
    );

    let first = store.read_changes(WORKSPACE, CONVERSATION, 0, 2)?;
    assert_eq!(
        first.iter().map(|event| event.sequence).collect::<Vec<_>>(),
        vec![1, 2],
        "the read must be bounded by the row limit"
    );
    assert_eq!(
        first
            .iter()
            .map(|event| event.event_id.clone())
            .collect::<Vec<_>>(),
        committed
            .iter()
            .take(2)
            .map(|event| event.event_id.clone())
            .collect::<Vec<_>>(),
        "reading again must return the same identities"
    );

    let rest = store.read_changes(WORKSPACE, CONVERSATION, 2, 16)?;
    assert_eq!(
        rest.iter().map(|event| event.sequence).collect::<Vec<_>>(),
        vec![3, 4, 5]
    );
    // Re-reading the same window yields identical identities and payload order.
    let repeated = store.read_changes(WORKSPACE, CONVERSATION, 2, 16)?;
    assert_eq!(
        repeated
            .iter()
            .map(|event| (
                event.sequence,
                event.event_id.clone(),
                event.content_hash.clone()
            ))
            .collect::<Vec<_>>(),
        rest.iter()
            .map(|event| (
                event.sequence,
                event.event_id.clone(),
                event.content_hash.clone()
            ))
            .collect::<Vec<_>>()
    );
    assert!(matches!(
        &rest[0].payload,
        ChatDriverEvent::TurnStatus { status } if status == "thinking"
    ));

    // A subscription catches up from its own delivered position only.
    let mut subscription = store.subscribe(scope(), 2);
    assert_eq!(subscription.read()?.len(), 2);
    assert_eq!(subscription.delivered_position(), 2);
    assert_eq!(subscription.read()?.len(), 2);
    assert_eq!(subscription.delivered_position(), 4);
    let tail = subscription.read()?;
    assert_eq!(
        tail.iter().map(|event| event.sequence).collect::<Vec<_>>(),
        vec![5]
    );
    assert!(subscription.read()?.is_empty());

    // A commit after the delivered position wakes the blocking read and is not
    // lost even though the read re-queries the tables.
    let appended = append_status(&store, "failed")?;
    let woken = subscription.read_blocking(std::time::Duration::from_millis(50))?;
    assert_eq!(
        woken.iter().map(|event| event.sequence).collect::<Vec<_>>(),
        vec![appended.sequence]
    );
    assert_eq!(subscription.delivered_position(), appended.sequence);
    Ok(())
}

/// (e) usage 与变更同一事务：成功一起提交，失败一起回滚。
#[test]
fn usage_commits_in_the_same_transaction_as_its_change() -> anyhow::Result<()> {
    let (_database, store) = in_memory_store()?;
    store.begin_turn(&scope(), turn_write("running", None))?;
    let envelope = store.append_change(
        &scope(),
        status_change("running"),
        ChatChangeCommit {
            expected_head: None,
            expected_generation: None,
            turn_payload_from_change: false,
            turn: Some(turn_write("running-next", Some(1))),
            turn_status: None,
            usage: vec![
                ChatUsageFact {
                    attempt_key: "usage-main".to_string(),
                    payload: json!({
                        "usage": { "model": "fixture", "input_tokens": 7 },
                        "main": true
                    }),
                },
                ChatUsageFact {
                    attempt_key: "usage-sub".to_string(),
                    payload: json!({
                        "usage": { "model": "fixture", "output_tokens": 2 },
                        "main": false
                    }),
                },
            ],
            controls: Vec::new(),
            enqueue_controls: false,
        },
    )?;
    assert_eq!(envelope.sequence, 1);

    let usage = store.usage_for_turn("root-turn")?;
    assert_eq!(
        usage
            .iter()
            .map(|usage| usage.usage_id.as_str())
            .collect::<Vec<_>>(),
        vec!["usage-main@1", "usage-sub@1"]
    );
    assert_eq!(store.turn("root-turn")?.expect("turn").revision, 2);

    // Idempotent re-write of the identical usage fact is accepted; a different
    // payload for the same usage identity is a conflict, not an overwrite.
    store.put_usage(
        "root-turn",
        ChatUsageWrite {
            usage_id: "usage-main@1".to_string(),
            payload: json!({
                "usage": { "model": "fixture", "input_tokens": 7 },
                "main": true
            }),
        },
    )?;
    let conflict = store.put_usage(
        "root-turn",
        ChatUsageWrite {
            usage_id: "usage-main@1".to_string(),
            payload: json!({
                "usage": { "model": "fixture", "input_tokens": 8 },
                "main": true
            }),
        },
    );
    assert!(conflict.is_err(), "usage identity must not be rewritten");
    Ok(())
}

#[test]
fn control_and_publication_updates_are_scoped_to_the_conversation() -> anyhow::Result<()> {
    let (_database, store) = in_memory_store()?;
    let other = ChatEventScope::new(WORKSPACE, "another-conversation", EPOCH);
    let control = ChatControlWrite {
        control_id: "shared-control-key",
        turn_id: None,
        control_kind: "fixture-control",
        status: "pending",
        payload: json!({"owner": "original"}),
        position: None,
        expected_revision: None,
    };
    store.enqueue_control(&scope(), control.clone())?;
    store.enqueue_control(&other, control)?;
    store.settle_control(&scope(), "shared-control-key", 1, "settled")?;
    let untouched = store
        .conversation_control(WORKSPACE, other.conversation_id(), "shared-control-key")?
        .ok_or_else(|| anyhow::anyhow!("other conversation control disappeared"))?;
    assert_eq!(untouched.status, "pending");
    assert_eq!(untouched.revision, 1);
    assert_eq!(untouched.payload, json!({"owner":"original"}));

    let publication = ChatPublicationWrite {
        publication_key: "shared-publication-key",
        turn_id: None,
        source: json!({"owner":"original"}),
        selection: ChatPublicationSelection::Absent,
        expected_revision: None,
    };
    store.put_publication(&scope(), publication.clone())?;
    store.put_publication(&other, publication.clone())?;
    store.put_publication(
        &scope(),
        ChatPublicationWrite {
            selection: ChatPublicationSelection::Selected(vec![json!({"block":"approved"})]),
            expected_revision: Some(1),
            ..publication
        },
    )?;
    let untouched = store
        .publication(WORKSPACE, other.conversation_id(), "shared-publication-key")?
        .ok_or_else(|| anyhow::anyhow!("other conversation publication disappeared"))?;
    assert_eq!(untouched.selection, ChatPublicationSelection::Absent);
    assert_eq!(untouched.revision, 1);
    Ok(())
}

#[test]
fn appended_controls_reject_the_original_stale_revision() -> anyhow::Result<()> {
    let (_database, store) = in_memory_store()?;
    store.enqueue_control(
        &scope(),
        ChatControlWrite {
            control_id: "queue-guard",
            turn_id: None,
            control_kind: "fixture-control",
            status: "pending",
            payload: json!({"items":["original"]}),
            position: None,
            expected_revision: None,
        },
    )?;
    store.set_control(
        &scope(),
        ChatControlWrite {
            control_id: "queue-guard",
            turn_id: None,
            control_kind: "fixture-control",
            status: "pending",
            payload: json!({"items":["original", "new"]}),
            position: None,
            expected_revision: Some(1),
        },
    )?;
    let rejected = store.append_change(
        &scope(),
        status_change("running"),
        ChatChangeCommit {
            controls: vec![ChatControlWrite {
                control_id: "queue-guard",
                turn_id: None,
                control_kind: "fixture-control",
                status: "pending",
                payload: json!({"items":["stale"]}),
                position: None,
                expected_revision: Some(1),
            }],
            ..ChatChangeCommit::default()
        },
    );
    assert!(
        matches!(
            rejected,
            Err(ChatEventLogError::StaleRevision {
                expected: 1,
                actual: 2,
                ..
            })
        ),
        "stale control must roll back the whole append: {rejected:?}"
    );
    assert_eq!(store.latest_change_position(WORKSPACE, CONVERSATION)?, 0);
    let current = store
        .conversation_control(WORKSPACE, CONVERSATION, "queue-guard")?
        .ok_or_else(|| anyhow::anyhow!("control disappeared"))?;
    assert_eq!(current.payload, json!({"items":["original", "new"]}));
    assert_eq!(current.revision, 2);
    Ok(())
}

#[test]
fn native_current_rows_survive_history_deletion_and_keep_the_append_position() -> anyhow::Result<()>
{
    let (database, store) = in_memory_store()?;
    assert_eq!(append_status(&store, "running")?.sequence, 1);
    let before = store
        .publication(WORKSPACE, CONVERSATION, "coverage")?
        .ok_or_else(|| anyhow::anyhow!("current coverage missing after append"))?;
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute("DELETE FROM echo_product_chat_change", [])
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    let reopened = ChatEventStore::new(database);
    assert_eq!(reopened.latest_change_position(WORKSPACE, CONVERSATION)?, 1);
    assert!(
        reopened
            .read_changes(WORKSPACE, CONVERSATION, 0, 10)?
            .is_empty()
    );
    assert_eq!(
        reopened
            .publication(WORKSPACE, CONVERSATION, "coverage")?
            .map(|row| row.source),
        Some(before.source)
    );
    assert_eq!(append_status(&reopened, "completed")?.sequence, 2);
    assert_eq!(reopened.latest_change_position(WORKSPACE, CONVERSATION)?, 2);
    Ok(())
}

#[test]
fn native_current_row_failure_rolls_back_change_turn_and_usage() -> anyhow::Result<()> {
    let (database, store) = in_memory_store()?;
    database.transaction_blocking(None, |transaction| {
        transaction.execute_batch("CREATE TRIGGER reject_native_coverage BEFORE INSERT ON echo_product_chat_projection WHEN NEW.publication_key = 'coverage' BEGIN SELECT RAISE(ABORT, 'injected publication current-state failure'); END;")
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    let result = store.append_change(
        &scope(),
        status_change("running"),
        ChatChangeCommit {
            turn: Some(turn_write("running", None)),
            usage: vec![ChatUsageFact {
                attempt_key: "atomic-usage".into(),
                payload: json!({"main":true}),
            }],
            ..ChatChangeCommit::default()
        },
    );
    assert!(
        result.is_err(),
        "publication failure must reject the original append"
    );
    assert_eq!(store.latest_change_position(WORKSPACE, CONVERSATION)?, 0);
    assert!(
        store
            .read_changes(WORKSPACE, CONVERSATION, 0, 10)?
            .is_empty()
    );
    assert!(store.turn("root-turn")?.is_none());
    assert!(store.usage_for_turn("root-turn")?.is_empty());
    Ok(())
}

#[test]
fn recovery_does_not_decode_unrelated_terminal_fact_receipts() -> anyhow::Result<()> {
    let (database, store) = in_memory_store()?;
    store.enqueue_control(
        &scope(),
        ChatControlWrite {
            control_id: "pending-input",
            turn_id: None,
            control_kind: CHAT_CONTROL_QUEUED_INPUT,
            status: "persisted",
            payload: json!({"valid":"current"}),
            position: None,
            expected_revision: None,
        },
    )?;
    database.transaction_blocking(None, |transaction| {
        transaction.execute("INSERT INTO echo_product_chat_control(control_id, workspace_id, conversation_id, turn_id, control_kind, status, revision, position, payload_content_id) VALUES('fact:past', ?1, ?2, NULL, 'command_fact', 'committed', ?3, NULL, ?4)",
            echo_agent::sqlite::rusqlite::params![WORKSPACE,CONVERSATION,echo_agent::sqlite::encode_sequence(1).to_vec(),
                echo_agent::sqlite::put_json(transaction, echo_agent::sqlite::CODEC_JSON, &json!({"retained":true}))?])
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        transaction.execute("UPDATE echo_agent_content_blob SET payload=?1, byte_length=length(?1) WHERE content_id=(SELECT payload_content_id FROM echo_product_chat_control WHERE control_id='fact:past' AND workspace_id=?2 AND conversation_id=?3)",
            echo_agent::sqlite::rusqlite::params![b"not-json".as_slice(),WORKSPACE,CONVERSATION])
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    let current = store.recovery_controls(WORKSPACE, CONVERSATION)?;
    assert_eq!(current.len(), 1);
    assert_eq!(
        current.first().map(|row| row.control_id.as_str()),
        Some("pending-input")
    );
    assert!(
        store
            .conversation_controls(WORKSPACE, CONVERSATION)
            .is_err(),
        "explicit full scan must still detect the bad retained receipt"
    );
    Ok(())
}
