//! 历史首屏只恢复轮次，不得在没有终态凭据时显示候选正文。
use echo_agent::{
    agent::{
        AgentEvent, AgentPhase, AssistantMessageBlock, AssistantPhase, CancellationToken,
        EventEnvelope, EventIdentity, ExecutionStatus, ExecutionStatusKind,
    },
    llm::{
        LlmApiProtocol,
        types::{FunctionCall, Message, ProviderResponseMetadata, ToolCall},
    },
    memory::{
        ConversationStore, PersistenceCallContext, StoreHistoryField, StoreHistoryPageRequest,
    },
};
use echo_agent_app_core::api::{
    chat_driver::ChatDriverEvent, chat_event_log as chat, state::TranscriptStore,
};
use std::time::Duration;

#[tokio::test]
async fn dialogue_groups_tool_progress_without_opening_blocks_and_keeps_original_fallback()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = TranscriptStore::open(&dir.path().join("state.sqlite"), "generation", "workspace")?;
    store.create_conversation("chat", 1)?;
    let log = chat::ChatEventLog::from_database(store.database().clone())?;
    let cancel = CancellationToken::new();
    let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
    let id = EventIdentity::new("stream", "turn")?
        .with_conversation_id("chat")?
        .with_message_id("turn")?
        .with_execution_id("execution")?;
    let block = AssistantMessageBlock {
        provider_source: None,
        block_id: "progress".into(),
        request_id: "req".into(),
        sequence: 1,
        phase: AssistantPhase::Commentary,
        delta: "正在处理".into(),
        complete: true,
        provider: None,
        reasoning: None,
    };
    let mut row = Message::assistant("不能用候选正文替代最终回复".into());
    row.assistant_blocks = Some(vec![block.clone()]);
    row.approved_assistant_blocks = Some(vec![block.clone()]);
    row.tool_calls = Some(vec![ToolCall {
        provider_source: None,
        id: "call".into(),
        call_type: "function".into(),
        function: FunctionCall {
            name: "read_file".into(),
            arguments: "{}".into(),
        },
    }]);
    row.provider_response = Some(ProviderResponseMetadata {
        replay: Default::default(),
        provider: "local".into(),
        protocol: LlmApiProtocol::Responses,
        request_id: Some("req".into()),
        model: None,
        stop_reason: None,
        stop_sequence: None,
        status: None,
        incomplete_details: None,
        usage: None,
    });
    store.append("chat", 1, "progress", row)?;
    let append = |sequence, event| -> anyhow::Result<()> {
        log.append(
            "workspace",
            Some("chat"),
            "turn",
            ChatDriverEvent::Agent(Box::new(EventEnvelope::new(&id, sequence, None, event)?)),
        )?;
        Ok(())
    };
    append(1, AgentEvent::AssistantMessage { block })?;
    let page = store
        .get_dialogue_history_page(
            context,
            StoreHistoryPageRequest {
                conversation_id: "chat".into(),
                snapshot: None,
                before: None,
                limit: 40,
                byte_budget: 256 * 1024,
            },
            false,
        )
        .await?;
    let scope = chat::NativeHistoryManifestScope {
        workspace_id: "workspace".into(),
        workspace_generation: "generation".into(),
        store_snapshot: page.snapshot.clone(),
    };
    assert!(
        page.messages
            .first()
            .is_some_and(|row| row.content.is_none())
    );
    let info = page
        .message_info
        .values()
        .next()
        .ok_or_else(|| anyhow::anyhow!("缺少消息头"))?;
    assert!(matches!(info.provider_response, StoreHistoryField::Absent));
    let manifest = chat::read_native_history_manifest_selectors(
        &store,
        context,
        &scope,
        &page,
        256 * 1024,
        &cancel,
    )
    .await?;
    let selector = manifest
        .selectors
        .first()
        .ok_or_else(|| anyhow::anyhow!("缺少来源"))?;
    let approve =
        || chat::approve_dialogue_message(&log, &store, context, &scope, selector.clone(), &cancel);
    let before = approve().await?;
    assert_eq!(before.parts.len(), 1);
    assert!(!before.final_answer_confirmed);
    append(
        2,
        AgentEvent::ExecutionStatus(ExecutionStatus {
            adapter_generated: false,
            execution_id: "execution".into(),
            request_id: Some("req".into()),
            sequence: 2,
            phase: AgentPhase::Acting,
            status: ExecutionStatusKind::ToolPending,
            reason: None,
        }),
    )?;
    let after = approve().await?;
    assert!(after.parts.is_empty());
    assert!(after.turn_source.is_some());
    assert_eq!(after.turn_source, before.turn_source);
    assert!(!after.final_answer_confirmed && after.approved_content.is_none());
    let parts = chat::read_native_history_approved_part_selectors(
        &store,
        context,
        &manifest,
        chat::NativeApprovedPartRequest {
            message_id: selector.message_id.clone(),
            after: None,
            limit: 1,
            byte_budget: 16 * 1024,
        },
        &cancel,
    )
    .await?;
    let expanded =
        chat::approve_native_history_display_page(&log, &store, context, &parts, &cancel).await?;
    assert_eq!(expanded.parts.len(), 1);
    assert_eq!(expanded.turn_source, after.turn_source);
    cancel.cancel();
    assert!(approve().await.is_err());
    Ok(())
}
