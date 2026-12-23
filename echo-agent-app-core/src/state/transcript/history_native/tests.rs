use std::time::Duration;

use anyhow::{Context, Result};
use echo_agent::{
    agent::AssistantPhase,
    llm::types::{FunctionCall, Message, ReasoningBlock},
    memory::{ConversationStore, StoreHistoryPageRequest},
};

use super::*;

#[tokio::test]
async fn compact_native_history_preserves_message_level_coordinates_and_large_fields() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let store = TranscriptStore::open(
        &directory.path().join("state.sqlite"),
        "product",
        "workspace",
    )?;
    store.create_conversation("chat", 1)?;
    let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
    let status = ExecutionStatus {
        adapter_generated: false,
        execution_id: "execution".into(),
        request_id: Some("request".into()),
        sequence: u64::MAX,
        phase: echo_agent::agent::AgentPhase::Terminal,
        status: echo_agent::agent::ExecutionStatusKind::Failed,
        reason: Some("原始原因🧪".repeat(1000)),
    };
    let provider = ProviderResponseMetadata {
        replay: Default::default(),
        protocol: echo_agent::llm::LlmApiProtocol::Responses,
        provider: "test".into(),
        request_id: Some("request".into()),
        model: Some(serde_json::Value::Null),
        stop_reason: None,
        stop_sequence: None,
        status: None,
        incomplete_details: None,
        usage: Some(serde_json::json!({"count": u64::MAX, "large": "原始值".repeat(20000)})),
    };
    let mut message = Message::assistant("unconfirmed".into());
    message.execution_status = Some(status.clone());
    message.provider_response = Some(provider.clone());
    let id = store.append("chat", 1, "native", message)?;
    let request = StoreHistoryPageRequest {
        conversation_id: "chat".into(),
        snapshot: None,
        before: None,
        limit: 1,
        byte_budget: 8192,
    };
    let page = store.get_history_page(context, request.clone()).await?;
    let info = &page.message_info[&id.to_string()];
    assert!(page.messages[0].content.is_none());
    let StoreHistoryField::Loaded { value, .. } = &info.execution_coordinates else {
        anyhow::bail!("execution coordinates missing");
    };
    assert_eq!(value, &StoreHistoryExecutionCoordinates::from(&status));
    let StoreHistoryField::Loaded { value, .. } = &info.provider_response_coordinates else {
        anyhow::bail!("provider coordinates missing");
    };
    assert_eq!(
        value,
        &StoreHistoryProviderResponseCoordinates::from(&provider)
    );
    let StoreHistoryField::Deferred {
        reference: status_ref,
    } = &info.execution_status
    else {
        anyhow::bail!("large status was not deferred");
    };
    let StoreHistoryField::Deferred {
        reference: provider_ref,
    } = &info.provider_response
    else {
        anyhow::bail!("large provider response was not deferred");
    };
    for (reference, expected) in [
        (status_ref, serde_json::to_string(&status)?),
        (provider_ref, serde_json::to_string(&provider)?),
    ] {
        let mut restored = String::new();
        let mut cursor = None;
        loop {
            let chunk = store
                .read_history_content(
                    context,
                    StoreHistoryContentRequest {
                        conversation_id: "chat".into(),
                        snapshot: page.snapshot.snapshot_id.clone(),
                        reference: reference.reference.clone(),
                        cursor,
                        limit: 4096,
                    },
                )
                .await?;
            restored.push_str(&chunk.content);
            if chunk.complete {
                break;
            }
            cursor = chunk.next_cursor;
        }
        assert_eq!(restored, expected);
    }
    let dialogue = store
        .get_dialogue_history_page(context, request, false)
        .await?;
    let info = &dialogue.message_info[&id.to_string()];
    assert!(matches!(
        info.execution_coordinates,
        StoreHistoryField::Loaded { .. }
    ));
    assert!(matches!(info.provider_response, StoreHistoryField::Absent));
    Ok(())
}

#[tokio::test]
async fn compact_native_history_preserves_order_scope_and_deferred_fields() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = TranscriptStore::open(
        &directory.path().join("state.sqlite"),
        "product",
        "workspace",
    )?;
    store.create_conversation("chat", 1)?;
    store.create_conversation("other", 1)?;
    let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
    let large = "你🧪".repeat(10_000);
    let reasoning = ReasoningBlock::Redacted { data: "raw".into() };
    let raw = AssistantMessageBlock {
        provider_source: None,
        block_id: "block".into(),
        request_id: "request".into(),
        sequence: u64::MAX,
        phase: AssistantPhase::Reasoning,
        delta: large.clone(),
        complete: true,
        provider: None,
        reasoning: Some(reasoning.clone()),
    };
    let approved = AssistantMessageBlock {
        phase: AssistantPhase::Commentary,
        delta: "approved".into(),
        reasoning: None,
        ..raw.clone()
    };
    let mut message = Message::assistant("unconfirmed final".into());
    message.assistant_blocks = Some(vec![raw.clone(), raw.clone()]);
    message.approved_assistant_blocks = Some(vec![approved.clone()]);
    let mut arguments = serde_json::json!({ "name": large }).to_string();
    arguments.insert(1, ' ');
    message.tool_calls = Some(vec![ToolCall {
        provider_source: None,
        id: "call".into(),
        call_type: "function".into(),
        function: FunctionCall {
            name: "run".into(),
            arguments: arguments.clone(),
        },
    }]);
    let expected_digest = digest(canonical_json_bytes(&message)?);
    let id = store.append("chat", 1, "mixed", message)?;
    let page = store
        .get_history_page(
            context,
            StoreHistoryPageRequest {
                conversation_id: "chat".into(),
                snapshot: None,
                before: None,
                limit: 10,
                byte_budget: 8192,
            },
        )
        .await?;
    assert_eq!(page.messages.len(), 1);
    assert!(page.messages[0].content.is_none());
    let info = &page.message_info[&id.to_string()];
    let native = info
        .native_manifest
        .as_ref()
        .context("native manifest missing")?;
    assert!(native.candidate_content.is_none());
    assert_eq!(native.message_digest, expected_digest);
    let raw_view = native.raw.as_ref().context("raw view missing")?;
    let approved_view = native.approved.as_ref().context("approved view missing")?;
    assert_eq!(raw_view.block_count, 2);
    assert_eq!(approved_view.block_count, 1);
    let raw_request = StoreHistoryPartPageRequest {
        conversation_id: "chat".into(),
        snapshot: page.snapshot.snapshot_id.clone(),
        view_reference: raw_view.reference.clone(),
        after: None,
        limit: 1,
        byte_budget: 8192,
    };
    let first = store
        .get_history_part_page(context, raw_request.clone())
        .await?;
    assert_eq!(first.items[0].position, "0");
    assert_eq!(first.items[0].sequence, u64::MAX.to_string());
    let second = store
        .get_history_part_page(
            context,
            StoreHistoryPartPageRequest {
                after: first.next_after.clone(),
                ..raw_request.clone()
            },
        )
        .await?;
    assert_eq!(second.items[0].position, "1");
    assert_eq!(
        second.items[0].publication_digest,
        first.items[0].publication_digest
    );
    assert!(!second.has_more);
    let approved_request = StoreHistoryPartPageRequest {
        view_reference: approved_view.reference.clone(),
        ..raw_request.clone()
    };
    assert!(
        store
            .get_history_part_page(
                context,
                StoreHistoryPartPageRequest {
                    after: first.next_after.clone(),
                    ..approved_request.clone()
                }
            )
            .await
            .is_err()
    );
    let approved_page = store
        .get_history_part_page(context, approved_request)
        .await?;
    assert!(!approved_page.items[0].reasoning_present);
    assert_ne!(
        approved_page.items[0].publication_digest,
        first.items[0].publication_digest
    );
    assert!(
        store
            .get_history_part_page(
                context,
                StoreHistoryPartPageRequest {
                    conversation_id: "other".into(),
                    ..raw_request
                }
            )
            .await
            .is_err()
    );

    let calls = store
        .get_history_tool_call_page(
            context,
            StoreHistoryToolCallPageRequest {
                conversation_id: "chat".into(),
                snapshot: page.snapshot.snapshot_id.clone(),
                reference: info
                    .tool_calls
                    .as_ref()
                    .context("tool view missing")?
                    .reference
                    .clone(),
                after: None,
                limit: 2,
                byte_budget: 8192,
            },
        )
        .await?;
    let StoreHistoryField::Deferred { reference: tool } = &calls.items[0].arguments else {
        anyhow::bail!("large tool arguments were not deferred");
    };
    let reasoning_ref = first.items[0]
        .reasoning
        .as_ref()
        .context("reasoning ref missing")?;
    for (reference, expected) in [
        (&first.items[0].delta, large),
        (reasoning_ref, serde_json::to_string(&reasoning)?),
        (tool, arguments),
    ] {
        let mut restored = String::new();
        let mut cursor = None;
        loop {
            let chunk = store
                .read_history_content(
                    context,
                    StoreHistoryContentRequest {
                        conversation_id: "chat".into(),
                        snapshot: page.snapshot.snapshot_id.clone(),
                        reference: reference.reference.clone(),
                        cursor,
                        limit: 4096,
                    },
                )
                .await?;
            restored.push_str(&chunk.content);
            if chunk.complete {
                break;
            }
            cursor = chunk.next_cursor;
        }
        assert_eq!(restored, expected);
    }
    store.retire_conversation("chat", 1)?;
    assert!(
        store
            .read_history_content(
                context,
                StoreHistoryContentRequest {
                    conversation_id: "chat".into(),
                    snapshot: page.snapshot.snapshot_id,
                    reference: tool.reference.clone(),
                    cursor: None,
                    limit: 4096,
                }
            )
            .await
            .is_err()
    );
    Ok(())
}
