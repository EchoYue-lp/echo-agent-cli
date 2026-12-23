use super::super::agent_invocation_store::{
    AgentInvocationInput, AgentInvocationOutcome, AgentInvocationStatus, AgentInvocationStore,
    AgentSession, AgentSessionInput,
};
use super::super::{AttendedMode, DomainProfile};
use super::*;
use echo_agent::tools::{Tool, ToolContext};

struct ReceiptSink;
impl crate::chat_driver::ChatSink for ReceiptSink {
    fn on_event(&self, _event: crate::chat_driver::ChatDriverEvent) -> bool {
        true
    }
}

fn context(
    runtime: Arc<TaskRuntimeStore>,
    root: &std::path::Path,
    turn: &str,
) -> Result<ToolContext> {
    let receipt = crate::state::ScopedWorkspaceIoReceipt::global_for_test(root);
    let guards = receipt.invocation().resource_guards();
    let resources = Arc::new(crate::chat_resources::ChatResources {
        notification_source: None,
        execution_scope: crate::workspace::WorkspaceExecutionScope::global(root),
        workspace_io_receipt: Some(receipt),
        pool: None,
        store: Some(runtime),
        sink: Arc::new(ReceiptSink),
        webhook_emitter: None,
        conv_id: Some("parent-conversation".into()),
        root_message_id: "message".into(),
        attachments: Vec::new(),
        cancel: echo_agent::agent::CancellationToken::new(),
        review_integration: None,
        memory_generation: None,
        human_loop_provider: None,
    });
    let execution = format!("execution-{turn}");
    let identity = echo_agent::agent::EventIdentity::new("fresh-receipt-stream", turn)?
        .with_conversation_id("parent-conversation")?
        .with_run_id("owner")?
        .with_message_id("message")?
        .with_execution_id(execution.clone())?;
    let scope = crate::chat_resources::ChatToolExecutionScope::capture(resources, identity)
        .map_err(anyhow::Error::msg)?;
    Ok(ToolContext {
        tool_execution_scope: Some(scope),
        resource_guards: guards,
        conversation_id: Some("parent-conversation".into()),
        run_id: Some("owner".into()),
        turn_id: Some(turn.into()),
        message_id: Some("message".into()),
        execution_id: Some(execution),
        ..Default::default()
    })
}

fn call(
    execution: &str,
    status: AgentInvocationStatus,
    outcome: Option<AgentInvocationOutcome>,
) -> AgentInvocationInput {
    AgentInvocationInput {
        execution_id: execution.into(),
        session_id: "session".into(),
        parent_run_id: "owner".into(),
        parent_execution_id: Some(format!("parent-{execution}")),
        turn_id: format!("turn-{execution}"),
        status,
        outcome,
        result: None,
    }
}

#[tokio::test]
async fn fresh_receipt_after_cold_reopen_uses_persisted_database_generation_without_rewriting_session()
-> Result<()> {
    const GENERATION: &str = "persistent-database-product-generation";
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("state.sqlite");
    let original_session: AgentSession;
    {
        let database = SqliteDatabase::open_workspace_core(&path, GENERATION, "global")?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "global",
        )?);
        runtime.create_run(
            "owner",
            "global",
            "parent-conversation",
            "message",
            DomainProfile::General,
            "ordinary resumed work",
            "chat",
            AttendedMode::Attended,
        )?;
        let context = context(runtime.clone(), directory.path(), "first-turn")?;
        let mut parameters = echo_agent::tools::ToolParameters::new();
        parameters.insert("todo_id".into(), serde_json::json!("item"));
        parameters.insert("content".into(), serde_json::json!("durable work progress"));
        parameters.insert("status".into(), serde_json::json!("pending"));
        parameters.insert("expected_revision".into(), serde_json::json!("0"));
        let result = WorkTodoUpdateTool::from_invocation()
            .execute_with_context(parameters, &context)
            .await?;
        ensure!(
            result.success,
            "ordinary todo creation through original host scope failed"
        );
        let store = AgentInvocationStore::bind(runtime, "owner", GENERATION)?;
        original_session = store.register_session(AgentSessionInput {
            session_id: "session".into(),
            agent_id: "agent".into(),
            agent_role: "researcher".into(),
            conversation_id: "child-conversation".into(),
        })?;
        store.record_call(call("first", AgentInvocationStatus::Accepted, None), 0)?;
        store.record_call(call("first", AgentInvocationStatus::Running, None), 1)?;
        store.record_call(
            call(
                "first",
                AgentInvocationStatus::Settled,
                Some(AgentInvocationOutcome::Failed),
            ),
            2,
        )?;
    }
    let database = SqliteDatabase::open_workspace_core(&path, GENERATION, "global")?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "global",
    )?);
    let fresh_receipt = crate::state::ScopedWorkspaceIoReceipt::global_for_test(directory.path());
    assert_ne!(
        fresh_receipt.host_generation(),
        database.product_data_generation()
    );
    assert!(
        WorkArrangementStore::bind(runtime.clone(), "owner", fresh_receipt.host_generation())
            .is_err()
    );
    let fresh_context = context(runtime.clone(), directory.path(), "cold-new-turn")?;
    let result = WorkTodoListTool::from_invocation()
        .execute_with_context(Default::default(), &fresh_context)
        .await?;
    ensure!(
        result.success,
        "cold current Todo read through fresh host receipt failed"
    );
    let todo = WorkArrangementStore::bind(runtime.clone(), "owner", GENERATION)?
        .get("item")?
        .ok_or_else(|| anyhow::anyhow!("cold Todo missing"))?;
    assert_eq!(todo.owner.scope_generation, GENERATION);
    let store = AgentInvocationStore::locate_session(runtime, "session", GENERATION)?
        .ok_or_else(|| anyhow::anyhow!("cold settled session missing"))?;
    assert_eq!(store.session("session")?, Some(original_session));
    let continued =
        store.record_call(call("after-cold", AgentInvocationStatus::Accepted, None), 0)?;
    assert_eq!(continued.owner.scope_generation, GENERATION);
    assert_eq!(continued.owner.product_data_generation, GENERATION);
    Ok(())
}
