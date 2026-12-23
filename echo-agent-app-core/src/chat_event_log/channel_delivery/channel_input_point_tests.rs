use super::*;
use crate::conversation_input::{
    ChannelExecutionIntent, ChannelInputBinding, FrozenChannelContext,
};

fn input_address(workspace: &str, conversation: &str) -> ConversationInputAddress {
    ConversationInputAddress {
        workspace_id: workspace.into(),
        conversation_id: conversation.into(),
    }
}

fn channel_payload(
    address: &ConversationInputAddress,
) -> Result<ConversationInputPayload, ConversationInputError> {
    ConversationInputPayload::new_for_channel(
        address,
        "original provider text\n🙂".into(),
        Vec::new(),
        Some("original-domain".into()),
        ChannelInputBinding {
            version: 1,
            channel_id: "weixin".into(),
            account_id: "original-account".into(),
            credential_generation: "original-credentials".into(),
            peer_id: "original-peer".into(),
            provider_message_id: "original-message".into(),
            workspace_generation: "original-workspace-generation".into(),
            context: FrozenChannelContext::Absent,
            execution: ChannelExecutionIntent::Chat,
        },
    )
}

#[tokio::test]
async fn point_input_reads_one_original_row_after_prune_and_cold_with_100k_unrelated_terminals()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let retention = ChatEventRetention {
        segment_rollover_bytes: 1,
        max_segments: 1,
        max_replay_events: 1,
    };
    let log = Arc::new(ChatEventLog::open(directory.path(), retention)?);
    let address = input_address("workspace", "conversation");
    let payload = channel_payload(&address)?;
    let admitted = log
        .submit_conversation_input(address.clone(), "original-input".into(), payload.clone())
        .await?;
    let terminal = log.cancel_conversation_input(admitted.identity).await?;
    for _ in 0..4 {
        log.append(
            "workspace",
            Some("conversation"),
            "noise",
            ChatDriverEvent::TurnStatus {
                status: "running".into(),
            },
        )?;
    }
    let database = log.sqlite_database()?;
    write_business(&database, |connection| {
        let body = echo_agent::sqlite::put_json(
            connection,
            echo_agent::sqlite::CODEC_JSON,
            &serde_json::json!({"unrelated":"deliberately not a typed input"}),
        )?;
        let count=connection.execute("WITH RECURSIVE seq(n) AS(VALUES(0) UNION ALL SELECT n+1 FROM seq WHERE n+1<100000)
                INSERT INTO echo_product_chat_control(workspace_id,conversation_id,control_id,turn_id,control_kind,status,revision,position,payload_content_id)
                SELECT 'workspace','conversation',printf('settled-input-%06d',n),NULL,'queued_input','turn_settled_drained',?1,NULL,?2 FROM seq",
                echo_agent::sqlite::rusqlite::params![echo_agent::sqlite::encode_sequence(1).to_vec(),body])
                .map_err(|error|storage_error("create unrelated settled input fixtures",error))?;
        assert_eq!(count, 100000);
        Ok(())
    })?;
    assert_eq!(
        log.replay("workspace", Some("conversation"), "noise", 0)?
            .events
            .len(),
        1
    );
    drop(database);
    drop(log);
    let cold = Arc::new(ChatEventLog::open(directory.path(), retention)?);
    assert!(cold.streams.is_empty());
    let current = cold
        .channel_input_by_id(&address, "original-input")
        .await?
        .expect("exact current terminal survives pruning");
    assert_eq!(current.receipt.identity, terminal.identity);
    assert_eq!(current.receipt.phase, ConversationInputPhase::Cancelled);
    assert_eq!(current.receipt.queue_revision, terminal.queue_revision);
    assert_eq!(
        serde_json::to_value(current.payload)?,
        serde_json::to_value(payload)?
    );
    assert!(
        cold.streams.is_empty(),
        "point lookup must not load active recovery authorities or parse unrelated terminals"
    );
    assert!(
        cold.channel_input_by_id(&address, "missing-input")
            .await?
            .is_none()
    );
    assert!(
        cold.channel_input_by_id(
            &input_address("foreign-workspace", "conversation"),
            "original-input"
        )
        .await?
        .is_none()
    );
    assert!(
        cold.channel_input_by_id(
            &input_address("workspace", "foreign-conversation"),
            "original-input"
        )
        .await?
        .is_none()
    );
    assert!(
        cold.channel_input_by_id(&address, "settled-input-000000")
            .await
            .is_err(),
        "a selected corrupt terminal cannot be treated as missing"
    );
    let before = cold
        .store
        .get()?
        .latest_change_position("workspace", "conversation")?;
    assert!(
        cold.channel_input_by_id(&input_address("absent", "absent"), "never-created")
            .await?
            .is_none()
    );
    assert!(!cold.store.get()?.scope_exists("absent", "absent")?);
    assert_eq!(
        cold.store
            .get()?
            .latest_change_position("workspace", "conversation")?,
        before
    );
    Ok(())
}

#[tokio::test]
async fn point_input_keeps_attempt_target_and_rejects_foreign_identity_digest_and_headers()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let log = Arc::new(ChatEventLog::open(directory.path(), Default::default())?);
    let address = input_address("workspace", "conversation");
    let original = log
        .submit_conversation_input(
            address.clone(),
            "selected".into(),
            channel_payload(&address)?,
        )
        .await?;
    let started = log
        .start_selected_conversation_input(
            original.identity,
            original.queue_revision,
            "actual-turn".into(),
        )
        .await?;
    let attempt =
        conversation_input_attempt_from_receipt(&started.receipt).expect("actual original attempt");
    log.append_conversation_input_fact(ConversationInputFact::TaskRunTargetBound {
        attempt: attempt.clone(),
        run_id: "original-task-run".into(),
        bound_at_ms: echo_agent::utils::time::now_millis(),
    })
    .await?;
    let current = log
        .channel_input_by_id(&address, "selected")
        .await?
        .expect("actual original current attempt");
    assert_eq!(current.receipt.identity, attempt.identity);
    assert_eq!(current.receipt.attempt, Some(attempt.attempt));
    assert_eq!(
        current.receipt.attempt_id.as_deref(),
        Some(attempt.attempt_id.as_str())
    );
    assert_eq!(current.receipt.turn_id.as_deref(), Some("actual-turn"));
    let target = current.task_target.expect("original TaskRun target");
    assert_eq!(target.run_id, "original-task-run");
    assert_eq!(target.turn_id, "actual-turn");
    assert_eq!(target.identity, attempt.identity);
    let store = log.store.get()?;
    let scope = chat_event_scope("workspace", "conversation");
    let original_row = store
        .conversation_control("workspace", "conversation", "selected")?
        .expect("source control");
    let queue = store
        .conversation_control("workspace", "conversation", INPUT_QUEUE_CONTROL_ID)?
        .expect("source queue");
    for mutation in [
        "scope", "id", "digest", "binding", "phase", "kind", "target", "attempt",
    ] {
        let mut payload = original_row.payload.clone();
        let mut kind = original_row.control_kind.as_str();
        match mutation {
            "scope" => {
                payload["projection"]["receipt"]["identity"]["address"]["workspace_id"] =
                    serde_json::json!("foreign")
            }
            "id" => {
                payload["projection"]["receipt"]["identity"]["input_id"] =
                    serde_json::json!("foreign-id")
            }
            "digest" => {
                payload["projection"]["payload"]["text"] =
                    serde_json::json!("changed body with original SHA")
            }
            "binding" => {
                payload["projection"]["payload"]["channel_binding"]["credential_generation"] =
                    serde_json::json!("foreign-credentials")
            }
            "phase" => payload["projection"]["receipt"]["phase"] = serde_json::json!("cancelled"),
            "kind" => kind = CHAT_CONTROL_HITL,
            "target" => {
                payload["projection"]["task_target"]["identity"]["revision"] = serde_json::json!(99)
            }
            "attempt" => payload["projection"]["receipt"]["attempt_id"] = serde_json::Value::Null,
            _ => unreachable!(),
        }
        store.set_control(
            &scope,
            ChatControlWrite {
                control_id: "selected",
                turn_id: original_row.turn_id.as_deref(),
                control_kind: kind,
                status: &original_row.status,
                payload,
                position: original_row.position,
                expected_revision: None,
            },
        )?;
        assert!(
            log.channel_input_by_id(&address, "selected").await.is_err(),
            "selected corruption must be a real failure: {mutation}"
        );
    }
    store.set_control(
        &scope,
        ChatControlWrite {
            control_id: "selected",
            turn_id: original_row.turn_id.as_deref(),
            control_kind: &original_row.control_kind,
            status: &original_row.status,
            payload: original_row.payload,
            position: original_row.position,
            expected_revision: None,
        },
    )?;
    let mut bad_queue = queue.payload.clone();
    bad_queue["revision"] = serde_json::json!(0);
    store.set_control(
        &scope,
        ChatControlWrite {
            control_id: INPUT_QUEUE_CONTROL_ID,
            turn_id: None,
            control_kind: CHAT_CONTROL_INPUT_QUEUE,
            status: "current",
            payload: bad_queue,
            position: queue.position,
            expected_revision: None,
        },
    )?;
    assert!(
        log.channel_input_by_id(&address, "selected").await.is_err(),
        "queue revision corruption is not an empty projection"
    );
    Ok(())
}
