//! 根模型通过已注册普通控制工具操作原background execution；不建DAG或假claim。
use super::*;
use crate::agent_control::{
    AgentControlService, AgentListRequest, AgentListScope, AgentTarget, AgentWaitStatus,
};
use crate::tasks::task_runtime::agent_invocation_store::{
    AgentInvocationOutcome, AgentInvocationStatus, AgentInvocationStore,
};

const GUIDANCE: &str = "ORIGINAL_CONTROL_GUIDANCE";
const CHILD_RESULT: &str = "original-child-controlled-result";

struct ControlledOrdinaryChild {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    path: Mutex<Option<std::path::PathBuf>>,
    calls: AtomicUsize,
    guidance_seen: AtomicUsize,
    continued_history_seen: AtomicUsize,
}
impl LlmClient for ControlledOrdinaryChild {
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
        let count = self.calls.fetch_add(1, Ordering::SeqCst);
        if count == 0 {
            self.entered.notify_one();
            let release = self.release.clone();
            let path = self
                .path
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            return Box::pin(async move {
                let cancel = request.cancel_token.clone().ok_or_else(|| {
                    echo_agent::error::ReactError::Other(
                        "ordinary child lost original cancellation".into(),
                    )
                })?;
                tokio::select! {biased;
                    _=cancel.cancelled()=>Err(echo_agent::error::ReactError::Agent(Box::new(echo_agent::error::AgentError::Interrupted))),
                    _=release.notified()=>{
                        let path=path.ok_or_else(||echo_agent::error::ReactError::Other("original read target absent".into()))?;
                        scripted_call("read_file",json!({"path":path}),request).await
                    }
                }
            });
        }
        if request.messages.iter().any(|message| {
            message
                .content
                .as_text()
                .is_some_and(|text| text.contains(GUIDANCE))
        }) {
            self.guidance_seen.fetch_add(1, Ordering::SeqCst);
        }
        if count > 1
            && request.messages.iter().any(|message| {
                message
                    .content
                    .as_text()
                    .is_some_and(|text| text.contains(CHILD_RESULT))
            })
        {
            self.continued_history_seen.fetch_add(1, Ordering::SeqCst);
        }
        scripted_answer(CHILD_RESULT, request)
    }
    fn model_name(&self) -> &str {
        "ordinary-control-original-child"
    }
}
struct OrdinaryControlRoot {
    cancel: bool,
    calls: AtomicUsize,
    child: Arc<ControlledOrdinaryChild>,
    results: Mutex<Vec<(String, bool, String)>>,
}
impl OrdinaryControlRoot {
    fn observed(request: &ChatRequest, name: &str) -> Option<Value> {
        request
            .messages
            .iter()
            .rev()
            .find(|message| {
                message.role == echo_agent::llm::types::Role::Tool
                    && message.name.as_deref() == Some(name)
            })
            .and_then(|message| message.content.as_text())
            .and_then(|text| serde_json::from_str(&text).ok())
    }
    fn target(request: &ChatRequest) -> echo_agent::error::Result<Value> {
        Self::observed(request, "agent_list")
            .and_then(|value| {
                value
                    .get("entries")
                    .and_then(Value::as_array)
                    .and_then(|entries| entries.first())
                    .and_then(|entry| entry.get("target"))
                    .cloned()
            })
            .ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "agent_list did not expose the original ordinary invocation target".into(),
                )
            })
    }
}
impl LlmClient for OrdinaryControlRoot {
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
        *self
            .results
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = request
            .messages
            .iter()
            .filter(|message| message.role == echo_agent::llm::types::Role::Tool)
            .filter_map(|message| {
                Some((
                    message.name.clone()?,
                    !message.tool_result_is_error?,
                    message.content.as_text()?,
                ))
            })
            .collect();
        let step = self.calls.fetch_add(1, Ordering::SeqCst);
        let control = if self.cancel {
            "agent_interrupt"
        } else {
            "agent_message"
        };
        match step {
            0 => scripted_call(
                "tool_search",
                json!({"query":"agent_tool","limit":1}),
                request,
            ),
            1 => scripted_call(
                "agent_tool",
                json!({"agent_name":"summarizer","task":"Read the original test artifact and report the bounded result.","background":true}),
                request,
            ),
            2 => {
                let entered = self.child.entered.clone();
                Box::pin(async move {
                    entered.notified().await;
                    scripted_call(
                        "tool_search",
                        json!({"query":"agent_list","limit":1}),
                        request,
                    )
                    .await
                })
            }
            3 => scripted_call(
                "agent_list",
                json!({"scope":"agent_invocation","limit":8}),
                request,
            ),
            4 => scripted_call("tool_search", json!({"query":control,"limit":1}), request),
            5 => match Self::target(&request) {
                Ok(target) => scripted_call(
                    control,
                    if self.cancel {
                        json!({"target":target,"reason":"Cancel the original ordinary invocation","command_id":"ordinary-cancel-once"})
                    } else {
                        json!({"target":target,"text":GUIDANCE,"command_id":"ordinary-message-once"})
                    },
                    request,
                ),
                Err(error) => Box::pin(async { Err(error) }),
            },
            6 => {
                if !self.cancel {
                    self.child.release.notify_one();
                }
                scripted_call(
                    "tool_search",
                    json!({"query":"agent_wait","limit":1}),
                    request,
                )
            }
            7 => match Self::target(&request) {
                Ok(target) => {
                    let cursor = Self::observed(&request, "agent_list").and_then(|value| {
                        value
                            .get("entries")
                            .and_then(Value::as_array)
                            .and_then(|entries| entries.first())
                            .and_then(|entry| entry.get("cursor"))
                            .cloned()
                    });
                    scripted_call(
                        "agent_wait",
                        json!({"targets":[target],"after_cursor":cursor,"timeout_ms":30000}),
                        request,
                    )
                }
                Err(error) => Box::pin(async { Err(error) }),
            },
            8 if !self.cancel => match Self::target(&request).and_then(|target| {
                target
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| {
                        echo_agent::error::ReactError::Other("original session id missing".into())
                    })
            }) {
                Ok(session) => scripted_call(
                    "agent_tool",
                    json!({"agent_name":"summarizer","session_id":session,"task":"Continue this same child context and report the previous result.","background":false}),
                    request,
                ),
                Err(error) => Box::pin(async { Err(error) }),
            },
            _ => scripted_answer(
                "Original ordinary invocation controls finished with their actual outcome.",
                request,
            ),
        }
    }
    fn model_name(&self) -> &str {
        "ordinary-control-original-root"
    }
}

async fn ordinary_control_scenario(cancel: bool) -> anyhow::Result<()> {
    let child = Arc::new(ControlledOrdinaryChild {
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        path: Mutex::new(None),
        calls: AtomicUsize::new(0),
        guidance_seen: AtomicUsize::new(0),
        continued_history_seen: AtomicUsize::new(0),
    });
    let fixture = Fixture::new_with_child_client(Some(child.clone())).await?;
    let path = fixture.root.path().join("ordinary-control-read.txt");
    std::fs::write(&path, b"original ordinary-control read evidence\n")?;
    *child.path.lock().unwrap_or_else(|error| error.into_inner()) = Some(path);
    let root = Arc::new(OrdinaryControlRoot {
        cancel,
        calls: AtomicUsize::new(0),
        child: child.clone(),
        results: Mutex::new(Vec::new()),
    });
    fixture
        .agent
        .write({
            let root = root.clone();
            move |agent| agent.set_llm_client(root)
        })
        .await;
    let router = Arc::new(crate::agent_router::AgentRouter::with_database(
        fixture.root.path().join("router"),
        fixture.database.clone(),
    )?);
    let workspace = Arc::new(
        crate::workspace::registry::WorkspaceRegistry::with_base_dir(
            fixture.root.path().join("workspaces"),
        )?,
    );
    let conversations = Arc::new(SqliteConversationStore::from_database(
        fixture.database.clone(),
    )?);
    let service = Arc::new(
        AgentControlService::new(router, fixture.store.clone(), workspace)
            .with_conversation_store(conversations, "global".into()),
    );
    // 生产同一登记函数捕获原真实executor；不为测试种另一个control registry。
    crate::agent_control::register_agent_control_tools_on_agent(&fixture.agent, service.clone())
        .await;
    let turn = if cancel {
        "ordinary-control-cancel-turn"
    } else {
        "ordinary-control-message-turn"
    };
    let result = async {
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(30), fixture.drive(turn))
            .await
            .map_err(|_| {
                anyhow::anyhow!("ordinary background control scenario did not physically settle")
            })??;
        assert!(
            matches!(receipt.outcome, echo_agent::runtime::TurnOutcome::Completed),
            "{receipt:?}"
        );
        fixture.seen.require_success("agent_list")?;
        let list: Value =
            serde_json::from_str(&fixture.seen.require_success("agent_list")?.output)?;
        let target = list
            .get("entries")
            .and_then(Value::as_array)
            .and_then(|entries| entries.first())
            .and_then(|entry| entry.get("target"))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("complete ordinary target missing"))?;
        assert_eq!(
            target.get("type").and_then(Value::as_str),
            Some("agent_invocation")
        );
        assert!(target.get("task_id").is_none());
        assert!(target.get("plan_revision").is_none());
        let typed: AgentTarget = serde_json::from_value(target.clone())?;
        let (session, execution) = match typed {
            AgentTarget::AgentInvocation { target } => (target.session_id, target.execution_id),
            other => return Err(anyhow::anyhow!("wrong control route {other:?}")),
        };
        let calls = AgentInvocationStore::locate_session(
            fixture.store.clone(),
            &session,
            fixture.database.product_data_generation(),
        )?
        .ok_or_else(|| anyhow::anyhow!("original session current owner missing"))?;
        let current = calls
            .call(&execution)?
            .ok_or_else(|| anyhow::anyhow!("original call current record missing"))?;
        assert_eq!(current.invocation.status, AgentInvocationStatus::Settled);
        if cancel {
            fixture.seen.require_success("agent_interrupt")?;
            assert_eq!(
                current.invocation.outcome,
                Some(AgentInvocationOutcome::Cancelled)
            );
            assert_eq!(
                child.calls.load(Ordering::SeqCst),
                1,
                "cancel does not launch a replacement invocation"
            );
        } else {
            let message: Value =
                serde_json::from_str(&fixture.seen.require_success("agent_message")?.output)?;
            assert_eq!(
                message.get("phase").and_then(Value::as_str),
                Some("mailbox_accepted")
            );
            assert!(
                message.get("outcome").is_none_or(Value::is_null),
                "queue acceptance cannot claim child success"
            );
            assert_eq!(
                current.invocation.outcome,
                Some(AgentInvocationOutcome::Completed)
            );
            assert!(
                child.guidance_seen.load(Ordering::SeqCst) > 0,
                "message must enter the original child's next safe model boundary"
            );
            assert!(
                child.continued_history_seen.load(Ordering::SeqCst) > 0,
                "same session followup must retain original child context"
            );
            let page = calls.list_calls(Some(&session), None, 10)?;
            assert_eq!(page.items.len(), 2);
            assert!(page.items.iter().all(|call| call.invocation.status
                == AgentInvocationStatus::Settled
                && call.invocation.outcome == Some(AgentInvocationOutcome::Completed)));
        }
        let waited: crate::agent_control::AgentWaitResponse =
            serde_json::from_str(&fixture.seen.require_success("agent_wait")?.output)?;
        assert_eq!(waited.status, AgentWaitStatus::Changed);
        assert!(waited.events.iter().any(|event| event.kind == "terminal"));
        let parent = super::super::formal_run_id_for_turn(turn);
        assert_no_graph_schema(&fixture.database)?;
        assert!(
            serde_json::to_value(fixture.store.get_run(&parent)?)?
                .get("plan_id")
                .is_none(),
            "ordinary controls cannot fabricate a plan identity"
        );
        let ordinary = fixture.store.agent_invocation_page(&parent, None, 10)?;
        assert_eq!(ordinary.items.len(), if cancel { 1 } else { 2 });
        for call in ordinary.items {
            assert_eq!(
                call.invocation.parent_run_id, parent,
                "ordinary control must preserve its real source-parent link"
            );
            let wire = serde_json::to_value(call)?;
            for retired in ["task_id", "claim_id", "plan_revision", "subagent_run_id"] {
                assert!(
                    wire.get(retired).is_none(),
                    "ordinary control cannot fabricate {retired}"
                );
            }
        }
        // 直接只读API保同一SQL归属，并给出完整可重用target。
        let discovered = service
            .list(AgentListRequest {
                scope: AgentListScope::AgentInvocation,
                workspace_id: Some("global".into()),
                group_id: None,
                status: None,
                limit: 8,
            })
            .await?;
        assert!(!discovered.entries.is_empty());
        Ok::<_, anyhow::Error>(())
    }
    .await;
    child.release.notify_waiters();
    let closed = fixture.finish().await;
    result?;
    closed?;
    Ok(())
}
#[tokio::test]
async fn ordinary_background_message_wait_and_same_session_continuation_use_real_owner()
-> anyhow::Result<()> {
    ordinary_production_scenario(
        "tasks::task_runtime::task_tools::execution_scope_tests::ordinary_invocation_control_tests::ordinary_background_message_wait_and_same_session_continuation_use_real_owner", Box::pin(async {
    Box::pin(ordinary_control_scenario(false)).await

        }),
    ).await
}
#[tokio::test]
async fn ordinary_background_interrupt_cancels_original_without_replacement_or_fake_graph()
-> anyhow::Result<()> {
    ordinary_production_scenario(
        "tasks::task_runtime::task_tools::execution_scope_tests::ordinary_invocation_control_tests::ordinary_background_interrupt_cancels_original_without_replacement_or_fake_graph", Box::pin(async {
    Box::pin(ordinary_control_scenario(true)).await

        }),
    ).await
}
