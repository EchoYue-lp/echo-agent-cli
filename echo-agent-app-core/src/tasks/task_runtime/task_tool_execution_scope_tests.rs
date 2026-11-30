//! Public-driver model consumption, using the real application factory and a
//! private SQL root. `AgentPool::new_for_test` supplies only the pool container
//! and controlled transport seam; its business owners are admitted through the
//! same binding contract as the production bootstrap and workspace constructor.
//! No caller installs ChatResources in a task-local or invokes do_* directly.

use super::*;
use crate::agent_handle::AgentHandle;
use crate::agent_pool::AgentPool;
use crate::chat_driver::{ChatDriverEvent, ChatSink};
use crate::chat_resources::ChatResources;
use crate::state::workspace_transition_tests as production_scenario;
use crate::tasks::task_runtime::work_arrangement::WorkArrangementStore;
use crate::tasks::task_runtime::{TaskRunStatus, TaskRuntimeStore};
use echo_agent::agent::{AgentEvent, CancellationToken};
use echo_agent::llm::{ChatChunk, ChatRequest, ChatResponse, LlmClient};
use echo_agent::memory::{ConversationStore, SqliteConversationStore};
use echo_agent::sqlite::SqliteDatabase;
use echo_agent::testing::MockLlmClient;
use futures::{future::BoxFuture, stream::BoxStream};
use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

async fn ordinary_production_scenario(
    selector: &'static str,
    scenario: futures::future::LocalBoxFuture<'_, anyhow::Result<()>>,
) -> anyhow::Result<()> {
    production_scenario::isolated_extension_scenario(
        selector,
        Box::pin(async move { scenario.await.map_err(|error| error.to_string()) }),
    )
    .await
    .map_err(anyhow::Error::msg)
}

#[derive(Default)]
struct Observed {
    results: Mutex<Vec<(String, ToolResult)>>,
}
impl ChatSink for Observed {
    fn on_event(&self, event: ChatDriverEvent) -> bool {
        if let ChatDriverEvent::Agent(envelope) = event
            && let AgentEvent::ToolResult { name, result, .. } = envelope.payload
        {
            self.results
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((name, result));
        }
        true
    }
}
impl Observed {
    fn require_success(&self, name: &str) -> anyhow::Result<ToolResult> {
        let results = self
            .results
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let result = results
            .iter()
            .rev()
            .find(|(actual, _)| actual == name)
            .ok_or_else(|| anyhow::anyhow!("missing model tool result: {name}"))?
            .1
            .clone();
        anyhow::ensure!(
            result.success,
            "{name} returned an unsuccessful ToolResult: {result:?}"
        );
        Ok(result)
    }
}

fn response_schema_name(request: &ChatRequest) -> Option<&str> {
    match request.response_format.as_ref() {
        Some(echo_agent::llm::ResponseFormat::JsonSchema { json_schema }) => {
            Some(&json_schema.name)
        }
        _ => None,
    }
}

fn nonstream_response_kind(request: &ChatRequest) -> &'static str {
    if response_schema_name(request) == Some("critique_output") {
        "critique"
    } else {
        "classifier"
    }
}

fn nonstream(request: ChatRequest) -> BoxFuture<'static, echo_agent::error::Result<ChatResponse>> {
    // Factory-owned classifier/critic remain real consumers of a controlled
    // model response, rather than making network calls or weakening their gates.
    let text = if nonstream_response_kind(&request) == "critique" {
        r#"{"score":10.0,"passed":true,"feedback":"controlled result complete","suggestions":[]}"#
    } else {
        r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#
    };
    Box::pin(async move { MockLlmClient::new().with_response(text).chat(request).await })
}
fn scripted_call(
    name: &str,
    args: Value,
    request: ChatRequest,
) -> BoxFuture<
    'static,
    echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
> {
    let client = MockLlmClient::new().then_tool_call(
        format!("scope-{name}-{}", request.messages.len()),
        name,
        args.to_string(),
    );
    Box::pin(async move { client.chat_stream(request).await })
}
fn scripted_answer(
    text: &str,
    request: ChatRequest,
) -> BoxFuture<
    'static,
    echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
> {
    let client = MockLlmClient::new().with_response(text.to_string());
    Box::pin(async move { client.chat_stream(request).await })
}

enum FixtureRoot {
    Minimal(tempfile::TempDir),
    Managed(production_scenario::ExtensionScenarioDirectory),
}
impl FixtureRoot {
    fn path(&self) -> &std::path::Path {
        match self {
            Self::Minimal(root) => root.path(),
            Self::Managed(root) => root.path(),
        }
    }
}
struct Fixture {
    root: FixtureRoot,
    database: SqliteDatabase,
    store: Arc<TaskRuntimeStore>,
    agent: AgentHandle,
    pool: Arc<AgentPool>,
    log: Arc<crate::chat_event_log::ChatEventLog>,
    cells: Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
    product_data_io: crate::product_data_io::ProductDataIoService,
    resources: Option<Arc<crate::runtime::ApplicationLifecycleRetention>>,
    state: Option<Arc<crate::state::AppState>>,
    runtime: Option<crate::state::ScopedChatRuntime>,
    seen: Arc<Observed>,
    foreground_cancel: CancellationToken,
}
impl Fixture {
    async fn new() -> anyhow::Result<Self> {
        Self::new_with_child_client(None).await
    }

    async fn new_with_child_client(
        child_client: Option<Arc<dyn LlmClient>>,
    ) -> anyhow::Result<Self> {
        if let Some(client) = child_client {
            return Self::new_managed(client).await;
        }
        let root = FixtureRoot::Minimal(tempfile::tempdir()?);
        let database = SqliteDatabase::open_workspace_core(
            root.path().join("state.sqlite"),
            "task-tool-scope",
            "global",
        )?;
        crate::state::sqlite::ensure_workspace_schema(&database)?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "global",
        )?);
        let resources = store.test_resource_scope();
        let product_data_io = crate::product_data_io::ProductDataIoService::new();
        product_data_io.bind_lifecycle_retention(&resources);
        let execution_scope = crate::workspace::WorkspaceExecutionScope::global(root.path());
        let conversation = Arc::new(SqliteConversationStore::from_database(database.clone())?);
        let runtime_state = Arc::new(echo_agent::state::SqliteRuntimeStateStore::from_database(
            database.clone(),
        )?);
        assert!(conversation.database().same_owner(runtime_state.database()));
        assert!(
            store
                .sqlite_database()
                .is_some_and(|owner| owner.same_owner(runtime_state.database()))
        );
        conversation
            .create_conversation(echo_agent::memory::NewConversation {
                conversation_id: "scope-conversation".into(),
                user_id: "default".into(),
                agent_type: None,
                title: None,
            })
            .await?;
        let created = crate::infra::create_agent_with_diagnostics(
            &crate::infra::AgentCreateParams {
                context_prepared_by_invocation: true,
                working_dir: Some(root.path().to_path_buf()),
                project: Some(root.path().to_string_lossy().into_owned()),
                workspace_data_root: Some(root.path().to_path_buf()),
                conversation_id: Some("scope-conversation".into()),
                conversation_store: Some(conversation),
                state_store: Some(runtime_state),
                task_runtime_store: Some(store.clone()),
                product_data_io: Some(product_data_io.clone()),
                execution_scope: Some(execution_scope.clone()),
                ..Default::default()
            },
            &crate::config::EkoConfig::default(),
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let cells = created.command_cell_runtime.clone();
        let agent = AgentHandle::new(created.agent);
        super::super::register::register_run_tools_on_agent(&agent, store.clone()).await;
        let pool = Arc::new(
            AgentPool::new_for_test(agent.clone(), None, None, 4, false)
                .await
                .with_business_runtime_for_test(
                    store.clone(),
                    cells.clone(),
                    execution_scope,
                    product_data_io.clone(),
                )?,
        );
        pool.apply_working_dir(Some(root.path().to_path_buf()))
            .await;
        pool.bind_lifecycle_retention(&resources);
        let seen = Arc::new(Observed::default());
        agent
            .write(|agent| {
                agent.set_llm_client(Arc::new(
                    MockLlmClient::new().with_response("ordinary fixture response"),
                ))
            })
            .await;
        let log = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
            database.clone(),
        )?);
        Ok(Self {
            root,
            database,
            store,
            agent,
            pool,
            log,
            cells,
            product_data_io,
            resources: Some(resources),
            state: None,
            runtime: None,
            seen,
            foreground_cancel: CancellationToken::new(),
        })
    }
    async fn new_managed(child: Arc<dyn LlmClient>) -> anyhow::Result<Self> {
        let root = FixtureRoot::Managed(production_scenario::extension_scenario_directory()?);
        crate::tasks::task_runtime::worktree::run_git(root.path(), &["init", "-b", "main"])?;
        let state = production_scenario::production_scenario_state(
            crate::infra::AgentCreateParams {
                context_prepared_by_invocation: true,
                working_dir: Some(root.path().to_path_buf()),
                project: Some(root.path().to_string_lossy().into_owned()),
                workspace_data_root: Some(root.path().to_path_buf()),
                conversation_id: Some("scope-conversation".into()),
                ..Default::default()
            },
            Some(child),
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let runtime = state.global_chat_runtime();
        let database = runtime.sqlite_database().map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            database.path().starts_with(root.path()),
            "managed fixture database escaped its original root"
        );
        let store = runtime
            .task_runtime()
            .ok_or_else(|| anyhow::anyhow!("production TaskRuntime absent"))?;
        let pool = runtime
            .pool()
            .ok_or_else(|| anyhow::anyhow!("production pool absent"))?;
        runtime
            .ensure_conversation(echo_agent::memory::NewConversation {
                conversation_id: "scope-conversation".into(),
                user_id: "default".into(),
                agent_type: None,
                title: None,
            })
            .await?;
        let agent = runtime.primary_agent();
        let cells = state
            .command_cell_runtime
            .clone()
            .ok_or_else(|| anyhow::anyhow!("production command owner absent"))?;
        let product_data_io = state.session.product_data_io.clone();
        let log = runtime.chat_events();
        Ok(Self {
            root,
            database,
            store,
            pool,
            agent,
            cells,
            product_data_io,
            log,
            resources: None,
            state: Some(state),
            runtime: Some(runtime),
            seen: Arc::new(Observed::default()),
            foreground_cancel: CancellationToken::new(),
        })
    }

    async fn drive(&self, turn_id: &str) -> anyhow::Result<echo_agent::runtime::TurnReceipt> {
        Box::pin(self.drive_with_provider(turn_id, None)).await
    }

    async fn drive_with_provider(
        &self,
        turn_id: &str,
        human_loop_provider: Option<Arc<dyn echo_agent::human_loop::HumanLoopProvider>>,
    ) -> anyhow::Result<echo_agent::runtime::TurnReceipt> {
        let sink = if let Some(runtime) = self.runtime.as_ref() {
            crate::chat_event_log::bind_scoped_surface_chat_sink(
                crate::chat_event_log::ChatSurface::Channel,
                self.seen.clone(),
                runtime,
                Some("scope-conversation".into()),
                turn_id,
            )?
        } else {
            let repository = Arc::new(
                crate::tool_execution::ToolExecutionRepository::from_database(
                    self.database.clone(),
                )?,
            );
            crate::chat_event_log::bind_surface_chat_sink(
                crate::chat_event_log::ChatSurface::Channel,
                self.seen.clone(),
                self.log.clone(),
                repository,
                "global",
                Some("scope-conversation".into()),
                turn_id,
            )
        };
        let resources = Arc::new(ChatResources {
            execution_scope: crate::workspace::WorkspaceExecutionScope::global(self.root.path()),
            workspace_io_receipt: Some(
                self.runtime
                    .as_ref()
                    .map(|runtime| runtime.workspace_io_receipt())
                    .unwrap_or_else(|| {
                        crate::state::ScopedWorkspaceIoReceipt::global_for_test(self.root.path())
                    }),
            ),
            pool: Some(self.pool.clone()),
            store: Some(self.store.clone()),
            sink,
            webhook_emitter: None,
            conv_id: Some("scope-conversation".into()),
            root_message_id: turn_id.into(),
            attachments: Vec::new(),
            cancel: self.foreground_cancel.clone(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider,
        });
        let turn = crate::prepared_turn::PreparedUserTurn {
            instruction: "Use the registered model task controls under this original invocation."
                .into(),
            resources: Vec::new(),
            authorship: crate::prepared_turn::InstructionAuthorship::User,
            agent_input: None,
        };
        assert!(crate::chat_resources::current_chat_resources().is_none());
        let receipt = crate::chat_driver::drive_chat_turn(&self.agent, &turn, resources, None)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        assert!(
            crate::chat_resources::current_chat_resources().is_none(),
            "the actual tool scope must not leak back into its caller"
        );
        Ok(receipt)
    }
    async fn finish(&self) -> anyhow::Result<()> {
        if let Some(state) = self.state.as_ref() {
            return production_scenario::settle_production_scenario(state)
                .await
                .map_err(anyhow::Error::msg);
        }
        // Join every original owner even when a prior assertion/driver failed.
        let drivers = self
            .store
            .shutdown_run_drivers()
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()));
        let pool = self.pool.shutdown().await.map_err(anyhow::Error::msg);
        let cells = self.cells.shutdown().await.map_err(anyhow::Error::msg);
        let operations = self
            .store
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg);
        let product_io = self
            .product_data_io
            .join_shutdown()
            .await
            .map_err(anyhow::Error::msg);
        drivers?;
        pool?;
        cells?;
        operations?;
        product_io?;
        Ok(())
    }
}

/// 图创建/节点依赖/claim测试已保全到no-dag-adoption-r101/test-carriers/before。
/// 无图替代覆盖真实主模型顺序委派、原scope、每个工具一次和冷恢复不重跑。
struct OrdinaryWorkModel {
    calls: AtomicUsize,
    delegate: bool,
}
impl LlmClient for OrdinaryWorkModel {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        let step = self.calls.fetch_add(1, Ordering::SeqCst);
        let update = |status, revision| {
            json!({
                "todo_id":"ordinary-item", "content":"主 Agent 整理证据并自行维护进度",
                "status":status, "expected_revision":revision,
            })
        };
        if !self.delegate {
            return match step {
                0 => scripted_call("todo_update", update("pending", "0"), request),
                1 => scripted_call("todo_update", update("completed", "1"), request),
                2 => scripted_call("todo_list", json!({}), request),
                _ => scripted_answer("The coordinator completed its ordinary work item.", request),
            };
        }
        match step {
            0 => scripted_call("todo_update", update("in_progress", "0"), request),
            1 => scripted_call(
                "tool_search",
                json!({"query":"agent_tool", "limit":1}),
                request,
            ),
            2 => scripted_call(
                "agent_tool",
                json!({
                    "agent_name":"summarizer", "task":"Remember first-child-request and report first-child-answer.",
                    "background":false,
                }),
                request,
            ),
            3 => {
                // Continue only the identity returned by the preceding actual
                // tool result in this model request. The renderer is not the
                // producer authority and may still be processing its event.
                let session = (|| -> anyhow::Result<String> {
                    let result = request
                        .messages
                        .iter()
                        .rev()
                        .find(|message| {
                            message.role == echo_agent::llm::types::Role::Tool
                                && message.name.as_deref() == Some("agent_tool")
                        })
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "the preceding Agent call has no original tool-result message"
                            )
                        })?;
                    anyhow::ensure!(
                        result.tool_result_is_error == Some(false),
                        "the preceding Agent call was rejected before it supplied a child session"
                    );
                    let original_id = result.tool_call_id.as_deref().ok_or_else(|| {
                        anyhow::anyhow!("the Agent result lost its original tool-call identity")
                    })?;
                    let original = request
                        .messages
                        .iter()
                        .filter_map(|message| message.tool_calls.as_ref())
                        .flatten()
                        .find(|call| call.id == original_id && call.function.name == "agent_tool")
                        .ok_or_else(|| {
                            anyhow::anyhow!("the Agent result has no matching original model call")
                        })?;
                    let arguments: Value = serde_json::from_str(&original.function.arguments)?;
                    anyhow::ensure!(
                        arguments.get("agent_name").and_then(Value::as_str) == Some("summarizer")
                            && arguments.get("session_id").is_none(),
                        "the source must be the first fresh summarizer call"
                    );
                    let text = result.text_content().ok_or_else(|| {
                        anyhow::anyhow!("the Agent result has no actual JSON output")
                    })?;
                    let value: Value = serde_json::from_str(&text)?;
                    anyhow::ensure!(
                        value.get("status").and_then(Value::as_str) == Some("completed"),
                        "the actual preceding child did not complete: {value}"
                    );
                    value
                        .get("session_id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "the actual Agent result did not return its session identity"
                            )
                        })
                })();
                match session {
                    Ok(session_id) => scripted_call(
                        "agent_tool",
                        json!({
                            "agent_name":"summarizer", "task":"Continue in this same child context using its earlier note.",
                            "session_id":session_id, "background":false,
                        }),
                        request,
                    ),
                    Err(error) => Box::pin(async move {
                        Err(echo_agent::error::ReactError::Other(error.to_string()))
                    }),
                }
            }
            4 => scripted_call(
                "agent_tool",
                json!({
                    "agent_name":"summarizer", "task":"An independent second child must have a fresh context.",
                    "background":false,
                }),
                request,
            ),
            5 => scripted_call("todo_list", json!({}), request),
            6 => scripted_call("todo_update", update("completed", "1"), request),
            7 => scripted_call("todo_list", json!({}), request),
            _ => scripted_answer(
                "The coordinator read all three calls and completed its one work item.",
                request,
            ),
        }
    }
    fn model_name(&self) -> &str {
        "ordinary-work-controlled"
    }
}

#[derive(Default)]
struct OrdinaryChildModel {
    requests: Mutex<Vec<ChatRequest>>,
}
impl LlmClient for OrdinaryChildModel {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        let ordinal = {
            let mut requests = self
                .requests
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            requests.push(request.clone());
            requests.len()
        };
        scripted_answer(
            &format!("first-child-answer, observed ordinary call {ordinal}."),
            request,
        )
    }
    fn model_name(&self) -> &str {
        "ordinary-child-controlled"
    }
}

fn ordinary_current_counts(
    database: &SqliteDatabase,
    runtime: &TaskRuntimeStore,
    run_id: &str,
) -> anyhow::Result<Value> {
    let current_todos = WorkArrangementStore::read_page(runtime, run_id, None, 256)?;
    anyhow::ensure!(
        current_todos.next_after_id.is_none(),
        "session Todo verification page must be complete"
    );
    let todo_count = current_todos.items.len();
    let conversation_id = runtime
        .get_run(run_id)?
        .ok_or_else(|| anyhow::anyhow!("Todo session's original Run disappeared"))?
        .conversation_id;
    database.read_blocking(None, |connection| {
        let count = |query: &str| connection.query_row(query, [], |row| row.get::<_,i64>(0))
            .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()));
        let stored_todos: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM echo_agent_work_todo WHERE conversation_id=?1",
                [&conversation_id],
                |row| row.get(0),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        if usize::try_from(stored_todos).ok() != Some(todo_count) {
            return Err(echo_agent::error::ReactError::Other(
                "session Todo API disagrees with its current SQLite rows".into(),
            ));
        }
        Ok(json!({
            "plans":count("SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name IN ('echo_agent_plan_task','echo_agent_task_dependency')")?,
            "attempts":count("SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name='echo_agent_subagent_run'")?,
            "todos":todo_count,
            "sessions":count("SELECT COUNT(*) FROM echo_agent_task_record WHERE record_kind='agent_session'")?,
            "calls":count("SELECT COUNT(*) FROM echo_agent_task_record WHERE record_kind='agent_invocation'")?,
            "unsettled_calls":count("SELECT COUNT(*) FROM echo_agent_task_record WHERE record_kind='agent_invocation' AND status <> 'settled'")?,
        }))
    }).map_err(anyhow::Error::from)
}

/// 由受控原模型/真实driver和原ToolRepo产生原JSON，供前端直接消费。
/// 可选路径只控制证据导出，不改变任一断言或执行场景。
fn capture_ordinary_work_wire(fixture: &Fixture, scenario: &str) -> anyhow::Result<()> {
    let Some(directory) = std::env::var_os("ECHO_SQLITE_RELATIONSHIP_WIRE_DIR") else {
        return Ok(());
    };
    let repository =
        crate::tool_execution::ToolExecutionRepository::from_database(fixture.database.clone())?;
    let summaries =
        repository.checked_summaries_for_conversation("global", "scope-conversation")?;
    let mut tools = Vec::new();
    for summary in summaries.into_iter().filter(|summary| {
        matches!(
            summary.name.as_str(),
            "todo_update" | "todo_list" | "agent_tool"
        )
    }) {
        let manifest = repository.display_manifest("global", &summary.detail_ref)?;
        if matches!(summary.name.as_str(), "todo_update" | "todo_list") {
            anyhow::ensure!(
                manifest
                    .result
                    .as_ref()
                    .and_then(|result| result.data_json.as_ref())
                    .is_some(),
                "ordinary work capture requires the actual inline data, not an invented empty result"
            );
        }
        let mut cursor: Option<String> = None;
        let mut output_pages = Vec::new();
        loop {
            let response =
                repository.read_output("global", &summary.detail_ref, cursor.as_deref(), 65_536)?;
            let next = response.next_cursor.clone();
            let complete = response.complete;
            output_pages.push(json!({"cursor":cursor,"response":response}));
            if next.is_none() {
                anyhow::ensure!(complete, "settled original tool output is incomplete");
                break;
            }
            anyhow::ensure!(next != cursor, "original output cursor did not advance");
            cursor = next;
        }
        tools.push(json!({"summary":summary,"manifest":manifest,"output_pages":output_pages}));
    }
    anyhow::ensure!(
        !tools.is_empty(),
        "real ordinary tools were not projected to their original repository"
    );
    let runs = fixture
        .store
        .list_runs_for_conversation("scope-conversation")?;
    anyhow::ensure!(
        runs.len() == 1,
        "capture requires its one original lightweight Run"
    );
    let invocation_page = crate::tasks::task_runtime::AgentInvocationStore::read_page(
        &fixture.store,
        &runs[0].run_id,
        None,
        64,
    )?;
    anyhow::ensure!(
        invocation_page.next_after_id.is_none(),
        "original invocation capture is incomplete"
    );
    let receipt = crate::state::ScopedWorkspaceIoReceipt::global_for_test(fixture.root.path());
    let value = json!({"scenario":scenario,"workspace_generation":receipt.host_generation(),"tools":tools,"invocation_page":invocation_page});
    let directory = std::path::PathBuf::from(directory);
    std::fs::create_dir_all(&directory)?;
    let file = directory.join(format!("{scenario}.json"));
    let mut output = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(file)?;
    use std::io::Write;
    output.write_all(&serde_json::to_vec(&value)?)?;
    output.sync_all()?;
    Ok(())
}

#[tokio::test]
async fn public_driver_coordinator_completes_ordinary_todo_without_dag() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let model = Arc::new(OrdinaryWorkModel {
        calls: AtomicUsize::new(0),
        delegate: false,
    });
    fixture
        .agent
        .write({
            let model = model.clone();
            move |agent| agent.set_llm_client(model)
        })
        .await;
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        fixture.drive("ordinary-todo-turn"),
    )
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let result = async {
        let receipt = outcome?;
        assert!(
            matches!(receipt.outcome, echo_agent::runtime::TurnOutcome::Completed),
            "{receipt:?}"
        );
        let list: Value = serde_json::from_str(&fixture.seen.require_success("todo_list")?.output)?;
        assert_eq!(
            list.pointer("/items/0/todo_id").and_then(Value::as_str),
            Some("ordinary-item")
        );
        assert_eq!(
            list.pointer("/items/0/status").and_then(Value::as_str),
            Some("completed")
        );
        assert_eq!(
            list.pointer("/items/0/revision").and_then(Value::as_str),
            Some("2")
        );
        let run_id = super::formal_run_id_for_turn("ordinary-todo-turn");
        let counts = ordinary_current_counts(&fixture.database, &fixture.store, &run_id)?;
        assert_eq!(
            counts,
            json!({"plans":0,"attempts":0,"todos":1,"sessions":0,"calls":0,"unsettled_calls":0})
        );
        let runs = fixture
            .store
            .list_runs_for_conversation("scope-conversation")?;
        assert_eq!(
            runs.len(),
            1,
            "the ordinary conversation has its original lightweight Run only"
        );
        let run = runs
            .first()
            .ok_or_else(|| anyhow::anyhow!("lightweight Run missing"))?;
        assert_no_graph_schema(&fixture.database)?;
        assert!(serde_json::to_value(run)?.get("plan_id").is_none());
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            4,
            "two progress updates and one list precede the actual final model result"
        );
        capture_ordinary_work_wire(&fixture, "coordinator-todo")?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let closed = fixture.finish().await;
    result?;
    closed?;
    Ok(())
}

#[tokio::test]
async fn public_driver_one_todo_multiple_calls_and_same_child_session_without_dag()
-> anyhow::Result<()> {
    ordinary_production_scenario(
        "tasks::task_runtime::task_tools::execution_scope_tests::public_driver_one_todo_multiple_calls_and_same_child_session_without_dag", Box::pin(async {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
    let child = Arc::new(OrdinaryChildModel::default());
    let fixture = Fixture::new_with_child_client(Some(child.clone())).await?;
    let model = Arc::new(OrdinaryWorkModel {
        calls: AtomicUsize::new(0),
        delegate: true,
    });
    fixture
        .agent
        .write({
            let model = model.clone();
            move |agent| agent.set_llm_client(model)
        })
        .await;
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        fixture.drive("ordinary-delegation-turn"),
    )
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let result = async {
        let receipt = outcome?;
        assert!(
            matches!(receipt.outcome, echo_agent::runtime::TurnOutcome::Completed),
            "{receipt:?}"
        );
        let results = fixture
            .seen
            .results
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|(name, _)| name == "agent_tool")
            .map(|(_, result)| result.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            results.len(),
            3,
            "one work item can involve several actual calls"
        );
        let values = results
            .iter()
            .map(|result| {
                anyhow::ensure!(result.success, "ordinary call failed: {result:?}");
                let value: Value = serde_json::from_str(&result.output)?;
                anyhow::ensure!(
                    value.get("status").and_then(Value::as_str) == Some("completed"),
                    "actual child outcome is not completed: {value}"
                );
                Ok::<Value, anyhow::Error>(value)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let sessions = values
            .iter()
            .filter_map(|value| value.get("session_id").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(sessions.len(), 3);
        assert_eq!(
            sessions.first(),
            sessions.get(1),
            "follow-up uses the original child session"
        );
        assert_ne!(
            sessions.first(),
            sessions.get(2),
            "another call may create a separate child session"
        );
        let executions = values
            .iter()
            .filter_map(|value| value.get("execution_id").and_then(Value::as_str))
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            executions.len(),
            3,
            "each invocation has its own execution identity"
        );
        let todo_lists = fixture
            .seen
            .results
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|(name, _)| name == "todo_list")
            .map(|(_, result)| serde_json::from_str::<Value>(&result.output))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(
            todo_lists
                .first()
                .and_then(|value| value.pointer("/items/0/status"))
                .and_then(Value::as_str),
            Some("in_progress"),
            "three completed Agent calls must not auto-complete the coordinator's Todo"
        );
        let requests = child
            .requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        assert_eq!(
            requests.len(),
            3,
            "only the three bounded child model calls execute"
        );
        for request in &requests {
            let tools = request.tools.as_deref().unwrap_or_default();
            assert!(
                !tools.iter().any(|tool| matches!(
                    tool.function.name.as_str(),
                    "task_create" | "task_update" | "task_list"
                )),
                "ordinary child must not expose a second in-memory formal graph"
            );
        }
        let history = |index: usize| {
            requests
                .get(index)
                .map(|request| {
                    request
                        .messages
                        .iter()
                        .filter_map(|message| message.text_content())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default()
        };
        assert!(
            history(1).contains("first-child-request") && history(1).contains("first-child-answer"),
            "follow-up must consume its own previous child context: {}",
            history(1)
        );
        assert!(
            !history(2).contains("first-child-request"),
            "a distinct session cannot borrow the earlier child context: {}",
            history(2)
        );
        let list: Value = serde_json::from_str(&fixture.seen.require_success("todo_list")?.output)?;
        assert_eq!(
            list.pointer("/items/0/status").and_then(Value::as_str),
            Some("completed")
        );
        let run_id = super::formal_run_id_for_turn("ordinary-delegation-turn");
        let counts = ordinary_current_counts(&fixture.database, &fixture.store, &run_id)?;
        assert_eq!(
            counts,
            json!({"plans":0,"attempts":0,"todos":1,"sessions":2,"calls":3,"unsettled_calls":0})
        );
        let runs = fixture
            .store
            .list_runs_for_conversation("scope-conversation")?;
        assert_eq!(runs.len(), 1);
        let run = runs
            .first()
            .ok_or_else(|| anyhow::anyhow!("original ordinary Run missing"))?;
        assert_no_graph_schema(&fixture.database)?;
        assert!(
            serde_json::to_value(run)?.get("plan_id").is_none(),
            "delegating must not create a hidden plan identity"
        );
        assert_eq!(model.calls.load(Ordering::SeqCst), 9);
        capture_ordinary_work_wire(&fixture, "ordinary-multiple-calls")?;
        continue_original_child_in_new_parent(&fixture, &child, &run_id, &values[0]).await?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let closed = fixture.finish().await;
    result?;
    closed?;
    Ok(())
    }).await?

        }),
    ).await
}

const CONTINUED_PARENT_TURN: &str = "ordinary-delegation-followup-turn";

struct ContinueOriginalChildModel {
    calls: AtomicUsize,
    session_id: String,
    original_execution_id: String,
}
impl LlmClient for ContinueOriginalChildModel {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        let checked = (|| -> anyhow::Result<usize> {
            let stage = self.calls.fetch_add(1, Ordering::SeqCst);
            if stage == 0 {
                let context = request
                    .messages
                    .iter()
                    .filter_map(|message| message.text_content())
                    .collect::<Vec<_>>()
                    .join("\n");
                anyhow::ensure!(
                    context.contains(&self.session_id),
                    "the new parent model did not receive its saved original child session"
                );
            } else if stage >= 2 {
                let name = if stage == 2 {
                    "todo_list"
                } else {
                    "agent_tool"
                };
                let result = request
                    .messages
                    .iter()
                    .rev()
                    .find(|message| {
                        message.role == echo_agent::llm::types::Role::Tool
                            && message.name.as_deref() == Some(name)
                    })
                    .ok_or_else(|| anyhow::anyhow!("new parent has no actual {name} result"))?;
                anyhow::ensure!(
                    result.tool_result_is_error == Some(false),
                    "new parent observed a failed {name}"
                );
                let value: Value = serde_json::from_str(
                    &result
                        .text_content()
                        .ok_or_else(|| anyhow::anyhow!("actual {name} JSON missing"))?,
                )?;
                if stage == 2 {
                    anyhow::ensure!(
                        value.pointer("/items/0/todo_id").and_then(Value::as_str)
                            == Some("ordinary-item")
                            && value.pointer("/items/0/status").and_then(Value::as_str)
                                == Some("completed")
                            && value.pointer("/items/0/revision").and_then(Value::as_str)
                                == Some("2"),
                        "new Run did not read the existing session Todo"
                    );
                } else {
                    anyhow::ensure!(
                        value.get("status").and_then(Value::as_str) == Some("completed")
                            && value.get("session_id").and_then(Value::as_str)
                                == Some(self.session_id.as_str())
                            && value
                                .get("execution_id")
                                .and_then(Value::as_str)
                                .is_some_and(
                                    |id| !id.is_empty() && id != self.original_execution_id
                                ),
                        "new parent must consume its actual fresh execution result"
                    );
                }
            }
            Ok(stage)
        })();
        match checked {
            Ok(0) => scripted_call(
                "tool_search",
                json!({"query":"agent_tool","limit":1}),
                request,
            ),
            Ok(1) => scripted_call("todo_list", json!({}), request),
            Ok(2) => scripted_call(
                "agent_tool",
                json!({"agent_name":"summarizer","task":"Continue this same saved child session using first-child-request and its previous answers.","session_id":self.session_id,"background":false}),
                request,
            ),
            Ok(_) => scripted_answer(
                "The new parent consumed the actual continued child result.",
                request,
            ),
            Err(error) => {
                Box::pin(
                    async move { Err(echo_agent::error::ReactError::Other(error.to_string())) },
                )
            }
        }
    }
    fn model_name(&self) -> &str {
        "ordinary-new-parent-continuation"
    }
}

async fn continue_original_child_in_new_parent(
    fixture: &Fixture,
    child: &OrdinaryChildModel,
    first_parent_id: &str,
    original_result: &Value,
) -> anyhow::Result<()> {
    use crate::tasks::task_runtime::agent_invocation_store::{
        AgentInvocationOutcome, AgentInvocationStatus, AgentInvocationStore,
    };
    let session_id = original_result
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("first actual session missing"))?
        .to_owned();
    let original_execution_id = original_result
        .get("execution_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("first actual execution missing"))?
        .to_owned();
    let previous_page = fixture
        .store
        .agent_invocation_page(first_parent_id, None, 64)?;
    assert_eq!(previous_page.items.len(), 3);
    assert!(previous_page.next_after_id.is_none());
    let owner = AgentInvocationStore::locate_session(
        fixture.store.clone(),
        &session_id,
        fixture.database.product_data_generation(),
    )?
    .ok_or_else(|| anyhow::anyhow!("original durable session absent"))?;
    let stable_session = owner
        .session(&session_id)?
        .ok_or_else(|| anyhow::anyhow!("original session row absent"))?;
    let original = owner
        .call(&original_execution_id)?
        .ok_or_else(|| anyhow::anyhow!("original execution absent"))?;
    let model = Arc::new(ContinueOriginalChildModel {
        calls: AtomicUsize::new(0),
        session_id: session_id.clone(),
        original_execution_id: original_execution_id.clone(),
    });
    fixture
        .agent
        .write({
            let model = model.clone();
            move |agent| agent.set_llm_client(model)
        })
        .await;
    // The enclosing scenario's unchanged 30-second budget includes both Runs.
    let receipt = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        fixture.drive(CONTINUED_PARENT_TURN),
    )
    .await??;
    assert_eq!(receipt.turn_id.as_str(), CONTINUED_PARENT_TURN);
    assert!(
        matches!(receipt.outcome, echo_agent::runtime::TurnOutcome::Completed),
        "{receipt:?}"
    );
    let second_parent_id = super::formal_run_id_for_turn(CONTINUED_PARENT_TURN);
    assert_ne!(second_parent_id, first_parent_id);
    let latest = fixture
        .store
        .latest_run_for_conversation("scope-conversation")?
        .ok_or_else(|| anyhow::anyhow!("new parent Run absent"))?;
    assert_eq!(latest.run_id, second_parent_id);
    assert_eq!(latest.status, TaskRunStatus::Completed);
    let current_page = fixture
        .store
        .agent_invocation_page(&second_parent_id, None, 64)?;
    assert!(current_page.next_after_id.is_none());
    assert_eq!(
        current_page.items.len(),
        1,
        "the actual new parent page must not borrow the stable owner's earlier calls"
    );
    let continued = &current_page.items[0];
    assert_eq!(continued.invocation.parent_run_id, second_parent_id);
    assert_eq!(continued.owner.owner_run_id, first_parent_id);
    assert_ne!(
        continued.owner.owner_run_id,
        continued.invocation.parent_run_id
    );
    assert_eq!(continued.owner, original.owner);
    assert_eq!(
        continued.invocation.session_id,
        original.invocation.session_id
    );
    assert_eq!(continued.invocation.agent_id, original.invocation.agent_id);
    assert_eq!(
        continued.invocation.conversation_id,
        original.invocation.conversation_id
    );
    assert_ne!(
        continued.invocation.execution_id,
        original.invocation.execution_id
    );
    assert!(
        previous_page
            .items
            .iter()
            .all(|call| call.invocation.execution_id != continued.invocation.execution_id)
    );
    assert_ne!(
        continued.invocation.parent_execution_id,
        original.invocation.parent_execution_id
    );
    assert!(
        continued
            .invocation
            .parent_execution_id
            .as_ref()
            .is_some_and(|id| !id.is_empty())
    );
    assert_ne!(continued.invocation.turn_id, original.invocation.turn_id);
    assert_eq!(continued.invocation.status, AgentInvocationStatus::Settled);
    assert_eq!(
        continued.invocation.outcome,
        Some(AgentInvocationOutcome::Completed)
    );
    assert_eq!(
        continued
            .invocation
            .result
            .as_ref()
            .map(|result| result.source_execution_id.as_str()),
        Some(continued.invocation.execution_id.as_str())
    );
    assert_eq!(
        fixture
            .store
            .agent_invocation_page(first_parent_id, None, 64)?,
        previous_page,
        "new parent continuation must leave the original three outcomes/source refs unchanged"
    );
    assert_eq!(owner.session(&session_id)?, Some(stable_session.clone()));
    assert_eq!(owner.call(&original_execution_id)?, Some(original.clone()));
    let latest_result: Value =
        serde_json::from_str(&fixture.seen.require_success("agent_tool")?.output)?;
    assert_eq!(
        latest_result.get("session_id").and_then(Value::as_str),
        Some(session_id.as_str())
    );
    assert_eq!(
        latest_result.get("execution_id").and_then(Value::as_str),
        Some(continued.invocation.execution_id.as_str())
    );
    let requests = child
        .requests
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert_eq!(
        requests.len(),
        4,
        "only one fresh child execution is added by the new Run"
    );
    let continued_history = requests[3]
        .messages
        .iter()
        .filter_map(|message| message.text_content())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        continued_history.contains("first-child-request")
            && continued_history.contains("first-child-answer"),
        "new parent must continue the saved original child window"
    );
    assert_eq!(model.calls.load(Ordering::SeqCst), 4);
    assert_eq!(
        fixture
            .store
            .list_runs_for_conversation("scope-conversation")?
            .len(),
        2
    );
    assert_eq!(
        ordinary_current_counts(&fixture.database, &fixture.store, &second_parent_id)?,
        json!({"plans":0,"attempts":0,"todos":1,"sessions":2,"calls":4,"unsettled_calls":0})
    );
    assert_no_graph_schema(&fixture.database)?;
    capture_new_parent_wire(fixture, first_parent_id, &second_parent_id, &stable_session)?;
    Ok(())
}

fn capture_new_parent_wire(
    fixture: &Fixture,
    first_parent_id: &str,
    parent_run_id: &str,
    stable_session: &crate::tasks::task_runtime::agent_invocation_store::AgentSession,
) -> anyhow::Result<()> {
    let Some(directory) = std::env::var_os("ECHO_SQLITE_RELATIONSHIP_WIRE_DIR") else {
        return Ok(());
    };
    let runtime = fixture.runtime.as_ref().ok_or_else(|| {
        anyhow::anyhow!("new parent export requires its original production runtime")
    })?;
    let repository = runtime.tool_executions();
    let parent_run = fixture
        .store
        .get_run(parent_run_id)?
        .ok_or_else(|| anyhow::anyhow!("actual export parent absent"))?;
    let stable_owner_run = fixture
        .store
        .get_run(first_parent_id)?
        .ok_or_else(|| anyhow::anyhow!("stable storage owner absent"))?;
    let mut tools = Vec::new();
    for summary in repository
        .checked_summaries_for_conversation("global", "scope-conversation")?
        .into_iter()
        .filter(|summary| {
            summary.run_id.as_deref() == Some(parent_run_id)
                && matches!(summary.name.as_str(), "todo_list" | "agent_tool")
        })
    {
        let manifest = repository.display_manifest("global", &summary.detail_ref)?;
        assert!(
            manifest
                .result
                .as_ref()
                .is_some_and(|result| result.success)
        );
        let mut cursor: Option<String> = None;
        let mut output_pages = Vec::new();
        loop {
            let response =
                repository.read_output("global", &summary.detail_ref, cursor.as_deref(), 65_536)?;
            let next = response.next_cursor.clone();
            let complete = response.complete;
            output_pages.push(json!({"cursor":cursor,"response":response}));
            if next.is_none() {
                anyhow::ensure!(complete, "new parent tool output is incomplete");
                break;
            }
            anyhow::ensure!(
                next != cursor,
                "new parent original output cursor did not advance"
            );
            cursor = next;
        }
        tools.push(json!({"summary":summary,"manifest":manifest,"output_pages":output_pages}));
    }
    assert_eq!(
        tools.len(),
        2,
        "new parent exports its actual Todo read and Agent tool only"
    );
    let invocation_page = fixture
        .store
        .agent_invocation_page(parent_run_id, None, 100)?;
    let previous_invocation_page =
        fixture
            .store
            .agent_invocation_page(first_parent_id, None, 100)?;
    let todo_page = WorkArrangementStore::read_page(&fixture.store, parent_run_id, None, 100)?;
    let page = fixture.store.query_task_event_page(parent_run_id, 0, 256)?;
    assert!(
        !page.has_more,
        "new-parent export must not hide an unread event suffix"
    );
    let mut event_page = serde_json::to_value(page)?;
    event_page
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("actual event page is not an object"))?
        .insert("tool_database_id".into(), json!(repository.database_id()?));
    event_page.as_object_mut().unwrap().insert(
        "tool_product_data_generation".into(),
        json!(fixture.database.product_data_generation()),
    );
    let latest_run = fixture
        .store
        .latest_run_for_conversation("scope-conversation")?;
    assert_eq!(
        latest_run.as_ref().map(|run| run.run_id.as_str()),
        Some(parent_run_id)
    );
    let query_snapshot = json!({
        "latest_run":latest_run,"event_page":event_page,
        "artifacts":fixture.store.list_artifacts(parent_run_id)?,
        "recovery_blockers":fixture.store.list_recovery_blockers(parent_run_id)?,
        "continuation":fixture.store.get_run_state(parent_run_id)?.and_then(|state|state.continuation),
        "background_cells":fixture.store.list_background_cells(parent_run_id)?,
    });
    let value = json!({
        "scenario":"ordinary-new-parent-continuation", "workspace_generation":runtime.workspace_generation(),
        "database":{"database_id":fixture.database.database_id(),"product_data_generation":fixture.database.product_data_generation()},
        "parent_run":parent_run,"stable_owner_run":stable_owner_run,"stable_session":stable_session,
        "todo_page":todo_page,"invocation_page":invocation_page,"previous_invocation_page":previous_invocation_page,
        "tools":tools,"query_snapshot":query_snapshot,
    });
    let path = std::path::PathBuf::from(directory).join("ordinary-new-parent-continuation.json");
    let mut output = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    use std::io::Write;
    output.write_all(&serde_json::to_vec(&value)?)?;
    output.sync_all()?;
    Ok(())
}

#[path = "ordinary_delegation_retry_tests.rs"]
mod ordinary_delegation_retry_tests;

#[path = "ordinary_invocation_control_tests.rs"]
mod ordinary_invocation_control_tests;

fn assert_no_graph_schema(database: &SqliteDatabase) -> anyhow::Result<()> {
    database.read_blocking(None, |connection| {
        let retired: i64 = connection.query_row("SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')", [], |row|row.get(0)).map_err(sql_failure)?;
        if retired != 0 { return Err(echo_agent::error::ReactError::Other("new ordinary runtime still contains an application graph authority".into())); }
        for table in ["echo_agent_task_run","echo_agent_task_record"] {
            let mut query=connection.prepare(&format!("PRAGMA table_info({table})")).map_err(sql_failure)?;
            let columns=query.query_map([],|row|row.get::<_,String>(1)).map_err(sql_failure)?.collect::<std::result::Result<Vec<_>,_>>().map_err(sql_failure)?;
            if columns.iter().any(|name| matches!(name.as_str(),"plan_revision"|"task_id"|"subagent_run_id")) {
                return Err(echo_agent::error::ReactError::Other("ordinary current schema retained a graph-only column".into()));
            }
        }
        let retired_records:i64=connection.query_row("SELECT COUNT(*) FROM echo_agent_task_record WHERE record_kind IN ('plan_head','plan','plan_task','task_dependency','subagent_run','task_claim','attempt_snapshot')",[],|row|row.get(0)).map_err(sql_failure)?;
        if retired_records!=0 {return Err(echo_agent::error::ReactError::Other("ordinary current records retained a graph-only authority".into()));}
        Ok(())
    })?;
    Ok(())
}

#[derive(Default)]
struct TwoReadChild {
    requests: Mutex<Vec<ChatRequest>>,
    factory_model_bindings: AtomicUsize,
}
impl LlmClient for TwoReadChild {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request.clone());
        if let Some(result) = request.messages.iter().find(|message| {
            message.role == echo_agent::llm::types::Role::Tool
                && message.name.as_deref() == Some("read_file")
        }) {
            if result.tool_result_is_error != Some(false) {
                return Box::pin(async {
                    Err(echo_agent::error::ReactError::Other(
                        "real child read did not succeed".into(),
                    ))
                });
            }
            scripted_answer(
                "Original read completed with SQLITE_SCOPE_READ_ONCE 中文🙂.",
                request,
            )
        } else {
            scripted_call("read_file", json!({"path":"scope-read-proof.txt"}), request)
        }
    }
    fn model_name(&self) -> &str {
        // The original production fork factory binds its inherited client
        // through ReactAgent::set_llm_client before any child request.
        self.factory_model_bindings.fetch_add(1, Ordering::SeqCst);
        "ordinary-two-read-child"
    }
}
struct TwoReadCoordinator {
    calls: AtomicUsize,
}
impl LlmClient for TwoReadCoordinator {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => scripted_call(
                "tool_search",
                json!({"query":"agent_tool","limit":1}),
                request,
            ),
            1 => scripted_call(
                "agent_tool",
                json!({"agent_name":"summarizer","task":"Read scope-read-proof.txt once and report its exact marker.","background":false}),
                request,
            ),
            2 => {
                let result = request.messages.iter().rev().find(|message| {
                    message.role == echo_agent::llm::types::Role::Tool
                        && message.name.as_deref() == Some("agent_tool")
                });
                let verified = result
                    .and_then(|message| message.text_content())
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .is_some_and(|value| {
                        value.get("status").and_then(Value::as_str) == Some("completed")
                            && value
                                .get("summary")
                                .and_then(Value::as_str)
                                .is_some_and(|text| text.contains("SQLITE_SCOPE_READ_ONCE"))
                    });
                if !verified {
                    return Box::pin(async {
                        Err(echo_agent::error::ReactError::Other("coordinator did not read the first actual completed call before arranging the second".into()))
                    });
                }
                scripted_call(
                    "agent_tool",
                    json!({"agent_name":"summarizer","task":"After the earlier result was checked, independently read scope-read-proof.txt once.","background":false}),
                    request,
                )
            }
            _ => scripted_answer(
                "The coordinator inspected both original read outcomes and is continuing from the saved results.",
                request,
            ),
        }
    }
    fn model_name(&self) -> &str {
        "ordinary-two-read-coordinator"
    }
}

#[tokio::test]
async fn public_coordinator_sequences_two_real_calls_and_cold_recovers_once() -> anyhow::Result<()>
{
    ordinary_production_scenario(
        "tasks::task_runtime::task_tools::execution_scope_tests::public_coordinator_sequences_two_real_calls_and_cold_recovers_once", Box::pin(async {
    let child = Arc::new(TwoReadChild::default());
    let fixture = Fixture::new_with_child_client(Some(child.clone())).await?;
    std::fs::write(
        fixture.root.path().join("scope-read-proof.txt"),
        "SQLITE_SCOPE_READ_ONCE 中文🙂",
    )?;
    let model = Arc::new(TwoReadCoordinator {
        calls: AtomicUsize::new(0),
    });
    fixture
        .agent
        .write({
            let model = model.clone();
            move |agent| agent.set_llm_client(model)
        })
        .await;
    let result=async {
        let receipt=tokio::time::timeout(std::time::Duration::from_secs(30),fixture.drive("ordinary-two-read-turn")).await??;
        assert!(matches!(receipt.outcome,echo_agent::runtime::TurnOutcome::Completed),"real parent failure is not a successful delegation: {receipt:?}");
        let calls=fixture.seen.results.lock().unwrap_or_else(|error|error.into_inner()).iter().filter(|(name,_)|name=="agent_tool").map(|(_,result)|result.clone()).collect::<Vec<_>>();
        assert_eq!(calls.len(),2);
        let mut sessions=std::collections::HashSet::new();
        for result in calls {
            assert!(result.success,"the actual agent_tool result was unsuccessful: {result:?}");
            let value:Value=serde_json::from_str(&result.output)?;
            assert_eq!(value.get("status").and_then(Value::as_str),Some("completed"));
            assert!(value.get("summary").and_then(Value::as_str).is_some_and(|text|text.contains("SQLITE_SCOPE_READ_ONCE")));
            sessions.insert(value.get("session_id").and_then(Value::as_str).ok_or_else(||anyhow::anyhow!("actual child has no session identity"))?.to_owned());
        }
        assert_eq!(sessions.len(),2,"independent reads need independent windows");
        assert_eq!(model.calls.load(Ordering::SeqCst),4);
        let requests=child.requests.lock().unwrap_or_else(|error|error.into_inner()).clone();
        assert_eq!(requests.len(),4,"each original child performs one real file read and one final model response");
        assert_eq!(requests.iter().filter(|request|request.messages.iter().any(|message|message.role==echo_agent::llm::types::Role::Tool && message.name.as_deref()==Some("read_file") && message.tool_result_is_error==Some(false))).count(),2,"each of two actual read effects has exactly one original successful observation");
        assert_no_graph_schema(&fixture.database)?;
        let run_id=super::formal_run_id_for_turn("ordinary-two-read-turn");
        assert_eq!(ordinary_current_counts(&fixture.database, &fixture.store, &run_id)?,json!({"plans":0,"attempts":0,"todos":0,"sessions":2,"calls":2,"unsettled_calls":0}));
        assert_eq!(fixture.store.get_run(&run_id)?.ok_or_else(||anyhow::anyhow!("original lightweight run missing"))?.status,TaskRunStatus::Completed);
        assert_eq!(
            fixture.store.direct_run_result(&run_id)?.map(|result| result.status),
            Some(crate::tasks::task_runtime::RunTurnStatus::Ended),
            "the actual Run terminal follows its original Turn result"
        );
        let snapshot=serde_json::to_value(fixture.store.get_run_state(&run_id)?)?;
        let current=fixture.database.read_blocking(None,|connection|{
            let mut query=connection.prepare("SELECT record_kind,record_id,status,position,payload_content_id FROM echo_agent_task_record WHERE run_id=?1 AND record_kind IN ('agent_session','agent_invocation','agent_invocation_result','session_active_invocation') ORDER BY record_kind,record_id").map_err(sql_failure)?;
            query.query_map([&run_id],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?,row.get::<_,Vec<u8>>(3)?,row.get::<_,String>(4)?))).map_err(sql_failure)?.collect::<std::result::Result<Vec<_>,_>>().map_err(sql_failure)
        })?;
        Ok::<_,anyhow::Error>((run_id,snapshot,current))
    }.await;
    let closed = fixture.finish().await;
    let (run_id, snapshot, current) = result?;
    closed?;
    let path = fixture.database.path().to_path_buf();
    let generation = fixture.database.product_data_generation().to_owned();
    let owner = Arc::downgrade(&fixture.store);
    let Fixture {
        root,
        database,
        store,
        agent,
        pool,
        log,
        cells,
        product_data_io,
        resources,
        state,
        runtime,
        seen,
        foreground_cancel,
    } = fixture;
    drop((
        database,
        store,
        agent,
        pool,
        log,
        cells,
        product_data_io,
        resources,
        state,
        runtime,
        seen,
        foreground_cancel,
    ));
    assert!(
        owner.upgrade().is_none(),
        "cold recovery must release the original runtime owner"
    );
    let database = SqliteDatabase::open_workspace_core(path, generation, "global")?;
    let cold = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), "global")?;
    assert_eq!(
        serde_json::to_value(cold.get_run_state(&run_id)?)?,
        snapshot
    );
    let restored=database.read_blocking(None,|connection|{
        let mut query=connection.prepare("SELECT record_kind,record_id,status,position,payload_content_id FROM echo_agent_task_record WHERE run_id=?1 AND record_kind IN ('agent_session','agent_invocation','agent_invocation_result','session_active_invocation') ORDER BY record_kind,record_id").map_err(sql_failure)?;
        query.query_map([&run_id],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?,row.get::<_,Vec<u8>>(3)?,row.get::<_,String>(4)?))).map_err(sql_failure)?.collect::<std::result::Result<Vec<_>,_>>().map_err(sql_failure)
    })?;
    assert_eq!(restored, current);
    assert_eq!(
        cold.recover_incomplete()?,
        0,
        "completed effects must not be relaunched after restart"
    );
    assert_eq!(
        child
            .requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len(),
        4
    );
    assert_eq!(model.calls.load(Ordering::SeqCst), 4);
    drop((cold, database, root));
    Ok(())

        }),
    ).await
}

fn sql_failure(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Other(error.to_string())
}

struct RunControlsModel {
    calls: AtomicUsize,
    run_id: String,
    other_run_id: String,
}
impl LlmClient for RunControlsModel {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => scripted_call(
                "check_run_status",
                json!({"run_id":self.other_run_id}),
                request,
            ),
            1 => scripted_call("cancel_run", json!({"run_id":self.other_run_id}), request),
            2 => scripted_call("check_run_status", json!({"run_id":self.run_id}), request),
            3 => scripted_call("cancel_run", json!({"run_id":self.run_id}), request),
            _ => Box::pin(async {
                Err(echo_agent::error::ReactError::Other(
                    "cancelled Run unexpectedly started another model request".into(),
                ))
            }),
        }
    }
    fn model_name(&self) -> &str {
        "ordinary-run-controls"
    }
}
#[tokio::test]
async fn public_driver_checks_and_cancels_its_original_lightweight_run_without_graph()
-> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let run_id = super::formal_run_id_for_turn("ordinary-run-controls");
    let other_run_id = "other-conversation-run";
    fixture.store.create_run_for_active_workspace(
        other_run_id,
        "other-conversation",
        "other-message",
        Default::default(),
        "private fixture goal",
        "main_agent",
        crate::tasks::task_runtime::AttendedMode::Attended,
    )?;
    let model = Arc::new(RunControlsModel {
        other_run_id: other_run_id.into(),
        calls: AtomicUsize::new(0),
        run_id: run_id.clone(),
    });
    fixture
        .agent
        .write({
            let model = model.clone();
            move |agent| agent.set_llm_client(model)
        })
        .await;
    let result = async {
        let receipt = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            fixture.drive("ordinary-run-controls"),
        )
        .await??;
        assert!(
            matches!(receipt.outcome, echo_agent::runtime::TurnOutcome::Cancelled),
            "accepted cancellation is not a successful completion: {receipt:?}"
        );
        {
            let results = fixture
                .seen
                .results
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for tool in ["check_run_status", "cancel_run"] {
                let denied = results
                    .iter()
                    .find(|(name, _)| name == tool)
                    .ok_or_else(|| anyhow::anyhow!("missing rejection for {tool}"))?;
                assert!(!denied.1.success);
                assert!(!denied.1.output.contains("private fixture goal"));
            }
        }
        assert_eq!(
            fixture.store.get_run(other_run_id)?.map(|run| run.status),
            Some(TaskRunStatus::Pending)
        );
        let status: Value =
            serde_json::from_str(&fixture.seen.require_success("check_run_status")?.output)?;
        assert_eq!(
            status.get("run_status").and_then(Value::as_str),
            Some("running")
        );
        assert_eq!(
            status.get("run_id").and_then(Value::as_str),
            Some(run_id.as_str())
        );
        let cancelled: Value =
            serde_json::from_str(&fixture.seen.require_success("cancel_run")?.output)?;
        assert_eq!(
            cancelled
                .get("cancellation_requested")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            4,
            "Run controls must not reexecute a model or create another Run"
        );
        let runs = fixture
            .store
            .list_runs_for_conversation("scope-conversation")?;
        assert_eq!(runs.len(), 1);
        let run = runs
            .first()
            .ok_or_else(|| anyhow::anyhow!("original Run missing"))?;
        assert_eq!(run.run_id, run_id);
        assert_eq!(run.status, TaskRunStatus::Cancelled);
        assert_eq!(run.workspace_id, "global");
        assert_eq!(run.conversation_id, "scope-conversation");
        assert_eq!(run.root_message_id, "ordinary-run-controls");
        assert_no_graph_schema(&fixture.database)?;
        assert!(fixture.log.sqlite_database()?.same_owner(&fixture.database));
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let closed = fixture.finish().await;
    result?;
    closed?;
    Ok(())
}

struct OneReadCoordinator {
    calls: AtomicUsize,
}
impl LlmClient for OneReadCoordinator {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => scripted_call(
                "tool_search",
                json!({"query":"agent_tool","limit":1}),
                request,
            ),
            1 => scripted_call(
                "agent_tool",
                json!({"agent_name":"summarizer","task":"Read scope-read-proof.txt once and report its exact marker.","background":false}),
                request,
            ),
            _ => scripted_answer("The original child read completed.", request),
        }
    }
    fn model_name(&self) -> &str {
        "ordinary-owner-control"
    }
}

fn ordinary_effect_snapshot(
    fixture: &Fixture,
    child: &TwoReadChild,
) -> anyhow::Result<(usize, usize, i64, i64)> {
    let (tools, calls) = fixture.database.read_blocking(None, |connection| {
        Ok((
            connection.query_row("SELECT count(*) FROM echo_agent_tool_execution", [], |row| row.get::<_,i64>(0)).map_err(sql_failure)?,
            connection.query_row("SELECT count(*) FROM echo_agent_task_record WHERE record_kind='agent_invocation'", [], |row| row.get::<_,i64>(0)).map_err(sql_failure)?,
        ))
    })?;
    Ok((
        child.factory_model_bindings.load(Ordering::SeqCst),
        child
            .requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len(),
        tools,
        calls,
    ))
}

#[tokio::test]
async fn production_delegation_rejects_missing_or_foreign_runtime_before_child_effects()
-> anyhow::Result<()> {
    ordinary_production_scenario(
        "tasks::task_runtime::task_tools::execution_scope_tests::production_delegation_rejects_missing_or_foreign_runtime_before_child_effects",
        Box::pin(async {
            let child = Arc::new(TwoReadChild::default());
            let fixture = Fixture::new_with_child_client(Some(child.clone())).await?;
            let result: anyhow::Result<()> = async {
                let runtime = fixture.runtime.as_ref().ok_or_else(||anyhow::anyhow!("original production runtime absent"))?;
                assert!(runtime.sqlite_database().map_err(anyhow::Error::msg)?.same_owner(&fixture.database));
                let registry = fixture.agent.read(|agent| agent.subagent_registry().clone()).await;
                let selected = registry.resolve_registration("summarizer").await.ok_or_else(||anyhow::anyhow!("production summarizer absent"))?;
                assert!(selected.is_factory_backed(), "the real production fork factory is required");
                std::fs::write(fixture.root.path().join("scope-read-proof.txt"), "SQLITE_SCOPE_READ_ONCE 中文🙂")?;
                let before_positive = ordinary_effect_snapshot(&fixture, &child)?;
                fixture.agent.write(|agent| agent.set_llm_client(Arc::new(OneReadCoordinator { calls: AtomicUsize::new(0) }))).await;
                let receipt = tokio::time::timeout(std::time::Duration::from_secs(30), fixture.drive("owner-control-turn")).await??;
                assert!(matches!(receipt.outcome, echo_agent::runtime::TurnOutcome::Completed), "{receipt:?}");
                fixture.seen.require_success("agent_tool")?;
                let original_run = super::formal_run_id_for_turn("owner-control-turn");
                let calls = crate::tasks::task_runtime::agent_invocation_store::AgentInvocationStore::read_parent_page(&fixture.store, &original_run, None, 16)?;
                assert_eq!(calls.items.len(), 1);
                let repository = runtime.tool_executions();
                let child_tools = repository.checked_summaries_for_conversation("global", &calls.items[0].invocation.conversation_id)?;
                assert_eq!(child_tools.iter().filter(|tool|tool.name=="read_file" && tool.status==crate::tool_execution::ToolExecutionStatus::Succeeded).count(), 1, "positive control must perform its real original read effect");
                let baseline = ordinary_effect_snapshot(&fixture, &child)?;
                assert!(baseline.0 > before_positive.0, "the actual production child factory must bind the observed model client");
                assert_eq!(baseline.1 - before_positive.1, 2, "one real child read followed by its final model request");
                assert!(baseline.2 > before_positive.2);
                let resources = |store, execution_scope| Arc::new(ChatResources {
                    execution_scope,
                    workspace_io_receipt: Some(runtime.workspace_io_receipt()),
                    pool: Some(fixture.pool.clone()), store,
                    sink: fixture.seen.clone(), webhook_emitter: None,
                    conv_id: Some("scope-conversation".into()), root_message_id: "owner-control-turn".into(),
                    attachments: Vec::new(), cancel: CancellationToken::new(),
                    review_integration: None, memory_generation: None, human_loop_provider: None,
                });
                let missing = crate::delegation_scope::AppDelegationScope::capture(resources(None, runtime.execution_scope().clone()));
                assert!(missing.is_err_and(|error|error.to_string().contains("delegation requires its original runtime owner")));
                assert_eq!(ordinary_effect_snapshot(&fixture, &child)?, baseline, "missing owner must not create a child factory/model/tool effect");
                let foreign_scope = crate::workspace::WorkspaceExecutionScope::workspace(
                    &crate::workspace::WorkspaceId::from_raw("foreign-scope".into()), fixture.root.path(),
                );
                let wrong_scope = crate::delegation_scope::AppDelegationScope::capture(resources(Some(fixture.store.clone()), foreign_scope));
                assert!(wrong_scope.is_err_and(|error|error.to_string().contains("delegation runtime scope differs from admission")));
                assert_eq!(ordinary_effect_snapshot(&fixture, &child)?, baseline);
                let foreign_database = SqliteDatabase::open_workspace_core(fixture.root.path().join("foreign-owner.sqlite"), "foreign-physical-owner", "global")?;
                crate::state::sqlite::ensure_workspace_schema(&foreign_database)?;
                assert!(!foreign_database.same_owner(&fixture.database));
                let foreign = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(foreign_database.clone(), "global")?);
                let scope = crate::delegation_scope::AppDelegationScope::capture(resources(Some(foreign), runtime.execution_scope().clone()))?;
                let context = echo_agent::tools::ExternalRunContext {
                    run_id: Some(original_run),
                    parent_conversation_id: Some("scope-conversation".into()),
                    resource_guards: runtime.workspace_io_invocation().resource_guards(),
                    ..Default::default()
                };
                let rejected = scope.admit(&serde_json::to_value(selected.definition())?, &context).await;
                assert!(rejected.is_err_and(|error|error.to_string().contains("Subagent pool differs from its explicitly captured runtime owner")), "same namespace must not authorize a different physical SQLite owner");
                assert_eq!(ordinary_effect_snapshot(&fixture, &child)?, baseline);
                let foreign_effects: i64 = foreign_database.read_blocking(None,|connection|connection.query_row("SELECT count(*) FROM echo_agent_tool_execution",[],|row|row.get(0)).map_err(sql_failure))?;
                assert_eq!(foreign_effects, 0);
                Ok(())
            }.await;
            let closed = fixture.finish().await;
            result?;
            closed
        }),
    ).await
}

struct SafeBoundaryCancelRoot {
    calls: AtomicUsize,
    entered: tokio::sync::Notify,
    producer_closed: Arc<AtomicBool>,
}
struct ModelProducerClosed(Arc<AtomicBool>);
impl Drop for ModelProducerClosed {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}
impl LlmClient for SafeBoundaryCancelRoot {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return scripted_call(
                "tool_search",
                json!({"query":"agent_tool","limit":1}),
                request,
            );
        }
        Box::pin(async move {
            let _physical_model_future = ModelProducerClosed(self.producer_closed.clone());
            self.entered.notify_one();
            let cancel = request.cancel_token.ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "original model cancellation owner missing".into(),
                )
            })?;
            cancel.cancelled().await;
            Err(echo_agent::error::ReactError::Agent(Box::new(
                echo_agent::error::AgentError::Interrupted,
            )))
        })
    }
    fn model_name(&self) -> &str {
        "ordinary-cancel-before-child"
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_cancel_at_safe_boundary_joins_original_model_without_child_effects()
-> anyhow::Result<()> {
    ordinary_production_scenario(
        "tasks::task_runtime::task_tools::execution_scope_tests::production_cancel_at_safe_boundary_joins_original_model_without_child_effects",
        Box::pin(async {
            let child = Arc::new(TwoReadChild::default());
            let fixture = Arc::new(Fixture::new_with_child_client(Some(child.clone())).await?);
            let root = Arc::new(SafeBoundaryCancelRoot { calls: AtomicUsize::new(0), entered: tokio::sync::Notify::new(), producer_closed: Arc::new(AtomicBool::new(false)) });
            fixture.agent.write({ let root=root.clone(); move |agent|agent.set_llm_client(root) }).await;
            let baseline = ordinary_effect_snapshot(&fixture, &child)?;
            let mut driver = tokio::spawn({let fixture=fixture.clone(); async move {fixture.drive("cancel-before-child-turn").await}});
            let result: anyhow::Result<()> = async {
                tokio::time::timeout(std::time::Duration::from_secs(30), root.entered.notified()).await?;
                assert!(!driver.is_finished(), "the real model future is still awaiting its original cancellation");
                assert!(!root.producer_closed.load(Ordering::SeqCst));
                fixture.foreground_cancel.cancel();
                let receipt = tokio::time::timeout(std::time::Duration::from_secs(30), &mut driver).await???;
                assert!(!matches!(receipt.outcome,echo_agent::runtime::TurnOutcome::Completed), "cancellation cannot be reported as successful: {receipt:?}");
                assert!(root.producer_closed.load(Ordering::SeqCst), "driver completion must follow the actual model future's physical end");
                let run_id = super::formal_run_id_for_turn("cancel-before-child-turn");
                tokio::time::timeout(std::time::Duration::from_secs(30), fixture.store.wait_for_run_driver_idle(&run_id)).await?;
                assert!(!fixture.store.is_run_active(&run_id));
                assert_eq!(root.calls.load(Ordering::SeqCst), 2);
                assert_eq!(child.factory_model_bindings.load(Ordering::SeqCst), baseline.0);
                assert_eq!(child.requests.lock().unwrap_or_else(|error|error.into_inner()).len(), 0);
                let invocations = crate::tasks::task_runtime::agent_invocation_store::AgentInvocationStore::read_parent_page(&fixture.store,&run_id,None,16)?;
                assert!(invocations.items.is_empty());
                let foreign_conversation_tools: i64 = fixture.database.read_blocking(None, |connection|connection.query_row("SELECT count(*) FROM echo_agent_tool_execution WHERE conversation_id IS NOT NULL AND conversation_id <> 'scope-conversation'",[],|row|row.get(0)).map_err(sql_failure))?;
                assert_eq!(foreign_conversation_tools, 0, "no child read/tool effect may start after the safe cancellation boundary");
                assert!(fixture.seen.results.lock().unwrap_or_else(|error|error.into_inner()).iter().all(|(name,_)|name!="agent_tool" && name!="read_file"));
                Ok(())
            }.await;
            fixture.foreground_cancel.cancel();
            let joined = if driver.is_finished() { Ok(()) } else { tokio::time::timeout(std::time::Duration::from_secs(30), &mut driver).await.map(|_|()).map_err(anyhow::Error::from) };
            let closed = fixture.finish().await;
            result?;
            joined?;
            closed
        }),
    ).await
}

const APP_WAVE_FIRST: &str = "sqlite_wave_first";
const APP_WAVE_LATER: &str = "sqlite_wave_later";
const APP_WAVE_CONTENT: &str = "original physical read reached EOF 中文🙂";
const APP_WAVE_STEER: &str = "APP_SQLITE_WAVE_STEER: reconsider the unstarted second read";

#[derive(Clone, Copy, Debug)]
enum AppWaveControl {
    Steer,
    Cancel,
}
impl AppWaveControl {
    fn label(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::Cancel => "cancel",
        }
    }
}

struct AppWaveEffects {
    first_entered: tokio::sync::Notify,
    release_first: tokio::sync::Semaphore,
    first_calls: AtomicUsize,
    later_calls: AtomicUsize,
    first_eof: AtomicBool,
    physical_contexts: Mutex<Vec<Value>>,
}
impl Default for AppWaveEffects {
    fn default() -> Self {
        Self {
            first_entered: tokio::sync::Notify::new(),
            release_first: tokio::sync::Semaphore::new(0),
            first_calls: AtomicUsize::new(0),
            later_calls: AtomicUsize::new(0),
            first_eof: AtomicBool::new(false),
            physical_contexts: Mutex::new(Vec::new()),
        }
    }
}
struct ReleaseAppWave(Arc<AppWaveEffects>);
impl Drop for ReleaseAppWave {
    fn drop(&mut self) {
        self.0.release_first.add_permits(1);
    }
}

struct AppWaveReadTool {
    first: bool,
    effects: Arc<AppWaveEffects>,
}
impl echo_agent::tools::Tool for AppWaveReadTool {
    fn name(&self) -> &str {
        if self.first {
            APP_WAVE_FIRST
        } else {
            APP_WAVE_LATER
        }
    }
    fn description(&self) -> &str {
        "sqlite_wave original read with a sequential execution barrier"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"},"marker":{"type":"string"}},"required":["path","marker"],"additionalProperties":false})
    }
    fn risk_level(&self) -> echo_agent::tools::ToolRiskLevel {
        echo_agent::tools::ToolRiskLevel::ReadOnly
    }
    fn allows_parallel_batch_execution(&self) -> bool {
        false
    }
    fn execute_with_context<'a>(
        &'a self,
        parameters: echo_agent::tools::ToolParameters,
        context: &'a echo_agent::tools::ToolContext,
    ) -> BoxFuture<'a, echo_agent::error::Result<ToolResult>> {
        Box::pin(async move {
            self.effects
                .physical_contexts
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(json!({
                    "run_id":context.run_id,"conversation_id":context.conversation_id,
                    "turn_id":context.turn_id,"message_id":context.message_id,
                    "call_id":context.call_id,"execution_id":context.execution_id,
                    "invocation":context.canonical_invocation.as_deref(),
                }));
            if self.first {
                self.effects.first_calls.fetch_add(1, Ordering::SeqCst);
                self.effects.first_entered.notify_one();
                let permit = self
                    .effects
                    .release_first
                    .acquire()
                    .await
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                permit.forget();
            } else {
                self.effects.later_calls.fetch_add(1, Ordering::SeqCst);
            }
            let path = parameters
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "actual wave read lost original path".into(),
                    )
                })?;
            // A real local read returns only after its original file is closed.
            let bytes = std::fs::read(path)?;
            if self.first {
                self.effects.first_eof.store(true, Ordering::SeqCst);
            }
            Ok(ToolResult::success(String::from_utf8(bytes).map_err(
                |error| echo_agent::error::ReactError::Other(error.to_string()),
            )?))
        })
    }
}

struct AppTwoWaveModel {
    calls: AtomicUsize,
    path: std::path::PathBuf,
    control: AppWaveControl,
}
impl AppTwoWaveModel {
    fn call_id(&self, first: bool) -> String {
        format!(
            "app-wave-{}-{}",
            self.control.label(),
            if first { "first" } else { "later" }
        )
    }
    fn arguments(&self, first: bool) -> Value {
        json!({"path":self.path,"marker":format!("{}-{} 中文🙂",self.control.label(),if first { "first" } else { "later" })})
    }
}
impl LlmClient for AppTwoWaveModel {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        nonstream(request)
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => scripted_call(
                "tool_search",
                json!({"query":"sqlite_wave","limit":2}),
                request,
            ),
            1 => {
                let visible = request.tools.as_deref().unwrap_or_default();
                if ![APP_WAVE_FIRST, APP_WAVE_LATER]
                    .iter()
                    .all(|name| visible.iter().any(|tool| tool.function.name == *name))
                {
                    return Box::pin(async {
                        Err(echo_agent::error::ReactError::Other(
                            "actual original wave tools were not discovered".into(),
                        ))
                    });
                }
                let calls = [true, false]
                    .into_iter()
                    .map(|first| echo_agent::llm::types::ToolCall {
                        provider_source: None,
                        id: self.call_id(first),
                        call_type: "function".into(),
                        function: echo_agent::llm::types::FunctionCall {
                            name: if first {
                                APP_WAVE_FIRST
                            } else {
                                APP_WAVE_LATER
                            }
                            .into(),
                            arguments: self.arguments(first).to_string(),
                        },
                    })
                    .collect();
                Box::pin(async move {
                    MockLlmClient::new()
                        .then_tool_calls(calls)
                        .chat_stream(request)
                        .await
                })
            }
            _ => {
                let text = request
                    .messages
                    .iter()
                    .filter_map(|message| message.text_content())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !matches!(self.control, AppWaveControl::Steer)
                    || !text.contains(APP_WAVE_STEER)
                    || !text.contains(APP_WAVE_CONTENT)
                {
                    return Box::pin(async {
                        Err(echo_agent::error::ReactError::Other("next model request did not consume real first result and drained steer".into()))
                    });
                }
                scripted_answer(
                    "The first read finished; the proposed later read was not executed.",
                    request,
                )
            }
        }
    }
    fn model_name(&self) -> &str {
        "app-original-two-wave-model"
    }
}

struct NoToolResultObserver;
impl ChatSink for NoToolResultObserver {
    fn on_event(&self, _event: ChatDriverEvent) -> bool {
        true
    }
}

async fn app_two_wave_control_scenario(control: AppWaveControl) -> anyhow::Result<()> {
    let fixture = Arc::new(
        Fixture::new_with_child_client(Some(Arc::new(OrdinaryChildModel::default()))).await?,
    );
    let runtime = fixture
        .runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("two-wave test needs its original production runtime"))?
        .clone();
    let state = fixture
        .state
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("original production state absent"))?;
    let critiques_before = production_scenario::production_scenario_critic_requests(state)
        .map_err(anyhow::Error::msg)?;
    assert!(
        critiques_before.is_empty(),
        "fresh scenario must not run a hidden critique"
    );
    let (critic_owner, critic_model, cache_user_id) = fixture
        .agent
        .read(|agent| {
            (
                agent.critic_owner().map(str::to_owned),
                agent.llm_config().map(|config| config.model.clone()),
                agent.config().get_cache_user_id().map(str::to_owned),
            )
        })
        .await;
    assert_eq!(
        critic_owner.as_deref(),
        Some(crate::infra::EKO_MODEL_CRITIC_OWNER)
    );
    let effects = Arc::new(AppWaveEffects::default());
    let release = ReleaseAppWave(effects.clone());
    let path = fixture
        .root
        .path()
        .join(format!("original-wave-{}.txt", control.label()));
    std::fs::write(&path, APP_WAVE_CONTENT)?;
    let model = Arc::new(AppTwoWaveModel {
        calls: AtomicUsize::new(0),
        path,
        control,
    });
    fixture
        .agent
        .write({
            let model = model.clone();
            let effects = effects.clone();
            move |agent| {
                agent.tool_manager().register(Box::new(AppWaveReadTool {
                    first: true,
                    effects: effects.clone(),
                }));
                agent.tool_manager().register(Box::new(AppWaveReadTool {
                    first: false,
                    effects,
                }));
                agent.set_llm_client(model);
            }
        })
        .await;
    let turn_id = format!("app-two-wave-{}", control.label());
    let run_id = super::formal_run_id_for_turn(&turn_id);
    let resources = Arc::new(ChatResources {
        execution_scope: runtime.execution_scope().clone(),
        workspace_io_receipt: Some(runtime.workspace_io_receipt()),
        pool: runtime.pool(),
        store: runtime.task_runtime(),
        sink: Arc::new(NoToolResultObserver),
        webhook_emitter: None,
        conv_id: Some("scope-conversation".into()),
        root_message_id: turn_id.clone(),
        attachments: Vec::new(),
        cancel: fixture.foreground_cancel.clone(),
        review_integration: None,
        memory_generation: None,
        human_loop_provider: None,
    });
    let mut driver = tokio::spawn({
        let fixture = fixture.clone();
        async move {
            let turn = crate::prepared_turn::PreparedUserTurn::runtime_instruction(
                "Use the discovered original sqlite_wave tools under this bound invocation.",
            );
            Box::pin(crate::chat_driver::drive_chat_turn(
                &fixture.agent,
                &turn,
                resources,
                None,
            ))
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
        }
    });
    let result: anyhow::Result<()> = async {
        effects.first_entered.notified().await;
        assert_eq!(effects.first_calls.load(Ordering::SeqCst),1);
        assert_eq!(effects.later_calls.load(Ordering::SeqCst),0);
        assert!(!effects.first_eof.load(Ordering::SeqCst));
        assert!(!driver.is_finished());
        let repository = runtime.tool_executions();
        assert!(repository.shares_database_owner(&fixture.database)?);
        let owner = crate::tool_execution::ToolExecutionOwner::Chat {message_id:turn_id.clone()};
        let first_id = model.call_id(true);
        let later_id = model.call_id(false);
        let first_running = repository.checked_summary_for("global",&owner,&first_id)?.ok_or_else(||anyhow::anyhow!("original admitted first tool was not saved"))?;
        assert_eq!(first_running.status,crate::tool_execution::ToolExecutionStatus::Running);
        assert!(repository.checked_summary_for("global",&owner,&later_id)?.is_none(),"later wave has not been admitted or saved as started");
        let mut steer = match control {
            AppWaveControl::Steer => Some(fixture.agent.read(|agent|agent.steer_input_tracked(Some(&turn_id),echo_agent::llm::types::Message::user(APP_WAVE_STEER.to_string()))).await?),
            AppWaveControl::Cancel => {fixture.foreground_cancel.cancel();None},
        };
        if let Some(receipt) = steer.as_ref() {
            assert_eq!(receipt.turn_id(),turn_id);
            assert!(matches!(receipt.state(),echo_agent::agent::AgentSteerState::Accepted),"steer enqueue is not yet consumption while the original first tool owns the wave");
        }
        assert!(!driver.is_finished(),"neither control may drop the original physical first read");
        assert!(!effects.first_eof.load(Ordering::SeqCst));
        effects.release_first.add_permits(1);
        let receipt = (&mut driver).await??;
        assert!(effects.first_eof.load(Ordering::SeqCst),"root settlement must follow the real first file's EOF/close");
        fixture.store.wait_for_run_driver_idle(&run_id).await;
        assert!(!fixture.store.is_run_active(&run_id));
        match control {
            AppWaveControl::Steer => {
                assert!(matches!(receipt.outcome,echo_agent::runtime::TurnOutcome::Completed),"{receipt:?}");
                assert!(matches!(steer.as_mut().unwrap().wait_for_turn_settled().await,echo_agent::agent::AgentSteerState::TurnSettled {outcome:echo_agent::agent::AgentSteerTurnOutcome::Completed,drained:true}));
                assert_eq!(model.calls.load(Ordering::SeqCst),3);
            }
            AppWaveControl::Cancel => {
                assert!(matches!(receipt.outcome,echo_agent::runtime::TurnOutcome::Cancelled),"{receipt:?}");
                assert_eq!(model.calls.load(Ordering::SeqCst),2);
            }
        }
        let critiques = production_scenario::production_scenario_critic_requests(state)
            .map_err(anyhow::Error::msg)?;
        assert_eq!(production_scenario::production_scenario_unscripted_main_calls(state)
            .map_err(anyhow::Error::msg)?,0,"an unplanned default model request cannot hide a replay");
        assert_eq!(fixture.agent.read(|agent|agent.critic_owner().map(str::to_owned)).await,critic_owner);
        match control {
            AppWaveControl::Steer => {
                assert_eq!(critiques.len(),1,"the original named LlmCritic must actually evaluate the final candidate");
                let critique=&critiques[0];
                assert_eq!(Some(critique.model.clone()),critic_model);
                assert_eq!(critique.user_id,cache_user_id);
                assert!(matches!(critique.response_format.as_ref(),Some(echo_agent::llm::ResponseFormat::JsonSchema {json_schema}) if json_schema.name=="critique_output"));
                let candidate=receipt.final_answer.as_deref().ok_or_else(||anyhow::anyhow!("accepted actual final candidate absent"))?;
                let sent=critique.messages.iter().filter_map(|message|message.text_content()).collect::<Vec<_>>().join("\n");
                assert!(sent.contains(candidate) && sent.contains(APP_WAVE_STEER),"real critique request must include the actual candidate and consumed steering task");
            }
            AppWaveControl::Cancel => assert!(critiques.is_empty(),"a cancelled root with no final candidate cannot invent a critique"),
        }
        assert_eq!(effects.first_calls.load(Ordering::SeqCst),1);
        assert_eq!(effects.later_calls.load(Ordering::SeqCst),0);
        let physical = effects.physical_contexts.lock().unwrap_or_else(|error|error.into_inner()).clone();
        assert_eq!(physical.len(),1);
        assert_eq!(physical[0]["run_id"],json!(run_id));
        assert_eq!(physical[0]["conversation_id"],json!("scope-conversation"));
        assert_eq!(physical[0]["turn_id"],json!(turn_id));
        assert_eq!(physical[0]["call_id"],json!(first_id));
        assert!(physical[0]["execution_id"].as_str().is_some_and(|id|!id.is_empty()));
        for first in [true,false] {
            let call_id=model.call_id(first);
            let summary=repository.checked_summary_for("global",&owner,&call_id)?.ok_or_else(||anyhow::anyhow!("original wave canonical row missing: {call_id}"))?;
            assert_eq!(summary.database_id,fixture.database.database_id());
            assert_eq!(summary.workspace_id,"global");
            assert_eq!(summary.conversation_id.as_deref(),Some("scope-conversation"));
            assert_eq!(summary.run_id.as_deref(),Some(run_id.as_str()));
            assert_eq!(summary.owner,owner);
            assert_eq!(summary.call_id,call_id);
            let detail=repository.detail_manifest("global",&summary.detail_ref)?;
            assert_eq!(detail.invocation.requested_name,if first {APP_WAVE_FIRST}else{APP_WAVE_LATER});
            assert_eq!(detail.invocation.name,detail.invocation.requested_name);
            assert_eq!(detail.invocation.requested_args,model.arguments(first));
            assert_eq!(detail.invocation.args,detail.invocation.requested_args);
            assert!(detail.invocation.rewrites.is_empty());
            let actual=detail.result.ok_or_else(||anyhow::anyhow!("saved wave row lacks canonical terminal result"))?;
            if first {
                assert_eq!(summary.status,crate::tool_execution::ToolExecutionStatus::Succeeded);
                assert!(actual.success);
                assert_eq!(actual.output,APP_WAVE_CONTENT);
            } else {
                assert!(!actual.success);
                let failure=actual.failure.as_ref().ok_or_else(||anyhow::anyhow!("not-executed result lacks typed failure"))?;
                assert_eq!(failure.side_effect,echo_agent::tools::ToolSideEffect::None);
                let (category,status)=match control {
                    AppWaveControl::Steer=>(echo_agent::tools::ToolFailureCategory::Permanent,crate::tool_execution::ToolExecutionStatus::Failed),
                    AppWaveControl::Cancel=>(echo_agent::tools::ToolFailureCategory::Cancelled,crate::tool_execution::ToolExecutionStatus::Cancelled),
                };
                assert_eq!(failure.category,category);
                assert_eq!(summary.status,status);
                let cause = match control { AppWaveControl::Steer => "steering input", AppWaveControl::Cancel => "cancelled" };
                assert!(actual.error.as_ref().is_some_and(|error|error.contains(cause)));
            }
            let counts:(i64,i64)=fixture.database.read_blocking(None,|connection|{
                Ok((connection.query_row("SELECT count(*) FROM echo_agent_tool_execution WHERE detail_ref=?1 AND run_id=?2",echo_agent::sqlite::rusqlite::params![summary.detail_ref,run_id],|row|row.get(0)).map_err(sql_failure)?,
                    connection.query_row("SELECT count(*) FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind='envelope'",[&summary.detail_ref],|row|row.get(0)).map_err(sql_failure)?))
            })?;
            assert_eq!(counts,(1,1),"one canonical logical terminal envelope per proposed call");
        }
        assert!(fixture.seen.results.lock().unwrap_or_else(|error|error.into_inner()).is_empty(),"the observing surface never received or rebuilt these rows");
        Ok(())
    }.await;
    fixture.foreground_cancel.cancel();
    drop(release);
    let closed = fixture.finish().await;
    if !driver.is_finished() {
        let _original_end = (&mut driver).await;
    }
    result?;
    closed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_unadmitted_wave_results_are_saved_once_without_observers() -> anyhow::Result<()>
{
    ordinary_production_scenario(
        "tasks::task_runtime::task_tools::execution_scope_tests::production_unadmitted_wave_results_are_saved_once_without_observers",
        Box::pin(async {
            tokio::time::timeout(std::time::Duration::from_secs(30),async {
                for control in [AppWaveControl::Steer,AppWaveControl::Cancel] {
                    Box::pin(app_two_wave_control_scenario(control)).await?;
                }
                Ok::<_,anyhow::Error>(())
            }).await?
        }),
    ).await
}

#[path = "root_model_scope_tests.rs"]
mod root_model_scope_tests;
