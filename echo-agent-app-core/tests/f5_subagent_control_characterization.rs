//! F5：生产装配下普通子会话/调用的精确控制边界。
//!
//! 原应用图 source/断言映射保存在本 Goal evidence；Framework 独立图不删除。
//! 这里不构造scope、current行或claim；仅模型transport和无外部效果的工具屏障受控。

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use echo_agent::{
    agent::{Agent, AgentEvent, CancellationToken},
    error::ReactError,
    llm::{ChatChunk, ChatRequest, ChatResponse, LlmClient},
    memory::NewConversation,
    runtime::TurnOutcome,
    subagent::{FnAgentFactory, SubagentExecutor},
    testing::MockLlmClient,
    tools::{Tool, ToolContext, ToolParameters, ToolResult, ToolRiskLevel},
};
use echo_agent_app_core::api::{
    agent_control::{
        AgentControlService, AgentListRequest, AgentListScope, AgentMessageDelivery,
        AgentMessageRequest, AgentTarget, OrdinaryInvocationTarget,
    },
    chat_driver::{ChatDriverEvent, ChatSink},
    chat_event_log::{ChatSurface, bind_surface_chat_sink},
    chat_resources::ChatResources,
    config::EkoConfig,
    foreground_turn::{ForegroundTurnSurface, drive_foreground_pooled_chat},
    infra::{self, AgentCreateParams},
    prepared_turn::{InstructionAuthorship, PreparedUserTurn},
    runtime::{AgentRuntime, ApplicationLifecycleReason, ApplicationServices},
    state::ScopedChatRuntime,
    tasks::task_runtime::{
        TaskRuntimeStore,
        agent_invocation_store::{
            AgentInvocationCommandPhase, AgentInvocationStatus, AgentInvocationStore,
        },
    },
};
use futures::{future::BoxFuture, stream::BoxStream};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, mpsc, oneshot};

const SELECTOR: &str =
    "ordinary_invocation_target_is_exact_and_continued_work_keeps_original_control_boundaries";
const CHILD_ROOT: &str = "ECHO_F5_ORDINARY_CONTROL_CHILD_ROOT";
const GUIDANCE: &str = "F5_ORIGINAL_GUIDANCE_仅一次";
const CHILD_ANSWER: &str = "F5原子会话已完成受控工作";
const PARENT_CONVERSATION: &str = "f5-original-conversation";
const GATE: &str = "f5_control_read_barrier";

fn failure(message: impl std::fmt::Display) -> ReactError {
    ReactError::Other(message.to_string())
}
fn nonstream(request: ChatRequest) -> BoxFuture<'static, echo_agent::error::Result<ChatResponse>> {
    let answer = match request.response_format.as_ref() {
        Some(echo_agent::llm::ResponseFormat::JsonSchema { json_schema })
            if json_schema.name == "critique_output" =>
        {
            r#"{"score":10.0,"passed":true,"feedback":"original controlled evidence complete","suggestions":[]}"#
        }
        _ => r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#,
    };
    Box::pin(async move {
        MockLlmClient::new()
            .with_response(answer)
            .chat(request)
            .await
    })
}
fn call(
    name: &str,
    args: Value,
    request: ChatRequest,
    ordinal: usize,
) -> BoxFuture<
    'static,
    echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
> {
    let client = MockLlmClient::new().then_tool_call(
        format!("f5-call-{name}-{ordinal}"),
        name,
        args.to_string(),
    );
    Box::pin(async move { client.chat_stream(request).await })
}
fn answer(
    text: &str,
    request: ChatRequest,
) -> BoxFuture<
    'static,
    echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
> {
    let client = MockLlmClient::new().with_response(text.to_string());
    Box::pin(async move { client.chat_stream(request).await })
}

#[derive(Default)]
struct RootModel {
    requests: AtomicUsize,
    session: Mutex<Option<String>>,
}
impl LlmClient for RootModel {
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
        let ordinal = self.requests.fetch_add(1, Ordering::SeqCst);
        match ordinal % 3 {
            0 => call(
                "tool_search",
                json!({"query":"agent_tool"}),
                request,
                ordinal,
            ),
            1 => {
                let mut args = json!({"agent_name":"summarizer","task":"执行一次原只读工具屏障并报告结果；不建立任务图","background":false});
                if let Some(session) = self
                    .session
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                {
                    args["session_id"] = json!(session);
                }
                call("agent_tool", args, request, ordinal)
            }
            _ => answer("原协调Agent已读取本次子调用结果", request),
        }
    }
    fn model_name(&self) -> &str {
        "f5-production-coordinator-controlled-transport"
    }
}
#[derive(Default)]
struct ChildModel {
    requests: AtomicUsize,
    originals: Mutex<Vec<ChatRequest>>,
}
impl LlmClient for ChildModel {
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
        let ordinal = self.requests.fetch_add(1, Ordering::SeqCst);
        self.originals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.clone());
        match ordinal % 3 {
            0 => call("tool_search", json!({"query":GATE}), request, ordinal),
            1 => call(GATE, json!({"ticket":ordinal}), request, ordinal),
            _ => answer(CHILD_ANSWER, request),
        }
    }
    fn model_name(&self) -> &str {
        "f5-production-child-controlled-transport"
    }
}

#[derive(Clone, Debug)]
struct GateFact {
    run: String,
    execution: String,
    conversation: String,
    turn: String,
}
#[derive(Clone)]
struct GateTool {
    entered: mpsc::UnboundedSender<GateFact>,
    release: Arc<Semaphore>,
    effects: Arc<AtomicUsize>,
}
impl Tool for GateTool {
    fn name(&self) -> &str {
        GATE
    }
    fn description(&self) -> &str {
        "Observe the original read invocation at a controlled safe boundary."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"ticket":{"type":"integer"}},"required":["ticket"],"additionalProperties":false})
    }
    fn risk_level(&self) -> ToolRiskLevel {
        ToolRiskLevel::ReadOnly
    }
    fn execute_with_context<'a>(
        &'a self,
        _params: ToolParameters,
        context: &'a ToolContext,
    ) -> BoxFuture<'a, echo_agent::error::Result<ToolResult>> {
        Box::pin(async move {
            let required = |value: &Option<String>, field: &str| {
                value
                    .clone()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| failure(format!("original child {field} absent")))
            };
            if context.delegation_scope.is_none() || context.resource_guards.is_empty() {
                return Err(failure(
                    "tool did not receive its production delegation owner/retention",
                ));
            }
            let fact = GateFact {
                run: required(&context.run_id, "run")?,
                execution: required(&context.execution_id, "execution")?,
                conversation: required(&context.conversation_id, "conversation")?,
                turn: required(&context.turn_id, "turn")?,
            };
            self.effects.fetch_add(1, Ordering::SeqCst);
            self.entered.send(fact).map_err(failure)?;
            let permit = self.release.acquire().await.map_err(failure)?;
            permit.forget();
            Ok(ToolResult::success("original read boundary completed"))
        })
    }
}
struct ReleaseOnDrop(Arc<Semaphore>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.add_permits(8);
    }
}
#[derive(Default)]
struct Sink {
    results: Mutex<Vec<ToolResult>>,
}
impl ChatSink for Sink {
    fn on_event(&self, event: ChatDriverEvent) -> bool {
        if let ChatDriverEvent::Agent(envelope) = event
            && let AgentEvent::ToolResult { name, result, .. } = envelope.payload
            && name == "agent_tool"
        {
            self.results
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(result);
        }
        true
    }
}
fn request(target: OrdinaryInvocationTarget, text: &str, command: &str) -> AgentMessageRequest {
    AgentMessageRequest {
        target: AgentTarget::AgentInvocation { target },
        text: text.to_string(),
        command_id: Some(command.into()),
        message_id: None,
        correlation_id: None,
        delivery: AgentMessageDelivery::Live,
        from: None,
    }
}

#[derive(Clone)]
struct ChildFixture {
    model: Arc<ChildModel>,
    gate: GateTool,
}

async fn drive(
    app: Arc<echo_agent_app_core::api::AppState>,
    scoped: ScopedChatRuntime,
    turn_id: String,
    root_model: Arc<RootModel>,
    child_fixture: ChildFixture,
    sink: Arc<Sink>,
    control: oneshot::Sender<(AgentControlService, Arc<SubagentExecutor>)>,
) -> Result<TurnOutcome> {
    let install_child = root_model
        .session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_none();
    let pool = scoped.pool().context("production pool absent")?;
    let lease = scoped
        .begin_turn(
            &app.session.foreground_turns,
            ForegroundTurnSurface::Gui,
            PARENT_CONVERSATION,
            turn_id.as_str(),
        )
        .await?;
    let runtime = scoped
        .task_runtime()
        .context("original TaskRuntime absent")?;
    let surface = bind_surface_chat_sink(
        ChatSurface::Gui,
        sink,
        scoped.chat_events(),
        scoped.tool_executions(),
        scoped.execution_scope().workspace_id(),
        Some(PARENT_CONVERSATION.into()),
        &turn_id,
    );
    let resources = Arc::new(ChatResources {
        execution_scope: scoped.execution_scope().clone(),
        workspace_io_receipt: Some(scoped.workspace_io_receipt()),
        pool: Some(pool.clone()),
        store: Some(runtime.clone()),
        sink: surface,
        webhook_emitter: None,
        conv_id: Some(PARENT_CONVERSATION.into()),
        root_message_id: turn_id.clone(),
        attachments: Vec::new(),
        cancel: CancellationToken::new(),
        review_integration: scoped.review_integration(),
        memory_generation: None,
        human_loop_provider: None,
        notification_source: None,
    });
    let child_params = Arc::new(AgentCreateParams {
        context_prepared_by_invocation: true,
        working_dir: Some(scoped.execution_scope().root().to_path_buf()),
        workspace_data_root: Some(scoped.product_data_root()),
        conversation_store: scoped.conversation_store(),
        state_store: scoped.runtime_state_store(),
        task_runtime_store: Some(runtime),
        command_cell_runtime: app.command_cell_runtime.clone(),
        product_data_io: Some(app.session.product_data_io.clone()),
        execution_scope: Some(scoped.execution_scope().clone()),
        ..Default::default()
    });
    let registry_owner = app.workspace.registry.clone();
    let router = app.agent_router.clone();
    let scope_for_control = scoped.clone();
    let turn = PreparedUserTurn {
        instruction: "按需委派本次受控只读工作，然后读取真实结果。".into(),
        resources: Vec::new(),
        authorship: InstructionAuthorship::User,
        agent_input: None,
    };
    let outcome = drive_foreground_pooled_chat(
        lease,
        pool,
        PARENT_CONVERSATION.into(),
        move |agent| async move {
            agent
                .write(move |agent| agent.set_llm_client(root_model))
                .await;
            let (registry, executor) = agent
                .read(|agent| {
                    (
                        agent.subagent_registry().clone(),
                        agent.subagent_executor().clone(),
                    )
                })
                .await;
            if install_child {
                // Ordinary delegation inherits the parent's tool allowlist.
                let parent_gate = child_fixture.gate.clone();
                agent
                    .read(move |agent| agent.tool_manager().try_register(Box::new(parent_gate)))
                    .await
                    .map_err(|error| error.to_string())?;
                let mut definition = registry
                    .resolve_registration("summarizer")
                    .await
                    .context("original work role absent")
                    .map_err(|error| error.to_string())?
                    .definition()
                    .clone();
                definition.tool_filter = Some(vec!["tool_search".into(), GATE.into()]);
                let factory = FnAgentFactory::new(move || {
                    let params = child_params.clone();
                    let ChildFixture { model, gate } = child_fixture.clone();
                    Box::pin(async move {
                        let mut child = infra::create_agent(&params, &EkoConfig::default())
                            .await
                            .map_err(failure)?;
                        child.set_llm_client(model);
                        child.tool_manager().register(Box::new(gate));
                        Ok(Box::new(child) as Box<dyn Agent>)
                    })
                });
                registry
                    .register_factory(definition, Arc::new(factory))
                    .await;
            }
            let service = AgentControlService::for_invocations(
                &scope_for_control,
                &executor,
                router,
                registry_owner,
            )
            .map_err(|error| error.to_string())?;
            control
                .send((service, executor))
                .map_err(|_| "original control observer closed".to_string())?;
            Ok(())
        },
        &turn,
        resources,
    )
    .await
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    Ok(outcome)
}

fn target_from(fact: &GateFact, generation: &str) -> OrdinaryInvocationTarget {
    OrdinaryInvocationTarget {
        workspace_id: "global".into(),
        parent_run_id: fact.run.clone(),
        session_id: fact.conversation.clone(),
        execution_id: fact.execution.clone(),
        scope_generation: generation.into(),
    }
}
async fn row_store(
    runtime: &Arc<TaskRuntimeStore>,
    target: &OrdinaryInvocationTarget,
) -> Result<AgentInvocationStore> {
    AgentInvocationStore::locate_session(
        runtime.clone(),
        &target.session_id,
        &target.scope_generation,
    )?
    .context("actual session current row absent")
}

async fn production_controls(root: &Path) -> Result<()> {
    let config = EkoConfig::default();
    let runtime = AgentRuntime::bootstrap(
        &config,
        AgentCreateParams {
            context_prepared_by_invocation: true,
            working_dir: Some(root.to_path_buf()),
            workspace_data_root: Some(root.join("user")),
            conversation_id: Some(PARENT_CONVERSATION.into()),
            ..Default::default()
        },
        root.join("user/mcp.json"),
    )
    .await?;
    let services = ApplicationServices::compose(
        &runtime,
        None,
        None,
        echo_agent::tools::permission::PermissionMode::Default,
    )
    .await?;
    let app = services.app_state.clone();
    let scoped = app
        .workspace_access()
        .chat_runtime_for_scope("global")
        .await?;
    let task_runtime = scoped
        .task_runtime()
        .context("production TaskRuntime absent")?;
    let database = task_runtime
        .sqlite_database()
        .context("production SQLite owner absent")?;
    ensure!(
        database.same_owner(&scoped.sqlite_database().map_err(anyhow::Error::msg)?),
        "production conversation and TaskRuntime owners differ"
    );
    scoped
        .ensure_conversation(NewConversation {
            conversation_id: PARENT_CONVERSATION.into(),
            user_id: "f5-isolated".into(),
            agent_type: None,
            title: Some("F5 original controls".into()),
        })
        .await?;
    let root_model = Arc::new(RootModel::default());
    let child_model = Arc::new(ChildModel::default());
    let effects = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Semaphore::new(0));
    let _release = ReleaseOnDrop(release.clone());
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let child_fixture = ChildFixture {
        model: child_model.clone(),
        gate: GateTool {
            entered: entered_tx,
            release: release.clone(),
            effects: effects.clone(),
        },
    };
    let sink = Arc::new(Sink::default());
    let generation = database.product_data_generation().to_owned();
    let mut first_target = None;
    let mut actual_calls = Vec::new();
    for ordinal in 0..2 {
        let (control_tx, control_rx) = oneshot::channel();
        let turn_id = format!("f5-original-turn-{ordinal}");
        let driver = tokio::spawn(drive(
            app.clone(),
            scoped.clone(),
            turn_id,
            root_model.clone(),
            child_fixture.clone(),
            sink.clone(),
            control_tx,
        ));
        let (service, _executor) =
            tokio::time::timeout(Duration::from_secs(30), control_rx).await??;
        let fact = tokio::time::timeout(Duration::from_secs(30), entered_rx.recv())
            .await?
            .context("original tool barrier never entered")?;
        let target = target_from(&fact, &generation);
        let inspected = service
            .inspect(AgentTarget::AgentInvocation {
                target: target.clone(),
            })
            .await?;
        ensure!(
            inspected.status == "running" && inspected.outcome.is_none(),
            "inspection invented a terminal outcome"
        );
        let discovered = service
            .list(AgentListRequest {
                scope: AgentListScope::AgentInvocation,
                workspace_id: Some("global".into()),
                group_id: None,
                status: Some("running".into()),
                limit: 32,
            })
            .await?;
        ensure!(
            discovered.entries.iter().any(|entry| entry.target
                == AgentTarget::AgentInvocation {
                    target: target.clone()
                }),
            "production discovery lost the original live call"
        );
        let encoded = serde_json::to_value(AgentTarget::AgentInvocation {
            target: target.clone(),
        })?;
        for field in [
            "type",
            "workspace_id",
            "parent_run_id",
            "session_id",
            "execution_id",
            "scope_generation",
        ] {
            ensure!(
                encoded.get(field).is_some(),
                "ordinary target field missing: {field}"
            );
        }
        for field in ["task_id", "plan_revision", "attempt", "claim_id"] {
            ensure!(
                encoded.get(field).is_none(),
                "ordinary target fabricated {field}"
            );
        }
        ensure!(
            fact.turn == fact.execution && fact.conversation == target.session_id,
            "child window or execution identity drifted"
        );
        let stores = row_store(&task_runtime, &target).await?;
        let active = stores
            .call(&target.execution_id)?
            .context("actual call disappeared")?;
        ensure!(
            active.invocation.status == AgentInvocationStatus::Running,
            "tool ran without a Running current call"
        );
        for wrong in [
            OrdinaryInvocationTarget {
                workspace_id: "another-workspace".into(),
                ..target.clone()
            },
            OrdinaryInvocationTarget {
                parent_run_id: "missing-source-run".into(),
                ..target.clone()
            },
            OrdinaryInvocationTarget {
                session_id: "missing-session".into(),
                ..target.clone()
            },
            OrdinaryInvocationTarget {
                execution_id: "another-execution".into(),
                ..target.clone()
            },
            OrdinaryInvocationTarget {
                scope_generation: "retired-product-generation".into(),
                ..target.clone()
            },
        ] {
            ensure!(
                service
                    .inspect(AgentTarget::AgentInvocation { target: wrong })
                    .await
                    .is_err(),
                "wrong ordinary identity was accepted"
            );
        }
        if let Some(first) = first_target.as_ref() {
            let first: &OrdinaryInvocationTarget = first;
            ensure!(
                first.session_id == target.session_id && first.execution_id != target.execution_id,
                "continuation must explicitly retain session and create a new execution"
            );
            let command_before = stores
                .command("f5-original-message")?
                .context("original command disappeared")?;
            ensure!(
                service
                    .message(request(
                        target.clone(),
                        "must not retarget original command",
                        "f5-original-message"
                    ))
                    .await
                    .is_err(),
                "same command id crossed to a new invocation"
            );
            let command_after = stores
                .command("f5-original-message")?
                .context("original command disappeared after conflicting request")?;
            ensure!(
                command_after.command.command_id == command_before.command.command_id
                    && command_after.command.execution_id == command_before.command.execution_id
                    && command_after.command.session_id == command_before.command.session_id
                    && command_after.command.message_sha256
                        == command_before.command.message_sha256
                    && command_after.revision >= command_before.revision,
                "conflicting command changed its original CAS/current identity"
            );
        }
        let command_id = if ordinal == 0 {
            "f5-original-message"
        } else {
            "f5-continued-message"
        };
        let message = service
            .message(request(target.clone(), GUIDANCE, command_id))
            .await?;
        ensure!(
            message.phase == "mailbox_accepted"
                && message.status == "mailbox_accepted"
                && !message.duplicate,
            "accepted queue fact must precede drain/turn settlement"
        );
        let duplicate = service
            .message(request(target.clone(), GUIDANCE, command_id))
            .await?;
        ensure!(
            duplicate.duplicate,
            "same command must reuse its original receipt"
        );
        ensure!(
            service
                .message(request(target.clone(), "different body", command_id))
                .await
                .is_err(),
            "command CAS accepted a conflicting body"
        );
        let queued = stores
            .command(command_id)?
            .context("message acceptance was not persisted")?;
        ensure!(
            queued.command.phase == AgentInvocationCommandPhase::MailboxAccepted,
            "tool barrier did not hold consumption at its original safe boundary"
        );
        ensure!(
            queued.command.message_sha256 == Some(hex::encode(Sha256::digest(GUIDANCE.as_bytes()))),
            "command digest changed at enqueue"
        );
        ensure!(
            effects.load(Ordering::SeqCst) == ordinal + 1
                && child_model.requests.load(Ordering::SeqCst) == (ordinal * 3) + 2,
            "message interrupted or replayed the active tool/model"
        );
        release.add_permits(1);
        ensure!(
            matches!(
                tokio::time::timeout(Duration::from_secs(30), driver).await???,
                TurnOutcome::Completed
            ),
            "original foreground driver did not complete successfully"
        );
        let settled = service
            .inspect(AgentTarget::AgentInvocation {
                target: target.clone(),
            })
            .await?;
        ensure!(
            settled.status == "settled" && settled.outcome.as_deref() == Some("completed"),
            "parent completion replaced actual call outcome"
        );
        let run_event_count = task_runtime.list_events(&target.parent_run_id, 0)?.len();
        let late = service
            .message(request(
                target.clone(),
                "late guidance must not execute",
                &format!("f5-late-{ordinal}"),
            ))
            .await?;
        ensure!(
            late.status == "rejected",
            "late guidance was accepted into a settled invocation"
        );
        ensure!(
            task_runtime.list_events(&target.parent_run_id, 0)?.len() == run_event_count,
            "late guidance appended an execution event"
        );
        ensure!(
            effects.load(Ordering::SeqCst) == ordinal + 1
                && child_model.requests.load(Ordering::SeqCst) == (ordinal + 1) * 3,
            "late guidance relaunched or replayed work"
        );
        let result = stores
            .result(&target.execution_id)?
            .context("settled call lost its verified result")?;
        ensure!(
            result
                .get("status")
                .or_else(|| result.pointer("/outcome/status"))
                .and_then(Value::as_str)
                == Some("completed"),
            "stored call result differs from actual outcome"
        );
        actual_calls.push(serde_json::to_value(
            stores
                .call(&target.execution_id)?
                .context("actual settled call missing from report")?,
        )?);
        if ordinal == 0 {
            *root_model
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(target.session_id.clone());
            first_target = Some(target);
        }
    }
    {
        let requests = child_model
            .originals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for index in [2_usize, 5] {
            let request = requests
                .get(index)
                .context("original post-tool model request absent")?;
            let copies: usize = request
                .messages
                .iter()
                .map(|message| {
                    message
                        .text_content()
                        .map(|text| text.matches(GUIDANCE).count())
                        .unwrap_or(0)
                })
                .sum();
            ensure!(
                copies == if index == 2 { 1 } else { 2 },
                "only-once mailbox consumption or continuing context changed"
            );
        }
        ensure!(
            requests
                .get(3)
                .is_some_and(|request| request.messages.iter().any(|message| message
                    .text_content()
                    .is_some_and(|text| text.contains(CHILD_ANSWER)))),
            "explicit continuation lost the original child context"
        );
    }
    ensure!(
        root_model.requests.load(Ordering::SeqCst) == 6
            && child_model.requests.load(Ordering::SeqCst) == 6
            && effects.load(Ordering::SeqCst) == 2,
        "ordinary model/tool counts differ from two intentional bounded calls"
    );
    database.read_blocking(None,|connection|{
        let violations:i64=connection.query_row("SELECT count(*) FROM pragma_foreign_key_check",[],|row|row.get(0)).map_err(failure)?;
        let graphs:i64=connection.query_row("SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')",[],|row|row.get(0)).map_err(failure)?;
        if violations!=0 || graphs!=0 {return Err(failure("ordinary controls produced invalid FK or an application graph"));} Ok(())
    })?;
    ensure!(
        serde_json::from_value::<AgentMessageDelivery>(json!("next_attempt")).is_err(),
        "retired next_attempt delivery was silently adopted"
    );
    let result_count = sink
        .results
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len();
    ensure!(
        result_count == 2,
        "ordinary tool results were duplicated or lost"
    );
    drop((app, scoped, task_runtime, database));
    let receipt = services
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    ensure!(
        receipt.is_clean(),
        "production lifecycle did not physically settle: {receipt:?}"
    );
    drop(runtime);
    std::fs::write(
        root.join("f5-report.json"),
        serde_json::to_vec_pretty(
            &json!({"selector":SELECTOR,"pid":std::process::id(),"ordinary_calls":2,"actual_calls":actual_calls,"stable_sessions":1,"coordinator_model_calls":6,"child_model_calls":6,"original_read_effects":2,"application_graph_tables":0,"foreign_key_violations":0,"actual_lifecycle_clean":true,"qualification":"production bootstrap/pool/scoped driver/registry/SQL/control with controlled model transport and no-external-effect read barrier; no GUI/live provider"}),
        )?,
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_invocation_target_is_exact_and_continued_work_keeps_original_control_boundaries()
-> Result<()> {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = PathBuf::from(root);
        ensure!(
            root.is_absolute() && root.starts_with(workspace().join(".echo-semantic/local")),
            "child root is not explicitly isolated inside this workspace"
        );
        ensure!(
            std::env::var_os("EKO_DATA_DIR").map(PathBuf::from) == Some(root.join("user")),
            "child EKO_DATA_DIR differs from its original isolated root"
        );
        return tokio::time::timeout(Duration::from_secs(90), production_controls(&root)).await?;
    }
    // 一个普通选择器自fork，避免并行测试中更改进程环境或读取用户默认数据。
    // 父、子都真实执行同一test；没有新ignored探针、私有scope或成功空壳。
    let evidence = workspace().join(".echo-semantic/local/sqlite-goal-20261113-r01/finalization-r01/no-dag-adoption-r101/f5-runs");
    std::fs::create_dir_all(&evidence)?;
    let root = tempfile::Builder::new()
        .prefix("original-control-")
        .tempdir_in(&evidence)?
        .keep();
    std::fs::create_dir(root.join("user"))?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", SELECTOR, "--nocapture", "--test-threads=1"])
        .env(CHILD_ROOT, &root)
        .env("EKO_DATA_DIR", root.join("user"))
        .output()?;
    std::fs::write(root.join("child.stdout"), &output.stdout)?;
    std::fs::write(root.join("child.stderr"), &output.stderr)?;
    std::fs::write(
        root.join("child-exit.json"),
        serde_json::to_vec_pretty(
            &json!({"status":output.status.to_string(),"exit_code":output.status.code(),"selector":SELECTOR,"stdout_bytes":output.stdout.len(),"stderr_bytes":output.stderr.len()}),
        )?,
    )?;
    ensure!(
        output.status.success(),
        "original isolated production child failed; preserved evidence: {}",
        root.display()
    );
    let report: Value = serde_json::from_slice(&std::fs::read(root.join("f5-report.json"))?)?;
    ensure!(
        report.get("selector").and_then(Value::as_str) == Some(SELECTOR)
            && report.get("ordinary_calls").and_then(Value::as_u64) == Some(2),
        "child selector or actual nonzero scenario proof missing"
    );
    println!("f5 ordinary production control evidence={}", root.display());
    Ok(())
}
fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}
