use agent_client_protocol::schema::v1 as v;
use anyhow::{Context, Result, ensure};
use echo_agent::{
    acp::AcpHostOptions,
    llm::{LlmApiProtocol, LlmConfig, ModelInputModality},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub state_root: PathBuf,
    pub workspaces: Vec<PathBuf>,
    #[serde(default)]
    pub allow_additional_directories: bool,
    pub profile: String,
    pub provider: String,
    pub endpoint: String,
    pub protocol: LlmApiProtocol,
    pub models: Vec<String>,
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub require_authentication: bool,
    #[serde(default)]
    pub allow_edits: bool,
    #[serde(default)]
    pub allow_shell: bool,
    #[serde(default)]
    pub images: bool,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub mcp_allowlist: Vec<v::McpServer>,
    pub system_prompt: Option<String>,
}

impl Config {
    pub fn read(file: &Path) -> Result<Self> {
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= 1024 * 1024,
            "invalid config file size"
        );
        let config: Self = serde_json::from_reader(std::fs::File::open(file)?).map_err(|e| {
            anyhow::anyhow!("invalid config at line {} column {}", e.line(), e.column())
        })?;
        ensure!(
            !config.profile.trim().is_empty() && !config.provider.trim().is_empty(),
            "profile and provider must be explicit"
        );
        ensure!(
            !config.allow_shell || config.allow_edits,
            "shell access requires explicit edit permission"
        );
        ensure!(
            config
                .system_prompt
                .as_ref()
                .is_none_or(|s| !s.trim().is_empty()),
            "empty system prompt"
        );
        if let Some(name) = &config.api_key_env {
            ensure!(
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "invalid credential reference"
            );
        } else {
            ensure!(
                !config.require_authentication,
                "require_authentication requires api_key_env"
            );
        }
        let file = file.canonicalize()?;
        for work in &config.workspaces {
            ensure!(
                !file.starts_with(work.canonicalize()?),
                "config must be stored outside workspaces"
            );
        }
        Ok(config)
    }

    pub fn options(&self) -> Result<AcpHostOptions> {
        let identity = serde_json::to_vec(&(
            &self.profile,
            &self.provider,
            &self.protocol,
            &self.endpoint,
            &self.api_key_env,
            &self.system_prompt,
        ))?;
        let namespace = format!("{:x}", Sha256::digest(identity));
        for model in &self.models {
            self.llm(model, String::new())
                .context("invalid model or endpoint")?;
        }
        Ok(AcpHostOptions {
            state_root: self.state_root.clone(),
            roots: self.workspaces.clone(),
            namespace,
            models: self.models.clone(),
            read_only: !self.allow_edits,
            prompt: v::PromptCapabilities::new()
                .image(self.images)
                .audio(self.audio)
                .embedded_context(true),
            mcp: v::McpCapabilities::new()
                .http(
                    self.mcp_allowlist
                        .iter()
                        .any(|s| matches!(s, v::McpServer::Http(_))),
                )
                .sse(
                    self.mcp_allowlist
                        .iter()
                        .any(|s| matches!(s, v::McpServer::Sse(_))),
                ),
            additional_directories: self.allow_additional_directories,
        })
    }
    pub fn validate_credentials(&self) -> Result<String> {
        match &self.api_key_env {
            Some(k) => std::env::var(k)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .context("configured credential is unavailable"),
            None => Ok(String::new()),
        }
    }
    pub fn llm(&self, model: &str, key: String) -> echo_agent::error::Result<LlmConfig> {
        let mut inputs = vec![ModelInputModality::Text];
        if self.images {
            inputs.push(ModelInputModality::Image);
        }
        if self.audio {
            inputs.push(ModelInputModality::Audio);
        }
        Ok(LlmConfig::for_provider(
            self.provider.clone(),
            &self.endpoint,
            key,
            model,
            self.protocol,
        )?
        .with_input_modalities(inputs))
    }
}
