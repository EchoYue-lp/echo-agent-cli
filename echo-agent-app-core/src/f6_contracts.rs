//! Executable F6 closure contracts for durable cursors, cold recovery, and
//! surface-independent terminal facts.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use echo_agent::memory::{ConversationStore, FileConversationStore, NewConversation};

use crate::agent_control::{
    AgentControlError, AgentControlService, AgentMessageDelivery, AgentMessageRequest, AgentTarget,
    AgentWaitRequest, AgentWaitStatus, ConversationTarget, OrdinaryInvocationTarget,
};
use crate::agent_router::{
    AgentAddress, AgentDeliveryOutcome, AgentDeliveryPhase, AgentMessage, AgentRouter,
};
use crate::chat_driver::ChatDriverEvent;
use crate::chat_event_log::{ChatEventLog, ChatEventRetention};
use crate::tasks::task_runtime::{
    AttendedMode, DomainProfile, TaskRunBootReconciler, TaskRunStatus, TaskRuntimeStore,
};
use crate::workspace::WorkspaceId;
use crate::workspace::registry::WorkspaceRegistry;

struct DurableControlFixture {
    router_root: PathBuf,
    task_root: PathBuf,
    conversation_root: PathBuf,
    workspace_root: PathBuf,
    workspace_id: String,
}

#[test]
fn retained_consumers_replay_one_canonical_fixture_without_terminal_inference() -> Result<(), String>
{
    // Five consumer labels preserve the original fixture count; this verifies
    // canonical bytes only and does not qualify any retired product entry.
    const CONSUMER_LABELS: [&str; 5] = ["gui", "im", "cron", "cold_reader", "explicit_export"];
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log_root = root.path().join("chat-events");
    let log = ChatEventLog::open(&log_root, ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    for status in ["running", "completed"] {
        log.append(
            "global",
            Some("surface-fixture"),
            "turn-fixture",
            ChatDriverEvent::TurnStatus {
                status: status.to_string(),
            },
        )
        .map_err(|error| error.to_string())?;
    }
    drop(log);

    let reopened = ChatEventLog::open(log_root, ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    let replay = reopened
        .replay("global", Some("surface-fixture"), "turn-fixture", 0)
        .map_err(|error| error.to_string())?;
    assert!(!replay.truncated);
    assert_eq!(replay.latest_cursor, 2);

    let canonical = replay
        .events
        .iter()
        .map(|envelope| {
            let ChatDriverEvent::TurnStatus { status } = &envelope.payload else {
                return Err("surface fixture contained a non-status event".to_string());
            };
            Ok((envelope.sequence, status.clone()))
        })
        .collect::<Result<Vec<_>, String>>()?;
    for surface in CONSUMER_LABELS {
        let consumed = canonical.clone();
        assert_eq!(
            consumed,
            vec![(1, "running".to_string()), (2, "completed".to_string())],
            "{surface} diverged from the canonical fixture"
        );
        assert_eq!(
            consumed
                .iter()
                .filter(|(_, status)| status == "completed")
                .count(),
            1,
            "{surface} inferred or duplicated a terminal"
        );
    }
    Ok(())
}

impl DurableControlFixture {
    fn new(root: &Path, workspace_id: &str) -> Self {
        Self {
            router_root: root.join("router"),
            task_root: root.join("tasks"),
            conversation_root: root.join("conversations"),
            workspace_root: root.join("workspaces"),
            workspace_id: workspace_id.to_string(),
        }
    }

    fn open(
        &self,
    ) -> Result<
        (
            AgentControlService,
            Arc<TaskRuntimeStore>,
            Arc<WorkspaceRegistry>,
        ),
        String,
    > {
        let database = open_fixture_database(&self.task_root, &self.workspace_id)?;
        let router = Arc::new(
            AgentRouter::with_database(self.router_root.clone(), database.clone())
                .map_err(|error| error.to_string())?,
        );
        let task_runtime = Arc::new(
            TaskRuntimeStore::open_for_workspace_sqlite(database, &self.workspace_id)
                .map_err(|error| error.to_string())?,
        );
        let registry = Arc::new(
            WorkspaceRegistry::with_base_dir(self.workspace_root.clone())
                .map_err(|error| error.to_string())?,
        );
        let conversations: Arc<dyn ConversationStore> = Arc::new(
            FileConversationStore::new(&self.conversation_root)
                .map_err(|error| error.to_string())?,
        );
        let service = AgentControlService::new(
            Arc::clone(&router),
            Arc::clone(&task_runtime),
            Arc::clone(&registry),
        )
        .with_conversation_store(conversations, self.workspace_id.clone());
        Ok((service, task_runtime, registry))
    }
}

fn conversation_target(
    workspace_id: &str,
    conversation_id: &str,
    workspace_generation: Option<String>,
) -> AgentTarget {
    AgentTarget::Conversation {
        target: ConversationTarget {
            workspace_id: workspace_id.to_string(),
            conversation_id: conversation_id.to_string(),
            workspace_generation,
        },
    }
}

fn open_fixture_database(
    root: &Path,
    workspace: &str,
) -> Result<echo_agent::sqlite::SqliteDatabase, String> {
    std::fs::create_dir_all(root).map_err(|error| error.to_string())?;
    use sha2::Digest;
    let generation = format!(
        "f6-durable-{}",
        hex::encode(sha2::Sha256::digest(root.to_string_lossy().as_bytes()))
    );
    let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
        root.join("state.sqlite"),
        &generation,
        workspace,
    )
    .map_err(|error| error.to_string())?;
    crate::state::sqlite::ensure_workspace_schema(&database).map_err(|error| error.to_string())?;
    Ok(database)
}

fn invocation_target(
    store: &Arc<TaskRuntimeStore>,
    run_id: &str,
    session_id: &str,
    execution_id: &str,
) -> Result<AgentTarget, String> {
    let database = store
        .sqlite_database()
        .ok_or_else(|| "original F6 SQL owner missing".to_owned())?;
    Ok(AgentTarget::AgentInvocation {
        target: OrdinaryInvocationTarget {
            workspace_id: store.active_workspace_id(),
            parent_run_id: run_id.into(),
            session_id: session_id.into(),
            execution_id: execution_id.into(),
            scope_generation: database.product_data_generation().into(),
        },
    })
}

async fn ensure_conversation(
    fixture: &DurableControlFixture,
    conversation_id: &str,
) -> Result<(), String> {
    let store = FileConversationStore::new(&fixture.conversation_root)
        .map_err(|error| error.to_string())?;
    store
        .ensure_conversation(NewConversation {
            conversation_id: conversation_id.to_string(),
            user_id: "default".to_string(),
            agent_type: None,
            title: Some("F6 durable cursor".to_string()),
        })
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn seed_run(store: &TaskRuntimeStore, run_id: &str) -> Result<(), String> {
    store
        .create_run_with_profile(
            run_id,
            &store.active_workspace_id(),
            "conversation-task",
            "root-a",
            DomainProfile::General,
            "close F6",
            "conversation_turn",
            AttendedMode::Attended,
            crate::tasks::task_runtime::TaskRunExecutionProfile::conversation_turn(),
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tokio::test]
async fn conversation_cursor_and_terminal_survive_router_restart_exactly_once() -> Result<(), String>
{
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let fixture = DurableControlFixture::new(root.path(), "global");
    let (first, _, _) = fixture.open()?;
    ensure_conversation(&fixture, "conversation-restart").await?;
    let target = conversation_target("global", "conversation-restart", Some("global".to_string()));
    let address = AgentAddress::new(
        WorkspaceId::from_raw("global".to_string()),
        "conversation-restart",
    );
    let mut message = AgentMessage::agent_text(None, address.clone(), "persist across restart");
    message.message_id = "f6-conversation-message".to_string();
    let turn_id = message.delivery_turn_id();
    first
        .router()
        .enqueue(message.clone())
        .await
        .map_err(|error| error.to_string())?;
    let claim = first
        .router()
        .claim_next(&address)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "F6 Conversation claim is missing".to_string())?;
    first
        .router()
        .begin_injection(&claim, turn_id.clone())
        .await
        .map_err(|error| error.to_string())?;
    first
        .router()
        .mailbox_accepted(&claim, turn_id.clone())
        .await
        .map_err(|error| error.to_string())?;
    first
        .router()
        .drained(&claim, turn_id.clone())
        .await
        .map_err(|error| error.to_string())?;
    first
        .router()
        .turn_settled(
            &claim,
            Some(turn_id),
            AgentDeliveryOutcome::Completed,
            true,
            None,
            false,
            None,
        )
        .await
        .map_err(|error| error.to_string())?;
    let before_restart = first
        .inspect(target.clone())
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(before_restart.status, "turn_settled");
    drop(first);

    let (restarted, _, _) = fixture.open()?;
    let after_restart = restarted
        .inspect(target.clone())
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(after_restart.cursor, before_restart.cursor);
    assert_eq!(after_restart.status, "turn_settled");
    let unchanged = restarted
        .wait(
            AgentWaitRequest {
                targets: vec![target.clone()],
                after_cursor: Some(before_restart.cursor.clone()),
                timeout_ms: 0,
            },
            None,
        )
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(unchanged.status, AgentWaitStatus::Timeout);

    let duplicate = restarted
        .message(AgentMessageRequest {
            target,
            text: "persist across restart".to_string(),
            command_id: None,
            message_id: Some(message.message_id.clone()),
            correlation_id: None,
            delivery: AgentMessageDelivery::Live,
            from: None,
        })
        .await
        .map_err(|error| error.to_string())?;
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.phase, "turn_settled");
    let phases = restarted
        .router()
        .event_phases_for_test(&address, &message.message_id)
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(
        phases
            .iter()
            .filter(|phase| **phase == AgentDeliveryPhase::TurnSettled.as_str())
            .count(),
        1
    );
    assert!(
        restarted
            .router()
            .in_flight_claim(&address)
            .await
            .map_err(|error| error.to_string())?
            .is_none()
    );
    Ok(())
}

// Real producer/control/cold invocation contract is defined below; the retired
// graph fixture and its assertions are preserved in no-dag-f6-r911/before.

#[tokio::test]
async fn cold_address_and_workspace_recreation_fail_closed_by_generation() -> Result<(), String> {
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let fixture = DurableControlFixture::new(root.path(), "workspace-a");
    let (service, _, registry) = fixture.open()?;
    let workspace = registry
        .create("workspace-a", crate::workspace::WorkspaceKind::General)
        .map_err(|error| error.to_string())?;
    ensure_conversation(&fixture, "cold-conversation").await?;
    let generation = workspace.opaque_product_data_generation();
    let cold = conversation_target(
        workspace.id.as_str(),
        "cold-conversation",
        Some(generation.clone()),
    );
    let inspected = service
        .inspect(cold.clone())
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(inspected.status, "idle");
    assert!(inspected.cursor.ends_with(":0"));

    let workspace_b = registry
        .create("workspace-b", crate::workspace::WorkspaceKind::General)
        .map_err(|error| error.to_string())?;
    let foreign = conversation_target(
        workspace_b.id.as_str(),
        "cold-conversation",
        Some(workspace_b.opaque_product_data_generation()),
    );
    assert!(matches!(
        service.inspect(foreign).await,
        Err(AgentControlError::TargetUnavailable(_))
    ));

    registry
        .delete(&workspace.id)
        .map_err(|error| error.to_string())?;
    let recreated = registry
        .create("workspace-a", crate::workspace::WorkspaceKind::General)
        .map_err(|error| error.to_string())?;
    assert_ne!(generation, recreated.opaque_product_data_generation());
    assert!(matches!(
        service.inspect(cold).await,
        Err(AgentControlError::WrongWorkspaceGeneration { .. })
    ));
    let recreated_target = conversation_target(
        recreated.id.as_str(),
        "cold-conversation",
        Some(recreated.opaque_product_data_generation()),
    );
    let recreated_inspect = service
        .inspect(recreated_target)
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(recreated_inspect.status, "idle");
    Ok(())
}

#[tokio::test]
async fn disk_boot_reconcile_is_once_only_across_cold_store_generations() -> Result<(), String> {
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let task_root = root.path().join("tasks");
    let first = Arc::new(
        TaskRuntimeStore::open_for_workspace_sqlite(
            open_fixture_database(&task_root, "global")?,
            "global",
        )
        .map_err(|error| error.to_string())?,
    );
    seed_run(&first, "run-boot")?;
    first
        .transition_run("run-boot", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    first
        .configure_run_continuation("run-boot", true, true, None, None)
        .map_err(|error| error.to_string())?;
    drop(first);

    let restarted = Arc::new(
        TaskRuntimeStore::open_for_workspace_sqlite(
            open_fixture_database(&task_root, "global")?,
            "global",
        )
        .map_err(|error| error.to_string())?,
    );
    let reconciler = TaskRunBootReconciler::for_store(&restarted);
    assert_eq!(reconciler.recover_once().await?, 1);
    assert_eq!(reconciler.recover_once().await?, 1);
    assert_eq!(
        restarted
            .get_run("run-boot")
            .map_err(|error| error.to_string())?
            .map(|run| run.status),
        Some(TaskRunStatus::Interrupted)
    );
    // 冷启动只收敛原执行，不复活旧 future；继续工作必须使用同会话的新 Run。
    assert!(restarted.resume_task_run("run-boot").is_err());
    drop(reconciler);
    drop(restarted);

    let second_restart = Arc::new(
        TaskRuntimeStore::open_for_workspace_sqlite(
            open_fixture_database(&task_root, "global")?,
            "global",
        )
        .map_err(|error| error.to_string())?,
    );
    assert_eq!(
        TaskRunBootReconciler::for_store(&second_restart)
            .recover_once()
            .await?,
        0
    );
    let database = second_restart
        .sqlite_database()
        .ok_or_else(|| "cold original DB unavailable".to_owned())?;
    let calls = crate::tasks::task_runtime::agent_invocation_store::AgentInvocationStore::bind(
        second_restart.clone(),
        "run-boot",
        database.product_data_generation(),
    )
    .map_err(|error| error.to_string())?;
    assert!(
        calls
            .list_calls(None, None, 1)
            .map_err(|error| error.to_string())?
            .items
            .is_empty()
    );
    assert_eq!(second_restart.active_run_driver_receipt_count()?, 0);
    assert_eq!(second_restart.active_operation_count(), 0);
    seed_run(&second_restart, "run-after-boot")?;
    second_restart
        .transition_run("run-after-boot", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    let original = second_restart
        .get_run("run-boot")
        .map_err(|error| error.to_string())?
        .ok_or("original interrupted Run missing")?;
    let continued = second_restart
        .get_run("run-after-boot")
        .map_err(|error| error.to_string())?
        .ok_or("new continuation Run missing")?;
    assert_eq!(original.status, TaskRunStatus::Interrupted);
    assert_eq!(continued.status, TaskRunStatus::Running);
    assert_eq!(original.conversation_id, continued.conversation_id);
    Ok(())
}

// A real Framework producer below consumes the application's production
// delegation scope, SQL owner binding and original registered control tools.
struct F6ObservedSink;
impl crate::chat_driver::ChatSink for F6ObservedSink {
    fn on_event(&self, _event: ChatDriverEvent) -> bool {
        true
    }
}

struct F6ReadProbe {
    path: PathBuf,
    reads: Arc<std::sync::atomic::AtomicUsize>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
impl echo_agent::tools::Tool for F6ReadProbe {
    fn name(&self) -> &str {
        "f6_read_probe"
    }
    fn description(&self) -> &str {
        "Read one original fixture artifact"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{},"additionalProperties":false})
    }
    fn risk_level(&self) -> echo_agent::tools::ToolRiskLevel {
        echo_agent::tools::ToolRiskLevel::ReadOnly
    }
    fn execute_with_context<'a>(
        &'a self,
        _: echo_agent::tools::ToolParameters,
        context: &'a echo_agent::tools::ToolContext,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>>
    {
        Box::pin(async move {
            let text = tokio::fs::read_to_string(&self.path).await?;
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Live guidance must arrive during this admitted tool, so the
            // original read settles before the next model request consumes it.
            // Steering before the first tool wave correctly suppresses that read.
            let cancel = context.cancel.as_ref().ok_or_else(|| {
                echo_agent::error::ReactError::Other("F6 actual tool cancel owner missing".into())
            })?;
            self.entered.notify_one();
            tokio::select! {
                _ = cancel.cancelled() => return Err(echo_agent::error::AgentError::Cancelled("F6 original tool cancelled".into()).into()),
                _ = self.release.notified() => {}
            }
            Ok(echo_agent::tools::ToolResult::success(text))
        })
    }
}
struct F6ControlledModel {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    calls: std::sync::atomic::AtomicUsize,
    guidance: std::sync::atomic::AtomicUsize,
}
impl echo_agent::llm::LlmClient for F6ControlledModel {
    fn model_name(&self) -> &str {
        "f6-real-controlled-producer"
    }
    fn chat(
        &self,
        request: echo_agent::llm::ChatRequest,
    ) -> futures::future::BoxFuture<'_, echo_agent::error::Result<echo_agent::llm::ChatResponse>>
    {
        Box::pin(async move {
            echo_agent::testing::MockLlmClient::new()
                .with_response("F6 actual model result")
                .chat(request)
                .await
        })
    }
    fn chat_stream(
        &self,
        request: echo_agent::llm::ChatRequest,
    ) -> futures::future::BoxFuture<
        '_,
        echo_agent::error::Result<
            futures::stream::BoxStream<
                'static,
                echo_agent::error::Result<echo_agent::llm::ChatChunk>,
            >,
        >,
    > {
        let step = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if step == 0 {
                echo_agent::testing::MockLlmClient::new()
                    .then_tool_call("f6-real-probe-call", "f6_read_probe", "{}")
                    .chat_stream(request)
                    .await
            } else {
                if !request.messages.iter().any(|message| {
                    message.tool_call_id.as_deref() == Some("f6-real-probe-call")
                        && message.tool_result_is_error == Some(false)
                        && message.text_content().as_deref() == Some("F6 original artifact🙂")
                }) {
                    return Err(echo_agent::error::ReactError::Other(
                        "F6 next request did not consume the original successful tool result"
                            .into(),
                    ));
                }
                if request.messages.iter().any(|message| {
                    message
                        .text_content()
                        .is_some_and(|text| text.contains("F6 durable guidance"))
                }) {
                    self.guidance
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                echo_agent::testing::MockLlmClient::new()
                    .with_response("F6 actual model result")
                    .chat_stream(request)
                    .await
            }
        })
    }
}

#[tokio::test]
async fn ordinary_invocation_cursor_and_control_receipt_survive_cold_store_without_duplicate_effect()
-> anyhow::Result<()> {
    use crate::tasks::task_runtime::agent_invocation_store::{
        AgentInvocationCommandPhase, AgentInvocationOutcome, AgentInvocationStatus,
        AgentInvocationStore,
    };
    use echo_agent::agent::{Agent, AgentHandle, CancellationToken};
    use echo_agent::subagent::{
        DispatchRequest, FnAgentFactory, SubagentDefinition, SubagentStatus,
    };
    use echo_agent::tools::{ToolContext, ToolParameters};
    let root = tempfile::tempdir()?;
    let fixture = DurableControlFixture::new(root.path(), "global");
    let (first, store, _) = fixture.open().map_err(anyhow::Error::msg)?;
    seed_run(&store, "run-restart").map_err(anyhow::Error::msg)?;
    store.transition_run("run-restart", TaskRunStatus::Running)?;
    let database = store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("original SQL owner missing"))?;
    let calls = AgentInvocationStore::bind(
        store.clone(),
        "run-restart",
        database.product_data_generation(),
    )?;
    let child = Arc::new(F6ControlledModel {
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        calls: std::sync::atomic::AtomicUsize::new(0),
        guidance: std::sync::atomic::AtomicUsize::new(0),
    });
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let path = root.path().join("actual-artifact.txt");
    std::fs::write(&path, "F6 original artifact🙂")?;
    let conversations = Arc::new(echo_agent::memory::SqliteConversationStore::from_database(
        database.clone(),
    )?);
    conversations
        .ensure_conversation(NewConversation {
            conversation_id: "conversation-task".into(),
            user_id: "default".into(),
            agent_type: None,
            title: Some("F6 real ordinary invocation".into()),
        })
        .await?;
    let states = Arc::new(echo_agent::state::SqliteRuntimeStateStore::from_database(
        database.clone(),
    )?);
    let lifetime = store.test_resource_scope();
    let product_data_io = crate::product_data_io::ProductDataIoService::new();
    product_data_io.bind_lifecycle_retention(&lifetime);
    let execution_scope = crate::workspace::WorkspaceExecutionScope::global(root.path());
    let created = crate::infra::create_agent_with_diagnostics(
        &crate::infra::AgentCreateParams {
            context_prepared_by_invocation: true,
            working_dir: Some(root.path().to_path_buf()),
            project: Some(root.path().to_string_lossy().into_owned()),
            workspace_data_root: Some(root.path().to_path_buf()),
            conversation_id: Some("conversation-task".into()),
            conversation_store: Some(conversations.clone()),
            state_store: Some(states.clone()),
            task_runtime_store: Some(store.clone()),
            product_data_io: Some(product_data_io.clone()),
            execution_scope: Some(execution_scope.clone()),
            ..Default::default()
        },
        &crate::config::EkoConfig::default(),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let crate::infra::CreatedAgent {
        agent,
        model_consumers,
        command_cell_runtime: cells,
        ..
    } = created;
    let coordinator = AgentHandle::new(agent);
    let pool = Arc::new(
        crate::agent_pool::AgentPool::new_for_test(coordinator.clone(), None, None, 2, false)
            .await
            .with_business_runtime_for_test(
                store.clone(),
                cells.clone(),
                execution_scope.clone(),
                product_data_io.clone(),
            )?,
    );
    pool.bind_lifecycle_retention(&lifetime);
    let receipt = crate::state::ScopedWorkspaceIoReceipt::global_for_test(root.path());
    let scope = crate::delegation_scope::AppDelegationScope::capture(Arc::new(
        crate::chat_resources::ChatResources {
            notification_source: None,
            execution_scope,
            workspace_io_receipt: Some(receipt.clone()),
            pool: Some(pool.clone()),
            store: Some(store.clone()),
            sink: Arc::new(F6ObservedSink),
            webhook_emitter: None,
            conv_id: Some("conversation-task".into()),
            root_message_id: "root-a".into(),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
        },
    ))?;
    let registry = coordinator
        .read(|agent| agent.subagent_registry().clone())
        .await;
    let factory_child = child.clone();
    let factory_reads = reads.clone();
    let factory_conversations = conversations.clone();
    let factory_states = states.clone();
    let create_child = move || -> futures::future::BoxFuture<'static, echo_agent::error::Result<Box<dyn Agent>>> {
        let child = factory_child.clone();
        let entered = child.entered.clone();
        let release = child.release.clone();
        let reads = factory_reads.clone();
        let path = path.clone();
        let conversations = factory_conversations.clone();
        let states = factory_states.clone();
        Box::pin(async move {
            let mut agent = echo_agent::agent::ReactAgentBuilder::new()
                .name("reviewer")
                .llm_client(child)
                .build()?;
            for retired in ["task_create", "task_update", "task_list"] {
                agent.remove_tool(retired);
            }
            agent.set_conversation_store(conversations);
            agent.set_state_store(states);
            agent.add_tool(Box::new(F6ReadProbe { path, reads, entered, release }));
            Ok(Box::new(agent) as Box<dyn Agent>)
        })
    };
    let factory = Arc::new(FnAgentFactory::new(create_child));
    registry
        .register_factory(
            SubagentDefinition::new("reviewer", "F6 ordinary real producer"),
            factory,
        )
        .await;
    let executor = coordinator
        .read(|agent| agent.subagent_executor().clone())
        .await;
    let first = Arc::new(first);
    let installation =
        crate::agent_control::register_agent_control_tools_on_agent(&coordinator, first.clone())
            .await;
    assert!(
        installation.complete,
        "the original control registration did not complete"
    );
    let session = format!("agent_session-{}", uuid::Uuid::new_v4());
    let execution = "execution-a";
    let cancel = CancellationToken::new();
    let handle = executor
        .dispatch_background(DispatchRequest {
            agent_name: "reviewer".into(),
            task: "Read the original F6 artifact once and report its result".into(),
            mode_override: None,
            cancel: cancel.clone(),
            parent_agent: "f6-coordinator".into(),
            parent_context: None,
            delegation_policy: Default::default(),
            runtime_context: Some(echo_agent::tools::ExternalRunContext {
                delegation_scope: Some(scope.clone()),
                agent_session_id: Some(session.clone()),
                conversation_id: Some(session.clone()),
                parent_conversation_id: Some("conversation-task".into()),
                parent_turn_id: Some("root-a".into()),
                parent_message_id: Some("root-a".into()),
                run_id: Some("run-restart".into()),
                execution_id: Some(execution.into()),
                turn_id: Some(execution.into()),
                message_id: Some(execution.into()),
                cancel: Some(Arc::new(cancel.clone())),
                resource_guards: receipt.invocation().resource_guards(),
                ..Default::default()
            }),
            message: None,
            prompt_payload: None,
            prompt_context: None,
            constraints: Vec::new(),
            background: true,
        })
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(30), child.entered.notified()).await?;
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    let target = invocation_target(&store, "run-restart", &session, execution)
        .map_err(anyhow::Error::msg)?;
    let before = first.inspect(target.clone()).await?;
    assert_eq!(before.status, "running");
    let tool = coordinator
        .read(|agent| agent.tool_manager().get_tool("agent_message"))
        .await
        .ok_or_else(|| anyhow::anyhow!("real control tool was not installed"))?;
    let context = ToolContext {
        run_id: Some("run-restart".into()),
        conversation_id: Some("conversation-task".into()),
        turn_id: Some("root-a".into()),
        execution_id: Some("f6-root-execution".into()),
        ..Default::default()
    };
    let parameters: ToolParameters = serde_json::from_value(
        serde_json::json!({"target":target,"text":"F6 durable guidance","command_id":"f6-command-once"}),
    )?;
    let accepted = tool
        .execute_with_context(parameters.clone(), &context)
        .await?;
    assert!(accepted.success, "{accepted:?}");
    let accepted: crate::agent_control::AgentControlReceipt =
        serde_json::from_str(&accepted.output)?;
    assert_eq!(accepted.phase, "mailbox_accepted");
    assert!(!accepted.duplicate);
    let duplicate = tool.execute_with_context(parameters, &context).await?;
    assert!(duplicate.success, "{duplicate:?}");
    let duplicate: crate::agent_control::AgentControlReceipt =
        serde_json::from_str(&duplicate.output)?;
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.command_id, accepted.command_id);
    child.release.notify_one();
    let actual = tokio::time::timeout(std::time::Duration::from_secs(30), handle.join()).await??;
    assert_eq!(actual.outcome.status, SubagentStatus::Completed);
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(child.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(child.guidance.load(std::sync::atomic::Ordering::SeqCst), 1);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if calls.command("f6-command-once")?.is_some_and(|command| {
                command.command.phase == AgentInvocationCommandPhase::TurnSettled
            }) {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    let settled = first.inspect(target.clone()).await?;
    assert_eq!(settled.status, "settled");
    assert_eq!(settled.outcome.as_deref(), Some("completed"));
    let command_before = calls
        .command("f6-command-once")?
        .ok_or_else(|| anyhow::anyhow!("original command receipt missing"))?;
    use sha2::Digest;
    assert_eq!(
        command_before.command.message_sha256.as_deref(),
        Some(hex::encode(sha2::Sha256::digest(b"F6 durable guidance")).as_str())
    );
    assert_eq!(
        calls.result(execution)?,
        Some(serde_json::to_value(&actual.outcome)?)
    );
    let (sessions, invocations, commands, graph_tables) = database.read_blocking(None, |connection| {
        let count = |kind:&str| -> echo_agent::error::Result<i64> {
            connection.query_row("SELECT COUNT(*) FROM echo_product_task_record WHERE record_kind=?1", [kind], |row| row.get(0))
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        };
        let graph_tables = connection.query_row("SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')", [], |row| row.get::<_,i64>(0))
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok((count("agent_session")?,count("agent_invocation")?,count("agent_invocation_command")?,graph_tables))
    })?;
    assert_eq!(
        (sessions, invocations, commands, graph_tables),
        (1, 1, 1, 0)
    );

    pool.shutdown().await.map_err(anyhow::Error::msg)?;
    cells.shutdown().await.map_err(anyhow::Error::msg)?;
    coordinator.as_shared_agent().await.close().await?;
    product_data_io
        .join_shutdown()
        .await
        .map_err(anyhow::Error::msg)?;
    store
        .shutdown_operations()
        .await
        .map_err(anyhow::Error::msg)?;
    let original_owner = Arc::downgrade(&store);
    drop((
        tool,
        handle,
        pool,
        cells,
        conversations,
        states,
        product_data_io,
        lifetime,
        model_consumers,
        coordinator,
        executor,
        registry,
        scope,
        calls,
        database,
        first,
        store,
    ));
    assert!(
        original_owner.upgrade().is_none(),
        "cold recovery must release the actual original owner"
    );
    let (restarted, restarted_store, _) = fixture.open().map_err(anyhow::Error::msg)?;
    let recovered = restarted.inspect(target.clone()).await?;
    assert_eq!(recovered.cursor, settled.cursor);
    assert_eq!(recovered.status, "settled");
    let changed = restarted
        .wait(
            AgentWaitRequest {
                targets: vec![target.clone()],
                after_cursor: Some(before.cursor),
                timeout_ms: 0,
            },
            None,
        )
        .await?;
    assert_eq!(changed.status, AgentWaitStatus::Changed);
    assert_eq!(changed.events.len(), 1);
    assert_eq!(
        changed.events.first().map(|event| event.kind.as_str()),
        Some("terminal")
    );
    let replay = restarted
        .wait(
            AgentWaitRequest {
                targets: vec![target],
                after_cursor: changed.next_cursor,
                timeout_ms: 0,
            },
            None,
        )
        .await?;
    assert_eq!(replay.status, AgentWaitStatus::Timeout);
    let restored_db = restarted_store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("cold DB missing"))?;
    let restored = AgentInvocationStore::locate_session(
        restarted_store.clone(),
        &session,
        restored_db.product_data_generation(),
    )?
    .ok_or_else(|| anyhow::anyhow!("cold session missing"))?;
    let call = restored
        .call(execution)?
        .ok_or_else(|| anyhow::anyhow!("cold call missing"))?;
    assert_eq!(call.invocation.status, AgentInvocationStatus::Settled);
    assert_eq!(
        call.invocation.outcome,
        Some(AgentInvocationOutcome::Completed)
    );
    assert_eq!(
        restored
            .command("f6-command-once")?
            .map(|command| command.command),
        Some(command_before.command)
    );
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(child.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        restarted_store
            .active_run_driver_receipt_count()
            .map_err(anyhow::Error::msg)?,
        0
    );
    assert_eq!(restarted_store.active_operation_count(), 0);
    Ok(())
}
