use super::*;

fn row(id: i64, role: &str, message_id: &str) -> anyhow::Result<StoredMessage> {
    let message = match role {
        "user" => echo_agent::llm::types::Message::user("你好🙂".to_string()),
        "assistant" => echo_agent::llm::types::Message::assistant("你好🙂".to_string()),
        _ => return Err(anyhow::anyhow!("unsupported test role")),
    };
    let mut row = echo_agent::memory::project_message("conversation", &message)?;
    row.id = Some(id);
    row.created_at = "2026-11-13T00:00:00Z".into();
    let mut metadata: serde_json::Value = serde_json::from_str(
        row.attachments_json
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("missing canonical metadata"))?,
    )?;
    metadata
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("canonical metadata not object"))?
        .insert("message_id".into(), message_id.into());
    row.attachments_json = Some(serde_json::to_string(&metadata)?);
    Ok(row)
}

#[test]
fn stable_deep_page_anchor_resolves_full_canonical_turn_without_number_loss() -> anyhow::Result<()>
{
    let rows = vec![
        row(1, "user", "old")?,
        row(2, "assistant", "old-reply")?,
        row(9_007_199_254_740_993, "user", "deep")?,
        row(9_007_199_254_740_994, "assistant", "deep-reply")?,
    ];
    let anchor = ConversationOperationAnchor::History {
        history_message_id: "9007199254740993".into(),
        snapshot_id: "snapshot".into(),
    };
    assert_eq!(resolve_operation_turn(&rows, &anchor)?, 1);
    assert_eq!(
        resolve_operation_turn(
            &rows,
            &ConversationOperationAnchor::Live {
                message_id: "deep-reply".into()
            }
        )?,
        1
    );
    let prefix = super::super::branch_prefix(
        &rows,
        resolve_operation_turn(&rows, &anchor)?,
        "fork",
        false,
    )?;
    assert_eq!(prefix.len(), 2);
    assert_eq!(
        prefix.last().and_then(|message| message.content.as_deref()),
        Some("你好🙂")
    );
    Ok(())
}

#[test]
fn operation_anchor_rejects_unknown_ambiguous_and_noncanonical_ids() -> anyhow::Result<()> {
    let rows = vec![
        row(1, "user", "reused")?,
        row(2, "assistant", "reply")?,
        row(3, "user", "reused")?,
    ];
    assert!(
        resolve_operation_turn(
            &rows,
            &ConversationOperationAnchor::Live {
                message_id: "reused".into()
            }
        )
        .is_err()
    );
    for id in ["9007199254740993", "01", "-1", "0", "9223372036854775808"] {
        assert!(
            resolve_operation_turn(
                &rows,
                &ConversationOperationAnchor::History {
                    history_message_id: id.into(),
                    snapshot_id: "snapshot".into()
                }
            )
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn first_page_limit_is_bounded_and_wire_budget_counts_json_escaping() -> anyhow::Result<()> {
    assert_eq!(page_limit(None)?, 50);
    assert_eq!(page_limit(Some(usize::MAX))?, 50);
    assert_eq!(page_limit(Some(1))?, 1);
    assert!(page_limit(Some(0)).is_err());
    assert!(
        ensure_response_budget(&serde_json::json!({"content":"\"".repeat(RESPONSE_BYTE_BUDGET)}))
            .is_err()
    );
    Ok(())
}

#[test]
fn frozen_operation_does_not_adopt_a_reply_appended_after_its_snapshot() -> anyhow::Result<()> {
    let mut rows = vec![
        row(1, "user", "old")?,
        row(2, "assistant", "reply")?,
        row(3, "user", "selected")?,
        row(4, "assistant", "late-reply")?,
    ];
    retain_frozen_rows(
        &mut rows,
        Some(FrozenHistoryPrefix {
            message_count: 3,
            tail_id: Some(3),
        }),
    )?;
    assert_eq!(rows.len(), 3);
    assert!(super::super::branch_prefix(&rows, 1, "fork", true).is_err());
    assert_eq!(
        super::super::branch_prefix(&rows, 1, "edit", false)?.len(),
        2
    );
    Ok(())
}

#[test]
fn defensive_frozen_prefix_excludes_a_hypothetical_low_id_tail() -> anyhow::Result<()> {
    // 仅为纯helper的防御性输入，不是正常SQLite producer的复现：
    // TranscriptProjectionBatch::prepare拒绝携带backend id，save_messages会轮换generation。
    let mut rows = vec![
        row(100, "user", "frozen-input")?,
        row(200, "assistant", "frozen-reply")?,
        row(50, "assistant", "late-low-id")?,
    ];
    retain_frozen_rows(
        &mut rows,
        Some(FrozenHistoryPrefix {
            message_count: 2,
            tail_id: Some(200),
        }),
    )?;
    assert_eq!(
        rows.iter()
            .filter_map(|message| message.id)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );
    Ok(())
}

#[test]
fn frozen_prefix_preserves_nonmonotonic_ids_in_canonical_order() -> anyhow::Result<()> {
    // 合法初始消息可按canonical顺序拥有非单调ID；frozen_head表示尾行100，而不是max200。
    // Store实际producer场景由Main验证；此处只验证消费helper不得误丢冻结前缀中的200。
    let mut rows = vec![
        row(200, "user", "first-canonical")?,
        row(100, "assistant", "tail-canonical")?,
        row(201, "assistant", "later-auto-id")?,
    ];
    retain_frozen_rows(
        &mut rows,
        Some(FrozenHistoryPrefix {
            message_count: 2,
            tail_id: Some(100),
        }),
    )?;
    assert_eq!(
        rows.iter()
            .filter_map(|message| message.id)
            .collect::<Vec<_>>(),
        vec![200, 100]
    );
    let anchor = |id: &str| ConversationOperationAnchor::History {
        history_message_id: id.into(),
        snapshot_id: "validated-snapshot".into(),
    };
    assert_eq!(resolve_operation_turn(&rows, &anchor("200"))?, 0);
    assert!(resolve_operation_turn(&rows, &anchor("201")).is_err());
    Ok(())
}

#[test]
fn frozen_prefix_rejects_short_history_or_mismatched_tail_and_accepts_empty() -> anyhow::Result<()>
{
    let rows = vec![row(200, "user", "first")?, row(100, "assistant", "last")?];
    assert!(
        retain_frozen_rows(
            &mut rows.clone(),
            Some(FrozenHistoryPrefix {
                message_count: 3,
                tail_id: Some(100)
            })
        )
        .is_err()
    );
    assert!(
        retain_frozen_rows(
            &mut rows.clone(),
            Some(FrozenHistoryPrefix {
                message_count: 2,
                tail_id: Some(200)
            })
        )
        .is_err()
    );
    let mut empty = rows;
    retain_frozen_rows(
        &mut empty,
        Some(FrozenHistoryPrefix {
            message_count: 0,
            tail_id: None,
        }),
    )?;
    assert!(empty.is_empty());
    Ok(())
}

#[test]
fn frozen_prefix_parses_only_validated_exact_count_and_tail_shapes() -> anyhow::Result<()> {
    let mut snapshot = echo_agent::memory::StoreHistorySnapshot {
        snapshot_id: "opaque".into(),
        database_id: "db".into(),
        conversation_id: "conversation".into(),
        conversation_epoch: Some(1),
        transcript_generation: "generation".into(),
        frozen_head: Some("100".into()),
        frozen_message_count: "2".into(),
    };
    let prefix = FrozenHistoryPrefix::from_validated(&snapshot)?;
    assert_eq!(prefix.message_count, 2);
    assert_eq!(prefix.tail_id, Some(100));
    for invalid in ["-1", "02", "+2", "not-a-count", "184467440737095516160"] {
        snapshot.frozen_message_count = invalid.into();
        assert!(FrozenHistoryPrefix::from_validated(&snapshot).is_err());
    }
    snapshot.frozen_message_count = "0".into();
    assert!(FrozenHistoryPrefix::from_validated(&snapshot).is_err());
    snapshot.frozen_head = None;
    assert_eq!(
        FrozenHistoryPrefix::from_validated(&snapshot)?.message_count,
        0
    );
    snapshot.frozen_message_count = "2".into();
    assert!(FrozenHistoryPrefix::from_validated(&snapshot).is_err());
    Ok(())
}

#[test]
fn snapshot_token_rejects_workspace_replacement_and_cross_conversation() -> anyhow::Result<()> {
    let snapshot = ScopedSnapshot {
        workspace_id: "workspace".into(),
        workspace_generation: "generation-a".into(),
        conversation_id: "conversation".into(),
        store_snapshot: "store-source".into(),
    };
    let encoded = encode_token(&snapshot)?;
    let decoded: ScopedSnapshot = decode_token(&encoded)?;
    decoded.validate_scope("workspace", "generation-a", "conversation")?;
    assert!(
        decoded
            .validate_scope("workspace", "generation-b", "conversation")
            .is_err()
    );
    assert!(
        decoded
            .validate_scope("workspace", "generation-a", "other")
            .is_err()
    );
    assert!(decode_token::<ScopedSnapshot>("invalid").is_err());
    Ok(())
}

#[test]
fn tool_page_boundary_remains_pending_until_its_call_is_in_the_page() -> anyhow::Result<()> {
    let call = echo_agent::llm::types::ToolCall {
        provider_source: None,
        id: "call".into(),
        call_type: "function".into(),
        function: echo_agent::llm::types::FunctionCall {
            name: "shell".into(),
            arguments: "{}".into(),
        },
    };
    let stored_call = echo_agent::memory::project_message(
        "conversation",
        &echo_agent::llm::types::Message::assistant_with_tools(vec![call]),
    )?;
    let stored_result = echo_agent::memory::project_message(
        "conversation",
        &echo_agent::llm::types::Message::tool_result(
            "call".into(),
            "shell".into(),
            "中文🙂".into(),
        ),
    )?;
    let mut call = super::super::project_stored_message(stored_call)?;
    call.message_id = Some("turn".into());
    let result = super::super::project_stored_message(stored_result)?;
    let (lookups, pending) =
        page_tool_lookups(std::slice::from_ref(&result), "workspace", "conversation");
    assert!(lookups.is_empty());
    assert_eq!(pending, 1);
    let (lookups, pending) = page_tool_lookups(&[call, result], "workspace", "conversation");
    assert_eq!(lookups.len(), 1);
    assert_eq!(pending, 0);
    Ok(())
}

#[test]
fn body_permission_uses_role_and_view_presence_instead_of_native_version_presence() {
    assert!(content_ref_allowed("user", true, None, None, false));
    assert!(content_ref_allowed("user", false, None, None, false));
    assert!(!content_ref_allowed("user", true, None, None, true));
    assert!(content_ref_allowed("tool", true, None, None, false));
    assert!(!content_ref_allowed("tool", false, None, None, false));
    assert!(content_ref_allowed("assistant", true, None, None, false));
    assert!(!content_ref_allowed(
        "assistant",
        true,
        Some(3),
        Some(0),
        false
    ));
    assert!(!content_ref_allowed("assistant", false, None, None, false));
}

#[test]
fn subagent_lifecycle_without_tool_call_id_keeps_page_details_pending() -> anyhow::Result<()> {
    use echo_agent_app_core::api::chat_event_log::{
        NativeJournalCursor, NativePresentationPayload, NativePresentationRecord,
        NativePresentationScope, NativePresentationSupplement,
    };
    use echo_agent_app_core::api::conversation_projection::NativeTurnSource;
    use echo_agent_app_core::api::tasks::task_runtime::{RuntimeEventKind, executor::ExecEvent};
    let mut message = super::super::project_stored_message(row(1, "assistant", "turn")?)?;
    let source = NativeTurnSource {
        workspace_id: "workspace".into(),
        conversation_id: "conversation".into(),
        root_turn_id: "turn".into(),
        turn_id: "turn".into(),
        execution_id: "execution".into(),
    };
    let record = NativePresentationRecord {
        cursor: NativeJournalCursor {
            stream_id: "stream".into(),
            sequence: 1,
        },
        event_id: "started-event".into(),
        content_hash: "source-hash".into(),
        timestamp: chrono::Utc::now(),
        scope: NativePresentationScope {
            workspace_id: "workspace".into(),
            conversation_id: Some("conversation".into()),
            root_turn_id: "turn".into(),
            turn_id: "turn".into(),
            message_id: "turn".into(),
        },
        payload: NativePresentationPayload::Subagent {
            event: Box::new(ExecEvent::invocation(
                "workspace",
                "conversation",
                "run",
                "subagent",
                RuntimeEventKind::Started,
                serde_json::json!({"title":"探索"}),
            )),
        },
    };
    let mut completed = record.clone();
    completed.event_id = "completed-event".into();
    completed.content_hash = "completed-source-hash".into();
    completed.cursor.sequence = 2;
    if let NativePresentationPayload::Subagent { event } = &mut completed.payload {
        event.event = RuntimeEventKind::Completed;
        event.payload = serde_json::json!({"summary":"探索完成"});
    }
    message.turn_source = Some(source.clone());
    message.native_presentation = Some(NativePresentationSupplement {
        source,
        journal_identity: echo_agent::state::journal::JournalIdentity::new(),
        through_sequence: 2,
        first_observed_sequence: 1,
        prefix_complete: true,
        records: vec![record, completed],
    });
    let (lookups, pending) = page_tool_lookups(&[message], "workspace", "conversation");
    assert!(lookups.is_empty());
    assert_eq!(pending, 1);
    Ok(())
}
