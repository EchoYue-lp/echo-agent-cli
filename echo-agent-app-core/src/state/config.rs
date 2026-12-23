// 应用状态管理
//
// 支持两种运行模式的状态共享：
// - 单模式（Web 或 CLI）：独立的 Agent 实例
// - 双模式（Web + CLI）：共享的 Agent 实例

use chrono::{DateTime, Utc};
use echo_agent::agent::CancellationToken;
use echo_agent::memory::{Conversation, ConversationStore, NewConversation};
use echo_agent::prelude::*;
use echo_agent::state::RuntimeStateStore;
use futures::future::{BoxFuture, FutureExt, Shared};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

pub use crate::hitl::HitlDispatcher;
use tokio::sync::{Mutex, RwLock};

use crate::agent_handle::AgentHandle;
use crate::workspace::Workspace;
use crate::workspace::registry::WorkspaceRegistry;

type Result<T, E = echo_agent::error::ReactError> = std::result::Result<T, E>;

/// Web 配置（支持热更新）
#[derive(Debug, Clone)]
pub struct WebConfig {
    pub model: String,
    pub system_prompt: String,
    pub token_limit: usize,
    /// 文件上传大小限制（字节），默认 10MB
    pub max_upload_size_bytes: u64,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            system_prompt: "你是 EKO，运行在用户本机的 AI 工作台，面向编程、研究、数据分析和专业写作。你的核心原则：先读后做、连续推进、事实可追溯、如实汇报。具体行为规范参见你的完整系统提示。".to_string(),
            token_limit: 8000,
            max_upload_size_bytes: 10 * 1024 * 1024,
        }
    }
}

// ── 审计日志 ──

/// 审计日志最大条目数（FIFO 淘汰，可经由环境变量 ECHO_AUDIT_MAX_ENTRIES 覆盖）
pub fn max_audit_log_entries() -> usize {
    std::env::var("ECHO_AUDIT_MAX_ENTRIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000)
}

/// 审计日志条目
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditLogEntry {
    pub id: String,
    pub tool_name: String,
    pub args_hash: String,
    pub decision: AuditDecision,
    pub reason: String,
    pub source: String,
    pub duration_us: u64,
    pub elapsed_ms: u64,
    pub timestamp: String,
}

/// 审计决策类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditDecision {
    Allow,
    Deny,
    Ask,
}

impl std::fmt::Display for AuditDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuditDecision::Allow => write!(f, "allow"),
            AuditDecision::Deny => write!(f, "deny"),
            AuditDecision::Ask => write!(f, "ask"),
        }
    }
}

// ── 权限管理 ──

// ── 沙箱配置 ──

/// Sandbox safety tier for the CLI's local-execution sandbox.
///
/// This controls the runtime restrictions applied to shell/code execution.
/// Distinct from `echo_agent::prelude::SecurityLevel` in the framework,
/// which is a 4-level sandbox *isolation* policy (Trusted → Maximum).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, PartialOrd, Eq, Ord)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum SandboxTier {
    Low,
    #[default]
    Medium,
    High,
}

/// 沙箱运行时配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxConfigData {
    pub security_level: SandboxTier,
    pub max_memory_mb: u32,
    pub max_cpu_seconds: u32,
    pub network_enabled: bool,
}

impl Default for SandboxConfigData {
    fn default() -> Self {
        Self {
            security_level: SandboxTier::default(),
            max_memory_mb: 512,
            max_cpu_seconds: 30,
            network_enabled: false,
        }
    }
}

/// MCP 服务端健康状态
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpHealthStatus {
    pub name: String,
    pub healthy: bool,
    #[serde(with = "echo_agent::utils::time::option_local_rfc3339")]
    pub last_check: Option<DateTime<Utc>>,
    pub error: Option<String>,
}

// ── 子状态拆分 ──

/// 连接管理状态：Agent 句柄 + HITL Dispatcher + 可选 Agent Pool
pub struct ConnectionState {
    pub agent: AgentHandle,
    /// EKO-owned consumers coupled to the primary agent's model generation.
    pub model_consumers: Option<crate::infra::AgentModelConsumers>,
    /// HITL dispatcher — 多 Provider 协作（repl, ws, webhook 等）
    /// WS handler 注册到 dispatcher 而非替换 agent 的 provider，
    /// 确保多模式下 HITL 请求能路由到正确的 Provider。
    pub hitl_dispatcher: Arc<crate::hitl::HitlDispatcher>,
    /// Agent pool for multi-conversation parallel execution.
    /// When `Some`, `agent_for()` routes to pool agents by conversation_id.
    /// When `None`, all requests use the single `agent` (backward compatible).
    pub pool: Option<Arc<crate::agent_pool::AgentPool>>,
    conversation_binding: Arc<RwLock<ConversationStorageBinding>>,
}

impl ConnectionState {
    /// Get the agent for a given conversation ID.
    ///
    /// If a pool is active, acquires (or reuses) a pool agent for the ID.
    /// Pool admission failures are observable; in particular, a workspace
    /// transition must not silently fall back to the old primary generation.
    pub async fn agent_for(
        &self,
        conversation_id: &str,
    ) -> std::result::Result<crate::agent_pool::AgentPoolExecutionLease, crate::agent_pool::PoolError>
    {
        let binding = self.conversation_binding.read().await;
        if let Err(error) = binding
            .deletions
            .ensure_admission_allowed(conversation_id, None)
            .await
        {
            return Err(crate::agent_pool::PoolError::ConversationDeletionPending {
                conversation_id: conversation_id.to_string(),
                reason: error.to_string(),
            });
        }
        drop(binding);
        if let Some(ref pool) = self.pool {
            pool.acquire(conversation_id).await
        } else {
            Ok(crate::agent_pool::AgentPoolExecutionLease::unpooled(
                self.agent.clone(),
            ))
        }
    }

    /// Get the primary agent (bypass pool routing).
    ///
    /// Used by commands that don't participate in multi-conversation routing.
    pub fn primary_agent(&self) -> AgentHandle {
        self.agent.clone()
    }

    /// Whether the agent pool is active.
    pub fn has_pool(&self) -> bool {
        self.pool.is_some()
    }
}

/// 配置状态：应用 / Web / 沙箱 / 权限
pub struct ConfigState {
    subagent_depth_defaults: Arc<crate::subagent_policy::SubagentDepthDefaults>,
    pub app_config: RwLock<crate::config::EkoConfig>,
    // Published under app_config’s write guard; identifies the committed config,
    // independently of any channel transport mutation epoch.
    app_config_revision: std::sync::Mutex<String>,
    /// Runtime model currently published to primary and pooled agents. This
    /// remains distinct from the durable default when startup used `--model`.
    active_model_id: RwLock<String>,
    /// Immutable startup source used for every application-side config commit.
    pub config_path: std::path::PathBuf,
    pub web_config: RwLock<WebConfig>,
    pub sandbox_config: RwLock<SandboxConfigData>,
    pub permission_mode: RwLock<echo_agent::tools::permission::PermissionMode>,
    pub permission_rules: RwLock<Vec<echo_agent::tools::permission::PermissionRule>>,
    model_mutations: Mutex<ModelMutationOwnerState>,
    model_mutation_admission_open: std::sync::atomic::AtomicBool,
}

type ModelMutationSettlement =
    Shared<BoxFuture<'static, Result<ModelMutationReceipt, ModelMutationError>>>;

impl ConfigState {
    /// Read one original committed snapshot and its publication identity.
    pub async fn configuration_snapshot(&self) -> (crate::config::EkoConfig, String) {
        let config = self.app_config.read().await;
        (config.clone(), self.configuration_revision())
    }

    pub(crate) fn configuration_revision(&self) -> String {
        // This lock protects only an opaque publication label, never a store
        // mutation. Recovering poisoning cannot invent a committed config.
        self.app_config_revision
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

struct ModelMutationOwnerState {
    lifecycle: ModelMutationOwnerLifecycle,
}

enum ModelMutationOwnerLifecycle {
    Running(ModelMutationSettlement),
    Settled(Box<Result<Option<ModelMutationReceipt>, ModelMutationError>>),
    Closed(Result<(), ModelMutationError>),
}

impl ModelMutationOwnerState {
    /// 仅持久化或执行结果不确定的失败需要阻止后续请求。校验和发布准备均在
    /// save_app_config 前完成，拒绝仍返回给原调用者，后续请求按当前状态重新检查。
    async fn await_previous(&mut self) -> Result<(), ModelMutationError> {
        if let ModelMutationOwnerLifecycle::Running(settlement) = &self.lifecycle {
            let result = settlement.clone().await.map(Some);
            self.lifecycle = ModelMutationOwnerLifecycle::Settled(Box::new(result));
        }
        match &self.lifecycle {
            ModelMutationOwnerLifecycle::Settled(result) => match result.as_ref() {
                Ok(_)
                | Err(ModelMutationError::Validation(_) | ModelMutationError::Publication(_)) => {
                    Ok(())
                }
                Err(error) => Err(error.clone()),
            },
            ModelMutationOwnerLifecycle::Closed(result) => result.clone(),
            ModelMutationOwnerLifecycle::Running(_) => Err(ModelMutationError::Settlement(
                "model mutation owner did not reach a terminal state".to_string(),
            )),
        }
    }
}

impl Default for ModelMutationOwnerState {
    fn default() -> Self {
        Self {
            lifecycle: ModelMutationOwnerLifecycle::Settled(Box::new(Ok(None))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConfiguredModelMutation {
    pub model: crate::config::ConfiguredModel,
    pub set_default: bool,
}

#[derive(Debug, Clone)]
pub struct ModelProviderMutation {
    pub id: String,
    pub provider: crate::config::ModelProviderConfig,
    pub preserve_auth_token: bool,
}

/// Linearized result returned only after disk, snapshot, primary, and pool
/// publication have completed for an active-model mutation.
#[derive(Clone)]
pub struct ModelMutationReceipt {
    pub config: crate::config::EkoConfig,
    pub configuration_revision: String,
    pub model_id: String,
    pub runtime: Option<crate::model_config::ModelRuntimeConfig>,
    pub activated: bool,
    pub deleted: bool,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ModelMutationError {
    #[error("model mutation rejected: {0}")]
    Validation(String),
    #[error("model mutation persistence failed: {0}")]
    Persistence(String),
    #[error("model mutation publication failed: {0}")]
    Publication(String),
    #[error("model mutation owner is shutting down")]
    ShuttingDown,
    #[error("model mutation settlement task failed: {0}")]
    Settlement(String),
}

type OwnedConfigUpdate =
    Box<dyn FnOnce(&mut crate::config::EkoConfig) -> Result<(), String> + Send + 'static>;

enum ModelMutationRequest {
    UpsertModel(ConfiguredModelMutation),
    UpsertProvider(ModelProviderMutation),
    SetDefault(String),
    DeleteModel(String),
    DeleteProvider(String),
    UpdateConfig {
        update: OwnedConfigUpdate,
        reapply_active_model: bool,
    },
    #[cfg(test)]
    AbortSettlementForTest,
}

struct PreparedModelMutation {
    config: crate::config::EkoConfig,
    model_id: String,
    runtime: Option<crate::model_config::ModelRuntimeConfig>,
    prepared: Option<crate::infra::PreparedRuntimeLlm>,
    activated: bool,
    deactivated: bool,
    deleted: bool,
}

/// 会话状态：非聊天操作取消和前台 turn 控制。
pub struct SessionState {
    /// Cancellation registry for non-chat operations such as analysis jobs.
    pub analysis_runs: Arc<crate::product_data_io::AnalysisRunSupervisor>,
    pub product_data_io: crate::product_data_io::ProductDataIoService,
    /// Application authority for foreground chat admission and cancellation.
    pub foreground_turns: crate::foreground_turn::ForegroundTurnControl,
}

/// 插件状态：MCP 服务管理
pub struct PluginState {
    pub mcp_config: Arc<crate::mcp_config_runtime::McpConfigRuntime>,
    /// Health is scoped by workspace host generation. A process-global or
    /// workspace-id-only map can expose an old host after same-id recreation.
    pub mcp_health: RwLock<HashMap<String, HashMap<String, McpHealthStatus>>>,
}

/// 持久化存储状态
#[derive(Clone)]
pub struct ConversationStorageBinding {
    pub store: Option<Arc<dyn ConversationStore>>,
    pub runtime_state: Option<Arc<dyn RuntimeStateStore>>,
    pub deletions: Arc<crate::conversation_deletion::ConversationDeletionService>,
}

pub struct StorageState {
    pub conversation: Arc<RwLock<ConversationStorageBinding>>,
    /// EKO-owned visibility projection shared by GUI/TUI/channel surfaces.
    pub conversation_archive: Arc<crate::conversation_archive::ConversationArchiveStore>,
    pub tool_executions: Arc<crate::tool_execution::ToolExecutionRepository>,
    /// Bounded ordinary-chat replay stream. Formal task history remains owned
    /// by TaskRuntimeStore; long-term transcript remains ConversationStore.
    pub chat_events: Arc<crate::chat_event_log::ChatEventLog>,
    pub(crate) trace_store: Arc<dyn echo_agent::trace::RunStore>,
    pub(crate) business_database: echo_agent::sqlite::SqliteDatabase,
    pub(crate) product_data_root: std::path::PathBuf,
    pub(crate) artifact_config: echo_agent::tools::artifact::ToolOutputArtifactConfig,
    pub(crate) verified_application_files:
        Result<Option<Arc<dyn crate::application_backup::VerifiedApplicationFileResolver>>, String>,
}

/// 历史记录状态：审计日志与结构化提取。
pub struct HistoryState {
    pub audit_logs: RwLock<Vec<AuditLogEntry>>,
    pub structured_extraction: Arc<crate::structured_extraction::StructuredExtractionService>,
}

/// 调度器状态
pub struct SchedulerState {
    pub runner: Option<Arc<crate::scheduler::SchedulerRunner>>,
    pub cancel_token: echo_agent::agent::CancellationToken,
    /// Weak composition bridge for resolving the captured workspace runtime.
    pub(crate) cron_runtime: Arc<crate::scheduler::CronRuntimeBinding>,
    /// EKO-only weak composition bridge; occurrences and receipts remain in
    /// the original scheduler/TaskRuntime owners.
    #[cfg(feature = "channels")]
    pub(crate) weixin_notifications: Arc<crate::weixin_cron::WeixinCronBinding>,
    /// Owned scheduler loop. Keeping the framework handle lets every EKO
    /// surface cancel and await the same long-lived task during shutdown.
    handle: Mutex<Option<echo_agent::scheduler::SchedulerHandle>>,
}

impl SchedulerState {
    pub(crate) async fn shutdown(&self) -> echo_agent::error::Result<()> {
        // Borrow the original handle under the same slot lock. Unknown or a
        // cancelled observer cannot discard its Runner/JoinHandle parent.
        let mut slot = self.handle.lock().await;
        if let Some(handle) = slot.as_mut() {
            handle.shutdown().await?;
            slot.take();
        }
        Ok(())
    }
}

/// 后台任务状态
pub struct TaskState {
    pub service: Option<Arc<crate::tasks::BackgroundTaskService>>,
    pub cancel_token: CancellationToken,
    /// TaskRuntime SQLite authority for ordinary runs, conversation Todo,
    /// invocation results, and bounded history.
    /// Backs TaskRuntime query commands. Bootstrap propagates authority errors;
    /// `None` is retained only for explicit embedding/test construction.
    pub runtime: Option<Arc<crate::tasks::task_runtime::TaskRuntimeStore>>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TaskRunBootReport {
    recovered: usize,
    resumed: usize,
    blocked: usize,
    failed_scopes: Vec<String>,
}

impl TaskRunBootReport {
    /// Whether the boot scan settled every TaskRun it observed.
    ///
    /// A fence-rejected run is counted as `blocked`, so a zero `recovered`
    /// count can never make an unsettled boot look settled (R1).
    fn is_settled(&self) -> bool {
        self.blocked == 0 && self.failed_scopes.is_empty()
    }
}

/// Webhook 状态
pub struct WebhookState {
    pub emitter: Arc<crate::webhook::WebhookEmitter>,
}

/// Product-level observability inputs not owned by the framework run store.
pub struct ObservabilityState {
    /// Static prompt-module report for the primary EKO agent.
    pub prompt_assembly: RwLock<Option<crate::project::prompt::PromptAssembly>>,
}

#[cfg(test)]
#[path = "config/scheduler_shutdown_tests.rs"]
pub(crate) mod scheduler_shutdown_tests;

impl SchedulerState {
    /// Current notification channel binding of a user task, if any.
    pub async fn describe_scheduler_notification(
        &self,
        task_id: &str,
        definition_id: &str,
    ) -> Result<Option<String>, String> {
        #[cfg(feature = "channels")]
        {
            self.weixin_notifications
                .describe_task_notification(task_id, definition_id)
                .await
        }
        #[cfg(not(feature = "channels"))]
        {
            let _ = (task_id, definition_id);
            Err("IM channels are not enabled in this build".to_string())
        }
    }
}

impl HistoryState {
    /// 添加审计日志条目（FIFO 淘汰，防止内存无限增长）
    pub async fn add_audit_entry(&self, entry: AuditLogEntry) {
        let mut logs = self.audit_logs.write().await;
        logs.push(entry);
        // Trim oldest entries if over the limit
        if logs.len() > max_audit_log_entries() {
            let excess = logs.len() - max_audit_log_entries();
            logs.drain(0..excess);
        }
    }

    /// 获取审计日志的只读快照
    pub async fn get_audit_logs(&self) -> Vec<AuditLogEntry> {
        self.audit_logs.read().await.clone()
    }

    /// 获取审计日志分页
    pub async fn get_audit_logs_paged(&self, offset: usize, limit: usize) -> Vec<AuditLogEntry> {
        let logs = self.audit_logs.read().await;
        logs.iter().skip(offset).take(limit).cloned().collect()
    }

    /// 获取审计日志总数
    pub async fn audit_log_count(&self) -> usize {
        self.audit_logs.read().await.len()
    }

    /// 清空审计日志，返回清除的条目数
    pub async fn clear_audit_entries(&self) -> usize {
        let mut logs = self.audit_logs.write().await;
        let count = logs.len();
        logs.clear();
        count
    }
}

impl ConfigState {
    /// Close model mutation admission and await an accepted settlement whose
    /// caller was dropped before application shutdown.
    pub async fn shutdown_model_mutations(&self) -> Result<(), ModelMutationError> {
        let mut owner = self.model_mutations.lock().await;
        let result = owner.await_previous().await;
        owner.lifecycle = ModelMutationOwnerLifecycle::Closed(result.clone());
        result
    }
}

impl PluginState {
    pub(crate) async fn replace_mcp_config_owned(
        &self,
        targets: &ExtensionRuntimeTargets,
        candidate: echo_agent::mcp::McpConfigFile,
    ) -> Result<u64, crate::mcp_config_runtime::McpConfigRuntimeError> {
        self.mcp_config
            .replace_and_reconcile(targets.mcp_reconcile_targets().await, candidate)
            .await
    }

    pub(crate) async fn upsert_mcp_server_owned(
        &self,
        targets: &ExtensionRuntimeTargets,
        name: String,
        entry: echo_agent::mcp::McpServerEntry,
    ) -> Result<u64, crate::mcp_config_runtime::McpConfigRuntimeError> {
        self.mcp_config
            .upsert_and_reconcile(targets.mcp_reconcile_targets().await, name, entry)
            .await
    }

    pub(crate) async fn set_mcp_server_enabled_owned(
        &self,
        targets: &ExtensionRuntimeTargets,
        name: &str,
        enabled: bool,
    ) -> Result<u64, crate::mcp_config_runtime::McpConfigRuntimeError> {
        self.mcp_config
            .set_enabled_and_reconcile(targets.mcp_reconcile_targets().await, name, enabled)
            .await
    }

    pub(crate) async fn remove_mcp_server_owned(
        &self,
        targets: &ExtensionRuntimeTargets,
        name: &str,
    ) -> Result<u64, crate::mcp_config_runtime::McpConfigRuntimeError> {
        self.mcp_config
            .remove_and_reconcile(targets.mcp_reconcile_targets().await, name)
            .await
    }
}

impl StorageState {
    /// Global input authority for process-level services and explicit embeddings.
    /// Workspace turns use their captured `ScopedChatRuntime` input adapter.
    pub fn conversation_inputs(&self) -> crate::conversation_input::ConversationInputService {
        crate::conversation_input::ConversationInputService::new(self.chat_events.clone())
    }

    /// Return the conversation store from the currently published workspace binding.
    pub async fn conversation_store(&self) -> Option<Arc<dyn ConversationStore>> {
        self.conversation.read().await.store.clone()
    }
}
