#[cfg(test)]
mod tests {
    use super::chat_event_store_tests::{
        change_row_count, chat_database, checkpoint_payload, control_row_count, delete_control_row,
        put_checkpoint_row,
    };
    use super::*;

    /// Insert a hash-valid change row whose payload fails domain validation in an
    /// *unrelated* conversation. This is the table replacement for the removed
    /// "corrupt unrelated stream directory" fixtures: an unrelated broken row must
    /// not block deletion or control scans of a different conversation.
    fn inject_corrupt_change_row(
        log: &ChatEventLog,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<(), String> {
        let identity = EventIdentity::for_chat(
            Some(conversation_id.to_string()),
            conversation_id,
            conversation_id,
            None,
        )
        .map_err(|error| error.to_string())?;
        let mut envelope =
            EventEnvelope::new(&identity, 1, None, native_progress_fixture("坏行", 1))
                .map(|event| ChatDriverEvent::Agent(Box::new(event)))
                .map_err(|error| error.to_string())?;
        if let ChatDriverEvent::Agent(envelope) = &mut envelope {
            envelope.schema_version =
                echo_agent::agent::AGENT_EVENT_SCHEMA_VERSION.saturating_add(1);
        }
        inject_change_row(log, workspace_id, conversation_id, envelope)
    }

    /// Insert one hash-valid change row carrying `payload` at position 1.
    fn inject_change_row(
        log: &ChatEventLog,
        workspace_id: &str,
        conversation_id: &str,
        payload: ChatDriverEvent,
    ) -> Result<(), String> {
        inject_change_row_at(
            log,
            (workspace_id, conversation_id),
            (workspace_id, conversation_id),
            1,
            payload,
        )
    }

    /// Insert one hash-valid change row stored under `address` while the payload
    /// keeps its own identity (`payload_address`). A row served under another
    /// conversation address must be rejected by identity validation.
    fn inject_change_row_at(
        log: &ChatEventLog,
        address: (&str, &str),
        payload_address: (&str, &str),
        position: u64,
        payload: ChatDriverEvent,
    ) -> Result<(), String> {
        let (workspace_id, conversation_id) = address;
        let (payload_workspace, payload_conversation) = payload_address;
        let database = chat_database(log)?;
        let stream = stream_id(
            payload_workspace,
            Some(payload_conversation),
            payload_conversation,
        )
        .map_err(|error| error.to_string())?;
        let persisted = PersistedChatEvent {
            schema_version: CHAT_EVENT_SCHEMA_VERSION,
            stream_id: stream.clone(),
            workspace_id: payload_workspace.to_string(),
            conversation_id: Some(payload_conversation.to_string()),
            root_turn_id: payload_conversation.to_string(),
            turn_id: payload_conversation.to_string(),
            message_id: payload_conversation.to_string(),
            timestamp: Utc::now(),
            payload,
        };
        let content_hash =
            change_content_hash(position, &persisted).map_err(|error| error.to_string())?;
        let change_id = stable_event_id(&stream, position, &content_hash);
        write_business(&database, |transaction| {
            let stored=PersistedChatChange{schema_version:CHAT_EVENT_SCHEMA_VERSION,content_hash:content_hash.clone(),event:persisted.clone()};
            let fixture=ChatEventEnvelope{journal_generation: None,schema_version:CHAT_EVENT_SCHEMA_VERSION,event_id:change_id.clone(),content_hash:content_hash.clone(),sequence:position,
                stream_id:stream.clone(),workspace_id:payload_workspace.into(),conversation_id:Some(payload_conversation.into()),root_turn_id:payload_conversation.into(),turn_id:payload_conversation.into(),message_id:payload_conversation.into(),timestamp:persisted.timestamp,payload:persisted.payload.clone()};
            let content_id=native_source_refs::put_source(transaction,&chat_event_scope(workspace_id,conversation_id),&fixture,&stored)?;
            transaction
                .execute(
                    "INSERT INTO echo_agent_chat_change
                     (workspace_id, conversation_id, change_id, position, change_kind, payload_content_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    echo_agent::sqlite::rusqlite::params![
                        workspace_id,
                        conversation_id,
                        change_id,
                        echo_agent::sqlite::encode_sequence(position).to_vec(),
                        "corrupt_fixture",
                        content_id,
                        Utc::now().to_rfc3339(),
                    ],
                )
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
            Ok(())
        })
        .map_err(|error| error.to_string())
    }

    #[test]
    fn sqlite_user_journal_reopens_without_file_authority() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let committed = {
            let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
            let mut committed = Vec::new();
            for status in ["running", "completed"] {
                let event = log.append(
                    "workspace",
                    Some("conversation"),
                    "root",
                    ChatDriverEvent::TurnStatus {
                        status: status.into(),
                    },
                )?;
                committed.push((event.sequence, event.event_id, event.content_hash));
            }
            committed
        };
        let reopened = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
        let replay = reopened.replay("workspace", Some("conversation"), "root", 0)?;
        assert_eq!(replay.latest_cursor, 2);
        assert_eq!(replay.retained_earliest_cursor, Some(1));
        assert!(!replay.truncated);
        assert_eq!(
            replay
                .events
                .iter()
                .map(|event| (
                    event.sequence,
                    event.event_id.clone(),
                    event.content_hash.clone()
                ))
                .collect::<Vec<_>>(),
            committed,
            "cold reopen must retain the original facts and identities"
        );
        let coverage = reopened.conversation_usage("workspace", "conversation")?;
        assert_eq!(coverage.through_sequence, 2);
        assert_eq!(coverage.latest_sequence, 2);
        assert!(coverage.prefix_complete);
        let stream = stream_id("workspace", Some("conversation"), "root")?;
        // 仅识别本测试刚发布的旧文件权威，不规定注入数据库的位置。
        let old_file_authority = directory.path().join(digest(stream.as_bytes()));
        assert!(
            !old_file_authority.exists(),
            "ChatEventLog still publishes a segmented file authority after durable reopen: {}",
            old_file_authority.display()
        );
        // 新的唯一文件权威是同一个单库 SQLite owner：没有分段目录、没有第二条日志。
        assert!(
            directory.path().join("state.sqlite").is_file(),
            "durable reopen must keep the single SQLite owner at <root>/state.sqlite"
        );
        let mut entries = std::fs::read_dir(directory.path())?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort();
        // 唯一 owner 是 `<root>/state.sqlite` 及其 SQLite 自身的附属文件
        // (`-wal`/`-shm`/lease)；不存在第二个日志文件或任何分段目录。
        for name in &entries {
            let name = name.to_string_lossy();
            assert!(
                name.contains("state.sqlite"),
                "chat durability must not publish any second file authority, found {entries:?}"
            );
            assert!(
                !directory.path().join(name.as_ref()).is_dir(),
                "chat durability must not publish a journal directory: {name}"
            );
        }
        Ok(())
    }

    /// `chat_*` 业务表里某个固定的行数读数（测试辅助）。
    fn table_row_count(log: &ChatEventLog, table: &str) -> Result<usize, String> {
        let database = chat_database(log)?;
        read_business(&database, |connection| {
            connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))
        })
        .map(|count| usize::try_from(count).unwrap_or(0))
        .map_err(|error| error.to_string())
    }

    /// Per-conversation residual row count of one chat table.
    fn scoped_row_count(
        log: &ChatEventLog,
        table: &str,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<usize, String> {
        let database = chat_database(log)?;
        let sql = if table == "echo_agent_chat_usage" {
            "SELECT COUNT(*) FROM echo_agent_chat_usage WHERE turn_id IN (
                 SELECT turn_id FROM echo_agent_chat_turn
                  WHERE workspace_id = ?1 AND conversation_id = ?2)"
                .to_string()
        } else {
            format!("SELECT COUNT(*) FROM {table} WHERE workspace_id = ?1 AND conversation_id = ?2")
        };
        read_business(&database, |connection| {
            connection
                .query_row(
                    &sql,
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))
        })
        .map(|count| usize::try_from(count).unwrap_or(0))
        .map_err(|error| error.to_string())
    }

    /// 一个真实的 provider usage 事实（与 `usage.rs` 折入 `chat_usage` 的形状一致）。
    fn llm_usage_event(call: &str, attempt: &str, input: usize, output: usize) -> AgentEvent {
        AgentEvent::LlmUsage {
            model: "fixture-model".into(),
            prompt_tokens: input,
            completion_tokens: output,
            total_tokens: input.saturating_add(output),
            cached_prompt_tokens: 20,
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
        }
    }

    fn append_agent_payload(
        log: &ChatEventLog,
        sequence: u64,
        payload: AgentEvent,
    ) -> Result<ChatEventEnvelope, String> {
        let identity =
            EventIdentity::for_chat(Some("conversation-1".to_string()), "turn-1", "turn-1", None)
                .and_then(|identity| identity.with_execution_id("execution-1"))
                .map_err(|error| error.to_string())?;
        let event = EventEnvelope::new(&identity, sequence, None, payload)
            .map_err(|error| error.to_string())?;
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::Agent(Box::new(event)),
        )
        .map_err(|error| error.to_string())
    }

    /// (a) append → replay → usage 全部落在业务表；重开直接从当前行读取，
    /// 不重放历史（删掉全部 change 行后 usage/turn 事实仍然可读）。
    #[test]
    fn append_replay_and_usage_are_served_from_business_rows_without_replay() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let committed = {
            let log = ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?;
            // A real conversation is admitted by its turn configuration first.
            let configured = log
                .append(
                    "workspace-1",
                    Some("conversation-1"),
                    "turn-1",
                    ChatDriverEvent::TurnConfiguration {
                        permission_mode: "default".to_string(),
                        approval_policy: "on-request".to_string(),
                        attachments: Vec::new(),
                    },
                )
                .map_err(|error| error.to_string())?;
            let usage =
                append_agent_payload(&log, 1, llm_usage_event("call-1", "attempt-1", 120, 30))?;
            let status = log
                .append(
                    "workspace-1",
                    Some("conversation-1"),
                    "turn-1",
                    ChatDriverEvent::TurnStatus {
                        status: "completed".to_string(),
                    },
                )
                .map_err(|error| error.to_string())?;
            // 事实同时落在 change / turn / usage 三张表，而不是一个日志文件。
            assert_eq!(table_row_count(&log, "echo_agent_chat_change")?, 3);
            // two current usage rows: the admitted-turn marker and the call fact.
            assert_eq!(table_row_count(&log, "echo_agent_chat_usage")?, 2);
            assert_eq!(table_row_count(&log, "echo_agent_chat_turn")?, 1);
            vec![configured, usage, status]
        };
        let reopened = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let replay = reopened
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(&replay.events).map_err(|error| error.to_string())?,
            serde_json::to_value(&committed).map_err(|error| error.to_string())?
        );
        let usage = reopened
            .conversation_usage("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        assert_eq!(usage.turns, 1);
        assert_eq!(usage.main.input_tokens, 120);
        assert_eq!(usage.main.output_tokens, 30);
        assert_eq!(usage.main.attempts, 1);
        assert!(usage.prefix_complete);
        assert_eq!(
            usage
                .models
                .get("fixture-model")
                .map(|totals| totals.input_tokens),
            Some(120)
        );
        // 删掉全部 change 行（等价于“没有历史可重放”）：usage/turn 仍然直读。
        let database = chat_database(&reopened)?;
        write_business(&database, |transaction| {
            transaction
                .execute("DELETE FROM echo_agent_chat_change", [])
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
            Ok(())
        })
        .map_err(|error| error.to_string())?;
        let cold = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        assert_eq!(
            cold.replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .latest_cursor,
            3,
            "current coverage keeps its committed position after history deletion"
        );
        let pruned = cold
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert!(
            pruned.events.is_empty() && pruned.truncated,
            "physical history is empty and its missing prefix is explicit"
        );
        assert_eq!(table_row_count(&cold, "echo_agent_chat_change")?, 0);
        let direct = cold
            .conversation_usage("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        assert_eq!(direct.main.input_tokens, 120);
        assert_eq!(direct.main.attempts, 1);
        assert_eq!(direct.turns, 1);
        assert_eq!(direct.journal_identity, usage.journal_identity);
        Ok(())
    }

    /// (b) pins 从 `chat_control` 当前行恢复，不依赖被裁的历史 change 行。
    #[test]
    fn pins_recover_from_current_control_rows_after_history_is_pruned() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let expected = command_cell_watch();
        {
            let log = ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?;
            log.append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::CommandCellWatchReady {
                    result: Box::new(expected.clone()),
                },
            )
            .map_err(|error| error.to_string())?;
            assert_eq!(
                control_row_count(
                    &log,
                    "workspace-1",
                    "conversation-1",
                    CHAT_CONTROL_COMMAND_WATCH
                )?,
                1,
                "one watch entity has one current row, separately from its stable fact receipt"
            );
            // 裁掉承载它的 change 行：恢复只能靠当前 control 行。
            let database = chat_database(&log)?;
            write_business(&database, |transaction| {
                transaction
                    .execute("DELETE FROM echo_agent_chat_change", [])
                    .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
                Ok(())
            })
            .map_err(|error| error.to_string())?;
        }
        let reopened = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        assert_eq!(
            reopened
                .pending_command_cell_watches_for_conversation("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?,
            vec![expected],
            "pins must come from the current control row, never from replayed changes"
        );
        Ok(())
    }

    /// (c) 接纳三态：None(未读) / 显式空集 / 非空集，且变换后的新接纳被接受。
    #[test]
    fn publication_acceptance_keeps_none_empty_and_transformed_selection_distinct()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::TurnStatus {
                status: "completed".to_string(),
            },
        )
        .map_err(|error| error.to_string())?;
        let store = log.store.get().map_err(|error| error.to_string())?;
        let scope = chat_event_scope("workspace-1", "conversation-1");
        let write = |selection: ChatPublicationSelection, expected_revision: Option<u64>| {
            ChatPublicationWrite {
                publication_key: "acceptance",
                turn_id: Some("turn-1"),
                source: serde_json::json!({ "kind": "raw" }),
                selection,
                expected_revision,
            }
        };
        let absent = store
            .put_publication(&scope, write(ChatPublicationSelection::Absent, None))
            .map_err(|error| error.to_string())?;
        assert_eq!(absent.selection, ChatPublicationSelection::Absent);
        let empty = store
            .put_publication(
                &scope,
                write(
                    ChatPublicationSelection::Selected(Vec::new()),
                    Some(absent.revision),
                ),
            )
            .map_err(|error| error.to_string())?;
        assert_eq!(
            empty.selection,
            ChatPublicationSelection::Selected(Vec::new()),
            "explicit empty acceptance must stay distinct from absent"
        );
        let accepted = store
            .put_publication(
                &scope,
                write(
                    ChatPublicationSelection::Selected(vec![
                        serde_json::json!({ "block_id": "first" }),
                    ]),
                    Some(empty.revision),
                ),
            )
            .map_err(|error| error.to_string())?;
        assert_eq!(
            accepted.selection,
            ChatPublicationSelection::Selected(vec![serde_json::json!({ "block_id": "first" })])
        );
        // 变换后的新接纳（另一个真实块集合）同样被接受，并推进 revision。
        let transformed = store
            .put_publication(
                &scope,
                write(
                    ChatPublicationSelection::Selected(vec![
                        serde_json::json!({ "block_id": "first" }),
                        serde_json::json!({ "block_id": "second" }),
                    ]),
                    Some(accepted.revision),
                ),
            )
            .map_err(|error| error.to_string())?;
        let read_back = store
            .publication("workspace-1", "conversation-1", "acceptance")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "transformed row missing".to_string())?;
        assert_eq!(read_back.selection, transformed.selection);
        assert_eq!(
            read_back.selection,
            ChatPublicationSelection::Selected(vec![
                serde_json::json!({ "block_id": "first" }),
                serde_json::json!({ "block_id": "second" }),
            ])
        );
        assert!(
            transformed.revision > accepted.revision,
            "a transformed acceptance must advance its revision"
        );
        // 三态在同一个 key 上都留下过证据：空的 selection body 与 absent 的 NULL 不同。
        assert_eq!(
            read_business(store.database(), |connection| {
                connection.query_row("SELECT COUNT(*) FROM echo_agent_chat_publication WHERE workspace_id=?1 AND conversation_id=?2 AND publication_key='acceptance'",
                    echo_agent::sqlite::rusqlite::params!["workspace-1", "conversation-1"], |row| row.get::<_, i64>(0))
                    .map_err(|error| ChatEventLogError::Storage(error.to_string()))
            }).map_err(|error| error.to_string())?,
            1,
            "one current acceptance row per key, independent of native current publications"
        );
        Ok(())
    }

    /// (d) retention 每会话行数上界 + frozen identity/epoch + truncated 语义。
    #[test]
    fn table_retention_is_bounded_and_reports_frozen_identity_and_truncation() -> Result<(), String>
    {
        let retention = ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 1,
            max_replay_events: 4,
        };
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let log = ChatEventLog::open(&root, retention).map_err(|error| error.to_string())?;
        for index in 1..=10_u64 {
            log.append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::TurnStatus {
                    status: "running".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
            if index <= 10 {
                append_agent_payload(
                    &log,
                    index,
                    llm_usage_event(&format!("call-{index}"), &format!("attempt-{index}"), 1, 1),
                )?;
            }
        }
        assert!(
            table_row_count(&log, "echo_agent_chat_change")? <= retention.retained_change_rows(),
            "change rows per conversation must stay bounded by retention"
        );
        assert!(
            table_row_count(&log, "echo_agent_chat_usage")? <= retention.retained_usage_rows(),
            "usage rows per conversation must stay bounded by retention"
        );
        let truncated = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert!(truncated.truncated, "a pruned prefix must be reported");
        let floor = truncated
            .retained_earliest_cursor
            .ok_or_else(|| "retained floor missing".to_string())?;
        assert!(floor > 1, "the oldest rows were pruned");
        assert_eq!(
            truncated.returned_earliest_cursor,
            Some(floor),
            "the returned batch starts at the retained floor"
        );
        assert_eq!(
            truncated.events.len(),
            retention.retained_change_rows(),
            "replay is capped by the retention budget"
        );
        // 从保留区间内续读：不重复声明截断。
        let resumed = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", floor + 1)
            .map_err(|error| error.to_string())?;
        assert!(
            !resumed.truncated,
            "reading inside the retained tail is not truncated"
        );
        assert_eq!(
            resumed.returned_earliest_cursor,
            Some(floor + 2),
            "a resumed read never re-delivers the already consumed row"
        );
        // frozen identity/epoch：同一数据库身份跨重开不变，epoch 固定为 1。
        let before = log
            .conversation_usage("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        let database = chat_database(&log)?;
        let epoch = read_business(&database, |connection| {
            connection
                .query_row(
                    "SELECT conversation_epoch FROM echo_agent_chat_turn
                     WHERE workspace_id = ?1 AND conversation_id = ?2",
                    echo_agent::sqlite::rusqlite::params!["workspace-1", "conversation-1"],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))
        })
        .map_err(|error| error.to_string())?;
        assert_eq!(
            echo_agent::sqlite::decode_sequence(&epoch).map_err(|error| error.to_string())?,
            CHAT_CONVERSATION_EPOCH
        );
        drop(log);
        let cold = ChatEventLog::open(&root, retention).map_err(|error| error.to_string())?;
        let after = cold
            .conversation_usage("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        assert_eq!(
            after.journal_identity, before.journal_identity,
            "the derived chat generation must stay frozen for one database/conversation"
        );
        assert_eq!(after.through_sequence, before.through_sequence);
        assert!(
            !after.prefix_complete,
            "the pruned prefix stays visible as such"
        );
        Ok(())
    }

    /// (e) remove_stream/remove_workspace 之后五张 chat 表没有残留行。
    #[test]
    fn conversation_and_workspace_removal_leave_no_rows_in_any_chat_table() -> Result<(), String> {
        const TABLES: [&str; 5] = [
            "echo_agent_chat_change",
            "echo_agent_chat_turn",
            "echo_agent_chat_usage",
            "echo_agent_chat_control",
            "echo_agent_chat_publication",
        ];
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let store = log.store.get().map_err(|error| error.to_string())?;
        let scope = chat_event_scope("workspace-1", "conversation-1");
        // Same conversation id in two workspaces, each with its own turn identity.
        for (workspace, turn) in [("workspace-1", "turn-1"), ("workspace-2", "turn-2")] {
            log.append(
                workspace,
                Some("conversation-1"),
                turn,
                ChatDriverEvent::TurnStatus {
                    status: "completed".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        }
        append_agent_payload(&log, 1, llm_usage_event("call-1", "attempt-1", 10, 2))?;
        store
            .put_control(
                &scope,
                ChatControlWrite {
                    control_id: "hitl-1",
                    turn_id: Some("turn-1"),
                    control_kind: CHAT_CONTROL_HITL,
                    status: "pending",
                    payload: serde_json::json!({ "request_id": "hitl-1" }),
                    position: None,
                    expected_revision: None,
                },
            )
            .map_err(|error| error.to_string())?;
        store
            .put_publication(
                &scope,
                ChatPublicationWrite {
                    publication_key: "publication-1",
                    turn_id: Some("turn-1"),
                    source: serde_json::json!({ "kind": "raw" }),
                    selection: ChatPublicationSelection::Selected(vec![
                        serde_json::json!({ "block_id": "block-1" }),
                    ]),
                    expected_revision: None,
                },
            )
            .map_err(|error| error.to_string())?;
        for table in TABLES {
            assert!(
                table_row_count(&log, table)? > 0,
                "{table} must hold the fixture rows before removal"
            );
        }
        log.remove_conversation("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        for table in TABLES {
            assert_eq!(
                scoped_row_count(&log, table, "workspace-1", "conversation-1")?,
                0,
                "{table} still holds rows of the removed conversation"
            );
        }
        assert!(
            table_row_count(&log, "echo_agent_chat_change")? > 0,
            "the other workspace keeps its own rows"
        );
        // 另一个 workspace 的同一 conversation id 不受影响。
        assert_eq!(
            log.replay("workspace-2", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .events
                .len(),
            1
        );
        log.remove_workspace("workspace-2")
            .map_err(|error| error.to_string())?;
        for table in TABLES {
            assert_eq!(
                table_row_count(&log, table)?,
                0,
                "{table} still holds rows of the removed workspace"
            );
        }
        Ok(())
    }

    #[test]
    fn tool_only_request_source_rebuilds_coverage_and_never_borrows_an_orphan() -> anyhow::Result<()>
    {
        use crate::conversation_projection::project_native_history_publication;
        use echo_agent::agent::{
            AgentEvent, AgentPhase, EventEnvelope, EventIdentity, ExecutionStatus,
            ExecutionStatusKind, ToolInvocation,
        };
        use echo_agent::llm::types::{FunctionCall, Message, ToolCall};
        fn pending(
            log: &ChatEventLog,
            root: &str,
            execution: &str,
            request: &str,
        ) -> anyhow::Result<()> {
            let identity = EventIdentity::new("fixture-stream", root)?
                .with_conversation_id("c")?
                .with_message_id(root)?
                .with_execution_id(execution)?;
            let event = EventEnvelope::new(
                &identity,
                1,
                None,
                AgentEvent::ExecutionStatus(ExecutionStatus {
                    adapter_generated: false,
                    execution_id: execution.into(),
                    request_id: Some(request.into()),
                    sequence: 1,
                    phase: AgentPhase::Acting,
                    status: ExecutionStatusKind::ToolPending,
                    reason: None,
                }),
            )?;
            log.append(
                "w",
                Some("c"),
                root,
                ChatDriverEvent::Agent(Box::new(event)),
            )?;
            Ok(())
        }
        let directory = tempfile::tempdir()?;
        let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
        pending(&log, "old-root", "old-execution", "old-request")?;
        let identity = EventIdentity::new("fixture-stream", "old-root")?
            .with_conversation_id("c")?
            .with_message_id("old-root")?
            .with_execution_id("old-execution")?;
        let orphan = EventEnvelope::new(
            &identity,
            2,
            None,
            AgentEvent::ToolCall {
                call_id: "reused-call".into(),
                invocation: ToolInvocation {
                    requested_name: "shell".into(),
                    requested_args: serde_json::json!({}),
                    name: "shell".into(),
                    args: serde_json::json!({}),
                    rewrites: Vec::new(),
                },
            },
        )?;
        log.append(
            "w",
            Some("c"),
            "old-root",
            ChatDriverEvent::Agent(Box::new(orphan)),
        )?;
        let mut message = Message::assistant(String::new());
        message.assistant_blocks = Some(Vec::new());
        message.approved_assistant_blocks = Some(Vec::new());
        message.tool_calls = Some(vec![ToolCall {
            provider_source: None,
            id: "reused-call".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "shell".into(),
                arguments: "{}".into(),
            },
        }]);
        message.provider_response = Some(serde_json::from_value(
            serde_json::json!({"provider":"fixture", "protocol":"responses", "request_id":"new-request"}),
        )?);
        let original = log.native_history_publications("w", "c", &message)?;
        let view = project_native_history_publication(&message, "w", "c", &original)
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("native view absent"))?;
        assert!(
            view.turn_source.is_none(),
            "a unique old call is not the new model request"
        );
        pending(&log, "new-root", "new-execution", "new-request")?;
        log.native_history_publications("w", "c", &message)?;
        let original = log.native_history_publications("w", "c", &message)?;
        let view = project_native_history_publication(&message, "w", "c", &original)
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("native view absent"))?;
        assert_eq!(
            view.turn_source
                .as_ref()
                .map(|source| source.root_turn_id.as_str()),
            Some("new-root")
        );
        assert!(
            view.blocks.is_empty()
                && !view.final_answer_confirmed
                && view.execution_status.is_none()
        );
        let original_coverage = checkpoint_payload(&log, "w", "c", "coverage")
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("coverage missing"))?;
        let mut broken: PersistedCheckpoint<NativePublicationCoverage> =
            serde_json::from_value(original_coverage.clone())?;
        broken.state.tool_requests = None;
        let key = native_publication_key("tool-request-v1", &"new-request")?;
        let original_anchor = checkpoint_payload(&log, "w", "c", &key)
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("request anchor missing"))?;
        let broken_payload = serde_json::to_value(&broken)?;
        put_checkpoint_row(
            &log,
            "w",
            "c",
            "coverage",
            broken_payload.clone(),
            Some(broken.sequence),
        )
        .map_err(anyhow::Error::msg)?;
        delete_control_row(&log, "w", "c", &key).map_err(anyhow::Error::msg)?;
        drop(log);
        let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
        assert!(
            matches!(
                log.native_history_publications("w", "c", &message),
                Err(ChatEventLogError::NativeHistoryGap { .. })
            ),
            "missing current request coverage must not be repaired from historical events or another request"
        );
        assert!(
            checkpoint_payload(&log, "w", "c", &key)
                .map_err(anyhow::Error::msg)?
                .is_none()
        );
        assert_eq!(
            checkpoint_payload(&log, "w", "c", "coverage").map_err(anyhow::Error::msg)?,
            Some(broken_payload)
        );
        let mut incomplete: PersistedCheckpoint<NativePublicationCoverage> =
            serde_json::from_value(original_coverage)?;
        incomplete
            .state
            .tool_requests
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("request coverage missing"))?
            .first_observed_sequence = 2;
        put_checkpoint_row(
            &log,
            "w",
            "c",
            "coverage",
            serde_json::to_value(&incomplete)?,
            Some(incomplete.sequence),
        )
        .map_err(anyhow::Error::msg)?;
        put_checkpoint_row(
            &log,
            "w",
            "c",
            &key,
            original_anchor,
            Some(incomplete.sequence),
        )
        .map_err(anyhow::Error::msg)?;
        assert!(
            matches!(
                log.native_history_publications("w", "c", &message),
                Err(ChatEventLogError::NativeHistoryGap { .. })
            ),
            "an incomplete prefix cannot grant a source through a retained request anchor"
        );
        Ok(())
    }

    #[test]
    fn hitl_outcome_survives_cold_reopen_without_serializing_the_answer() -> anyhow::Result<()> {
        use crate::hitl::{
            HitlRequestIdentity, HitlRequestKind, HitlRequestOutcome, HitlRequestScope,
        };
        let directory = tempfile::tempdir()?;
        let identity = HitlRequestIdentity {
            request_id: "request".into(),
            response_target: "target".into(),
            kind: HitlRequestKind::Input,
            scope: HitlRequestScope {
                workspace_id: Some("w".into()),
                conversation_id: Some("c".into()),
                root_turn_id: Some("root".into()),
                turn_id: Some("turn".into()),
                ..Default::default()
            },
        };
        let outcome = HitlRequestOutcome::from_response(
            &echo_agent::human_loop::HumanLoopResponse::Text("PRIVATE_ANSWER".into()),
        );
        let event = ChatDriverEvent::HitlRequestReleased {
            identity: identity.clone(),
            outcome: Some(outcome),
        };
        assert!(!serde_json::to_string(&event)?.contains("PRIVATE_ANSWER"));
        {
            let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
            assert!(
                log.append(
                    "w",
                    Some("c"),
                    "root",
                    ChatDriverEvent::HitlRequestReleased {
                        identity: identity.clone(),
                        outcome: Some(HitlRequestOutcome::Approved),
                    }
                )
                .is_err()
            );
            log.append("w", Some("c"), "root", event)?;
        }
        let reopened = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
        let replay = reopened.replay("w", Some("c"), "root", 0)?;
        assert_eq!(replay.events.len(), 1);
        assert!(matches!(replay.events.first().map(|event| &event.payload),
            Some(ChatDriverEvent::HitlRequestReleased { identity: actual, outcome: Some(HitlRequestOutcome::Answered) }) if actual == &identity));
        Ok(())
    }

    #[test]
    fn historical_hitl_without_identity_keeps_payload_hash_through_real_journal_reopen()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let payloads = [
            serde_json::json!({"source":"approval_request","event":{"request_id":"reusable","tool_name":"read_file","args":{"path":"中文"},"prompt":"approve"}}),
            serde_json::json!({"source":"input_request","event":{"request_id":"reusable","prompt":"中文\n🙂"}}),
            serde_json::json!({"source":"selection_request","event":{"request_id":"reusable","prompt":"Choose","options":["继续"],"task_id":null,"context":null,"phase":null}}),
        ];
        let mut hashes = Vec::new();
        {
            let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
            for raw in &payloads {
                let event: ChatDriverEvent = serde_json::from_value(raw.clone())?;
                assert_eq!(serde_json::to_value(&event)?, *raw);
                hashes.push(log.append("w", Some("c"), "root", event)?.content_hash);
            }
        }
        let reopened = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
        let replay = reopened.replay("w", Some("c"), "root", 0)?;
        assert_eq!(replay.events.len(), payloads.len());
        for ((event, raw), hash) in replay.events.iter().zip(&payloads).zip(hashes) {
            assert_eq!(serde_json::to_value(&event.payload)?, *raw);
            assert_eq!(event.content_hash, hash);
        }
        Ok(())
    }
    #[test]
    fn paired_hitl_uses_current_continuation_turn_in_original_journal() -> anyhow::Result<()> {
        use crate::hitl::{HitlRequestIdentity, HitlRequestKind, HitlRequestScope};
        let directory = tempfile::tempdir()?;
        let identity = HitlRequestIdentity {
            request_id: "request".to_string(),
            response_target: "target".to_string(),
            kind: HitlRequestKind::Input,
            scope: HitlRequestScope {
                workspace_id: Some("w".to_string()),
                host_generation: Some("host".to_string()),
                conversation_id: Some("c".to_string()),
                root_turn_id: Some("root".to_string()),
                turn_id: Some("continuation".to_string()),
                ..Default::default()
            },
        };
        let hashes = {
            let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
            let request = ChatDriverEvent::InputRequest {
                request_id: "request".to_string(),
                identity: Some(identity.clone()),
                prompt: "中文\n🙂".to_string(),
            };
            let mut malformed = request.clone();
            if let ChatDriverEvent::InputRequest {
                identity: Some(identity),
                ..
            } = &mut malformed
            {
                identity.kind = HitlRequestKind::Approval;
            }
            assert!(log.append("w", Some("c"), "root", malformed).is_err());
            let mut malformed = request.clone();
            if let ChatDriverEvent::InputRequest { request_id, .. } = &mut malformed {
                *request_id = "foreign-id".to_string();
            }
            assert!(log.append("w", Some("c"), "root", malformed).is_err());
            assert!(
                log.append("foreign-workspace", Some("c"), "root", request.clone())
                    .is_err()
            );
            assert!(
                log.append("w", Some("foreign-conversation"), "root", request.clone())
                    .is_err()
            );
            assert!(
                log.append("w", Some("c"), "foreign-root", request.clone())
                    .is_err()
            );
            [
                log.append("w", Some("c"), "root", request)?.content_hash,
                log.append(
                    "w",
                    Some("c"),
                    "root",
                    ChatDriverEvent::HitlRequestReleased {
                        identity,
                        outcome: None,
                    },
                )?
                .content_hash,
            ]
        };
        let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
        let replay = log.replay("w", Some("c"), "root", 0)?;
        assert_eq!(replay.events.len(), 2);
        for (event, hash) in replay.events.iter().zip(hashes) {
            assert_eq!(event.turn_id, "continuation");
            assert_eq!(event.message_id, "root");
            assert_eq!(event.content_hash, hash);
        }
        Ok(())
    }

    use crate::tasks::task_runtime::command_cells::{
        CommandCellWatchAcknowledgement, CommandCellWatchReceipt, CommandCellWatchResult,
        CommandCellWatchState,
    };
    use crate::tasks::task_runtime::types::{
        BackgroundCellArtifactStatus, BackgroundCellPhase, BackgroundCellState,
        BackgroundCellTerminalCause,
    };
    use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity, ToolInvocation};
    use echo_agent::tools::ToolResult;

    #[derive(Default)]
    struct CapturingSink {
        journaled: Mutex<Vec<ChatEventEnvelope>>,
        tool_updates: Mutex<Vec<String>>,
    }

    impl crate::chat_driver::ChatSink for CapturingSink {
        fn on_event(&self, _event: ChatDriverEvent) -> bool {
            false
        }

        fn on_journaled_event(&self, envelope: ChatEventEnvelope) -> bool {
            self.journaled
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(envelope);
            true
        }

        fn on_tool_execution_projection(
            &self,
            update: &crate::tool_execution_projection::ToolExecutionProjectionUpdate,
        ) -> bool {
            self.tool_updates
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(update.summary.id.clone());
            true
        }
    }

    #[derive(Default)]
    struct RejectingJournaledSink {
        journaled_attempts: std::sync::atomic::AtomicUsize,
    }

    impl crate::chat_driver::ChatSink for RejectingJournaledSink {
        fn on_event(&self, _event: ChatDriverEvent) -> bool {
            false
        }

        fn on_journaled_event(&self, _envelope: ChatEventEnvelope) -> bool {
            self.journaled_attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            false
        }
    }

    fn tool_projection_update(
        id: &str,
    ) -> crate::tool_execution_projection::ToolExecutionProjectionUpdate {
        crate::tool_execution_projection::ToolExecutionProjectionUpdate {
            kind: crate::tool_execution_projection::ToolExecutionProjectionKind::Started,
            agent: "explorer".to_string(),
            summary: crate::tool_execution::ToolExecutionSummary {
                database_id: "fixture-database".into(),
                id: id.to_string(),
                call_id: "call-1".to_string(),
                owner: crate::tool_execution::ToolExecutionOwner::Subagent {
                    subagent_run_id: "subagent-1".to_string(),
                },
                workspace_id: "workspace-1".to_string(),
                conversation_id: Some("conversation-1".to_string()),
                run_id: Some("run-1".to_string()),
                name: "shell".to_string(),
                args_preview: "command=test".to_string(),
                display_detail: None,
                status: crate::tool_execution::ToolExecutionStatus::Running,
                started_at: 1,
                finished_at: None,
                duration_ms: None,
                detail_ref: "tool-execution://tool-1".to_string(),
            },
        }
    }

    fn native_progress_fixture(text: impl Into<String>, sequence: u64) -> AgentEvent {
        AgentEvent::AssistantMessage {
            block: echo_agent::agent::AssistantMessageBlock {
                provider_source: None,
                block_id: format!("eko-native-fixture-{sequence}"),
                request_id: "eko-native-fixture-request".to_string(),
                sequence,
                phase: echo_agent::agent::AssistantPhase::Commentary,
                delta: text.into(),
                complete: false,
                provider: Some("eko-native-test-fixture".to_string()),
                reasoning: None,
            },
        }
    }

    fn agent_event(turn: &str, sequence: u64, text: &str) -> Result<ChatDriverEvent, String> {
        let identity =
            EventIdentity::for_chat(Some("conversation-1".to_string()), turn, turn, None)
                .map_err(|error| error.to_string())?;
        EventEnvelope::new(
            &identity,
            sequence,
            None,
            native_progress_fixture(text, sequence),
        )
        .map(|event| ChatDriverEvent::Agent(Box::new(event)))
        .map_err(|error| error.to_string())
    }

    fn append_status(log: &ChatEventLog, status: &str) -> Result<(), String> {
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::TurnStatus {
                status: status.to_string(),
            },
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn segment_count(log: &ChatEventLog) -> Result<usize, String> {
        // 段文件已删除：保留读数为“当前会话保留的 change 行数”，语义同为
        // “有界可重放尾部”，并受 retained_change_rows() 约束。
        change_row_count(log, "workspace-1", "conversation-1")
    }

    fn recovered_pin_records(log: &ChatEventLog) -> Result<usize, String> {
        let stream = stream_id("workspace-1", Some("conversation-1"), "turn-1")
            .map_err(|error| error.to_string())?;
        let cached = log
            .stream_journal(&stream, false)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "stream is missing".to_string())?;
        let guard = lock_cached_stream(&cached);
        Ok(guard
            .as_ref()
            .ok_or_else(|| "stream authority is missing".to_string())?
            .pins
            .recovered_records)
    }

    fn command_cell_watch() -> CommandCellWatchResult {
        let now = Utc::now();
        CommandCellWatchResult {
            receipt: CommandCellWatchReceipt {
                execution_id: "await-execution".to_string(),
                watch_generation: 1,
                cell_id: "cell".to_string(),
                workspace_id: "workspace-1".to_string(),
                conversation_id: "conversation-1".to_string(),
                run_id: None,
                root_turn_id: "turn-1".to_string(),
                state: CommandCellWatchState::Settled,
                started_at: now,
                settled_at: Some(now),
            },
            cell: BackgroundCellState {
                cell_id: "cell".to_string(),
                name: "test".to_string(),
                command_hash: "sha256:test".to_string(),
                turn_id: Some("turn-1".to_string()),
                execution_id: Some("cell-execution".to_string()),
                call_id: Some("call".to_string()),
                phase: BackgroundCellPhase::Succeeded,
                terminal_cause: Some(BackgroundCellTerminalCause::Exited),
                terminal_message: None,
                exit_code: Some(0),
                artifact_status: BackgroundCellArtifactStatus::BelowThreshold,
                artifact_message: None,
                total_output_bytes: 2,
                output_truncated: false,
                output_excerpt: Some("ok".to_string()),
                artifact_path: None,
                artifact_sha256: None,
                started_at: now,
                finished_at: Some(now),
            },
        }
    }

    fn active_chat_cell(cell_id: &str) -> BackgroundCellState {
        let mut cell = command_cell_watch().cell;
        cell.cell_id = cell_id.to_string();
        cell.phase = BackgroundCellPhase::Running;
        cell.terminal_cause = None;
        cell.exit_code = None;
        cell.artifact_status = BackgroundCellArtifactStatus::Writing;
        cell.finished_at = None;
        cell
    }

    #[test]
    fn command_cell_watch_ready_requires_exact_stream_and_settled_generation() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let mutations: [fn(&mut CommandCellWatchResult); 3] = [
            |result: &mut CommandCellWatchResult| {
                result.receipt.workspace_id = "other-workspace".to_string();
            },
            |result: &mut CommandCellWatchResult| {
                result.receipt.conversation_id = "other-conversation".to_string();
            },
            |result: &mut CommandCellWatchResult| {
                result.receipt.root_turn_id = "other-turn".to_string();
            },
        ];
        for mutate in mutations {
            let mut result = command_cell_watch();
            mutate(&mut result);
            assert!(matches!(
                log.append(
                    "workspace-1",
                    Some("conversation-1"),
                    "turn-1",
                    ChatDriverEvent::CommandCellWatchReady {
                        result: Box::new(result),
                    },
                ),
                Err(ChatEventLogError::InvalidIdentity(_))
            ));
        }

        for result in [
            {
                let mut result = command_cell_watch();
                result.receipt.watch_generation = 0;
                result
            },
            {
                let mut result = command_cell_watch();
                result.receipt.state = CommandCellWatchState::Started;
                result.receipt.settled_at = None;
                result
            },
        ] {
            assert!(matches!(
                log.append(
                    "workspace-1",
                    Some("conversation-1"),
                    "turn-1",
                    ChatDriverEvent::CommandCellWatchReady {
                        result: Box::new(result),
                    },
                ),
                Err(ChatEventLogError::InvalidEvent(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn boot_recovery_closes_ordinary_chat_orphan_once() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("chat-events");
        let log = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellStarted {
                cell: Box::new(active_chat_cell("orphan-chat-cell")),
            },
        )
        .map_err(|error| error.to_string())?;
        drop(log);

        let restarted = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        assert_eq!(
            restarted
                .recover_orphan_command_cells()
                .map_err(|error| error.to_string())?,
            1
        );
        assert_eq!(
            restarted
                .recover_orphan_command_cells()
                .map_err(|error| error.to_string())?,
            0
        );
        let replay = restarted
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        let settled = replay
            .events
            .iter()
            .filter_map(|event| match &event.payload {
                ChatDriverEvent::CommandCellSettled { cell }
                    if cell.cell_id == "orphan-chat-cell" =>
                {
                    Some(cell.as_ref())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(settled.len(), 1);
        let cell = settled
            .first()
            .ok_or_else(|| "recovered Chat cell missing".to_string())?;
        assert_eq!(cell.phase, BackgroundCellPhase::Failed);
        assert_eq!(
            cell.terminal_cause,
            Some(BackgroundCellTerminalCause::Interrupted)
        );
        assert_eq!(cell.artifact_status, BackgroundCellArtifactStatus::Failed);
        Ok(())
    }

    #[test]
    fn live_terminal_wins_orphan_recovery_without_duplicate_terminal() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let pause = Arc::new((std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
        let log = Arc::new(
            ChatEventLog::open(
                temp.path().join("chat-events"),
                ChatEventRetention::default(),
            )
            .map_err(|error| error.to_string())?
            .with_orphan_recovery_pause(Arc::clone(&pause)),
        );
        let started = active_chat_cell("racing-chat-cell");
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellStarted {
                cell: Box::new(started.clone()),
            },
        )
        .map_err(|error| error.to_string())?;
        let recovering = Arc::clone(&log);
        let recovery = std::thread::spawn(move || recovering.recover_orphan_command_cells());
        pause.0.wait();

        let mut terminal = started;
        terminal.phase = BackgroundCellPhase::Succeeded;
        terminal.terminal_cause = Some(BackgroundCellTerminalCause::Exited);
        terminal.exit_code = Some(0);
        terminal.artifact_status = BackgroundCellArtifactStatus::BelowThreshold;
        terminal.finished_at = Some(Utc::now());
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellSettled {
                cell: Box::new(terminal),
            },
        )
        .map_err(|error| error.to_string())?;
        pause.1.wait();
        assert_eq!(
            recovery
                .join()
                .map_err(|_| "orphan recovery thread panicked".to_string())?
                .map_err(|error| error.to_string())?,
            0
        );
        let replay = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        let terminals = replay
            .events
            .iter()
            .filter_map(|event| match &event.payload {
                ChatDriverEvent::CommandCellSettled { cell }
                    if cell.cell_id == "racing-chat-cell" =>
                {
                    Some(cell.phase)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(terminals, vec![BackgroundCellPhase::Succeeded]);
        Ok(())
    }

    #[test]
    fn live_terminal_current_receipt_wins_orphan_after_the_history_window_is_gone()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let pause = Arc::new((std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
        let log = Arc::new(
            ChatEventLog::open(
                temp.path(),
                ChatEventRetention {
                    segment_rollover_bytes: 1,
                    max_segments: 1,
                    max_replay_events: 1,
                },
            )
            .map_err(|error| error.to_string())?
            .with_orphan_recovery_pause(Arc::clone(&pause)),
        );
        let started = active_chat_cell("pruned-racing-cell");
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellStarted {
                cell: Box::new(started.clone()),
            },
        )
        .map_err(|error| error.to_string())?;
        let recovering = Arc::clone(&log);
        let recovery = std::thread::spawn(move || recovering.recover_orphan_command_cells());
        pause.0.wait();
        let mut terminal = started;
        terminal.phase = BackgroundCellPhase::Succeeded;
        terminal.terminal_cause = Some(BackgroundCellTerminalCause::Exited);
        terminal.exit_code = Some(0);
        terminal.artifact_status = BackgroundCellArtifactStatus::BelowThreshold;
        terminal.finished_at = Some(Utc::now());
        let settled = log
            .append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::CommandCellSettled {
                    cell: Box::new(terminal.clone()),
                },
            )
            .map_err(|error| error.to_string())?;
        for _ in 0..3 {
            append_status(&log, "running")?;
        }
        let replay = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(replay.events.len(), 1);
        assert!(
            replay
                .retained_earliest_cursor
                .is_some_and(|floor| floor > settled.sequence)
        );
        assert!(
            !replay
                .events
                .iter()
                .any(|event| matches!(event.payload, ChatDriverEvent::CommandCellSettled { .. })),
            "fixture must remove the real terminal from both physical history and the replay window"
        );
        let before_head = replay.latest_cursor;
        pause.1.wait();
        assert_eq!(
            recovery
                .join()
                .map_err(|_| "orphan recovery thread panicked".to_string())?
                .map_err(|error| error.to_string())?,
            0
        );
        let current = log
            .store
            .get()
            .map_err(|error| error.to_string())?
            .conversation_control("workspace-1", "conversation-1", "pruned-racing-cell")
            .map_err(|error| error.to_string())?
            .ok_or("current terminal missing")?;
        let current: PersistedCommandCell =
            serde_json::from_value(current.payload).map_err(|error| error.to_string())?;
        assert_eq!(
            current.cell, terminal,
            "late orphan recovery cannot replace the live successful terminal"
        );
        assert_eq!(
            log.store
                .get()
                .map_err(|error| error.to_string())?
                .latest_change_position("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?,
            before_head,
            "no duplicate Interrupted fact may be committed"
        );
        Ok(())
    }

    #[test]
    fn orphan_recovery_rejects_a_deleted_and_recreated_scope_at_the_same_head() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let pause = Arc::new((std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
        let log = Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?
                .with_orphan_recovery_pause(Arc::clone(&pause)),
        );
        let old = active_chat_cell("same-cell");
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellStarted {
                cell: Box::new(old.clone()),
            },
        )
        .map_err(|error| error.to_string())?;
        let old_generation = log
            .store
            .get()
            .map_err(|error| error.to_string())?
            .current_generation("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        let recovering = Arc::clone(&log);
        let recovery = std::thread::spawn(move || recovering.recover_orphan_command_cells());
        pause.0.wait();
        log.remove_conversation("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        let mut replacement = old;
        replacement.command_hash = "new-command-owner".into();
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "replacement-turn",
            ChatDriverEvent::CommandCellStarted {
                cell: Box::new(replacement.clone()),
            },
        )
        .map_err(|error| error.to_string())?;
        assert_ne!(
            log.store
                .get()
                .map_err(|error| error.to_string())?
                .current_generation("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?,
            old_generation
        );
        assert_eq!(
            log.store
                .get()
                .map_err(|error| error.to_string())?
                .latest_change_position("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?,
            1
        );
        pause.1.wait();
        assert!(
            matches!(
                recovery
                    .join()
                    .map_err(|_| "orphan recovery thread panicked".to_string())?,
                Err(ChatEventLogError::NativeHistoryReadChanged)
            ),
            "an old captured recovery is not an admission to the replacement generation"
        );
        let current = log
            .store
            .get()
            .map_err(|error| error.to_string())?
            .conversation_control("workspace-1", "conversation-1", "same-cell")
            .map_err(|error| error.to_string())?
            .ok_or("replacement current cell missing")?;
        assert_eq!(current.status, "active");
        let current: PersistedCommandCell =
            serde_json::from_value(current.payload).map_err(|error| error.to_string())?;
        assert_eq!(current.root_turn_id, "replacement-turn");
        assert_eq!(current.cell, replacement);
        assert_eq!(
            log.store
                .get()
                .map_err(|error| error.to_string())?
                .latest_change_position("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?,
            1,
            "old recovery must not append any fact in the new scope"
        );
        Ok(())
    }

    #[test]
    fn orphan_recovery_rejects_a_deleted_scope_without_recreating_any_rows() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let pause = Arc::new((std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
        let log = Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?
                .with_orphan_recovery_pause(Arc::clone(&pause)),
        );
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellStarted {
                cell: Box::new(active_chat_cell("deleted-cell")),
            },
        )
        .map_err(|error| error.to_string())?;
        let recovering = Arc::clone(&log);
        let recovery = std::thread::spawn(move || recovering.recover_orphan_command_cells());
        pause.0.wait();
        log.remove_conversation("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        let store = log.store.get().map_err(|error| error.to_string())?;
        let existed_after_delete = store
            .scope_exists("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        let tables = [
            "echo_agent_chat_control",
            "echo_agent_chat_change",
            "echo_agent_chat_turn",
            "echo_agent_chat_publication",
        ];
        let rows_after_delete = tables
            .iter()
            .map(|table| scoped_row_count(&log, table, "workspace-1", "conversation-1"))
            .collect::<Result<Vec<_>, _>>()?;
        pause.1.wait();
        let result = recovery
            .join()
            .map_err(|_| "orphan recovery thread panicked".to_string())?;
        assert!(!existed_after_delete);
        assert_eq!(rows_after_delete, vec![0; tables.len()]);
        assert!(
            matches!(result, Err(ChatEventLogError::NativeHistoryReadChanged)),
            "a captured recovery cannot admit a new generation after deletion"
        );
        assert!(
            !store
                .scope_exists("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?,
            "rejected recovery must leave the deleted scope absent"
        );
        assert_eq!(
            store
                .current_generation("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?,
            None,
            "failed recovery must not materialize a new generation"
        );
        let rows_after_recovery = tables
            .iter()
            .map(|table| scoped_row_count(&log, table, "workspace-1", "conversation-1"))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            rows_after_recovery, rows_after_delete,
            "rejected recovery must leave every deleted current row and historical fact absent"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cold_and_cross_handle_recovery_decode_only_fixed_active_controls_with_100k_terminal_rows()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            temp.path(),
            ChatEventRetention::default(),
        )?);
        let address = ConversationInputAddress {
            workspace_id: "workspace-1".into(),
            conversation_id: "conversation-1".into(),
        };
        let payload =
            ConversationInputPayload::new("accurate retained terminal input".into(), Vec::new())?;
        let original = log
            .submit_conversation_input(address.clone(), "accurate-terminal".into(), payload.clone())
            .await?;
        log.cancel_conversation_input(original.identity.clone())
            .await?;
        let database = log.store.get()?.database().clone();
        write_business(&database, |connection| {
            let body = echo_agent::sqlite::put_json(
                connection,
                echo_agent::sqlite::CODEC_JSON,
                &serde_json::json!({"terminal_fixture":"must not be decoded as an active typed state"}),
            )?;
            let inserted=connection.execute("WITH RECURSIVE seq(n) AS(VALUES(0) UNION ALL SELECT n+1 FROM seq WHERE n+1<100000)
                INSERT INTO echo_agent_chat_control(control_id,workspace_id,conversation_id,turn_id,control_kind,status,revision,position,payload_content_id)
                SELECT printf('unrelated-terminal-%06d',n),?1,?2,NULL,
                    CASE n%4 WHEN 0 THEN 'queued_input' WHEN 1 THEN 'channel_delivery' WHEN 2 THEN 'command_cell' ELSE 'command_watch' END,
                    CASE n%4 WHEN 0 THEN 'cancelled' WHEN 1 THEN 'accepted' WHEN 2 THEN 'settled' ELSE 'acknowledged' END,
                    ?3,NULL,?4 FROM seq",echo_agent::sqlite::rusqlite::params![address.workspace_id,address.conversation_id,echo_agent::sqlite::encode_sequence(1).to_vec(),body]).map_err(|error|ChatEventLogError::Storage(error.to_string()))?;
            assert_eq!(inserted, 100000);
            Ok(())
        })?;
        assert!(
            log.store.get()?.active_control_scopes()?.is_empty(),
            "100k settled entities and their queue header are not startup work"
        );
        let cold = Arc::new(ChatEventLog::from_database(database.clone())?);
        assert!(
            cold.conversation_input_frontier(&address)
                .await?
                .items
                .is_empty()
        );
        assert_eq!(
            recovered_pin_records(&cold).map_err(anyhow::Error::msg)?,
            1,
            "only the current queue header is decoded with zero active inputs"
        );
        let duplicate = cold
            .submit_conversation_input(address.clone(), "accurate-terminal".into(), payload)
            .await?;
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.phase, ConversationInputPhase::Cancelled);
        let stream = stream_id(
            &address.workspace_id,
            Some(&address.conversation_id),
            &address.conversation_id,
        )?;
        let selected = cold
            .stream_journal(&stream, false)?
            .ok_or_else(|| anyhow::anyhow!("cold scope missing"))?;
        {
            let guard = lock_cached_stream(&selected);
            assert!(
                guard
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("cold authority missing"))?
                    .pins
                    .conversation_inputs
                    .is_empty(),
                "point-loaded terminal receipt is dropped from active cache while SQL remains authoritative"
            );
        }
        let active = log
            .submit_conversation_input(
                address.clone(),
                "one-active".into(),
                ConversationInputPayload::new("only one active input".into(), Vec::new())?,
            )
            .await?;
        assert_eq!(
            log.store.get()?.active_control_scopes()?.len(),
            1,
            "one active input discovers exactly its original scope"
        );
        assert_eq!(
            cold.conversation_input_frontier(&address)
                .await?
                .items
                .len(),
            1
        );
        assert_eq!(
            recovered_pin_records(&cold).map_err(anyhow::Error::msg)?,
            2,
            "head refresh decodes one active input and queue header, not the 100k terminal bodies"
        );
        log.append(
            &address.workspace_id,
            Some(&address.conversation_id),
            "unrelated-current-turn",
            ChatDriverEvent::TurnStatus {
                status: "running".into(),
            },
        )?;
        assert_eq!(
            cold.conversation_input_frontier(&address)
                .await?
                .items
                .len(),
            1
        );
        assert_eq!(recovered_pin_records(&cold).map_err(anyhow::Error::msg)?, 2);
        log.cancel_conversation_input(active.identity).await?;
        assert!(
            cold.conversation_input_frontier(&address)
                .await?
                .items
                .is_empty()
        );
        assert_eq!(recovered_pin_records(&cold).map_err(anyhow::Error::msg)?, 1);
        assert!(
            cold.submit_conversation_input(
                address.clone(),
                "unrelated-terminal-000000".into(),
                ConversationInputPayload::new(
                    "must fail closed if the explicitly requested terminal is invalid".into(),
                    Vec::new()
                )?
            )
            .await
            .is_err(),
            "ignoring unrequested terminal history during recovery is not permission to repair a corrupt selected terminal"
        );
        let unknown = crate::channel_delivery::ChannelDeliveryFact::Prepared {
            delivery_id: "one-unknown-effect".into(),
            text: "do not resend unknown".into(),
            destination: "original-peer".into(),
            is_hitl: false,
        };
        log.record_channel_delivery(
            "workspace-1",
            "conversation-1",
            "unknown-turn",
            unknown.clone(),
        )?;
        log.record_channel_delivery(
            "workspace-1",
            "conversation-1",
            "unknown-turn",
            crate::channel_delivery::ChannelDeliveryFact::Started {
                delivery_id: "one-unknown-effect".into(),
            },
        )?;
        log.record_channel_delivery(
            "workspace-1",
            "conversation-1",
            "unknown-turn",
            crate::channel_delivery::ChannelDeliveryFact::Unknown {
                delivery_id: "one-unknown-effect".into(),
            },
        )?;
        let with_unknown = ChatEventLog::from_database(database.clone())?;
        assert_eq!(
            with_unknown.channel_delivery_phase(
                "workspace-1",
                "conversation-1",
                "unknown-turn",
                "one-unknown-effect"
            )?,
            Some(crate::channel_delivery::ChannelDeliveryPhase::Unknown)
        );
        assert_eq!(
            recovered_pin_records(&with_unknown).map_err(anyhow::Error::msg)?,
            2,
            "unknown external effect stays active beside the queue header while 100k settled entities remain unloaded"
        );
        with_unknown.record_channel_delivery(
            "workspace-1",
            "conversation-1",
            "unknown-turn",
            unknown,
        )?;
        assert!(
            with_unknown
                .next_channel_delivery("workspace-1", "conversation-1", "unknown-turn")?
                .is_none(),
            "same original request cannot resend an UNKNOWN physical effect after cold recovery"
        );
        let plan = read_business(&database, |connection| {
            let mut statement = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {}", active_recovery_query()))
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
            let rows = statement
                .query_map(
                    echo_agent::sqlite::rusqlite::params![
                        address.workspace_id,
                        address.conversation_id,
                        "",
                        ""
                    ],
                    |row| row.get::<_, String>(3),
                )
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))
        })?;
        assert!(
            plan.iter()
                .filter(|detail| detail.contains("idx_chat_control_pending")
                    && detail.contains("status=?"))
                .count()
                >= 4,
            "all active entity partitions must constrain the real status index: {plan:?}"
        );
        Ok(())
    }

    #[test]
    fn rust_wire_model_losslessly_accepts_frontend_fixture() -> Result<(), String> {
        let fixture = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../web-frontend/src/fixtures/chat-event-envelope-v4.json"
        ));
        let expected: serde_json::Value =
            serde_json::from_str(fixture).map_err(|error| error.to_string())?;
        let envelopes: Vec<ChatEventEnvelope> =
            serde_json::from_value(expected.clone()).map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(envelopes).map_err(|error| error.to_string())?,
            expected
        );
        Ok(())
    }

    #[test]
    fn typed_round_trip_preserves_framework_envelope_and_cursor() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let log = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            agent_event("turn-1", 7, "你好")?,
        )
        .map_err(|error| error.to_string())?;
        append_status(&log, "completed")?;
        drop(log);

        let reopened = ChatEventLog::open(root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let replay = reopened
            .replay("workspace-1", Some("conversation-1"), "ignored", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(replay.latest_cursor, 2);
        let first = replay
            .events
            .first()
            .ok_or_else(|| "missing event".to_string())?;
        assert!(
            matches!(&first.payload, ChatDriverEvent::Agent(agent) if matches!(&agent.payload, AgentEvent::AssistantMessage { block } if block.delta == "你好"))
        );
        Ok(())
    }

    #[test]
    fn replay_cap_and_retained_gap_have_distinct_cursors() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(
            temp.path(),
            ChatEventRetention {
                segment_rollover_bytes: 1,
                max_segments: 2,
                max_replay_events: 2,
            },
        )
        .map_err(|error| error.to_string())?;
        for sequence in 1..=4 {
            log.append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                agent_event("turn-1", sequence, "delta")?,
            )
            .map_err(|error| error.to_string())?;
        }
        append_status(&log, "completed")?;
        let replay = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert!(replay.truncated);
        // retention keeps max_segments * max_replay_events = 4 rows (positions 2..=5);
        // the read itself is capped by max_replay_events = 2.
        assert_eq!(replay.retained_earliest_cursor, Some(2));
        assert_eq!(replay.returned_earliest_cursor, Some(4));
        assert_eq!(replay.latest_cursor, 5);
        assert_eq!(replay.events.len(), 2);
        Ok(())
    }

    #[test]
    fn cold_command_fact_receipt_rejects_ready_regression_after_acknowledgement()
    -> Result<(), String> {
        use crate::tasks::task_runtime::command_cells::{
            CommandCellWatchAcknowledgement, CommandCellWatchDeliveryOutcome,
        };
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(root.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let result = command_cell_watch();
        let ready = ChatDriverEvent::CommandCellWatchReady {
            result: Box::new(result.clone()),
        };
        let original = log
            .append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ready.clone(),
            )
            .map_err(|error| error.to_string())?;
        let acknowledgement = CommandCellWatchAcknowledgement {
            execution_id: result.receipt.execution_id,
            watch_generation: result.receipt.watch_generation,
            cell_id: result.receipt.cell_id,
            workspace_id: result.receipt.workspace_id,
            conversation_id: result.receipt.conversation_id,
            root_turn_id: result.receipt.root_turn_id,
            acknowledged_turn_id: "next-turn".into(),
            outcome: CommandCellWatchDeliveryOutcome::Drained,
        };
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellWatchDeliveryStarted {
                acknowledgement: acknowledgement.clone(),
            },
        )
        .map_err(|error| error.to_string())?;
        let ack = ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement };
        let acknowledged = log
            .append("workspace-1", Some("conversation-1"), "turn-1", ack.clone())
            .map_err(|error| error.to_string())?;
        drop(log);
        let log = ChatEventLog::open(root.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        assert_eq!(
            log.append("workspace-1", Some("conversation-1"), "turn-1", ready)
                .map_err(|error| error.to_string())?
                .event_id,
            original.event_id
        );
        assert_eq!(
            log.append("workspace-1", Some("conversation-1"), "turn-1", ack)
                .map_err(|error| error.to_string())?
                .event_id,
            acknowledged.event_id
        );
        assert!(
            log.pending_command_cell_watches("workspace-1", "conversation-1", "turn-1")
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn unacknowledged_command_cell_watch_pins_then_acknowledgement_converges() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(
            temp.path(),
            ChatEventRetention {
                segment_rollover_bytes: 1,
                max_segments: 1,
                max_replay_events: 1,
            },
        )
        .map_err(|error| error.to_string())?;
        let result = command_cell_watch();
        let event = || ChatDriverEvent::CommandCellWatchReady {
            result: Box::new(result.clone()),
        };
        let first = log
            .append("workspace-1", Some("conversation-1"), "turn-1", event())
            .map_err(|error| error.to_string())?;
        let duplicate = log
            .append("workspace-1", Some("conversation-1"), "turn-1", event())
            .map_err(|error| error.to_string())?;
        assert_eq!(first.event_id, duplicate.event_id);
        for _ in 0..3 {
            append_status(&log, "completed")?;
        }
        assert_eq!(
            segment_count(&log)?,
            1,
            "retention keeps one change row; the watch pin lives in chat_control and must survive it"
        );
        assert_eq!(
            log.pending_command_cell_watches("workspace-1", "conversation-1", "turn-1")
                .map_err(|error| error.to_string())?,
            vec![result.clone()]
        );
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellWatchAcknowledged {
                acknowledgement: CommandCellWatchAcknowledgement {
                    execution_id: result.receipt.execution_id,
                    watch_generation: result.receipt.watch_generation,
                    cell_id: result.receipt.cell_id,
                    workspace_id: result.receipt.workspace_id,
                    conversation_id: result.receipt.conversation_id,
                    root_turn_id: result.receipt.root_turn_id,
                    acknowledged_turn_id: "next-turn".to_string(),
                    outcome:
                        crate::tasks::task_runtime::command_cells::CommandCellWatchDeliveryOutcome::Drained,
                },
            },
        )
        .map_err(|error| error.to_string())?;
        assert_eq!(segment_count(&log)?, 1);
        assert!(
            log.pending_command_cell_watches("workspace-1", "conversation-1", "turn-1")
                .map_err(|error| error.to_string())?
                .is_empty(),
            "an acknowledged watch is no longer a pending delivery"
        );
        Ok(())
    }

    #[test]
    fn every_surface_journals_before_render_and_observes_saved_tools() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path().join("events"), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let tools = Arc::new(
            ToolExecutionRepository::open(temp.path().join("tools"))
                .map_err(|error| error.to_string())?,
        );
        let surfaces = [
            ChatSurface::Gui,
            ChatSurface::Tui,
            ChatSurface::Cli,
            ChatSurface::Channel,
            ChatSurface::Agent,
        ];
        for (offset, surface) in surfaces.into_iter().enumerate() {
            let captured = Arc::new(CapturingSink::default());
            let turn = format!("turn-{offset}");
            let sink = bind_surface_chat_sink(
                surface,
                captured.clone(),
                log.clone(),
                tools.clone(),
                "workspace-1",
                Some("conversation-1".to_string()),
                &turn,
            );
            assert!(sink.on_event(ChatDriverEvent::TurnStatus {
                status: "running".to_string(),
            }));
            let identity =
                EventIdentity::for_chat(Some("conversation-1".to_string()), &turn, &turn, None)
                    .map_err(|error| error.to_string())?;
            let call_id = format!("call-{offset}");
            let invocation = ToolInvocation {
                requested_name: "shell".to_string(),
                requested_args: serde_json::json!({"command": "requested"}),
                name: "sandbox_shell".to_string(),
                args: serde_json::json!({"command": "effective"}),
                rewrites: Vec::new(),
            };
            let owner = crate::tool_execution::ToolExecutionOwner::Chat {
                message_id: turn.clone(),
            };
            // The execution owner persists the attempt before notifications.
            // A surface only observes it; rendering cannot create a tool result.
            tools
                .project_start(
                    "workspace-1",
                    owner.clone(),
                    Some("conversation-1"),
                    identity.run_id.as_ref().map(|run_id| run_id.as_str()),
                    &call_id,
                    &invocation,
                )
                .map_err(|error| error.to_string())?;
            let call = EventEnvelope::new(
                &identity,
                1,
                None,
                AgentEvent::ToolCall {
                    call_id: call_id.clone(),
                    invocation,
                },
            )
            .map_err(|error| error.to_string())?;
            assert!(sink.on_event(ChatDriverEvent::Agent(Box::new(call))));
            let saved_result = ToolResult::success("done");
            tools
                .project_finish("workspace-1", &owner, &call_id, &saved_result)
                .map_err(|error| error.to_string())?;
            let result = EventEnvelope::new(
                &identity,
                2,
                None,
                AgentEvent::ToolResult {
                    call_id,
                    name: "sandbox_shell".to_string(),
                    result: saved_result,
                },
            )
            .map_err(|error| error.to_string())?;
            assert!(sink.on_event(ChatDriverEvent::Agent(Box::new(result))));
            assert_eq!(
                captured
                    .journaled
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .len(),
                3
            );
        }
        assert_eq!(
            log.replay("workspace-1", Some("conversation-1"), "ignored", 0)
                .map_err(|error| error.to_string())?
                .events
                .len(),
            surfaces.len().saturating_mul(3)
        );
        assert_eq!(
            tools
                .summaries_for_conversation("workspace-1", "conversation-1")
                .len(),
            surfaces.len()
        );
        Ok(())
    }

    #[test]
    fn projected_live_event_routes_once_to_each_exact_surface_turn() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path().join("events"), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let tools = Arc::new(
            ToolExecutionRepository::open(temp.path().join("tools"))
                .map_err(|error| error.to_string())?,
        );
        let gui = Arc::new(CapturingSink::default());
        let tui = Arc::new(CapturingSink::default());
        let other_turn = Arc::new(CapturingSink::default());
        let gui_bound = bind_surface_chat_sink(
            ChatSurface::Gui,
            gui.clone(),
            log.clone(),
            tools.clone(),
            "workspace-1",
            Some("conversation-1".to_string()),
            "turn-1",
        );
        let tui_bound = bind_surface_chat_sink(
            ChatSurface::Tui,
            tui.clone(),
            log.clone(),
            tools.clone(),
            "workspace-1",
            Some("conversation-1".to_string()),
            "turn-1",
        );
        let other_bound = bind_surface_chat_sink(
            ChatSurface::Cli,
            other_turn.clone(),
            log.clone(),
            tools,
            "workspace-1",
            Some("conversation-1".to_string()),
            "turn-2",
        );
        let envelope = log
            .append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::TurnStatus {
                    status: "running".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        let updates = vec![tool_projection_update("tool-1")];

        assert!(log.deliver_projected_event(&envelope, &updates));
        assert!(log.deliver_projected_event(&envelope, &updates));
        for sink in [&gui, &tui] {
            assert_eq!(
                sink.journaled
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .len(),
                1
            );
            assert_eq!(
                sink.tool_updates
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_slice(),
                ["tool-1"]
            );
        }
        assert!(
            other_turn
                .journaled
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        drop((gui_bound, tui_bound, other_bound));
        Ok(())
    }

    #[test]
    fn dropped_live_sink_is_pruned_without_delivery() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path().join("events"), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let tools = Arc::new(
            ToolExecutionRepository::open(temp.path().join("tools"))
                .map_err(|error| error.to_string())?,
        );
        {
            let sink = Arc::new(CapturingSink::default());
            let bound = bind_surface_chat_sink(
                ChatSurface::Gui,
                sink,
                log.clone(),
                tools,
                "workspace-1",
                Some("conversation-1".to_string()),
                "turn-1",
            );
            assert_eq!(log.live_sink_count(), 1);
            drop(bound);
        }
        assert_eq!(log.live_sink_count(), 0);
        Ok(())
    }

    #[test]
    fn failed_live_callback_does_not_rollback_committed_event() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path().join("events"), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let tools = Arc::new(
            ToolExecutionRepository::open(temp.path().join("tools"))
                .map_err(|error| error.to_string())?,
        );
        let rejecting = Arc::new(RejectingJournaledSink::default());
        let accepting = Arc::new(CapturingSink::default());
        let rejecting_bound = bind_surface_chat_sink(
            ChatSurface::Gui,
            rejecting.clone(),
            log.clone(),
            tools.clone(),
            "workspace-1",
            Some("conversation-1".to_string()),
            "turn-1",
        );
        let accepting_bound = bind_surface_chat_sink(
            ChatSurface::Tui,
            accepting.clone(),
            log.clone(),
            tools,
            "workspace-1",
            Some("conversation-1".to_string()),
            "turn-1",
        );
        let envelope = log
            .append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::TurnStatus {
                    status: "running".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;

        assert!(!log.deliver_projected_event(&envelope, &[]));
        assert_eq!(
            rejecting
                .journaled_attempts
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            accepting
                .journaled
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len(),
            1
        );
        assert_eq!(log.live_sink_count(), 1);
        assert_eq!(
            log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .events
                .len(),
            1
        );
        drop((rejecting_bound, accepting_bound));
        Ok(())
    }

    #[test]
    fn journaled_sink_does_not_rebroadcast_its_own_event() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path().join("events"), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let tools = Arc::new(
            ToolExecutionRepository::open(temp.path().join("tools"))
                .map_err(|error| error.to_string())?,
        );
        let producer = Arc::new(CapturingSink::default());
        let observer = Arc::new(CapturingSink::default());
        let producer_bound = bind_surface_chat_sink(
            ChatSurface::Gui,
            producer.clone(),
            log.clone(),
            tools.clone(),
            "workspace-1",
            Some("conversation-1".to_string()),
            "turn-1",
        );
        let observer_bound = bind_surface_chat_sink(
            ChatSurface::Tui,
            observer.clone(),
            log.clone(),
            tools,
            "workspace-1",
            Some("conversation-1".to_string()),
            "turn-1",
        );

        assert!(producer_bound.on_event(ChatDriverEvent::TurnStatus {
            status: "running".to_string(),
        }));
        assert_eq!(
            producer
                .journaled
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len(),
            1
        );
        assert!(
            observer
                .journaled
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        assert_eq!(
            log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .events
                .len(),
            1
        );
        drop(observer_bound);
        Ok(())
    }

    #[test]
    fn scoped_deletion_releases_authorities_and_preserves_other_workspace() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for (workspace, turn) in [("workspace-1", "turn-1"), ("workspace-2", "turn-2")] {
            log.append(
                workspace,
                Some("conversation-1"),
                turn,
                ChatDriverEvent::TurnStatus {
                    status: "completed".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        }
        log.remove_conversation("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        assert!(
            log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .events
                .is_empty()
        );
        assert_eq!(
            log.replay("workspace-2", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .events
                .len(),
            1
        );
        log.remove_workspace("workspace-2")
            .map_err(|error| error.to_string())?;
        assert!(
            log.replay("workspace-2", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .events
                .is_empty()
        );
        Ok(())
    }

    /// 表语义替代：原来用“替换 root/stream 符号链接”证明文件权威关闭失败。
    /// 现在唯一权威是业务表，等价失败面是“该表的 owner 不可用”：
    /// append/replay 必须报错，且绝不回退到第二个文件权威。
    #[test]
    fn missing_change_table_fails_closed_without_falling_back_to_a_file_authority()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let log = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        append_status(&log, "completed")?;
        let database = chat_database(&log)?;
        write_business(&database, |transaction| {
            transaction
                .execute("DROP TABLE echo_agent_chat_change", [])
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
            Ok(())
        })
        .map_err(|error| error.to_string())?;
        assert!(
            log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .is_err(),
            "a replay over a missing change table must surface the storage failure"
        );
        assert!(
            append_status(&log, "completed").is_err(),
            "an append over a missing change table must fail instead of writing elsewhere"
        );
        // 失败后仍不得出现第二条文件权威。
        let entries = std::fs::read_dir(&root)
            .map_err(|error| error.to_string())?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        assert!(
            entries
                .iter()
                .all(|name| name.to_string_lossy().contains("state.sqlite")),
            "no fallback file authority may be created after a storage failure: {entries:?}"
        );
        Ok(())
    }

    /// 表语义替代：文件日志的 `Flush`/`SyncData` 与 barrier 降级分类已删除。
    /// 现在每个 append 本身就是一次已提交的 SQLite 事务，这就是唯一耐久屏障：
    /// append 返回 Ok 后，另一个 owner 立即能读到同一行，无需再刷文件尾部。
    #[test]
    fn committed_append_is_the_durability_barrier_for_another_owner() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let writer = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let observer = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let committed = writer
            .append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::TurnStatus {
                    status: "completed".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        // 不 drop writer、不 reopen、不刷任何文件：事务提交就是耐久点。
        let replay = observer
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(replay.latest_cursor, committed.sequence);
        assert_eq!(
            replay
                .events
                .first()
                .map(|event| (event.event_id.as_str(), event.content_hash.as_str())),
            Some((committed.event_id.as_str(), committed.content_hash.as_str())),
            "the committed change row is immediately visible to an independent owner"
        );
        Ok(())
    }

    #[test]
    fn outer_content_hash_is_stable_across_unordered_payload_maps() -> Result<(), String> {
        let fixture = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../web-frontend/src/fixtures/chat-event-envelope-v4.json"
        ));
        let mut fixture: serde_json::Value =
            serde_json::from_str(fixture).map_err(|error| error.to_string())?;
        let metadata = fixture
            .pointer_mut("/1/payload/event/payload/data/result/metadata")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| "tool-result metadata fixture missing".to_string())?;
        for key in ["zeta", "alpha", "gamma", "beta"] {
            metadata.insert(key.to_string(), serde_json::Value::String(key.to_string()));
        }
        let payload = fixture
            .pointer("/1/payload")
            .cloned()
            .ok_or_else(|| "tool-result payload fixture missing".to_string())?;
        let first: ChatDriverEvent =
            serde_json::from_value(payload.clone()).map_err(|error| error.to_string())?;
        let second: ChatDriverEvent =
            serde_json::from_value(payload).map_err(|error| error.to_string())?;
        let timestamp = DateTime::parse_from_rfc3339("2026-08-16T00:00:01Z")
            .map_err(|error| error.to_string())?
            .with_timezone(&Utc);
        let hash = |payload: &ChatDriverEvent| {
            envelope_content_hash(EnvelopeIntegrity {
                schema_version: CHAT_EVENT_SCHEMA_VERSION,
                sequence: 2,
                stream_id: r#"["workspace-1","fixture-conversation"]"#,
                workspace_id: "workspace-1",
                conversation_id: Some("fixture-conversation"),
                root_turn_id: "fixture-message",
                turn_id: "fixture-turn",
                message_id: "fixture-message",
                timestamp,
                payload,
            })
        };
        assert_eq!(
            hash(&first).map_err(|error| error.to_string())?,
            hash(&second).map_err(|error| error.to_string())?
        );
        Ok(())
    }

    #[test]
    fn workspace_isolation_and_cross_conversation_rejection_hold() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        // `turn_id` is the turn identity (global); the same conversation id in two
        // workspaces still needs its own root turn.
        for (workspace, turn) in [("workspace-a", "turn-a"), ("workspace-b", "turn-b")] {
            log.append(
                workspace,
                Some("conversation-1"),
                turn,
                agent_event(turn, 1, workspace)?,
            )
            .map_err(|error| error.to_string())?;
        }
        assert_eq!(
            log.replay("workspace-a", Some("conversation-1"), "turn-a", 0)
                .map_err(|error| error.to_string())?
                .events
                .len(),
            1
        );
        assert_eq!(
            log.replay("workspace-b", Some("conversation-1"), "turn-b", 0)
                .map_err(|error| error.to_string())?
                .events
                .len(),
            1
        );
        assert!(matches!(
            log.append(
                "workspace-a",
                Some("conversation-2"),
                "turn-a",
                agent_event("turn-a", 2, "wrong conversation")?,
            ),
            Err(ChatEventLogError::InvalidIdentity(_))
        ));
        Ok(())
    }

    /// 表语义替代：原来把非法事实直接 append 进文件 journal。现在等价的
    /// 非法持久化行是 hash 合法但 payload 违反 domain 校验的 `chat_change` 行。
    #[test]
    fn invalid_nested_schema_and_turn_status_fail_on_append_and_replay() -> Result<(), String> {
        for invalid_kind in ["framework_schema", "turn_status"] {
            let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
            let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?;
            let mut invalid = if invalid_kind == "framework_schema" {
                agent_event("turn-1", 1, "invalid")?
            } else {
                ChatDriverEvent::TurnStatus {
                    status: "future_terminal".to_string(),
                }
            };
            if let ChatDriverEvent::Agent(envelope) = &mut invalid {
                envelope.schema_version =
                    echo_agent::agent::AGENT_EVENT_SCHEMA_VERSION.saturating_add(1);
            }
            // 正常写入路径必须拒绝非法事实。
            assert!(matches!(
                log.append(
                    "workspace-1",
                    Some("conversation-1"),
                    "turn-1",
                    invalid.clone(),
                ),
                Err(ChatEventLogError::InvalidEvent(_))
            ));
            assert_eq!(
                change_row_count(&log, "workspace-1", "conversation-1")?,
                0,
                "a rejected append must not leave a change row"
            );

            // 直接落一条同类非法行，读路径必须报错而不是接受或补造。
            inject_change_row(&log, "workspace-1", "conversation-1", invalid)?;
            let read = log.replay("workspace-1", Some("conversation-1"), "turn-1", 0);
            assert!(
                matches!(
                    read,
                    Err(ChatEventLogError::Storage(_) | ChatEventLogError::InvalidEvent(_))
                ),
                "an invalid persisted change must fail the read, got {read:?}"
            );
            drop(log);
            let reopened = ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?;
            assert!(
                matches!(
                    reopened.replay("workspace-1", Some("conversation-1"), "turn-1", 0),
                    Err(ChatEventLogError::Storage(_) | ChatEventLogError::InvalidEvent(_))
                ),
                "a cold reopen must also reject the invalid persisted change"
            );
        }
        Ok(())
    }

    #[test]
    fn persistence_failure_never_reaches_renderer() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let log = Arc::new(
            ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        // 文件日志时代用“把 root 换成普通文件”制造持久化失败；现在权威是业务表，
        // 等价的真实失败是 change 表不可用（表被删/owner 失效）。
        let database = chat_database(&log)?;
        write_business(&database, |transaction| {
            transaction
                .execute("DROP TABLE echo_agent_chat_change", [])
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
            Ok(())
        })
        .map_err(|error| error.to_string())?;
        let captured = Arc::new(CapturingSink::default());
        let tools = Arc::new(
            ToolExecutionRepository::open(temp.path().join("tools"))
                .map_err(|error| error.to_string())?,
        );
        let sink = bind_surface_chat_sink(
            ChatSurface::Gui,
            captured.clone(),
            log,
            tools,
            "workspace-1",
            Some("conversation-1".to_string()),
            "turn-1",
        );
        assert!(!sink.on_event(ChatDriverEvent::TurnStatus {
            status: "running".to_string(),
        }));
        assert!(
            captured
                .journaled
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn one_locked_stream_does_not_block_another_conversation() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        log.append(
            "workspace-1",
            Some("blocked"),
            "blocked-turn",
            ChatDriverEvent::TurnStatus {
                status: "running".to_string(),
            },
        )
        .map_err(|error| error.to_string())?;
        let blocked_id = stream_id("workspace-1", Some("blocked"), "blocked-turn")
            .map_err(|error| error.to_string())?;
        let blocked = log
            .stream_journal(&blocked_id, false)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "blocked stream missing".to_string())?;
        let blocked_guard = lock_cached_stream(&blocked);
        let free_log = Arc::clone(&log);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let result = free_log
                .append(
                    "workspace-1",
                    Some("free"),
                    "free-turn",
                    ChatDriverEvent::TurnStatus {
                        status: "running".to_string(),
                    },
                )
                .map(|_| ())
                .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|error| format!("independent stream blocked: {error}"))??;
        drop(blocked_guard);
        handle
            .join()
            .map_err(|_| "independent stream thread failed".to_string())?;
        Ok(())
    }

    #[test]
    fn incremental_pin_projection_does_not_rescan_pinned_history() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let retention = ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 1,
            max_replay_events: 1,
        };
        let log = ChatEventLog::open(&root, retention).map_err(|error| error.to_string())?;
        let result = command_cell_watch();
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellWatchReady {
                result: Box::new(result),
            },
        )
        .map_err(|error| error.to_string())?;
        for _ in 0..4 {
            append_status(&log, "completed")?;
        }
        drop(log);

        let reopened = ChatEventLog::open(root, retention).map_err(|error| error.to_string())?;
        assert_eq!(
            reopened
                .pending_command_cell_watches("workspace-1", "conversation-1", "turn-1")
                .map_err(|error| error.to_string())?
                .len(),
            1
        );
        let recovered_once = recovered_pin_records(&reopened)?;
        assert!(recovered_once > 0);
        for _ in 0..12 {
            append_status(&reopened, "completed")?;
            assert_eq!(
                reopened
                    .pending_command_cell_watches("workspace-1", "conversation-1", "turn-1")
                    .map_err(|error| error.to_string())?
                    .len(),
                1
            );
        }
        assert_eq!(recovered_pin_records(&reopened)?, recovered_once);
        Ok(())
    }

    #[test]
    fn two_handles_share_pins_idempotency_deletion_and_recreation() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let first = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let second = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let mismatched = ChatEventLog::open(
            &root,
            ChatEventRetention {
                segment_rollover_bytes: 1,
                ..ChatEventRetention::default()
            },
        )
        .map_err(|error| error.to_string())?;
        assert!(
            mismatched
                .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .events
                .is_empty()
        );

        let result = command_cell_watch();
        let ready = || ChatDriverEvent::CommandCellWatchReady {
            result: Box::new(result.clone()),
        };
        let original = first
            .append("workspace-1", Some("conversation-1"), "turn-1", ready())
            .map_err(|error| error.to_string())?;
        // 同一 handle 内重放同一事实必须回原回执（进程内 fold 记录 fact key）。
        let replay_same_handle = first
            .append("workspace-1", Some("conversation-1"), "turn-1", ready())
            .map_err(|error| error.to_string())?;
        assert_eq!(
            original.event_id, replay_same_handle.event_id,
            "an identical control fact replayed by the same owner must return its committed receipt"
        );
        // 另一个 handle 的 fold 由当前 control 行恢复，不保留原 fact key：事实本身
        // 仍然是幂等的（一条 control 行、一条待投递），但会留下自己的 change 行。
        let _duplicate = second
            .append("workspace-1", Some("conversation-1"), "turn-1", ready())
            .map_err(|error| error.to_string())?;
        assert_eq!(
            control_row_count(
                &second,
                "workspace-1",
                "conversation-1",
                CHAT_CONTROL_COMMAND_WATCH
            )?,
            1,
            "a duplicated control fact must not create a second current control row"
        );
        assert_eq!(
            second
                .pending_command_cell_watches("workspace-1", "conversation-1", "turn-1")
                .map_err(|error| error.to_string())?
                .len(),
            1,
            "a duplicated control fact must not become a second delivery"
        );
        let mut conflicting = result;
        conflicting.cell.output_excerpt = Some("conflict".to_string());
        assert!(matches!(
            second.append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::CommandCellWatchReady {
                    result: Box::new(conflicting),
                },
            ),
            Err(ChatEventLogError::InvalidEvent(_))
        ));

        first
            .remove_conversation("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        assert!(
            second
                .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .events
                .is_empty()
        );
        second
            .append(
                "workspace-1",
                Some("conversation-1"),
                "turn-new",
                ChatDriverEvent::TurnStatus {
                    status: "completed".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        assert_eq!(
            first
                .replay("workspace-1", Some("conversation-1"), "turn-new", 0)
                .map_err(|error| error.to_string())?
                .events
                .len(),
            1
        );
        Ok(())
    }

    /// 表语义替代：原来用 `with_deletion_pause` 的共享 barrier 证明删除与重开
    /// 互斥。文件 pause 钩子已随文件权威删除；现在等价保证是“单事务删除 +
    /// 并发追加”的最终状态一致性：不允许留下半删除的旧事实，也不允许追加
    /// 事实无对应行地消失。
    #[test]
    fn concurrent_deletion_and_append_leave_no_torn_state() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let first = Arc::new(
            ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let second = Arc::new(
            ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let before = first
            .append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::TurnStatus {
                    status: "completed".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        let start = Arc::new(std::sync::Barrier::new(3));
        let deleting = {
            let log = Arc::clone(&first);
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                log.remove_conversation("workspace-1", "conversation-1")
                    .map_err(|error| error.to_string())
            })
        };
        let appending = {
            let log = Arc::clone(&second);
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                log.append(
                    "workspace-1",
                    Some("conversation-1"),
                    "turn-race",
                    ChatDriverEvent::TurnStatus {
                        status: "running".to_string(),
                    },
                )
                .map_err(|error| error.to_string())
            })
        };
        start.wait();
        deleting
            .join()
            .map_err(|_| "deletion thread failed".to_string())??;
        let raced = appending
            .join()
            .map_err(|_| "append thread failed".to_string())?;
        let replay = first
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert!(
            !replay
                .events
                .iter()
                .any(|event| event.event_id == before.event_id),
            "the pre-delete fact must not survive a completed deletion"
        );
        match raced {
            Ok(envelope) => {
                let surviving = replay
                    .events
                    .iter()
                    .map(|event| event.event_id.clone())
                    .collect::<Vec<_>>();
                if surviving.is_empty() {
                    // The deletion committed after the append: the whole
                    // conversation is gone, including the new fact.
                    assert_eq!(
                        change_row_count(&first, "workspace-1", "conversation-1")?,
                        0,
                        "a deletion after the append leaves no row behind"
                    );
                } else {
                    assert_eq!(
                        surviving,
                        vec![envelope.event_id],
                        "a post-deletion append is the only surviving fact"
                    );
                    assert_eq!(
                        change_row_count(&first, "workspace-1", "conversation-1")?,
                        1,
                        "the surviving fact has exactly its own change row"
                    );
                }
            }
            Err(_) => {
                assert!(
                    replay.events.is_empty(),
                    "a rejected racing append leaves no partial fact"
                );
                assert_eq!(
                    change_row_count(&first, "workspace-1", "conversation-1")?,
                    0,
                    "a rejected racing append leaves no change row"
                );
                assert_eq!(
                    table_row_count(&first, "echo_agent_chat_turn")?,
                    0,
                    "a rejected racing append leaves no turn row"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn direct_conversation_deletion_ignores_unrelated_corrupt_stream() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let log = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        append_status(&log, "completed")?;
        inject_corrupt_change_row(&log, "workspace-1", "conversation-corrupt")?;
        log.remove_conversation("workspace-1", "conversation-1")
            .map_err(|error| error.to_string())?;
        assert!(
            change_row_count(&log, "workspace-1", "conversation-1")? == 0,
            "the selected conversation rows must be gone"
        );
        assert_eq!(
            change_row_count(&log, "workspace-1", "conversation-corrupt")?,
            1,
            "an unrelated corrupt conversation row must not be touched by a scoped deletion"
        );
        Ok(())
    }

    #[tokio::test]
    async fn command_cell_watch_recovery_ignores_unrelated_corrupt_stream() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let log = Arc::new(
            ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let result = command_cell_watch();
        let acknowledgement = CommandCellWatchAcknowledgement {
            execution_id: result.receipt.execution_id.clone(),
            watch_generation: result.receipt.watch_generation,
            cell_id: result.receipt.cell_id.clone(),
            workspace_id: result.receipt.workspace_id.clone(),
            conversation_id: result.receipt.conversation_id.clone(),
            root_turn_id: result.receipt.root_turn_id.clone(),
            acknowledged_turn_id: "recovery-turn".to_string(),
            outcome: crate::tasks::task_runtime::command_cells::CommandCellWatchDeliveryOutcome::OutcomeUnknown,
        };
        for event in [
            ChatDriverEvent::CommandCellWatchReady {
                result: Box::new(result),
            },
            ChatDriverEvent::CommandCellWatchDeliveryStarted {
                acknowledgement: acknowledgement.clone(),
            },
        ] {
            log.append("workspace-1", Some("conversation-1"), "turn-1", event)
                .map_err(|error| error.to_string())?;
        }
        inject_corrupt_change_row(&log, "workspace-1", "conversation-corrupt")?;

        assert_eq!(
            log.settle_all_started_command_cell_watch_deliveries_async()
                .await
                .map_err(|error| error.to_string())?,
            1
        );
        let replay = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert!(replay.events.iter().any(|event| matches!(
            &event.payload,
            ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement: actual }
                if actual == &acknowledgement
        )));
        Ok(())
    }

    #[test]
    fn conversation_watch_scan_ignores_unrelated_corrupt_stream() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let log = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let expected = command_cell_watch();
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::CommandCellWatchReady {
                result: Box::new(expected.clone()),
            },
        )
        .map_err(|error| error.to_string())?;
        inject_corrupt_change_row(&log, "workspace-1", "conversation-corrupt-2")?;

        assert_eq!(
            log.pending_command_cell_watches_for_conversation("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?,
            vec![expected]
        );
        Ok(())
    }

    /// 表语义替代：原来交换两个 stream 目录，证明按选中 identity 校验失败。
    /// 现在等价的损坏面是“行地址与其 payload 身份不符”：把 b 的 change 行
    /// 改指向 a 的 stream/conversation，读 b 时必须报身份不符而不是静默接受。
    #[test]
    fn swapped_stream_address_fails_selected_identity_validation() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let log = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for (conversation, turn) in [("conversation-a", "turn-a"), ("conversation-b", "turn-b")] {
            log.append(
                "workspace-1",
                Some(conversation),
                turn,
                ChatDriverEvent::TurnStatus {
                    status: "completed".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        }
        // 交换后的行：地址在 conversation-a，payload 身份仍是 conversation-b。
        inject_change_row_at(
            &log,
            ("workspace-1", "conversation-a"),
            ("workspace-1", "conversation-b"),
            2,
            ChatDriverEvent::TurnStatus {
                status: "running".to_string(),
            },
        )?;
        let read = log.replay("workspace-1", Some("conversation-a"), "turn-1", 0);
        assert!(
            matches!(read, Err(ChatEventLogError::Storage(_))),
            "a change row served under another conversation address must be rejected, got {read:?}"
        );
        Ok(())
    }

    #[test]
    fn two_handle_lru_bounds_strong_caches_and_recovers_evicted_pins() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let first = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let second = ChatEventLog::open(&root, ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        // 进程内 registry 已随文件权威删除；现在只剩有界 stream 缓存，
        // 且每个会话的 control 行仍是独立耐久权威。
        for index in 1..=(MAX_CACHED_STREAMS + 16) {
            let conversation = format!("conversation-{index}");
            let turn = format!("turn-{index}");
            first
                .append(
                    "workspace-lru",
                    Some(&conversation),
                    &turn,
                    ChatDriverEvent::TurnStatus {
                        status: "completed".to_string(),
                    },
                )
                .map_err(|error| error.to_string())?;
            second
                .replay("workspace-lru", Some(&conversation), &turn, 0)
                .map_err(|error| error.to_string())?;
        }
        assert!(first.streams.len() <= MAX_CACHED_STREAMS);
        assert!(second.streams.len() <= MAX_CACHED_STREAMS);
        // 缓存淘汰不丢耐久行：任一被淘汰会话仍可从表重建。
        let evicted = "conversation-1";
        let replay = second
            .replay("workspace-lru", Some(evicted), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(replay.latest_cursor, 1);
        assert_eq!(replay.events.len(), 1);
        Ok(())
    }

    /// 表语义替代：`barrier_pending` 债务字段已随文件 barrier 删除。
    /// 现在 append 的 commit 就是屏障，没有“待补 barrier 的 pin”可保护；
    /// 该用例改证“缓存淘汰永不丢耐久 control 行”。
    #[test]
    fn evicted_stream_cache_never_drops_durable_control_rows() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        append_status(&log, "completed")?;
        let protected = stream_id("workspace-1", Some("conversation-1"), "turn-1")
            .map_err(|error| error.to_string())?;
        let cached = log
            .stream_journal(&protected, false)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "protected stream missing".to_string())?;
        drop(cached);
        for index in 0..=(MAX_CACHED_STREAMS + 8) {
            let conversation = format!("pressure-{index}");
            let turn = format!("pressure-turn-{index}");
            log.append(
                "workspace-1",
                Some(&conversation),
                &turn,
                ChatDriverEvent::TurnStatus {
                    status: "completed".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        }
        assert!(log.streams.len() <= MAX_CACHED_STREAMS);
        let replay = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            replay.latest_cursor, 1,
            "the pruned in-memory cache must be rebuilt from the durable row set"
        );
        Ok(())
    }

    #[test]
    fn concurrent_first_open_across_two_handles_assigns_one_exact_sequence() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("events");
        let first = Arc::new(
            ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let second = Arc::new(
            ChatEventLog::open(&root, ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let start = Arc::new(std::sync::Barrier::new(33));
        let mut handles = Vec::new();
        for index in 0..32 {
            let log = if index % 2 == 0 {
                Arc::clone(&first)
            } else {
                Arc::clone(&second)
            };
            let start = Arc::clone(&start);
            handles.push(std::thread::spawn(move || {
                start.wait();
                let mut result = command_cell_watch();
                result.receipt.execution_id = format!("command_cell_watch-{index}");
                result.receipt.cell_id = format!("cell-{index}");
                result.cell.cell_id = format!("cell-{index}");
                log.append(
                    "workspace-1",
                    Some("conversation-1"),
                    "turn-1",
                    ChatDriverEvent::CommandCellWatchReady {
                        result: Box::new(result),
                    },
                )
                .map_err(|error| error.to_string())
            }));
        }
        start.wait();
        let mut envelopes = Vec::new();
        for handle in handles {
            envelopes.push(
                handle
                    .join()
                    .map_err(|_| "concurrent append thread failed".to_string())??,
            );
        }
        let mut sequences = envelopes
            .iter()
            .map(|envelope| envelope.sequence)
            .collect::<Vec<_>>();
        sequences.sort_unstable();
        assert_eq!(sequences, (1_u64..=32).collect::<Vec<_>>());
        assert_eq!(
            envelopes
                .iter()
                .map(|envelope| envelope.event_id.as_str())
                .collect::<HashSet<_>>()
                .len(),
            32
        );
        assert_eq!(
            second
                .pending_command_cell_watches("workspace-1", "conversation-1", "turn-1")
                .map_err(|error| error.to_string())?
                .len(),
            32
        );
        Ok(())
    }
    fn native_history_test_message() -> Result<(echo_agent::llm::types::Message, AgentEvent), String>
    {
        use echo_agent::agent::{AssistantMessageBlock, AssistantPhase};
        let block = AssistantMessageBlock {
            provider_source: None,
            block_id: "history-block".into(),
            request_id: "history-request".into(),
            sequence: 0,
            phase: AssistantPhase::Commentary,
            delta: "原批准进度🙂".into(),
            complete: true,
            provider: None,
            reasoning: None,
        };
        let mut message = echo_agent::llm::types::Message::assistant(block.delta.clone());
        message.assistant_blocks = Some(vec![block.clone()]);
        message.approved_assistant_blocks = Some(vec![block.clone()]);
        Ok((message, AgentEvent::AssistantMessage { block }))
    }

    fn append_native_history_test_event(
        log: &ChatEventLog,
        sequence: u64,
        event: AgentEvent,
    ) -> Result<ChatEventEnvelope, String> {
        let identity = EventIdentity::new("history-stream", "turn-1")
            .map_err(|error| error.to_string())?
            .with_conversation_id("conversation-1")
            .map_err(|error| error.to_string())?
            .with_message_id("turn-1")
            .map_err(|error| error.to_string())?
            .with_execution_id("history-execution")
            .map_err(|error| error.to_string())?;
        let event = EventEnvelope::new(&identity, sequence, None, event)
            .map_err(|error| error.to_string())?;
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "turn-1",
            ChatDriverEvent::Agent(Box::new(event)),
        )
        .map_err(|error| error.to_string())
    }

    #[test]
    fn native_history_no_prune_safe_point_defers_projection_but_preserves_original_journal()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let (message, event) = native_history_test_message()?;
        let original = append_native_history_test_event(&log, 1, event)?;
        #[cfg(feature = "test-utils")]
        let observer = native_history_perf_io::Observation::begin(temp.path().to_path_buf())?;
        let safe_point = log
            .append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::TurnStatus {
                    status: "completed".into(),
                },
            )
            .map_err(|error| error.to_string())?;
        #[cfg(feature = "test-utils")]
        {
            let counts = observer.finish()?;
            eprintln!(
                "native-history no-prune I/O attempts/results: {}",
                serde_json::to_string(&counts).map_err(|error| error.to_string())?
            );
            assert!(
                counts
                    .get("coverage_save")
                    .is_none_or(|count| count.attempted == 0),
                "无retention工作时不得为safe point保存派生coverage"
            );
        }
        // 未裁剪时不生成派生 projection：表语义下没有 `native_checkpoint` 行。
        assert!(
            control_row_count(
                &log,
                "workspace-1",
                "conversation-1",
                CHAT_CONTROL_NATIVE_CHECKPOINT
            )? > 0,
            "append 同事务提交当前 publication/coverage，不等待首次历史读取"
        );
        let original_records = vec![original.clone(), safe_point.clone()];
        let live = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(live.retained_earliest_cursor, Some(1));
        assert_eq!(live.latest_cursor, safe_point.sequence);
        assert_eq!(
            serde_json::to_value(&live.events).map_err(|error| error.to_string())?,
            serde_json::to_value(&original_records).map_err(|error| error.to_string())?
        );
        drop(log);
        let cold = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let cold_records = cold
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(&cold_records.events).map_err(|error| error.to_string())?,
            serde_json::to_value(&original_records).map_err(|error| error.to_string())?
        );
        let native = cold
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(&native).map_err(|error| error.to_string())?,
            serde_json::to_value(vec![original]).map_err(|error| error.to_string())?
        );
        Ok(())
    }

    #[test]
    fn native_history_checkpoint_preserves_exact_records_after_real_prune_and_cold_reopen()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let retention = ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 2,
            max_replay_events: 4,
        };
        let (message, event) = native_history_test_message()?;
        let log = ChatEventLog::open(temp.path(), retention).map_err(|error| error.to_string())?;
        let original = append_native_history_test_event(&log, 1, event)?;
        // 先由真实读取把派生 publication 覆盖写进 `chat_control` 当前行，
        // 再让 retention 裁掉原 change 行（表语义下的“prune 前已 checkpoint”）。
        let before_prune = log
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(&before_prune).map_err(|error| error.to_string())?,
            serde_json::to_value(vec![original.clone()]).map_err(|error| error.to_string())?
        );
        assert!(
            control_row_count(
                &log,
                "workspace-1",
                "conversation-1",
                CHAT_CONTROL_NATIVE_CHECKPOINT
            )? > 0,
            "prune 前必须把派生 publication 覆盖写进 chat_control 当前行"
        );
        for _ in 0..12 {
            append_status(&log, "completed")?;
        }
        let replay = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert!(
            replay
                .retained_earliest_cursor
                .is_some_and(|floor| floor > original.sequence)
        );
        assert!(
            segment_count(&log)? <= retention.retained_change_rows(),
            "不能永久pin原native日志：每会话 change 行数必须受 retention 上界约束"
        );
        drop(log);
        let cold = ChatEventLog::open(temp.path(), retention).map_err(|error| error.to_string())?;
        let events = cold
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(&events).map_err(|error| error.to_string())?,
            serde_json::to_value(vec![original]).map_err(|error| error.to_string())?
        );
        let view = crate::conversation_projection::project_native_history_publication(
            &message,
            "workspace-1",
            "conversation-1",
            &events,
        )?
        .ok_or_else(|| "native view missing".to_string())?;
        assert_eq!(view.blocks.len(), 1);
        assert!(!view.final_answer_confirmed);
        Ok(())
    }

    #[test]
    fn native_history_reads_current_publications_without_history_catchup() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let (message, event) = native_history_test_message()?;
        let original = append_native_history_test_event(&log, 1, event)?;
        for _ in 0..NATIVE_HISTORY_PROJECTION_BATCH {
            append_status(&log, "running")?;
        }
        let before = checkpoint_payload(&log, "workspace-1", "conversation-1", "coverage")?;
        let events = log
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            events.first().map(|event| &event.event_id),
            Some(&original.event_id)
        );
        assert_eq!(
            checkpoint_payload(&log, "workspace-1", "conversation-1", "coverage")?,
            before,
            "reading current publications must not rebuild or advance state from historical changes"
        );
        Ok(())
    }

    /// 表语义替代：原来写坏 `coverage.json` 证明派生 checkpoint 读失败不删原
    /// journal、也不阻止已提交 append。现在派生存是 `chat_control` 当前行，
    /// 等价失败面是“该行 payload 不是合法 checkpoint”。
    #[test]
    fn native_current_coverage_corruption_rejects_append_without_changing_history()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let (message, event) = native_history_test_message()?;
        let original = append_native_history_test_event(&log, 1, event)?;
        put_checkpoint_row(
            &log,
            "workspace-1",
            "conversation-1",
            "coverage",
            serde_json::json!({"broken":"current authority"}),
            Some(1),
        )?;
        assert!(
            append_status(&log, "completed").is_err(),
            "damaged current authority cannot accept an apparent successful append"
        );
        let retained = log
            .store
            .get()
            .map_err(|error| error.to_string())?
            .read_changes("workspace-1", "conversation-1", 0, 10)
            .map_err(|error| error.to_string())?;
        assert_eq!(retained.len(), 1);
        assert_eq!(
            retained.first().map(|event| &event.event_id),
            Some(&original.event_id)
        );
        assert!(
            log.native_history_publications("workspace-1", "conversation-1", &message)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn native_history_foreign_generation_or_corrupt_anchor_never_authorizes_raw_fallback()
    -> Result<(), String> {
        let first = tempfile::tempdir().map_err(|error| error.to_string())?;
        let second = tempfile::tempdir().map_err(|error| error.to_string())?;
        let (message, event) = native_history_test_message()?;
        let logs = [
            ChatEventLog::open(first.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
            ChatEventLog::open(second.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        ];
        for log in &logs {
            append_native_history_test_event(log, 1, event.clone())?;
            append_status(log, "completed")?;
            // 注入foreign/corrupt之前，由原reader物化各自generation的派生文件。
            log.native_history_publications("workspace-1", "conversation-1", &message)
                .map_err(|error| error.to_string())?;
        }
        let key = native_publication_fact_key(
            &logs
                .first()
                .ok_or_else(|| "first log missing".to_string())?
                .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .events
                .into_iter()
                .next()
                .ok_or_else(|| "original event missing".to_string())?,
        )
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "block key missing".to_string())?;
        let right_log = logs
            .get(1)
            .ok_or_else(|| "second log missing".to_string())?;
        // 表语义替代：把另一数据库(generation)的 anchor 当前行原样复制过来。
        // 两个库的 database_id 不同，派生 identity 也就不同。
        let foreign_payload = checkpoint_payload(
            logs.first()
                .ok_or_else(|| "first log missing".to_string())?,
            "workspace-1",
            "conversation-1",
            &key,
        )?
        .ok_or_else(|| "foreign anchor row missing".to_string())?;
        put_checkpoint_row(
            right_log,
            "workspace-1",
            "conversation-1",
            &key,
            foreign_payload,
            Some(1),
        )?;
        assert!(
            right_log
                .native_history_publications("workspace-1", "conversation-1", &message)
                .is_err(),
            "同payload/scope也不能用另一journal generation的checkpoint行"
        );
        // 合法 foreign 行之外的真正损坏行同样不能被当成成功。
        put_checkpoint_row(
            right_log,
            "workspace-1",
            "conversation-1",
            &key,
            serde_json::json!({ "corrupt": true }),
            Some(1),
        )?;
        assert!(
            right_log
                .native_history_publications("workspace-1", "conversation-1", &message)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn native_history_checkpoint_preserves_original_publication_ambiguity() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let (message, event) = native_history_test_message()?;
        append_native_history_test_event(&log, 1, event.clone())?;
        append_native_history_test_event(&log, 2, event)?;
        append_status(&log, "completed")?;
        let events = log
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(events.len(), 2, "不能去掉不同原ID的歧义见证");
        assert!(
            crate::conversation_projection::native_progress_publication_events(
                &message,
                "workspace-1",
                "conversation-1",
                &events
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn native_history_checkpoint_keeps_final_settled_and_later_product_failure_separate()
    -> Result<(), String> {
        use echo_agent::agent::{ExecutionStatus, ExecutionStatusKind};
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let retention = ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 2,
            max_replay_events: 4,
        };
        let log = ChatEventLog::open(temp.path(), retention).map_err(|error| error.to_string())?;
        let status = ExecutionStatus {
            adapter_generated: false,
            execution_id: "history-execution".into(),
            request_id: Some("history-request".into()),
            sequence: 4,
            phase: AgentEvent::FinalAnswer(String::new()).phase(),
            status: ExecutionStatusKind::Settled,
            reason: None,
        };
        let mut message = echo_agent::llm::types::Message::assistant("已发布正文🙂".into());
        let mut candidate = status.clone();
        candidate.status = ExecutionStatusKind::Candidate;
        message.execution_status = Some(candidate);
        let original_final = append_native_history_test_event(
            &log,
            1,
            AgentEvent::FinalAnswer("已发布正文🙂".into()),
        )?;
        let original_settled =
            append_native_history_test_event(&log, 2, AgentEvent::ExecutionStatus(status))?;
        append_status(&log, "completed")?;
        let before = log
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        let view = crate::conversation_projection::project_native_history_publication(
            &message,
            "workspace-1",
            "conversation-1",
            &before,
        )?
        .ok_or_else(|| "view missing".to_string())?;
        assert!(view.final_answer_confirmed);
        let product_failed = log
            .append(
                "workspace-1",
                Some("conversation-1"),
                "turn-1",
                ChatDriverEvent::TurnStatus {
                    status: "failed".into(),
                },
            )
            .map_err(|error| error.to_string())?;
        // 真实读取把“已 settled + 后继 product 失败”这一前缀写进当前 anchor 行，
        // 之后 retention 才能安全裁掉这些原 change 行。
        let materialised = log
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(&materialised).map_err(|error| error.to_string())?,
            serde_json::to_value(vec![
                original_final.clone(),
                original_settled.clone(),
                product_failed.clone()
            ])
            .map_err(|error| error.to_string())?
        );
        for _ in 0..12 {
            log.append(
                "workspace-1",
                Some("conversation-1"),
                "another-root",
                ChatDriverEvent::TurnConfiguration {
                    permission_mode: "default".into(),
                    approval_policy: "on-request".into(),
                    attachments: Vec::new(),
                },
            )
            .map_err(|error| error.to_string())?;
        }
        assert!(
            log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .retained_earliest_cursor
                .is_some_and(|floor| floor > product_failed.sequence)
        );
        drop(log);
        let cold = ChatEventLog::open(temp.path(), retention).map_err(|error| error.to_string())?;
        let facts = cold
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(&facts).map_err(|error| error.to_string())?,
            serde_json::to_value(vec![original_final, original_settled, product_failed])
                .map_err(|error| error.to_string())?
        );
        let view = crate::conversation_projection::project_native_history_publication(
            &message,
            "workspace-1",
            "conversation-1",
            &facts,
        )?
        .ok_or_else(|| "view missing".to_string())?;
        assert!(
            !view.final_answer_confirmed,
            "真实后继product失败不能被先前Settled/Candidate覆盖"
        );
        assert!(view.content.is_none());
        Ok(())
    }
    #[test]
    fn native_history_adoption_after_uncovered_prune_does_not_invent_unique_source()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let retention = ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 1,
            max_replay_events: 64,
        };
        let log = ChatEventLog::open(temp.path(), retention).map_err(|error| error.to_string())?;
        let (message, event) = native_history_test_message()?;
        append_native_history_test_event(&log, 1, event.clone())?;
        let surviving = append_native_history_test_event(&log, 2, event)?;
        let full = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?;
        assert!(
            crate::conversation_projection::native_progress_publication_events(
                &message,
                "workspace-1",
                "conversation-1",
                &full.events
            )
            .is_err(),
            "完整原前缀明确有第二次不同publication，不能恢复成单一来源"
        );
        // 表语义替代：旧产品未保存 native coverage 就直接裁掉原前缀。
        // 现在等价切点是 retention 自行裁 change 行（不经过派生 anchor）。
        let store = log.store.get().map_err(|error| error.to_string())?;
        let pruned = store
            .retain_recent_changes("workspace-1", "conversation-1", 1)
            .map_err(|error| error.to_string())?;
        assert!(pruned > 0, "fixture must really prune the original prefix");
        assert!(
            store
                .earliest_change_position("workspace-1", "conversation-1")
                .map_err(|error| error.to_string())?
                .is_some_and(|floor| floor >= surviving.sequence),
            "the surviving suffix must start at the second publication"
        );
        drop(log);
        let cold = ChatEventLog::open(temp.path(), retention).map_err(|error| error.to_string())?;
        let retained = cold
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            retained.len(),
            2,
            "both original source witnesses survive pruning of change history"
        );
        assert!(
            crate::conversation_projection::native_progress_publication_events(
                &message,
                "workspace-1",
                "conversation-1",
                &retained
            )
            .is_err(),
            "the surviving suffix must not hide the other original publication owner"
        );
        Ok(())
    }

    #[test]
    fn native_history_foreign_checkpoint_is_not_overwritten_by_later_append_maintenance()
    -> Result<(), String> {
        let left_dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let right_dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let left = ChatEventLog::open(left_dir.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let right = ChatEventLog::open(right_dir.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let (message, event) = native_history_test_message()?;
        let first = append_native_history_test_event(&left, 1, event.clone())?;
        append_status(&left, "completed")?;
        append_native_history_test_event(&right, 1, event.clone())?;
        append_status(&right, "completed")?;
        // 原reader仅准备合法基点；后续foreign字节与不覆盖/拒读反控保持原样。
        for log in [&left, &right] {
            log.native_history_publications("workspace-1", "conversation-1", &message)
                .map_err(|error| error.to_string())?;
        }
        let key = native_publication_fact_key(&first)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "native key missing".to_string())?;
        // 表语义替代：把 left 库的 anchor 当前行复制进 right 库的同一 control_id。
        let foreign_anchor = checkpoint_payload(&left, "workspace-1", "conversation-1", &key)?
            .ok_or_else(|| "foreign anchor row missing".to_string())?;
        put_checkpoint_row(
            &right,
            "workspace-1",
            "conversation-1",
            &key,
            foreign_anchor.clone(),
            Some(1),
        )?;
        assert!(
            append_native_history_test_event(&right, 2, event).is_err(),
            "foreign current publication must reject the append before it commits"
        );
        assert_eq!(
            checkpoint_payload(&right, "workspace-1", "conversation-1", &key)?,
            Some(foreign_anchor),
            "maintenance不能把foreign anchor当None后静默覆写"
        );
        assert!(
            right
                .native_history_publications("workspace-1", "conversation-1", &message)
                .is_err()
        );
        let foreign_coverage =
            checkpoint_payload(&left, "workspace-1", "conversation-1", "coverage")?
                .ok_or_else(|| "foreign coverage row missing".to_string())?;
        put_checkpoint_row(
            &right,
            "workspace-1",
            "conversation-1",
            "coverage",
            foreign_coverage.clone(),
            Some(2),
        )?;
        assert!(
            append_status(&right, "completed").is_err(),
            "foreign current coverage must reject a new append"
        );
        assert_eq!(
            checkpoint_payload(&right, "workspace-1", "conversation-1", "coverage")?,
            Some(foreign_coverage)
        );
        assert!(
            right
                .native_history_publications("workspace-1", "conversation-1", &message)
                .is_err(),
            "foreign coverage不因后继safePoint被洗成同generation"
        );
        Ok(())
    }
    #[test]
    fn native_history_scoped_subset_preserves_full_journal_cross_scope_refusal()
    -> Result<(), String> {
        use echo_agent::agent::{ExecutionStatus, ExecutionStatusKind};
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let status = ExecutionStatus {
            adapter_generated: false,
            execution_id: "history-execution".into(),
            request_id: Some("history-request".into()),
            sequence: 4,
            phase: AgentEvent::FinalAnswer(String::new()).phase(),
            status: ExecutionStatusKind::Settled,
            reason: None,
        };
        let mut message = echo_agent::llm::types::Message::assistant("原正文".into());
        let mut candidate = status.clone();
        candidate.status = ExecutionStatusKind::Candidate;
        message.execution_status = Some(candidate);
        append_native_history_test_event(&log, 1, AgentEvent::FinalAnswer("原正文".into()))?;
        append_native_history_test_event(&log, 2, AgentEvent::ExecutionStatus(status))?;
        append_status(&log, "completed")?;
        let scope_b = EventIdentity::new("other-stream", "other-turn")
            .map_err(|error| error.to_string())?
            .with_conversation_id("conversation-1")
            .map_err(|error| error.to_string())?
            .with_message_id("other-turn")
            .map_err(|error| error.to_string())?
            .with_execution_id("history-execution")
            .map_err(|error| error.to_string())?;
        let conflicting = EventEnvelope::new(
            &scope_b,
            1,
            None,
            native_progress_fixture("另一消息scope的原事件", 1),
        )
        .map_err(|error| error.to_string())?;
        log.append(
            "workspace-1",
            Some("conversation-1"),
            "other-turn",
            ChatDriverEvent::Agent(Box::new(conflicting)),
        )
        .map_err(|error| error.to_string())?;
        let all = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?
            .events;
        let full_view = crate::conversation_projection::project_native_history_publication(
            &message,
            "workspace-1",
            "conversation-1",
            &all,
        )?
        .ok_or_else(|| "full view missing".to_string())?;
        assert!(!full_view.final_answer_confirmed);
        let subset = log
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert!(
            subset
                .iter()
                .any(|event| event.root_turn_id == "other-turn"),
            "有界子集不能抹掉原同execution跨消息scope的拒绝见证"
        );
        let subset_view = crate::conversation_projection::project_native_history_publication(
            &message,
            "workspace-1",
            "conversation-1",
            &subset,
        )?
        .ok_or_else(|| "subset view missing".to_string())?;
        assert!(!subset_view.final_answer_confirmed);
        assert!(subset_view.content.is_none());
        let key = native_publication_key("scope", &"history-execution")
            .map_err(|error| error.to_string())?;
        // 只删除此新temp投影的派生 anchor 行，原 change 行不删；三条成功事实
        // 不能补掉丢失的 scope 拒绝见证。
        assert!(
            checkpoint_payload(&log, "workspace-1", "conversation-1", &key)?.is_some(),
            "the scope anchor row must exist before it is dropped"
        );
        delete_control_row(&log, "workspace-1", "conversation-1", &key)?;
        assert!(matches!(
            log.native_history_publications("workspace-1", "conversation-1", &message),
            Err(ChatEventLogError::NativeHistoryGap { .. })
        ));
        Ok(())
    }
    #[test]
    fn native_history_complete_coverage_keeps_never_published_settlement_unconfirmed_after_prune()
    -> Result<(), String> {
        use echo_agent::agent::{ExecutionStatus, ExecutionStatusKind};
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let retention = ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 2,
            max_replay_events: 4,
        };
        let log = ChatEventLog::open(temp.path(), retention).map_err(|error| error.to_string())?;
        let mut message = echo_agent::llm::types::Message::assistant("尚未实际结算的原正文".into());
        message.execution_status = Some(ExecutionStatus {
            adapter_generated: false,
            execution_id: "history-execution".into(),
            request_id: Some("history-request".into()),
            sequence: 4,
            phase: AgentEvent::FinalAnswer(String::new()).phase(),
            status: ExecutionStatusKind::Candidate,
            reason: None,
        });
        let final_event = append_native_history_test_event(
            &log,
            1,
            AgentEvent::FinalAnswer("尚未实际结算的原正文".into()),
        )?;
        let complete_before = log
            .replay("workspace-1", Some("conversation-1"), "turn-1", 0)
            .map_err(|error| error.to_string())?
            .events;
        let before = crate::conversation_projection::project_native_history_publication(
            &message,
            "workspace-1",
            "conversation-1",
            &complete_before,
        )?
        .ok_or_else(|| "baseline view missing".to_string())?;
        assert!(!before.final_answer_confirmed && before.content.is_none());
        // 真实读取先把派生 anchor 写进 `chat_control`，之后 retention 才裁原行。
        let materialised = log
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(&materialised).map_err(|error| error.to_string())?,
            serde_json::to_value(vec![final_event.clone()]).map_err(|error| error.to_string())?
        );
        for _ in 0..12 {
            log.append(
                "workspace-1",
                Some("conversation-1"),
                "another-root",
                ChatDriverEvent::TurnConfiguration {
                    permission_mode: "default".into(),
                    approval_policy: "on-request".into(),
                    attachments: Vec::new(),
                },
            )
            .map_err(|error| error.to_string())?;
        }
        assert!(
            log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                .map_err(|error| error.to_string())?
                .retained_earliest_cursor
                .is_some_and(|floor| floor > final_event.sequence)
        );
        drop(log);
        let cold = ChatEventLog::open(temp.path(), retention).map_err(|error| error.to_string())?;
        let original = cold
            .native_history_publications("workspace-1", "conversation-1", &message)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            serde_json::to_value(&original).map_err(|error| error.to_string())?,
            serde_json::to_value(vec![final_event]).map_err(|error| error.to_string())?
        );
        let after = crate::conversation_projection::project_native_history_publication(
            &message,
            "workspace-1",
            "conversation-1",
            &original,
        )?
        .ok_or_else(|| "restored view missing".to_string())?;
        assert_eq!(
            (
                after.final_answer_confirmed,
                after.content,
                after.unavailable
            ),
            (
                before.final_answer_confirmed,
                before.content,
                before.unavailable
            )
        );
        assert!(after.blocks.is_empty());
        Ok(())
    }
    #[cfg(feature = "test-utils")]
    #[tokio::test]
    #[ignore = "explicit private I/O diagnostic; not a latency sample"]
    async fn native_history_same_head_io_attempts_and_successes_diagnostic() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let (message, event) = native_history_test_message()?;
        let original = append_native_history_test_event(&log, 1, event)?;
        let cancel = echo_agent::agent::CancellationToken::new();
        log.native_history_publications_async("workspace-1", "conversation-1", &message, &cancel)
            .await
            .map_err(|error| error.to_string())?;
        let observer = native_history_perf_io::Observation::begin(temp.path().to_path_buf())?;
        for _ in 0..2 {
            let events = log
                .native_history_publications_async(
                    "workspace-1",
                    "conversation-1",
                    &message,
                    &cancel,
                )
                .await
                .map_err(|error| error.to_string())?;
            assert_eq!(
                serde_json::to_value(events).map_err(|error| error.to_string())?,
                serde_json::to_value(vec![original.clone()]).map_err(|error| error.to_string())?
            );
        }
        let counts = observer.finish()?;
        for operation in [
            "journal_sync",
            "coverage_load",
            "coverage_save",
            "anchor_load",
        ] {
            let count = counts
                .get(operation)
                .ok_or("expected I/O observation missing")?;
            assert_eq!(count.attempted, 2);
            assert_eq!(count.succeeded, 2);
            assert_eq!(count.failed, 0);
        }
        assert!(
            counts
                .get("anchor_save")
                .is_none_or(|count| count.attempted == 0)
        );
        eprintln!(
            "native-history logical I/O attempts/results: {}",
            serde_json::to_string(&counts).map_err(|error| error.to_string())?
        );
        Ok(())
    }

    #[cfg(feature = "test-utils")]
    #[tokio::test]
    #[ignore = "explicit private failed-I/O diagnostic; not a successful performance sample"]
    async fn native_history_io_failed_load_is_not_counted_as_success() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let (message, event) = native_history_test_message()?;
        append_native_history_test_event(&log, 1, event)?;
        let cancel = echo_agent::agent::CancellationToken::new();
        log.native_history_publications_async("workspace-1", "conversation-1", &message, &cancel)
            .await
            .map_err(|error| error.to_string())?;
        let stream = stream_id("workspace-1", Some("conversation-1"), "turn-1")
            .map_err(|error| error.to_string())?;
        let cached = log
            .stream_journal(&stream, false)
            .map_err(|error| error.to_string())?
            .ok_or("原stream缺失")?;
        drop(cached);
        put_checkpoint_row(
            &log,
            "workspace-1",
            "conversation-1",
            "coverage",
            serde_json::json!({"broken":"current"}),
            Some(1),
        )?;
        let observer = native_history_perf_io::Observation::begin(temp.path().to_path_buf())?;
        let result = log
            .native_history_publications_async("workspace-1", "conversation-1", &message, &cancel)
            .await;
        let counts = observer.finish()?;
        assert!(result.is_err());
        let load = counts.get("coverage_load").ok_or("缺失败load观测")?;
        assert_eq!(load.attempted, 1);
        assert_eq!(load.succeeded, 0);
        assert_eq!(load.failed, 1);
        assert!(
            counts
                .get("coverage_save")
                .is_none_or(|count| count.attempted == 0)
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_history_cold_first_call_automatically_completes_4097_and_8193_records()
    -> Result<(), String> {
        for target in [4097_u64, 8193_u64] {
            let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
            let log = Arc::new(
                ChatEventLog::open(temp.path(), ChatEventRetention::default())
                    .map_err(|error| error.to_string())?,
            );
            let (message, event) = native_history_test_message()?;
            let original = append_native_history_test_event(&log, 1, event)?;
            for _ in 1..target {
                log.append(
                    "workspace-1",
                    Some("conversation-1"),
                    "turn-1",
                    ChatDriverEvent::TurnStatus {
                        status: "running".into(),
                    },
                )
                .map_err(|error| error.to_string())?;
            }
            assert!(
                control_row_count(
                    &log,
                    "workspace-1",
                    "conversation-1",
                    CHAT_CONTROL_NATIVE_CHECKPOINT
                )? > 0,
                "cold read must reuse append's current publication rows"
            );
            assert_eq!(
                log.replay("workspace-1", Some("conversation-1"), "turn-1", 0)
                    .map_err(|error| error.to_string())?
                    .retained_earliest_cursor,
                Some(1)
            );
            drop(log);
            let cold = Arc::new(
                ChatEventLog::open(temp.path(), ChatEventRetention::default())
                    .map_err(|error| error.to_string())?,
            );
            let cancel = echo_agent::agent::CancellationToken::new();
            // 一个正常调用，内部自动2/3批；调用者不捕获Pending或重试。
            let events = cold
                .native_history_publications_async(
                    "workspace-1",
                    "conversation-1",
                    &message,
                    &cancel,
                )
                .await
                .map_err(|error| error.to_string())?;
            assert_eq!(
                serde_json::to_value(events).map_err(|error| error.to_string())?,
                serde_json::to_value(vec![original]).map_err(|error| error.to_string())?
            );
            let stream = stream_id("workspace-1", Some("conversation-1"), "turn-1")
                .map_err(|error| error.to_string())?;
            let cached = cold
                .stream_journal(&stream, false)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "cold stream missing".to_string())?;
            let guard = lock_cached_stream(&cached);
            let authority = guard
                .as_ref()
                .ok_or_else(|| "cold authority missing".to_string())?;
            let coverage =
                native_history_checkpoint::<NativePublicationCoverage>(authority, "coverage")
                    .load()
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| "coverage missing".to_string())?;
            assert_eq!(coverage.sequence, target);
            assert_eq!(coverage.state.first_observed_sequence, 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn native_current_read_cancellation_does_not_mutate_authority() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let (message, event) = native_history_test_message()?;
        append_native_history_test_event(&log, 1, event)?;
        let before = checkpoint_payload(&log, "workspace-1", "conversation-1", "coverage")?;
        let cancel = echo_agent::agent::CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            log.native_history_publications_async(
                "workspace-1",
                "conversation-1",
                &message,
                &cancel
            )
            .await,
            Err(ChatEventLogError::NativeHistoryReadCancelled)
        ));
        assert_eq!(
            checkpoint_payload(&log, "workspace-1", "conversation-1", "coverage")?,
            before
        );
        Ok(())
    }

    #[test]
    fn native_history_continuation_keeps_frozen_head_and_rejects_replaced_original_slot()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let (message, event) = native_history_test_message()?;
        let original = append_native_history_test_event(&log, 1, event)?;
        let second =
            ChatEventLog::from_database(chat_database(&log)?).map_err(|error| error.to_string())?;
        let stream = stream_id("workspace-1", Some("conversation-1"), "turn-1")
            .map_err(|error| error.to_string())?;
        let cached = log
            .stream_journal(&stream, false)
            .map_err(|error| error.to_string())?
            .ok_or("cached original is missing")?;
        let identity = {
            let guard = lock_cached_stream(&cached);
            guard
                .as_ref()
                .ok_or("authority missing")?
                .journal
                .journal_identity()
                .clone()
        };
        let first = NativeHistoryReadCursor {
            stream_id: stream,
            cached,
            journal_identity: identity,
            head: 1,
        };
        append_status(&second, "running")?;
        {
            let guard = lock_cached_stream(&first.cached);
            let authority = guard.as_ref().ok_or("authority missing")?;
            assert!(
                matches!(
                    advance_native_publication_projection_with_coverage(authority, 1),
                    Err(ChatEventLogError::NativeHistorySnapshotAdvanced {
                        frozen_head: 1,
                        latest_sequence: 2
                    })
                ),
                "another log's committed current row must be a typed rebase, not corruption"
            );
        }
        let cancel = echo_agent::agent::CancellationToken::new();
        let messages = vec![message.clone(), message.clone()];
        let NativeHistoryReadStep::Pending(rebased) = log
            .native_history_publication_read_step(
                "workspace-1",
                "conversation-1",
                &messages,
                Some(first.clone()),
                &cancel,
            )
            .map_err(|error| error.to_string())?
        else {
            return Err("read did not rebase to the current owner head".into());
        };
        assert_eq!(rebased.head, 2);
        assert_eq!(rebased.journal_identity, first.journal_identity);
        let NativeHistoryReadStep::Ready(rows) = log
            .native_history_publication_read_step(
                "workspace-1",
                "conversation-1",
                &messages,
                Some(rebased),
                &cancel,
            )
            .map_err(|error| error.to_string())?
        else {
            return Err("rebased current read did not settle".into());
        };
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(
                row.first().map(|event| &event.event_id),
                Some(&original.event_id)
            );
        }
        let mut foreign = first;
        foreign.journal_identity = JournalIdentity::new();
        assert!(matches!(
            log.native_history_publication_read_step(
                "workspace-1",
                "conversation-1",
                &messages,
                Some(foreign),
                &cancel
            ),
            Err(ChatEventLogError::NativeHistoryReadChanged)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn native_history_async_continuation_does_not_swallow_gap_or_foreign_corruption()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(
                temp.path(),
                ChatEventRetention {
                    segment_rollover_bytes: 1,
                    max_segments: 1,
                    max_replay_events: 64,
                },
            )
            .map_err(|error| error.to_string())?,
        );
        let (message, event) = native_history_test_message()?;
        append_native_history_test_event(&log, 1, event.clone())?;
        append_native_history_test_event(&log, 2, event)?;
        // 表语义替代：不再从中间裁段文件，而是让 retention 只保留一行。
        let store = log.store.get().map_err(|error| error.to_string())?;
        let pruned = store
            .retain_recent_changes("workspace-1", "conversation-1", 1)
            .map_err(|error| error.to_string())?;
        assert!(pruned > 0, "fixture must really prune the first change row");
        let cancel = echo_agent::agent::CancellationToken::new();
        let retained = log
            .native_history_publications_async("workspace-1", "conversation-1", &message, &cancel)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(retained.len(), 2);
        assert!(
            crate::conversation_projection::native_progress_publication_events(
                &message,
                "workspace-1",
                "conversation-1",
                &retained
            )
            .is_err(),
            "pruned change history cannot erase a conflicting current publication witness"
        );
        put_checkpoint_row(
            &log,
            "workspace-1",
            "conversation-1",
            "coverage",
            serde_json::json!({ "corrupt": true }),
            Some(1),
        )?;
        assert!(
            log.native_history_publications_async(
                "workspace-1",
                "conversation-1",
                &message,
                &cancel
            )
            .await
            .is_err()
        );
        // 合法但属于另一 generation 的 checkpoint 行：格式正确、identity 不同。
        put_checkpoint_row(
            &log,
            "workspace-1",
            "conversation-1",
            "coverage",
            serde_json::to_value(PersistedCheckpoint {
                journal_identity: JournalIdentity::new().as_str().to_string(),
                sequence: 1,
                state: NativePublicationCoverage {
                    first_observed_sequence: 1,
                    usage: None,
                    presentation: None,
                    tool_requests: None,
                },
            })
            .map_err(|error| error.to_string())?,
            Some(1),
        )?;
        assert!(
            matches!(
                log.native_history_publications_async(
                    "workspace-1",
                    "conversation-1",
                    &message,
                    &cancel
                )
                .await,
                Err(ChatEventLogError::Corrupt { .. })
            ),
            "合法外代快照也不能被自动续读洗掉"
        );
        Ok(())
    }

    #[cfg(feature = "test-utils")]
    #[tokio::test]
    async fn native_history_batch_reads_one_frozen_source_without_per_message_sync()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let (message, event) = native_history_test_message()?;
        let original = append_native_history_test_event(&log, 1, event)?;
        let cancel = echo_agent::agent::CancellationToken::new();
        log.native_history_publications_async("workspace-1", "conversation-1", &message, &cancel)
            .await
            .map_err(|error| error.to_string())?;
        let observer = native_history_perf_io::Observation::begin(temp.path().to_path_buf())?;
        let messages = vec![message; 68];
        let rows = log
            .native_history_publications_batch_async(
                "workspace-1",
                "conversation-1",
                &messages,
                &cancel,
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(rows.len(), messages.len());
        for row in rows {
            assert_eq!(
                serde_json::to_value(row).map_err(|error| error.to_string())?,
                serde_json::to_value(vec![original.clone()]).map_err(|error| error.to_string())?
            );
        }
        let counts = observer.finish()?;
        // Count actual current-state SQL read operations, not the retired
        // file journal's sync/checkpoint writes or physical I/O syscalls.
        let coverage = counts
            .get("coverage_load")
            .ok_or("missing current coverage read observation")?;
        assert_eq!(
            coverage.attempted, 1,
            "one frozen batch confirms current coverage once"
        );
        assert_eq!(coverage.succeeded, 1);
        assert_eq!(coverage.failed, 0);
        let anchors = counts
            .get("anchor_load")
            .ok_or("missing current anchor read observation")?;
        assert_eq!(
            anchors.attempted,
            messages.len() as u64,
            "each original message reads its exact current anchor once"
        );
        assert_eq!(anchors.succeeded, messages.len() as u64);
        assert_eq!(anchors.failed, 0);
        for operation in ["journal_sync", "coverage_save"] {
            let count = counts.get(operation).copied().unwrap_or_default();
            assert_eq!(
                count.attempted, 0,
                "one frozen current-state batch must not sync or rewrite per message: {operation}"
            );
            assert_eq!(count.succeeded, 0);
            assert_eq!(count.failed, 0);
        }
        Ok(())
    }
    #[test]
    fn native_history_batch_rebases_after_another_reader_advances_original_coverage()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        let (message, event) = native_history_test_message()?;
        let original = append_native_history_test_event(&log, 1, event)?;
        let second =
            ChatEventLog::from_database(chat_database(&log)?).map_err(|error| error.to_string())?;
        let stream = stream_id("workspace-1", Some("conversation-1"), "turn-1")
            .map_err(|error| error.to_string())?;
        let cached = log
            .stream_journal(&stream, false)
            .map_err(|error| error.to_string())?
            .ok_or("cached original is missing")?;
        let identity = {
            let guard = lock_cached_stream(&cached);
            guard
                .as_ref()
                .ok_or("authority missing")?
                .journal
                .journal_identity()
                .clone()
        };
        let first = NativeHistoryReadCursor {
            stream_id: stream,
            cached,
            journal_identity: identity,
            head: 1,
        };
        append_status(&second, "running")?;
        {
            let guard = lock_cached_stream(&first.cached);
            let authority = guard.as_ref().ok_or("authority missing")?;
            assert!(
                matches!(
                    advance_native_publication_projection_with_coverage(authority, 1),
                    Err(ChatEventLogError::NativeHistorySnapshotAdvanced {
                        frozen_head: 1,
                        latest_sequence: 2
                    })
                ),
                "another log's committed current row must be a typed rebase, not corruption"
            );
        }
        let cancel = echo_agent::agent::CancellationToken::new();
        let messages = vec![message.clone(), message.clone()];
        let NativeHistoryReadStep::Pending(rebased) = log
            .native_history_publication_read_step(
                "workspace-1",
                "conversation-1",
                &messages,
                Some(first.clone()),
                &cancel,
            )
            .map_err(|error| error.to_string())?
        else {
            return Err("read did not rebase to the current owner head".into());
        };
        assert_eq!(rebased.head, 2);
        assert_eq!(rebased.journal_identity, first.journal_identity);
        let NativeHistoryReadStep::Ready(rows) = log
            .native_history_publication_read_step(
                "workspace-1",
                "conversation-1",
                &messages,
                Some(rebased),
                &cancel,
            )
            .map_err(|error| error.to_string())?
        else {
            return Err("rebased current read did not settle".into());
        };
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(
                row.first().map(|event| &event.event_id),
                Some(&original.event_id)
            );
        }
        let mut foreign = first;
        foreign.journal_identity = JournalIdentity::new();
        assert!(matches!(
            log.native_history_publication_read_step(
                "workspace-1",
                "conversation-1",
                &messages,
                Some(foreign),
                &cancel
            ),
            Err(ChatEventLogError::NativeHistoryReadChanged)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn native_history_batch_preserves_different_message_slots_and_original_witnesses()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = Arc::new(
            ChatEventLog::open(temp.path(), ChatEventRetention::default())
                .map_err(|error| error.to_string())?,
        );
        let (first, event) = native_history_test_message()?;
        let original = append_native_history_test_event(&log, 1, event)?;
        let mut second = first.clone();
        let block = second
            .approved_assistant_blocks
            .as_mut()
            .and_then(|blocks| blocks.first_mut())
            .ok_or("missing approved block")?;
        block.block_id = "second-original-block".into();
        block.delta = "第二条不同正文".into();
        second.assistant_blocks = Some(vec![block.clone()]);
        second.content =
            echo_agent::llm::types::Message::assistant("第二条不同正文".to_string()).content;
        let second_event = append_native_history_test_event(
            &log,
            2,
            AgentEvent::AssistantMessage {
                block: block.clone(),
            },
        )?;
        let mut missing = first.clone();
        missing
            .approved_assistant_blocks
            .as_mut()
            .and_then(|blocks| blocks.first_mut())
            .ok_or("missing block")?
            .block_id = "no-original-witness".into();
        let messages = vec![
            echo_agent::llm::types::Message::user("用户原文".to_string()),
            first,
            second,
            missing,
        ];
        let rows = log
            .native_history_publications_batch_async(
                "workspace-1",
                "conversation-1",
                &messages,
                &echo_agent::agent::CancellationToken::new(),
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(rows.len(), 4);
        assert!(rows.first().is_some_and(Vec::is_empty));
        assert_eq!(
            rows.get(1)
                .and_then(|row| row.first())
                .map(|event| &event.event_id),
            Some(&original.event_id)
        );
        assert_eq!(
            rows.get(2)
                .and_then(|row| row.first())
                .map(|event| &event.event_id),
            Some(&second_event.event_id)
        );
        assert!(rows.get(3).is_some_and(Vec::is_empty));
        Ok(())
    }
}
