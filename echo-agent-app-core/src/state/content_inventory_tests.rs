use super::*;

use echo_agent::sqlite::rusqlite::params;

fn open_database(root: &tempfile::TempDir) -> anyhow::Result<SqliteDatabase> {
    crate::state::sqlite::open_workspace_database(
        &root.path().join("state.sqlite"),
        "inventory-generation",
        "inventory-workspace",
    )
}

fn write(
    database: &SqliteDatabase,
    operate: impl FnOnce(&Transaction<'_>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    database
        .transaction_blocking(None, |transaction| {
            operate(transaction)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(())
}

fn read<T>(
    database: &SqliteDatabase,
    operate: impl FnOnce(&Connection) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    database
        .read_blocking(None, |connection| {
            operate(connection)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })
        .map_err(|error| anyhow::anyhow!("{error}"))
}

fn insert_json(
    database: &SqliteDatabase,
    codec: &str,
    value: &serde_json::Value,
) -> anyhow::Result<String> {
    let id = database
        .transaction_blocking(None, |transaction| {
            echo_agent::sqlite::put_json(transaction, codec, value)
        })
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(id)
}

fn insert_text(database: &SqliteDatabase, text: &str) -> anyhow::Result<String> {
    let id = database
        .transaction_blocking(None, |transaction| {
            echo_agent::sqlite::put_text(transaction, text)
        })
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(id)
}

fn insert_bytes(database: &SqliteDatabase, codec: &str, bytes: &[u8]) -> anyhow::Result<String> {
    let id = database
        .transaction_blocking(None, |transaction| {
            echo_agent::sqlite::put_content(transaction, codec, bytes)
        })
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(id)
}

fn content_witness(database: &SqliteDatabase, content_id: &str) -> anyhow::Result<(u64, String)> {
    let bytes = read(database, |connection| {
        let (_, bytes) = get_content(connection, content_id)?
            .ok_or_else(|| anyhow::anyhow!("content {content_id} is missing"))?;
        Ok(bytes)
    })?;
    Ok((
        u64::try_from(bytes.len())?,
        hex::encode(Sha256::digest(&bytes)),
    ))
}

fn insert_evidence(
    database: &SqliteDatabase,
    candidate_id: &str,
    status: &str,
    payload: &str,
) -> anyhow::Result<()> {
    write(database, |transaction| {
        let revision = echo_agent::sqlite::encode_sequence(1);
        transaction
            .execute(
                "INSERT INTO echo_product_review_candidate \
                 (scope_id, candidate_id, status, revision, payload_content_id, updated_at) \
                 VALUES ('ws', ?1, ?2, ?3, ?4, '2026-01-01T00:00:00Z')",
                params![candidate_id, status, &revision[..], payload],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    })
}

fn insert_inline_message(
    database: &SqliteDatabase,
    conversation: &str,
    key: &str,
    ordinal: i64,
    payload: &[u8],
) -> anyhow::Result<()> {
    write(database, |transaction| {
        transaction
            .execute(
                "INSERT INTO echo_product_conversation(conversation_id, epoch) VALUES (?1, 1) \
                 ON CONFLICT(conversation_id) DO NOTHING",
                params![conversation],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        transaction
            .execute(
                "INSERT INTO echo_product_message \
                 (conversation_id, epoch, message_key, role, canonical_ordinal, inline_text, \
                  text_content_id, inline_payload, content_id, stored_envelope, dialogue_visible, \
                  internal_display, body_requires_confirmation) \
                 VALUES (?1, 1, ?2, 'assistant', ?3, NULL, NULL, ?4, NULL, 0, 1, 0, 0)",
                params![conversation, key, ordinal, payload],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    })
}

fn insert_task_run(
    database: &SqliteDatabase,
    run_id: &str,
    goal: &str,
    payload: &str,
) -> anyhow::Result<()> {
    write(database, |transaction| {
        let revision = echo_agent::sqlite::encode_sequence(1);
        transaction
            .execute(
                "INSERT INTO echo_product_task_run \
                 (run_id, workspace_id, conversation_id, status, visible_in_task_ui, revision, \
                  payload_content_id, created_at, updated_at) \
                 VALUES (?1, 'ws', 'conv', 'completed', 1, ?2, ?3, \
                         '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![run_id, &revision[..], payload],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        transaction.execute(
            "INSERT INTO echo_product_task_goal(run_id,goal_content_id,goal_revision) VALUES(?1,?2,?3)",
            params![run_id, goal, &revision[..]],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    })
}

fn insert_task_record(
    database: &SqliteDatabase,
    run_id: &str,
    kind: &str,
    record_id: &str,
    payload: &str,
) -> anyhow::Result<()> {
    write(database, |transaction| {
        let position = echo_agent::sqlite::encode_sequence(1);
        transaction
            .execute(
                "INSERT INTO echo_product_task_record \
                 (run_id, record_kind, record_id, status, position, payload_content_id) \
                 VALUES (?1, ?2, ?3, 'settled', ?4, ?5)",
                params![run_id, kind, record_id, &position[..], payload],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    })
}

#[tokio::test]
async fn empty_database_completes_with_empty_sets() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    assert!(report.comparison.equal);
    assert!(report.scan.blockers.is_empty());
    assert!(report.scan.live.is_empty());
    assert!(report.scan.pinned.is_empty());
    assert!(report.scan.candidate.is_empty());
    assert!(report.scan.unknown.is_empty());
    assert_eq!(report.scan.totals.pool_blocks, 0);
    assert_eq!(report.scan.totals.edge_count, 0);
    let summary = anonymous_summary(&report);
    assert_eq!(summary.outcome, "complete");
    Ok(())
}

#[tokio::test]
async fn registry_matches_format_12_content_foreign_keys() -> anyhow::Result<()> {
    assert_eq!(ROOT_COLUMNS.len(), 33);
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    assert!(
        !report
            .scan
            .blockers
            .contains(&InventoryBlocker::SchemaDrift)
    );

    // Dropping one registered table must fail closed instead of silently
    // shrinking the root set.
    write(&database, |transaction| {
        transaction
            .execute("DROP TABLE echo_product_agent_group", [])
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    })?;
    let drifted = scan_content_inventory(&database).await?;
    assert_eq!(drifted.outcome, InventoryOutcome::Blocked);
    assert!(
        drifted
            .scan
            .blockers
            .contains(&InventoryBlocker::SchemaDrift)
    );
    assert!(drifted.scan.candidate.is_empty());
    Ok(())
}

#[tokio::test]
async fn shared_block_counts_once_and_marks_shared() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let shared = insert_json(&database, CODEC_JSON, &serde_json::json!({"shared": true}))?;
    let single = insert_json(&database, CODEC_JSON, &serde_json::json!({"single": true}))?;
    let orphan = insert_json(&database, CODEC_JSON, &serde_json::json!({"orphan": true}))?;
    insert_evidence(&database, "ev-shared-a", "applied", &shared)?;
    insert_evidence(&database, "ev-shared-b", "applied", &shared)?;
    insert_evidence(&database, "ev-single", "applied", &single)?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    assert!(report.comparison.equal);
    assert!(report.scan.blockers.is_empty());
    assert!(report.scan.live.contains(&shared));
    assert!(report.scan.live.contains(&single));
    assert!(report.scan.candidate.contains(&orphan));
    assert!(!report.scan.live.contains(&orphan));

    let shared_bytes = report.scan.pool[&shared].bytes;
    let single_bytes = report.scan.pool[&single].bytes;
    assert_eq!(report.scan.totals.pool_blocks, 3);
    assert_eq!(report.scan.totals.live_blocks, 2);
    assert_eq!(report.scan.totals.live_bytes, shared_bytes + single_bytes);
    assert_eq!(report.scan.totals.shared_blocks, 1);
    assert_eq!(report.scan.totals.shared_bytes, shared_bytes);
    assert_eq!(report.scan.totals.exclusive_blocks, 1);
    assert_eq!(report.scan.totals.exclusive_bytes, single_bytes);
    assert_eq!(report.scan.totals.candidate_blocks, 1);
    assert_eq!(
        report.scan.totals.candidate_bytes,
        report.scan.pool[&orphan].bytes
    );
    let root_reason = report
        .scan
        .reasons
        .get("fk_root:echo_product_review_candidate.payload_content_id")
        .ok_or_else(|| anyhow::anyhow!("missing root reason"))?;
    assert_eq!(root_reason.blocks, 2);
    assert_eq!(root_reason.bytes, shared_bytes + single_bytes);
    Ok(())
}

#[tokio::test]
async fn spilled_message_references_are_reachable_without_fk() -> anyhow::Result<()> {
    use echo_agent::agent::{AssistantMessageBlock, AssistantPhase};
    use echo_agent::llm::types::{FunctionCall, Message, ToolCall};

    let root = tempfile::tempdir()?;
    let path = root.path().join("state.sqlite");
    let store = crate::state::transcript::TranscriptStore::open(
        &path,
        "inventory-generation",
        "inventory-workspace",
    )?;
    let database = store.database().clone();
    store.create_conversation("conv-spill", 1)?;

    let block_delta = "x".repeat(2000);
    let reasoning = "r".repeat(2000);
    let arguments = "y".repeat(70_000);
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(vec![AssistantMessageBlock {
        provider_source: None,
        block_id: "block-1".into(),
        request_id: "request-1".into(),
        sequence: 0,
        phase: AssistantPhase::FinalAnswer,
        delta: block_delta.clone(),
        complete: true,
        provider: None,
        reasoning: None,
    }]);
    message.reasoning_content = Some(reasoning.clone());
    message.tool_calls = Some(vec![ToolCall {
        provider_source: None,
        id: "call-1".into(),
        call_type: "function".into(),
        function: FunctionCall {
            // The spilled arguments leave only a short envelope; a long tool
            // name keeps the packed message itself above the inline limit so
            // the `echo_product_message.content_id` root is exercised too.
            name: "n".repeat(70_000),
            arguments: arguments.clone(),
        },
    }]);
    store.append("conv-spill", 1, "m1", message)?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    assert!(report.comparison.equal);
    assert!(report.scan.blockers.is_empty());
    // message body (M, root) + block text + reasoning + tool argument.
    assert_eq!(report.scan.totals.live_blocks, 4);
    assert_eq!(report.scan.totals.candidate_blocks, 0);
    assert!(report.scan.unknown.is_empty());
    for site in [
        SITE_MESSAGE_BLOCK_TEXT,
        SITE_MESSAGE_REASONING,
        SITE_MESSAGE_TOOL_ARGUMENTS,
    ] {
        assert!(
            report.scan.reasons.contains_key(&format!("nested:{site}")),
            "missing nested reason for {site}"
        );
    }

    let text_ids: Vec<String> = report
        .scan
        .edges
        .iter()
        .filter_map(|edge| match edge {
            InventoryEdge::Nested {
                site: SITE_MESSAGE_BLOCK_TEXT,
                content_id,
                ..
            } => Some(content_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(text_ids.len(), 1);
    let (codec, bytes) = read(&database, |connection| {
        let (codec, bytes) = get_content(connection, &text_ids[0])?
            .ok_or_else(|| anyhow::anyhow!("block text missing"))?;
        Ok((codec, bytes))
    })?;
    assert_eq!(codec, CODEC_TEXT);
    assert_eq!(String::from_utf8(bytes)?, block_delta);
    Ok(())
}

#[tokio::test]
async fn inline_checkpoint_message_references_are_reachable() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let text = "z".repeat(2000);
    let text_id = insert_text(&database, &text)?;
    let packed = serde_json::json!({
        "message": {"role": "assistant"},
        "parts": [{"delta": ""}],
        "block_text_refs": [text_id],
    });
    let payload = serde_json::to_vec(&packed)?;
    write(&database, |transaction| {
        transaction
            .execute(
                "INSERT INTO echo_product_runtime_checkpoint \
                 (runtime_state_id, conversation_id, epoch, revision, operation_id, envelope, message_count) \
                 VALUES ('state-1', 'conv-1', 1, 1, 'op-1', ?1, 1)",
                params![b"{}".as_slice()],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        transaction
            .execute(
                "INSERT INTO echo_product_runtime_checkpoint_message \
                 (runtime_state_id, conversation_id, epoch, position, message_key, digest, inline_message) \
                 VALUES ('state-1', 'conv-1', 1, 0, NULL, ?1, ?2)",
                params![&[0u8; 32][..], payload.as_slice()],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    })?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    assert!(report.scan.blockers.is_empty());
    assert!(report.scan.live.contains(&text_id));
    assert!(report.scan.edges.iter().any(|edge| matches!(
        edge,
        InventoryEdge::Nested { from, site, content_id }
            if from.as_str() == "checkpoint:state-1:0"
                && *site == SITE_MESSAGE_BLOCK_TEXT
                && content_id == &text_id
    )));
    Ok(())
}

#[tokio::test]
async fn unknown_codec_blocks_candidates_and_is_retained() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let valid = insert_json(&database, CODEC_JSON, &serde_json::json!({"ok": true}))?;
    insert_evidence(&database, "ev-1", "applied", &valid)?;
    let legacy = insert_bytes(&database, "echo-compact-message-v99", b"{}")?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Blocked);
    assert!(report.scan.candidate.is_empty());
    assert!(report.scan.unknown.contains(&legacy));
    assert!(report.scan.live.contains(&valid));
    assert!(report.scan.blockers.iter().any(
        |blocker| matches!(blocker, InventoryBlocker::UnknownCodec(codec) if codec.as_str() == "echo-compact-message-v99")
    ));
    let summary = anonymous_summary(&report);
    assert_eq!(summary.blocker_counts.get("unknown_codec"), Some(&1));
    assert!(!format!("{summary:?}").contains(legacy.as_str()));
    Ok(())
}

#[tokio::test]
async fn unknown_pointer_field_in_known_message_blocks_scan() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let payload = serde_json::to_vec(&serde_json::json!({
        "message": {"role": "assistant"},
        "parts": [],
        "future_pointer_field": "legacy"
    }))?;
    insert_inline_message(&database, "conv-unknown-shape", "m1", 0, &payload)?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Blocked);
    assert!(report.scan.candidate.is_empty());
    assert!(
        report
            .scan
            .blockers
            .contains(&InventoryBlocker::UnknownShape(SITE_MESSAGE_BODY))
    );
    Ok(())
}

#[tokio::test]
async fn missing_nested_reference_blocks_scan() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let payload = serde_json::to_vec(&serde_json::json!({
        "message": {"role": "assistant"},
        "parts": [{"delta": ""}],
        "block_text_refs": ["missing-content"]
    }))?;
    insert_inline_message(&database, "conv-missing", "m1", 0, &payload)?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Blocked);
    assert!(report.scan.candidate.is_empty());
    assert!(
        report
            .scan
            .blockers
            .contains(&InventoryBlocker::MissingContent(SITE_MESSAGE_BLOCK_TEXT))
    );
    Ok(())
}

#[tokio::test]
async fn root_codec_mismatch_blocks_scan() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let text = insert_text(&database, "not a json payload")?;
    insert_evidence(&database, "ev-mismatch", "applied", &text)?;
    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Blocked);
    assert!(report.scan.candidate.is_empty());
    assert!(report.scan.blockers.iter().any(
        |blocker| matches!(blocker, InventoryBlocker::CodecMismatch { site, .. } if *site == "echo_product_review_candidate")
    ));
    Ok(())
}

#[tokio::test]
async fn chat_source_template_references_are_reachable() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let text = "hello source text";
    let text_id = insert_text(&database, text)?;
    let json_id = insert_json(
        &database,
        CODEC_JSON,
        &serde_json::json!({"reasoning": "r"}),
    )?;
    let provider_id = insert_json(
        &database,
        CODEC_PROVIDER_SOURCE,
        &serde_json::json!({"provider": "source"}),
    )?;
    let (text_bytes, text_sha) = content_witness(&database, &text_id)?;
    let (json_bytes, json_sha) = content_witness(&database, &json_id)?;
    let (provider_bytes, provider_sha) = content_witness(&database, &provider_id)?;
    let template = serde_json::json!({
        "format": "echo-chat-source-references-v1",
        "template": {"delta": null, "reasoning": null, "provider": null},
        "references": [
            {"target_pointer": "/delta", "content_id": text_id, "value_pointer": "",
             "codec": CODEC_TEXT, "sha256": text_sha, "bytes": text_bytes, "text": true},
            {"target_pointer": "/reasoning", "content_id": json_id, "value_pointer": "",
             "codec": CODEC_JSON, "sha256": json_sha, "bytes": json_bytes, "text": false},
            {"target_pointer": "/provider", "content_id": provider_id, "value_pointer": "",
             "codec": CODEC_PROVIDER_SOURCE, "sha256": provider_sha,
             "bytes": provider_bytes, "text": false}
        ]
    });
    let source_id = insert_json(&database, CODEC_CHAT_SOURCE, &template)?;
    write(&database, |transaction| {
        let position = echo_agent::sqlite::encode_sequence(1);
        transaction
            .execute(
                "INSERT INTO echo_product_chat_change \
                 (workspace_id, conversation_id, change_id, position, change_kind, \
                  payload_content_id, created_at) \
                 VALUES ('ws', 'conv', 'change-1', ?1, 'note', ?2, '2026-01-01T00:00:00Z')",
                params![&position[..], source_id],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    })?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    assert!(report.comparison.equal);
    assert!(report.scan.blockers.is_empty());
    assert!(report.scan.live.contains(&source_id));
    assert!(report.scan.live.contains(&text_id));
    assert!(report.scan.live.contains(&json_id));
    assert!(report.scan.live.contains(&provider_id));
    assert_eq!(report.scan.totals.live_blocks, 4);
    assert!(
        report
            .scan
            .reasons
            .contains_key(&format!("nested:{SITE_CHAT_SOURCE}"))
    );
    Ok(())
}

#[tokio::test]
async fn activity_header_nested_reference_is_reachable() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let body = insert_json(&database, CODEC_JSON, &serde_json::json!({"kind": "chart"}))?;
    let (body_bytes, body_sha) = content_witness(&database, &body)?;
    let header = serde_json::json!({
        "format": "native-display-activity-v1",
        "body_content_id": body,
        "body_bytes": body_bytes,
        "body_sha256": body_sha
    });
    let header_id = insert_json(&database, CODEC_JSON, &header)?;
    write(&database, |transaction| {
        let revision = echo_agent::sqlite::encode_sequence(1);
        transaction
            .execute(
                "INSERT INTO echo_product_chat_control \
                 (workspace_id, conversation_id, control_id, turn_id, control_kind, status, \
                  revision, position, payload_content_id, activity_body_content_id) \
                 VALUES ('ws', 'conv', 'control-1', NULL, 'native_display_activity', 'running', \
                         ?1, NULL, ?2, NULL)",
                params![&revision[..], header_id],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    })?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    assert!(report.scan.blockers.is_empty());
    assert!(report.scan.live.contains(&header_id));
    assert!(report.scan.live.contains(&body));
    assert!(
        report
            .scan
            .reasons
            .contains_key(&format!("nested:{SITE_ACTIVITY_BODY}"))
    );
    Ok(())
}

#[tokio::test]
async fn task_text_references_are_reachable() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let goal = insert_text(&database, "run goal")?;
    let run_payload = insert_json(&database, CODEC_JSON, &serde_json::json!({"state": "ok"}))?;
    insert_task_run(&database, "run-1", &goal, &run_payload)?;

    let body = insert_text(&database, &"answer".repeat(1000))?;
    // R1 references are only valid when the task record family also pins the
    // original body (`native_body` / `direct_body`).
    insert_task_record(&database, "run-1", "native_body", "pin-1", &body)?;
    let task_text = serde_json::json!({
        "event": {"event_type": "note", "run_id": "run-1", "seq": 1},
        "references": [{"field": "final_answer", "body_content_id": body}]
    });
    let task_text_id = insert_json(&database, CODEC_TASK_TEXT, &task_text)?;
    insert_task_record(&database, "run-1", "event", "event-1", &task_text_id)?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    assert!(report.comparison.equal);
    assert!(report.scan.blockers.is_empty());
    assert!(report.scan.live.contains(&task_text_id));
    assert!(report.scan.live.contains(&body));
    assert!(
        report
            .scan
            .reasons
            .contains_key(&format!("nested:{SITE_TASK_TEXT}"))
    );
    Ok(())
}

#[tokio::test]
async fn pending_delivery_and_prepared_mutation_are_pinned() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let envelope = insert_json(&database, CODEC_JSON, &serde_json::json!({"envelope": 1}))?;
    let payload = insert_json(&database, CODEC_JSON, &serde_json::json!({"payload": 1}))?;
    let orphan = insert_json(&database, CODEC_JSON, &serde_json::json!({"orphan": 1}))?;
    write(&database, |transaction| {
        let revision = echo_agent::sqlite::encode_sequence(1);
        transaction
            .execute(
                "INSERT INTO echo_product_notification_obligation \
                 (scope_id, delivery_id, target_key, status, revision, current_attempt_id, \
                  next_attempt_at, envelope_content_id, updated_at) \
                 VALUES ('ws', 'delivery-1', 'target-1', 'effect_started', ?1, NULL, NULL, ?2, \
                         '2026-01-01T00:00:00Z')",
                params![&revision[..], envelope],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let digest = [7u8; 32];
        transaction
            .execute(
                "INSERT INTO echo_agent_mutation_operation \
                 (scope_id, operation_id, mutation_kind, target_key, phase, request_digest, \
                  payload_content_id, updated_at) \
                 VALUES ('ws', 'operation-1', 'rule', 'target-1', 'prepared', ?1, ?2, \
                         '2026-01-01T00:00:00Z')",
                params![&digest[..], payload],
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    })?;

    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    assert!(report.scan.blockers.is_empty());
    assert!(report.scan.pinned.contains(&envelope));
    assert!(report.scan.pinned.contains(&payload));
    assert!(!report.scan.pinned.contains(&orphan));
    assert!(report.scan.candidate.contains(&orphan));
    assert!(report.scan.reasons.contains_key("retain:pending_delivery"));
    assert!(report.scan.reasons.contains_key("retain:pending_mutation"));
    Ok(())
}

#[tokio::test]
async fn two_independent_scans_agree_and_mismatch_is_detected() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let content = insert_json(&database, CODEC_JSON, &serde_json::json!({"content": 1}))?;
    insert_evidence(&database, "ev-1", "applied", &content)?;
    let report = scan_content_inventory(&database).await?;
    assert!(report.comparison.equal);
    assert!(report.comparison.differences.is_empty());

    let mut first = ScanParts::default();
    first.live.insert("content-a".into());
    first.pool.insert(
        "content-a".into(),
        PoolEntry {
            codec: CODEC_JSON.into(),
            bytes: 2,
            sha256: "00".repeat(32),
        },
    );
    let mut second = ScanParts::default();
    second.live.insert("content-b".into());
    second.pool = first.pool.clone();
    let comparison = compare_scan_parts(&first, &second);
    assert!(!comparison.equal);
    assert!(comparison.differences.contains(&"live"));
    Ok(())
}

#[tokio::test]
async fn scan_is_read_only() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let content = insert_json(&database, CODEC_JSON, &serde_json::json!({"content": 1}))?;
    insert_evidence(&database, "ev-1", "applied", &content)?;
    let changes_before = read(&database, |connection| {
        Ok(connection.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))?)
    })?;
    let report = scan_content_inventory(&database).await?;
    assert_eq!(report.outcome, InventoryOutcome::Complete);
    let changes_after = read(&database, |connection| {
        Ok(connection.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))?)
    })?;
    assert_eq!(changes_before, changes_after);
    Ok(())
}

#[tokio::test]
async fn scan_identity_mismatch_is_rejected() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let mut expected = ContentInventoryScope::from_database(&database);
    expected.database_id = "another-database".into();
    let inner = database
        .transaction_blocking(None, |transaction| {
            Ok(scan_content_inventory_in(transaction, &expected))
        })
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    assert!(matches!(
        inner,
        Err(ContentInventoryError::IdentityMismatch)
    ));
    Ok(())
}

#[tokio::test]
async fn format_11_disposable_copy_cleanup_keeps_live_content_and_reopens() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = open_database(&root)?;
    let live = insert_json(
        &database,
        CODEC_JSON,
        &serde_json::json!({"retained": true}),
    )?;
    let orphan = insert_text(&database, "disposable orphan")?;
    insert_evidence(&database, "kept-evidence", "applied", &live)?;
    let before = scan_content_inventory(&database).await?;
    assert_eq!(before.outcome, InventoryOutcome::Complete);
    assert_eq!(before.scan.candidate, BTreeSet::from([orphan.clone()]));
    let copy_path = root.path().join("copy.sqlite");
    database.backup_to(&copy_path)?;
    let mut copy = Connection::open(&copy_path)?;
    copy.execute_batch("PRAGMA foreign_keys=ON")?;
    let transaction = copy
        .transaction_with_behavior(echo_agent::sqlite::rusqlite::TransactionBehavior::Immediate)?;
    let current = scan_content_inventory_in(&transaction, &before.scope)?;
    assert_eq!(current.scan.pool_fingerprint, before.scan.pool_fingerprint);
    assert_eq!(current.outcome, InventoryOutcome::Complete);
    for id in &current.scan.candidate {
        assert_eq!(
            transaction.execute(
                "DELETE FROM echo_agent_content_blob WHERE content_id=?1",
                [id]
            )?,
            1
        );
    }
    let fk_count: i64 =
        transaction.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })?;
    assert_eq!(fk_count, 0);
    assert_eq!(
        transaction.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?,
        "ok"
    );
    let after = scan_content_inventory_in(&transaction, &before.scope)?;
    assert_eq!(after.outcome, InventoryOutcome::Complete);
    assert!(after.scan.candidate.is_empty());
    assert!(after.scan.live.contains(&live));
    assert_eq!(
        get_content(&transaction, &live)?.map(|(_, bytes)| bytes),
        Some(serde_json::to_vec(&serde_json::json!({"retained": true}))?)
    );
    transaction.commit()?;
    drop(copy);
    let reopened = crate::state::sqlite::open_workspace_database(
        &copy_path,
        "inventory-generation",
        "inventory-workspace",
    )?;
    let reopened_report = scan_content_inventory(&reopened).await?;
    assert!(reopened_report.scan.live.contains(&live));
    assert!(!reopened_report.scan.pool.contains_key(&orphan));
    // 原库保持只读。副本再次备份后仍能独立识别格式和身份。
    let original = scan_content_inventory(&database).await?;
    assert_eq!(original.scan.pool_fingerprint, before.scan.pool_fingerprint);
    let second_backup = root.path().join("cleaned-backup.sqlite");
    reopened.backup_to(&second_backup)?;
    let receipt = crate::application_backup::inspect_application_snapshot(&second_backup)?;
    assert_eq!(receipt.database_id, before.scope.database_id);
    Ok(())
}
