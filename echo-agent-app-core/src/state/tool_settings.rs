//! 用户工具开关和已加载执行池的同步。开关决策仍由共享 ToolControlService 执行。

use super::*;

pub struct ToolSettings<'a> {
    tool_control: &'a Arc<crate::tool_control::ToolControlService>,
    connection: &'a ConnectionState,
    workspace: &'a WorkspaceState,
}
impl<'a> ToolSettings<'a> {
    pub(super) fn new(state: &'a AppState) -> Self {
        Self {
            tool_control: &state.tool_control,
            connection: &state.connection,
            workspace: &state.workspace,
        }
    }

    /// 获取工具列表信息
    pub async fn get_tool_infos(
        &self,
        handle: &AgentHandle,
    ) -> std::result::Result<Vec<crate::types::ToolInfo>, crate::tool_control::ToolControlError>
    {
        let policy_disabled = self.tool_control.snapshot()?.disabled_tools;
        let (definitions, mut disabled, sources) = handle
            .read(|agent| {
                let runtime = echo_agent::agent::AgentRunSnapshot::from_agent(agent);
                (
                    agent.tool_definitions(),
                    runtime.tools.disabled_tools.clone(),
                    crate::tool_control::mcp_tool_sources(agent),
                )
            })
            .await;
        disabled.extend(policy_disabled.iter().cloned());

        Ok(definitions
            .into_iter()
            .map(|def| crate::types::ToolInfo {
                enabled: !disabled.contains(&def.function.name),
                policy_enabled: !policy_disabled.contains(&def.function.name),
                required_reason: crate::tool_control::required_tool_reason(&def.function.name)
                    .map(str::to_string),
                category: crate::tool_control::tool_category(&def.function.name),
                source: sources
                    .get(&def.function.name)
                    .cloned()
                    .unwrap_or(crate::types::ToolSource::Unknown),
                name: def.function.name,
                description: def.function.description,
                parameters: def.function.parameters,
            })
            .collect())
    }

    /// Apply one direct-user tool visibility choice to every current pool.
    /// This intentionally does not consult automated-agent permission mode.
    pub async fn set_tool_enabled(
        &self,
        handle: &AgentHandle,
        name: &str,
        enabled: bool,
    ) -> std::result::Result<
        crate::tool_control::ToolControlReceipt,
        crate::tool_control::ToolControlError,
    > {
        let name = name.trim();
        let exists = handle
            .read(|agent| agent.tool_names().iter().any(|tool| tool == name))
            .await;
        if !exists {
            return Err(crate::tool_control::ToolControlError::NotRegistered {
                name: name.to_string(),
            });
        }

        crate::tool_control::validate_tool_choice(name, enabled)?;
        let mutation = self.tool_control.set_enabled(name, enabled)?;
        match self.connection.pool.as_ref() {
            Some(pool) => pool.publish_tool_control_generation().await?,
            None => {
                let disabled = self.tool_control.snapshot()?.disabled_option();
                self.connection
                    .primary_agent()
                    .write(|agent| {
                        agent.set_disabled_tools(disabled.clone());
                        crate::subagent_prompt::refresh_primary_system_prompt(
                            agent,
                            &disabled.unwrap_or_default(),
                        );
                    })
                    .await;
            }
        }
        for (_, runtime) in self.workspace.runtimes.loaded_execution_runtimes().await {
            runtime.pool().publish_tool_control_generation().await?;
        }
        let effective_enabled = self
            .get_tool_infos(handle)
            .await?
            .into_iter()
            .find(|tool| tool.name == name)
            .map(|tool| tool.enabled)
            .ok_or_else(|| crate::tool_control::ToolControlError::NotRegistered {
                name: name.to_string(),
            })?;
        Ok(crate::tool_control::ToolControlReceipt {
            success: true,
            name: mutation.name,
            policy_enabled: mutation.policy_enabled,
            effective_enabled,
            changed: mutation.changed,
            revision: mutation.revision,
        })
    }
}
