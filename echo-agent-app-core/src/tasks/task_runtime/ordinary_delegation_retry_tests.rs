//! 同一次普通委派的真实重试：使用原工厂、原调用scope和SQLite owner。
//! 只替换受控模型传输与公开重试hook，不手造registration或业务当前行。
use super::*;
use crate::tasks::task_runtime::agent_invocation_store::{
    AgentInvocationOutcome, AgentInvocationStatus, AgentInvocationStore,
};
use echo_agent::agent::Agent;
use echo_agent::subagent::{
    AgentDispatchTool, ParentContextFactory, SubagentExecutor, SubagentExecutorConfig,
    SubagentHookContext, SubagentHookRegistry, SubagentHooks, SubagentResult,
    SubagentRetryDecision, SubagentStatus,
};

const ORIGINAL_FAILURE: &str = "ordinary-retry-original-provider-failure";
const ACTUAL_SUCCESS: &str = "ordinary-retry-completed-once";

#[derive(Default)]
struct RetryChildModel {
    model_calls: AtomicUsize,
    successful_responses: AtomicUsize,
}
impl LlmClient for RetryChildModel {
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
        if self.model_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            // 非LLM可重试错误：必须到达原Subagent失败hook，不能由provider
            // 内部重试抢先消耗第二响应而绕过本次AppScope再次准入。
            return Box::pin(async {
                Err(echo_agent::error::AgentError::PermissionDenied(ORIGINAL_FAILURE.into()).into())
            });
        }
        self.successful_responses.fetch_add(1, Ordering::SeqCst);
        scripted_answer(ACTUAL_SUCCESS, request)
    }
    fn model_name(&self) -> &str {
        "ordinary-retry-controlled-child"
    }
}

struct RetryRootModel {
    calls: AtomicUsize,
}
impl LlmClient for RetryRootModel {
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
                json!({
                    "agent_name":"summarizer", "task":"Report the controlled result after the original supervised retry.",
                    "background":false,
                }),
                request,
            ),
            _ => scripted_answer(
                "The original bounded Agent call settled after its supervised retry.",
                request,
            ),
        }
    }
    fn model_name(&self) -> &str {
        "ordinary-retry-controlled-coordinator"
    }
}

/// 观察当前调用真实的SQL状态；不改变state/revision，也不从事件重建。
fn call_snapshot(database: &SqliteDatabase) -> Value {
    let observed = database.read_blocking(None, |connection| {
        let mut statement=connection.prepare(
            "SELECT record_id,status,position FROM echo_product_task_record WHERE record_kind='agent_invocation' ORDER BY record_id LIMIT 2",
        ).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        let values=statement.query_map([],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Vec<u8>>(2)?)))
            .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?
            .collect::<std::result::Result<Vec<_>,_>>()
            .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        let mut rows=Vec::new();
        for (execution,status,position) in values {
            rows.push(json!({"execution":execution,"status":status,"revision":echo_agent::sqlite::decode_sequence(&position)?}));
        }
        Ok(Value::Array(rows))
    });
    match observed {
        Ok(value) => value,
        Err(error) => json!({"observation_error":error.to_string()}),
    }
}

struct RetryOnceHooks {
    database: SqliteDatabase,
    before: Mutex<Vec<Value>>,
    failures: Mutex<Vec<Value>>,
    completed: Mutex<Vec<Value>>,
}
#[async_trait::async_trait]
impl SubagentHooks for RetryOnceHooks {
    async fn before_dispatch(&self, context: &SubagentHookContext) {
        self.before
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(json!({"attempt":context.attempt,"state":call_snapshot(&self.database)}));
    }
    async fn on_failure(
        &self,
        context: &SubagentHookContext,
        error: &str,
    ) -> SubagentRetryDecision {
        self.failures.lock().unwrap_or_else(|error|error.into_inner())
            .push(json!({"attempt":context.attempt,"error":error,"state":call_snapshot(&self.database)}));
        if context.attempt == 1 && error.contains(ORIGINAL_FAILURE) {
            SubagentRetryDecision::Retry { delay_secs: 0 }
        } else {
            SubagentRetryDecision::Fail
        }
    }
    async fn after_dispatch(&self, context: &SubagentHookContext, result: &SubagentResult) {
        self.completed.lock().unwrap_or_else(|error|error.into_inner())
            .push(json!({"attempt":context.attempt,"outcome":result.outcome,"state":call_snapshot(&self.database)}));
    }
}

#[tokio::test]
async fn public_ordinary_delegation_retry_reuses_admitted_scope_and_settles_once()
-> anyhow::Result<()> {
    ordinary_production_scenario(
        "tasks::task_runtime::task_tools::execution_scope_tests::ordinary_delegation_retry_tests::public_ordinary_delegation_retry_reuses_admitted_scope_and_settles_once", Box::pin(async {
    let child = Arc::new(RetryChildModel::default());
    let fixture = Fixture::new_with_child_client(Some(child.clone())).await?;
    let hooks = Arc::new(RetryOnceHooks {
        database: fixture.database.clone(),
        before: Mutex::new(Vec::new()),
        failures: Mutex::new(Vec::new()),
        completed: Mutex::new(Vec::new()),
    });
    let mut registry_hooks = SubagentHookRegistry::new();
    registry_hooks.register(hooks.clone());
    let (registry, parent, parent_context, timeout, unified_registry) = fixture
        .agent
        .read(|agent| {
            (
                agent.subagent_registry().clone(),
                agent.name().to_string(),
                Arc::new(ParentContextFactory {
                    tool_manager: agent.tool_manager().clone(),
                    context: agent.context().clone(),
                    store: agent.store().cloned(),
                }),
                agent.config().get_subagent_timeout_secs(),
                Arc::downgrade(agent.hook_registry()),
            )
        })
        .await;
    let mut events = registry.event_bus().subscribe();
    let unified: echo_agent::skills::hooks::UnifiedHookExecutorFn = Arc::new(move |context| {
        let registry = unified_registry.upgrade();
        Box::pin(async move {
            let Some(registry) = registry else {
                return echo_agent::skills::hooks::HookResult::deny(
                    "original hook owner retired".into(),
                );
            };
            let hooks = registry.read().await.clone();
            hooks.run_lifecycle_hooks(&context).await
        })
    });
    let executor = Arc::new(SubagentExecutor::with_hooks(
        registry,
        SubagentExecutorConfig {
            default_timeout_secs: timeout,
            unified_hook_executor: Some(unified),
            prompt_compiler: Arc::new(crate::subagent_prompt::EkoSubagentPromptCompiler),
            shared_admission: Some(
                crate::tasks::task_runtime::executor::process_subagent_admission(),
            ),
            ..Default::default()
        },
        registry_hooks,
    ));
    let original_tool = AgentDispatchTool::new(executor, parent, fixture.foreground_cancel.clone())
        .with_parent_context(parent_context);
    let root_model = Arc::new(RetryRootModel {
        calls: AtomicUsize::new(0),
    });
    fixture
        .agent
        .write({
            let root_model = root_model.clone();
            move |agent| {
                agent.replace_tool(Box::new(original_tool));
                agent.set_llm_client(root_model);
            }
        })
        .await;
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        fixture.drive("ordinary-retry-turn"),
    )
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let result=async {
        let receipt=outcome?;
        assert!(matches!(receipt.outcome,echo_agent::runtime::TurnOutcome::Completed),"{receipt:?}");
        let tool=fixture.seen.require_success("agent_tool")?;
        let value:Value=serde_json::from_str(&tool.output)?;
        assert_eq!(value.get("status").and_then(Value::as_str),Some("completed"),"{value}");
        let session=value.get("session_id").and_then(Value::as_str).ok_or_else(||anyhow::anyhow!("original child session missing"))?;
        let execution=value.get("execution_id").and_then(Value::as_str).ok_or_else(||anyhow::anyhow!("original child execution missing"))?;
        let calls=AgentInvocationStore::locate_session(fixture.store.clone(),session,fixture.database.product_data_generation())?
            .ok_or_else(||anyhow::anyhow!("admitted child session was not persisted"))?;
        let current=calls.call(execution)?.ok_or_else(||anyhow::anyhow!("the original call is missing"))?;
        assert_eq!(current.invocation.status,AgentInvocationStatus::Settled);
        assert_eq!(current.invocation.outcome,Some(AgentInvocationOutcome::Completed));
        assert_eq!(current.revision,3,"a repeated admit/agent_ready must not regress or double-advance the original Accepted/Running/Settled facts");
        assert_eq!(current.invocation.session_id,session);
        assert_eq!(current.invocation.execution_id,execution);
        assert_eq!(current.owner.database_id,fixture.database.database_id());
        assert_eq!(current.owner.product_data_generation,fixture.database.product_data_generation());
        assert_eq!(current.owner.scope_generation,fixture.database.product_data_generation());
        assert_eq!(current.owner.scope_id,"global");
        let parent=fixture.store.get_run(&current.invocation.parent_run_id)?
            .ok_or_else(||anyhow::anyhow!("the call lost its actual parent Run"))?;
        assert_eq!(parent.conversation_id,"scope-conversation");
        assert_eq!(parent.root_message_id,"ordinary-retry-turn");
        assert_eq!(current.owner.owner_run_id,parent.run_id);
        assert_eq!(current.owner.owner_conversation_id,parent.conversation_id);
        let source=current.invocation.result.as_ref().ok_or_else(||anyhow::anyhow!("the settled result has no original source"))?;
        assert_eq!(source.source_execution_id,execution);
        let actual_result=calls.result(execution)?.ok_or_else(||anyhow::anyhow!("the result reference did not resolve"))?;
        assert_eq!(actual_result.get("status").and_then(Value::as_str),Some("completed"));
        assert!(actual_result.get("summary").and_then(Value::as_str).is_some_and(|text|text.contains(ACTUAL_SUCCESS)));
        assert_eq!(calls.list_calls(Some(session),None,10)?.items.len(),1);
        assert_eq!(child.model_calls.load(Ordering::SeqCst),2,"the first real failed model and one successful retry must both execute");
        assert_eq!(child.successful_responses.load(Ordering::SeqCst),1,"the successful response effect is produced once");
        assert_eq!(root_model.calls.load(Ordering::SeqCst),3,"one root model call performs one ordinary Agent tool invocation");
        let before=hooks.before.lock().unwrap_or_else(|error|error.into_inner()).clone();
        let failures=hooks.failures.lock().unwrap_or_else(|error|error.into_inner()).clone();
        let completed=hooks.completed.lock().unwrap_or_else(|error|error.into_inner()).clone();
        assert_eq!(before.len(),2,"retry must re-enter the original dispatch/hook path");
        for observation in &before {
            assert_eq!(observation.pointer("/state/0/execution").and_then(Value::as_str),Some(execution),
                "retry must observe its original call identity: {observation}");
        }
        assert_eq!(before.first().and_then(|value|value.pointer("/state/0/status")).and_then(Value::as_str),Some("accepted"));
        assert_eq!(before.get(1).and_then(|value|value.pointer("/state/0/status")).and_then(Value::as_str),Some("running"),"retry admission must not regress the already-started call");
        assert_eq!(failures.len(),1);
        assert_eq!(failures.first().and_then(|value|value.get("attempt")).and_then(Value::as_u64),Some(1));
        assert!(failures.first().and_then(|value|value.get("error")).and_then(Value::as_str).is_some_and(|error|error.contains(ORIGINAL_FAILURE)),"the original failure remains observable: {failures:?}");
        assert_eq!(failures.first().and_then(|value|value.pointer("/state/0/status")).and_then(Value::as_str),Some("running"));
        assert_eq!(completed.len(),1);
        assert_eq!(completed.first().and_then(|value|value.get("attempt")).and_then(Value::as_u64),Some(2));
        // This hook still runs inside the original live execution scope. The
        // host commits its one settlement after hooks, before terminal delivery
        // and return; it must not publish a settled row while hooks can run.
        assert_eq!(completed.first().and_then(|value|value.pointer("/state/0/revision")).and_then(Value::as_u64),Some(2));
        assert_eq!(completed.first().and_then(|value|value.pointer("/state/0/status")).and_then(Value::as_str),Some("running"));
        assert_eq!(current.revision,3,"the original host commits settlement after its live hook");
        assert_eq!(current.invocation.status,AgentInvocationStatus::Settled);
        let counts=ordinary_current_counts(&fixture.database,&fixture.store,&parent.run_id)?;
        assert_eq!(counts,json!({"plans":0,"attempts":0,"todos":0,"sessions":1,"calls":1,"unsettled_calls":0}));
        let mut started=Vec::new();let mut terminal=Vec::new();
        loop {
            match events.try_recv() {
                Ok(event)=>match event.as_ref() {
                    echo_agent::subagent::SubagentEvent::DispatchStarted {execution_id,..}=>started.push(execution_id.clone()),
                    echo_agent::subagent::SubagentEvent::DispatchCompleted {execution_id,outcome,..}=>terminal.push((execution_id.clone(),outcome.status)),
                    echo_agent::subagent::SubagentEvent::DispatchFailed {error,..}=>anyhow::bail!("recovered retry emitted a failed dispatch terminal: {error}"),
                    _=>{},
                },
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)=>break,
                Err(error)=>anyhow::bail!("original dispatch observation was incomplete: {error}"),
            }
        }
        assert_eq!(started,vec![Some(execution.to_string())],"a retry must not create a second logical producer identity");
        assert_eq!(terminal,vec![(Some(execution.to_string()),SubagentStatus::Completed)],"only the original call settles once");
        Ok::<_,anyhow::Error>(())
    }.await;
    let closed = fixture.finish().await;
    result?;
    closed?;
    Ok(())

        }),
    ).await
}
