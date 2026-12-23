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
mod tests;
