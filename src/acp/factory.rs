//! 新进程内独立的 ACP 产品策略，永不复用桌面 GUI 的全局配置和历史。
use super::config::Config;
use agent_client_protocol::{Client, ConnectionTo, schema::v1 as v};
use echo_agent::{
    acp::{AcpHostFactory, AcpPermissionProvider, AcpSessionContext, AcpSessionSettings},
    agent::{Agent, AgentConfig, ReactAgent},
    error::{ReactError, Result},
    mcp::{McpServerConfig, TransportConfig},
    tools::files::{
        files::{ListDirTool, ReadFileTool, UpdateFileTool, WriteFileTool},
        glob::GlobTool,
        grep::GrepTool,
    },
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

fn denied(s: &str) -> ReactError {
    ReactError::Other(s.into())
}

fn headers(values: &[v::HttpHeader]) -> Result<HashMap<String, String>> {
    let mut result = HashMap::new();
    for header in values {
        if result
            .insert(header.name.to_ascii_lowercase(), header.value.clone())
            .is_some()
        {
            return Err(denied("duplicate MCP header"));
        }
    }
    Ok(result)
}

impl Config {
    fn servers(&self, context: &AcpSessionContext) -> Result<Vec<McpServerConfig>> {
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for server in &context.mcp_servers {
            if !self.mcp_allowlist.contains(server) {
                return Err(denied("MCP server is not explicitly allowed"));
            }
            let (name, transport) = match server {
                v::McpServer::Stdio(s) if s.command.is_absolute() => (
                    &s.name,
                    TransportConfig::Stdio {
                        command: s
                            .command
                            .to_str()
                            .ok_or_else(|| denied("invalid MCP command"))?
                            .into(),
                        args: s.args.clone(),
                        env: s
                            .env
                            .iter()
                            .map(|e| (e.name.clone(), e.value.clone()))
                            .collect(),
                        cwd: Some(context.cwd.clone()),
                    },
                ),
                v::McpServer::Http(s) => (
                    &s.name,
                    TransportConfig::Http {
                        base_url: s.url.clone(),
                        headers: headers(&s.headers)?,
                    },
                ),
                v::McpServer::Sse(s) => (
                    &s.name,
                    TransportConfig::Sse {
                        base_url: s.url.clone(),
                        headers: headers(&s.headers)?,
                    },
                ),
                _ => return Err(denied("invalid MCP transport or command")),
            };
            if name.trim().is_empty() || !seen.insert(name.clone()) {
                return Err(denied("duplicate or empty MCP name"));
            }
            result.push(McpServerConfig {
                name: name.clone(),
                transport,
            });
        }
        Ok(result)
    }
}

#[async_trait::async_trait]
impl AcpHostFactory for Config {
    fn authentication(&self) -> Option<v::AuthMethodAgent> {
        self.require_authentication
            .then(|| v::AuthMethodAgent::new("environment", "使用执行机已配置的模型凭据"))
    }
    async fn authenticate(&self) -> Result<()> {
        self.validate_credentials()
            .map(|_| ())
            .map_err(|_| denied("model credential unavailable"))
    }
    async fn create(
        &self,
        c: &AcpSessionContext,
        s: &AcpSessionSettings,
        client: ConnectionTo<Client>,
    ) -> Result<ReactAgent> {
        let servers = self.servers(c)?;
        let key = self
            .validate_credentials()
            .map_err(|_| denied("model credential unavailable"))?;
        let model = self.llm(&s.model, key)?;
        let api = Arc::from(model.build_client()?);
        let instructions = self.system_prompt.as_deref().unwrap_or(
            "You are Echo. Work within the selected workspace. Report changes and verification accurately."
        );
        let config = AgentConfig::minimal(&s.model, instructions)
            .session_id(&c.session_id.0)
            .conversation_id(&c.session_id.0)
            .auto_project_rules(false)
            .working_dir(Some(c.cwd.clone()))
            .enable_human_in_loop(
                c.client_capabilities
                    .elicitation
                    .as_ref()
                    .is_some_and(|e| e.form.is_some()),
            )
            .max_iterations(48);
        let mut agent = ReactAgent::new_with_configured_llm_client(config, api, model)?;
        // 不把完整桌面工具包和宿主机权限交给远程请求。
        if !c.additional_directories.is_empty() {
            agent.add_tool(Box::new(super::directories::ReferenceDirectories(
                c.additional_directories.clone(),
            )));
        }
        agent.add_tool(Box::new(ReadFileTool::with_base_dir(&c.cwd)));
        agent.add_tool(Box::new(ListDirTool::with_base_dir(&c.cwd)));
        agent.add_tool(Box::new(GlobTool::with_base_dir(&c.cwd)));
        agent.add_tool(Box::new(GrepTool::with_base_dir(&c.cwd)));
        if self.allow_edits {
            agent.add_tool(Box::new(WriteFileTool::with_base_dir(&c.cwd)));
            agent.add_tool(Box::new(UpdateFileTool::with_base_dir(&c.cwd)));
        }
        if self.allow_shell {
            agent.add_tool(Box::new(echo_agent::tools::shell::ShellTool::new()));
        }
        agent.set_human_loop_provider(Arc::new(AcpPermissionProvider::for_session(c, client)));
        agent.build_permission_service();
        agent.set_permission_mode(s.permission_mode());
        for server in servers {
            if agent.connect_mcp_from_config(server).await.is_err() {
                agent.close().await?;
                return Err(denied("MCP startup failed"));
            }
        }
        let size = serde_json::to_vec(&agent.tool_definitions())?.len();
        if size > 16_000 {
            agent.close().await?;
            return Err(denied("ACP initial tool definitions exceed 16000 bytes"));
        }
        Ok(agent)
    }
}
