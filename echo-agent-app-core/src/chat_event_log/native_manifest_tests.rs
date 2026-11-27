use super::*;
use crate::chat_driver::ChatDriverEvent;
use crate::chat_event_log::{ChatEventLog, ChatEventRetention};
use crate::conversation_projection::{NativeHistoryImport, verify_native_history_import};
use echo_agent::agent::{
    AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
};
use echo_agent::llm::types::Message;
use echo_agent::memory::{
    NewConversation, SqliteConversationStore, StoreHistoryContentRequest,
    StoreHistoryMetadataPageRequest, StoreHistoryPageRequest, project_message,
};
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};
use sha2::{Digest, Sha256};

const CONVERSATION: &str = "target-conversation";
const FIRST_ID: i64 = 9_007_199_254_740_993;
const BUDGET: usize = 64 * 1024;

fn part_block(sequence: u64) -> AssistantMessageBlock {
    AssistantMessageBlock {
        provider_source: None,
        block_id: "part-block".into(),
        request_id: "part-request".into(),
        sequence,
        phase: AssistantPhase::Commentary,
        delta: "有界原part🙂".repeat(8192),
        complete: false,
        provider: Some("fixture".into()),
        reasoning: None,
    }
}

#[tokio::test]
async fn approved_part_pages_keep_original_digest_order_and_body_refs() -> anyhow::Result<()> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "target-generation",
        Some("target-workspace"),
    )?;
    let store = SqliteConversationStore::from_database(database)?;
    create(&store).await?;
    let blocks = (0..80_u64)
        .map(|position| part_block(u64::MAX.saturating_sub(79).saturating_add(position)))
        .collect::<Vec<_>>();
    let mut message = native_message();
    message.assistant_blocks = Some(blocks.clone());
    message.approved_assistant_blocks = Some(blocks.clone());
    save(
        &store,
        &message,
        FIRST_ID,
        Some(header(serde_json::json!([]))),
        None,
    )
    .await?;
    let selection = select(&store, &page(&store).await?).await?;
    let mut after = None;
    let mut observed = Vec::new();
    loop {
        let result = read_native_history_approved_part_selectors(
            &store,
            context()?,
            &selection,
            NativeApprovedPartRequest {
                message_id: FIRST_ID.to_string(),
                after: after.clone(),
                limit: 7,
                byte_budget: BUDGET,
            },
            &CancellationToken::new(),
        )
        .await?;
        assert!(
            matches!(
                result.selector.import,
                NativeProvenanceField::Present { .. }
            ),
            "original import provenance must not turn into target-local journal authority"
        );
        let approved = result
            .approved
            .ok_or_else(|| anyhow::anyhow!("approved page missing"))?;
        assert_eq!(approved.page.view_kind, "approved");
        assert!(approved.page.items.len() <= 7);
        assert_eq!(approved.page.items.len(), approved.publication_keys.len());
        for (part, key) in approved.page.items.iter().zip(&approved.publication_keys) {
            let position = part.position.parse::<usize>()?;
            let original = blocks
                .get(position)
                .ok_or_else(|| anyhow::anyhow!("original position missing"))?;
            assert_eq!(
                key,
                &super::super::native_publication_key("block", original)?
            );
            assert_eq!(part.sequence, original.sequence.to_string());
            assert!(part.delta.bytes.is_some_and(|bytes| bytes > 65536));
            assert!(!part.delta.reference.is_empty());
            observed.push(position);
        }
        assert!(!serde_json::to_string(&approved)?.contains("有界原part🙂有界原part🙂"));
        if !approved.page.has_more {
            break;
        }
        let next = approved
            .page
            .next_after
            .ok_or_else(|| anyhow::anyhow!("deep page cursor missing"))?;
        assert!(after.as_ref() != Some(&next));
        after = Some(next);
    }
    assert_eq!(observed, (0..80).collect::<Vec<_>>());
    Ok(())
}

#[tokio::test]
async fn approved_part_absent_and_explicit_empty_never_borrow_raw() -> anyhow::Result<()> {
    for present in [false, true] {
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "target-generation",
            Some("target-workspace"),
        )?;
        let store = SqliteConversationStore::from_database(database)?;
        create(&store).await?;
        let mut message = native_message();
        message.assistant_blocks = Some(vec![part_block(1)]);
        message.approved_assistant_blocks = present.then(Vec::new);
        save(
            &store,
            &message,
            FIRST_ID,
            Some(serde_json::Value::Null),
            None,
        )
        .await?;
        let selection = select(&store, &page(&store).await?).await?;
        let result = read_native_history_approved_part_selectors(
            &store,
            context()?,
            &selection,
            NativeApprovedPartRequest {
                message_id: FIRST_ID.to_string(),
                after: None,
                limit: 5,
                byte_budget: BUDGET,
            },
            &CancellationToken::new(),
        )
        .await?;
        assert!(matches!(
            result.selector.import,
            NativeProvenanceField::Null { .. }
        ));
        assert_eq!(result.approved.is_some(), present);
        if let Some(approved) = result.approved {
            assert_eq!(approved.page.block_count, "0");
            assert!(approved.page.items.is_empty());
            assert!(approved.publication_keys.is_empty());
            assert!(!approved.page.has_more);
        }
    }
    Ok(())
}

#[tokio::test]
async fn approved_part_refuses_foreign_scope_raw_view_and_unknown_digest_encoding()
-> anyhow::Result<()> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "target-generation",
        Some("target-workspace"),
    )?;
    let store = SqliteConversationStore::from_database(database)?;
    create(&store).await?;
    let mut message = native_message();
    message.assistant_blocks = Some(vec![part_block(1)]);
    message.approved_assistant_blocks = Some(vec![part_block(2)]);
    save(&store, &message, FIRST_ID, None, None).await?;
    let selection = select(&store, &page(&store).await?).await?;
    let request = NativeApprovedPartRequest {
        message_id: FIRST_ID.to_string(),
        after: None,
        limit: 5,
        byte_budget: BUDGET,
    };
    let mut foreign = selection.clone();
    foreign.scope.store_snapshot.transcript_generation = "foreign-transcript".into();
    assert!(matches!(
        read_native_history_approved_part_selectors(
            &store,
            context()?,
            &foreign,
            request.clone(),
            &CancellationToken::new()
        )
        .await,
        Err(ChatEventLogError::NativeHistoryReadChanged)
    ));
    let mut raw = selection.clone();
    let selector = raw
        .selectors
        .first_mut()
        .ok_or_else(|| anyhow::anyhow!("selector missing"))?;
    let raw_ref = selector
        .manifest
        .raw
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("raw view missing"))?
        .reference
        .clone();
    selector
        .manifest
        .approved
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("approved view missing"))?
        .reference = raw_ref;
    assert!(matches!(
        read_native_history_approved_part_selectors(
            &store,
            context()?,
            &raw,
            request.clone(),
            &CancellationToken::new()
        )
        .await,
        Err(ChatEventLogError::NativeHistoryReadChanged)
    ));
    let mut wrong_message = request.clone();
    wrong_message.message_id = (FIRST_ID + 1).to_string();
    assert!(matches!(
        read_native_history_approved_part_selectors(
            &store,
            context()?,
            &selection,
            wrong_message,
            &CancellationToken::new()
        )
        .await,
        Err(ChatEventLogError::NativeHistoryReadChanged)
    ));
    let page = read_native_history_approved_part_selectors(
        &store,
        context()?,
        &selection,
        request,
        &CancellationToken::new(),
    )
    .await?
    .approved
    .ok_or_else(|| anyhow::anyhow!("approved page missing"))?;
    let mut digest = page
        .page
        .items
        .first()
        .ok_or_else(|| anyhow::anyhow!("part missing"))?
        .publication_digest
        .clone();
    digest.encoding = "serde-record-digest".into();
    assert!(block_lookup_key(&digest).is_err());
    digest.encoding = "assistant-block-canonical-v1".into();
    digest.hex = "非十六进制".repeat(16);
    assert!(block_lookup_key(&digest).is_err());
    Ok(())
}

fn context() -> anyhow::Result<PersistenceCallContext> {
    Ok(PersistenceCallContext::with_timeout(
        std::time::Duration::from_secs(30),
    )?)
}

async fn create(store: &SqliteConversationStore) -> anyhow::Result<()> {
    store
        .create_conversation(NewConversation {
            conversation_id: CONVERSATION.into(),
            user_id: "fixture".into(),
            agent_type: None,
            title: None,
        })
        .await?;
    Ok(())
}

fn native_message() -> Message {
    Message::assistant("durable candidate".into())
}

fn header(events: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "source_workspace_id":"source-workspace", "source_conversation_id":"source-conversation",
        "source_root_turn_id":"source-root", "source_turn_id":"source-root", "source_message_id":"source-root",
        "execution_id":"source-execution", "message_content_sha256":"original-serde-SHA-not-a-canonical-message-digest",
        "events":events,
    })
}

async fn save(
    store: &SqliteConversationStore,
    message: &Message,
    id: i64,
    import: Option<serde_json::Value>,
    supplement: Option<serde_json::Value>,
) -> anyhow::Result<()> {
    let mut stored = project_message(CONVERSATION, message)?;
    stored.id = Some(id);
    let mut metadata: serde_json::Value = serde_json::from_str(
        stored
            .attachments_json
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("typed metadata missing"))?,
    )?;
    let object = metadata
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("typed metadata is not an object"))?;
    if let Some(import) = import {
        object.insert("native_history_import".into(), import);
    }
    if let Some(supplement) = supplement {
        object.insert("native_presentation_import".into(), supplement);
    }
    stored.attachments_json = Some(serde_json::to_string(&metadata)?);
    store.save_messages(CONVERSATION, &[stored]).await?;
    Ok(())
}

async fn page(store: &SqliteConversationStore) -> anyhow::Result<StoreHistoryPage> {
    Ok(store
        .get_history_page(
            context()?,
            StoreHistoryPageRequest {
                conversation_id: CONVERSATION.into(),
                snapshot: None,
                before: None,
                limit: 50,
                byte_budget: BUDGET,
            },
        )
        .await?)
}

fn scope(page: &StoreHistoryPage) -> NativeHistoryManifestScope {
    NativeHistoryManifestScope {
        workspace_id: "target-workspace".into(),
        workspace_generation: "target-generation".into(),
        store_snapshot: page.snapshot.clone(),
    }
}

async fn select(
    store: &SqliteConversationStore,
    page: &StoreHistoryPage,
) -> anyhow::Result<NativeHistoryManifestSelection> {
    Ok(read_native_history_manifest_selectors(
        store,
        context()?,
        &scope(page),
        page,
        BUDGET,
        &CancellationToken::new(),
    )
    .await?)
}

fn loaded_string(value: &StoreHistoryField<String>) -> anyhow::Result<&str> {
    match value {
        StoreHistoryField::Loaded { value, .. } => Ok(value),
        _ => Err(anyhow::anyhow!("expected loaded original string")),
    }
}

#[tokio::test]
async fn target_local_import_header_and_refs_survive_source_close_and_large_body_damage()
-> anyhow::Result<()> {
    let body = "原始正文🙂 opaque {not-json} ".repeat(4096);
    let block = AssistantMessageBlock {
        provider_source: None,
        block_id: "source-block".into(),
        request_id: "source-request".into(),
        sequence: u64::MAX,
        phase: AssistantPhase::Commentary,
        delta: body.clone(),
        complete: true,
        provider: Some("fixture".into()),
        reasoning: None,
    };
    let mut message = native_message();
    message.assistant_blocks = Some(vec![block.clone()]);
    message.approved_assistant_blocks = Some(vec![block.clone()]);
    let original = {
        let source = tempfile::tempdir()?;
        let log = ChatEventLog::open(source.path(), ChatEventRetention::default())?;
        let identity = EventIdentity::new("source-stream", "source-root")?
            .with_conversation_id("source-conversation")?
            .with_message_id("source-root")?
            .with_execution_id("source-execution")?;
        log.append(
            "source-workspace",
            Some("source-conversation"),
            "source-root",
            ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                &identity,
                1,
                None,
                AgentEvent::AssistantMessage { block },
            )?)),
        )?
    };
    let import = NativeHistoryImport {
        source_workspace_id: "source-workspace".into(),
        source_conversation_id: "source-conversation".into(),
        source_root_turn_id: "source-root".into(),
        source_turn_id: "source-root".into(),
        source_message_id: "source-root".into(),
        execution_id: "source-execution".into(),
        message_content_sha256: hex::encode(Sha256::digest(serde_json::to_vec(&message)?)),
        events: vec![original.clone()],
    };
    // 原共享 verifier 对真实完整对象检查；selector 不拥有第二份验证规则。
    verify_native_history_import(&message, &import).map_err(anyhow::Error::msg)?;
    let target = tempfile::tempdir()?;
    let path = target.path().join("target.sqlite3");
    {
        let database =
            SqliteDatabase::open_workspace(&path, "target-generation", "target-workspace")?;
        let store = SqliteConversationStore::from_database(database)?;
        create(&store).await?;
        save(
            &store,
            &message,
            FIRST_ID,
            Some(serde_json::to_value(&import)?),
            None,
        )
        .await?;
    }
    let database = SqliteDatabase::open_workspace(&path, "target-generation", "target-workspace")?;
    let store = SqliteConversationStore::from_database(database.clone())?;
    let frozen = page(&store).await?;
    let selection = select(&store, &frozen).await?;
    let item = selection
        .selectors
        .first()
        .ok_or_else(|| anyhow::anyhow!("selector missing"))?;
    assert_eq!(item.message_id, FIRST_ID.to_string());
    let NativeProvenanceField::Present { header, .. } = &item.import else {
        return Err(anyhow::anyhow!("original import header missing"));
    };
    assert_eq!(
        loaded_string(&header.source_workspace_id)?,
        "source-workspace"
    );
    assert_eq!(
        loaded_string(&header.message_content_sha256)?,
        import.message_content_sha256
    );
    assert_ne!(
        loaded_string(&header.message_content_sha256)?,
        item.manifest.message_digest
    );
    assert_eq!(header.events.child_count.as_deref(), Some("1"));
    assert!(!serde_json::to_string(&selection)?.contains(&body));
    let events = store
        .get_history_metadata_page(
            context()?,
            StoreHistoryMetadataPageRequest {
                conversation_id: CONVERSATION.into(),
                snapshot: frozen.snapshot.snapshot_id.clone(),
                reference: header.events.reference.clone(),
                after: None,
                limit: 1,
                byte_budget: BUDGET,
            },
        )
        .await?;
    assert!(!events.has_more);
    assert_eq!(
        events.items.first().map(|node| node.position.as_str()),
        Some("0")
    );
    let body_path = "/native_history_import/events/0/payload/event/payload/data/block/delta";
    let nodes = store
        .get_history_metadata_nodes(
            context()?,
            StoreHistoryMetadataNodesRequest {
                conversation_id: CONVERSATION.into(),
                snapshot: frozen.snapshot.snapshot_id.clone(),
                selectors: vec![StoreHistoryMetadataSelector {
                    message_id: FIRST_ID.to_string(),
                    path: body_path.into(),
                }],
                byte_budget: BUDGET,
            },
        )
        .await?;
    let body_ref = match nodes
        .items
        .first()
        .and_then(|item| item.node.as_ref())
        .and_then(|node| node.value.as_ref())
    {
        Some(StoreHistoryField::Deferred { reference }) => reference.clone(),
        _ => {
            return Err(anyhow::anyhow!(
                "expected target-local deferred original event body"
            ));
        }
    };
    let chunk = store
        .read_history_content(
            context()?,
            StoreHistoryContentRequest {
                conversation_id: CONVERSATION.into(),
                snapshot: frozen.snapshot.snapshot_id.clone(),
                reference: body_ref.reference,
                cursor: None,
                limit: 4096,
            },
        )
        .await?;
    assert!(!chunk.complete);
    assert!(!chunk.content.is_empty());
    assert!(body.starts_with(&chunk.content));
    database.transaction_blocking(None, |connection| {
        let changed = connection.execute("UPDATE echo_agent_content_blob SET payload=zeroblob(byte_length) WHERE codec='text/utf-8' AND byte_length>65536", []).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        assert!(changed > 0);
        Ok(())
    })?;
    // 大body已损坏，原来源头仍可读；不能因此声称完整Message/导入载体已核准。
    assert!(matches!(
        select(&store, &frozen)
            .await?
            .selectors
            .first()
            .map(|item| &item.import),
        Some(NativeProvenanceField::Present { .. })
    ));
    assert!(store.get_messages(CONVERSATION).await.is_err());
    Ok(())
}

#[tokio::test]
async fn missing_null_deferred_and_presentation_headers_stay_distinct() -> anyhow::Result<()> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "target-generation",
        Some("target-workspace"),
    )?;
    let store = SqliteConversationStore::from_database(database)?;
    create(&store).await?;
    let message = native_message();
    save(&store, &message, FIRST_ID, None, None).await?;
    // save_messages 完整替换；保留每个原行，最后提交本场景需要的三行集合。
    let mut rows = store.get_messages(CONVERSATION).await?;
    save(
        &store,
        &message,
        FIRST_ID + 1,
        Some(serde_json::Value::Null),
        None,
    )
    .await?;
    rows.extend(store.get_messages(CONVERSATION).await?);
    let mut import = header(serde_json::json!([]));
    import
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("import object"))?
        .insert(
            "source_workspace_id".into(),
            serde_json::json!("长身份🙂".repeat(2048)),
        );
    let presentation = serde_json::json!({
        "source":{"workspace_id":"source-workspace","conversation_id":"source-conversation","root_turn_id":"source-root","turn_id":"source-turn","execution_id":"source-execution"},
        "journal_identity":"original-journal-identity", "through_sequence":u64::MAX,
        "first_observed_sequence":1,"prefix_complete":false,"records":[],
    });
    save(
        &store,
        &message,
        FIRST_ID + 2,
        Some(import),
        Some(presentation),
    )
    .await?;
    rows.extend(store.get_messages(CONVERSATION).await?);
    store.save_messages(CONVERSATION, &rows).await?;
    let selection = select(&store, &page(&store).await?).await?;
    assert_eq!(selection.selectors.len(), 3);
    let find = |id: i64| {
        selection
            .selectors
            .iter()
            .find(|item| item.message_id == id.to_string())
            .ok_or_else(|| anyhow::anyhow!("selector missing"))
    };
    assert!(matches!(
        find(FIRST_ID)?.import,
        NativeProvenanceField::Missing
    ));
    assert!(matches!(
        find(FIRST_ID + 1)?.import,
        NativeProvenanceField::Null { .. }
    ));
    let NativeProvenanceField::Present { header, .. } = &find(FIRST_ID + 2)?.import else {
        return Err(anyhow::anyhow!("import header missing"));
    };
    assert!(matches!(
        header.source_workspace_id,
        StoreHistoryField::Deferred { .. }
    ));
    assert_eq!(header.events.child_count.as_deref(), Some("0"));
    let NativeProvenanceField::Present { header, .. } = &find(FIRST_ID + 2)?.presentation_import
    else {
        return Err(anyhow::anyhow!("presentation header missing"));
    };
    assert_eq!(
        loaded_string(&header.through_sequence)?,
        u64::MAX.to_string()
    );
    assert!(matches!(
        header.prefix_complete,
        StoreHistoryField::Loaded { value: false, .. }
    ));
    assert_eq!(header.records.child_count.as_deref(), Some("0"));
    Ok(())
}

#[tokio::test]
async fn logical_provenance_and_index_gap_never_select_local() -> anyhow::Result<()> {
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "target-generation",
        Some("target-workspace"),
    )?;
    let store = SqliteConversationStore::from_database(database.clone())?;
    create(&store).await?;
    save(
        &store,
        &native_message(),
        FIRST_ID,
        Some(header(serde_json::json!([]))),
        None,
    )
    .await?;
    let frozen = page(&store).await?;
    database.transaction_blocking(None, |connection| {
        connection.execute("UPDATE echo_agent_metadata_node SET node_kind='projection',child_count=NULL,logical_pointer='/content' WHERE path='/native_history_import'", []).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    assert!(matches!(
        select(&store, &frozen)
            .await?
            .selectors
            .first()
            .map(|item| &item.import),
        Some(NativeProvenanceField::Unloaded { .. })
    ));
    database.transaction_blocking(None, |connection| {
        connection.execute("DELETE FROM echo_agent_metadata_node WHERE path='/native_history_import' OR path LIKE '/native_history_import/%'", []).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    assert!(
        select(&store, &frozen).await.is_err(),
        "missing subtree with an unchanged parent count is a gap, not local"
    );
    Ok(())
}

#[tokio::test]
async fn invalid_import_scope_budget_and_cancellation_fail_without_fallback() -> anyhow::Result<()>
{
    let database = SqliteDatabase::open_in_memory(
        DatabaseKind::Workspace,
        "target-generation",
        Some("target-workspace"),
    )?;
    let store = SqliteConversationStore::from_database(database)?;
    create(&store).await?;
    save(
        &store,
        &native_message(),
        FIRST_ID,
        Some(serde_json::json!(false)),
        None,
    )
    .await?;
    let frozen = page(&store).await?;
    assert!(
        select(&store, &frozen).await.is_err(),
        "malformed original carrier must not become local"
    );
    let mut other = scope(&frozen);
    other.store_snapshot.database_id = "another-database".into();
    assert!(matches!(
        read_native_history_manifest_selectors(
            &store,
            context()?,
            &other,
            &frozen,
            BUDGET,
            &CancellationToken::new()
        )
        .await,
        Err(ChatEventLogError::NativeHistoryReadChanged)
    ));
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        read_native_history_manifest_selectors(
            &store,
            context()?,
            &scope(&frozen),
            &frozen,
            BUDGET,
            &cancel
        )
        .await,
        Err(ChatEventLogError::NativeHistoryReadCancelled)
    ));
    assert!(
        read_native_history_manifest_selectors(
            &store,
            context()?,
            &scope(&frozen),
            &frozen,
            1024,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    Ok(())
}
