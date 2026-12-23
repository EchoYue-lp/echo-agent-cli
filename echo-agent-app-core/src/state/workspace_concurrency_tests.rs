//! Real workspace-host admission, producer, SQLite and reply boundaries.
//! Controlled model transports select calls; they never supply stored results,
//! install invocation scopes, or directly seed permission approvals.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use echo_agent::agent::{AgentHandle, CancellationToken};
use echo_agent::human_loop::HumanLoopProvider;
use echo_agent::llm::types::Role;
use echo_agent::llm::{ChatChunk, ChatRequest, ChatResponse, LlmClient};
use echo_agent::memory::NewConversation;
use echo_agent::runtime::TurnOutcome;
use echo_agent::testing::MockLlmClient;
use futures::FutureExt;
use futures::future::{BoxFuture, LocalBoxFuture};
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, broadcast};

use super::workspace_transition_tests::{
    ExtensionScenarioDirectory, extension_scenario_directory, isolated_extension_scenario,
    production_scenario_state,
};
use super::{AppState, ScopedChatRuntime};
use crate::chat_driver::{ChatDriverEvent, ChatSink, InputReceiptObserver};
use crate::chat_resources::ChatResources;
use crate::foreground_turn::{ForegroundTurnSurface, drive_foreground_chat_with_source_ingress};
use crate::hitl::{
    ChannelHumanLoopProvider, ChannelHumanLoopResolution, HitlRequestIdentity, HitlRequestKind,
    HitlRequestOutcome, HitlRequestScope,
};
use crate::tasks::task_runtime::{TaskRunStatus, work_arrangement::WorkArrangementStore};
use crate::tool_execution::{ToolExecutionOwner, ToolExecutionStatus};
use crate::workspace::{Workspace, WorkspaceKind};

const WAIT: Duration = Duration::from_secs(5);
const A: &str = "workspace-conversation-a";
const B: &str = "workspace-conversation-b";
const RULE: &str = "ORIGINAL_WORKSPACE_CONCURRENCY_RULE";
const FOREIGN_RULE: &str = "FOREIGN_FOCUSED_WORKSPACE_RULE";

#[derive(Clone, Copy)]
enum Scenario {
    NativeOverlap,
    SessionApproval,
    DeferredModeMirror,
    HumanInput,
}

struct ModelGate {
    entered: AtomicUsize,
    release: Semaphore,
}

impl ModelGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: AtomicUsize::new(0),
            release: Semaphore::new(0),
        })
    }
    async fn wait_for_both(&self) -> Result<()> {
        tokio::time::timeout(WAIT, async {
            while self.entered.load(Ordering::Acquire) != 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("both actual model producers must overlap")?;
        Ok(())
    }
}

struct Model {
    scenario: Scenario,
    first_requests: Option<Arc<ModelGate>>,
    requests: Mutex<HashMap<String, Vec<ChatRequest>>>,
}

impl Model {
    fn new(scenario: Scenario, first_requests: Option<Arc<ModelGate>>) -> Arc<Self> {
        Arc::new(Self {
            scenario,
            first_requests,
            requests: Mutex::new(HashMap::new()),
        })
    }

    fn captured(&self, marker: &str) -> Vec<ChatRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(marker)
            .cloned()
            .unwrap_or_default()
    }
}

fn request_marker(request: &ChatRequest) -> Result<String> {
    request
        .messages
        .iter()
        .rev()
        .filter(|message| message.role == Role::User)
        .filter_map(|message| message.content.as_text())
        .find_map(|text| {
            [
                "OVERLAP_A_ONLY",
                "OVERLAP_B_ONLY",
                "APPROVAL_A_FIRST",
                "APPROVAL_A_AGAIN",
                "APPROVAL_A_REGRANT_AFTER_POLICY",
                "DELETE_RECREATE_A_OLD",
                "DELETE_RECREATE_A_NEW_FIRST",
                "DELETE_RECREATE_A_NEW_SECOND",
                "APPROVAL_B_FIRST",
                "HUMAN_A_ONLY",
                "HUMAN_B_ONLY",
            ]
            .into_iter()
            .find(|marker| text.contains(marker))
            .map(str::to_string)
        })
        .ok_or_else(|| anyhow::anyhow!("actual model request lost its original user marker"))
}

fn scripted_call(
    name: &str,
    args: Value,
    request: ChatRequest,
) -> BoxFuture<
    'static,
    echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
> {
    let client = MockLlmClient::new()
        .with_model_name("managed-scope-model")
        .then_tool_call(
            format!("workspace-{name}-{}", request.messages.len()),
            name,
            args.to_string(),
        );
    Box::pin(async move { client.chat_stream(request).await })
}

impl LlmClient for Model {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        let critique = matches!(request.response_format.as_ref(),
            Some(echo_agent::llm::ResponseFormat::JsonSchema { json_schema })
                if json_schema.name == "critique_output");
        let response = if critique {
            r#"{"score":10.0,"passed":true,"feedback":"original controlled work completed","suggestions":[]}"#
        } else {
            r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#
        };
        Box::pin(async move {
            MockLlmClient::new()
                .with_response(response)
                .chat(request)
                .await
        })
    }

    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        let captured = request_marker(&request).map(|marker| {
            let mut all = self.requests.lock().unwrap_or_else(|e| e.into_inner());
            let requests = all.entry(marker.clone()).or_default();
            let ordinal = requests.len();
            requests.push(request.clone());
            (marker, ordinal)
        });
        let scenario = self.scenario;
        let gate = self.first_requests.clone();
        Box::pin(async move {
            let (marker, ordinal) =
                captured.map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?;
            if ordinal == 0
                && let Some(gate) = gate
            {
                gate.entered.fetch_add(1, Ordering::AcqRel);
                gate.release
                    .acquire()
                    .await
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?
                    .forget();
            }
            let lane = if marker.contains("_A_") { "A" } else { "B" };
            match (scenario, ordinal) {
                (Scenario::NativeOverlap, 0) => {
                    scripted_call(
                        "todo_update",
                        json!({
                            "todo_id":"same-item", "content":format!("private-{lane}-todo"),
                            "status":"in_progress", "expected_revision":"0"
                        }),
                        request,
                    )
                    .await
                }
                (Scenario::NativeOverlap, 1) => {
                    scripted_call(
                        "shell",
                        json!({
                            "command":format!("sh gate.sh {lane}"), "timeout":10
                        }),
                        request,
                    )
                    .await
                }
                (Scenario::NativeOverlap, 2) => {
                    scripted_call("todo_list", json!({}), request).await
                }
                (Scenario::SessionApproval, 0) => {
                    let command = if marker.starts_with("DELETE_RECREATE_A_NEW_") {
                        "printf '%s\\n' 'new-incarnation-effect' >> recreated-A.effects; printf approved-A".to_string()
                    } else {
                        format!("printf approved-{lane}")
                    };
                    scripted_call(
                        "shell",
                        json!({"command":command, "timeout":10}),
                        request,
                    )
                    .await
                }
                (Scenario::DeferredModeMirror, 0) => {
                    scripted_call(
                        "shell",
                        json!({
                            "command":format!(
                                "printf '%s\\n' 'effect-{lane}' >> permission-mirror-{lane}.effects; printf approved-{lane}"
                            ),
                            "timeout":10
                        }),
                        request,
                    ).await
                }
                (Scenario::HumanInput, 0) => {
                    scripted_call(
                        "tool_search",
                        json!({"query":"human_in_loop","limit":1}),
                        request,
                    )
                    .await
                }
                (Scenario::HumanInput, 1) => {
                    scripted_call(
                        "human_in_loop",
                        json!({
                            "reasoning":format!("original-{lane}-question"), "approval_type":"LLM"
                        }),
                        request,
                    )
                    .await
                }
                _ => {
                    MockLlmClient::new()
                        .with_model_name("managed-scope-model")
                        .with_response(format!("original-{lane}-answer"))
                        .chat_stream(request)
                        .await
                }
            }
        })
    }

    fn model_name(&self) -> &str {
        "managed-scope-model"
    }
}

struct Fixture {
    _directory: ExtensionScenarioDirectory,
    state: Arc<AppState>,
    runtime: ScopedChatRuntime,
    project: PathBuf,
    decoy: Workspace,
    model: Arc<Model>,
    turns: Mutex<Vec<TurnCleanup>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Release only this test's gates, including on an assertion error.
        // Native cancellation and application settlement still own process joins.
        for lane in ["A", "B"] {
            let _ = std::fs::write(self.project.join(format!("{lane}.release")), "release");
        }
    }
}

async fn fixture(model: Arc<Model>) -> Result<Fixture> {
    let directory = extension_scenario_directory()?;
    let project = directory.path().join("project");
    std::fs::create_dir_all(&project)?;
    crate::tasks::task_runtime::worktree::run_git(&project, &["init", "-b", "main"])?;
    std::fs::write(project.join("AGENTS.md"), RULE)?;
    std::fs::write(
        project.join("gate.sh"),
        "#!/bin/sh\nset -eu\nlane=$1\nprintf '%s\\n' \"$$\" > \"$lane.pid\"\nprintf '%s\\n' \"$PWD\" > \"$lane.cwd\"\nprintf 'entered-%s\\n' \"$lane\"\n: > \"$lane.entered\"\nwhile [ ! -f \"$lane.release\" ]; do sleep 0.02; done\nprintf 'physical-EOF-%s\\n' \"$lane\"\n: > \"$lane.eof\"\n",
    )?;
    let state = Box::pin(production_scenario_state(
        crate::infra::AgentCreateParams {
            context_prepared_by_invocation: true,
            working_dir: Some(project.clone()),
            project: Some(project.to_string_lossy().into_owned()),
            workspace_data_root: Some(directory.path().to_path_buf()),
            ..Default::default()
        },
        Some(model.clone()),
    ))
    .await
    .map_err(anyhow::Error::msg)?;
    let workspace = state.workspace.registry.create_at(
        "concurrent-workspace",
        WorkspaceKind::General,
        project.clone(),
    )?;
    let decoy_root = directory.path().join("decoy");
    std::fs::create_dir_all(&decoy_root)?;
    crate::tasks::task_runtime::worktree::run_git(&decoy_root, &["init", "-b", "main"])?;
    std::fs::write(decoy_root.join("AGENTS.md"), FOREIGN_RULE)?;
    let decoy =
        state
            .workspace
            .registry
            .create_at("focused-decoy", WorkspaceKind::General, decoy_root)?;
    state
        .workspace_service()
        .switch_workspace_registered(workspace.id.clone())
        .await?;
    let runtime = state
        .workspace_access()
        .chat_runtime_for_scope(workspace.id.as_str())
        .await?;
    ensure!(runtime.execution_scope().root() == project.canonicalize()?);
    ensure!(
        runtime
            .sqlite_database()
            .map_err(anyhow::Error::msg)?
            .database_id()
            != state
                .workspace_access()
                .global_chat_runtime()
                .sqlite_database()
                .map_err(anyhow::Error::msg)?
                .database_id()
    );
    for conversation in [A, B] {
        runtime
            .ensure_conversation(NewConversation {
                conversation_id: conversation.into(),
                user_id: "concurrency-fixture".into(),
                agent_type: None,
                title: None,
            })
            .await?;
    }
    Ok(Fixture {
        _directory: directory,
        state,
        runtime,
        project,
        decoy,
        model,
        turns: Mutex::new(Vec::new()),
    })
}

#[derive(Default)]
struct Observed(Mutex<Vec<ChatDriverEvent>>);
impl ChatSink for Observed {
    fn on_event(&self, event: ChatDriverEvent) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(event);
        true
    }
}

type DriverJoin = Arc<Mutex<Option<tokio::task::JoinHandle<Result<TurnOutcome, String>>>>>;

struct TurnCleanup {
    cancel: CancellationToken,
    channel: Arc<ChannelHumanLoopProvider>,
    join: DriverJoin,
}

struct RunningTurn {
    agent: AgentHandle,
    channel: Arc<ChannelHumanLoopProvider>,
    prompts: broadcast::Receiver<String>,
    cancel: CancellationToken,
    join: DriverJoin,
    run_id: String,
}
impl Drop for RunningTurn {
    fn drop(&mut self) {
        if self
            .join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            self.cancel.cancel();
            self.channel
                .close_now("original test invocation is closing");
        }
    }
}
impl RunningTurn {
    async fn finish(&mut self) -> Result<TurnOutcome> {
        join_driver(&self.join).await
    }
    fn is_finished(&self) -> Result<bool> {
        self.join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|join| join.is_finished())
            .context("original driver is already joined")
    }
}

async fn join_driver(cell: &DriverJoin) -> Result<TurnOutcome> {
    let mut join = cell
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .context("original turn already joined")?;
    match tokio::time::timeout(WAIT, &mut join).await {
        Ok(result) => result?.map_err(anyhow::Error::msg),
        Err(error) => {
            *cell.lock().unwrap_or_else(|e| e.into_inner()) = Some(join);
            Err(anyhow::anyhow!(
                "original driver did not physically settle in 5s: {error}"
            ))
        }
    }
}

async fn finish_scenario(fixture: &Fixture, body: LocalBoxFuture<'_, Result<()>>) -> Result<()> {
    let result = std::panic::AssertUnwindSafe(body).catch_unwind().await;
    if let Some(gate) = fixture.model.first_requests.as_ref() {
        gate.release.add_permits(2);
    }
    let turns = std::mem::take(&mut *fixture.turns.lock().unwrap_or_else(|e| e.into_inner()));
    for turn in &turns {
        turn.cancel.cancel();
        turn.channel.close_now("original test scenario is settling");
    }
    let mut cleanup = Vec::new();
    for lane in ["A", "B"] {
        if let Err(error) = std::fs::write(
            fixture.project.join(format!("{lane}.release")),
            "release original test gate",
        ) {
            cleanup.push(format!("release original {lane} native gate: {error}"));
        }
    }
    for turn in turns {
        let live = turn
            .join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if live && let Err(error) = join_driver(&turn.join).await {
            cleanup.push(format!("{error:#}"));
        }
    }
    let result = match result {
        Ok(result) => result,
        Err(panic) => Err(anyhow::anyhow!(
            "scenario assertion panicked: {}",
            panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("non-text panic")
        )),
    };
    if cleanup.is_empty() {
        result
    } else {
        Err(anyhow::anyhow!(
            "scenario={result:?}; original physical cleanup={cleanup:?}"
        ))
    }
}

async fn start_turn(
    fixture: &Fixture,
    conversation: &str,
    turn_id: &str,
    marker: &str,
) -> Result<RunningTurn> {
    let runtime = fixture
        .state
        .workspace_access()
        .chat_runtime_for_scope(fixture.runtime.execution_scope().workspace_id())
        .await?;
    Box::pin(start_turn_on_runtime(
        fixture,
        &runtime,
        conversation,
        turn_id,
        marker,
    ))
    .await
}

async fn start_turn_on_runtime(
    fixture: &Fixture,
    runtime: &ScopedChatRuntime,
    conversation: &str,
    turn_id: &str,
    marker: &str,
) -> Result<RunningTurn> {
    let inputs = runtime.conversation_inputs();
    let address = crate::conversation_input::ConversationInputAddress {
        workspace_id: runtime.execution_scope().workspace_id().into(),
        conversation_id: conversation.into(),
    };
    let saved = inputs
        .submit(
            address,
            format!("input-{turn_id}"),
            marker.into(),
            Vec::new(),
        )
        .await?;
    let foreground = runtime
        .begin_turn(
            &fixture.state.session.foreground_turns,
            ForegroundTurnSurface::Gui,
            conversation,
            turn_id,
        )
        .await?;
    let execution = runtime.agent_for_turn(conversation).await?;
    let agent = execution.agent();
    let cancel = foreground.cancellation_token();
    let captured_scope = HitlRequestScope {
        workspace_id: Some(runtime.execution_scope().workspace_id().into()),
        host_generation: Some(runtime.workspace_io_receipt().host_generation().into()),
        conversation_id: Some(conversation.into()),
        root_turn_id: Some(turn_id.into()),
        turn_id: Some(turn_id.into()),
        ..Default::default()
    };
    let resolver_scope = captured_scope.clone();
    let observer = fixture.state.session.foreground_turns.downgrade();
    let channel = Arc::new(
        ChannelHumanLoopProvider::new()
            .with_scope(captured_scope)
            .with_scope_resolver(Arc::new(move || {
                resolver_scope.for_foreground_observer(&observer, ForegroundTurnSurface::Gui)
            }))
            .with_journal(runtime.hitl_chat_events()),
    );
    let prompts = channel.subscribe_prompts();
    let provider: Arc<dyn HumanLoopProvider> = channel.clone();
    let sink = crate::chat_event_log::bind_scoped_surface_chat_sink(
        crate::chat_event_log::ChatSurface::Gui,
        Arc::new(Observed::default()),
        runtime,
        Some(conversation.into()),
        turn_id,
    )?;
    let prepared =
        crate::prepared_turn::PreparedUserTurn::build(crate::prepared_turn::UserTurnInput {
            text: marker,
            attachments: &[],
            spill_dir: &runtime.user_input_spill_dir(),
            conversation_id: Some(conversation),
            turn_id: Some(turn_id),
        })?;
    let started = inputs
        .dispatch_selected(saved.identity, saved.queue_revision, turn_id.into())
        .await?;
    let attempt = started
        .active_attempt
        .clone()
        .context("actual input admission has no attempt")?;
    let (binding, source) = fixture
        .state
        .conversations()
        .bind_initial_user_input(
            runtime,
            crate::conversation_input::ConversationInputSource::Gui,
            &started,
            None,
        )
        .await
        .map_err(anyhow::Error::msg)?;
    let run_id = binding
        .run_id
        .clone()
        .context("actual input has no Root Run")?;
    let observed_inputs = inputs.clone();
    let observed_attempt = attempt.clone();
    let input_observer: InputReceiptObserver = Arc::new(move |receipt| {
        let inputs = observed_inputs.clone();
        let attempt = observed_attempt.clone();
        Box::pin(async move {
            inputs
                .observe_turn_input_through_drain(attempt, receipt)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    });
    let resources = Arc::new(ChatResources {
        notification_source: None,
        execution_scope: runtime.execution_scope().clone(),
        workspace_io_receipt: Some(runtime.workspace_io_receipt()),
        pool: runtime.pool(),
        store: runtime.task_runtime(),
        sink,
        webhook_emitter: None,
        conv_id: Some(conversation.into()),
        root_message_id: turn_id.into(),
        attachments: prepared.inline_attachment_refs(),
        cancel: cancel.clone(),
        review_integration: runtime.review_integration(),
        memory_generation: None,
        human_loop_provider: Some(provider),
    });
    let held = Arc::new(Mutex::new(Some(execution)));
    foreground.retain_execution(held.clone());
    let driver_agent = agent.clone();
    let join = tokio::spawn(async move {
        let result = crate::chat_driver::with_foreground_pool_execution(
            Arc::downgrade(&held),
            drive_foreground_chat_with_source_ingress(
                foreground,
                &driver_agent,
                &prepared,
                resources,
                Some(binding),
                Some(source),
                input_observer,
                move |outcome| {
                    let inputs = inputs.clone();
                    let attempt = attempt.clone();
                    async move {
                        inputs
                            .settle_attempt(&attempt, &outcome)
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    }
                },
            ),
        )
        .await;
        if !result
            .as_ref()
            .err()
            .is_some_and(|error| error.is_observation())
        {
            driver_agent
                .write_async(|agent| {
                    Box::pin(async move {
                        agent.set_human_loop_provider_preserving_approvals(Arc::new(
                            crate::hitl::HitlDispatcher::new(),
                        ));
                    })
                })
                .await;
            held.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        result.map_err(|error| error.to_string())
    });
    let join = Arc::new(Mutex::new(Some(join)));
    fixture
        .turns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(TurnCleanup {
            cancel: cancel.clone(),
            channel: channel.clone(),
            join: join.clone(),
        });
    Ok(RunningTurn {
        agent,
        channel,
        prompts,
        cancel,
        join,
        run_id,
    })
}

async fn next_request(
    fixture: &Fixture,
    turn: &mut RunningTurn,
    conversation: &str,
    kind: HitlRequestKind,
) -> Result<HitlRequestIdentity> {
    Box::pin(next_request_on_runtime(
        &fixture.runtime,
        turn,
        conversation,
        kind,
    ))
    .await
}

async fn next_request_on_runtime(
    runtime: &ScopedChatRuntime,
    turn: &mut RunningTurn,
    conversation: &str,
    kind: HitlRequestKind,
) -> Result<HitlRequestIdentity> {
    let prompt = tokio::time::timeout(WAIT, turn.prompts.recv())
        .await
        .context("original HITL producer did not publish in 5s")??;
    let page = runtime.chat_events().active_hitl_requests(
        runtime.execution_scope().workspace_id(),
        conversation,
        None,
        16,
    )?;
    ensure!(
        page.requests.len() == 1,
        "expected one actual pending HITL request: {:?}",
        page.requests
    );
    let identity = page.requests[0].receipt.identity.clone();
    ensure!(identity.kind == kind && prompt.contains(&identity.response_target));
    ensure!(identity.scope.conversation_id.as_deref() == Some(conversation));
    ensure!(identity.scope.run_id.as_deref() == Some(turn.run_id.as_str()));
    Ok(identity)
}

fn answer(
    channel: &ChannelHumanLoopProvider,
    identity: &HitlRequestIdentity,
    text: &str,
) -> Result<()> {
    ensure!(
        matches!(
            channel.try_resolve_message(&format!("/reply {} {text}", identity.response_target)),
            ChannelHumanLoopResolution::Resolved(_)
        ),
        "original targeted reply was not accepted"
    );
    Ok(())
}

/// Conversation replay contains several roots. Select by the original
/// envelope before requiring the delivered typed request to name that owner.
fn approval_count(runtime: &ScopedChatRuntime, conversation: &str, root: &str) -> Result<usize> {
    let workspace = runtime.execution_scope().workspace_id();
    let replay = runtime
        .chat_events()
        .replay(workspace, Some(conversation), root, 0)?;
    ensure!(
        !replay.truncated,
        "approval count requires the complete original conversation replay"
    );
    let mut count = 0;
    for envelope in replay.events.iter().filter(|envelope| {
        envelope.workspace_id == workspace
            && envelope.conversation_id.as_deref() == Some(conversation)
            && envelope.root_turn_id == root
    }) {
        if let ChatDriverEvent::ApprovalRequest {
            request_id,
            identity,
            ..
        } = &envelope.payload
        {
            let identity = identity
                .as_ref()
                .context("original approval envelope lost its typed identity")?;
            ensure!(
                identity.kind == HitlRequestKind::Approval
                    && identity.request_id == *request_id
                    && identity.scope.workspace_id.as_deref() == Some(workspace)
                    && identity.scope.conversation_id.as_deref() == Some(conversation)
                    && identity.scope.root_turn_id.as_deref() == Some(root),
                "typed approval identity disagrees with original envelope workspace/conversation/root"
            );
            count += 1;
        }
    }
    Ok(count)
}

/// Observe one original creation/save authority without mutating the cache or epoch.
/// Keep the resulting key fixed across the scenario's later admission boundaries.
async fn original_root_permission_scope(
    runtime: &ScopedChatRuntime,
    agent: &AgentHandle,
    conversation: &str,
) -> Result<String> {
    let original_agent_name = agent
        .read(|agent| agent.config().get_agent_name().to_string())
        .await;
    let database = runtime.sqlite_database().map_err(anyhow::Error::msg)?;
    let authority = runtime
        .conversation_store()
        .context("original conversation store missing")?
        .get_projection_authority(conversation)
        .await?
        .context("real creation/save producer has not established its authority")?;
    let host_scope = crate::chat_resources::permission_owner_scope_id(
        &database,
        runtime.execution_scope().workspace_id(),
        false,
        conversation,
        None,
        &authority,
    )?;
    Ok(serde_json::to_string(&(
        original_agent_name.as_str(),
        host_scope.as_str(),
    ))?)
}

async fn wait_for_file(path: &Path) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        while !path.try_exists()? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, std::io::Error>(())
    })
    .await
    .with_context(|| format!("original shell barrier not reached: {}", path.display()))??;
    Ok(())
}

fn assert_requests(fixture: &Fixture, marker: &str, foreign: &str, count: usize) -> Result<()> {
    let requests = fixture.model.captured(marker);
    ensure!(
        requests.len() == count,
        "actual main model calls for {marker}: {} != {count}",
        requests.len()
    );
    for request in requests {
        let text = request
            .messages
            .iter()
            .filter_map(|message| message.content.as_text())
            .collect::<Vec<_>>()
            .join("\n");
        ensure!(
            text.contains(RULE) && text.contains("[eko_turn_contract]"),
            "actual producer lost original project/Turn context"
        );
        ensure!(
            !text.contains(foreign) && !text.contains(FOREIGN_RULE),
            "actual model crossed conversation or focused host"
        );
    }
    Ok(())
}

async fn assert_terminal(
    fixture: &Fixture,
    turn: &RunningTurn,
    conversation: &str,
    expected: TaskRunStatus,
    marker: &str,
    foreign: &str,
) -> Result<()> {
    let store = fixture
        .runtime
        .task_runtime()
        .context("original TaskRuntime missing")?;
    let run = store
        .get_run(&turn.run_id)?
        .context("original Root Run missing")?;
    ensure!(run.status == expected && run.conversation_id == conversation);
    ensure!(run.workspace_id == fixture.runtime.execution_scope().workspace_id());
    let summaries = fixture
        .runtime
        .tool_executions()
        .checked_summaries_for_conversation(
            fixture.runtime.execution_scope().workspace_id(),
            conversation,
        )?;
    let database = fixture
        .runtime
        .sqlite_database()
        .map_err(anyhow::Error::msg)?;
    ensure!(!summaries.is_empty());
    let mut uncertain = 0;
    for summary in &summaries {
        ensure!(
            summary.database_id == database.database_id()
                && summary.conversation_id.as_deref() == Some(conversation)
                && summary.run_id.as_deref() == Some(turn.run_id.as_str())
                && summary.workspace_id == fixture.runtime.execution_scope().workspace_id()
        );
        // 始终核对原返回类别。请求已执行的取消与外部效果是否确定分开判定。
        let detail = fixture
            .runtime
            .tool_executions()
            .detail_manifest(&summary.workspace_id, &summary.detail_ref)?;
        let result = detail
            .result
            .context("original physical tool result missing")?;
        let status = ToolExecutionStatus::result_status(&result);
        ensure!(status != ToolExecutionStatus::Running && status != ToolExecutionStatus::Unknown);
        ensure!(summary.status == ToolExecutionStatus::from(&result));
        match (expected, summary.name.as_str()) {
            (TaskRunStatus::Cancelled, "shell" | "human_in_loop") => {
                use echo_agent::tools::{ToolFailureCategory, ToolSideEffect};
                let failure = result
                    .failure
                    .as_ref()
                    .context("original interruption missing")?;
                ensure!(!result.success && failure.side_effect == ToolSideEffect::Possible);
                if summary.name == "shell" {
                    ensure!(failure.category == ToolFailureCategory::Cancelled);
                    ensure!(status == ToolExecutionStatus::Cancelled);
                } else {
                    ensure!(failure.category == ToolFailureCategory::PartialSideEffect);
                    ensure!(status == ToolExecutionStatus::Failed);
                }
                ensure!(summary.status == ToolExecutionStatus::Unknown);
                use echo_agent::execution::{ExecutionStatus, ExecutionStore, TerminalStatus};
                let kernel = echo_agent::sqlite::SqliteExecutionStore::new(database.clone());
                let execution = kernel
                    .receipt(&summary.detail_ref)?
                    .context("original execution missing")?;
                ensure!(execution.status == ExecutionStatus::Terminal(TerminalStatus::Unknown));
                ensure!(execution.terminal_reason.as_deref() == Some(status.as_token()));
                uncertain += 1;
            }
            _ => ensure!(summary.status == ToolExecutionStatus::Succeeded && result.success),
        }
        ensure!(
            summary.owner
                == ToolExecutionOwner::Chat {
                    message_id: run.root_message_id.clone()
                }
        );
    }
    ensure!(uncertain == usize::from(expected == TaskRunStatus::Cancelled));
    let messages = fixture
        .runtime
        .conversation_store()
        .context("original transcript missing")?
        .get_messages(conversation)
        .await?;
    let text = serde_json::to_string(&messages)?;
    ensure!(text.contains(marker) && !text.contains(foreign));
    let context = turn.agent.read(|agent| agent.context().clone()).await;
    let text = {
        let context = context.lock().await;
        serde_json::to_string(context.messages())?
    };
    ensure!(
        text.contains(marker) && !text.contains(foreign),
        "model window crossed conversations"
    );
    let checkpoint = fixture
        .runtime
        .runtime_state_store()
        .context("original model state store missing")?
        .get_checkpoint(conversation)
        .await?
        .context("original conversation checkpoint missing")?;
    ensure!(checkpoint.conversation_id == conversation);
    ensure!(checkpoint.working_dir.as_deref() == Some(fixture.project.canonicalize()?.as_path()));
    let text = serde_json::to_string(&checkpoint.restore_messages()?)?;
    ensure!(
        text.contains(marker) && !text.contains(foreign),
        "saved model window crossed conversations"
    );
    Ok(())
}

fn cancel(fixture: &Fixture, conversation: &str, turn: &str) -> Result<()> {
    fixture
        .state
        .session
        .foreground_turns
        .request_root_cancel_scoped(
            fixture.runtime.execution_scope().workspace_id(),
            ForegroundTurnSurface::Gui,
            conversation,
            turn,
        )?;
    Ok(())
}

async fn native_overlap_scenario() -> Result<()> {
    let barrier = ModelGate::new();
    let fixture = Box::pin(fixture(Model::new(
        Scenario::NativeOverlap,
        Some(barrier.clone()),
    )))
    .await?;
    finish_scenario(
        &fixture,
        Box::pin(async {
            let mut first =
                Box::pin(start_turn(&fixture, A, "overlap-a-root", "OVERLAP_A_ONLY")).await?;
            let mut second =
                Box::pin(start_turn(&fixture, B, "overlap-b-root", "OVERLAP_B_ONLY")).await?;
            ensure!(!Arc::ptr_eq(first.agent.inner(), second.agent.inner()));
            barrier.wait_for_both().await?;
            barrier.release.add_permits(2);
            let (identity_a, identity_b) = tokio::try_join!(
                next_request(&fixture, &mut first, A, HitlRequestKind::Approval),
                next_request(&fixture, &mut second, B, HitlRequestKind::Approval)
            )?;
            // The actual model requests overlap above. Native shells retain
            // the existing process-wide single slot: let A enter before B is
            // approved, then observe B's original call waiting for that slot.
            answer(&first.channel, &identity_a, "y")?;
            let entered_a = fixture.project.join("A.entered");
            let entered_b = fixture.project.join("B.entered");
            wait_for_file(&entered_a).await?;
            answer(&second.channel, &identity_b, "y")?;
            tokio::time::timeout(WAIT, async {
                loop {
                    let summaries = fixture.runtime.tool_executions()
                        .checked_summaries_for_conversation(fixture.runtime.execution_scope().workspace_id(), B)?;
                    if summaries.iter().any(|summary| summary.name == "shell"
                        && summary.run_id.as_deref() == Some(second.run_id.as_str())
                        && summary.status == ToolExecutionStatus::Running) {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("B original shell call did not reach its execution boundary in 5s")??;
            let resources = crate::tasks::task_runtime::executor::process_execution_resource_snapshot();
            ensure!(resources.shell_limit == 1 && resources.shell_active == 1);
            ensure!(!entered_b.exists(), "B started a native shell while A held the sole slot");
            ensure!(!first.is_finished()?);
            ensure!(!second.is_finished()?);
            fixture
                .state
                .workspace_service().switch_workspace_registered(fixture.decoy.id.clone())
                .await?;
            ensure!(
                fixture
                    .state
                    .workspace_access().current_chat_runtime()
                    .await?
                    .execution_scope()
                    .workspace_id()
                    == fixture.decoy.id.as_str()
            );
            ensure!(Path::new(std::fs::read_to_string(fixture.project.join("A.cwd"))?.trim())
                == fixture.project.canonicalize()?);
            cancel(&fixture, A, "overlap-a-root")?;
            ensure!(
                !second.cancel.is_cancelled(),
                "A cancellation crossed into B"
            );
            ensure!(matches!(first.finish().await?, TurnOutcome::Cancelled));
            let pid_a = std::fs::read_to_string(fixture.project.join("A.pid"))?;
            ensure!(pid_a.trim().parse::<u32>().is_ok());
            ensure!(!std::process::Command::new("/bin/kill").args(["-0", pid_a.trim()]).output()?.status.success(),
                "A retained its native process after its original driver physically settled");
            wait_for_file(&entered_b).await?;
            ensure!(!second.cancel.is_cancelled() && !second.is_finished()?);
            ensure!(Path::new(std::fs::read_to_string(fixture.project.join("B.cwd"))?.trim())
                == fixture.project.canonicalize()?);
            std::fs::write(fixture.project.join("B.release"), "original B may finish")?;
            ensure!(matches!(second.finish().await?, TurnOutcome::Completed));
            ensure!(
                fixture.project.join("B.eof").is_file(),
                "B did not reach its real native process EOF"
            );
            ensure!(
                !fixture.project.join("A.eof").exists(),
                "cancelled A executed after its held native boundary"
            );
            for lane in ["A", "B"] {
                let pid = std::fs::read_to_string(fixture.project.join(format!("{lane}.pid")))?;
                ensure!(pid.trim().parse::<u32>().is_ok());
                ensure!(
                    !std::process::Command::new("/bin/kill")
                        .args(["-0", pid.trim()])
                        .output()?
                        .status
                        .success(),
                    "original native shell {lane} still exists after foreground settlement"
                );
            }
            Box::pin(assert_terminal(
                &fixture,
                &first,
                A,
                TaskRunStatus::Cancelled,
                "OVERLAP_A_ONLY",
                "OVERLAP_B_ONLY",
            ))
            .await?;
            Box::pin(assert_terminal(
                &fixture,
                &second,
                B,
                TaskRunStatus::Completed,
                "OVERLAP_B_ONLY",
                "OVERLAP_A_ONLY",
            ))
            .await?;
            let store = fixture
                .runtime
                .task_runtime()
                .context("original TaskRuntime missing")?;
            for (run, own, foreign) in [
                (&first.run_id, "private-A-todo", "private-B-todo"),
                (&second.run_id, "private-B-todo", "private-A-todo"),
            ] {
                let page = WorkArrangementStore::read_page(&store, run, None, 16)?;
                ensure!(page.items.len() == 1 && page.items[0].item.content == own);
                ensure!(!serde_json::to_string(&page)?.contains(foreign));
            }
            assert_requests(&fixture, "OVERLAP_A_ONLY", "OVERLAP_B_ONLY", 2)?;
            assert_requests(&fixture, "OVERLAP_B_ONLY", "OVERLAP_A_ONLY", 4)?;
            let repository = fixture.runtime.tool_executions();
            let workspace = fixture.runtime.execution_scope().workspace_id();
            for (conversation, status) in [(A, ToolExecutionStatus::Cancelled), (B, ToolExecutionStatus::Succeeded)] {
                let summaries = repository.checked_summaries_for_conversation(workspace, conversation)?;
                let shell = summaries.iter().find(|summary| summary.name == "shell").context("original native shell row missing")?;
                let detail = repository.detail_manifest(workspace, &shell.detail_ref)?;
                let result = detail.result.context("original native shell terminal body missing")?;
                ensure!(ToolExecutionStatus::result_status(&result) == status, "native terminal differs from original cancellation/EOF: {:?}", result.failure);
                ensure!(shell.status == if conversation == A { ToolExecutionStatus::Unknown } else { ToolExecutionStatus::Succeeded });
                if conversation == B { ensure!(result.success && result.output.contains("physical-EOF-B")); }
            }
            let requests_b = fixture.model.captured("OVERLAP_B_ONLY");
            ensure!(requests_b[2].messages.iter().any(|message|
                message.role == Role::Tool && message.name.as_deref() == Some("shell")
                    && message.text_content().is_some_and(|text| text.contains("physical-EOF-B"))),
                "B's actual next model request did not consume its native shell result");
            let database = fixture.runtime.sqlite_database().map_err(anyhow::Error::msg)?;
            let (children, graph_tables, foreign_keys) = database.read_blocking(None, |connection| {
                let read = |query| connection.query_row(query, [], |row| row.get::<_, i64>(0))
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()));
                Ok((read("SELECT COUNT(*) FROM echo_product_task_record WHERE record_kind IN ('agent_session','agent_invocation')")?,
                    read("SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')")?,
                    read("SELECT COUNT(*) FROM pragma_foreign_key_check")?))
            })?;
            ensure!((children, graph_tables, foreign_keys) == (0, 0, 0), "ordinary Roots created child/graph rows or FK errors");
            ensure!(
                fixture
                    .runtime
                    .tool_executions()
                    .checked_summaries_for_conversation(
                        fixture.runtime.execution_scope().workspace_id(),
                        B
                    )?
                    .iter()
                    .find(|summary| summary.name == "shell")
                    .context("B real shell result missing")?
                    .status
                    == ToolExecutionStatus::Succeeded
            );
            Ok(())
        }),
    )
    .await
}

#[tokio::test]
async fn same_workspace_two_conversations_keep_original_owner_and_cancel_only_one()
-> Result<(), String> {
    const SELECTOR: &str = "state::workspace_concurrency_tests::same_workspace_two_conversations_keep_original_owner_and_cancel_only_one";
    isolated_extension_scenario(
        SELECTOR,
        Box::pin(async {
            Box::pin(native_overlap_scenario())
                .await
                .map_err(|e| format!("{e:#}"))
        }),
    )
    .await
}

async fn approve_once(
    fixture: &Fixture,
    conversation: &str,
    turn_id: &str,
    marker: &str,
) -> Result<(RunningTurn, HitlRequestIdentity)> {
    let mut turn = Box::pin(start_turn(fixture, conversation, turn_id, marker)).await?;
    let identity =
        next_request(fixture, &mut turn, conversation, HitlRequestKind::Approval).await?;
    answer(&turn.channel, &identity, "a")?;
    ensure!(matches!(turn.finish().await?, TurnOutcome::Completed));
    Ok((turn, identity))
}

async fn session_approval_scenario() -> Result<()> {
    let fixture = Box::pin(fixture(Model::new(Scenario::SessionApproval, None))).await?;
    finish_scenario(&fixture, Box::pin(async {
    let (first, first_identity) = Box::pin(approve_once(&fixture, A, "approval-a-first", "APPROVAL_A_FIRST")).await?;
    let service = first.agent.read(|agent| agent.permission_service().cloned()).await.context("original shared permission owner missing")?;
    let scope_a = original_root_permission_scope(&fixture.runtime, &first.agent, A).await?;
    let arguments_a = json!({"command":"printf approved-A", "timeout":10});
    ensure!(service.is_approved(&scope_a, "shell", &arguments_a), "real /reply a did not establish A's SessionTool approval");
    // B has a saved conversation but has never acquired an Agent. This exact
    // first admission is the suspected producer that clears A's live grant.
    let mut second = Box::pin(start_turn(&fixture, B, "approval-b-first", "APPROVAL_B_FIRST")).await?;
    let after_b_first_admission = service.is_approved(&scope_a, "shell", &arguments_a);
    let service_b = second.agent.read(|agent| agent.permission_service().cloned()).await.context("B original permission owner missing")?;
    ensure!(Arc::ptr_eq(&service, &service_b), "this regression must exercise the actual shared permission owner");
    let scope_b = original_root_permission_scope(&fixture.runtime, &second.agent, B).await?;
    let identity_b = next_request(&fixture, &mut second, B, HitlRequestKind::Approval).await?;
    ensure!(identity_b.scope.conversation_id != first_identity.scope.conversation_id);
    answer(&second.channel, &identity_b, "a")?;
    ensure!(matches!(second.finish().await?, TurnOutcome::Completed));
    let mut again = Box::pin(start_turn(&fixture, A, "approval-a-again", "APPROVAL_A_AGAIN")).await?;
    // A wrong implementation is allowed to expose its extra real prompt so the
    // same program finishes and records the exact failure, rather than timing out.
    let channel = again.channel.clone();
    let completed = again.join.clone();
    let extra = tokio::select! {
        _ = async {
            loop {
                let finished = completed.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_none_or(|join| join.is_finished());
                if finished { break; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => {
            ensure!(matches!(again.finish().await?, TurnOutcome::Completed));
            false
        }
        prompt = again.prompts.recv() => {
            let prompt = prompt?;
            let page = fixture.runtime.chat_events().active_hitl_requests(
                fixture.runtime.execution_scope().workspace_id(), A, None, 16)?;
            ensure!(page.requests.len() == 1);
            let identity = page.requests[0].receipt.identity.clone();
            ensure!(prompt.contains(&identity.response_target));
            answer(&channel, &identity, "a")?;
            ensure!(matches!(again.finish().await?, TurnOutcome::Completed));
            true
        }
        _ = tokio::time::sleep(WAIT) => anyhow::bail!("A cached repeat neither completed nor exposed its actual approval within 5s"),
    };
    assert_requests(&fixture, "APPROVAL_A_FIRST", "APPROVAL_B_FIRST", 2)?;
    assert_requests(&fixture, "APPROVAL_A_AGAIN", "APPROVAL_B_FIRST", 2)?;
    assert_requests(&fixture, "APPROVAL_B_FIRST", "APPROVAL_A_FIRST", 2)?;
    let actual_first_approvals = approval_count(&fixture.runtime, A, "approval-a-first")?;
    let actual_b_approvals = approval_count(&fixture.runtime, B, "approval-b-first")?;
    let actual_repeat_approvals = approval_count(&fixture.runtime, A, "approval-a-again")?;
    std::fs::write(fixture._directory.path().join("session-approval-observation.json"),
        serde_json::to_vec_pretty(&json!({
            "cache_before_B_first_admission":true,
            "cache_after_B_first_admission":after_b_first_admission,
            "actual_A_permission_scope":scope_a,
            "actual_B_permission_scope":scope_b,
            "workspace":fixture.runtime.execution_scope().workspace_id(),
            "product_data_generation":fixture.runtime.sqlite_database().map_err(anyhow::Error::msg)?.product_data_generation(),
            "extra_A_prompt":extra,
            "saved_A_first_approval_count":actual_first_approvals,
            "saved_B_first_approval_count":actual_b_approvals,
            "saved_A_repeat_approval_count":actual_repeat_approvals,
            "approval_origin":"original ChannelHumanLoopProvider /reply <target> a; no direct cache writes",
            "B_construction":"normal runtime.agent_for_turn; no test permission/provider setter",
            "A_original_request":first_identity,
            "B_original_request":identity_b,
        }))?)?;
    ensure!(actual_first_approvals == 1 && actual_b_approvals == 1);
    ensure!(after_b_first_admission && !extra && actual_repeat_approvals == 0,
        "B_FIRST_ADMISSION_CLEARED_ORIGINAL_A_SESSION_APPROVAL: cache_after_B={after_b_first_admission}, extra_A_prompt={extra}, saved_A_repeat_approvals={actual_repeat_approvals}; A and B approvals came only from actual original /reply <target> a");
    Ok(())
    })).await
}

#[tokio::test]
async fn workspace_late_first_admission_preserves_other_conversation_session_approval()
-> Result<(), String> {
    const SELECTOR: &str = "state::workspace_concurrency_tests::workspace_late_first_admission_preserves_other_conversation_session_approval";
    isolated_extension_scenario(
        SELECTOR,
        Box::pin(async {
            Box::pin(session_approval_scenario())
                .await
                .map_err(|e| format!("{e:#}"))
        }),
    )
    .await
}

async fn assert_mirror_shell_terminal(
    fixture: &Fixture,
    turn: &RunningTurn,
    conversation: &str,
    lane: &str,
) -> Result<()> {
    let store = fixture
        .runtime
        .task_runtime()
        .context("original TaskRuntime missing")?;
    tokio::time::timeout(WAIT, store.wait_for_run_driver_idle(&turn.run_id))
        .await
        .context("original Run physical owner did not settle in 5s")?;
    let run = store
        .get_run(&turn.run_id)?
        .context("original Root Run missing")?;
    ensure!(run.status == TaskRunStatus::Completed);
    ensure!(run.conversation_id == conversation);
    let database = fixture
        .runtime
        .sqlite_database()
        .map_err(anyhow::Error::msg)?;
    let workspace = fixture.runtime.execution_scope().workspace_id();
    ensure!(run.workspace_id == workspace);
    let repository = fixture.runtime.tool_executions();
    let summaries = repository.checked_summaries_for_conversation(workspace, conversation)?;
    let owned = summaries
        .iter()
        .filter(|summary| summary.run_id.as_deref() == Some(turn.run_id.as_str()))
        .collect::<Vec<_>>();
    ensure!(
        owned.len() == 1 && owned[0].name == "shell",
        "each original Root must have exactly one real shell result"
    );
    let summary = owned[0];
    ensure!(summary.database_id == database.database_id());
    ensure!(summary.workspace_id == workspace);
    ensure!(summary.conversation_id.as_deref() == Some(conversation));
    ensure!(
        summary.owner
            == ToolExecutionOwner::Chat {
                message_id: run.root_message_id
            }
    );
    ensure!(summary.status == ToolExecutionStatus::Succeeded);
    let manifest = repository.detail_manifest(workspace, &summary.detail_ref)?;
    let result = manifest
        .result
        .context("original physical shell result body missing")?;
    ensure!(result.success && result.output.contains(&format!("approved-{lane}")));
    Ok(())
}

async fn deferred_mode_mirror_cancel_b_scenario() -> Result<()> {
    use echo_agent::tools::permission::PermissionMode;
    let fixture = Box::pin(fixture(Model::new(Scenario::DeferredModeMirror, None))).await?;
    finish_scenario(&fixture, Box::pin(async {
        let pool = fixture.runtime.pool().context("original workspace pool missing")?;
        // Prewarm both original cached Agents BEFORE any grant. This excludes
        // first construction and the earlier constructor repair from this cause.
        let (original_a, original_b) = {
            let a = fixture.runtime.agent_for_turn(A).await?;
            let b = fixture.runtime.agent_for_turn(B).await?;
            (a.agent(), b.agent())
        };
        let service = original_a.read(|agent| agent.permission_service().cloned())
            .await.context("A original shared permission owner missing")?;
        let service_b = original_b.read(|agent| agent.permission_service().cloned())
            .await.context("B original shared permission owner missing")?;
        ensure!(Arc::ptr_eq(&service, &service_b));
        ensure!(service.current_mode() == PermissionMode::Default);
        ensure!(original_a.read(|agent| agent.get_permission_mode()).await == PermissionMode::Default);
        ensure!(original_b.read(|agent| agent.get_permission_mode()).await == PermissionMode::Default);
        let scope_a = original_root_permission_scope(&fixture.runtime, &original_a, A).await?;
        let arguments_a = json!({
            "command":"printf '%s\\n' 'effect-A' >> permission-mirror-A.effects; printf approved-A",
            "timeout":10
        });
        // The original guarded conversation creation already produced this Live
        // authority. This exact scope remains fixed for every cache assertion.
        let (old_a, old_a_identity) = Box::pin(approve_once(&fixture, A,
            "mode-mirror-a-old", "APPROVAL_A_FIRST")).await?;
        ensure!(Arc::ptr_eq(old_a.agent.inner(), original_a.inner()));
        ensure!(service.is_approved(&scope_a, "shell", &arguments_a));

        let mut pending_b = Box::pin(start_turn(&fixture, B,
            "mode-mirror-b-pending", "APPROVAL_B_FIRST")).await?;
        ensure!(Arc::ptr_eq(pending_b.agent.inner(), original_b.inner()));
        let b_identity = next_request(&fixture, &mut pending_b, B, HitlRequestKind::Approval).await?;
        ensure!(!pending_b.is_finished()?);
        ensure!(original_b.try_write(|_| ()).is_none(),
            "B must be genuinely busy under its original driver, not an artificial mode write");
        ensure!(service.is_approved(&scope_a, "shell", &arguments_a));

        tokio::time::timeout(WAIT, pool.apply_permission_mode(PermissionMode::StrictConfirm))
            .await.context("actual policy publication waited for busy B beyond original 5s")?;
        ensure!(service.current_mode() == PermissionMode::StrictConfirm);
        ensure!(original_a.read(|agent| agent.get_permission_mode()).await == PermissionMode::StrictConfirm);
        // B still owns its original HITL/Agent lock. Do not await a read of
        // that same Agent before releasing its pending transport. Observe
        // busy state non-blockingly; the exact Default check remains below,
        // AFTER original cancellation and physical EOF, BEFORE reacquire.
        ensure!(original_b.try_write(|_| ()).is_none(),
            "B must remain genuinely busy after the shared policy publication");
        let old_grant_after_actual_policy = service.is_approved(&scope_a, "shell", &arguments_a);
        ensure!(!old_grant_after_actual_policy,
            "the actual Default-to-StrictConfirm policy change must retain original invalidation");

        // A really re-approves AFTER the entire policy call returned, while
        // B retains its original pending approval and old local config.
        let (regranted_a, regranted_identity) = Box::pin(approve_once(&fixture, A,
            "mode-mirror-a-regranted", "APPROVAL_A_REGRANT_AFTER_POLICY")).await?;
        ensure!(Arc::ptr_eq(regranted_a.agent.inner(), original_a.inner()));
        let cache_after_regrant = service.is_approved(&scope_a, "shell", &arguments_a);
        ensure!(cache_after_regrant);
        ensure!(!pending_b.is_finished()?);
        // Original product Stop adapter: cancel ONLY B, reject its actual
        // pending transport, then wait original physical owner/EOF. No grant
        // from the old pre-policy B approval is used as a precondition.
        cancel(&fixture, B, "mode-mirror-b-pending")?;
        ensure!(pending_b.channel.reject_all("original B turn cancelled by user").await == 1);
        ensure!(matches!(pending_b.finish().await?, TurnOutcome::Cancelled));
        let store = fixture.runtime.task_runtime().context("original TaskRuntime missing")?;
        tokio::time::timeout(WAIT, store.wait_for_run_driver_idle(&pending_b.run_id))
            .await.context("cancelled B original physical owner did not settle in 5s")?;
        let cancelled_run = store.get_run(&pending_b.run_id)?.context("B original Run missing")?;
        ensure!(cancelled_run.status == TaskRunStatus::Cancelled && cancelled_run.conversation_id == B);
        ensure!(matches!(pending_b.channel.try_resolve_message(&format!(
            "/reply {} late-B", b_identity.response_target)), ChannelHumanLoopResolution::Rejected(_)));
        let workspace = fixture.runtime.execution_scope().workspace_id();
        let pending = fixture.runtime.chat_events().active_hitl_requests(workspace, B, None, 16)?;
        ensure!(pending.requests.is_empty());
        let repository = fixture.runtime.tool_executions();
        let b_summaries = repository.checked_summaries_for_conversation(workspace, B)?;
        ensure!(b_summaries.len() == 1 && b_summaries[0].name == "shell");
        let b_summary = &b_summaries[0];
        ensure!(b_summary.run_id.as_deref() == Some(pending_b.run_id.as_str()));
        ensure!(b_summary.status != ToolExecutionStatus::Running
            && b_summary.status != ToolExecutionStatus::Unknown
            && b_summary.status != ToolExecutionStatus::Succeeded);
        let b_result = repository.detail_manifest(workspace, &b_summary.detail_ref)?
            .result.context("B cancelled logical result must remain saved")?;
        ensure!(!b_result.success && b_summary.status == ToolExecutionStatus::from(&b_result));
        ensure!(original_b.read(|agent| agent.get_permission_mode()).await == PermissionMode::Default);
        let cache_after_b_physical_finish = service.is_approved(&scope_a, "shell", &arguments_a);
        ensure!(cache_after_b_physical_finish,
            "B's original reply/physical settlement is not a new A authorization boundary");

        // Actual normal cached admission, without starting another model/tool.
        let b_calls_before = fixture.model.captured("APPROVAL_B_FIRST").len();
        let cached_b = tokio::time::timeout(WAIT, fixture.runtime.agent_for_turn(B))
            .await.context("cached B reacquire exceeded original 5s")??;
        ensure!(Arc::ptr_eq(cached_b.agent().inner(), original_b.inner()));
        ensure!(original_b.read(|agent| agent.get_permission_mode()).await == PermissionMode::StrictConfirm);
        drop(cached_b);
        let cache_after_b_deferred_mirror = service.is_approved(&scope_a, "shell", &arguments_a);
        ensure!(fixture.model.captured("APPROVAL_B_FIRST").len() == b_calls_before);
        ensure!(service.current_mode() == PermissionMode::StrictConfirm);

        let mut again = Box::pin(start_turn(&fixture, A,
            "mode-mirror-a-repeat", "APPROVAL_A_AGAIN")).await?;
        let completed = again.join.clone();
        let channel = again.channel.clone();
        let extra_prompt = tokio::select! {
            _ = async {
                loop {
                    let done = completed.lock().unwrap_or_else(|error| error.into_inner())
                        .as_ref().is_none_or(|join| join.is_finished());
                    if done { break; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {
                ensure!(matches!(again.finish().await?, TurnOutcome::Completed));
                false
            }
            prompt = again.prompts.recv() => {
                let prompt = prompt?;
                let page = fixture.runtime.chat_events().active_hitl_requests(
                    fixture.runtime.execution_scope().workspace_id(), A, None, 16)?;
                ensure!(page.requests.len() == 1);
                let identity = page.requests[0].receipt.identity.clone();
                ensure!(identity.kind == HitlRequestKind::Approval);
                ensure!(identity.scope.conversation_id.as_deref() == Some(A));
                ensure!(identity.scope.root_turn_id.as_deref() == Some("mode-mirror-a-repeat"));
                ensure!(prompt.contains(&identity.response_target));
                answer(&channel, &identity, "a")?;
                ensure!(matches!(again.finish().await?, TurnOutcome::Completed));
                true
            }
            _ = tokio::time::sleep(WAIT) => anyhow::bail!(
                "A repeat neither completed nor produced its actual approval in original 5s"),
        };
        let counts = [
            approval_count(&fixture.runtime, A, "mode-mirror-a-old")?,
            approval_count(&fixture.runtime, A, "mode-mirror-a-regranted")?,
            approval_count(&fixture.runtime, B, "mode-mirror-b-pending")?,
            approval_count(&fixture.runtime, A, "mode-mirror-a-repeat")?,
        ];
        for (marker, foreign) in [
            ("APPROVAL_A_FIRST", "APPROVAL_B_FIRST"),
            ("APPROVAL_A_REGRANT_AFTER_POLICY", "APPROVAL_B_FIRST"),
            ("APPROVAL_A_AGAIN", "APPROVAL_B_FIRST"),
        ] { assert_requests(&fixture, marker, foreign, 2)?; }
        assert_requests(&fixture, "APPROVAL_B_FIRST", "APPROVAL_A_FIRST", 1)?;
        for (turn, conversation, lane) in [
            (&old_a, A, "A"), (&regranted_a, A, "A"),
            (&again, A, "A"),
        ] { Box::pin(assert_mirror_shell_terminal(&fixture, turn, conversation, lane)).await?; }
        let effects_a = std::fs::read_to_string(fixture.project.join("permission-mirror-A.effects"))?;
        let b_effect_path = fixture.project.join("permission-mirror-B.effects");
        ensure!(!b_effect_path.try_exists()?, "cancelled-before-effect B must execute zero native shell effects");
        ensure!(effects_a.lines().collect::<Vec<_>>() == vec!["effect-A";3]);
        ensure!(pool.active_execution_count() == 0);
        std::fs::write(fixture._directory.path().join("deferred-mode-mirror-observation.json"),
            serde_json::to_vec_pretty(&json!({
                "origin":"real registered workspace host, original driver and Channel /reply a",
                "policy":"Default -> StrictConfirm; actual shared publication returned before A regrant",
                "scope_A":scope_a,
                "old_grant_after_actual_policy":old_grant_after_actual_policy,
                "cache_after_A_regrant":cache_after_regrant,
                "cache_after_B_physical_finish":cache_after_b_physical_finish,
                "cache_after_B_deferred_mirror":cache_after_b_deferred_mirror,
                "saved_approval_counts_old_A_regranted_A_B_repeat_A":counts,
                "extra_A_repeat_prompt":extra_prompt,
                "original_request_A_old":old_a_identity,
                "original_request_A_regranted":regranted_identity,
                "original_request_B":b_identity,
                "actual_external_effect_lines_A":effects_a,
                "actual_external_effect_count_B":0,
                "main_model_calls":7,
                "B_approval_reply":"none; original Stop cancel then reject_all, no old-policy grant",
                "B_saved_logical_result":b_result,
                "B_saved_logical_status":b_summary.status,
                "cached_B_acquire_additional_model_tool_run_effects":0,
                "physical_join_budget_seconds":5,
                "qualification":"actual original driver, HITL replies, saved logical result and physical shell effects; RED/GREEN comes from this program exit",
            }))?)?;
        ensure!(counts[0] == 1 && counts[1] == 1 && counts[2] == 1);
        ensure!(cache_after_b_deferred_mirror && !extra_prompt && counts[3] == 0,
            "DEFERRED_MODE_MIRROR_CLEARED_POST_POLICY_A_APPROVAL: cache_after_B={cache_after_b_deferred_mirror}, extra_A_prompt={extra_prompt}, actual_counts={counts:?}");
        Ok(())
    })).await
}

#[tokio::test]
async fn busy_conversation_cancelled_then_deferred_mode_mirror_preserves_post_policy_approval()
-> Result<(), String> {
    const SELECTOR: &str = "state::workspace_concurrency_tests::busy_conversation_cancelled_then_deferred_mode_mirror_preserves_post_policy_approval";
    isolated_extension_scenario(
        SELECTOR,
        Box::pin(async {
            Box::pin(deferred_mode_mirror_cancel_b_scenario())
                .await
                .map_err(|error| format!("{error:#}"))
        }),
    )
    .await
}

async fn hitl_reply_scenario() -> Result<()> {
    let fixture = Box::pin(fixture(Model::new(Scenario::HumanInput, None))).await?;
    finish_scenario(
        &fixture,
        Box::pin(async {
            let mut first =
                Box::pin(start_turn(&fixture, A, "human-a-root", "HUMAN_A_ONLY")).await?;
            let mut second =
                Box::pin(start_turn(&fixture, B, "human-b-root", "HUMAN_B_ONLY")).await?;
            let (identity_a, identity_b) = tokio::try_join!(
                next_request(&fixture, &mut first, A, HitlRequestKind::Input),
                next_request(&fixture, &mut second, B, HitlRequestKind::Input)
            )?;
            ensure!(identity_a.response_target != identity_b.response_target);
            for (channel, wrong) in [
                (&first.channel, &identity_b),
                (&second.channel, &identity_a),
            ] {
                ensure!(matches!(
                    channel.try_resolve_message(&format!(
                        "/reply {} foreign-answer",
                        wrong.response_target
                    )),
                    ChannelHumanLoopResolution::Rejected(_)
                ));
            }
            fixture
                .state
                .workspace_service()
                .switch_workspace_registered(fixture.decoy.id.clone())
                .await?;
            cancel(&fixture, A, "human-a-root")?;
            // Like the product Stop adapter, release only the original
            // pending transport before waiting for the physical invocation.
            ensure!(
                first
                    .channel
                    .reject_all("original A turn cancelled by user")
                    .await
                    == 1,
                "A cancellation must reject its one actual pending HITL request"
            );
            ensure!(matches!(first.finish().await?, TurnOutcome::Cancelled));
            ensure!(!second.cancel.is_cancelled());
            ensure!(matches!(
                first
                    .channel
                    .try_resolve_message(&format!("/reply {} late-A", identity_a.response_target)),
                ChannelHumanLoopResolution::Rejected(_)
            ));
            ensure!(
                fixture
                    .runtime
                    .chat_events()
                    .current_hitl_request(&identity_b)?
                    .context("B original pending request disappeared")?
                    .status
                    == crate::chat_event_log::HitlRequestStatus::Pending
            );
            answer(&second.channel, &identity_b, "original-B-only-answer")?;
            ensure!(matches!(second.finish().await?, TurnOutcome::Completed));
            ensure!(matches!(
                second.channel.try_resolve_message(&format!(
                    "/reply {} duplicate-B",
                    identity_b.response_target
                )),
                ChannelHumanLoopResolution::Rejected(_)
            ));
            let log = fixture.runtime.chat_events();
            ensure!(
                log.current_hitl_request(&identity_a)?
                    .context("A canonical request missing")?
                    .outcome
                    == Some(HitlRequestOutcome::Cancelled)
            );
            ensure!(
                log.current_hitl_request(&identity_b)?
                    .context("B canonical request missing")?
                    .outcome
                    == Some(HitlRequestOutcome::Answered)
            );
            assert_requests(&fixture, "HUMAN_A_ONLY", "HUMAN_B_ONLY", 2)?;
            assert_requests(&fixture, "HUMAN_B_ONLY", "HUMAN_A_ONLY", 3)?;
            Box::pin(assert_terminal(
                &fixture,
                &first,
                A,
                TaskRunStatus::Cancelled,
                "HUMAN_A_ONLY",
                "HUMAN_B_ONLY",
            ))
            .await?;
            Box::pin(assert_terminal(
                &fixture,
                &second,
                B,
                TaskRunStatus::Completed,
                "HUMAN_B_ONLY",
                "HUMAN_A_ONLY",
            ))
            .await?;
            Ok(())
        }),
    )
    .await
}

#[tokio::test]
async fn workspace_concurrent_hitl_replies_keep_original_pending_and_cancelled_targets()
-> Result<(), String> {
    const SELECTOR: &str = "state::workspace_concurrency_tests::workspace_concurrent_hitl_replies_keep_original_pending_and_cancelled_targets";
    let scenario: LocalBoxFuture<'_, Result<(), String>> = Box::pin(async {
        Box::pin(hitl_reply_scenario())
            .await
            .map_err(|e| format!("{e:#}"))
    });
    isolated_extension_scenario(SELECTOR, scenario).await
}

// Human A/A requires independent authorization for each original workspace,
// database and conversation, including the same raw ID in different hosts.
// The strict counterexample remains a required boundary regression.
// Prewarming both pooled Agents prevents construction from hiding its outcome.
async fn cross_host_session_approval_scenario() -> Result<()> {
    const SHARED: &str = "same-raw-conversation-in-two-hosts";
    let fixture = Box::pin(fixture(Model::new(Scenario::SessionApproval, None))).await?;
    finish_scenario(&fixture, Box::pin(async {
        let runtime_a = fixture.runtime.clone();
        let runtime_b = fixture.state.workspace_access().chat_runtime_for_scope(fixture.decoy.id.as_str()).await?;
        for runtime in [&runtime_a, &runtime_b] {
            runtime.ensure_conversation(NewConversation {
                conversation_id:SHARED.into(), user_id:"cross-host-approval-fixture".into(),
                agent_type:None, title:None,
            }).await?;
        }
        let database_a = runtime_a.sqlite_database().map_err(anyhow::Error::msg)?;
        let database_b = runtime_b.sqlite_database().map_err(anyhow::Error::msg)?;
        ensure!(!database_a.same_owner(&database_b));
        ensure!(runtime_a.execution_scope().workspace_id() != runtime_b.execution_scope().workspace_id());
        let (agent_a, agent_b) = {
            let first = runtime_a.agent_for_turn(SHARED).await?;
            let second = runtime_b.agent_for_turn(SHARED).await?;
            (first.agent(), second.agent())
        };
        ensure!(!Arc::ptr_eq(agent_a.inner(), agent_b.inner()));
        let service_a = agent_a.read(|agent| agent.permission_service().cloned()).await.context("original A permission owner missing")?;
        let service_b = agent_b.read(|agent| agent.permission_service().cloned()).await.context("original B permission owner missing")?;
        ensure!(Arc::ptr_eq(&service_a, &service_b), "this regression must exercise the actual inherited shared permission owner");
        let scope_a = original_root_permission_scope(&runtime_a, &agent_a, SHARED).await?;
        let scope_b = original_root_permission_scope(&runtime_b, &agent_b, SHARED).await?;
        ensure!(scope_a != scope_b, "independent original hosts require distinct permission scopes");
        let args = json!({"command":"printf approved-A", "timeout":10});
        let mut first = Box::pin(start_turn_on_runtime(&fixture, &runtime_a, SHARED,
            "cross-host-a-root", "APPROVAL_A_FIRST")).await?;
        ensure!(Arc::ptr_eq(first.agent.inner(), agent_a.inner()), "A did not reuse its original prewarmed Agent");
        let identity_a = next_request_on_runtime(&runtime_a, &mut first, SHARED, HitlRequestKind::Approval).await?;
        answer(&first.channel, &identity_a, "a")?;
        ensure!(matches!(first.finish().await?, TurnOutcome::Completed));
        let cache_a_before_b = service_a.is_approved(&scope_a, "shell", &args);
        ensure!(cache_a_before_b, "actual original A /reply a did not establish its SessionTool grant");
        let b_lookup_before_start = service_b.is_approved(&scope_b, "shell", &args);
        let mut second = Box::pin(start_turn_on_runtime(&fixture, &runtime_b, SHARED,
            "cross-host-b-root", "APPROVAL_B_FIRST")).await?;
        ensure!(Arc::ptr_eq(second.agent.inner(), agent_b.inner()), "B did not reuse its original prewarmed Agent");
        let completed = second.join.clone();
        let channel = second.channel.clone();
        let cache_a_after_b_admission = service_a.is_approved(&scope_a, "shell", &args);
        let (requested_b, cache_a_at_b_boundary, identity_b) = tokio::select! {
            _ = async {
                loop {
                    let finished = completed.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_none_or(|join| join.is_finished());
                    if finished { break; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {
                ensure!(matches!(second.finish().await?, TurnOutcome::Completed));
                (false, service_a.is_approved(&scope_a, "shell", &args), None)
            }
            prompt = second.prompts.recv() => {
                let prompt = prompt?;
                let page = runtime_b.chat_events().active_hitl_requests(runtime_b.execution_scope().workspace_id(), SHARED, None, 16)?;
                ensure!(page.requests.len() == 1);
                let identity = page.requests[0].receipt.identity.clone();
                ensure!(prompt.contains(&identity.response_target));
                ensure!(identity.kind == HitlRequestKind::Approval);
                ensure!(identity.scope.workspace_id.as_deref() == Some(runtime_b.execution_scope().workspace_id()));
                ensure!(identity.scope.conversation_id.as_deref() == Some(SHARED));
                ensure!(identity.scope.root_turn_id.as_deref() == Some("cross-host-b-root"));
                ensure!(identity.scope.workspace_id != identity_a.scope.workspace_id);
                let retained = service_a.is_approved(&scope_a, "shell", &args);
                answer(&channel, &identity, "a")?;
                ensure!(matches!(second.finish().await?, TurnOutcome::Completed));
                (true, retained, Some(identity))
            }
            _ = tokio::time::sleep(WAIT) => anyhow::bail!("prewarmed B neither completed nor exposed its original independent approval in 5s"),
        };
        let count_a = approval_count(&runtime_a, SHARED, "cross-host-a-root")?;
        let count_b = approval_count(&runtime_b, SHARED, "cross-host-b-root")?;
        std::fs::write(fixture._directory.path().join("cross-host-session-approval-observation.json"),
            serde_json::to_vec_pretty(&json!({
                "prewarmed_both_original_agents":true,
                "actual_A_permission_scope":scope_a, "actual_B_permission_scope":scope_b,
                "raw_conversation":SHARED,
                "workspace_A":runtime_a.execution_scope().workspace_id(),
                "workspace_B":runtime_b.execution_scope().workspace_id(),
                "database_A":database_a.database_id(), "database_B":database_b.database_id(),
                "generation_A":database_a.product_data_generation(), "generation_B":database_b.product_data_generation(),
                "cache_A_before_B":cache_a_before_b, "B_cache_lookup_before_start":b_lookup_before_start,
                "cache_A_after_B_admission":cache_a_after_b_admission,
                "cache_A_at_B_actual_permission_boundary":cache_a_at_b_boundary,
                "actual_B_requested_approval":requested_b,
                "saved_A_approval_count":count_a, "saved_B_approval_count":count_b,
                "A_original_request":identity_a, "B_original_request":identity_b,
                "A_main_calls":fixture.model.captured("APPROVAL_A_FIRST").len(),
                "B_main_calls":fixture.model.captured("APPROVAL_B_FIRST").len(),
                "qualification":"actual registered hosts and prewarmed pools; original driver, PermissionService and Channel /reply a; no direct grants or clearing",
            }))?)?;
        ensure!(count_a == 1);
        ensure!(fixture.model.captured("APPROVAL_A_FIRST").len() == 2 && fixture.model.captured("APPROVAL_B_FIRST").len() == 2);
        for (runtime, run, expected_marker, foreign_marker) in [
            (&runtime_a, &first.run_id, "APPROVAL_A_FIRST", "APPROVAL_B_FIRST"),
            (&runtime_b, &second.run_id, "APPROVAL_B_FIRST", "APPROVAL_A_FIRST"),
        ] {
            let stored = runtime.task_runtime().context("original host TaskRuntime missing")?.get_run(run)?.context("original host Run missing")?;
            ensure!(stored.status == TaskRunStatus::Completed && stored.workspace_id == runtime.execution_scope().workspace_id());
            let messages = runtime.conversation_store().context("original host transcript missing")?.get_messages(SHARED).await?;
            let text = serde_json::to_string(&messages)?;
            ensure!(text.contains(expected_marker) && !text.contains(foreign_marker));
        }
        ensure!(requested_b && count_b == 1 && cache_a_after_b_admission && cache_a_at_b_boundary,
            "PREWARMED_CROSS_HOST_SESSION_APPROVAL_BOUNDARY: B_requested={requested_b}, B_saved_approvals={count_b}, A_cache_after_B={cache_a_after_b_admission}, A_cache_at_B_boundary={cache_a_at_b_boundary}; same raw conversation must not inherit another host's SessionTool grant and B must not clear A");
        Ok(())
    })).await
}

#[tokio::test]
async fn prewarmed_workspace_hosts_with_same_raw_conversation_require_independent_approval()
-> Result<(), String> {
    const SELECTOR: &str = "state::workspace_concurrency_tests::prewarmed_workspace_hosts_with_same_raw_conversation_require_independent_approval";
    isolated_extension_scenario(
        SELECTOR,
        Box::pin(async {
            Box::pin(cross_host_session_approval_scenario())
                .await
                .map_err(|e| format!("{e:#}"))
        }),
    )
    .await
}

#[path = "workspace_concurrency_default_child_tests.rs"]
mod default_child_permission_consumer_candidate;

/// Preserve a genuine extra prompt on a broken implementation so its original
/// driver still settles before the strict zero-repeat-approval assertion.
async fn finish_recreated_repeat(
    fixture: &Fixture,
    turn: &mut RunningTurn,
    conversation: &str,
    root: &str,
) -> Result<bool> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if turn.is_finished()? {
            ensure!(matches!(turn.finish().await?, TurnOutcome::Completed));
            return Ok(false);
        }
        tokio::select! {
            prompt=turn.prompts.recv()=>{
                let prompt=prompt?;
                let page=fixture.runtime.chat_events().active_hitl_requests(
                    fixture.runtime.execution_scope().workspace_id(),conversation,None,16)?;
                ensure!(page.requests.len()==1);
                let identity=page.requests[0].receipt.identity.clone();
                ensure!(identity.kind==HitlRequestKind::Approval
                    && identity.scope.root_turn_id.as_deref()==Some(root)
                    && identity.scope.conversation_id.as_deref()==Some(conversation)
                    && prompt.contains(&identity.response_target));
                answer(&turn.channel,&identity,"a")?;
                ensure!(matches!(turn.finish().await?,TurnOutcome::Completed));
                return Ok(true);
            }
            _=tokio::time::sleep(Duration::from_millis(10))=>{},
            _=tokio::time::sleep_until(deadline)=>anyhow::bail!(
                "second new Run neither finished nor produced its original approval in 5s"),
        }
    }
}

async fn deleted_conversation_explicit_recreate_scenario() -> Result<()> {
    use echo_agent::memory::ConversationProjectionLifecycle;
    use echo_agent::state::{
        AgentCheckpoint, RuntimeCheckpointCasRequest, RuntimeCheckpointCasStatus,
        RuntimeScopeLifecycle, RuntimeStateExpectedVersion, RuntimeStateVersion,
        TranscriptProjectionCheckpoint,
    };

    let _checkpoint_observation = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_env_filter("echo_agent_app_core::managed_runtime_identity=debug")
            .without_time()
            .with_ansi(false)
            .with_test_writer()
            .finish(),
    );
    let fixture = Box::pin(fixture(Model::new(Scenario::SessionApproval, None))).await?;
    finish_scenario(&fixture, Box::pin(async {
        let workspace = fixture.runtime.execution_scope().workspace_id();
        let conversations = fixture.runtime.conversation_store()
            .context("original conversation store missing")?;
        let runtime_states = fixture.runtime.runtime_state_store()
            .context("original runtime checkpoint store missing")?;
        let runtime = fixture.runtime.task_runtime()
            .context("original TaskRuntime missing")?;
        let mut stages = json!({
            "origin":"registered workspace / original driver / aggregate delete / guarded ensure and explicit create",
            "workspace_id":workspace,
            "conversation_id":A,
            "original_turn":"not_reached",
            "aggregate_delete":"not_reached",
            "ordinary_ensure_after_delete":"not_reached",
            "explicit_create_same_raw_id":"not_reached",
            "new_run":"not_reached",
            "second_new_run":"not_reached",
            "load_only_restore":"not_reached",
            "manual_compression":"not_reached",
        });
        let evidence_path = fixture._directory.path().join("deleted-conversation-explicit-recreate-stages.json");
        let persist = |value: &Value| -> Result<()> {
            std::fs::write(&evidence_path, serde_json::to_vec_pretty(value)?)?;
            Ok(())
        };
        persist(&stages)?;
        let (original_b, identity_b) = Box::pin(approve_once(&fixture, B,
            "delete-recreate-unrelated-b", "APPROVAL_B_FIRST")).await?;
        let service = original_b.agent.read(|agent| agent.permission_service().cloned())
            .await.context("original shared permission authority missing")?;
        let scope_b = original_root_permission_scope(&fixture.runtime, &original_b.agent, B).await?;
        let args_b = json!({"command":"printf approved-B", "timeout":10});
        ensure!(service.is_approved(&scope_b, "shell", &args_b));
        stages["unrelated_B"] = json!({"approval":identity_b,"scope":scope_b,"valid_before_delete":true});
        persist(&stages)?;
        let (turn, identity) = Box::pin(approve_once(&fixture, A,
            "delete-recreate-old-root", "DELETE_RECREATE_A_OLD")).await?;
        let old_permission_scope = original_root_permission_scope(&fixture.runtime, &turn.agent, A).await?;
        ensure!(service.is_approved(&old_permission_scope, "shell", &json!({"command":"printf approved-A", "timeout":10})));
        assert_requests(&fixture, "DELETE_RECREATE_A_OLD", "APPROVAL_B_FIRST", 2)?;
        tokio::time::timeout(WAIT, runtime.wait_for_run_driver_idle(&turn.run_id))
            .await.context("old original Run did not physically settle in 5s")?;
        let old_authority = conversations.get_projection_authority(A).await?
            .context("old real saving producer did not establish authority")?;
        ensure!(old_authority.lifecycle == ConversationProjectionLifecycle::Live);
        let old_runtime = runtime_states.load_runtime_state(A, A).await?
            .context("old actual Turn did not save its runtime checkpoint")?;
        ensure!(old_runtime.checkpoint.is_some());
        ensure!(old_runtime.scope.lifecycle == RuntimeScopeLifecycle::Active);
        let summaries = fixture.runtime.tool_executions()
            .checked_summaries_for_conversation(workspace, A)?;
        ensure!(summaries.len() == 1 && summaries[0].name == "shell"
            && summaries[0].status == ToolExecutionStatus::Succeeded);
        ensure!(summaries[0].run_id.as_deref() == Some(turn.run_id.as_str()));
        stages["original_turn"] = json!({
            "status":"completed", "run_id":turn.run_id, "approval_identity":identity,
            "authority":old_authority, "runtime":old_runtime,
            "tool":summaries[0], "main_model_calls":2, "physical_owner":"idle",
        });
        persist(&stages)?;

        let deleted = fixture.state.conversations().delete_conversation_scoped(workspace, A).await?;
        stages["aggregate_delete"] = serde_json::to_value(&deleted)?;
        persist(&stages)?;
        ensure!(!deleted.cleanup_pending, "aggregate deletion must fully finish before recreation");
        ensure!(conversations.get_conversation(A).await?.is_none());
        let deleted_authority = conversations.get_projection_authority(A).await?
            .context("aggregate delete lost its real projection tombstone")?;
        let retired_runtime = runtime_states.load_runtime_state(A, A).await?
            .context("aggregate delete lost its original runtime retirement")?;
        stages["deleted_authority"] = serde_json::to_value(&deleted_authority)?;
        stages["retired_runtime"] = serde_json::to_value(&retired_runtime)?;
        persist(&stages)?;
        ensure!(deleted_authority.epoch == old_authority.epoch
            && deleted_authority.lifecycle == ConversationProjectionLifecycle::Deleted);
        ensure!(retired_runtime.scope.lifecycle == RuntimeScopeLifecycle::Tombstoned);
        ensure!(matches!(retired_runtime.version, RuntimeStateVersion::Retired { .. }));
        ensure!(retired_runtime.checkpoint.is_none());
        tokio::time::timeout(WAIT, runtime.wait_for_run_driver_idle(&turn.run_id))
            .await.context("aggregate delete returned before original physical owner settled in 5s")?;
        ensure!(fixture.runtime.pool().context("original pool missing")?.active_execution_count() == 0);

        let new_conversation = || NewConversation {
            conversation_id:A.into(), user_id:"concurrency-fixture".into(),
            agent_type:None, title:None,
        };
        let ensured = fixture.runtime.ensure_conversation(new_conversation()).await;
        stages["ordinary_ensure_after_delete"] = json!({
            "accepted":ensured.is_ok(), "error":ensured.as_ref().err().map(ToString::to_string),
        });
        persist(&stages)?;
        ensure!(ensured.is_err(), "ordinary ensure must not resurrect a deleted original identity");
        let after_ensure = conversations.get_projection_authority(A).await?
            .context("ordinary ensure lost the tombstoned authority")?;
        ensure!(after_ensure == deleted_authority);
        ensure!(conversations.get_conversation(A).await?.is_none());

        let created = fixture.runtime.create_conversation(new_conversation()).await;
        stages["explicit_create_same_raw_id"] = json!({
            "accepted":created.is_ok(), "error":created.as_ref().err().map(ToString::to_string),
        });
        let after_create = conversations.get_projection_authority(A).await?;
        stages["authority_after_explicit_create"] = serde_json::to_value(&after_create)?;
        stages["runtime_after_create_without_new_run"] =
            serde_json::to_value(runtime_states.load_runtime_state(A, A).await?)?;
        persist(&stages)?;
        let created = created.context("EXPLICIT_CREATE_AFTER_COMPLETED_DELETE_MUST_START_NEW_EPOCH")?;
        ensure!(created.conversation_id == A);
        let next_authority = after_create.context("explicit new conversation lost real authority")?;
        ensure!(next_authority.lifecycle == ConversationProjectionLifecycle::Live);
        ensure!(next_authority.epoch == old_authority.epoch.checked_add(1)
            .context("old actual conversation epoch is exhausted")?);
        stages["explicit_create_same_raw_id"]["new_epoch"] = json!(next_authority.epoch);
        persist(&stages)?;
        let independent_generation = "independent-framework-recreated-checkpoint";
        let mut independent_checkpoint = AgentCheckpoint::new(independent_generation);
        independent_checkpoint.payload = AgentCheckpoint::prepare_payload(
            Vec::new(),
            Some(TranscriptProjectionCheckpoint {
                generation_id: independent_generation.into(),
                next_ordinal: 0,
                projected: Vec::new(),
                context_only: None,
            }),
        )?;
        let independent_save = runtime_states.compare_and_save_checkpoint(RuntimeCheckpointCasRequest {
            scope_id: A.into(),
            runtime_state_id: independent_generation.into(),
            conversation_epoch: Some(next_authority.epoch),
            expected_scope_revision: retired_runtime.scope.revision,
            expected_state_version: RuntimeStateExpectedVersion::Absent,
            checkpoint: independent_checkpoint.clone(),
            managed_import: None,
        }).await?;
        ensure!(independent_save.status == RuntimeCheckpointCasStatus::Applied);
        ensure!(independent_save.scope.lifecycle == RuntimeScopeLifecycle::Active);
        stages["framework_opened_recreated_scope"] = serde_json::to_value(&independent_save)?;
        persist(&stages)?;
        ensure!(service.is_approved(&scope_b, "shell", &args_b),
            "deleting and recreating A must not clear B's still-valid approval");
        ensure!(matches!(turn.channel.try_resolve_message(&format!(
            "/reply {} late-old-incarnation", identity.response_target)), ChannelHumanLoopResolution::Rejected(_)));
        let new_preparation = fixture.runtime.agent_for_turn(A).await?;
        let new_agent = new_preparation.agent();
        ensure!(!Arc::ptr_eq(new_agent.inner(), turn.agent.inner()),
            "completed aggregate delete must retire the original pooled Agent");
        ensure!(new_agent.read(|agent| agent.conversation_id().map(str::to_owned)).await.as_deref()==Some(A));
        let new_service = new_agent.read(|agent| agent.permission_service().cloned()).await
            .context("recreated A permission authority missing")?;
        ensure!(Arc::ptr_eq(&service, &new_service));
        let new_permission_scope = original_root_permission_scope(&fixture.runtime, &new_agent, A).await?;
        ensure!(old_permission_scope != new_permission_scope);
        let new_args = json!({
            "command":"printf '%s\\n' 'new-incarnation-effect' >> recreated-A.effects; printf approved-A",
            "timeout":10
        });
        ensure!(!service.is_approved(&new_permission_scope, "shell", &new_args),
            "new incarnation must not inherit old A's SessionTool grant");
        drop(new_preparation);
        stages["new_run"] = json!({"phase":"starting_original_driver", "old_permission_scope":old_permission_scope,
            "new_permission_scope":new_permission_scope});
        persist(&stages)?;
        let (new_first, new_approval) = Box::pin(approve_once(&fixture, A,
            "delete-recreate-new-first", "DELETE_RECREATE_A_NEW_FIRST")).await?;
        tokio::time::timeout(WAIT, runtime.wait_for_run_driver_idle(&new_first.run_id))
            .await.context("new original Run did not physically settle in 5s")?;
        ensure!(service.is_approved(&new_permission_scope, "shell", &new_args));
        let first_runtime_id = crate::managed_runtime_identity::select_ordinary_runtime_state_id(
            conversations.as_ref(), runtime_states.as_ref(), A).await?.runtime_state_id;
        ensure!(first_runtime_id != A, "new incarnation cannot reuse old Retired runtime ID");
        let first_checkpoint = runtime_states.load_runtime_state(A, &first_runtime_id).await?
            .context("new original producer did not save its checkpoint")?;
        ensure!(matches!(first_checkpoint.version, RuntimeStateVersion::Managed{..}));
        ensure!(first_checkpoint.runtime_state_id==first_runtime_id && first_checkpoint.scope.scope_id==A);
        ensure!(first_checkpoint.scope.conversation_epoch==Some(next_authority.epoch));
        ensure!(first_checkpoint.checkpoint.as_ref().is_some_and(|checkpoint|checkpoint.conversation_id==first_runtime_id));
        stages["new_run"] = json!({"phase":"completed_and_physically_idle", "run_id":new_first.run_id,
            "approval":new_approval,"runtime_state_id":first_runtime_id,"checkpoint":first_checkpoint});
        persist(&stages)?;

        let mut new_second = Box::pin(start_turn(&fixture,A,
            "delete-recreate-new-second","DELETE_RECREATE_A_NEW_SECOND")).await?;
        let extra_second_approval = Box::pin(finish_recreated_repeat(&fixture, &mut new_second, A,
            "delete-recreate-new-second")).await?;
        tokio::time::timeout(WAIT, runtime.wait_for_run_driver_idle(&new_second.run_id))
            .await.context("second new original Run did not physically settle in 5s")?;
        let second_runtime_id = crate::managed_runtime_identity::select_ordinary_runtime_state_id(
            conversations.as_ref(), runtime_states.as_ref(), A).await?.runtime_state_id;
        let first_approval_count = approval_count(&fixture.runtime,A,"delete-recreate-new-first")?;
        let second_approval_count = approval_count(&fixture.runtime,A,"delete-recreate-new-second")?;
        stages["second_new_run"] = json!({"run_id":new_second.run_id,"runtime_state_id":second_runtime_id,
            "first_approval_count":first_approval_count,"second_approval_count":second_approval_count,
            "extra_second_approval":extra_second_approval});
        persist(&stages)?;
        ensure!(first_runtime_id==second_runtime_id && new_first.run_id!=new_second.run_id);
        ensure!(!extra_second_approval && first_approval_count==1 && second_approval_count==0);
        ensure!(Arc::ptr_eq(new_first.agent.inner(),new_second.agent.inner()));
        let live_messages = conversations.get_messages(A).await?;
        let live_text = serde_json::to_string(&live_messages)?;
        ensure!(live_text.contains("DELETE_RECREATE_A_NEW_FIRST") && live_text.contains("DELETE_RECREATE_A_NEW_SECOND"));
        ensure!(!live_text.contains("DELETE_RECREATE_A_OLD"));
        assert_requests(&fixture,"DELETE_RECREATE_A_NEW_FIRST","DELETE_RECREATE_A_OLD",2)?;
        assert_requests(&fixture,"DELETE_RECREATE_A_NEW_SECOND","DELETE_RECREATE_A_OLD",2)?;
        let effects_path = fixture.project.join("recreated-A.effects");
        let effects_before_management = std::fs::read(&effects_path)?;
        ensure!(std::str::from_utf8(&effects_before_management)?.lines().collect::<Vec<_>>()
            == vec!["new-incarnation-effect";2]);
        let tools_before_management = fixture.runtime.tool_executions().checked_summaries_for_conversation(workspace,A)?;
        ensure!(tools_before_management.len()==2 && tools_before_management.iter().all(|tool|
            tool.name=="shell" && tool.status==ToolExecutionStatus::Succeeded));
        for (original_run,original_message) in [(&new_first.run_id,"delete-recreate-new-first"),
            (&new_second.run_id,"delete-recreate-new-second")] {
            let stored_run=runtime.get_run(original_run)?.context("recreated Root Run missing")?;
            ensure!(stored_run.status==TaskRunStatus::Completed && stored_run.workspace_id==workspace
                && stored_run.conversation_id==A && stored_run.root_message_id==original_message);
            let owned=tools_before_management.iter().filter(|tool|
                tool.run_id.as_deref()==Some(original_run.as_str())).collect::<Vec<_>>();
            ensure!(owned.len()==1 && owned[0].owner==ToolExecutionOwner::Chat{message_id:original_message.into()});
        }
        let captured_before_management = [fixture.model.captured("DELETE_RECREATE_A_NEW_FIRST").len(),
            fixture.model.captured("DELETE_RECREATE_A_NEW_SECOND").len(),fixture.model.captured("APPROVAL_B_FIRST").len()];
        let load_owner = fixture.runtime.agent_for_turn(A).await?;
        let restored = Box::pin(crate::managed_conversation::resume_or_import(conversations.as_ref(),
            runtime_states.as_ref(),&load_owner.agent(),A)).await?;
        drop(load_owner);
        ensure!(restored>0);
        let restored_runtime_id = crate::managed_runtime_identity::select_ordinary_runtime_state_id(
            conversations.as_ref(),runtime_states.as_ref(),A).await?.runtime_state_id;
        stages["load_only_restore"] = json!({"restored_message_count":restored,"runtime_state_id":restored_runtime_id});
        persist(&stages)?;
        ensure!(restored_runtime_id==first_runtime_id);
        let summary_llm = Arc::new(MockLlmClient::new().with_response(
            "The recreated conversation performed exactly two original Shell calls; preserve its current workspace, new session authorization and continuation evidence."));
        let compressor_provider = summary_llm.clone();
        new_agent.read_async(|agent|Box::pin(async move {
            agent.set_compressor(echo_agent::compression::compressor::SummaryCompressor::new(
                compressor_provider,0).with_recent_token_budget(1)).await;
        })).await;
        stages["manual_compression"] = json!({"phase":"calling_original_app_owned_flow"});
        persist(&stages)?;
        let compression = Box::pin(fixture.state.conversations().compress_conversation_owned(crate::manual_compression::ManualCompressionRequest {
            workspace_id:workspace.into(), conversation_id:A.into(),surface:ForegroundTurnSurface::Gui,
            focus:Some("keep recreated conversation evidence".into()),
        })).await?;
        let compressed_runtime_id = crate::managed_runtime_identity::select_ordinary_runtime_state_id(
            conversations.as_ref(),runtime_states.as_ref(),A).await?.runtime_state_id;
        stages["manual_compression"] = json!({"phase":"completed_original_flow", "runtime_state_id":compressed_runtime_id,
            "receipt":compression,"summary_provider_called":summary_llm.last_messages().is_some()});
        persist(&stages)?;
        ensure!(compressed_runtime_id==first_runtime_id);
        ensure!(compression.conversation_id==A && compression.checkpoint.as_ref().is_some_and(|checkpoint|
            checkpoint.strategy=="Summary" && checkpoint.focus_instructions.as_deref()==Some("keep recreated conversation evidence")));
        ensure!(summary_llm.last_messages().is_some(), "real configured summary provider was not consumed");
        ensure!([fixture.model.captured("DELETE_RECREATE_A_NEW_FIRST").len(),
            fixture.model.captured("DELETE_RECREATE_A_NEW_SECOND").len(),fixture.model.captured("APPROVAL_B_FIRST").len()]
            == captured_before_management, "load-only restore/manual compression must not run the conversation model");
        ensure!(std::fs::read(&effects_path)?==effects_before_management);
        let tools_after_management = fixture.runtime.tool_executions().checked_summaries_for_conversation(workspace,A)?;
        ensure!(serde_json::to_value(&tools_after_management)?==serde_json::to_value(&tools_before_management)?);
        let still_retired = runtime_states.load_runtime_state(A,A).await?.context("old retirement missing after new runs")?;
        ensure!(matches!(still_retired.version,RuntimeStateVersion::Retired{..}) && still_retired.checkpoint.is_none());
        ensure!(service.is_approved(&new_permission_scope,"shell",&new_args) && service.is_approved(&scope_b,"shell",&args_b));
        ensure!(serde_json::to_string(&conversations.get_messages(B).await?)?.contains("APPROVAL_B_FIRST"));
        let unrelated_tools=fixture.runtime.tool_executions().checked_summaries_for_conversation(workspace,B)?;
        ensure!(unrelated_tools.len()==1 && unrelated_tools[0].run_id.as_deref()==Some(original_b.run_id.as_str())
            && unrelated_tools[0].status==ToolExecutionStatus::Succeeded);
        ensure!(fixture.runtime.pool().context("original pool missing")?.active_execution_count()==0);
        let independent_state = runtime_states.load_runtime_state(A, independent_generation).await?
            .context("ordinary chat lost the independent Framework checkpoint")?;
        ensure!(independent_state.version == independent_save.version);
        ensure!(serde_json::to_value(&independent_state.checkpoint)? == serde_json::to_value(Some(independent_checkpoint))?);
        let reserved = NewConversation {
            conversation_id: first_runtime_id.clone(),
            user_id: "concurrency-fixture".into(),
            agent_type: None,
            title: Some("independent conversation".into()),
        };
        let error = fixture.runtime.create_conversation(reserved.clone()).await
            .err().context("explicit create accepted the internal checkpoint ID")?;
        ensure!(error.to_string().contains("reserved for internal checkpoints"));
        ensure!(conversations.get_projection_authority(&first_runtime_id).await?.is_none());
        // A pre-existing product row can share this raw ID. Deletion must preserve its owner.
        conversations.ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
            conversation: reserved,
            expected_tombstone_epoch: None,
        }).await?;
        let independent_before = conversations.get_projection_authority(&first_runtime_id).await?
            .context("independent conversation missing before A deletion")?;
        let independent = fixture.runtime.agent_for_turn(&first_runtime_id).await?;
        let independent_agent = independent.agent();
        drop(independent);
        let deleted_again = fixture.state.conversations().delete_conversation_scoped(workspace, A).await?;
        ensure!(!deleted_again.cleanup_pending);
        ensure!(conversations.get_projection_authority(&first_runtime_id).await?.as_ref() == Some(&independent_before));
        let retained = fixture.runtime.pool().context("original pool missing")?
            .lease_existing(&first_runtime_id).await?
            .context("A deletion evicted the independent Agent")?;
        ensure!(Arc::ptr_eq(retained.agent().inner(), independent_agent.inner()));
        drop(retained);
        let retired_family = runtime_states.load_runtime_state(A, &first_runtime_id).await?
            .context("A deletion lost its checkpoint fence")?;
        ensure!(matches!(retired_family.version, RuntimeStateVersion::Retired { .. }) && retired_family.checkpoint.is_none());
        stages["final_invariants"] = json!({"ordinary_runtime_id_stable":first_runtime_id,
            "old_raw_runtime_still_retired":true,"unrelated_B_approval_preserved":true,
            "new_A_approval_preserved":true,"new_A_model_calls":[2,2],"new_A_native_effects":2,
            "restore_or_compression_model_tool_effect_reexecution":0});
        persist(&stages)?;
        Ok(())
    })).await
}

#[tokio::test]
async fn empty_conversation_survives_repeated_delete_and_recreate() -> Result<(), String> {
    const SELECTOR: &str = "state::workspace_concurrency_tests::empty_conversation_survives_repeated_delete_and_recreate";
    isolated_extension_scenario(
        SELECTOR,
        Box::pin(async {
            let result: Result<()> = Box::pin(async {
                let fixture =
                    Box::pin(fixture(Model::new(Scenario::SessionApproval, None))).await?;
                finish_scenario(
                    &fixture,
                    Box::pin(async {
                        let workspace = fixture.runtime.execution_scope().workspace_id();
                        let conversations = fixture
                            .runtime
                            .conversation_store()
                            .context("original conversation store missing")?;
                        let runtime = fixture
                            .runtime
                            .runtime_state_store()
                            .context("original runtime store missing")?;
                        let mut epoch = conversations
                            .get_projection_authority(A)
                            .await?
                            .context("initial conversation epoch missing")?
                            .epoch;
                        for _ in 0..2 {
                            ensure!(runtime.runtime_state_ids(A).await?.is_empty());
                            let deleted = fixture
                                .state
                                .conversations()
                                .delete_conversation_scoped(workspace, A)
                                .await?;
                            ensure!(!deleted.cleanup_pending);
                            ensure!(conversations.get_conversation(A).await?.is_none());
                            fixture
                                .runtime
                                .create_conversation(NewConversation {
                                    conversation_id: A.into(),
                                    user_id: "concurrency-fixture".into(),
                                    agent_type: None,
                                    title: None,
                                })
                                .await?;
                            epoch = epoch.checked_add(1).context("fixture epoch exhausted")?;
                            ensure!(
                                conversations
                                    .get_projection_authority(A)
                                    .await?
                                    .is_some_and(|live| {
                                        live.epoch == epoch && live.lifecycle
                            == echo_agent::memory::ConversationProjectionLifecycle::Live
                                    })
                            );
                        }
                        let (turn, _) = Box::pin(approve_once(
                            &fixture,
                            A,
                            "empty-recreated-first",
                            "APPROVAL_A_FIRST",
                        ))
                        .await?;
                        let saved = runtime.load_runtime_state(A, A).await?.context(
                            "recreated empty conversation lost its original checkpoint slot",
                        )?;
                        ensure!(
                            saved.checkpoint.is_some()
                                && saved.scope.conversation_epoch == Some(epoch)
                        );
                        let store = fixture
                            .runtime
                            .task_runtime()
                            .context("original TaskRuntime missing")?;
                        tokio::time::timeout(WAIT, store.wait_for_run_driver_idle(&turn.run_id))
                            .await?;
                        Ok(())
                    }),
                )
                .await
            })
            .await;
            result.map_err(|error| format!("{error:#}"))
        }),
    )
    .await
}

#[tokio::test]
async fn completed_delete_rejects_ensure_and_explicit_create_starts_new_conversation_epoch()
-> Result<(), String> {
    const SELECTOR: &str = "state::workspace_concurrency_tests::completed_delete_rejects_ensure_and_explicit_create_starts_new_conversation_epoch";
    isolated_extension_scenario(
        SELECTOR,
        Box::pin(async {
            Box::pin(deleted_conversation_explicit_recreate_scenario())
                .await
                .map_err(|error| format!("{error:#}"))
        }),
    )
    .await
}
