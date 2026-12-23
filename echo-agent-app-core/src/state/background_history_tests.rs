//! 用当前应用的 SQLite owner、模型池和会话分页验证两个后台入口。
use super::AppState;
use echo_agent::agent::{AgentHandle, ReactAgentBuilder};
use echo_agent::memory::{PersistenceCallContext, StoreHistoryPageRequest};
use std::sync::Arc;

pub(crate) const PROMPT: &str = "本次任务的提问";
pub(crate) const ANSWER: &str = "本次任务的回答🙂";

// 未优化构建中，同一测试线程会承载完整 Host 初始化及驱动的 poll 栈。
pub(crate) fn run_test<F: std::future::Future<Output = anyhow::Result<()>> + 'static>(
    scenario: fn() -> F,
) -> anyhow::Result<()> {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(scenario())
        })?
        .join()
        .map_err(|_| anyhow::anyhow!("后台会话测试线程异常退出"))?
}

pub(crate) async fn fixture(
    root: &std::path::Path,
) -> anyhow::Result<(
    Arc<AppState>,
    Arc<crate::runtime::ApplicationLifecycleRetention>,
)> {
    let base = root.join("sqlite-runtime");
    let conversations = crate::infra::create_conversation_store_in(&base)?;
    let runtime = crate::infra::create_runtime_state_store_in(&base)?;
    let llm = Arc::new(echo_agent::testing::MockLlmClient::new().with_responses([ANSWER; 4]));
    let primary = AgentHandle::new(
        ReactAgentBuilder::new()
            .model("test-model")
            .llm_client(llm.clone())
            .conversation_store(conversations.clone())
            .state_store(runtime.clone())
            .build()?,
    );
    let pool = Arc::new(
        crate::agent_pool::AgentPool::new_for_test(primary.clone(), None, None, 4, false).await,
    );
    pool.set_llm_client_override_for_test(llm).await;
    let mut state = AppState::from_shared(
        primary,
        None,
        Arc::new(crate::hitl::HitlDispatcher::new()),
        Some(conversations),
        Some(runtime),
        Default::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            root.join("mcp.json"),
            Default::default(),
        )),
        crate::product_data_io::ProductDataIoService::new(),
    )?;
    state.workspace.global_execution_root = root.to_path_buf();
    let owner = crate::runtime::ApplicationLifecycleRetention::resource_scope_for_test();
    state
        .tasks
        .runtime
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing runtime"))?
        .bind_lifecycle_retention(&owner);
    state.workspace.runtimes.bind_lifecycle_retention(&owner);
    state
        .session
        .foreground_turns
        .bind_lifecycle_retention(&owner);
    pool.bind_lifecycle_retention(&owner);
    state.set_pool(pool);
    Ok((Arc::new(state), owner))
}

pub(crate) async fn assert_dialogue(state: &AppState, conversation: &str) -> anyhow::Result<()> {
    let runtime = state.workspace_access().current_control_runtime().await?;
    let store = super::sqlite::conversation_store(runtime.business_database())?;
    let page = store
        .get_dialogue_history_page(
            PersistenceCallContext::with_timeout(std::time::Duration::from_secs(5))?,
            StoreHistoryPageRequest {
                conversation_id: conversation.into(),
                snapshot: None,
                before: None,
                limit: 10,
                byte_budget: 64 * 1024,
            },
            false,
        )
        .await?;
    let rows = page
        .messages
        .iter()
        .map(|row| (row.role.as_str(), row.content.as_deref()))
        .collect::<Vec<_>>();
    assert_eq!(rows, [("user", Some(PROMPT)), ("assistant", Some(ANSWER))]);
    assert_eq!(
        page.message_info
            .values()
            .filter(|info| info.confirmed_answer.is_some())
            .count(),
        1
    );
    Ok(())
}
