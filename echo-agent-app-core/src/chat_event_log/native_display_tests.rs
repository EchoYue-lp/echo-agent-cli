use super::native_manifest::{NativeApprovedPartRequest, NativeHistoryManifestScope};
use super::*;
use echo_agent::agent::{
    AgentEvent, AssistantMessageBlock, AssistantPhase, CancellationToken, EventEnvelope,
    EventIdentity,
};
use echo_agent::llm::types::Message;
use echo_agent::memory::{
    ConversationStore, NewConversation, PersistenceCallContext, SqliteConversationStore,
    StoreHistoryPageRequest, project_message,
};
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};
const WS: &str = "display-workspace";
const CONV: &str = "display-conversation";
fn context() -> anyhow::Result<PersistenceCallContext> {
    Ok(PersistenceCallContext::with_timeout(
        std::time::Duration::from_secs(30),
    )?)
}
fn block(id: &str, body: &str) -> AssistantMessageBlock {
    AssistantMessageBlock {
        provider_source: None,
        block_id: id.into(),
        request_id: "request".into(),
        sequence: 1,
        phase: AssistantPhase::Commentary,
        delta: body.into(),
        complete: true,
        provider: None,
        reasoning: None,
    }
}
async fn fixture(
    message: &Message,
    blocks: &[AssistantMessageBlock],
    metadata: Option<serde_json::Value>,
) -> anyhow::Result<(SqliteConversationStore, ChatEventLog)> {
    let db = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "display-generation",
        Some(WS),
    )?;
    let store = SqliteConversationStore::from_database(db.clone())?;
    let log = ChatEventLog::from_database(db)?;
    store
        .create_conversation(NewConversation {
            conversation_id: CONV.into(),
            user_id: "test".into(),
            agent_type: None,
            title: None,
        })
        .await?;
    let identity = EventIdentity::new("original-stream", "root")?
        .with_conversation_id(CONV)?
        .with_message_id("root")?
        .with_execution_id("execution")?;
    for (index, block) in blocks.iter().enumerate() {
        log.append(
            WS,
            Some(CONV),
            "root",
            ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                &identity,
                u64::try_from(index)?.saturating_add(1),
                None,
                AgentEvent::AssistantMessage {
                    block: block.clone(),
                },
            )?)),
        )?;
    }
    let mut row = project_message(CONV, message)?;
    row.id = Some(1);
    if let Some(extra) = metadata {
        let mut value: serde_json::Value = serde_json::from_str(
            row.attachments_json
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("native metadata missing"))?,
        )?;
        for (key, entry) in extra
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("extra metadata must be object"))?
        {
            value
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("metadata must be object"))?
                .insert(key.clone(), entry.clone());
        }
        row.attachments_json = Some(serde_json::to_string(&value)?);
    }
    store.save_messages(CONV, &[row]).await?;
    Ok((store, log))
}
async fn selection(
    store: &SqliteConversationStore,
    after: Option<String>,
) -> anyhow::Result<super::native_manifest::NativeApprovedPartSelection> {
    let page = store
        .get_history_page(
            context()?,
            StoreHistoryPageRequest {
                conversation_id: CONV.into(),
                snapshot: None,
                before: None,
                limit: 1,
                byte_budget: 64 * 1024,
            },
        )
        .await?;
    let selectors = read_native_history_manifest_selectors(
        store,
        context()?,
        &NativeHistoryManifestScope {
            workspace_id: WS.into(),
            workspace_generation: "display-generation".into(),
            store_snapshot: page.snapshot.clone(),
        },
        &page,
        64 * 1024,
        &CancellationToken::new(),
    )
    .await?;
    Ok(read_native_history_approved_part_selectors(
        store,
        context()?,
        &selectors,
        NativeApprovedPartRequest {
            message_id: "1".into(),
            after,
            limit: 1,
            byte_budget: 64 * 1024,
        },
        &CancellationToken::new(),
    )
    .await?)
}
#[tokio::test]
async fn bounded_approved_witness_does_not_load_large_original_anchor_or_body() -> anyhow::Result<()>
{
    let first = block("large-single", &"原文🙂".repeat(400_000));
    let second = block("next", "下一块");
    let mut message = Message::assistant("candidate is not approved final".into());
    message.assistant_blocks = Some(vec![first.clone(), second.clone()]);
    message.approved_assistant_blocks = Some(vec![first.clone(), second.clone()]);
    let (store, log) = fixture(&message, &[first.clone(), second], None).await?;
    let selected = selection(&store, None).await?;
    assert!(
        selected
            .approved
            .as_ref()
            .and_then(|page| page.page.items.first())
            .and_then(|part| part.delta.bytes)
            .is_some_and(|bytes| bytes > 2_000_000)
    );
    // Poison the retired full-envelope anchor: bounded display must only query
    // the small original witness and the validated immutable part header.
    let key = native_publication_key("block", &first)?;
    log.store.get()?.database().transaction_blocking(None,|connection|{
        connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE content_id=(SELECT source_content_id FROM echo_product_chat_projection WHERE publication_key=?1)",echo_agent::sqlite::rusqlite::params![format!("anchor-source:{key}:0")]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;Ok(())})?;
    let approved = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selected,
        &CancellationToken::new(),
    )
    .await?;
    assert_eq!(approved.parts.len(), 1);
    assert!(approved.complete);
    assert!(approved.has_more);
    assert!(!approved.final_answer_confirmed);
    let encoded = serde_json::to_vec(&approved)?;
    assert!(encoded.len() < 32 * 1024);
    assert!(!String::from_utf8(encoded)?.contains("原文🙂原文🙂"));
    let mut wrong = selected.clone();
    wrong
        .approved
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("part missing"))?
        .page
        .items
        .first_mut()
        .ok_or_else(|| anyhow::anyhow!("part missing"))?
        .delta
        .sha256 = Some("0".repeat(64));
    assert!(
        approve_native_history_display_page(
            &log,
            &store,
            context()?,
            &wrong,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    // The approved reference authorizes a read, but actual returned bytes still
    // pass the existing content owner's fixed-window integrity verification.
    let reference = approved
        .parts
        .first()
        .ok_or_else(|| anyhow::anyhow!("approved part missing"))?
        .part
        .delta
        .reference
        .clone();
    let version = selected.selector.manifest.version_id.clone();
    store.database().transaction_blocking(None,|connection| {
        connection.execute("UPDATE echo_agent_content_blob SET payload=CAST(X'E99499' || substr(payload,4) AS BLOB) WHERE content_id=(SELECT d.delta_content_id FROM echo_agent_message_block_ref r JOIN echo_agent_output_delta d ON d.delta_id=r.delta_id WHERE r.version_id=?1 AND r.view_kind='approved' AND r.position=0)",echo_agent::sqlite::rusqlite::params![version])
            .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;Ok(())
    })?;
    assert!(
        store
            .read_history_content(
                context()?,
                echo_agent::memory::StoreHistoryContentRequest {
                    conversation_id: CONV.into(),
                    snapshot: approved.scope.store_snapshot.snapshot_id.clone(),
                    reference,
                    cursor: None,
                    limit: 1024,
                }
            )
            .await
            .is_err(),
        "a same-length valid-UTF8 damaged body cannot be returned just because its metadata was approved"
    );
    Ok(())
}
#[tokio::test]
async fn cross_page_duplicate_publication_and_foreign_source_are_rejected() -> anyhow::Result<()> {
    let original = block("same", "同一个原发布");
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(vec![original.clone()]);
    message.approved_assistant_blocks = Some(vec![original.clone(), original.clone()]);
    let (store, log) = fixture(&message, &[original], None).await?;
    let first = selection(&store, None).await?;
    let next = first
        .approved
        .as_ref()
        .and_then(|page| page.page.next_after.clone())
        .ok_or_else(|| anyhow::anyhow!("next page missing"))?;
    assert!(
        approve_native_history_display_page(
            &log,
            &store,
            context()?,
            &selection(&store, Some(next)).await?,
            &CancellationToken::new()
        )
        .await
        .is_err(),
        "limit=1 cannot hide reuse of the same original publication on a later approved page"
    );
    let mut foreign = first;
    foreign.scope.workspace_id = "foreign".into();
    let result = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &foreign,
        &CancellationToken::new(),
    )
    .await?;
    assert!(result.parts.is_empty());
    assert!(!result.complete);
    Ok(())
}

fn status() -> echo_agent::agent::ExecutionStatus {
    echo_agent::agent::ExecutionStatus {
        adapter_generated: false,
        execution_id: "execution".into(),
        request_id: Some("request".into()),
        sequence: 3,
        phase: echo_agent::agent::AgentPhase::Terminal,
        status: echo_agent::agent::ExecutionStatusKind::Settled,
        reason: None,
    }
}
fn append_agent(
    log: &ChatEventLog,
    sequence: u64,
    payload: AgentEvent,
) -> anyhow::Result<ChatEventEnvelope> {
    let identity = EventIdentity::new("original-stream", "root")?
        .with_conversation_id(CONV)?
        .with_message_id("root")?
        .with_execution_id("execution")?;
    Ok(log.append(
        WS,
        Some(CONV),
        "root",
        ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
            &identity, sequence, None, payload,
        )?)),
    )?)
}

#[tokio::test]
async fn final_content_requires_original_answer_settled_and_product_completion()
-> anyhow::Result<()> {
    let mut approved_block = block("final", "批准的最终正文🙂");
    approved_block.phase = AssistantPhase::FinalAnswer;
    let mut message = Message::assistant(approved_block.delta.clone());
    message.assistant_blocks = Some(vec![approved_block.clone()]);
    message.approved_assistant_blocks = Some(vec![approved_block.clone()]);
    message.execution_status = Some(status());
    let (store, log) = fixture(&message, &[approved_block], None).await?;
    append_agent(
        &log,
        2,
        AgentEvent::FinalAnswer(message.content.as_text().unwrap_or_default()),
    )?;
    append_agent(&log, 3, AgentEvent::ExecutionStatus(status()))?;
    let selected = selection(&store, None).await?;
    let before = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selected,
        &CancellationToken::new(),
    )
    .await?;
    assert!(!before.final_answer_confirmed);
    assert!(before.approved_content.is_none());
    log.append(
        WS,
        Some(CONV),
        "root",
        ChatDriverEvent::TurnStatus {
            status: "completed".into(),
        },
    )?;
    let after = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selected,
        &CancellationToken::new(),
    )
    .await?;
    assert!(after.final_answer_confirmed);
    assert!(after.approved_content.is_some());
    assert_eq!(
        after
            .final_answer_source
            .as_ref()
            .map(|source| source.execution_id.as_str()),
        Some("execution")
    );
    let mut changed = selected;
    changed
        .selector
        .manifest
        .candidate_content
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("content ref missing"))?
        .sha256 = Some("f".repeat(64));
    let rejected = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &changed,
        &CancellationToken::new(),
    )
    .await?;
    assert!(!rejected.final_answer_confirmed);
    assert!(rejected.approved_content.is_none());
    log.append(
        WS,
        Some(CONV),
        "root",
        ChatDriverEvent::TurnStatus {
            status: "failed".into(),
        },
    )?;
    let rejected = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selection(&store, None).await?,
        &CancellationToken::new(),
    )
    .await?;
    assert!(
        !rejected.final_answer_confirmed,
        "later product failure revokes final confirmation despite actual prior model final/Settled"
    );
    Ok(())
}

#[tokio::test]
async fn approved_presence_and_transformed_value_never_fall_back_to_raw() -> anyhow::Result<()> {
    for approved in [None, Some(Vec::new())] {
        let raw = block("raw", "未批准原文不得显示");
        let mut message = Message::assistant("candidate".into());
        message.assistant_blocks = Some(vec![raw.clone()]);
        message.approved_assistant_blocks = approved.clone();
        let (store, log) = fixture(&message, &[raw], None).await?;
        let selected = selection(&store, None).await?;
        assert_eq!(selected.approved.is_some(), approved.is_some());
        let result = approve_native_history_display_page(
            &log,
            &store,
            context()?,
            &selected,
            &CancellationToken::new(),
        )
        .await?;
        assert!(result.parts.is_empty());
        assert!(result.approved_content.is_none());
        assert!(!result.final_answer_confirmed);
    }
    let raw = block("raw", "未变换原文");
    let transformed = block("transformed", "原owner已批准变换🙂");
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(vec![raw.clone()]);
    message.approved_assistant_blocks = Some(vec![transformed.clone()]);
    let (store, log) = fixture(&message, &[raw, transformed.clone()], None).await?;
    let selected = selection(&store, None).await?;
    let result = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selected,
        &CancellationToken::new(),
    )
    .await?;
    assert_eq!(result.parts.len(), 1);
    assert_eq!(
        result.parts.first().map(|part| part.part.block_id.as_str()),
        Some("transformed")
    );
    let mut unissued = transformed;
    unissued.delta = "静默改写不是原发布".into();
    let mut changed = message;
    changed.approved_assistant_blocks = Some(vec![unissued]);
    let mut row = project_message(CONV, &changed)?;
    row.id = Some(1);
    store.save_messages(CONV, &[row]).await?;
    let result = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selection(&store, None).await?,
        &CancellationToken::new(),
    )
    .await?;
    assert!(result.parts.is_empty());
    assert!(
        !result.complete,
        "a changed approved payload without its original publication cannot become displayable"
    );
    Ok(())
}

#[tokio::test]
async fn import_receipt_remains_bound_to_original_serde_sha_scope_and_current_message()
-> anyhow::Result<()> {
    let original = block("imported", "源关闭以后仍可读的批准正文🙂");
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(vec![original.clone()]);
    message.approved_assistant_blocks = Some(vec![original.clone()]);
    let events = {
        let source = tempfile::tempdir()?;
        let log = ChatEventLog::open(source.path(), ChatEventRetention::default())?;
        let identity = EventIdentity::new("source-stream", "source-root")?
            .with_conversation_id("source-conversation")?
            .with_message_id("source-root")?
            .with_execution_id("source-execution")?;
        vec![log.append(
            "source-workspace",
            Some("source-conversation"),
            "source-root",
            ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                &identity,
                1,
                None,
                AgentEvent::AssistantMessage { block: original },
            )?)),
        )?]
    };
    let import = crate::conversation_projection::NativeHistoryImport {
        source_workspace_id: "source-workspace".into(),
        source_conversation_id: "source-conversation".into(),
        source_root_turn_id: "source-root".into(),
        source_turn_id: "source-root".into(),
        source_message_id: "source-root".into(),
        execution_id: "source-execution".into(),
        message_content_sha256: format!("{:x}", Sha256::digest(serde_json::to_vec(&message)?)),
        events,
    };
    let receipt =
        build_native_display_import_receipt(&message, &import).map_err(anyhow::Error::msg)?;
    assert_ne!(
        receipt.message_digest, receipt.original_message_serde_sha256,
        "the original serde SHA must not be reinterpreted as canonical Message digest"
    );
    let extra = serde_json::json!({"native_history_import":import,"native_display_import":receipt});
    let (store, log) = fixture(&message, &[], Some(extra)).await?;
    let selected = selection(&store, None).await?;
    let result = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selected,
        &CancellationToken::new(),
    )
    .await?;
    assert_eq!(result.parts.len(), 1);
    assert_eq!(
        result
            .turn_source
            .as_ref()
            .map(|source| source.workspace_id.as_str()),
        Some("source-workspace")
    );
    let mut wrong = selected.clone();
    if let super::native_manifest::NativeProvenanceField::Present { header, .. } =
        &mut wrong.selector.import
        && let echo_agent::memory::StoreHistoryField::Loaded { value, .. } =
            &mut header.source_turn_id
    {
        *value = "another-owner".into();
    }
    assert!(
        approve_native_history_display_page(
            &log,
            &store,
            context()?,
            &wrong,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    let mut wrong = selected;
    if let super::native_manifest::NativeProvenanceField::Present { header, .. } =
        &mut wrong.selector.import
        && let echo_agent::memory::StoreHistoryField::Loaded { value, .. } =
            &mut header.message_content_sha256
    {
        *value = "0".repeat(64);
    }
    let result = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &wrong,
        &CancellationToken::new(),
    )
    .await?;
    assert!(result.parts.is_empty());
    assert!(!result.complete);
    Ok(())
}

#[tokio::test]
async fn signed_reasoning_and_opaque_provider_source_stay_exact_behind_approved_refs()
-> anyhow::Result<()> {
    let signature = "signed {not-json} 18446744073709551615 🙂".repeat(4096);
    let mut reasoning = block("reasoning", "可读推理摘要🙂");
    reasoning.phase = AssistantPhase::Reasoning;
    reasoning.reasoning = Some(echo_agent::llm::types::ReasoningBlock::Signed {
        thinking: "原生推理内容".into(),
        signature: signature.clone(),
    });
    reasoning.provider_source = Some(echo_agent::llm::types::ProviderOutputSource {
        protocol: echo_agent::llm::LlmApiProtocol::Responses,
        request_id: "provider-request".into(),
        item_id: "opaque-id🙂".repeat(1024),
        output_index: u32::MAX,
        content_index: Some(u32::MAX),
        content_kind: Some("reasoning".into()),
        phase: Some("opaque-phase".into()),
    });
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(vec![reasoning.clone()]);
    message.approved_assistant_blocks = Some(vec![reasoning.clone()]);
    let (store, log) = fixture(&message, &[reasoning.clone()], None).await?;
    let selected = selection(&store, None).await?;
    let approved = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selected,
        &CancellationToken::new(),
    )
    .await?;
    let part = approved
        .parts
        .first()
        .ok_or_else(|| anyhow::anyhow!("approved reasoning part missing"))?;
    assert!(part.part.reasoning_present);
    assert!(
        part.part
            .reasoning
            .as_ref()
            .and_then(|reference| reference.bytes)
            .is_some_and(|bytes| bytes > 65536)
    );
    assert!(matches!(
        part.part.provider_source,
        echo_agent::memory::StoreHistoryField::Deferred { .. }
    ));
    assert!(!serde_json::to_string(&approved)?.contains("signed {not-json}"));
    let reference = part
        .part
        .reasoning
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("reasoning reference missing"))?;
    let expected = echo_agent::utils::canonical_json::canonical_json_bytes(
        reasoning
            .reasoning
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("reasoning missing"))?,
    )?;
    assert_eq!(
        reference.sha256,
        Some(format!("{:x}", Sha256::digest(&expected)))
    );
    let first = store
        .read_history_content(
            context()?,
            echo_agent::memory::StoreHistoryContentRequest {
                conversation_id: CONV.into(),
                snapshot: approved.scope.store_snapshot.snapshot_id.clone(),
                reference: reference.reference.clone(),
                cursor: None,
                limit: 1024,
            },
        )
        .await?;
    assert!(!first.complete);
    assert!(expected.starts_with(first.content.as_bytes()));
    let mut wrong = selected;
    if let Some(part) = wrong
        .approved
        .as_mut()
        .and_then(|page| page.page.items.first_mut())
        && let echo_agent::memory::StoreHistoryField::Deferred { reference } =
            &mut part.provider_source
    {
        reference.sha256 = Some("0".repeat(64));
    }
    assert!(
        approve_native_history_display_page(
            &log,
            &store,
            context()?,
            &wrong,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn tool_summary_bridge_requires_original_request_and_argument_identity() -> anyhow::Result<()>
{
    use echo_agent::agent::ToolInvocation;
    use echo_agent::llm::types::{FunctionCall, ToolCall};
    let arguments = serde_json::json!({"text":"原参数🙂","n":u64::MAX});
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(Vec::new());
    message.approved_assistant_blocks = Some(Vec::new());
    message.tool_calls = Some(vec![ToolCall {
        provider_source: None,
        id: "call".into(),
        call_type: "function".into(),
        function: FunctionCall {
            name: "shell".into(),
            arguments: serde_json::to_string(&arguments)?,
        },
    }]);
    let mut pending = status();
    pending.status = echo_agent::agent::ExecutionStatusKind::ToolPending;
    pending.phase = echo_agent::agent::AgentPhase::Acting;
    pending.sequence = 1;
    message.execution_status = Some(pending.clone());
    let (store, log) = fixture(&message, &[], None).await?;
    append_agent(&log, 1, AgentEvent::ExecutionStatus(pending))?;
    let selected = selection(&store, None).await?;
    let calls = selected
        .selector
        .tool_calls
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("tool view missing"))?;
    let request = echo_agent::memory::StoreHistoryToolCallPageRequest {
        conversation_id: CONV.into(),
        snapshot: selected.scope.store_snapshot.snapshot_id.clone(),
        reference: calls.reference.clone(),
        after: None,
        limit: 1,
        byte_budget: 32 * 1024,
    };
    let missing = approve_native_history_tool_call_page(
        &log,
        &store,
        context()?,
        &selected,
        request.clone(),
        &CancellationToken::new(),
    )
    .await?;
    assert!(missing.tool_calls.is_empty());
    assert!(
        !missing.complete,
        "ToolPending+typed header alone is not an original invocation"
    );
    append_agent(
        &log,
        2,
        AgentEvent::ToolCall {
            call_id: "call".into(),
            invocation: ToolInvocation {
                requested_name: "shell".into(),
                requested_args: arguments.clone(),
                name: "shell".into(),
                args: arguments,
                rewrites: Vec::new(),
            },
        },
    )?;
    let approved = approve_native_history_tool_call_page(
        &log,
        &store,
        context()?,
        &selected,
        request,
        &CancellationToken::new(),
    )
    .await?;
    assert_eq!(approved.tool_calls.len(), 1);
    assert!(approved.complete);
    assert_eq!(
        approved
            .tool_calls
            .first()
            .map(|call| call.source.execution_id.as_str()),
        Some("execution")
    );
    Ok(())
}

#[tokio::test]
async fn different_actual_publication_owners_cannot_share_a_display_approval() -> anyhow::Result<()>
{
    let original = block("ambiguous", "同正文不同owner不能合并");
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(vec![original.clone()]);
    message.approved_assistant_blocks = Some(vec![original.clone()]);
    let (store, log) = fixture(&message, std::slice::from_ref(&original), None).await?;
    let identity = EventIdentity::new("different-stream", "root")?
        .with_conversation_id(CONV)?
        .with_message_id("root")?
        .with_execution_id("different-execution")?;
    log.append(
        WS,
        Some(CONV),
        "root",
        ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
            &identity,
            1,
            None,
            AgentEvent::AssistantMessage { block: original },
        )?)),
    )?;
    assert!(
        approve_native_history_display_page(
            &log,
            &store,
            context()?,
            &selection(&store, None).await?,
            &CancellationToken::new()
        )
        .await
        .is_err(),
        "equal block payloads cannot hide two actual source owners"
    );
    Ok(())
}

#[tokio::test]
async fn deferred_execution_coordinates_are_not_absent_progress_approval() -> anyhow::Result<()> {
    let original = block("progress", "已批准但身份尚未加载");
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(vec![original.clone()]);
    message.approved_assistant_blocks = Some(vec![original.clone()]);
    let (store, log) = fixture(&message, &[original], None).await?;
    let mut selected = selection(&store, None).await?;
    let reference = selected
        .approved
        .as_ref()
        .and_then(|page| page.page.items.first())
        .ok_or_else(|| anyhow::anyhow!("part missing"))?
        .delta
        .clone();
    selected.selector.execution_coordinates =
        echo_agent::memory::StoreHistoryField::Deferred { reference };
    let result = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selected,
        &CancellationToken::new(),
    )
    .await?;
    assert!(result.parts.is_empty());
    assert!(!result.complete);
    assert!(result.pending_detail_count > 0);
    Ok(())
}

#[tokio::test]
async fn empty_approved_import_final_still_checks_the_original_source_header() -> anyhow::Result<()>
{
    let mut message = Message::assistant("原Final正文".into());
    message.assistant_blocks = Some(Vec::new());
    message.approved_assistant_blocks = Some(Vec::new());
    message.execution_status = Some(status());
    let (_source_store, source) = fixture(&message, &[], None).await?;
    append_agent(&source, 2, AgentEvent::FinalAnswer("原Final正文".into()))?;
    append_agent(&source, 3, AgentEvent::ExecutionStatus(status()))?;
    source.append(
        WS,
        Some(CONV),
        "root",
        ChatDriverEvent::TurnStatus {
            status: "completed".into(),
        },
    )?;
    let events = source.replay(WS, Some(CONV), "root", 0)?.events;
    let import = crate::conversation_projection::NativeHistoryImport {
        source_workspace_id: WS.into(),
        source_conversation_id: CONV.into(),
        source_root_turn_id: "root".into(),
        source_turn_id: "root".into(),
        source_message_id: "root".into(),
        execution_id: "execution".into(),
        message_content_sha256: format!("{:x}", Sha256::digest(serde_json::to_vec(&message)?)),
        events,
    };
    let receipt =
        build_native_display_import_receipt(&message, &import).map_err(anyhow::Error::msg)?;
    let (store, log) = fixture(
        &message,
        &[],
        Some(serde_json::json!({"native_history_import":import,"native_display_import":receipt})),
    )
    .await?;
    let mut selected = selection(&store, None).await?;
    let good = approve_native_history_display_page(
        &log,
        &store,
        context()?,
        &selected,
        &CancellationToken::new(),
    )
    .await?;
    assert!(good.parts.is_empty());
    assert!(good.final_answer_confirmed);
    if let super::native_manifest::NativeProvenanceField::Present { header, .. } =
        &mut selected.selector.import
        && let echo_agent::memory::StoreHistoryField::Loaded { value, .. } =
            &mut header.source_turn_id
    {
        *value = "foreign".into();
    }
    assert!(
        approve_native_history_display_page(
            &log,
            &store,
            context()?,
            &selected,
            &CancellationToken::new()
        )
        .await
        .is_err(),
        "no approved block loop is not permission to skip the imported final's exact original source check"
    );
    Ok(())
}

#[tokio::test]
async fn imported_tool_pending_preserves_original_declaration_without_inventing_execution()
-> anyhow::Result<()> {
    use echo_agent::llm::types::{FunctionCall, ToolCall};
    let arguments = "{\"text\":\"源参数🙂\",\"n\":18446744073709551615}";
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(Vec::new());
    message.approved_assistant_blocks = Some(Vec::new());
    message.tool_calls = Some(vec![ToolCall {
        provider_source: None,
        id: "imported-call".into(),
        call_type: "function".into(),
        function: FunctionCall {
            name: "shell".into(),
            arguments: arguments.into(),
        },
    }]);
    message.provider_response = Some(serde_json::from_value(
        serde_json::json!({"provider":"fixture","protocol":"responses","request_id":"source-request"}),
    )?);
    let identity = EventIdentity::new("source-stream", "source-root")?
        .with_conversation_id("source-conversation")?
        .with_message_id("source-root")?
        .with_execution_id("source-execution")?;
    let mut pending = status();
    pending.execution_id = "source-execution".into();
    pending.request_id = Some("source-request".into());
    pending.sequence = 1;
    pending.phase = echo_agent::agent::AgentPhase::Acting;
    pending.status = echo_agent::agent::ExecutionStatusKind::ToolPending;
    let source = tempfile::tempdir()?;
    let log = ChatEventLog::open(source.path(), ChatEventRetention::default())?;
    let event = log.append(
        "source-workspace",
        Some("source-conversation"),
        "source-root",
        ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
            &identity,
            1,
            None,
            AgentEvent::ExecutionStatus(pending),
        )?)),
    )?;
    let original_pub = match &event.payload {
        ChatDriverEvent::Agent(agent) => agent.event_id.to_string(),
        _ => return Err(anyhow::anyhow!("original pending event is not native")),
    };
    let import = crate::conversation_projection::NativeHistoryImport {
        source_workspace_id: "source-workspace".into(),
        source_conversation_id: "source-conversation".into(),
        source_root_turn_id: "source-root".into(),
        source_turn_id: "source-root".into(),
        source_message_id: "source-root".into(),
        execution_id: "source-execution".into(),
        message_content_sha256: format!("{:x}", Sha256::digest(serde_json::to_vec(&message)?)),
        events: vec![event],
    };
    let receipt =
        build_native_display_import_receipt(&message, &import).map_err(anyhow::Error::msg)?;
    let extra = serde_json::json!({"native_history_import":import,"native_display_import":receipt});
    let (store, target) = fixture(&message, &[], Some(extra.clone())).await?;
    let selected = selection(&store, None).await?;
    let make_request=|selection:&super::native_manifest::NativeApprovedPartSelection|->anyhow::Result<echo_agent::memory::StoreHistoryToolCallPageRequest>{Ok(echo_agent::memory::StoreHistoryToolCallPageRequest{
        conversation_id:CONV.into(),snapshot:selection.scope.store_snapshot.snapshot_id.clone(),reference:selection.selector.tool_calls.as_ref().ok_or_else(||anyhow::anyhow!("tool view missing"))?.reference.clone(),after:None,limit:1,byte_budget:64*1024})};
    let approved = approve_native_history_tool_call_page(
        &target,
        &store,
        context()?,
        &selected,
        make_request(&selected)?,
        &CancellationToken::new(),
    )
    .await?;
    let call = approved
        .tool_calls
        .first()
        .ok_or_else(|| anyhow::anyhow!("imported declaration missing"))?;
    assert_eq!(
        call.source_kind,
        NativeDisplayToolSourceKind::ImportedDeclaration
    );
    assert_eq!(call.publication_event_id, original_pub);
    assert_eq!(call.source.workspace_id, "source-workspace");
    assert_eq!(call.source.conversation_id, "source-conversation");
    assert!(approved.complete);
    assert_eq!(
        call.header.arguments_canonical_sha256,
        Some(format!(
            "{:x}",
            Sha256::digest(echo_agent::utils::canonical_json::canonical_json_bytes(
                &serde_json::from_str::<serde_json::Value>(arguments)?
            )?)
        ))
    );
    let mut wrong = selected.clone();
    if let super::native_manifest::NativeProvenanceField::Present { header, .. } =
        &mut wrong.selector.import
        && let echo_agent::memory::StoreHistoryField::Loaded { value, .. } =
            &mut header.source_conversation_id
    {
        *value = "target-conversation".into();
    }
    assert!(
        approve_native_history_tool_call_page(
            &target,
            &store,
            context()?,
            &wrong,
            make_request(&wrong)?,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    let key = native_publication_key("tool-call", &"imported-call")?;
    let mut bad_receipt = extra.clone();
    let declaration = bad_receipt
        .get_mut("native_display_import")
        .and_then(|value| value.get_mut("witnesses"))
        .and_then(|value| value.get_mut(&key))
        .ok_or_else(|| anyhow::anyhow!("declaration receipt missing"))?;
    let mut encoded: serde_json::Value = serde_json::from_str(
        declaration
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("declaration must be bounded string"))?,
    )?;
    let sha = encoded
        .pointer_mut("/records/0/payload/arguments_sha256")
        .ok_or_else(|| anyhow::anyhow!("declaration digest missing"))?;
    *sha = serde_json::Value::String("0".repeat(64));
    *declaration = serde_json::Value::String(serde_json::to_string(&encoded)?);
    let (bad_store, bad_target) = fixture(&message, &[], Some(bad_receipt)).await?;
    let bad = selection(&bad_store, None).await?;
    assert!(
        approve_native_history_tool_call_page(
            &bad_target,
            &bad_store,
            context()?,
            &bad,
            make_request(&bad)?,
            &CancellationToken::new()
        )
        .await
        .is_err(),
        "wrong declaration digest cannot authorize even the same imported call id"
    );
    let mut wrong = selected;
    if let super::native_manifest::NativeProvenanceField::Present { header, .. } =
        &mut wrong.selector.import
        && let echo_agent::memory::StoreHistoryField::Loaded { value, .. } =
            &mut header.message_content_sha256
    {
        *value = "f".repeat(64);
    }
    let rejected = approve_native_history_tool_call_page(
        &target,
        &store,
        context()?,
        &wrong,
        make_request(&wrong)?,
        &CancellationToken::new(),
    )
    .await?;
    assert!(rejected.tool_calls.is_empty());
    assert!(!rejected.complete);
    Ok(())
}

#[tokio::test]
async fn full_anchor_slots_reuse_one_original_blob_survive_prune_and_release_on_scope_delete()
-> anyhow::Result<()> {
    let original = block("anchor-large-single", &"原始批准🙂".repeat(300_000));
    let mut message = Message::assistant(String::new());
    message.assistant_blocks = Some(vec![original.clone()]);
    message.approved_assistant_blocks = Some(vec![original.clone()]);
    let (store, _log) = fixture(&message, std::slice::from_ref(&original), None).await?;
    let key = native_publication_key("block", &original)?;
    let source_content:String=store.database().read_blocking(None,|connection|{
        connection.query_row("SELECT payload_content_id FROM echo_product_chat_change WHERE workspace_id=?1 AND conversation_id=?2",echo_agent::sqlite::rusqlite::params![WS,CONV],|row|row.get(0))
            .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))})?;
    let refs:Vec<String>=store.database().read_blocking(None,|connection|{
        let mut statement=connection.prepare("SELECT source_content_id FROM echo_product_chat_projection WHERE workspace_id=?1 AND conversation_id=?2 AND publication_key LIKE 'anchor-source:%'")
            .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        let rows=statement.query_map(echo_agent::sqlite::rusqlite::params![WS,CONV],|row|row.get(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        rows.collect::<std::result::Result<Vec<_>,_>>().map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))})?;
    assert!(
        refs.len() >= 2,
        "block and scope retain separate original source witnesses"
    );
    assert!(
        refs.iter().all(|id| id == &source_content),
        "all anchor slots must FK the exact original change blob rather than serialize envelope bodies again"
    );
    let anchor_frame = super::native_anchor_refs::test_payload;
    let before = read_business(store.database(), |connection| {
        anchor_frame(connection, &chat_event_scope(WS, CONV), &key)
    })?
    .ok_or_else(|| anyhow::anyhow!("original full anchor missing"))?;
    assert!(before.to_string().len() > 2_000_000);
    store.database().transaction_blocking(None, |connection| {
        connection
            .execute(
                "DELETE FROM echo_product_chat_change WHERE workspace_id=?1 AND conversation_id=?2",
                echo_agent::sqlite::rusqlite::params![WS, CONV],
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    let reopened = ChatEventLog::from_database(store.database().clone())?;
    let full = reopened.native_history_publications(WS, CONV, &message)?;
    assert_eq!(full.len(), 1);
    assert!(
        matches!(full.first().map(|event|&event.payload),Some(ChatDriverEvent::Agent(agent))if matches!(&agent.payload,AgentEvent::AssistantMessage{block}if block==&original))
    );
    assert_eq!(
        read_business(store.database(), |connection| anchor_frame(
            connection,
            &chat_event_scope(WS, CONV),
            &key
        ))?,
        Some(before)
    );
    reopened.remove_conversation(WS, CONV)?;
    let removed=store.database().transaction_blocking(None,|connection|{
        let refs:i64=connection.query_row("SELECT COUNT(*) FROM echo_product_chat_projection WHERE workspace_id=?1 AND conversation_id=?2",echo_agent::sqlite::rusqlite::params![WS,CONV],|row|row.get(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(refs,0,"scope removal must release every source FK slot");
        connection.execute("DELETE FROM echo_agent_content_blob WHERE content_id=?1",echo_agent::sqlite::rusqlite::params![source_content]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    assert_eq!(
        removed, 1,
        "the retired original source has no hidden remaining anchor references"
    );
    Ok(())
}
