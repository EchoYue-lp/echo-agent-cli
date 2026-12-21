//! 将轻量Run控制和普通Todo接到原Agent与业务owner；不注册应用图。
use std::sync::Arc;

use crate::agent_handle::AgentHandle;
use crate::tasks::task_runtime::store::TaskRuntimeStore;
use crate::tasks::task_runtime::task_tools::{CancelRunTool, CheckRunStatusTool};
use crate::tasks::task_runtime::work_arrangement::{WorkTodoListTool, WorkTodoUpdateTool};

/// 生产启动、GUI/IM/cron与受控测试共用这一装配。工具执行仍需本次
/// typed scope校验原owner；注册不捕获一个前台sink或GUI焦点。
pub async fn register_run_tools_on_agent(agent_handle: &AgentHandle, store: Arc<TaskRuntimeStore>) {
    let admission = super::executor::process_subagent_admission();
    agent_handle
        .write_async(|agent| {
            Box::pin(async move {
                agent.set_subagent_admission(admission).await;
            })
        })
        .await;
    agent_handle
        .write(|agent| {
            crate::infra::remove_application_retired_tools(agent);
            // 按这个真实 ToolManager 的已注册项判断：同一个目录只装一次。
            // workspace primary 的 factory 创建时已装好这四项，pool 的第二次
            // 调用只复用既有注册，不重复 add_tool，也不改写原 store 绑定。
            let existing = agent.tool_names();
            let missing = |name: &str| !existing.iter().any(|current| current.as_str() == name);
            if missing("todo_update") {
                agent.add_tool(Box::new(WorkTodoUpdateTool::new(store.clone())));
            }
            if missing("todo_list") {
                agent.add_tool(Box::new(WorkTodoListTool::new(store.clone())));
            }
            if missing("check_run_status") {
                agent.add_tool(Box::new(CheckRunStatusTool));
            }
            if missing("cancel_run") {
                agent.add_tool(Box::new(CancelRunTool));
            }
            crate::subagent_prompt::refresh_primary_system_prompt(
                agent,
                &crate::tool_exposure::disabled_tools(),
            );
        })
        .await;

    // 普通Subagent生命周期继续由Framework原executor hooks发布。
    // 已退役的节点事件桥不参与轻量Run装配。
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn registration_removes_framework_graph_defaults_and_keeps_run_work_tools()
    -> std::result::Result<(), String> {
        // 独立Framework消费者仍取得公开内存图；只有Echo装配移除默认值。
        let agent = echo_agent::agent::ReactAgentBuilder::new()
            .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
            .system_prompt("ordinary work and run control")
            .build()
            .map_err(|error| error.to_string())?;
        let handle = AgentHandle::new(agent);
        let before = handle.read(|agent| agent.tool_names()).await;
        for expected in ["task_create", "task_update", "task_list"] {
            assert!(before.iter().any(|name| name == expected));
        }
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        register_run_tools_on_agent(&handle, store).await;
        let after = handle.read(|agent| agent.tool_names()).await;
        for retired in [
            "task_create",
            "task_update",
            "task_list",
            "task_execute",
            "create_complex_task",
            "goal_check",
            "goal_complete",
        ] {
            assert!(
                !after.iter().any(|name| name == retired),
                "Echo retained graph tool {retired}"
            );
        }
        for expected in ["todo_update", "todo_list", "check_run_status", "cancel_run"] {
            assert!(after.iter().any(|name| name == expected));
        }
        let weak_agent = Arc::downgrade(handle.inner());
        drop(handle);
        assert!(
            weak_agent.upgrade().is_none(),
            "run tools retained their owning Agent"
        );
        Ok(())
    }

    #[tokio::test]
    async fn registration_removes_builtin_web_search_and_keeps_web_fetch()
    -> std::result::Result<(), String> {
        // 延迟装配同样裁剪内置 web_search，避免其它组合在首轮后重新获得搜索能力。
        let agent = echo_agent::agent::ReactAgentBuilder::new()
            .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
            .system_prompt("ordinary work and web access")
            .enable_tools()
            .build()
            .map_err(|error| error.to_string())?;
        let handle = AgentHandle::new(agent);
        let before = handle.read(|agent| agent.tool_names()).await;
        assert!(before.iter().any(|name| name == "web_search"));
        assert!(before.iter().any(|name| name == "web_fetch"));
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        register_run_tools_on_agent(&handle, store).await;
        let after = handle.read(|agent| agent.tool_names()).await;
        assert!(!after.iter().any(|name| name == "web_search"));
        assert!(after.iter().any(|name| name == "web_fetch"));
        let prompt = handle.read(|agent| agent.current_system_prompt()).await;
        assert!(prompt.contains("## Web Access"));
        assert!(!prompt.contains("web_search"));
        Ok(())
    }

    #[tokio::test]
    async fn repeated_registration_reuses_existing_work_tools_without_duplicates()
    -> std::result::Result<(), String> {
        let agent = echo_agent::agent::ReactAgentBuilder::new()
            .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
            .system_prompt("idempotent run tool assembly")
            .enable_tools()
            .build()
            .map_err(|error| error.to_string())?;
        let handle = AgentHandle::new(agent);
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        register_run_tools_on_agent(&handle, store.clone()).await;
        let first = handle.read(|agent| agent.tool_names()).await;
        register_run_tools_on_agent(&handle, store).await;
        let second = handle.read(|agent| agent.tool_names()).await;
        assert_eq!(first.len(), second.len());
        for name in ["todo_update", "todo_list", "check_run_status", "cancel_run"] {
            assert_eq!(
                second
                    .iter()
                    .filter(|current| current.as_str() == name)
                    .count(),
                1,
                "repeated registration duplicated {name}"
            );
        }
        Ok(())
    }
}
