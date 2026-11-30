//! Actual registered-workspace default factory and same child session consumer.
//! Controlled model transport selects calls; original producers supply all results.

use super::*;
use crate::state::workspace_transition_tests::isolated_extension_scenario_with_env;
use echo_agent::tools::permission::{PermissionMode, PermissionRule, RuleMatcher, RuleSource};
use std::collections::HashSet;
const ROOT_FIRST: &str = "DEFAULT_CHILD_ROOT_FIRST";
const ROOT_SECOND: &str = "DEFAULT_CHILD_ROOT_SECOND";
const CHILD_FIRST: &str = "DEFAULT_FACTORY_CHILD_FIRST";
const CHILD_SECOND: &str = "DEFAULT_FACTORY_CHILD_SECOND";
const CHILD_ENVIRONMENT: &[(&str, &str)] = &[("ECHO_TEST_DEFAULT_CHILD_PERMISSION_OBSERVE", "1")];
const FILE_BYTES: &str = "DEFAULT_FACTORY_CHILD_BYTES_01\n";
const WRITER_FILE: &str = "default-factory-write.txt";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildProbe {
    Reviewer,
    Writer,
}

impl ChildProbe {
    fn role(self) -> &'static str {
        match self {
            Self::Reviewer => "reviewer",
            Self::Writer => "general-purpose",
        }
    }

    fn tool(self) -> &'static str {
        match self {
            Self::Reviewer => "read_file",
            Self::Writer => "shell",
        }
    }

    fn prompt_marker(self) -> &'static str {
        match self {
            Self::Reviewer => "You are Echo's Reviewer",
            Self::Writer => "You are Echo's general-purpose execution subagent",
        }
    }

    fn reply(self, first: bool) -> &'static str {
        if self == Self::Writer && first {
            "n original writer control"
        } else {
            "y"
        }
    }

    fn arguments(self, path: &Path) -> Value {
        match self {
            Self::Reviewer => json!({"path": path}),
            Self::Writer => json!({
                "command": format!("printf '%s\\n' '{}' > {WRITER_FILE}", FILE_BYTES.trim_end()),
                "timeout": 10,
            }),
        }
    }
}

struct ProbeModel {
    child: ChildProbe,
    path: PathBuf,
    root_steps: Mutex<HashMap<String, usize>>,
    child_steps: Mutex<HashMap<String, usize>>,
    child_tool_issued: Mutex<HashSet<String>>,
    session: Mutex<Option<String>>,
    dispatch_results: Mutex<Vec<Value>>,
    requests: Mutex<Vec<(String, ChatRequest)>>,
}
fn message_text(request: &ChatRequest, role: Role) -> Vec<String> {
    request
        .messages
        .iter()
        .filter(|message| message.role == role)
        .filter_map(|message| message.content.as_text_ref())
        .map(str::to_string)
        .collect()
}
fn answer(
    request: ChatRequest,
    text: String,
) -> BoxFuture<
    'static,
    echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
> {
    Box::pin(async move {
        MockLlmClient::new()
            .with_model_name("managed-scope-model")
            .with_response(text)
            .chat_stream(request)
            .await
    })
}
impl LlmClient for ProbeModel {
    fn chat(&self, request: ChatRequest) -> BoxFuture<'_, echo_agent::error::Result<ChatResponse>> {
        // Preserve existing Intent/Critic consumers; no fake stored tool result.
        let critique = matches!(request.response_format.as_ref(),
            Some(echo_agent::llm::ResponseFormat::JsonSchema{json_schema}) if json_schema.name == "critique_output");
        Box::pin(async move {
            MockLlmClient::new().with_response(if critique {
                r#"{"score":9.0,"passed":true,"feedback":"original read results observed","suggestions":[]}"#
            } else { r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"# })
                .chat(request).await
        })
    }
    fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> BoxFuture<
        '_,
        echo_agent::error::Result<BoxStream<'static, echo_agent::error::Result<ChatChunk>>>,
    > {
        // Prompt routing chooses controlled MODEL RESPONSES only. Never
        // infer actual execution identity/policy from this branch.
        let system = message_text(&request, Role::System).join("\n");
        let is_child = system.contains(self.child.prompt_marker());
        let phase = if is_child {
            if message_text(&request, Role::User)
                .iter()
                .rev()
                .any(|text| text.contains(CHILD_SECOND))
            {
                CHILD_SECOND
            } else {
                CHILD_FIRST
            }
        } else if message_text(&request, Role::User)
            .iter()
            .rev()
            .any(|text| text.contains(ROOT_SECOND))
        {
            ROOT_SECOND
        } else {
            ROOT_FIRST
        };
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((phase.into(), request.clone()));
        let mut steps = if is_child {
            self.child_steps.lock()
        } else {
            self.root_steps.lock()
        }
        .unwrap_or_else(|e| e.into_inner());
        let ordinal = *steps.entry(phase.into()).or_default();
        *steps.entry(phase.into()).or_default() += 1;
        drop(steps);
        if is_child {
            let already_called = self
                .child_tool_issued
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(phase);
            if !already_called {
                let tool_name = self.child.tool();
                let exposed = request
                    .tools
                    .as_ref()
                    .is_some_and(|tools| tools.iter().any(|tool| tool.function.name == tool_name));
                if !exposed {
                    if ordinal > 0 {
                        return Box::pin(async {
                            Err(echo_agent::error::ReactError::Other(
                                "original child discovery did not expose its tool".into(),
                            ))
                        });
                    }
                    // Normal bounded discovery, not a schema bypass.
                    return scripted_call(
                        "tool_search",
                        json!({"query":tool_name,"limit":1}),
                        request,
                    );
                }
                self.child_tool_issued
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(phase.into());
                return scripted_call(tool_name, self.child.arguments(&self.path), request);
            }
            let observed = request.messages.iter().rev().find(|message| {
                message.role == Role::Tool && message.name.as_deref() == Some(self.child.tool())
            });
            let expects_denial = self.child == ChildProbe::Writer && phase == CHILD_FIRST;
            let valid = observed.is_some_and(|message| {
                let denied = message.tool_result_is_error == Some(true);
                denied == expects_denial
                    && (self.child == ChildProbe::Writer
                        || message
                            .text_content()
                            .is_some_and(|text| text.contains(FILE_BYTES.trim())))
            });
            if !valid {
                return Box::pin(async {
                    Err(echo_agent::error::ReactError::Other(
                        "default child did not consume its actual tool result".into(),
                    ))
                });
            }
            return answer(
                request,
                match self.child {
                    ChildProbe::Reviewer => {
                        format!("DEFAULT_FACTORY_READ_DONE {phase}: {}", FILE_BYTES.trim())
                    }
                    ChildProbe::Writer => format!("DEFAULT_FACTORY_WRITE_DONE {phase}"),
                },
            );
        }
        match ordinal {
            0 => scripted_call(
                "tool_search",
                json!({"query":"agent_tool","limit":1}),
                request,
            ),
            1 => {
                let mut args = json!({
                    "agent_name":self.child.role(), "background":false,
                    "task":format!("{}: Invoke {} on {} and report the observed result. Do not delegate further.",
                        if phase==ROOT_SECOND {CHILD_SECOND}else{CHILD_FIRST},self.child.tool(),self.path.display()),
                });
                if phase == ROOT_SECOND {
                    let session = self
                        .session
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let Some(session) = session else {
                        return Box::pin(async {
                            Err(echo_agent::error::ReactError::Other(
                                "second parent Run cannot invent an absent first-result session"
                                    .into(),
                            ))
                        });
                    };
                    args["session_id"] = json!(session);
                }
                scripted_call("agent_tool", args, request)
            }
            _ => {
                let actual = request
                    .messages
                    .iter()
                    .rev()
                    .find(|message| {
                        message.role == Role::Tool && message.name.as_deref() == Some("agent_tool")
                    })
                    .and_then(|message| message.content.as_text())
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok());
                if let Some(value) = actual {
                    if let Some(session) = value.get("session_id").and_then(Value::as_str) {
                        *self.session.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(session.into());
                    }
                    self.dispatch_results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(value);
                }
                answer(
                    request,
                    format!("Original default-child consumer observation finished for {phase}."),
                )
            }
        }
    }
    fn model_name(&self) -> &str {
        "managed-scope-model"
    }
}

async fn finish_and_observe_hitl(
    fixture: &Fixture,
    turn: &mut RunningTurn,
    reply: &str,
) -> Result<Vec<HitlRequestIdentity>> {
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut answered = Vec::new();
    loop {
        if turn.is_finished()? {
            ensure!(matches!(turn.finish().await?, TurnOutcome::Completed));
            return Ok(answered);
        }
        tokio::select! {
            prompt=turn.prompts.recv()=>{
                let prompt=prompt?;
                let store=fixture.runtime.task_runtime().context("original TaskRuntime absent")?;
                let page=store.agent_invocation_page(&turn.run_id,None,16)?;
                let mut conversations=HashSet::from([A.to_string()]);
                conversations.extend(page.items.iter().map(|call|call.invocation.session_id.clone()));
                let mut identities=Vec::new();
                for conversation in conversations {
                    let active=fixture.runtime.chat_events().active_hitl_requests(
                        fixture.runtime.execution_scope().workspace_id(),&conversation,None,16)?;
                    identities.extend(active.requests.into_iter().map(|request|request.receipt.identity)
                        .filter(|identity|prompt.contains(&identity.response_target)));
                }
                ensure!(identities.len()==1,"prompt must match its single actual canonical Root/child request");
                let identity=identities.remove(0);
                ensure!(identity.kind==HitlRequestKind::Approval,
                    "the original child tool should request approval");
                // Resolve only an actual original-owner request for the fixture.
                super::answer(&turn.channel,&identity,reply)?;
                println!("ECHO_DEFAULT_CHILD_ACTUAL_HITL:{}",json!({"identity":identity,"response":reply}));
                answered.push(identity);
            }
            _=tokio::time::sleep(Duration::from_millis(10))=>{},
            _=tokio::time::sleep_until(deadline)=>{
                anyhow::bail!("probe exceeded original 5s; finish_scenario owns original cancellation/transport rejection/join cleanup");
            }
        }
    }
}

// Keep the original registration/factory and publish only the controlled model
// transport through the existing idle Pool model-generation boundary.
async fn default_child_probe(child: ChildProbe) -> Result<()> {
    ensure!(
        std::env::var_os("ECHO_TEST_DEFAULT_CHILD_PERMISSION_OBSERVE")
            .is_some_and(|value| value == "1")
    );
    let fixture = Box::pin(fixture(Model::new(Scenario::SessionApproval, None))).await?;
    let path = fixture.project.join(match child {
        ChildProbe::Reviewer => "default-factory-read-only.txt",
        ChildProbe::Writer => WRITER_FILE,
    });
    if child == ChildProbe::Reviewer {
        std::fs::write(&path, FILE_BYTES)?;
    }
    let probe = Arc::new(ProbeModel {
        child,
        path: path.clone(),
        root_steps: Mutex::new(HashMap::new()),
        child_steps: Mutex::new(HashMap::new()),
        child_tool_issued: Mutex::new(HashSet::new()),
        session: Mutex::new(None),
        dispatch_results: Mutex::new(Vec::new()),
        requests: Mutex::new(Vec::new()),
    });
    finish_scenario(&fixture,Box::pin(async {
        let pool=fixture.runtime.pool().context("original workspace Pool absent")?;
        let warmed=fixture.runtime.agent_for_turn(A).await?;
        let original_root=warmed.agent();
        let thinking=original_root.read(|agent|agent.thinking().cloned()).await;
        let parent_ps=original_root.read(|agent|agent.permission_service().cloned()).await
            .context("original workspace Root permission service missing")?;
        drop(warmed); // No active execution lease during model publication.
        let (app_config,_)=fixture.state.config.configuration_snapshot().await;
        let runtime=crate::model_config::resolve_runtime_model(&app_config,None)?;
        // The original transport override intentionally drops Agent.llm_config.
        // Prepare the actual configured model, then replace only its transport.
        let mut prepared=crate::infra::prepare_runtime_llm(&runtime).map_err(anyhow::Error::msg)?;
        prepared.client=probe.clone();
        prepared.thinking=thinking;
        pool.prepare_model_publication(app_config,runtime,prepared).await.map_err(anyhow::Error::msg)?
            .commit().await;
        pool.apply_permission_mode(PermissionMode::StrictConfirm).await;
        if child == ChildProbe::Reviewer {
            parent_ps.add_rule(PermissionRule::ask(
                RuleMatcher::Tool {name:child.tool().into()},
                vec!["allow".into(),"deny".into()],
                RuleSource::Session,
            )).await;
        }
        println!("ECHO_DEFAULT_CHILD_PARENT_POLICY:{}",json!({
            "mode":parent_ps.current_mode(),"rules":parent_ps.all_rules().await}));
        let mut first=Box::pin(start_turn(&fixture,A,"default-child-root-1",ROOT_FIRST)).await?;
        // Model publication can replace an idle pooled Agent. Observe the
        // registration held by the admitted Root that actually delegates.
        let registry=first.agent.read(|agent|agent.subagent_registry().clone()).await;
        let registration=registry.resolve_registration(child.role()).await.context("original role missing")?;
        ensure!(registration.is_factory_backed());
        ensure!(registration.definition().tags.iter().any(|tag|tag==&format!("prompt_source:builtin:{}", child.role())));
        let hitl_first=finish_and_observe_hitl(&fixture,&mut first,child.reply(true)).await?;
        if child == ChildProbe::Writer {
            ensure!(!path.exists(), "denied writer reached the file effect");
        }
        let s=probe.session.lock().unwrap_or_else(|e|e.into_inner()).clone().context("first child result has no original S; second Run not_reached")?;
        // Record the cache observation independently of the continuation
        // request. Echo admits the returned session via its durable owner.
        let cached_after_first = registry.contains_session(&s).await;
        ensure!(cached_after_first);
        println!("ECHO_DEFAULT_CHILD_ROOT_REGISTRY:{}",json!({
            "session_id":s,"cached_after_first":cached_after_first}));
        let mut second=Box::pin(start_turn(&fixture,A,"default-child-root-2",ROOT_SECOND)).await?;
        let hitl_second=finish_and_observe_hitl(&fixture,&mut second,child.reply(false)).await?;
        let continued_registry=second.agent.read(|agent|agent.subagent_registry().clone()).await;
        ensure!(Arc::ptr_eq(&registry,&continued_registry));
        ensure!(first.run_id!=second.run_id);
        ensure!(probe.session.lock().unwrap_or_else(|e|e.into_inner()).as_deref()==Some(s.as_str()));
        let cached_after_second = registry.contains_session(&s).await;
        ensure!(cached_after_second);
        for (parent, requests) in [(&first.run_id, &hitl_first), (&second.run_id, &hitl_second)] {
            let child_requests = requests.iter().filter(|identity|
                identity.scope.conversation_id.as_deref() == Some(s.as_str())
            ).collect::<Vec<_>>();
            ensure!(child_requests.len() == 1, "original policy must reach child HITL once in {parent}");
            ensure!(child_requests[0].scope.run_id.as_deref() == Some(parent.as_str()));
        }
        ensure!(hitl_first.iter().all(|first| hitl_second.iter().all(|second|
            first.response_target != second.response_target)));
        {
            let requests = probe.requests.lock().unwrap_or_else(|e|e.into_inner());
            let second_request = requests.iter().find(|(phase,_)|phase==CHILD_SECOND)
                .context("continued child made no model request")?;
            let first_result_visible = second_request.1.messages.iter().any(|message| {
                message.role == Role::Tool
                    && message.name.as_deref() == Some(child.tool())
                    && match child {
                        ChildProbe::Reviewer => message.text_content()
                            .is_some_and(|text| text.contains(FILE_BYTES.trim())),
                        ChildProbe::Writer => message.tool_result_is_error == Some(true),
                    }
            });
            ensure!(first_result_visible,
                "continued child must receive its original first tool result before issuing a second");
        }
        let store=fixture.runtime.task_runtime().context("original store missing")?;
        let mut actual_calls=Vec::new();
        for parent in [&first.run_id,&second.run_id] {
            tokio::time::timeout(WAIT,store.wait_for_run_driver_idle(parent)).await?;
            let calls=store.agent_invocation_page(parent,None,16)?;
            ensure!(calls.items.len()==1);
            ensure!(calls.items[0].invocation.session_id==s);
            ensure!(calls.items[0].invocation.conversation_id==s);
            ensure!(calls.items[0].invocation.agent_role==child.role());
            ensure!(calls.items[0].invocation.status==crate::tasks::task_runtime::agent_invocation_store::AgentInvocationStatus::Settled);
            ensure!(calls.items[0].invocation.parent_run_id==*parent);
            ensure!(calls.items[0].invocation.outcome==Some(crate::tasks::task_runtime::agent_invocation_store::AgentInvocationOutcome::Completed));
            actual_calls.extend(calls.items);
        }
        ensure!(actual_calls[0].invocation.execution_id!=actual_calls[1].invocation.execution_id);
        ensure!(actual_calls[0].owner==actual_calls[1].owner,
            "new parent Run must continue S's original durable owner");
        use sha2::Digest as _;
        let source_sha=format!("{:x}",sha2::Sha256::digest(FILE_BYTES.as_bytes()));
        let database=fixture.runtime.sqlite_database().map_err(anyhow::Error::msg)?;
        let workspace=fixture.runtime.execution_scope().workspace_id();
        let repository=fixture.runtime.tool_executions();
        let summaries=repository.checked_summaries_for_conversation(workspace,&s)?;
        let tool_rows=summaries.iter().filter(|summary|summary.name==child.tool()).collect::<Vec<_>>();
        ensure!(tool_rows.len()==2);
        for (index, call) in actual_calls.iter().enumerate() {
            let row=tool_rows.iter().find(|summary|summary.owner==ToolExecutionOwner::Subagent{
                subagent_run_id:call.invocation.execution_id.clone()}).context("original child tool result missing")?;
            ensure!(row.database_id==database.database_id() && row.workspace_id==workspace);
            ensure!(row.conversation_id.as_deref()==Some(s.as_str()));
            let result=repository.detail_manifest(workspace,&row.detail_ref)?.result.context("original child result body missing")?;
            if child == ChildProbe::Writer && index == 0 {
                ensure!(row.status==ToolExecutionStatus::Failed && !result.success);
            } else {
                ensure!(row.status==ToolExecutionStatus::Succeeded && result.success);
            }
            if child == ChildProbe::Reviewer {
                ensure!(result.output.contains(FILE_BYTES.trim()));
            }
            println!("ECHO_DEFAULT_CHILD_TOOL_RESULT:{}",json!({"call":call,"header":row,"result":result}));
        }
        ensure!(std::fs::read(&path)?==FILE_BYTES.as_bytes());
        let transcript=fixture.runtime.conversation_store().context("original conversation store absent")?.get_messages(&s).await?;
        let transcript_wire=serde_json::to_value(&transcript)?;
        let text=transcript_wire.to_string();
        ensure!(text.contains(CHILD_FIRST) && text.contains(CHILD_SECOND));
        if child == ChildProbe::Reviewer {
            ensure!(text.contains(FILE_BYTES.trim()));
        }
        println!("ECHO_DEFAULT_CHILD_CONSUMER_OBSERVATION:{}",json!({
            "session_id":s,"first_parent_run":first.run_id,"second_parent_run":second.run_id,
            "calls":actual_calls,"actual_hitl_first":hitl_first,"actual_hitl_second":hitl_second,
            "dispatch_results":*probe.dispatch_results.lock().unwrap_or_else(|e|e.into_inner()),
            "PS_mode_runtime":"only private original-adapter stdout seam; no public getter",
            "child_role":child.role(),
            "child_tool":child.tool(),
            "root_registry_cached_after_first":cached_after_first,
            "root_registry_cached_after_second":cached_after_second,
            "source_file_bytes":FILE_BYTES.len(),"source_file_sha256":source_sha}));
        let cached_registry = registry.for_cached_agent();
        let retirement = pool.begin_conversation_retirement(A)?;
        ensure!(pool.drain_conversation_retirement(&retirement).await?);
        drop((first, second, original_root, registration, registry, continued_registry));
        ensure!(!cached_registry.contains_session(&s).await,
            "removed Root kept default child session cache alive after physical settlement");
        Ok(())
    })).await
}
#[tokio::test]
async fn registered_workspace_default_reviewer_same_session_permission_observation()
-> Result<(), String> {
    const SELECTOR: &str = "state::workspace_concurrency_tests::default_child_permission_consumer_candidate::registered_workspace_default_reviewer_same_session_permission_observation";
    isolated_extension_scenario_with_env(
        SELECTOR,
        CHILD_ENVIRONMENT,
        Box::pin(async {
            Box::pin(default_child_probe(ChildProbe::Reviewer))
                .await
                .map_err(|error| format!("{error:#}"))
        }),
    )
    .await
}

#[tokio::test]
async fn registered_workspace_default_writer_denial_and_approval_keep_same_child_session()
-> Result<(), String> {
    const SELECTOR: &str = "state::workspace_concurrency_tests::default_child_permission_consumer_candidate::registered_workspace_default_writer_denial_and_approval_keep_same_child_session";
    isolated_extension_scenario_with_env(
        SELECTOR,
        CHILD_ENVIRONMENT,
        Box::pin(async {
            Box::pin(default_child_probe(ChildProbe::Writer))
                .await
                .map_err(|error| format!("{error:#}"))
        }),
    )
    .await
}
