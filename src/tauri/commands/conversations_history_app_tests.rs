// 使用原 AppFixture/owner及公开factory显式绑定的SQLite，执行IPC同一内部读取函数。
use crate::tauri::commands::conversations::history;

fn new_conversation(id: &str) -> NewConversation {
    NewConversation {
        conversation_id: id.into(),
        user_id: "default".into(),
        agent_type: None,
        title: Some("分页验收".into()),
    }
}

async fn fixture(root: &Path) -> anyhow::Result<AppFixture> {
    let project = if root.join("source-code/.git").is_dir() {
        root.join("source-code").canonicalize()?
    } else {
        code_fixture(root)?
    };
    let registry = Arc::new(core::workspace::registry::WorkspaceRegistry::with_base_dir(
        root.join("registry"),
    )?);
    AppFixture::open_sqlite(root, registry, &root.join("events"), &project).await
}

#[tokio::test]
async fn compact_history_wire_preserves_confirmed_answer_source() -> anyhow::Result<()> {
    use echo_agent::agent::{
        AgentEvent, AgentPhase, EventEnvelope, ExecutionStatus, ExecutionStatusKind,
    };
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let project = code_fixture(root)?;
    let registry = Arc::new(core::workspace::registry::WorkspaceRegistry::with_base_dir(
        root.join("registry"),
    )?);
    let (conversations, runtime) =
        echo_agent_app_core::test_utils::compact_global_stores(&root.join("global"))?;
    let app = AppFixture::open_with_stores(
        root,
        registry,
        &root.join("events"),
        &project,
        Some(conversations.clone()),
        Some(runtime),
    )
    .await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let conversation = "compact-history";
    let turn = "compact-original-turn";
    let execution = "compact-original-execution";
    let body = "已确认正文🙂";
    let settled = ExecutionStatus {
        adapter_generated: false,
        execution_id: execution.into(),
        request_id: Some("compact-original-request".into()),
        sequence: u64::MAX,
        phase: AgentPhase::Terminal,
        status: ExecutionStatusKind::Settled,
        reason: None,
    };
    let mut message = Message::assistant(body.into());
    message.execution_status = Some(ExecutionStatus {
        status: ExecutionStatusKind::Candidate,
        ..settled.clone()
    });
    seed_rows(&conversations, conversation, vec![message]).await?;
    let identity = EventIdentity::new("compact-source", turn)?
        .with_conversation_id(conversation)?
        .with_message_id(turn)?
        .with_execution_id(execution)?;
    let log = control.runtime().chat_events();
    for (sequence, payload) in [
        (1, AgentEvent::FinalAnswer(body.into())),
        (2, AgentEvent::ExecutionStatus(settled)),
    ] {
        log.append(
            "global",
            Some(conversation),
            turn,
            ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                &identity, sequence, None, payload,
            )?)),
        )?;
    }
    let before = history::load_selected_page(
        &app.app,
        ("global", &generation),
        conversation,
        None,
        None,
        Some(10),
        history::HistorySelection::Dialogue,
    )
    .await?;
    assert_eq!(before["messages"], serde_json::json!([]));
    log.append(
        "global",
        Some(conversation),
        turn,
        ChatDriverEvent::TurnStatus {
            status: "completed".into(),
        },
    )?;
    for selection in [
        history::HistorySelection::Dialogue,
        history::HistorySelection::Full,
    ] {
        let page = history::load_selected_page(
            &app.app,
            ("global", &generation),
            conversation,
            None,
            None,
            Some(10),
            selection,
        )
        .await?;
        let messages = page["messages"]
            .as_array()
            .context("compact history messages missing")?;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"], body);
        assert_eq!(messages[0]["final_answer_confirmed"], true);
        assert!(messages[0]["native_display_ref"].as_str().is_some());
        assert_eq!(messages[0]["turn_source"]["root_turn_id"], turn);
        assert_eq!(
            messages[0]["final_answer_source"]["execution_id"],
            execution
        );
        assert_eq!(
            messages[0]["final_answer_source"]["sequence"],
            u64::MAX.to_string()
        );
    }
    drop(log);
    drop(control);
    drop(conversations);
    app.close().await?;
    Ok(())
}

async fn seed_rows(
    store: &Arc<dyn ConversationStore>,
    conversation: &str,
    messages: Vec<Message>,
) -> anyhow::Result<u64> {
    let acquired = store
        .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
            conversation: new_conversation(conversation),
            expected_tombstone_epoch: None,
        })
        .await?;
    if !messages.is_empty() {
        let rows = messages
            .iter()
            .map(|message| echo_agent::memory::project_message(conversation, message))
            .collect::<echo_agent::error::Result<Vec<_>>>()?;
        store
            .apply_transcript_projection(echo_agent::memory::TranscriptProjectionBatch::prepare(
                conversation,
                acquired.authority.epoch,
                "history-test",
                0,
                rows,
            )?)
            .await?;
    }
    Ok(acquired.authority.epoch)
}

fn ids(page: &serde_json::Value) -> anyhow::Result<Vec<String>> {
    page.get("messages")
        .and_then(serde_json::Value::as_array)
        .context("messages missing")?
        .iter()
        .map(|message| {
            message
                .get("history_message_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .context("稳定消息ID missing")
        })
        .collect()
}

async fn seed_stored_wire_rows(
    store: &Arc<dyn ConversationStore>,
    conversation: &str,
    rows: Vec<StoredMessage>,
) -> anyhow::Result<()> {
    let acquired = store
        .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
            conversation: new_conversation(conversation),
            expected_tombstone_epoch: None,
        })
        .await?;
    store
        .apply_transcript_projection(echo_agent::memory::TranscriptProjectionBatch::prepare(
            conversation,
            acquired.authority.epoch,
            "tool-wire-source",
            0,
            rows,
        )?)
        .await?;
    Ok(())
}

fn namespaced_wire_id(original: &str, namespace: Option<&str>) -> String {
    match namespace {
        Some(namespace) => format!("{original}:{namespace}"),
        None => original.into(),
    }
}

async fn seed_tool_wire_source(
    app: &AppFixture,
    store: &Arc<dyn ConversationStore>,
    conversation: &str,
    declaration: bool,
    persist: bool,
    marker: &str,
    namespace: Option<&str>,
) -> anyhow::Result<(Message, Vec<ChatEventEnvelope>, NativeTurnSource)> {
    use echo_agent::agent::{
        AgentEvent, AgentPhase, EventEnvelope, EventIdentity, ExecutionStatus, ExecutionStatusKind,
        ToolInvocation,
    };
    let root_turn_id = namespaced_wire_id("same-root", namespace);
    let execution_id = namespaced_wire_id("same-execution", namespace);
    let request_id = namespaced_wire_id("same-request", namespace);
    let stream_id = namespaced_wire_id("tool-wire-stream", namespace);
    let arguments = serde_json::json!({"path":marker,"exact":u64::MAX});
    let invocation = ToolInvocation {
        requested_name: "read_file".into(),
        requested_args: arguments.clone(),
        name: "read_file".into(),
        args: arguments.clone(),
        rewrites: Vec::new(),
    };
    let identity = EventIdentity::new(stream_id, root_turn_id.clone())?
        .with_conversation_id(conversation)?
        .with_message_id(root_turn_id.clone())?
        .with_execution_id(execution_id.clone())?;
    let pending = ExecutionStatus {
        adapter_generated: false,
        execution_id: execution_id.clone(),
        request_id: Some(request_id.clone()),
        sequence: 1,
        phase: AgentPhase::Acting,
        status: ExecutionStatusKind::ToolPending,
        reason: None,
    };
    let mut events = Vec::new();
    for (sequence, payload) in [
        (1, AgentEvent::ExecutionStatus(pending.clone())),
        (
            2,
            AgentEvent::ToolCall {
                call_id: "same-call".into(),
                invocation: invocation.clone(),
            },
        ),
    ] {
        events.push(app.app.storage.chat_events.append(
            "global",
            Some(conversation),
            &root_turn_id,
            ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                &identity, sequence, None, payload,
            )?)),
        )?);
    }
    let mut message = Message::assistant(String::new());
    if declaration {
        message.assistant_blocks = Some(Vec::new());
        message.approved_assistant_blocks = Some(Vec::new());
        message.provider_response = Some(serde_json::from_value(
            serde_json::json!({"provider":"fixture","protocol":"responses","request_id":request_id}),
        )?);
        message.tool_calls = Some(vec![echo_agent::llm::types::ToolCall {
            provider_source: None,
            id: "same-call".into(),
            call_type: "function".into(),
            function: echo_agent::llm::types::FunctionCall {
                name: "read_file".into(),
                arguments: serde_json::to_string(&arguments)?,
            },
        }]);
    } else {
        message.execution_status = Some(pending);
    }
    if persist {
        seed_rows(
            store,
            conversation,
            vec![Message::user("原工具请求".into()), message.clone()],
        )
        .await?;
    }
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let tools = control.runtime().tool_executions();
    let owner = core::tool_execution::ToolExecutionOwner::Chat {
        message_id: root_turn_id.clone(),
    };
    tools.project_start(
        "global",
        owner.clone(),
        Some(conversation),
        None,
        "same-call",
        &invocation,
    )?;
    tools.project_finish(
        "global",
        &owner,
        "same-call",
        &echo_agent::tools::ToolResult::success(marker),
    )?;
    Ok((
        message,
        events,
        NativeTurnSource {
            workspace_id: "global".into(),
            conversation_id: conversation.into(),
            root_turn_id: root_turn_id.clone(),
            turn_id: root_turn_id,
            execution_id,
        },
    ))
}

#[tokio::test]
async fn first_page_forwards_database_identity_and_original_local_tool_summary()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    seed_tool_wire_source(
        &app,
        &store,
        "first-page-tools",
        false,
        true,
        "LOCAL-ORIGINAL-OUTPUT",
        None,
    )
    .await?;
    let page = crate::tauri::commands::conversations::get_conversation_inner(
        &app.app,
        "global".into(),
        "first-page-tools".into(),
        Some(50),
        Some(generation),
        std::future::ready(Ok(())),
    )
    .await?;
    let database = control
        .runtime()
        .tool_executions()
        .database_id()?
        .to_owned();
    assert_eq!(
        page.get("database_id").and_then(serde_json::Value::as_str),
        Some(database.as_str())
    );
    let summaries = page
        .get("tool_summaries")
        .and_then(serde_json::Value::as_array)
        .context("first-page summaries missing")?;
    assert_eq!(
        summaries.len(),
        1,
        "first-page must exercise a real nonempty summary response"
    );
    assert_eq!(
        summaries[0]
            .get("call_id")
            .and_then(serde_json::Value::as_str),
        Some("same-call")
    );
    assert_eq!(
        summaries[0]
            .get("database_id")
            .and_then(serde_json::Value::as_str),
        Some(database.as_str())
    );
    let assistant = page
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| {
            rows.iter().find(|row| {
                row.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
            })
        })
        .context("local assistant missing")?;
    assert_eq!(
        assistant.get("metadata_complete"),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(
        assistant.get("canonical_detail_available"),
        Some(&serde_json::Value::Bool(true))
    );
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum ForeignToolCarrier {
    Declaration,
    DisplayReceipt,
    ActivityReceipt,
}

async fn seed_foreign_tool_wire_case(
    target: &AppFixture,
    target_store: &Arc<dyn ConversationStore>,
    source_root: &Path,
    conversation: &str,
    carrier: ForeignToolCarrier,
    namespace: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    let source = fixture(source_root).await?;
    let source_control = source.app.workspace_access().workspace_control_for_scope("global").await?;
    let source_store = source_control
        .runtime()
        .conversation_store()
        .context("source store missing")?;
    let (_, events, turn_source) = seed_tool_wire_source(
        &source,
        &source_store,
        conversation,
        true,
        true,
        "SOURCE-ORIGINAL-ARGS",
        namespace,
    )
    .await?;
    let (_, target_events, target_source) = seed_tool_wire_source(
        target,
        target_store,
        conversation,
        false,
        false,
        if matches!(carrier, ForeignToolCarrier::Declaration) {
            "TARGET-ONLY-COLLISION"
        } else {
            "SOURCE-ORIGINAL-ARGS"
        },
        namespace,
    )
    .await?;
    assert_eq!(
        turn_source, target_source,
        "source and target must retain the same logical collision coordinates"
    );
    let target_control = target.app.workspace_access().workspace_control_for_scope("global").await?;
    let source_db = source_control
        .runtime()
        .tool_executions()
        .database_id()?
        .to_owned();
    let target_db = target_control
        .runtime()
        .tool_executions()
        .database_id()?
        .to_owned();
    assert_ne!(
        source_db, target_db,
        "the counterexample requires two physical SQLite databases"
    );
    let presentation = source
        .app
        .storage
        .chat_events
        .native_presentation_async(&turn_source, &source.app.tasks.cancel_token)
        .await?;
    let source_rows = source_store.get_messages(conversation).await?;
    let original = echo_agent::memory::restore_message(
        source_rows
            .iter()
            .find(|row| row.role == "assistant")
            .context("original source message missing")?,
    )?;
    let import = NativeHistoryImport {
        source_workspace_id: turn_source.workspace_id.clone(),
        source_conversation_id: turn_source.conversation_id.clone(),
        source_root_turn_id: turn_source.root_turn_id.clone(),
        source_turn_id: turn_source.turn_id.clone(),
        source_message_id: events
            .first()
            .context("original source event missing")?
            .message_id
            .clone(),
        execution_id: turn_source.execution_id.clone(),
        message_content_sha256: hex::encode(Sha256::digest(serde_json::to_vec(&original)?)),
        events: vec![events[0].clone()],
    };
    let mut row = echo_agent::memory::project_message(conversation, &original)?;
    if matches!(carrier, ForeignToolCarrier::Declaration) {
        attach_native_history_import(&mut row, import.clone())?;
        let activity = core::chat_event_log::build_native_display_activity_import_receipt(
            &source.app.storage.chat_events,
            &original,
            &import,
            &presentation,
            None,
            None,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        attach_native_product_import(&mut row, "native_display_activity_import", &activity)?;
    } else if matches!(carrier, ForeignToolCarrier::DisplayReceipt) {
        let receipt = core::chat_event_log::build_native_display_import_receipt(&original, &import)
            .map_err(anyhow::Error::msg)?;
        attach_native_product_import(&mut row, "native_display_import", &receipt)?;
    } else {
        let activity = core::chat_event_log::build_native_display_activity_import_receipt(
            &source.app.storage.chat_events,
            &original,
            &import,
            &presentation,
            None,
            None,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        attach_native_product_import(&mut row, "native_display_activity_import", &activity)?;
    }
    let metadata: serde_json::Value = serde_json::from_str(
        row.attachments_json
            .as_deref()
            .context("typed native metadata missing")?,
    )?;
    assert_eq!(
        metadata
            .get("_echo_message_version")
            .and_then(serde_json::Value::as_u64),
        Some(1)
    );
    if !matches!(carrier, ForeignToolCarrier::Declaration) {
        assert!(metadata.get("native_history_import").is_none());
        assert!(metadata.get("native_presentation_import").is_none());
    }
    assert_eq!(
        serde_json::to_value(echo_agent::memory::restore_message(&row)?)?,
        serde_json::to_value(&original)?,
        "the foreign carrier must not alter None/empty/raw/approved/args or bypass Root8"
    );
    row.conversation_id = conversation.into();
    seed_stored_wire_rows(
        target_store,
        conversation,
        vec![
            echo_agent::memory::project_message(
                conversation,
                &Message::user("导入原工具请求".into()),
            )?,
            row,
        ],
    )
    .await?;
    let collision = crate::tauri::commands::tool_executions::summaries_for_page(
        &target_control.runtime().tool_executions(),
        "global",
        conversation,
        &[
            crate::tauri::commands::tool_executions::ToolExecutionLookup {
                owner: core::tool_execution::ToolExecutionOwner::Chat {
                    message_id: turn_source.root_turn_id.clone(),
                },
                call_id: "same-call".into(),
            },
        ],
    )?;
    assert_eq!(
        collision.summaries.len(),
        1,
        "a target collision must really exist; an absent detail proves nothing"
    );
    assert_eq!(source_store.get_messages(conversation).await?, source_rows);
    let target_publication = match &target_events[1].payload {
        ChatDriverEvent::Agent(agent) => agent.event_id.to_string(),
        _ => anyhow::bail!("target actual invocation missing"),
    };
    let facts = serde_json::json!({"source_database_id":source_db,"target_database_id":target_db,
        "collision_detail_ref":collision.summaries[0].detail_ref,"same_workspace":"global","same_conversation":conversation,
        "same_root":turn_source.root_turn_id,"same_call":"same-call","target_invocation_publication_event_id":target_publication,
        "carrier":match carrier {ForeignToolCarrier::Declaration=>"native_history_import",ForeignToolCarrier::DisplayReceipt=>"native_display_import",ForeignToolCarrier::ActivityReceipt=>"native_display_activity_import"},
        "original_arguments":original.tool_calls.as_ref().and_then(|calls|calls.first()).map(|call|call.function.arguments.clone())});
    drop(source_store);
    drop(source_control);
    source.close().await?;
    Ok(facts)
}

#[tokio::test]
async fn imported_declaration_with_identical_logical_address_cannot_borrow_target_database_tool()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let target = fixture(&root.path().join("target")).await?;
    let control = target.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let facts = seed_foreign_tool_wire_case(
        &target,
        &store,
        &root.path().join("source"),
        "same-address",
        ForeignToolCarrier::Declaration,
        None,
    )
    .await?;
    let original_rows = store.get_messages("same-address").await?;
    let mut transport = Vec::new();
    let case = capture_wire_case(
        &target,
        &generation,
        "same-address",
        "imported_declaration",
        false,
        false,
        &mut transport,
    )
    .await?;
    let first = case
        .get("first_page")
        .context("imported first page missing")?;
    assert!(
        first
            .get("tool_summaries")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
    );
    let mut calls = Vec::new();
    for page in case
        .get("native_display_pages")
        .and_then(serde_json::Value::as_array)
        .context("import display pages missing")?
    {
        assert!(
            page.get("tool_summaries")
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty)
        );
        for fragment in page
            .get("fragments")
            .and_then(serde_json::Value::as_array)
            .context("import fragments missing")?
        {
            calls.extend(
                fragment
                    .get("approved_tool_calls")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
    }
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]
            .get("source_kind")
            .and_then(serde_json::Value::as_str),
        Some("imported_declaration")
    );
    assert_eq!(
        calls[0].get("canonical_detail_available"),
        Some(&serde_json::Value::Bool(false))
    );
    assert_eq!(
        calls[0].pointer("/arguments/value"),
        facts.get("original_arguments")
    );
    assert_eq!(
        calls[0]
            .pointer("/source/workspace_id")
            .and_then(serde_json::Value::as_str),
        Some("global")
    );
    assert_eq!(
        calls[0].get("call_id").and_then(serde_json::Value::as_str),
        Some("same-call")
    );
    assert_eq!(
        store.get_messages("same-address").await?,
        original_rows,
        "readonly proof must preserve raw/import/arguments"
    );
    assert!(
        !serde_json::to_string(&case)?.contains(
            facts
                .get("collision_detail_ref")
                .and_then(serde_json::Value::as_str)
                .context("collision ref missing")?
        )
    );
    drop(store);
    drop(control);
    target.close().await?;
    Ok(())
}

async fn assert_independent_foreign_receipt_keeps_local_invocation_readonly(
    carrier: ForeignToolCarrier,
) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let target = fixture(&root.path().join("target")).await?;
    let control = target.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let facts = seed_foreign_tool_wire_case(
        &target,
        &store,
        &root.path().join("source"),
        "same-independent-receipt",
        carrier,
        None,
    )
    .await?;
    let rows = store.get_messages("same-independent-receipt").await?;
    let mut transport = Vec::new();
    let case = capture_wire_case(
        &target,
        &generation,
        "same-independent-receipt",
        "independent_receipt",
        false,
        false,
        &mut transport,
    )
    .await?;
    let page = case
        .get("first_page")
        .context("independent first page missing")?;
    let assistant = page
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|messages| {
            messages.iter().find(|message| {
                message.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
            })
        })
        .context("typed native foreign message missing")?;
    assert_eq!(
        assistant.get("canonical_detail_available"),
        Some(&serde_json::Value::Bool(false))
    );
    assert!(
        page.get("tool_summaries")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
    );
    assert_eq!(page.get("database_id"), facts.get("target_database_id"));
    let mut calls = Vec::new();
    for display in case
        .get("native_display_pages")
        .and_then(serde_json::Value::as_array)
        .context("independent native pages missing")?
    {
        assert!(
            display
                .get("tool_summaries")
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty)
        );
        for fragment in display
            .get("fragments")
            .and_then(serde_json::Value::as_array)
            .context("independent native fragments missing")?
        {
            if fragment
                .pointer("/message/role")
                .and_then(serde_json::Value::as_str)
                == Some("assistant")
            {
                assert_eq!(
                    fragment.pointer("/message/canonical_detail_available"),
                    Some(&serde_json::Value::Bool(false))
                );
            }
            calls.extend(
                fragment
                    .get("approved_tool_calls")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
    }
    assert_eq!(
        calls.len(),
        1,
        "the independent marker must reach real deferred ToolCall approval"
    );
    assert_eq!(
        calls[0]
            .get("source_kind")
            .and_then(serde_json::Value::as_str),
        Some("invocation"),
        "a real invocation must not be relabelled as an imported declaration"
    );
    assert_eq!(
        calls[0].get("publication_event_id"),
        facts.get("target_invocation_publication_event_id")
    );
    assert_eq!(
        calls[0].get("canonical_detail_available"),
        Some(&serde_json::Value::Bool(false))
    );
    assert_eq!(
        calls[0].pointer("/arguments/value"),
        facts.get("original_arguments")
    );
    assert_eq!(
        store.get_messages("same-independent-receipt").await?,
        rows,
        "readonly checks must preserve original None/empty/raw/approved/arguments and markers"
    );
    let collision = facts
        .get("collision_detail_ref")
        .and_then(serde_json::Value::as_str)
        .context("target collision ref missing")?;
    assert!(!serde_json::to_string(&case)?.contains(collision));
    drop(store);
    drop(control);
    target.close().await?;
    Ok(())
}

#[tokio::test]
async fn independent_display_receipt_with_matching_local_invocation_never_grants_target_details()
-> anyhow::Result<()> {
    assert_independent_foreign_receipt_keeps_local_invocation_readonly(
        ForeignToolCarrier::DisplayReceipt,
    )
    .await
}

#[tokio::test]
async fn independent_activity_receipt_with_matching_local_invocation_never_grants_target_details()
-> anyhow::Result<()> {
    assert_independent_foreign_receipt_keeps_local_invocation_readonly(
        ForeignToolCarrier::ActivityReceipt,
    )
    .await
}

#[tokio::test]
async fn native_history_pages_fit_transport_budget_without_losing_frozen_rows() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let conversation = "dense-native-history";
    let messages = (0..105)
        .map(|index| {
            // Compact native headers fit in fewer bytes. Give the visible
            // messages enough inline text to exercise the byte boundary.
            if index % 4 == 0 {
                return Message::user(format!("请求{index} {}", "中文".repeat(4_000)));
            }
            let request_id = format!("response-{index:04}");
            let blocks = (0..3)
                .map(|output_index| AssistantMessageBlock {
                    provider_source: Some(echo_agent::llm::types::ProviderOutputSource {
                        protocol: echo_agent::llm::LlmApiProtocol::Responses,
                        request_id: request_id.clone(),
                        item_id: format!("item-{output_index}"),
                        output_index,
                        content_index: Some(0),
                        content_kind: Some("output_text".into()),
                        phase: None,
                    }),
                    block_id: format!("block-{output_index}"),
                    request_id: request_id.clone(),
                    sequence: u64::from(output_index),
                    phase: AssistantPhase::Commentary,
                    delta: format!("原始正文{index}-{output_index}"),
                    complete: true,
                    provider: Some("fixture".into()),
                    reasoning: None,
                })
                .collect::<Vec<_>>();
            let mut message = Message::assistant(format!("正文{index}"));
            message.approved_assistant_blocks = Some(blocks.clone());
            message.assistant_blocks = Some(blocks);
            message
        })
        .collect();
    seed_rows(&store, conversation, messages).await?;
    let expected = store
        .get_messages(conversation)
        .await?
        .iter()
        .filter_map(|row| row.id.map(|id| id.to_string()))
        .collect::<Vec<_>>();
    let first = get_conversation_inner(
        &app.app,
        "global".into(),
        conversation.into(),
        Some(50),
        Some(generation.clone()),
        std::future::ready(Ok(())),
    )
    .await?;
    assert!(serde_json::to_vec(&first)?.len() <= history::RESPONSE_BYTE_BUDGET);
    let first_ids = ids(&first)?;
    assert!(!first_ids.is_empty() && first_ids.len() < 50);
    let snapshot = first
        .pointer("/history/snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("first snapshot missing")?;
    let mut before = first
        .pointer("/history/next_before_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let mut pages = vec![first_ids];
    while let Some(cursor) = before {
        let page = history::load_page(
            &app.app,
            "global",
            &generation,
            conversation,
            Some(snapshot.into()),
            Some(cursor.clone()),
            Some(50),
        )
        .await?;
        assert!(serde_json::to_vec(&page)?.len() <= history::RESPONSE_BYTE_BUDGET);
        assert_eq!(page["snapshot_id"].as_str(), Some(snapshot));
        assert_eq!(page["frozen_message_count"].as_str(), Some("105"));
        let page_ids = ids(&page)?;
        assert!(!page_ids.is_empty());
        pages.push(page_ids);
        before = page["next_before_id"].as_str().map(str::to_owned);
        assert_ne!(before.as_deref(), Some(cursor.as_str()));
    }
    assert_eq!(
        pages.into_iter().rev().flatten().collect::<Vec<_>>(),
        expected
    );
    drop((store, control));
    app.close().await
}

#[tokio::test]
async fn actual_history_pages_freeze_append_and_reject_replacement_delete_without_gaps()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let epoch = seed_rows(
        &store,
        "paged",
        (0..121)
            .map(|index| Message::user(format!("消息{index}")))
            .collect(),
    )
    .await?;
    let expected = store
        .get_messages("paged")
        .await?
        .iter()
        .filter_map(|row| row.id.map(|id| id.to_string()))
        .collect::<BTreeSet<_>>();
    let first =
        history::load_page(&app.app, "global", &generation, "paged", None, None, None).await?;
    assert_eq!(ids(&first)?.len(), 50);
    assert_eq!(
        first.get("has_more").and_then(serde_json::Value::as_bool),
        Some(true)
    );
    let snapshot = first
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?
        .to_owned();
    let tail =
        echo_agent::memory::project_message("paged", &Message::user("快照之后追加".to_string()))?;
    store
        .apply_transcript_projection(echo_agent::memory::TranscriptProjectionBatch::prepare(
            "paged",
            epoch,
            "history-test",
            121,
            vec![tail],
        )?)
        .await?;
    let mut all = ids(&first)?;
    let mut current = first;
    while current.get("has_more").and_then(serde_json::Value::as_bool) == Some(true) {
        let before = current
            .get("next_before_id")
            .and_then(serde_json::Value::as_str)
            .context("string cursor missing")?
            .to_owned();
        current = history::load_page(
            &app.app,
            "global",
            &generation,
            "paged",
            Some(snapshot.clone()),
            Some(before),
            Some(50),
        )
        .await?;
        let page_ids = ids(&current)?;
        assert!(page_ids.len() <= 50);
        let parsed = page_ids
            .iter()
            .map(|id| id.parse::<i64>())
            .collect::<Result<Vec<_>, _>>()?;
        assert!(parsed.windows(2).all(|pair| pair.first() < pair.get(1)));
        all.extend(page_ids);
    }
    assert_eq!(all.len(), 121);
    assert_eq!(all.into_iter().collect::<BTreeSet<_>>(), expected);
    assert!(
        current
            .get("next_before_id")
            .is_some_and(serde_json::Value::is_null)
    );
    let anchor = history::ConversationOperationAnchor::History {
        history_message_id: ids(&current)?.first().context("deep row missing")?.clone(),
        snapshot_id: snapshot.clone(),
    };
    assert_eq!(
        history::resolve_current_operation_turn(
            &app.app,
            control.runtime(),
            &generation,
            "paged",
            &anchor
        )
        .await?,
        0
    );
    let authority = store
        .get_projection_authority("paged")
        .await?
        .context("authority missing")?;
    store
        .import_managed_messages(
            echo_agent::memory::ManagedConversationImport::prepare_for_generation(
                "paged",
                authority.epoch,
                authority.revision,
                "replacement",
                vec![echo_agent::memory::project_message(
                    "paged",
                    &Message::user("替换".to_string()),
                )?],
            )?,
        )
        .await?;
    assert!(
        history::load_page(
            &app.app,
            "global",
            &generation,
            "paged",
            Some(snapshot),
            None,
            None
        )
        .await
        .is_err()
    );
    let replacement =
        history::load_page(&app.app, "global", &generation, "paged", None, None, None).await?;
    let replacement_snapshot = replacement
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?
        .to_owned();
    let authority = store
        .get_projection_authority("paged")
        .await?
        .context("authority missing")?;
    store
        .delete_managed_conversation(echo_agent::memory::ManagedConversationDelete::prepare(
            "paged",
            authority.epoch,
        )?)
        .await?;
    assert!(
        history::load_page(
            &app.app,
            "global",
            &generation,
            "paged",
            Some(replacement_snapshot),
            None,
            None
        )
        .await
        .is_err()
    );
    seed_rows(&store, "empty", Vec::new()).await?;
    let empty =
        history::load_page(&app.app, "global", &generation, "empty", None, None, None).await?;
    assert!(ids(&empty)?.is_empty());
    assert_eq!(
        empty.get("has_more").and_then(serde_json::Value::as_bool),
        Some(false)
    );
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn actual_large_unicode_body_closes_and_scope_cancel_reopen_reject_late_reads()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let text = "中文🙂\"\n".repeat(100_000);
    seed_rows(&store, "large", vec![Message::user(text.clone())]).await?;
    let canonical = store
        .get_history_page(
            history::read_context()?,
            echo_agent::memory::StoreHistoryPageRequest {
                conversation_id: "large".into(),
                snapshot: None,
                before: None,
                limit: 50,
                byte_budget: 512 * 1024,
            },
        )
        .await?;
    assert_eq!(canonical.message_info.len(), 1);
    assert!(canonical.message_info.values().all(|info| info.native));
    let page =
        history::load_page(&app.app, "global", &generation, "large", None, None, None).await?;
    let message = page
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| rows.first())
        .context("large message missing")?;
    assert!(
        message
            .get("content")
            .is_some_and(serde_json::Value::is_null)
    );
    let reference = message
        .get("content_ref")
        .and_then(|value| value.get("ref"))
        .and_then(serde_json::Value::as_str)
        .context("large正文ref missing")?
        .to_owned();
    let mut cursor = None;
    let mut joined = String::new();
    let mut seen = BTreeSet::new();
    loop {
        let chunk = history::read_content(
            &app.app,
            "global",
            &generation,
            "large",
            &reference,
            cursor.clone(),
        )
        .await?;
        assert_eq!(
            chunk.get("bytes").and_then(serde_json::Value::as_str),
            Some(text.len().to_string().as_str())
        );
        joined.push_str(
            chunk
                .get("content")
                .and_then(serde_json::Value::as_str)
                .context("chunk text missing")?,
        );
        if chunk.get("complete").and_then(serde_json::Value::as_bool) == Some(true) {
            assert!(
                chunk
                    .get("next_cursor")
                    .is_some_and(serde_json::Value::is_null)
            );
            break;
        }
        let next = chunk
            .get("next_cursor")
            .and_then(serde_json::Value::as_str)
            .context("next missing")?
            .to_owned();
        assert!(seen.insert(next.clone()));
        cursor = Some(next);
    }
    assert_eq!(joined, text);
    assert!(
        history::read_content(
            &app.app,
            "global",
            &generation,
            "other-conversation",
            &reference,
            None
        )
        .await
        .is_err()
    );
    assert!(
        history::read_content(
            &app.app,
            "global",
            "other-generation",
            "large",
            &reference,
            None
        )
        .await
        .is_err()
    );
    app.app.tasks.cancel_token.cancel();
    assert!(
        history::read_content(&app.app, "global", &generation, "large", &reference, None)
            .await
            .is_err()
    );
    drop(store);
    drop(control);
    app.close().await?;
    let reopened = fixture(root.path()).await?;
    let reopened_control = reopened.app.workspace_access().workspace_control_for_scope("global").await?;
    let reopened_generation = reopened_control.generation();
    if reopened_generation != generation {
        assert!(
            history::read_content(
                &reopened.app,
                "global",
                &generation,
                "large",
                &reference,
                None
            )
            .await
            .is_err()
        );
    } else {
        // 同一持久化作用域可继续读原冻结内容；前端选择owner仍负责拒绝旧视图投影。
        let again = history::read_content(
            &reopened.app,
            "global",
            &generation,
            "large",
            &reference,
            None,
        )
        .await?;
        let first_text = again
            .get("content")
            .and_then(serde_json::Value::as_str)
            .context("reopen正文missing")?;
        assert!(!first_text.is_empty());
        assert!(text.starts_with(first_text));
        assert_eq!(
            again.get("bytes").and_then(serde_json::Value::as_str),
            Some(text.len().to_string().as_str())
        );
    }
    drop(reopened_control);
    reopened.close().await?;
    Ok(())
}

#[tokio::test]
async fn first_page_rejects_metadata_from_deleted_and_recreated_incarnation() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let epoch = seed_rows(&store, "race", vec![Message::user("old".to_string())]).await?;
    let writer = store.clone();
    let raced = crate::tauri::commands::conversations::get_conversation_inner(
        &app.app,
        "global".into(),
        "race".into(),
        None,
        Some(generation),
        async move {
            writer
                .delete_managed_conversation(
                    echo_agent::memory::ManagedConversationDelete::prepare("race", epoch)
                        .map_err(|error| IpcError::Internal(error.to_string()))?,
                )
                .await
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            let acquired = writer
                .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
                    conversation: new_conversation("race"),
                    expected_tombstone_epoch: Some(epoch),
                })
                .await
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            let row =
                echo_agent::memory::project_message("race", &Message::user("new".to_string()))
                    .map_err(|error| IpcError::Internal(error.to_string()))?;
            writer
                .apply_transcript_projection(
                    echo_agent::memory::TranscriptProjectionBatch::prepare(
                        "race",
                        acquired.authority.epoch,
                        "rebuilt",
                        0,
                        vec![row],
                    )
                    .map_err(|error| IpcError::Internal(error.to_string()))?,
                )
                .await
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            Ok(())
        },
    )
    .await;
    eprintln!("R06 actual raced result: {raced:?}");
    assert!(
        matches!(raced,Err(IpcError::Validation(message)) if message.contains("会话身份已变更"))
    );
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn restore_rejects_first_page_snapshot_after_same_id_recreation_before_admission()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let epoch = seed_rows(
        &store,
        "restore-race",
        vec![Message::user("original page".to_string())],
    )
    .await?;
    let page = history::load_page(
        &app.app,
        "global",
        &generation,
        "restore-race",
        None,
        None,
        None,
    )
    .await?;
    let snapshot = page
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?
        .to_owned();
    let writer = store.clone();
    let result = crate::tauri::commands::conversations::restore_conversation_inner(
        &app.app,
        "global".into(),
        generation.clone(),
        "restore-race".into(),
        snapshot.clone(),
        async move {
            writer
                .delete_managed_conversation(
                    echo_agent::memory::ManagedConversationDelete::prepare("restore-race", epoch)
                        .map_err(|error| IpcError::Internal(error.to_string()))?,
                )
                .await
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            let replacement = writer
                .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
                    conversation: new_conversation("restore-race"),
                    expected_tombstone_epoch: Some(epoch),
                })
                .await
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            writer
                .apply_transcript_projection(
                    echo_agent::memory::TranscriptProjectionBatch::prepare(
                        "restore-race",
                        replacement.authority.epoch,
                        "replacement-incarnation",
                        0,
                        vec![
                            echo_agent::memory::project_message(
                                "restore-race",
                                &Message::user("new incarnation".to_string()),
                            )
                            .map_err(|error| IpcError::Internal(error.to_string()))?,
                        ],
                    )
                    .map_err(|error| IpcError::Internal(error.to_string()))?,
                )
                .await
                .map_err(|error| IpcError::Internal(error.to_string()))?;
            Ok(())
        },
    )
    .await;
    assert!(
        matches!(result, Err(IpcError::Validation(_))),
        "stale page restored another incarnation: {result:?}"
    );
    let current = history::load_page(
        &app.app,
        "global",
        &generation,
        "restore-race",
        None,
        None,
        None,
    )
    .await?;
    assert_ne!(
        current.get("snapshot_id"),
        Some(&serde_json::Value::String(snapshot))
    );
    assert_eq!(
        current
            .pointer("/messages/0/content")
            .and_then(serde_json::Value::as_str),
        Some("new incarnation")
    );
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn active_restore_response_preserves_exact_first_page_identity_without_hydration()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    seed_rows(
        &store,
        "active-restore",
        vec![Message::user("visible original page".to_string())],
    )
    .await?;
    let page = history::load_page(
        &app.app,
        "global",
        &generation,
        "active-restore",
        None,
        None,
        None,
    )
    .await?;
    let snapshot = page
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?
        .to_owned();
    let foreground = control
        .runtime()
        .begin_turn(
            &app.app.session.foreground_turns,
            core::foreground_turn::ForegroundTurnSurface::Gui,
            "active-restore",
            "active-original-turn",
        )
        .await?;
    let response = crate::tauri::commands::conversations::restore_conversation_inner(
        &app.app,
        "global".into(),
        generation.clone(),
        "active-restore".into(),
        snapshot.clone(),
        std::future::ready(Ok(())),
    )
    .await?;
    assert_eq!(
        response
            .get("workspace_generation")
            .and_then(serde_json::Value::as_str),
        Some(generation.as_str())
    );
    assert_eq!(
        response
            .get("snapshot_id")
            .and_then(serde_json::Value::as_str),
        Some(snapshot.as_str())
    );
    assert_eq!(
        response
            .get("conversation_id")
            .and_then(serde_json::Value::as_str),
        Some("active-restore")
    );
    assert_eq!(
        response
            .get("readiness")
            .and_then(serde_json::Value::as_str),
        Some("active")
    );
    assert!(
        crate::tauri::commands::conversations::restore_conversation_inner(
            &app.app,
            "global".into(),
            "foreign-generation".into(),
            "active-restore".into(),
            snapshot,
            std::future::ready(Ok(())),
        )
        .await
        .is_err()
    );
    foreground
        .settle_after_observers(core::chat_driver::TurnOutcome::Completed)
        .await?;
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

async fn seed_approved_display(
    app: &AppFixture,
    store: &Arc<dyn ConversationStore>,
    conversation: &str,
    body: &str,
    settled: bool,
    namespace: Option<&str>,
) -> anyhow::Result<()> {
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    seed_approved_display_in_scope(
        control.runtime(),
        store,
        conversation,
        body,
        settled,
        namespace,
    )
    .await
}

async fn seed_approved_display_in_scope(
    runtime: &core::state::ScopedChatRuntime,
    store: &Arc<dyn ConversationStore>,
    conversation: &str,
    body: &str,
    settled: bool,
    namespace: Option<&str>,
) -> anyhow::Result<()> {
    use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity};
    let log = runtime.chat_events();
    let workspace = runtime.execution_scope().workspace_id();
    let root_turn_id = namespaced_wire_id("synthetic-root", namespace);
    let execution_id = namespaced_wire_id("synthetic-execution", namespace);
    let request_id = namespaced_wire_id("original-model-request", namespace);
    let stream_id = namespaced_wire_id("synthetic-history-stream", namespace);
    let mut approved = echo_agent::agent::AssistantMessageBlock {
        provider_source: Some(echo_agent::llm::types::ProviderOutputSource {
            protocol: echo_agent::llm::LlmApiProtocol::Responses,
            request_id: namespaced_wire_id("synthetic-provider-request", namespace),
            item_id: "original-item".into(),
            output_index: 0,
            content_index: None,
            content_kind: Some("output_text".into()),
            phase: Some("opaque-provider-phase=原样".into()),
        }),
        block_id: "approved-original-block".into(),
        request_id: request_id.clone(),
        sequence: u64::MAX - 1,
        phase: if settled {
            echo_agent::agent::AssistantPhase::FinalAnswer
        } else {
            echo_agent::agent::AssistantPhase::Commentary
        },
        delta: body.into(),
        complete: true,
        provider: Some("synthetic-provider".into()),
        reasoning: None,
    };
    let identity = EventIdentity::new(stream_id, root_turn_id.clone())?
        .with_conversation_id(conversation)?
        .with_message_id(root_turn_id.clone())?
        .with_execution_id(execution_id.clone())?;
    log.append(
        workspace,
        Some(conversation),
        &root_turn_id,
        ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
            &identity,
            1,
            None,
            AgentEvent::AssistantMessage {
                block: approved.clone(),
            },
        )?)),
    )?;
    log.append(
        workspace,
        Some(conversation),
        &root_turn_id,
        ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
            &identity,
            2,
            None,
            AgentEvent::Chart {
                spec: serde_json::json!({"description":body}),
            },
        )?)),
    )?;
    let mut native = Message::assistant(if settled {
        body.to_string()
    } else {
        "UNAPPROVED-CANDIDATE".to_string()
    });
    native.approved_assistant_blocks = Some(vec![approved.clone()]);
    if settled {
        let status = echo_agent::agent::ExecutionStatus {
            adapter_generated: false,
            execution_id,
            request_id: Some(request_id),
            sequence: 4,
            phase: echo_agent::agent::AgentPhase::Terminal,
            status: echo_agent::agent::ExecutionStatusKind::Settled,
            reason: None,
        };
        for (sequence, payload) in [
            (3, AgentEvent::FinalAnswer(body.into())),
            (4, AgentEvent::ExecutionStatus(status.clone())),
        ] {
            log.append(
                workspace,
                Some(conversation),
                &root_turn_id,
                ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                    &identity, sequence, None, payload,
                )?)),
            )?;
        }
        log.append(
            workspace,
            Some(conversation),
            &root_turn_id,
            ChatDriverEvent::TurnStatus {
                status: "completed".into(),
            },
        )?;
        native.execution_status = Some(status);
    }
    approved.delta = "RAW-MUST-NEVER-BECOME-DISPLAY".into();
    native.assistant_blocks = Some(vec![approved]);
    seed_rows(
        store,
        conversation,
        vec![
            Message::user("sanitized synthetic request".to_string()),
            native,
        ],
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn cold_dialogue_uses_original_final_and_defers_execution() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let conversation = "cold-dialogue";
    let final_body = "模型确认的最终回复";
    seed_approved_display(&app, &store, conversation, final_body, true, None).await?;
    {
        use echo_agent_app_core::api::tasks::task_runtime::{
            RuntimeEventKind, executor::ExecEvent,
        };
        control.runtime().chat_events().append(
            "global",
            Some(conversation),
            "synthetic-root",
            ChatDriverEvent::Execution(Box::new(
                ExecEvent::invocation(
                    "global",
                    conversation,
                    "synthetic-run",
                    "synthetic-subagent",
                    RuntimeEventKind::Failed,
                    serde_json::json!({"error": "synthetic failure"}),
                )
                .with_agent("explorer"),
            )),
        )?;
    }
    let response = crate::tauri::commands::conversations::get_conversation_selected(
        &app.app,
        "global".into(),
        conversation.into(),
        None,
        Some(generation.clone()),
        true,
        std::future::ready(Ok(())),
    )
    .await?;
    let messages = response["messages"]
        .as_array()
        .context("dialogue messages missing")?;
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[0]["content"].as_str(),
        Some("sanitized synthetic request")
    );
    assert_eq!(messages[1]["content"].as_str(), Some(final_body));
    assert_eq!(messages[1]["final_answer_confirmed"], true);
    assert!(messages[1].get("assistant_blocks").is_none());
    assert!(messages[1].get("native_presentation").is_none());
    assert_eq!(response["tool_summaries"], serde_json::json!([]));
    assert!(response["usage"].is_null());
    let response_bytes = serde_json::to_vec(&response)?;
    assert!(response_bytes.len() <= history::RESPONSE_BYTE_BUDGET);
    assert!(!std::str::from_utf8(&response_bytes)?.contains("RAW-MUST-NEVER-BECOME-DISPLAY"));
    let display_ref = messages[1]["native_display_ref"]
        .as_str()
        .context("detail reference missing")?;
    let history_message_id = messages[1]["history_message_id"]
        .as_str()
        .context("message id missing")?;
    let snapshot_id = response["history"]["snapshot_id"]
        .as_str()
        .context("snapshot missing")?;
    let subagents = history::load_subagent_history(
        &app.app,
        "global",
        &generation,
        conversation,
        snapshot_id,
        None,
    )
    .await?;
    let subagent_records = subagents["records"]
        .as_array()
        .context("subagent records missing")?;
    assert_eq!(subagent_records.len(), 1);
    assert_eq!(
        subagent_records[0]["payload"]["data"]["event"]["execution_id"],
        "synthetic-subagent"
    );
    assert!(subagents["next_cursor"].is_null());
    let expanded = history::display::load_display_page(
        &app.app,
        "global",
        &generation,
        history::display::NativeDisplayRequest {
            conversation_id: conversation,
            history_message_id,
            snapshot_id,
            display_ref,
            cursor: None,
        },
    )
    .await?;
    assert!(
        expanded["fragments"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );
    let first = history::load_selected_page(
        &app.app,
        ("global", &generation),
        conversation,
        None,
        None,
        Some(1),
        history::HistorySelection::Dialogue,
    )
    .await?;
    assert_eq!(ids(&first)?, vec![history_message_id.to_string()]);
    let frozen_snapshot = first["snapshot_id"].as_str().context("missing snapshot")?;
    let before = first["next_before_id"].as_str().context("missing cursor")?;
    let acquired = store
        .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
            conversation: new_conversation(conversation),
            expected_tombstone_epoch: None,
        })
        .await?;
    let appended = Message::user("快照后输入".to_string());
    store
        .apply_transcript_projection(echo_agent::memory::TranscriptProjectionBatch::prepare(
            conversation,
            acquired.authority.epoch,
            "history-test",
            2,
            vec![echo_agent::memory::project_message(
                conversation,
                &appended,
            )?],
        )?)
        .await?;
    let older = history::load_selected_page(
        &app.app,
        ("global", &generation),
        conversation,
        Some(frozen_snapshot.into()),
        Some(before.into()),
        Some(1),
        history::HistorySelection::Dialogue,
    )
    .await?;
    assert!(serde_json::to_vec(&older)?.len() <= history::RESPONSE_BYTE_BUDGET);
    assert_eq!(ids(&older)?, vec![ids(&response)?[0].clone()]);
    assert_eq!(
        older["messages"][0]["content"],
        "sanitized synthetic request"
    );
    assert_eq!(older["has_more"], false);
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn cold_dialogue_recovers_published_progress_without_a_final_answer() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let conversation = "interrupted-dialogue";
    let progress = "已保存的公开进度";
    seed_approved_display(&app, &store, conversation, progress, false, None).await?;

    let response = crate::tauri::commands::conversations::get_conversation_selected(
        &app.app,
        "global".into(),
        conversation.into(),
        None,
        Some(generation.clone()),
        true,
        std::future::ready(Ok(())),
    )
    .await?;
    let rows = response["messages"]
        .as_array()
        .context("missing messages")?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["content"], "sanitized synthetic request");
    assert_eq!(rows[1]["turn_source"]["root_turn_id"], "synthetic-root");
    assert_eq!(rows[1]["final_answer_confirmed"], false);
    assert!(rows[1]["content"].is_null());

    let expanded = history::display::load_display_page(
        &app.app,
        "global",
        &generation,
        history::display::NativeDisplayRequest {
            conversation_id: conversation,
            history_message_id: rows[1]["history_message_id"]
                .as_str()
                .context("missing id")?,
            snapshot_id: response["history"]["snapshot_id"]
                .as_str()
                .context("missing snapshot")?,
            display_ref: rows[1]["native_display_ref"]
                .as_str()
                .context("missing detail reference")?,
            cursor: None,
        },
    )
    .await?;
    let body = serde_json::to_string(&expanded)?;
    assert!(body.contains(progress));
    assert!(!body.contains("UNAPPROVED-CANDIDATE"));
    assert!(!body.contains("RAW-MUST-NEVER-BECOME-DISPLAY"));

    drop((store, control));
    app.close().await
}

#[tokio::test]
async fn cold_dialogue_reads_visible_legacy_text_without_large_metadata() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let conversation = "legacy-display";
    store
        .create_conversation(new_conversation(conversation))
        .await?;
    let display = "原始可见回复".repeat(2500);
    let rows = [
        echo_agent::memory::StoredMessage {
            id: None,
            conversation_id: conversation.into(),
            role: "assistant".into(),
            content: Some("MODEL-ONLY-TEXT".into()),
            attachments_json: Some(
                serde_json::json!({
                    "display_content": display,
                    "unused_attachment_data": "A".repeat(150_000),
                })
                .to_string(),
            ),
            tool_calls_json: None,
            tool_result_json: None,
            created_at: "2026-12-01T00:00:00Z".into(),
        },
        echo_agent::memory::StoredMessage {
            id: None,
            conversation_id: conversation.into(),
            role: "assistant".into(),
            content: Some("INTERNAL-CONTENT".into()),
            attachments_json: Some(
                serde_json::json!({
                    "eko_visibility": "internal_agent",
                    "unused_attachment_data": "B".repeat(150_000),
                })
                .to_string(),
            ),
            tool_calls_json: None,
            tool_result_json: None,
            created_at: "2026-12-01T00:00:01Z".into(),
        },
    ];
    store.save_messages(conversation, &rows).await?;
    let page = history::load_selected_page(
        &app.app,
        ("global", &generation),
        conversation,
        None,
        None,
        Some(10),
        history::HistorySelection::Dialogue,
    )
    .await?;
    assert_eq!(ids(&page)?.len(), 1);
    let encoded = serde_json::to_string(&page)?;
    assert!(encoded.len() <= history::RESPONSE_BYTE_BUDGET);
    assert!(!encoded.contains("MODEL-ONLY-TEXT") && !encoded.contains("INTERNAL-CONTENT"));
    let message = &page["messages"][0];
    assert_eq!(message["content"], display);
    assert!(message["content_ref"].is_null());
    drop((store, control));
    app.close().await
}

#[tokio::test]
async fn cold_dialogue_keeps_failed_turn_source_without_approving_final_text() -> anyhow::Result<()>
{
    use echo_agent::agent::{
        AgentEvent, AgentPhase, EventEnvelope, EventIdentity, ExecutionStatus, ExecutionStatusKind,
    };

    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let conversation = "failed-history";
    let turn = "failed-turn";
    let status = ExecutionStatus {
        adapter_generated: false,
        execution_id: "failed-execution".into(),
        request_id: Some("failed-request".into()),
        sequence: 1,
        phase: AgentPhase::Terminal,
        status: ExecutionStatusKind::Failed,
        reason: Some("synthetic failure".into()),
    };
    let event_identity = EventIdentity::new("failed-history-stream", turn)?
        .with_conversation_id(conversation)?
        .with_message_id(turn)?
        .with_execution_id(status.execution_id.clone())?;
    control.runtime().chat_events().append(
        "global",
        Some(conversation),
        turn,
        ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
            &event_identity,
            1,
            None,
            AgentEvent::ExecutionStatus(status.clone()),
        )?)),
    )?;
    let mut message = Message::assistant("UNCONFIRMED-CANDIDATE".to_string());
    message.execution_status = Some(status);
    seed_rows(
        &store,
        conversation,
        vec![Message::user("执行失败的用户输入".into()), message],
    )
    .await?;
    let response = crate::tauri::commands::conversations::get_conversation_selected(
        &app.app,
        "global".into(),
        conversation.into(),
        None,
        Some(control.generation()),
        true,
        std::future::ready(Ok(())),
    )
    .await?;
    assert_eq!(response["messages"][0]["content"], "执行失败的用户输入");
    let failed = &response["messages"][1];
    assert_eq!(failed["execution_status"]["status"], "failed");
    assert_eq!(failed["turn_source"]["root_turn_id"], turn);
    assert_eq!(failed["final_answer_confirmed"], false);
    assert_eq!(failed["presentation_unavailable"], false);
    assert!(failed["content"].is_null());
    assert!(failed["native_display_ref"].is_string());
    assert!(!serde_json::to_string(&response)?.contains("UNCONFIRMED-CANDIDATE"));
    drop((store, control));
    app.close().await
}

#[tokio::test]
async fn workspace_history_approves_only_its_captured_log_with_conflicting_global_coordinates()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let workspace = app.app.workspace.registry.create_at(
        "history-owner",
        core::workspace::WorkspaceKind::General,
        root.path().join("workspace-data"),
    )?;
    let control = app
        .app
        .workspace_access().workspace_control_for_scope(workspace.id.as_str())
        .await?;
    let runtime = control.runtime();
    let generation = control.generation();
    let store = runtime
        .conversation_store()
        .context("workspace store missing")?;
    let conversation = "same-history-address";
    let body = "原工作区批准正文🙂";
    seed_approved_display_in_scope(runtime, &store, conversation, body, false, None).await?;
    let source = runtime.chat_events().replay(
        workspace.id.as_str(),
        Some(conversation),
        "synthetic-root",
        0,
    )?;
    // A real, conflicting global journal at the same logical address cannot
    // approve a workspace's raw blocks or supply its usage/current head.
    let identity =
        echo_agent::agent::EventIdentity::new("synthetic-history-stream", "synthetic-root")?
            .with_conversation_id(conversation)?
            .with_message_id("synthetic-root")?
            .with_execution_id("synthetic-execution")?;
    for event in &source.events {
        let payload = match &event.payload {
            ChatDriverEvent::Agent(agent) => {
                let mut payload = agent.payload.clone();
                if let echo_agent::agent::AgentEvent::AssistantMessage { block } = &mut payload {
                    block.delta = "GLOBAL-CONFLICT-MUST-NOT-APPROVE".into();
                }
                ChatDriverEvent::Agent(Box::new(echo_agent::agent::EventEnvelope::new(
                    &identity,
                    agent.sequence,
                    None,
                    payload,
                )?))
            }
            other => other.clone(),
        };
        app.app.storage.chat_events.append(
            workspace.id.as_str(),
            Some(conversation),
            "synthetic-root",
            payload,
        )?;
    }
    app.app.storage.chat_events.append(
        workspace.id.as_str(),
        Some(conversation),
        "global-only-root",
        ChatDriverEvent::TurnStatus {
            status: "running".into(),
        },
    )?;
    let first = get_conversation_inner(
        &app.app,
        workspace.id.to_string(),
        conversation.into(),
        Some(50),
        Some(generation.clone()),
        std::future::ready(Ok(())),
    )
    .await?;
    let usage: core::chat_event_log::ConversationUsageSnapshot = serde_json::from_value(
        first
            .get("usage")
            .cloned()
            .context("workspace usage missing")?,
    )?;
    assert_eq!(usage.latest_sequence, source.latest_cursor);
    assert_ne!(
        usage.latest_sequence,
        app.app
            .storage
            .chat_events
            .replay(
                workspace.id.as_str(),
                Some(conversation),
                "synthetic-root",
                0
            )?
            .latest_cursor
    );
    let database_id = runtime
        .sqlite_database()
        .map_err(anyhow::Error::msg)?
        .database_id()
        .to_owned();
    assert_eq!(
        first.get("database_id").and_then(serde_json::Value::as_str),
        Some(database_id.as_str())
    );
    let snapshot = first
        .pointer("/history/snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?;
    let row = first
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| {
            rows.iter().find(|row| {
                row.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
            })
        })
        .context("native row missing")?;
    let id = row
        .get("history_message_id")
        .and_then(serde_json::Value::as_str)
        .context("message id missing")?;
    let reference = row
        .get("native_display_ref")
        .and_then(serde_json::Value::as_str)
        .context("display ref missing")?;
    let mut cursor = None;
    let mut actual = String::new();
    for _ in 0..20 {
        let page = history::display::load_display_page(
            &app.app,
            workspace.id.as_str(),
            &generation,
            history::display::NativeDisplayRequest {
                conversation_id: conversation,
                snapshot_id: snapshot,
                history_message_id: id,
                display_ref: reference,
                cursor: cursor.clone(),
            },
        )
        .await?;
        assert!(serde_json::to_vec(&page)?.len() <= history::RESPONSE_BYTE_BUDGET);
        for fragment in page
            .get("fragments")
            .and_then(serde_json::Value::as_array)
            .context("fragments missing")?
        {
            if fragment
                .pointer("/display_fragment/kind")
                .and_then(serde_json::Value::as_str)
                == Some("approved_part")
            {
                actual.push_str(
                    fragment
                        .pointer("/message/assistant_blocks/0/content")
                        .and_then(serde_json::Value::as_str)
                        .context("approved workspace content missing")?,
                );
            }
        }
        if page.get("has_more").and_then(serde_json::Value::as_bool) != Some(true) {
            assert_eq!(actual, body);
            drop(store);
            drop(control);
            app.close().await?;
            return Ok(());
        }
        let next = page
            .get("next_cursor")
            .and_then(serde_json::Value::as_str)
            .context("cursor missing")?
            .to_owned();
        assert_ne!(cursor.as_ref(), Some(&next));
        cursor = Some(next);
    }
    anyhow::bail!("workspace native display did not close within the original bounded views")
}

async fn seed_resource_display(
    store: &Arc<dyn ConversationStore>,
    conversation: &str,
) -> anyhow::Result<String> {
    use echo_agent::llm::types::{ContentPart, ImageUrl};
    let image = format!("data:image/png;base64,{}", "A".repeat(400_000));
    let source = Message::user_multimodal(vec![
        ContentPart::Text {
            text: "合成资源说明🙂".into(),
        },
        ContentPart::ImageUrl {
            image_url: ImageUrl {
                url: image.clone(),
                detail: Some("original-opaque-detail".into()),
            },
        },
        ContentPart::File {
            name: "sanitized-synthetic.txt".into(),
            content: "opaque-file-payload".repeat(30_000),
        },
    ]);
    let acquired = store
        .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
            conversation: new_conversation(conversation),
            expected_tombstone_epoch: None,
        })
        .await?;
    let mut row = echo_agent::memory::project_message(conversation, &source)?;
    let mut metadata: serde_json::Value = serde_json::from_str(
        row.attachments_json
            .as_deref()
            .context("resource metadata missing")?,
    )?;
    metadata.as_object_mut().context("resource metadata not object")?.insert("attachments".into(),
        serde_json::json!([{"name":"synthetic.png","mime_type":"image/png","url":image,"size":400_000,"source":"sanitized-synthetic"}]));
    row.attachments_json = Some(serde_json::to_string(&metadata)?);
    store
        .apply_transcript_projection(echo_agent::memory::TranscriptProjectionBatch::prepare(
            conversation,
            acquired.authority.epoch,
            "resource-fixture",
            0,
            vec![row],
        )?)
        .await?;
    Ok(image)
}

#[tokio::test]
async fn structured_user_resources_keep_small_text_cards_and_deferred_original_bodies_bounded()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    assert_structured_user_resources(app).await
}

#[tokio::test]
async fn compact_history_wire_preserves_structured_user_resources() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let project = code_fixture(root)?;
    let registry = Arc::new(core::workspace::registry::WorkspaceRegistry::with_base_dir(
        root.join("registry"),
    )?);
    let (conversations, runtime) =
        echo_agent_app_core::test_utils::compact_global_stores(&root.join("global"))?;
    let app = AppFixture::open_with_stores(
        root,
        registry,
        &root.join("events"),
        &project,
        Some(conversations),
        Some(runtime),
    )
    .await?;
    assert_structured_user_resources(app).await
}

async fn assert_structured_user_resources(app: AppFixture) -> anyhow::Result<()> {
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let image = seed_resource_display(&store, "bounded-resources").await?;
    let dialogue = history::load_selected_page(
        &app.app,
        ("global", &generation),
        "bounded-resources",
        None,
        None,
        None,
        history::HistorySelection::Dialogue,
    )
    .await?;
    assert_eq!(dialogue["messages"][0]["content"], "合成资源说明🙂");
    assert!(dialogue["messages"][0]["native_display_ref"].is_string());
    assert!(dialogue["messages"][0]["attachments"].is_null());
    assert!(!serde_json::to_string(&dialogue)?.contains("opaque-file-payload"));

    let long_input = "长正文🙂".repeat(9000);
    seed_rows(
        &store,
        "bounded-long-input",
        vec![Message::user(long_input.clone())],
    )
    .await?;
    let dialogue = history::load_selected_page(
        &app.app,
        ("global", &generation),
        "bounded-long-input",
        None,
        None,
        None,
        history::HistorySelection::Dialogue,
    )
    .await?;
    let reference = &dialogue["messages"][0]["content_ref"];
    assert_eq!(reference["bytes"], long_input.len().to_string());
    assert_eq!(
        reference["sha256"],
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            long_input.as_bytes()
        ))
    );

    let first = history::load_page(
        &app.app,
        "global",
        &generation,
        "bounded-resources",
        None,
        None,
        None,
    )
    .await?;
    let snapshot = first
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?;
    let row = first
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| items.first())
        .context("resource row missing")?;
    let id = row
        .get("history_message_id")
        .and_then(serde_json::Value::as_str)
        .context("resource id missing")?;
    let display_ref = row
        .get("native_display_ref")
        .and_then(serde_json::Value::as_str)
        .context("resource display ref missing")?;
    let mut cursor = None;
    let mut text = String::new();
    let mut part_kinds = Vec::new();
    let mut image_reference = None;
    let mut mime = None;
    let mut pages = 0;
    loop {
        let page = history::display::load_display_page(
            &app.app,
            "global",
            &generation,
            history::display::NativeDisplayRequest {
                conversation_id: "bounded-resources",
                snapshot_id: snapshot,
                history_message_id: id,
                display_ref,
                cursor,
            },
        )
        .await?;
        let encoded = serde_json::to_vec(&page)?;
        assert!(encoded.len() <= history::RESPONSE_BYTE_BUDGET);
        assert!(
            !String::from_utf8_lossy(&encoded).contains(&"A".repeat(8192)),
            "resource header hydrated the full URL"
        );
        for fragment in page
            .get("fragments")
            .and_then(serde_json::Value::as_array)
            .context("resource fragments missing")?
        {
            let resource = fragment
                .get("resource_page")
                .context("resource page missing")?;
            if let Some(value) = resource
                .get("display_content")
                .and_then(serde_json::Value::as_str)
            {
                text.push_str(value);
            }
            for part in resource
                .get("parts")
                .and_then(serde_json::Value::as_array)
                .context("resource parts missing")?
            {
                part_kinds.push(
                    part.get("kind")
                        .and_then(serde_json::Value::as_str)
                        .context("resource kind missing")?
                        .to_string(),
                );
                if let Some(reference) = part.pointer("/fields/image_url~1url/reference") {
                    image_reference = Some(reference.clone());
                }
            }
            for attachment in resource
                .get("attachments")
                .and_then(serde_json::Value::as_array)
                .context("attachment headers missing")?
            {
                mime = attachment
                    .pointer("/fields/mime_type/value")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .or(mime);
            }
        }
        pages += 1;
        assert!(pages < 20, "resource cursor failed to close");
        if page.get("has_more").and_then(serde_json::Value::as_bool) != Some(true) {
            break;
        }
        cursor = Some(
            page.get("next_cursor")
                .and_then(serde_json::Value::as_str)
                .context("resource cursor missing")?
                .to_string(),
        );
    }
    assert_eq!(text, "合成资源说明🙂");
    assert_eq!(part_kinds, vec!["text", "image", "file"]);
    assert_eq!(mime.as_deref(), Some("image/png"));
    let reference = image_reference.context("large original image lost its deferred reference")?;
    assert_eq!(
        reference.get("bytes").and_then(serde_json::Value::as_str),
        Some(image.len().to_string().as_str())
    );
    let token = reference
        .get("ref")
        .and_then(serde_json::Value::as_str)
        .context("image ref missing")?;
    let chunk = history::read_content(
        &app.app,
        "global",
        &generation,
        "bounded-resources",
        token,
        None,
    )
    .await?;
    assert_eq!(
        chunk.get("complete").and_then(serde_json::Value::as_bool),
        Some(false)
    );
    assert!(
        image.starts_with(
            chunk
                .get("content")
                .and_then(serde_json::Value::as_str)
                .context("image chunk missing")?
        )
    );
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn native_display_reads_large_approved_body_in_bounded_chunks_without_raw_fallback()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    assert_large_approved_body_in_bounded_chunks(app).await
}

#[tokio::test]
async fn compact_history_wire_reads_large_approved_body_without_raw_fallback() -> anyhow::Result<()>
{
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let project = code_fixture(root)?;
    let registry = Arc::new(core::workspace::registry::WorkspaceRegistry::with_base_dir(
        root.join("registry"),
    )?);
    let (conversations, runtime) =
        echo_agent_app_core::test_utils::compact_global_stores(&root.join("global"))?;
    let app = AppFixture::open_with_stores(
        root,
        registry,
        &root.join("events"),
        &project,
        Some(conversations),
        Some(runtime),
    )
    .await?;
    assert_large_approved_body_in_bounded_chunks(app).await
}

async fn assert_large_approved_body_in_bounded_chunks(app: AppFixture) -> anyhow::Result<()> {
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let body = "已批准中文🙂".repeat(60_000);
    seed_approved_display(&app, &store, "bounded-display", &body, false, None).await?;
    let first = history::load_page(
        &app.app,
        "global",
        &generation,
        "bounded-display",
        None,
        None,
        None,
    )
    .await?;
    let snapshot = first
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?;
    let row = first
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|messages| {
            messages.iter().find(|message| {
                message.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
            })
        })
        .context("native row missing")?;
    let id = row
        .get("history_message_id")
        .and_then(serde_json::Value::as_str)
        .context("id missing")?;
    let reference = row
        .get("native_display_ref")
        .and_then(serde_json::Value::as_str)
        .context("display ref missing")?;
    let mut cursor = None;
    let mut actual = String::new();
    let mut deferred_activity = Vec::new();
    let mut pages = 0usize;
    loop {
        let page = history::display::load_display_page(
            &app.app,
            "global",
            &generation,
            history::display::NativeDisplayRequest {
                conversation_id: "bounded-display",
                snapshot_id: snapshot,
                history_message_id: id,
                display_ref: reference,
                cursor: cursor.clone(),
            },
        )
        .await?;
        let serialized = serde_json::to_vec(&page)?;
        assert!(serialized.len() <= history::RESPONSE_BYTE_BUDGET);
        assert!(!String::from_utf8_lossy(&serialized).contains("RAW-MUST-NEVER-BECOME-DISPLAY"));
        assert!(!String::from_utf8_lossy(&serialized).contains("UNAPPROVED-CANDIDATE"));
        for fragment in page
            .get("fragments")
            .and_then(serde_json::Value::as_array)
            .context("fragments missing")?
        {
            for item in fragment
                .pointer("/activity_page/items")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
            {
                if item.get("state").and_then(serde_json::Value::as_str) == Some("deferred") {
                    deferred_activity.push(
                        item.get("body_ref")
                            .context("activity body_ref missing")?
                            .clone(),
                    );
                }
            }
            if fragment
                .pointer("/display_fragment/kind")
                .and_then(serde_json::Value::as_str)
                == Some("approved_part")
            {
                actual.push_str(
                    fragment
                        .pointer("/message/assistant_blocks/0/content")
                        .and_then(serde_json::Value::as_str)
                        .context("approved content missing")?,
                );
                assert_eq!(
                    fragment
                        .pointer("/message/assistant_blocks/0/block/sequence")
                        .and_then(serde_json::Value::as_str),
                    Some((u64::MAX - 1).to_string().as_str())
                );
                assert_eq!(
                    fragment
                        .pointer("/display_fragment/body_ref/bytes")
                        .and_then(serde_json::Value::as_str),
                    Some(body.len().to_string().as_str())
                );
            }
        }
        pages = pages.saturating_add(1);
        assert!(pages < 1000, "bounded display cursor did not close");
        if page.get("has_more").and_then(serde_json::Value::as_bool) != Some(true) {
            break;
        }
        let next = page
            .get("next_cursor")
            .and_then(serde_json::Value::as_str)
            .context("cursor missing")?
            .to_string();
        assert_ne!(cursor.as_ref(), Some(&next));
        cursor = Some(next);
    }
    assert!(pages > 1);
    assert_eq!(actual, body);
    assert!(
        !deferred_activity.is_empty(),
        "large original activity must use a bounded body reference"
    );
    for activity in deferred_activity {
        use sha2::Digest as _;
        let activity_reference = activity
            .get("reference")
            .and_then(serde_json::Value::as_str)
            .context("activity reference missing")?;
        let expected_bytes = activity
            .get("bytes")
            .and_then(serde_json::Value::as_str)
            .context("activity bytes must be an exact decimal string")?;
        let expected_sha = activity
            .get("sha256")
            .and_then(serde_json::Value::as_str)
            .context("activity hash missing")?;
        let mut contents = String::new();
        let mut body_cursor = None;
        loop {
            let chunk = history::display::read_activity_body(
                &app.app,
                "global",
                &generation,
                history::display::NativeDisplayRequest {
                    conversation_id: "bounded-display",
                    snapshot_id: snapshot,
                    history_message_id: id,
                    display_ref: reference,
                    cursor: body_cursor.clone(),
                },
                activity_reference,
            )
            .await?;
            assert_eq!(
                chunk.get("reference").and_then(serde_json::Value::as_str),
                Some(activity_reference)
            );
            let text = chunk
                .get("content")
                .and_then(serde_json::Value::as_str)
                .context("activity chunk missing")?;
            assert!(text.len() <= 16 * 1024);
            contents.push_str(text);
            if chunk.get("complete").and_then(serde_json::Value::as_bool) == Some(true) {
                break;
            }
            let next = chunk
                .get("next_cursor")
                .and_then(serde_json::Value::as_str)
                .context("activity cursor missing")?
                .to_string();
            assert_ne!(body_cursor.as_ref(), Some(&next));
            body_cursor = Some(next);
        }
        assert_eq!(contents.len().to_string(), expected_bytes);
        assert_eq!(
            hex::encode(Sha256::digest(contents.as_bytes())),
            expected_sha
        );
        serde_json::from_str::<serde_json::Value>(&contents)?;
        assert!(!contents.contains("RAW-MUST-NEVER-BECOME-DISPLAY"));
        assert!(!contents.contains("UNAPPROVED-CANDIDATE"));
    }
    assert!(
        history::display::load_display_page(
            &app.app,
            "global",
            "foreign-generation",
            history::display::NativeDisplayRequest {
                conversation_id: "bounded-display",
                snapshot_id: snapshot,
                history_message_id: id,
                display_ref: reference,
                cursor: None
            },
        )
        .await
        .is_err()
    );
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

fn record_wire(
    transport: &mut Vec<serde_json::Value>,
    case_id: &str,
    command: &str,
    args: serde_json::Value,
    response: &serde_json::Value,
) -> anyhow::Result<()> {
    assert!(serde_json::to_vec(response)?.len() <= history::RESPONSE_BYTE_BUDGET);
    transport.push(
        serde_json::json!({"case_id":case_id,"command":command,"args":args,"response":response}),
    );
    Ok(())
}

fn physical_wire_refs(
    value: &serde_json::Value,
    references: &mut BTreeMap<String, serde_json::Value>,
) {
    match value {
        serde_json::Value::Object(object) => {
            if object.get("kind").and_then(serde_json::Value::as_str) == Some("body") {
                if let Some(reference) = object.get("ref").and_then(serde_json::Value::as_str) {
                    references.insert(reference.into(), value.clone());
                }
            } else {
                for child in object.values() {
                    physical_wire_refs(child, references);
                }
            }
        }
        serde_json::Value::Array(array) => {
            for child in array {
                physical_wire_refs(child, references);
            }
        }
        _ => {}
    }
}

async fn capture_wire_body(
    app: &AppFixture,
    generation: &str,
    conversation: &str,
    case_id: &str,
    reference: &serde_json::Value,
    transport: &mut Vec<serde_json::Value>,
) -> anyhow::Result<serde_json::Value> {
    let token = reference
        .get("ref")
        .and_then(serde_json::Value::as_str)
        .context("wire body reference missing")?;
    let bytes = reference
        .get("bytes")
        .and_then(serde_json::Value::as_str)
        .context("wire body bytes missing")?;
    let digest = reference
        .get("sha256")
        .and_then(serde_json::Value::as_str)
        .context("wire body digest missing")?;
    let mut cursor = None;
    let mut body = String::new();
    let mut count = 0;
    loop {
        let args = serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,
            "conversationId":conversation,"ref":token,"cursor":cursor});
        let response = history::read_content(
            &app.app,
            "global",
            generation,
            conversation,
            token,
            cursor.clone(),
        )
        .await?;
        record_wire(
            transport,
            case_id,
            "read_conversation_history_content",
            args.clone(),
            &response,
        )?;
        if count == 0 {
            let retry =
                history::read_content(&app.app, "global", generation, conversation, token, None)
                    .await?;
            assert_eq!(
                retry, response,
                "same physical first-chunk request must be repeatable"
            );
            record_wire(
                transport,
                case_id,
                "read_conversation_history_content",
                args,
                &retry,
            )?;
        }
        body.push_str(
            response
                .get("content")
                .and_then(serde_json::Value::as_str)
                .context("wire body content missing")?,
        );
        count += 1;
        if response
            .get("complete")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            break;
        }
        let next = response
            .get("next_cursor")
            .and_then(serde_json::Value::as_str)
            .context("wire body continuation missing")?
            .to_string();
        assert_ne!(cursor.as_ref(), Some(&next));
        cursor = Some(next);
    }
    assert_eq!(body.len().to_string(), bytes);
    assert_eq!(hex::encode(Sha256::digest(body.as_bytes())), digest);
    Ok(serde_json::json!({"reference":reference,"pages":count,"bytes":bytes,"sha256":digest}))
}

fn boxed_wire_display_page<'a>(
    state: &'a core::AppState,
    workspace: &'a str,
    generation: &'a str,
    request: history::display::NativeDisplayRequest<'a>,
) -> futures::future::LocalBoxFuture<
    'a,
    std::result::Result<serde_json::Value, crate::tauri::error::IpcError>,
> {
    Box::pin(history::display::load_display_page(
        state, workspace, generation, request,
    ))
}

fn capture_wire_case<'a>(
    app: &'a AppFixture,
    generation: &'a str,
    conversation: &'a str,
    case_id: &'a str,
    resource_details: bool,
    restore: bool,
    transport: &'a mut Vec<serde_json::Value>,
) -> futures::future::LocalBoxFuture<'a, anyhow::Result<serde_json::Value>> {
    // Preserve ordered polling on the original task without placing repeated
    // large child futures inside the aggregate exporter's debug poll frame.
    Box::pin(async move {
        if restore {
            // These synthetic rows are inserted directly, so finish the original
            // managed transcript/checkpoint preparation before freezing the page.
            // A normal restore then resumes that SAME generation; it cannot turn a
            // store-only import's successor epoch into a Ready receipt for old S.
            let control = app
                .app
                .workspace_access().workspace_control_for_generation("global", generation)
                .await?;
            let runtime = control.runtime();
            let source_store = runtime
                .conversation_store()
                .context("wire preparation store missing")?;
            let runtime_state = runtime
                .runtime_state_store()
                .context("wire preparation runtime state missing")?;
            let execution = runtime.agent_for(conversation).await?;
            core::managed_conversation::resume_or_import(
                source_store.as_ref(),
                runtime_state.as_ref(),
                &execution.agent(),
                conversation,
            )
            .await?;
        }
        let first = crate::tauri::commands::conversations::get_conversation_inner(
            &app.app,
            "global".into(),
            conversation.into(),
            Some(50),
            Some(generation.into()),
            std::future::ready(Ok(())),
        )
        .await?;
        record_wire(
            transport,
            case_id,
            "get_conversation",
            serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,"id":conversation,"limit":50}),
            &first,
        )?;
        let snapshot = first
            .pointer("/history/snapshot_id")
            .and_then(serde_json::Value::as_str)
            .context("wire case snapshot missing")?;
        let mut display_pages = Vec::new();
        let mut body_references = BTreeMap::new();
        let mut metadata_views = BTreeSet::new();
        let mut activity_bodies = Vec::new();
        let messages = first
            .get("messages")
            .and_then(serde_json::Value::as_array)
            .context("wire messages missing")?;
        for message in messages {
            let id = message
                .get("history_message_id")
                .and_then(serde_json::Value::as_str)
                .context("wire message identity missing")?;
            if resource_details {
                if let Some(reference) = message.get("content_ref") {
                    physical_wire_refs(reference, &mut body_references);
                }
                if let Some(reference) = message
                    .pointer("/native_message_info/metadata_extensions/reference/view_ref")
                    .and_then(serde_json::Value::as_str)
                {
                    metadata_views.insert(reference.to_string());
                }
                let selectors = vec![
                    history::metadata::MetadataSelector {
                        history_message_id: id.into(),
                        path: "/attachments".into(),
                    },
                    history::metadata::MetadataSelector {
                        history_message_id: id.into(),
                        path: "/content".into(),
                    },
                ];
                let response = history::metadata::read_nodes(
                    &app.app,
                    "global",
                    generation,
                    history::metadata::NodesRequest {
                        conversation_id: conversation,
                        snapshot_id: snapshot,
                        selectors: selectors.clone(),
                    },
                )
                .await?;
                record_wire(
                    transport,
                    case_id,
                    "get_conversation_history_metadata_nodes",
                    serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,
                "conversationId":conversation,"snapshotId":snapshot,"selectors":selectors}),
                    &response,
                )?;
            }
            let Some(display_ref) = message
                .get("native_display_ref")
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            let mut cursor = None;
            loop {
                let response = boxed_wire_display_page(
                    &app.app,
                    "global",
                    generation,
                    history::display::NativeDisplayRequest {
                        conversation_id: conversation,
                        snapshot_id: snapshot,
                        history_message_id: id,
                        display_ref,
                        cursor: cursor.clone(),
                    },
                )
                .await?;
                record_wire(
                    transport,
                    case_id,
                    "get_conversation_native_display_page",
                    serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,
                "id":conversation,"snapshotId":snapshot,"historyMessageId":id,"displayRef":display_ref,"cursor":cursor}),
                    &response,
                )?;
                for fragment in response
                    .get("fragments")
                    .and_then(serde_json::Value::as_array)
                    .context("wire fragments missing")?
                {
                    if resource_details
                        && let Some(resource) = fragment
                            .get("resource_page")
                            .filter(|value| !value.is_null())
                    {
                        physical_wire_refs(resource, &mut body_references);
                        for collection in ["parts", "attachments"] {
                            for item in resource
                                .get(collection)
                                .and_then(serde_json::Value::as_array)
                                .into_iter()
                                .flatten()
                            {
                                if matches!(
                                    item.pointer("/original_node/kind")
                                        .and_then(serde_json::Value::as_str),
                                    Some("object" | "array")
                                ) && let Some(view) = item
                                    .pointer("/original_node/reference/view_ref")
                                    .and_then(serde_json::Value::as_str)
                                {
                                    metadata_views.insert(view.into());
                                }
                            }
                        }
                    }
                    for activity in fragment
                        .pointer("/activity_page/items")
                        .and_then(serde_json::Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        if activity.get("state").and_then(serde_json::Value::as_str)
                            == Some("deferred")
                        {
                            activity_bodies.push((
                                id.to_string(),
                                display_ref.to_string(),
                                activity
                                    .get("body_ref")
                                    .context("wire activity body missing")?
                                    .clone(),
                            ));
                        }
                    }
                }
                let more = response
                    .get("has_more")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true);
                let next = response
                    .get("next_cursor")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                display_pages.push(response);
                if !more {
                    break;
                }
                assert!(
                    next.is_some() && next != cursor,
                    "wire display did not advance"
                );
                cursor = next;
            }
        }
        for view in metadata_views {
            let mut after = None;
            loop {
                let response = history::metadata::read_page(
                    &app.app,
                    "global",
                    generation,
                    history::metadata::PageRequest {
                        conversation_id: conversation,
                        snapshot_id: snapshot,
                        view_ref: &view,
                        after: after.clone(),
                        limit: Some(50),
                    },
                )
                .await?;
                record_wire(
                    transport,
                    case_id,
                    "get_conversation_history_metadata_page",
                    serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,
                "conversationId":conversation,"snapshotId":snapshot,"viewRef":view,"after":after,"limit":50}),
                    &response,
                )?;
                physical_wire_refs(&response, &mut body_references);
                if response
                    .get("has_more")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true)
                {
                    break;
                }
                let next = response
                    .get("next_after")
                    .and_then(serde_json::Value::as_str)
                    .context("metadata wire continuation missing")?
                    .to_string();
                assert_ne!(after.as_ref(), Some(&next));
                after = Some(next);
            }
        }
        let mut body_expectations = Vec::new();
        for reference in body_references.values() {
            body_expectations.push(
                capture_wire_body(app, generation, conversation, case_id, reference, transport)
                    .await?,
            );
        }
        let mut activity_expectations = Vec::new();
        for (id, display_ref, reference) in activity_bodies {
            let token = reference
                .get("reference")
                .and_then(serde_json::Value::as_str)
                .context("activity wire reference missing")?;
            let mut cursor = None;
            let mut body = String::new();
            let mut count = 0;
            loop {
                let args = serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,"id":conversation,
                "snapshotId":snapshot,"historyMessageId":id,"displayRef":display_ref,"reference":token,"cursor":cursor});
                let response = history::display::read_activity_body(
                    &app.app,
                    "global",
                    generation,
                    history::display::NativeDisplayRequest {
                        conversation_id: conversation,
                        snapshot_id: snapshot,
                        history_message_id: &id,
                        display_ref: &display_ref,
                        cursor: cursor.clone(),
                    },
                    token,
                )
                .await?;
                record_wire(
                    transport,
                    case_id,
                    "read_conversation_native_activity_body",
                    args.clone(),
                    &response,
                )?;
                if count == 0 {
                    let retry = history::display::read_activity_body(
                        &app.app,
                        "global",
                        generation,
                        history::display::NativeDisplayRequest {
                            conversation_id: conversation,
                            snapshot_id: snapshot,
                            history_message_id: &id,
                            display_ref: &display_ref,
                            cursor: None,
                        },
                        token,
                    )
                    .await?;
                    assert_eq!(retry, response);
                    record_wire(
                        transport,
                        case_id,
                        "read_conversation_native_activity_body",
                        args,
                        &retry,
                    )?;
                }
                body.push_str(
                    response
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .context("activity wire content missing")?,
                );
                count += 1;
                if response
                    .get("complete")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                {
                    break;
                }
                let next = response
                    .get("next_cursor")
                    .and_then(serde_json::Value::as_str)
                    .context("activity wire continuation missing")?
                    .to_string();
                assert_ne!(cursor.as_ref(), Some(&next));
                cursor = Some(next);
            }
            assert_eq!(
                Some(body.len().to_string().as_str()),
                reference.get("bytes").and_then(serde_json::Value::as_str)
            );
            assert_eq!(
                Some(hex::encode(Sha256::digest(body.as_bytes())).as_str()),
                reference.get("sha256").and_then(serde_json::Value::as_str)
            );
            serde_json::from_str::<serde_json::Value>(&body)?;
            activity_expectations.push(serde_json::json!({"reference":reference,"pages":count}));
        }
        let restored = if restore {
            let response = crate::tauri::commands::conversations::restore_conversation_inner(
                &app.app,
                "global".into(),
                generation.into(),
                conversation.into(),
                snapshot.into(),
                std::future::ready(Ok(())),
            )
            .await?;
            record_wire(
                transport,
                case_id,
                "restore_conversation",
                serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,"id":conversation,"snapshotId":snapshot}),
                &response,
            )?;
            Some(response)
        } else {
            None
        };
        Ok(
            serde_json::json!({"conversation_id":conversation,"first_page":first,"native_display_pages":display_pages,"restore":restored,
        "source_preparation":if restore {"original managed_conversation::resume_or_import before first-page snapshot"} else {"original seeded current transcript"},
        "body_expectations":body_expectations,"activity_body_expectations":activity_expectations}),
        )
    })
}

async fn seed_uploaded_resource_display(
    store: &Arc<dyn ConversationStore>,
    root: &Path,
    conversation: &str,
) -> anyhow::Result<serde_json::Value> {
    let original = "合法上传的合成原文🙂\n".repeat(18_000);
    let path = root.join("synthetic-upload.txt");
    std::fs::write(&path, original.as_bytes())?;
    let attachment = core::attachments::AttachmentRef {
        path,
        name: "synthetic-upload.txt".into(),
        mime_type: "text/plain".into(),
        source: core::types::AttachmentSource::Upload,
    };
    let data = core::attachments::attachment_ref_to_data(&attachment)?;
    let turn = core::prepared_turn::PreparedUserTurn::build(core::prepared_turn::UserTurnInput {
        text: "合法上传说明🙂",
        attachments: std::slice::from_ref(&attachment),
        spill_dir: &root.join("upload-artifacts"),
        conversation_id: Some(conversation),
        turn_id: Some("synthetic-upload-turn"),
    })?;
    let message = turn.to_message()?;
    let mut row = echo_agent::memory::project_message(conversation, &message)?;
    let mut metadata: serde_json::Value = serde_json::from_str(
        row.attachments_json
            .as_deref()
            .context("typed upload metadata missing")?,
    )?;
    let source = serde_json::to_value(data.source)?;
    let attachment = core::conversation_projection::SavedAttachment {
        name: data.name,
        mime_type: data.mime_type.clone(),
        url: format!("data:{};base64,{}", data.mime_type, data.data),
        size: data.size,
        source: Some(
            source
                .as_str()
                .context("typed upload source is not a wire string")?
                .into(),
        ),
    };
    metadata
        .as_object_mut()
        .context("typed upload metadata not object")?
        .insert(
            "attachments".into(),
            serde_json::to_value(vec![attachment])?,
        );
    row.attachments_json = Some(serde_json::to_string(&metadata)?);
    let acquired = store
        .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
            conversation: new_conversation(conversation),
            expected_tombstone_epoch: None,
        })
        .await?;
    store
        .apply_transcript_projection(echo_agent::memory::TranscriptProjectionBatch::prepare(
            conversation,
            acquired.authority.epoch,
            "typed-upload-fixture",
            0,
            vec![row],
        )?)
        .await?;
    Ok(
        serde_json::json!({"source":source,"original_bytes":original.len().to_string(),"original_sha256":hex::encode(Sha256::digest(original.as_bytes())),
        "qualification":"typed original upload metadata and verified history body; no model or network send executed"}),
    )
}

#[tokio::test]
#[ignore = "exports sanitized actual Rust history IPC producer fixtures in a requested evidence directory"]
async fn export_history_ipc_wire_fixture() -> anyhow::Result<()> {
    use sha2::Digest as _;
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    seed_approved_display(
        &app,
        &store,
        "sanitized-wire",
        "已批准的合成展示正文🙂",
        true,
        None,
    )
    .await?;
    let first = crate::tauri::commands::conversations::get_conversation_inner(
        &app.app,
        "global".into(),
        "sanitized-wire".into(),
        None,
        Some(generation.clone()),
        std::future::ready(Ok(())),
    )
    .await?;
    let snapshot = first
        .pointer("/history/snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?;
    let native = first
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|messages| {
            messages.iter().find(|message| {
                message.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
            })
        })
        .context("native missing")?;
    let id = native
        .get("history_message_id")
        .and_then(serde_json::Value::as_str)
        .context("id missing")?;
    let display_ref = native
        .get("native_display_ref")
        .and_then(serde_json::Value::as_str)
        .context("display ref missing")?;
    let mut display_pages = Vec::new();
    let mut display_cursor = None;
    loop {
        let display = boxed_wire_display_page(
            &app.app,
            "global",
            &generation,
            history::display::NativeDisplayRequest {
                conversation_id: "sanitized-wire",
                snapshot_id: snapshot,
                history_message_id: id,
                display_ref,
                cursor: display_cursor,
            },
        )
        .await?;
        display_cursor = display
            .get("next_cursor")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let more = display.get("has_more").and_then(serde_json::Value::as_bool) == Some(true);
        display_pages.push(display);
        assert!(
            display_pages.len() < 20,
            "small synthetic export must have bounded closure"
        );
        if !more {
            break;
        }
        assert!(display_cursor.is_some());
    }
    let tool_owner = core::tool_execution::ToolExecutionOwner::Chat {
        message_id: "synthetic-tool-owner".into(),
    };
    let arguments = serde_json::json!({"path":"sanitized-synthetic.txt"});
    let tool_invocation = echo_agent::agent::ToolInvocation {
        requested_name: "read_file".into(),
        requested_args: arguments.clone(),
        name: "read_file".into(),
        args: arguments,
        rewrites: Vec::new(),
    };
    app.app.storage.tool_executions.project_start(
        "global",
        tool_owner.clone(),
        Some("sanitized-wire"),
        None,
        "synthetic-call",
        &tool_invocation,
    )?;
    app.app.storage.tool_executions.project_finish(
        "global",
        &tool_owner,
        "synthetic-call",
        &echo_agent::tools::ToolResult::success("sanitized synthetic tool result"),
    )?;
    let tool_lookups = vec![
        crate::tauri::commands::tool_executions::ToolExecutionLookup {
            owner: tool_owner,
            call_id: "synthetic-call".into(),
        },
    ];
    let tool_summaries = crate::tauri::commands::tool_executions::summaries_for_page(
        &control.runtime().tool_executions(),
        "global",
        "sanitized-wire",
        &tool_lookups,
    )?;
    seed_resource_display(&store, "sanitized-resources").await?;
    let resource_first = crate::tauri::commands::conversations::get_conversation_inner(
        &app.app,
        "global".into(),
        "sanitized-resources".into(),
        None,
        Some(generation.clone()),
        std::future::ready(Ok(())),
    )
    .await?;
    let resource_snapshot = resource_first
        .pointer("/history/snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("resource snapshot missing")?;
    let resource_row = resource_first
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| rows.first())
        .context("resource row missing")?;
    let resource_id = resource_row
        .get("history_message_id")
        .and_then(serde_json::Value::as_str)
        .context("resource id missing")?;
    let resource_ref = resource_row
        .get("native_display_ref")
        .and_then(serde_json::Value::as_str)
        .context("resource ref missing")?;
    let mut resource_pages = Vec::new();
    let mut resource_cursor = None;
    loop {
        let page = boxed_wire_display_page(
            &app.app,
            "global",
            &generation,
            history::display::NativeDisplayRequest {
                conversation_id: "sanitized-resources",
                snapshot_id: resource_snapshot,
                history_message_id: resource_id,
                display_ref: resource_ref,
                cursor: resource_cursor,
            },
        )
        .await?;
        resource_cursor = page
            .get("next_cursor")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let more = page.get("has_more").and_then(serde_json::Value::as_bool) == Some(true);
        resource_pages.push(page);
        assert!(
            resource_pages.len() < 20,
            "small resource export must have bounded closure"
        );
        if !more {
            break;
        }
        assert!(resource_cursor.is_some());
    }
    let mut transport = Vec::new();
    seed_tool_wire_source(
        &app,
        &store,
        "sanitized-local-tools",
        false,
        true,
        "LOCAL-FIRST-PAGE-ORIGINAL",
        Some("local_tools"),
    )
    .await?;
    let local_tools_case = capture_wire_case(
        &app,
        &generation,
        "sanitized-local-tools",
        "local_tools",
        false,
        false,
        &mut transport,
    )
    .await?;
    assert!(
        local_tools_case
            .pointer("/first_page/tool_summaries")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| !items.is_empty()),
        "wire first-page ToolSummary must really be nonempty"
    );
    let local_tool_database = control
        .runtime()
        .tool_executions()
        .database_id()?
        .to_owned();
    assert_eq!(
        local_tools_case
            .pointer("/first_page/database_id")
            .and_then(serde_json::Value::as_str),
        Some(local_tool_database.as_str())
    );
    let imported_tool_facts = seed_foreign_tool_wire_case(
        &app,
        &store,
        &root.path().join("foreign-source"),
        "sanitized-imported-tools",
        ForeignToolCarrier::Declaration,
        Some("imported_tools"),
    )
    .await?;
    let mut imported_tools_case = capture_wire_case(
        &app,
        &generation,
        "sanitized-imported-tools",
        "imported_tools",
        false,
        false,
        &mut transport,
    )
    .await?;
    imported_tools_case["original_source_and_target_collision"] = imported_tool_facts;
    let mut independent_cases = serde_json::Map::new();
    for (case_id, conversation, carrier) in [
        (
            "independent_display_receipt",
            "sanitized-independent-display",
            ForeignToolCarrier::DisplayReceipt,
        ),
        (
            "independent_activity_receipt",
            "sanitized-independent-activity",
            ForeignToolCarrier::ActivityReceipt,
        ),
    ] {
        let facts = seed_foreign_tool_wire_case(
            &app,
            &store,
            &root.path().join(case_id),
            conversation,
            carrier,
            Some(case_id),
        )
        .await?;
        let mut case = capture_wire_case(
            &app,
            &generation,
            conversation,
            case_id,
            false,
            false,
            &mut transport,
        )
        .await?;
        assert!(
            case.pointer("/first_page/tool_summaries")
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty)
        );
        for page in case
            .get("native_display_pages")
            .and_then(serde_json::Value::as_array)
            .context("independent export display pages missing")?
        {
            assert!(
                page.get("tool_summaries")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(Vec::is_empty)
            );
            for fragment in page
                .get("fragments")
                .and_then(serde_json::Value::as_array)
                .context("independent export fragments missing")?
            {
                for call in fragment
                    .get("approved_tool_calls")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    assert_eq!(
                        call.get("canonical_detail_available"),
                        Some(&serde_json::Value::Bool(false))
                    );
                    assert_eq!(
                        call.get("source_kind").and_then(serde_json::Value::as_str),
                        Some("invocation")
                    );
                    assert_eq!(
                        call.pointer("/arguments/value"),
                        facts.get("original_arguments")
                    );
                }
            }
        }
        case["original_source_and_target_collision"] = facts;
        independent_cases.insert(case_id.into(), case);
    }
    let mut native_case = capture_wire_case(
        &app,
        &generation,
        "sanitized-wire",
        "native",
        false,
        false,
        &mut transport,
    )
    .await?;
    seed_rows(
        &store,
        "sanitized-plain-user",
        vec![Message::user(
            "普通用户原文🙂，精确展示且无需原生回复许可。".into(),
        )],
    )
    .await?;
    let plain_case = capture_wire_case(
        &app,
        &generation,
        "sanitized-plain-user",
        "plain_user",
        false,
        true,
        &mut transport,
    )
    .await?;
    let unknown_case = capture_wire_case(
        &app,
        &generation,
        "sanitized-resources",
        "resource_unknown",
        true,
        true,
        &mut transport,
    )
    .await?;
    let upload_expectation =
        seed_uploaded_resource_display(&store, root.path(), "sanitized-upload").await?;
    let mut upload_case = capture_wire_case(
        &app,
        &generation,
        "sanitized-upload",
        "resource_upload",
        true,
        true,
        &mut transport,
    )
    .await?;
    upload_case["upload_expectation"] = upload_expectation;
    let activity_body = "原已发布的合成图表正文🙂".repeat(25_000);
    seed_approved_display(
        &app,
        &store,
        "sanitized-large-activity",
        &activity_body,
        false,
        Some("deferred_activity"),
    )
    .await?;
    let activity_case = capture_wire_case(
        &app,
        &generation,
        "sanitized-large-activity",
        "deferred_activity",
        false,
        true,
        &mut transport,
    )
    .await?;
    assert!(
        activity_case
            .get("activity_body_expectations")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| !items.is_empty()),
        "wire producer must actually exercise the Deferred activity body endpoint"
    );
    let tool_repository = control.runtime().tool_executions();
    let tool_database_id = tool_repository.database_id()?;
    record_wire(
        &mut transport,
        "native",
        "list_tool_executions",
        serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,
        "databaseId":tool_database_id,"conversationId":"sanitized-wire","lookups":tool_lookups}),
        &serde_json::to_value(&tool_summaries)?,
    )?;
    let tool_summary = tool_summaries
        .summaries
        .first()
        .context("actual synthetic tool summary missing")?;
    let tool_manifest = tool_repository.display_manifest("global", &tool_summary.detail_ref)?;
    record_wire(
        &mut transport,
        "native",
        "get_tool_execution_detail",
        serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,
        "databaseId":tool_database_id,"conversationId":"sanitized-wire","detailRef":tool_summary.detail_ref}),
        &serde_json::to_value(tool_manifest)?,
    )?;
    let output =
        tool_repository.read_output("global", &tool_summary.detail_ref, None, 64 * 1024)?;
    record_wire(
        &mut transport,
        "native",
        "read_tool_execution_output",
        serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,
        "databaseId":tool_database_id,"conversationId":"sanitized-wire","detailRef":tool_summary.detail_ref,"cursor":null,"limit":64*1024}),
        &serde_json::to_value(output)?,
    )?;
    let foreground = control
        .runtime()
        .begin_turn(
            &app.app.session.foreground_turns,
            core::foreground_turn::ForegroundTurnSurface::Gui,
            "sanitized-wire",
            "active-synthetic-turn",
        )
        .await?;
    let restore = crate::tauri::commands::conversations::restore_conversation_inner(
        &app.app,
        "global".into(),
        generation.clone(),
        "sanitized-wire".into(),
        snapshot.into(),
        std::future::ready(Ok(())),
    )
    .await?;
    record_wire(
        &mut transport,
        "native",
        "restore_conversation",
        serde_json::json!({"workspaceId":"global","workspaceGeneration":generation,
        "id":"sanitized-wire","snapshotId":snapshot}),
        &restore,
    )?;
    assert_eq!(
        native_case.pointer("/first_page/history/snapshot_id"),
        first.pointer("/history/snapshot_id")
    );
    native_case["restore"] = restore.clone();
    foreground
        .settle_after_observers(core::chat_driver::TurnOutcome::Completed)
        .await?;
    let mut document = serde_json::json!({"schema":"echo-history-ipc-v2","synthetic":true,
        "producer":"actual Rust command inner functions: history get/display/metadata/content/activity body/restore; actual scoped ToolExecutionRepository detail and output",
        "source_sha256":{"conversations":format!("{:x}",Sha256::digest(include_bytes!("conversations.rs"))),
            "history":format!("{:x}",Sha256::digest(include_bytes!("conversations_history.rs"))),
            "display":format!("{:x}",Sha256::digest(include_bytes!("conversations_history_display.rs"))),
            "native_fields":format!("{:x}",Sha256::digest(include_bytes!("conversations_history_native.rs"))),
            "content":format!("{:x}",Sha256::digest(include_bytes!("conversations_history_content.rs"))),
            "tools":format!("{:x}",Sha256::digest(include_bytes!("tool_executions.rs"))),
            "attachment_producer":format!("{:x}",Sha256::digest(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"),"/echo-agent-app-core/src/attachments.rs")))),
            "prepared_turn_producer":format!("{:x}",Sha256::digest(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"),"/echo-agent-app-core/src/prepared_turn.rs")))),
            "resource_projection":format!("{:x}",Sha256::digest(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"),"/echo-agent-app-core/src/conversation_resource_display.rs")))),
            "activity_projection":format!("{:x}",Sha256::digest(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"),"/echo-agent-app-core/src/chat_event_log/native_display_activity.rs")))),
            "synthetic_fixture":format!("{:x}",Sha256::digest(include_bytes!("conversations_history_app_tests.rs")))},
        "first_page":first,"native_display_pages":display_pages,"restore":restore,
        "resource_first_page":resource_first,"resource_display_pages":resource_pages,
        "tool_summary_request":{"workspace_id":"global","workspace_generation":generation,"database_id":tool_database_id,"conversation_id":"sanitized-wire","lookups":tool_lookups},
        "tool_summary_response":tool_summaries,"transport":transport,
        "cases":{"native":native_case,"plain_user":plain_case,"resource_unknown":unknown_case,"resource_upload":upload_case,"deferred_activity":activity_case,
            "local_tools":local_tools_case,"imported_tools":imported_tools_case},
        "qualification":{"synthetic_original_rust_producer":true,"full_body":"only paged physical references with original bytes and sha256 verified by Rust",
            "gui_automation":"not_run","model_send":"not_run","provider":"not_claimed"}});
    document
        .get_mut("cases")
        .and_then(serde_json::Value::as_object_mut)
        .context("wire cases object missing")?
        .extend(independent_cases);
    let destination = std::env::var("ECHO_HISTORY_WIRE_FIXTURE_PATH")
        .context("ECHO_HISTORY_WIRE_FIXTURE_PATH required")?;
    let destination = PathBuf::from(destination);
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("workspace missing")?
        .canonicalize()?;
    let parent = destination
        .parent()
        .context("fixture parent missing")?
        .canonicalize()?;
    assert!(
        parent.starts_with(workspace.join(".echo-semantic/local")),
        "fixture destination must stay in this task evidence root"
    );
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    file.write_all(&serde_json::to_vec_pretty(&document)?)?;
    file.sync_all()?;
    drop(tool_repository);
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn selected_deep_page_reply_without_publication_is_explicitly_rejected() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let messages = (0..120)
        .flat_map(|index| {
            [
                Message::user(format!("prompt-{index}")),
                Message::assistant(format!("reply-{index}")),
            ]
        })
        .collect();
    seed_rows(&store, "deep-fork", messages).await?;
    let original = store.get_messages("deep-fork").await?;
    let first = history::load_page(
        &app.app,
        "global",
        &generation,
        "deep-fork",
        None,
        None,
        None,
    )
    .await?;
    let snapshot = first
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?
        .to_owned();
    let before = first
        .get("next_before_id")
        .and_then(serde_json::Value::as_str)
        .context("cursor missing")?
        .to_owned();
    let deep = history::load_page(
        &app.app,
        "global",
        &generation,
        "deep-fork",
        Some(snapshot.clone()),
        Some(before),
        None,
    )
    .await?;
    let selected = deep
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| {
            rows.iter().find(|row| {
                row.get("content").and_then(serde_json::Value::as_str) == Some("prompt-70")
            })
        })
        .context("deep page exact user missing")?;
    let anchor = ConversationOperationAnchor::History {
        history_message_id: selected
            .get("history_message_id")
            .and_then(serde_json::Value::as_str)
            .context("stable ID missing")?
            .into(),
        snapshot_id: snapshot,
    };
    let turn = history::resolve_current_operation_turn(
        &app.app,
        control.runtime(),
        &generation,
        "deep-fork",
        &anchor,
    )
    .await?;
    assert_eq!(turn, 70);
    let head = history::operation_snapshot_prefix(
        store.as_ref(),
        "global",
        &generation,
        "deep-fork",
        &anchor,
    )
    .await?;
    // 这些普通assistant行没有真实执行/publication；它们只能作为拒绝场景。
    // 正向deep Fork必须使用原producer，不能补造Settled使此夹具变绿。
    let refused = reply_fork_prefix_at_snapshot(
        &app.app,
        control.runtime(),
        "deep-fork",
        turn,
        "refused-deep-fork",
        head,
    )
    .await;
    assert!(
        matches!(refused,Err(IpcError::Validation(message)) if message.contains("publication"))
    );
    assert_eq!(store.get_messages("deep-fork").await?, original);
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn first_page_cancelled_after_metadata_cannot_publish_a_late_page() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    seed_rows(
        &store,
        "cancelled",
        vec![Message::user("保留原文".to_string())],
    )
    .await?;
    let original = store.get_messages("cancelled").await?;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let app_for_read = app.app.clone();
    let read = tokio::spawn(async move {
        crate::tauri::commands::conversations::get_conversation_inner(
            &app_for_read,
            "global".into(),
            "cancelled".into(),
            None,
            Some(generation),
            async move {
                let _ = started_tx.send(());
                resume_rx
                    .await
                    .map_err(|error| IpcError::Internal(error.to_string()))?;
                Ok(())
            },
        )
        .await
    });
    started_rx.await?;
    app.app.tasks.cancel_token.cancel();
    resume_tx
        .send(())
        .map_err(|_| anyhow::anyhow!("read hook disappeared"))?;
    assert!(matches!(read.await?,Err(IpcError::Validation(message)) if message.contains("已取消")));
    assert_eq!(store.get_messages("cancelled").await?, original);
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn native_header_pages_and_physical_refs_keep_pending_without_chat_approval()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let delta = "原始中文🙂".repeat(20_000);
    let original_arguments = serde_json::json!({"command":"opaque arg".repeat(30000)}).to_string();
    let original_argument_sha = hex::encode(Sha256::digest(original_arguments.as_bytes()));
    let calls = (0..3)
        .map(|_| echo_agent::llm::types::ToolCall {
            provider_source: None,
            id: "duplicate-call".into(),
            call_type: "function".into(),
            function: echo_agent::llm::types::FunctionCall {
                name: "shell".into(),
                arguments: original_arguments.clone(),
            },
        })
        .collect();
    let mut message = Message::assistant_with_tools(calls);
    message.assistant_blocks = Some(
        (0..3)
            .map(|position| echo_agent::agent::AssistantMessageBlock {
                provider_source: None,
                block_id: format!("block-{position}"),
                request_id: "request".into(),
                sequence: u64::MAX.saturating_sub(2).saturating_add(position),
                phase: echo_agent::agent::AssistantPhase::Unknown,
                delta: delta.clone(),
                complete: true,
                provider: Some("fixture".into()),
                reasoning: None,
            })
            .collect(),
    );
    message.approved_assistant_blocks = Some(Vec::new());
    seed_rows(&store, "native-headers", vec![message]).await?;
    let page = history::load_page(
        &app.app,
        "global",
        &generation,
        "native-headers",
        None,
        None,
        None,
    )
    .await?;
    assert_eq!(
        page.get("presentation_complete"),
        Some(&serde_json::Value::Bool(false))
    );
    let snapshot = page
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?;
    let message = page
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| rows.first())
        .context("message missing")?;
    assert_ne!(
        message.get("final_answer_confirmed"),
        Some(&serde_json::Value::Bool(true))
    );
    assert!(
        message
            .get("content")
            .is_some_and(serde_json::Value::is_null)
    );
    let raw = message
        .pointer("/native_message_info/native_manifest/raw/view_ref")
        .and_then(serde_json::Value::as_str)
        .context("raw view missing")?;
    let approved = message
        .pointer("/native_message_info/native_manifest/approved/view_ref")
        .and_then(serde_json::Value::as_str)
        .context("approved view missing")?;
    let calls = message
        .pointer("/native_message_info/tool_calls/view_ref")
        .and_then(serde_json::Value::as_str)
        .context("tool view missing")?;
    let first = history::native::load_view_page(
        &app.app,
        "global",
        &generation,
        history::native::ViewPageRequest {
            conversation_id: "native-headers",
            snapshot_id: snapshot,
            view_ref: raw,
            after: None,
            limit: Some(2),
            parts: true,
        },
    )
    .await?;
    assert_eq!(
        first.get("count").and_then(serde_json::Value::as_str),
        Some("3")
    );
    assert_eq!(
        first
            .get("items")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(
        first.get("presentation_complete"),
        Some(&serde_json::Value::Bool(false))
    );
    let after = first
        .get("next_after")
        .and_then(serde_json::Value::as_str)
        .context("part cursor missing")?
        .to_owned();
    let last = history::native::load_view_page(
        &app.app,
        "global",
        &generation,
        history::native::ViewPageRequest {
            conversation_id: "native-headers",
            snapshot_id: snapshot,
            view_ref: raw,
            after: Some(after),
            limit: Some(2),
            parts: true,
        },
    )
    .await?;
    assert_eq!(
        last.get("items")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(last.get("has_more"), Some(&serde_json::Value::Bool(false)));
    let empty = history::native::load_view_page(
        &app.app,
        "global",
        &generation,
        history::native::ViewPageRequest {
            conversation_id: "native-headers",
            snapshot_id: snapshot,
            view_ref: approved,
            after: None,
            limit: None,
            parts: true,
        },
    )
    .await?;
    assert_eq!(
        empty.get("count").and_then(serde_json::Value::as_str),
        Some("0")
    );
    assert!(
        empty
            .get("items")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
    );
    let mut tool_page = history::native::load_view_page(
        &app.app,
        "global",
        &generation,
        history::native::ViewPageRequest {
            conversation_id: "native-headers",
            snapshot_id: snapshot,
            view_ref: calls,
            after: None,
            limit: Some(2),
            parts: false,
        },
    )
    .await?;
    let mut tool_positions = Vec::new();
    let mut original_argument_ref = None;
    loop {
        for item in tool_page
            .get("items")
            .and_then(serde_json::Value::as_array)
            .context("tool items missing")?
        {
            assert_eq!(
                item.get("call_id").and_then(serde_json::Value::as_str),
                Some("duplicate-call")
            );
            assert_eq!(
                item.pointer("/arguments/state")
                    .and_then(serde_json::Value::as_str),
                Some("deferred")
            );
            assert!(item.pointer("/arguments/value").is_none());
            assert_eq!(
                item.pointer("/arguments/reference/bytes")
                    .and_then(serde_json::Value::as_str),
                Some(original_arguments.len().to_string().as_str())
            );
            assert_eq!(
                item.pointer("/arguments/reference/sha256")
                    .and_then(serde_json::Value::as_str),
                Some(original_argument_sha.as_str())
            );
            assert_eq!(
                item.get("arguments_canonical_sha256")
                    .and_then(serde_json::Value::as_str),
                Some(original_argument_sha.as_str())
            );
            let position = item
                .get("position")
                .and_then(serde_json::Value::as_str)
                .context("tool position missing")?;
            assert_eq!(
                item.pointer("/arguments/reference/field")
                    .and_then(serde_json::Value::as_str),
                Some(format!("tool_arguments:{position}").as_str())
            );
            original_argument_ref = item
                .pointer("/arguments/reference/ref")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or(original_argument_ref);
            tool_positions.push(
                item.get("position")
                    .and_then(serde_json::Value::as_str)
                    .context("position missing")?
                    .to_owned(),
            );
        }
        if tool_page.get("has_more") == Some(&serde_json::Value::Bool(false)) {
            break;
        }
        let after = tool_page
            .get("next_after")
            .and_then(serde_json::Value::as_str)
            .context("call cursor missing")?
            .to_owned();
        tool_page = history::native::load_view_page(
            &app.app,
            "global",
            &generation,
            history::native::ViewPageRequest {
                conversation_id: "native-headers",
                snapshot_id: snapshot,
                view_ref: calls,
                after: Some(after),
                limit: Some(2),
                parts: false,
            },
        )
        .await?;
    }
    assert_eq!(tool_positions, vec!["0", "1", "2"]);
    let original_argument_ref =
        original_argument_ref.context("large arguments lost original physical ref")?;
    let mut argument_cursor = None;
    let mut actual_arguments = String::new();
    loop {
        let argument_page = history::read_content(
            &app.app,
            "global",
            &generation,
            "native-headers",
            &original_argument_ref,
            argument_cursor,
        )
        .await?;
        assert_eq!(
            argument_page
                .get("format")
                .and_then(serde_json::Value::as_str),
            Some("utf8")
        );
        let text = argument_page
            .get("content")
            .and_then(serde_json::Value::as_str)
            .context("argument content missing")?;
        assert!(text.len() <= 64 * 1024);
        actual_arguments.push_str(text);
        if argument_page
            .get("complete")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            break;
        }
        argument_cursor = Some(
            argument_page
                .get("next_cursor")
                .and_then(serde_json::Value::as_str)
                .context("argument cursor missing")?
                .into(),
        );
    }
    assert_eq!(actual_arguments, original_arguments);
    assert_ne!(
        message.get("final_answer_confirmed"),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(message.get("content"), Some(&serde_json::Value::Null));
    assert!(
        history::native::load_view_page(
            &app.app,
            "global",
            &generation,
            history::native::ViewPageRequest {
                conversation_id: "native-headers",
                snapshot_id: snapshot,
                view_ref: calls,
                after: None,
                limit: None,
                parts: true
            }
        )
        .await
        .is_err()
    );
    assert!(
        history::native::load_view_page(
            &app.app,
            "global",
            &generation,
            history::native::ViewPageRequest {
                conversation_id: "other",
                snapshot_id: snapshot,
                view_ref: raw,
                after: None,
                limit: None,
                parts: true
            }
        )
        .await
        .is_err()
    );
    assert!(
        history::read_content(&app.app, "global", &generation, "native-headers", raw, None)
            .await
            .is_err()
    );
    let body = first
        .pointer("/items/0/delta/ref")
        .and_then(serde_json::Value::as_str)
        .context("physical delta ref missing")?;
    let mut cursor = None;
    let mut full = String::new();
    loop {
        let chunk = history::read_content(
            &app.app,
            "global",
            &generation,
            "native-headers",
            body,
            cursor,
        )
        .await?;
        assert_eq!(
            chunk.get("format").and_then(serde_json::Value::as_str),
            Some("utf8")
        );
        full.push_str(
            chunk
                .get("content")
                .and_then(serde_json::Value::as_str)
                .context("delta chunk missing")?,
        );
        if chunk.get("complete") == Some(&serde_json::Value::Bool(true)) {
            break;
        }
        cursor = Some(
            chunk
                .get("next_cursor")
                .and_then(serde_json::Value::as_str)
                .context("body cursor missing")?
                .to_owned(),
        );
    }
    assert_eq!(full, delta);
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn metadata_extension_nodes_children_and_physical_scalars_preserve_pending_scope()
-> anyhow::Result<()> {
    use history::metadata::{MetadataSelector, NodesRequest, PageRequest};
    let root = tempfile::tempdir()?;
    let app = fixture(root.path()).await?;
    let control = app.app.workspace_access().workspace_control_for_scope("global").await?;
    let generation = control.generation();
    let store = control
        .runtime()
        .conversation_store()
        .context("store missing")?;
    let epoch = seed_rows(&store, "metadata-extensions", Vec::new()).await?;
    let large = "元数据原文🙂".repeat(20_000);
    let opaque = r#"{"looks_like_json":true,"integer":18446744073709551616}"#;
    let mut row = echo_agent::memory::project_message(
        "metadata-extensions",
        &Message::user("metadata正文保持独立".into()),
    )?;
    let mut metadata: serde_json::Value = serde_json::from_str(
        row.attachments_json
            .as_deref()
            .context("canonical metadata missing")?,
    )?;
    metadata.as_object_mut().context("metadata object missing")?.insert("metadata_probe".into(),serde_json::json!({"records":(0..24).map(|index|serde_json::json!({"sequence":index,"text":large})).collect::<Vec<_>>(),"opaque":opaque,"original_import_sha":"f".repeat(64),"null":null,"empty_object":{},"empty_array":[],"large":large,"number":u64::MAX,"a/b":{"~x":"精确路径"}}));
    row.attachments_json = Some(serde_json::to_string(&metadata)?);
    store
        .apply_transcript_projection(echo_agent::memory::TranscriptProjectionBatch::prepare(
            "metadata-extensions",
            epoch,
            "metadata-fixture",
            0,
            vec![row],
        )?)
        .await?;
    let page = history::load_page(
        &app.app,
        "global",
        &generation,
        "metadata-extensions",
        None,
        None,
        None,
    )
    .await?;
    assert_eq!(
        page.get("presentation_complete"),
        Some(&serde_json::Value::Bool(false))
    );
    let snapshot = page
        .get("snapshot_id")
        .and_then(serde_json::Value::as_str)
        .context("snapshot missing")?;
    let row = page
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| rows.first())
        .context("message missing")?;
    let id = row
        .get("history_message_id")
        .and_then(serde_json::Value::as_str)
        .context("message id missing")?;
    let root_ref = row
        .pointer("/native_message_info/metadata_extensions/reference/view_ref")
        .and_then(serde_json::Value::as_str)
        .context("extension root missing")?;
    assert_eq!(
        row.pointer("/native_message_info/metadata_extensions/reference/kind")
            .and_then(serde_json::Value::as_str),
        Some("metadata_view")
    );
    let paths = [
        "/metadata_probe/number",
        "/metadata_probe/null",
        "/metadata_probe/empty_object",
        "/metadata_probe/empty_array",
        "/metadata_probe/opaque",
        "/metadata_probe/original_import_sha",
        "/metadata_probe/a~1b/~0x",
        "/metadata_probe/large",
        "/metadata_probe/records",
        "/verified_missing",
    ];
    let nodes = history::metadata::read_nodes(
        &app.app,
        "global",
        &generation,
        NodesRequest {
            conversation_id: "metadata-extensions",
            snapshot_id: snapshot,
            selectors: paths
                .iter()
                .map(|path| MetadataSelector {
                    history_message_id: id.into(),
                    path: (*path).into(),
                })
                .collect(),
        },
    )
    .await?;
    assert_eq!(
        nodes.get("presentation_complete"),
        Some(&serde_json::Value::Bool(false))
    );
    assert_eq!(
        nodes.get("provenance_pending"),
        Some(&serde_json::Value::Bool(true))
    );
    let items = nodes
        .get("items")
        .and_then(serde_json::Value::as_array)
        .context("items missing")?;
    assert_eq!(items.len(), paths.len());
    let find = |path: &str| {
        items
            .iter()
            .find(|item| item.get("path").and_then(serde_json::Value::as_str) == Some(path))
            .ok_or_else(|| anyhow::anyhow!("path missing: {path}"))
    };
    assert_eq!(
        find(paths.first().context("number path")?)?
            .pointer("/node/value/value")
            .and_then(serde_json::Value::as_str),
        Some("18446744073709551615")
    );
    let null = find("/metadata_probe/null")?;
    assert_eq!(
        null.pointer("/node/value/state")
            .and_then(serde_json::Value::as_str),
        Some("loaded")
    );
    assert!(
        null.pointer("/node/value/value")
            .is_some_and(serde_json::Value::is_null)
    );
    for path in [
        "/metadata_probe/empty_object",
        "/metadata_probe/empty_array",
    ] {
        assert_eq!(
            find(path)?
                .pointer("/node/child_count")
                .and_then(serde_json::Value::as_str),
            Some("0")
        );
    }
    assert_eq!(
        find("/metadata_probe/opaque")?
            .pointer("/node/value/value")
            .and_then(serde_json::Value::as_str),
        Some(opaque)
    );
    assert_eq!(
        find("/metadata_probe/original_import_sha")?
            .pointer("/node/value/value")
            .and_then(serde_json::Value::as_str),
        Some("f".repeat(64).as_str())
    );
    assert_eq!(
        find("/metadata_probe/a~1b/~0x")?
            .pointer("/node/value/value")
            .and_then(serde_json::Value::as_str),
        Some("精确路径")
    );
    let missing = find("/verified_missing")?;
    assert!(missing.get("node").is_some_and(serde_json::Value::is_null));
    assert_eq!(
        missing
            .get("missing_scope")
            .and_then(serde_json::Value::as_str),
        Some("metadata_extensions")
    );
    assert!(missing.get("source_kind").is_none());
    let records_ref = find("/metadata_probe/records")?
        .pointer("/node/reference/view_ref")
        .and_then(serde_json::Value::as_str)
        .context("array reference missing")?;
    let mut after = None;
    let mut positions = BTreeSet::new();
    loop {
        let children = history::metadata::read_page(
            &app.app,
            "global",
            &generation,
            PageRequest {
                conversation_id: "metadata-extensions",
                snapshot_id: snapshot,
                view_ref: records_ref,
                after,
                limit: Some(7),
            },
        )
        .await?;
        assert_eq!(
            children.get("presentation_complete"),
            Some(&serde_json::Value::Bool(false))
        );
        for child in children
            .get("items")
            .and_then(serde_json::Value::as_array)
            .context("children missing")?
        {
            assert!(
                positions.insert(
                    child
                        .get("position")
                        .and_then(serde_json::Value::as_str)
                        .context("position missing")?
                        .to_owned()
                )
            );
        }
        if children.get("has_more") == Some(&serde_json::Value::Bool(false)) {
            assert!(
                children
                    .get("next_after")
                    .is_some_and(serde_json::Value::is_null)
            );
            break;
        }
        after = Some(
            children
                .get("next_after")
                .and_then(serde_json::Value::as_str)
                .context("next missing")?
                .to_owned(),
        );
    }
    assert_eq!(positions.len(), 24);
    let body = find("/metadata_probe/large")?
        .pointer("/node/value/reference/ref")
        .and_then(serde_json::Value::as_str)
        .context("metadata physical ref missing")?;
    assert_eq!(
        find("/metadata_probe/large")?
            .pointer("/node/value/state")
            .and_then(serde_json::Value::as_str),
        Some("deferred")
    );
    let mut cursor = None;
    let mut joined = String::new();
    loop {
        let chunk = history::read_content(
            &app.app,
            "global",
            &generation,
            "metadata-extensions",
            body,
            cursor,
        )
        .await?;
        assert_eq!(
            chunk.get("format").and_then(serde_json::Value::as_str),
            Some("utf8")
        );
        assert_eq!(
            chunk.get("field").and_then(serde_json::Value::as_str),
            Some("metadata_text")
        );
        joined.push_str(
            chunk
                .get("content")
                .and_then(serde_json::Value::as_str)
                .context("metadata text missing")?,
        );
        if chunk.get("complete") == Some(&serde_json::Value::Bool(true)) {
            break;
        }
        cursor = Some(
            chunk
                .get("next_cursor")
                .and_then(serde_json::Value::as_str)
                .context("body next missing")?
                .to_owned(),
        );
    }
    assert_eq!(joined, large);
    assert!(
        history::read_content(
            &app.app,
            "global",
            &generation,
            "metadata-extensions",
            root_ref,
            None
        )
        .await
        .is_err()
    );
    assert!(
        history::metadata::read_page(
            &app.app,
            "global",
            &generation,
            PageRequest {
                conversation_id: "metadata-extensions",
                snapshot_id: snapshot,
                view_ref: body,
                after: None,
                limit: None
            }
        )
        .await
        .is_err()
    );
    assert!(
        history::metadata::read_page(
            &app.app,
            "global",
            "other-generation",
            PageRequest {
                conversation_id: "metadata-extensions",
                snapshot_id: snapshot,
                view_ref: root_ref,
                after: None,
                limit: None
            }
        )
        .await
        .is_err()
    );
    assert!(
        history::metadata::read_nodes(
            &app.app,
            "global",
            &generation,
            NodesRequest {
                conversation_id: "other",
                snapshot_id: snapshot,
                selectors: Vec::new()
            }
        )
        .await
        .is_err()
    );
    store
        .delete_managed_conversation(echo_agent::memory::ManagedConversationDelete::prepare(
            "metadata-extensions",
            epoch,
        )?)
        .await?;
    assert!(
        history::metadata::read_page(
            &app.app,
            "global",
            &generation,
            PageRequest {
                conversation_id: "metadata-extensions",
                snapshot_id: snapshot,
                view_ref: root_ref,
                after: None,
                limit: None
            }
        )
        .await
        .is_err()
    );
    drop(store);
    drop(control);
    app.close().await?;
    Ok(())
}
