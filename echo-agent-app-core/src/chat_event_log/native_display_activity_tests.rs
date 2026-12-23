use super::super::native_manifest::{NativeApprovedPartRequest, NativeHistoryManifestScope};
use super::*;
use echo_agent::agent::{
    AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity, ToolInvocation,
};
use echo_agent::llm::types::Message;
use echo_agent::memory::{NewConversation, StoreHistoryPageRequest, project_message};
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

const WS: &str = "activity-workspace";
const CONV: &str = "activity-conversation";
fn context() -> anyhow::Result<PersistenceCallContext> {
    Ok(PersistenceCallContext::with_timeout(
        std::time::Duration::from_secs(30),
    )?)
}
fn source() -> NativeTurnSource {
    NativeTurnSource {
        workspace_id: WS.into(),
        conversation_id: CONV.into(),
        root_turn_id: "root".into(),
        turn_id: "root".into(),
        execution_id: "execution".into(),
    }
}
fn append(
    log: &ChatEventLog,
    ordinal: u64,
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
            &identity, ordinal, None, payload,
        )?)),
    )?)
}
async fn fixture() -> anyhow::Result<(SqliteConversationStore, ChatEventLog, Message)> {
    let database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "activity-generation",
        Some(WS),
    )?;
    let store = SqliteConversationStore::from_database(database.clone())?;
    let log = ChatEventLog::from_database(database)?;
    store
        .create_conversation(NewConversation {
            conversation_id: CONV.into(),
            user_id: "test".into(),
            agent_type: None,
            title: None,
        })
        .await?;
    let block = AssistantMessageBlock {
        provider_source: None,
        block_id: "approved".into(),
        request_id: "request".into(),
        sequence: 1,
        phase: AssistantPhase::Commentary,
        delta: "原发布内容".into(),
        complete: true,
        provider: None,
        reasoning: None,
    };
    append(
        &log,
        1,
        AgentEvent::AssistantMessage {
            block: block.clone(),
        },
    )?;
    let mut message = Message::assistant("原发布内容".into());
    message.assistant_blocks = Some(vec![block.clone()]);
    message.approved_assistant_blocks = Some(vec![block]);
    let mut row = project_message(CONV, &message)?;
    row.id = Some(1);
    store.save_messages(CONV, &[row]).await?;
    Ok((store, log, message))
}
async fn selection(store: &SqliteConversationStore) -> anyhow::Result<NativeApprovedPartSelection> {
    let page = store
        .get_history_page(
            context()?,
            StoreHistoryPageRequest {
                conversation_id: CONV.into(),
                snapshot: None,
                before: None,
                limit: 1,
                byte_budget: 65536,
            },
        )
        .await?;
    let manifests = read_native_history_manifest_selectors(
        store,
        context()?,
        &NativeHistoryManifestScope {
            workspace_id: WS.into(),
            workspace_generation: "activity-generation".into(),
            store_snapshot: page.snapshot.clone(),
        },
        &page,
        65536,
        &CancellationToken::new(),
    )
    .await?;
    Ok(read_native_history_approved_part_selectors(
        store,
        context()?,
        &manifests,
        NativeApprovedPartRequest {
            message_id: "1".into(),
            after: None,
            limit: 1,
            byte_budget: 65536,
        },
        &CancellationToken::new(),
    )
    .await?)
}
async fn page(
    store: &dyn ConversationStore,
    log: &ChatEventLog,
    selected: &NativeApprovedPartSelection,
    after: Option<String>,
    limit: usize,
) -> anyhow::Result<NativeDisplayActivityPage> {
    Ok(approve_native_history_activity_page(
        log,
        store,
        context()?,
        selected,
        &source(),
        NativeDisplayActivityRequest {
            after,
            limit,
            byte_budget: 65536,
        },
        &CancellationToken::new(),
    )
    .await?)
}

#[tokio::test]
async fn giant_activity_is_deferred_and_body_chunks_keep_total_bytes_and_exact_identity()
-> anyhow::Result<()> {
    let (store, log, _) = fixture().await?;
    append(
        &log,
        2,
        AgentEvent::Chart {
            spec: serde_json::json!({"description":"原图🙂".repeat(100_000)}),
        },
    )?;
    let selected = selection(&store).await?;
    let first = page(&store, &log, &selected, None, 1).await?;
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.pending_detail_count, 1);
    assert!(!first.complete);
    assert!(encoded(&first)?.len() < 65536);
    let NativeDisplayActivityItem::Deferred {
        header: expected,
        body_ref,
    } = first
        .items
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing activity"))?
    else {
        anyhow::bail!("giant activity was loaded inline")
    };
    assert!(body_ref.bytes > 1_000_000);
    let mut content = String::new();
    let mut cursor = None;
    loop {
        let chunk = read_native_history_activity_body(
            &log,
            &store,
            context()?,
            &selected,
            &body_ref.reference,
            cursor,
            16_384,
            &CancellationToken::new(),
        )
        .await?;
        assert_eq!(chunk.bytes, body_ref.bytes);
        assert_eq!(chunk.reference, body_ref.reference);
        assert!(chunk.content.len() <= 16_384);
        content.push_str(&chunk.content);
        if chunk.complete {
            assert!(chunk.next_cursor.is_none());
            break;
        }
        cursor = Some(
            chunk
                .next_cursor
                .ok_or_else(|| anyhow::anyhow!("incomplete chunk without cursor"))?,
        );
    }
    assert_eq!(content.len() as u64, body_ref.bytes);
    assert_eq!(sha(content.as_bytes()), body_ref.sha256);
    let record: NativePresentationRecord = serde_json::from_str(&content)?;
    assert_eq!(encoded(&header(&record))?, encoded(expected)?);
    let mut foreign = selected.clone();
    foreign.selector.message_id = "other-message".into();
    assert!(
        read_native_history_activity_body(
            &log,
            &store,
            context()?,
            &foreign,
            &body_ref.reference,
            None,
            16384,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn first_small_page_seeks_past_one_hundred_thousand_unrelated_and_same_root_bad_payloads()
-> anyhow::Result<()> {
    let (store, log, _) = fixture().await?;
    let first = append(
        &log,
        2,
        AgentEvent::Chart {
            spec: serde_json::json!({"mark":"line"}),
        },
    )?;
    append(
        &log,
        3,
        AgentEvent::Chart {
            spec: serde_json::json!({"mark":"point"}),
        },
    )?;
    // This is a footprint/seek fixture, not 100k production appends. The poisoned
    // payload is deliberately shared; none of its rows belongs to this page.
    log.store.get()?.database().transaction_blocking(None,|connection|{
        let scope=chat_event_scope(WS,CONV);
        let bad=echo_agent::sqlite::put_content(connection,CODEC_JSON,b"{broken off-page header")?;
        let mut statement=connection.prepare("INSERT INTO echo_product_chat_control(workspace_id,conversation_id,control_id,turn_id,control_kind,status,revision,position,payload_content_id) VALUES(?1,?2,?3,NULL,?4,?5,?6,?7,?8)").map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        for offset in 0..100_000_u64 {
            let sequence=offset+4;
            for root in ["root","unrelated-root"] {
                statement.execute(params![WS,CONV,format!("seed:{root}:{sequence:016x}"),KIND,partition(root),encode_sequence(1).as_slice(),encode_sequence(sequence).as_slice(),bad]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
            }
        }
        let root_key=presentation_key(&stream_id(WS,Some(CONV),"root").map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?,"root").map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        let root=read_control(connection,&scope,&root_key).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?.ok_or_else(||echo_agent::error::ReactError::Other("root locator absent".into()))?;
        let mut locator=root.payload;locator["record_count"]=serde_json::json!(100_002_u64);
        write_control(connection,&scope,&ChatControlWrite{control_id:&root_key,turn_id:None,control_kind:ROOT_KIND,status:&partition("root"),payload:locator,position:None,expected_revision:Some(root.revision)}).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        let row=read_publication(connection,&scope,"coverage").map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?.ok_or_else(||echo_agent::error::ReactError::Other("coverage absent".into()))?;
        let mut payload=row.source;payload["sequence"]=serde_json::json!(100_003_u64);payload["state"]["presentation"]["through_sequence"]=serde_json::json!(100_003_u64);
        write_publication(connection,&scope,&ChatPublicationWrite{publication_key:"coverage",turn_id:None,source:payload,selection:row.selection,expected_revision:Some(row.revision)}).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    let selected = selection(&store).await?;
    let first_page = page(&store, &log, &selected, None, 1).await?;
    assert!(first_page.has_more);
    assert_eq!(first_page.items.len(), 1);
    let NativeDisplayActivityItem::Inline { record } = first_page
        .items
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing first activity"))?
    else {
        anyhow::bail!("small activity deferred")
    };
    assert_eq!(record.event_id, first.event_id);
    let second = page(&store, &log, &selected, first_page.next_after, 1).await?;
    assert!(second.has_more);
    assert_eq!(second.items.len(), 1);
    let NativeDisplayActivityItem::Inline { record } = second
        .items
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing second activity"))?
    else {
        anyhow::bail!("small activity deferred")
    };
    assert_eq!(record.cursor.sequence, 3);
    // Selecting the bad payload itself is an honest error; no fallback replay.
    assert!(
        page(&store, &log, &selected, second.next_after, 1)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn activity_cursor_is_bound_to_scope_generation_and_original_approval() -> anyhow::Result<()>
{
    let (store, log, _) = fixture().await?;
    append(
        &log,
        2,
        AgentEvent::Chart {
            spec: serde_json::json!({"mark":"line"}),
        },
    )?;
    append(
        &log,
        3,
        AgentEvent::Chart {
            spec: serde_json::json!({"mark":"point"}),
        },
    )?;
    let selected = selection(&store).await?;
    let first = page(&store, &log, &selected, None, 1).await?;
    let mut unauthorized = source();
    unauthorized.execution_id = "not-published".into();
    assert!(
        approve_native_history_activity_page(
            &log,
            &store,
            context()?,
            &selected,
            &unauthorized,
            NativeDisplayActivityRequest {
                after: None,
                limit: 1,
                byte_budget: 65536
            },
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    log.store
        .get()?
        .database()
        .transaction_blocking(None, |connection| {
            let scope = chat_event_scope(WS, CONV);
            let row = read_control(connection, &scope, CHAT_SCOPE_GENERATION_CONTROL)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?
                .ok_or_else(|| echo_agent::error::ReactError::Other("generation absent".into()))?;
            write_control(
                connection,
                &scope,
                &ChatControlWrite {
                    control_id: CHAT_SCOPE_GENERATION_CONTROL,
                    turn_id: None,
                    control_kind: "scope_generation",
                    status: "current",
                    payload: serde_json::json!(JournalIdentity::new().as_str()),
                    position: row.position,
                    expected_revision: Some(row.revision),
                },
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
    assert!(
        page(&store, &log, &selected, first.next_after, 1)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn chart_call_aliases_reuse_original_envelope_proof_and_conflicts_stay_unprojected()
-> anyhow::Result<()> {
    let (_, log, _) = fixture().await?;
    let invocation = ToolInvocation {
        requested_name: "generate_chart".into(),
        requested_args: serde_json::json!({"mark":"line"}),
        name: "generate_chart".into(),
        args: serde_json::json!({"mark":"line"}),
        rewrites: Vec::new(),
    };
    let first = append(
        &log,
        2,
        AgentEvent::ToolCall {
            call_id: "call".into(),
            invocation: invocation.clone(),
        },
    )?;
    log.append(WS, Some(CONV), "root", first.payload.clone())?;
    let mut result = echo_agent::tools::ToolResult::success("original result");
    result.data = Some(
        serde_json::json!({"$schema":"https://vega.github.io/schema/vega-lite/v5.json","mark":"line"}),
    );
    result.mime_type = Some("application/vnd.vegalite.v5+json".into());
    append(
        &log,
        3,
        AgentEvent::ToolResult {
            call_id: "call".into(),
            name: "generate_chart".into(),
            result: result.clone(),
        },
    )?;
    let mut conflicting = invocation;
    conflicting.args = serde_json::json!({"mark":"point"});
    append(
        &log,
        4,
        AgentEvent::ToolCall {
            call_id: "call".into(),
            invocation: conflicting,
        },
    )?;
    append(
        &log,
        5,
        AgentEvent::ToolResult {
            call_id: "call".into(),
            name: "generate_chart".into(),
            result,
        },
    )?;
    let records = log
        .store
        .get()?
        .database()
        .read_blocking(None, |connection| {
            load_native_display_activity_full(connection, WS, CONV, "root")
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(&record.payload, NativePresentationPayload::Chart { .. }))
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn subagent_navigation_preserves_identity_for_large_tasks_and_results() -> anyhow::Result<()>
{
    use crate::tasks::task_runtime::{RuntimeEventKind, executor::SubagentEventMetadata};
    let (store, log, _) = fixture().await?;
    for (sequence, kind, field) in [
        (1, RuntimeEventKind::Started, "task"),
        (2, RuntimeEventKind::Completed, "output"),
    ] {
        let task = "中文🙂".repeat(8 * 1024);
        let payload = serde_json::json!({(field): task});
        let event = ExecEvent::invocation(WS, CONV, "run", "child-execution", kind, payload)
            .with_agent("explorer")
            .with_framework_event(SubagentEventMetadata {
                schema_version: echo_agent::agent::AGENT_EVENT_SCHEMA_VERSION,
                event_id: format!("child-event-{sequence}"),
                content_hash: format!("sha256:{}", "1".repeat(64)),
                sequence,
                stream_id: "child-stream".into(),
                turn_id: "root".into(),
                message_id: Some("root".into()),
                execution_id: "child-execution".into(),
                parent_event_id: None,
                timestamp: Utc::now().to_rfc3339(),
                parent_agent: "parent".into(),
                agent_name: "explorer".into(),
                agent_session_id: Some("child-session".into()),
                child_conversation_id: Some("agent_session-child".into()),
                child_turn_id: Some("child-turn".into()),
                child_message_id: Some("child-message".into()),
                parent_execution_id: None,
                agent_path: None,
            });
        log.append(
            WS,
            Some(CONV),
            "root",
            ChatDriverEvent::Execution(Box::new(event)),
        )?;
    }
    let history = store
        .get_history_page(
            context()?,
            StoreHistoryPageRequest {
                conversation_id: CONV.into(),
                snapshot: None,
                before: None,
                limit: 1,
                byte_budget: 65536,
            },
        )
        .await?;
    let page = read_subagent_history_page(
        &log,
        context()?,
        NativeHistoryManifestScope {
            workspace_id: WS.into(),
            workspace_generation: "activity-generation".into(),
            store_snapshot: history.snapshot,
        },
        None,
    )
    .await?;
    assert_eq!(page.records.len(), 2);
    assert!(serde_json::to_vec(&page)?.len() < 8192);
    for (item, expected) in page
        .records
        .iter()
        .zip([RuntimeEventKind::Started, RuntimeEventKind::Completed])
    {
        assert!(item.preview_only);
        let NativePresentationPayload::Subagent { event } = &item.record.payload else {
            anyhow::bail!("expected the original child activity kind");
        };
        assert_eq!(event.event, expected);
        assert_eq!(
            event
                .framework_event
                .as_ref()
                .and_then(|source| source.child_conversation_id.as_deref()),
            Some("agent_session-child"),
        );
        assert!(event.payload.get("output").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn backup_rejects_tool_activity_with_a_missing_body_carrier() -> anyhow::Result<()> {
    let (_, log, _) = fixture().await?;
    append(
        &log,
        2,
        AgentEvent::ToolCall {
            call_id: "call".into(),
            invocation: ToolInvocation {
                requested_name: "read_file".into(),
                requested_args: serde_json::json!({}),
                name: "read_file".into(),
                args: serde_json::json!({}),
                rewrites: Vec::new(),
            },
        },
    )?;
    log.store
        .get()?
        .database()
        .transaction_blocking(None, |connection| {
            let storage_error =
                |error: anyhow::Error| echo_agent::error::ReactError::Other(error.to_string());
            validate_snapshot_activity_bodies(connection).map_err(storage_error)?;
            assert_eq!(
                connection
                    .execute(
                        "UPDATE echo_product_chat_control SET activity_body_content_id=NULL
                     WHERE activity_body_content_id IS NOT NULL",
                        [],
                    )
                    .map_err(|error| storage_error(error.into()))?,
                1
            );
            assert!(validate_snapshot_activity_bodies(connection).is_err());
            Ok(())
        })?;
    Ok(())
}

#[test]
fn import_full_loader_checks_every_original_hash_and_scope_without_changing_record_semantics()
-> anyhow::Result<()> {
    let source = source();
    let record = NativePresentationRecord {
        cursor: NativeJournalCursor {
            stream_id: stream_id(WS, Some(CONV), "root")?,
            sequence: 2,
        },
        event_id: "original-event".into(),
        content_hash: "original-content-hash".into(),
        timestamp: Utc::now(),
        scope: NativePresentationScope {
            workspace_id: WS.into(),
            conversation_id: Some(CONV.into()),
            root_turn_id: "root".into(),
            turn_id: "root".into(),
            message_id: "root".into(),
        },
        payload: NativePresentationPayload::Chart {
            execution_id: Some(source.execution_id.clone()),
            publication_event_id: "native-original".into(),
            spec: serde_json::json!({"data":{"values":[1,2,3]}}),
        },
    };
    let mut bundle = NativeDisplayActivityImportBundle {
        digest: String::new(),
        source,
        journal_identity: JournalIdentity::new(),
        through_sequence: 2,
        first_observed_sequence: 1,
        prefix_complete: true,
        headers: vec![String::from_utf8(encoded(&imported_record_header(
            &record,
        )?)?)?],
        bodies: vec![String::from_utf8(encoded(&record)?)?],
    };
    bundle.digest = bundle_digest(&bundle)?;
    let restored =
        presentation_from_native_activity_import_bundle(&bundle).map_err(anyhow::Error::msg)?;
    assert_eq!(encoded(&restored.records)?, encoded(&vec![record])?);
    bundle.bodies[0].push(' ');
    assert!(presentation_from_native_activity_import_bundle(&bundle).is_err());
    bundle.digest = bundle_digest(&bundle)?;
    assert!(presentation_from_native_activity_import_bundle(&bundle).is_err());
    Ok(())
}

#[tokio::test]
async fn copied_locator_reads_indexed_holder_after_source_closes_and_binds_body_cursor()
-> anyhow::Result<()> {
    copied_locator_contract(false).await
}

#[tokio::test]
async fn compact_copied_locator_reads_indexed_holder_after_source_closes_and_binds_body_cursor()
-> anyhow::Result<()> {
    copied_locator_contract(true).await
}

async fn copied_locator_contract(compact: bool) -> anyhow::Result<()> {
    let (store, log, message) = fixture().await?;
    append(
        &log,
        2,
        AgentEvent::Chart {
            spec: serde_json::json!({"description":"原图🙂".repeat(10_000)}),
        },
    )?;
    let events = log.native_history_publications(WS, CONV, &message)?;
    let original = NativeHistoryImport {
        source_workspace_id: WS.into(),
        source_conversation_id: CONV.into(),
        source_root_turn_id: "root".into(),
        source_turn_id: "root".into(),
        source_message_id: "root".into(),
        execution_id: "execution".into(),
        message_content_sha256: sha(&serde_json::to_vec(&message)?),
        events,
    };
    let log = Arc::new(log);
    let presentation = log
        .native_presentation_async(&source(), &CancellationToken::new())
        .await?;
    let first = build_native_display_activity_import_receipt(
        &log,
        &message,
        &original,
        &presentation,
        None,
        None,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let locator = build_native_display_activity_import_locator(&message, &original, &first)
        .map_err(anyhow::Error::msg)?;
    assert!(first.bundle.is_some());
    assert!(locator.bundle.is_none());
    assert!(encoded(&locator)?.len() < 2048);
    let display =
        build_native_display_import_receipt(&message, &original).map_err(anyhow::Error::msg)?;
    let mut holder = project_message(CONV, &message)?;
    holder.id = Some(1);
    let mut next = project_message(CONV, &message)?;
    next.id = Some(2);
    for (row, receipt) in [(&mut holder, &first), (&mut next, &locator)] {
        let mut metadata: serde_json::Value = serde_json::from_str(
            row.attachments_json
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("metadata absent"))?,
        )?;
        let map = metadata
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("metadata not object"))?;
        map.insert(
            "native_history_import".into(),
            serde_json::to_value(&original)?,
        );
        map.insert(
            "native_display_import".into(),
            serde_json::to_value(&display)?,
        );
        map.insert(
            "native_display_activity_import".into(),
            serde_json::to_value(receipt)?,
        );
        row.attachments_json = Some(serde_json::to_string(&metadata)?);
    }
    let directory = tempfile::tempdir()?;
    let target: Box<dyn ConversationStore> = if compact {
        let target = crate::state::TranscriptStore::open(
            &directory.path().join("state.sqlite"),
            "activity-generation",
            WS,
        )?;
        target.create_conversation(CONV, 1)?;
        Box::new(target)
    } else {
        Box::new(store)
    };
    let store = target.as_ref();
    store.save_messages(CONV, &[holder, next]).await?;
    // Clear/close the old source authority. Imported approval must use the
    // original receipt plus this target's frozen typed metadata, not log replay.
    let empty_database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "target-generation",
        Some(WS),
    )?;
    let empty_log = ChatEventLog::from_database(empty_database)?;
    let page_header = store
        .get_history_page(
            context()?,
            StoreHistoryPageRequest {
                conversation_id: CONV.into(),
                snapshot: None,
                before: None,
                limit: 1,
                byte_budget: 65536,
            },
        )
        .await?;
    let manifests = read_native_history_manifest_selectors(
        store,
        context()?,
        &NativeHistoryManifestScope {
            workspace_id: WS.into(),
            workspace_generation: "activity-generation".into(),
            store_snapshot: page_header.snapshot.clone(),
        },
        &page_header,
        65536,
        &CancellationToken::new(),
    )
    .await?;
    let selected = read_native_history_approved_part_selectors(
        store,
        context()?,
        &manifests,
        NativeApprovedPartRequest {
            message_id: "2".into(),
            after: None,
            limit: 1,
            byte_budget: 65536,
        },
        &CancellationToken::new(),
    )
    .await?;
    let activities = page(store, &empty_log, &selected, None, 1).await?;
    let NativeDisplayActivityItem::Deferred { body_ref, .. } = activities
        .items
        .first()
        .ok_or_else(|| anyhow::anyhow!("imported activity absent"))?
    else {
        anyhow::bail!("large imported record was loaded inline")
    };
    let first_chunk = read_native_history_activity_body(
        &empty_log,
        store,
        context()?,
        &selected,
        &body_ref.reference,
        None,
        16384,
        &CancellationToken::new(),
    )
    .await?;
    assert_eq!(first_chunk.bytes, body_ref.bytes);
    assert!(!first_chunk.complete);
    let cursor = first_chunk
        .next_cursor
        .ok_or_else(|| anyhow::anyhow!("import body cursor absent"))?;
    assert!(cursor.starts_with("ndaci1."));
    let second_chunk = read_native_history_activity_body(
        &empty_log,
        store,
        context()?,
        &selected,
        &body_ref.reference,
        Some(cursor.clone()),
        16384,
        &CancellationToken::new(),
    )
    .await?;
    assert_eq!(second_chunk.bytes, body_ref.bytes);
    assert!(!second_chunk.content.is_empty());
    let mut wrong: ImportedBodyToken = parse("ndabi1", &body_ref.reference)?;
    wrong.message_id = "1".into();
    assert!(
        read_native_history_activity_body(
            &empty_log,
            store,
            context()?,
            &selected,
            &token("ndabi1", &wrong)?,
            Some(cursor),
            16384,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    let restored = read_native_activity_import_bundle_full(
        store,
        context()?,
        CONV,
        &selected.scope.store_snapshot.snapshot_id,
        &locator,
        &CancellationToken::new(),
    )
    .await?;
    assert_eq!(restored.digest, first.bundle_digest);
    Ok(())
}
