// 基础设施函数
//
// 提供 Agent 创建、MCP 加载、对话持久化、关闭信号等共享工具。

use std::sync::Arc;

use echo_agent::llm::{LlmApiProtocol, LlmClient, LlmConfig};
use echo_agent::memory::ConversationStore;
use echo_agent::prelude::*;
use echo_agent::state::RuntimeStateStore;
use echo_agent::subagent::{
    AgentFactory, FnAgentFactory, SubagentAccessMode, SubagentBuilder, SubagentExecutionBoundary,
    SubagentPromptCompiler, SubagentSystemPromptInput, ToolCapabilitySnapshot,
};
use futures::future::BoxFuture;

use crate::agent_handle::AgentHandle;
use crate::config::EkoConfig;
use crate::model_config;
use crate::project::agent_adapter::{
    DefaultSubagentPermissions, boxed_project_agent_with_default_permissions,
};
use crate::project::prompt::PromptAssembler;

type Result<T, E = echo_agent::error::ReactError> = std::result::Result<T, E>;

/// Default context window size in tokens (396K).
const DEFAULT_CONTEXT_WINDOW: usize = 396_000;
pub(crate) const EKO_MODEL_CRITIC_OWNER: &str = "eko:model-generation";

/// Default max output tokens when not configured (sensible for 128K context models).
const DEFAULT_MAX_TOKENS: u32 = 8192;

/// EKO product default for one tool result returned to the model. The generic
/// framework keeps 0 as opt-out so other consumers choose their own budget.
const DEFAULT_MAX_TOOL_OUTPUT_TOKENS: usize =
    crate::tool_exposure::MAX_MODEL_VISIBLE_TOOL_RESULT_TOKENS;
const EKO_ACTIVE_TOOL_TRACE_TURNS: usize = 1;
const EKO_MIN_TOOL_TRACE_TOKENS: usize = 4_000;
const EKO_MAX_TOOL_TRACE_TOKENS: usize = 40_000;
const EKO_MAX_COMPACTION_SAVINGS_THRESHOLD: usize = 20_000;
const TOOL_OUTPUT_ARTIFACT_THRESHOLD_BYTES: usize = 32 * 1024;

fn eko_visibility_horizon(
    token_limit: usize,
) -> echo_agent::compression::horizon::VisibilityHorizonConfig {
    let retained_tool_tokens = token_limit
        .saturating_mul(25)
        .saturating_div(100)
        .clamp(EKO_MIN_TOOL_TRACE_TOKENS, EKO_MAX_TOOL_TRACE_TOKENS);
    let compact_minimum_tokens = retained_tool_tokens.saturating_div(2).clamp(
        EKO_MIN_TOOL_TRACE_TOKENS,
        EKO_MAX_COMPACTION_SAVINGS_THRESHOLD,
    );
    echo_agent::compression::horizon::VisibilityHorizonConfig {
        active_window_turns: EKO_ACTIVE_TOOL_TRACE_TURNS,
        retained_tool_tokens: Some(retained_tool_tokens),
        compact_minimum_tokens,
        ..Default::default()
    }
}

fn resolved_max_tool_output_tokens(configured: usize) -> usize {
    if configured > 0 {
        configured
    } else {
        DEFAULT_MAX_TOOL_OUTPUT_TOKENS
    }
}

/// Resolve the one context budget used by prompt assembly, the parent agent,
/// and every subagent that inherits the selected runtime model.
///
/// Product priority is explicit agent override, selected model context window,
/// then EKO's documented fallback.
pub fn effective_token_limit(
    app_config: &EkoConfig,
    runtime: Option<&model_config::ModelRuntimeConfig>,
) -> usize {
    if app_config.agent.token_limit > 0 {
        return app_config.agent.token_limit;
    }
    runtime
        .and_then(|runtime| runtime.context_window)
        .and_then(|window| usize::try_from(window).ok())
        .filter(|window| *window > 0)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW)
}

#[derive(Clone)]
struct SubagentRuntimeGeneration {
    model: String,
    llm_config: Option<LlmConfig>,
    llm_client: Option<Arc<dyn LlmClient>>,
    max_tokens: Option<u32>,
    token_limit: usize,
    /// Reasoning-depth knob carried with the generation. Inherited bindings
    /// track the parent's published thinking; Fixed bindings resolve the
    /// role's `thinking` frontmatter once at registration.
    thinking: Option<echo_agent::llm::ThinkingConfig>,
}

#[derive(Clone)]
enum SubagentModelBinding {
    Inherit(Arc<tokio::sync::RwLock<SubagentRuntimeGeneration>>),
    Fixed(Box<SubagentRuntimeGeneration>),
}

impl SubagentModelBinding {
    async fn snapshot(&self) -> SubagentRuntimeGeneration {
        match self {
            Self::Inherit(generation) => generation.read().await.clone(),
            Self::Fixed(generation) => generation.as_ref().clone(),
        }
    }
}

/// Resolve the thinking config for one subagent build.
///
/// An explicit role `thinking` frontmatter spec wins (`parse_spec` syntax;
/// "auto"/empty → model default); without one the generation's inherited
/// thinking applies (parent's current thinking for Inherit bindings, the
/// registration-time copy for Fixed bindings). Unrecognized specs warn loudly
/// and fall back to the generation value rather than failing registration.
fn subagent_build_thinking(
    spec: Option<&str>,
    generation: &SubagentRuntimeGeneration,
) -> Option<echo_agent::llm::ThinkingConfig> {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) => match echo_agent::llm::ThinkingConfig::parse_spec(spec) {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(
                    spec = %spec,
                    %error,
                    "Invalid subagent thinking spec — falling back to the generation thinking"
                );
                generation.thinking.clone()
            }
        },
        None => generation.thinking.clone(),
    }
}

fn subagent_model_binding(
    spec: Option<&str>,
    thinking_spec: Option<&str>,
    app_config: &EkoConfig,
    parent_generation: &SubagentRuntimeGeneration,
    inherited_generation: &Arc<tokio::sync::RwLock<SubagentRuntimeGeneration>>,
) -> SubagentModelBinding {
    if spec.is_none() {
        // Inherit: no thinking of its own — snapshots follow the shared
        // generation the parent republishes on every model hot-swap.
        SubagentModelBinding::Inherit(inherited_generation.clone())
    } else {
        let mut generation = resolve_fixed_subagent_generation(spec, app_config, parent_generation);
        // Fixed: resolve the role's thinking spec once; without one keep the
        // parent's thinking as of registration (mirrors max_tokens).
        generation.thinking = subagent_build_thinking(thinking_spec, &generation);
        SubagentModelBinding::Fixed(Box::new(generation))
    }
}

fn resolve_fixed_subagent_generation(
    spec: Option<&str>,
    app_config: &EkoConfig,
    parent_generation: &SubagentRuntimeGeneration,
) -> SubagentRuntimeGeneration {
    let selector = match spec.map(str::trim).filter(|value| !value.is_empty()) {
        Some("inherit") | None => return parent_generation.clone(),
        Some("fast") => match std::env::var("EKO_FAST_MODEL")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            Some(selector) => selector,
            None => return parent_generation.clone(),
        },
        Some(selector) => selector.to_string(),
    };
    let runtime = match model_config::resolve_runtime_model(app_config, Some(&selector)) {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::warn!(
                selector,
                %error,
                "Configured Subagent model selector is unavailable; using the complete parent generation"
            );
            return parent_generation.clone();
        }
    };
    let prepared = match prepare_runtime_llm(&runtime) {
        Ok(prepared) => prepared,
        Err(error) => {
            tracing::warn!(
                selector,
                %error,
                "Configured Subagent model profile could not be prepared; using the complete parent generation"
            );
            return parent_generation.clone();
        }
    };
    SubagentRuntimeGeneration {
        model: runtime.model.clone(),
        llm_config: Some(prepared.config),
        llm_client: Some(prepared.client),
        max_tokens: runtime.max_tokens,
        token_limit: effective_token_limit(app_config, Some(&runtime)),
        thinking: prepared.thinking,
    }
}

#[derive(Clone)]
struct InheritedSubagentFactory {
    definition: echo_agent::subagent::SubagentDefinition,
    handle: AgentHandle,
    factory: Arc<dyn AgentFactory>,
}

#[derive(Clone)]
struct SubagentPromptPublication {
    definition: crate::subagent_loader::SubagentDefinition,
    handle: AgentHandle,
    compiler: Arc<dyn SubagentPromptCompiler>,
}

#[cfg(test)]
type ForkMemoryStoreObservations =
    Arc<tokio::sync::Mutex<Vec<(String, std::sync::Weak<dyn echo_agent::memory::Store>)>>>;

/// EKO-owned model consumers attached to one parent agent generation.
///
/// Only subagent definitions with omitted `model` frontmatter are included.
/// Explicit frontmatter values are resolved once and remain fixed.
#[derive(Clone)]
pub struct AgentModelConsumers {
    inherited_generation: Arc<tokio::sync::RwLock<SubagentRuntimeGeneration>>,
    registry: Arc<echo_agent::subagent::SubagentRegistry>,
    inherited_factories: Arc<Vec<InheritedSubagentFactory>>,
    prompt_publications: Arc<Vec<SubagentPromptPublication>>,
    prompt_compiler: Arc<dyn SubagentPromptCompiler>,
    disabled_tools_projection: Arc<tokio::sync::RwLock<Option<std::collections::HashSet<String>>>>,
    default_subagent_permissions: DefaultSubagentPermissions,
    // 只弱观察实际 Fork 构建结果，不延长 Agent/Store owner 生命周期。
    #[cfg(test)]
    fork_memory_stores: ForkMemoryStoreObservations,
}

impl AgentModelConsumers {
    pub(crate) fn bind_default_subagent_permissions(
        &self,
        permissions: Arc<echo_agent::human_loop::service::PermissionService>,
    ) -> Result<()> {
        if let Err(permissions) = self.default_subagent_permissions.set(permissions)
            && !self
                .default_subagent_permissions
                .get()
                .is_some_and(|original| Arc::ptr_eq(original, &permissions))
        {
            return Err(echo_agent::error::ReactError::Other(
                "default subagent permission service is already bound".into(),
            ));
        }
        Ok(())
    }

    /// Release this generation's registry-owned factories and cached agents.
    /// The application lifecycle calls this only after accepted pool work has
    /// joined, so running invocations retain their real resource ownership.
    pub(crate) async fn retire_registry_entries(&self) {
        for definition in self.registry.list_available().await {
            self.registry.remove(&definition.name).await;
        }
    }

    /// Return the framework event transport owned by this Agent generation.
    ///
    /// EKO clones this handle into every pooled and workspace Agent so one
    /// application subscriber observes all Subagent attempts without creating
    /// a parallel event bus.
    pub(crate) fn subagent_event_bus(&self) -> echo_agent::subagent::SubagentEventBus {
        self.registry.event_bus().clone()
    }

    pub(crate) async fn apply_disabled_tools(
        &self,
        disabled_tools: Option<std::collections::HashSet<String>>,
    ) {
        *self.disabled_tools_projection.write().await = disabled_tools.clone();
        for publication in self.prompt_publications.iter() {
            let disabled_tools = disabled_tools.clone();
            let definition = publication.definition.clone();
            let compiler = publication.compiler.clone();
            publication
                .handle
                .write(move |agent| {
                    agent.set_disabled_tools(disabled_tools.clone());
                    let disabled = disabled_tools.unwrap_or_default();
                    let capabilities = ToolCapabilitySnapshot::from_definitions(
                        &agent.tool_definitions(),
                        &disabled,
                    );
                    let compiled = compiler.compile_system(&SubagentSystemPromptInput {
                        actor: echo_agent::subagent::PromptActor::Subagent,
                        name: &definition.name,
                        description: &definition.description,
                        role_prompt: &definition.system_prompt,
                        capabilities: &capabilities,
                        boundary: SubagentExecutionBoundary {
                            access: if definition.readonly {
                                SubagentAccessMode::ReadOnly
                            } else {
                                SubagentAccessMode::Write
                            },
                            isolation: crate::subagent_loader::subagent_isolation(&definition),
                            can_delegate: definition.can_delegate,
                        },
                    });
                    agent.replace_system_prompt(compiled.system_prompt);
                })
                .await;
        }
        for definition in self.registry.list_available().await {
            if !matches!(
                &definition.kind,
                echo_agent::subagent::SubagentKind::Plugin { .. }
            ) {
                continue;
            }
            let Some(agent) = self.registry.get_agent(&definition.name).await else {
                continue;
            };
            let capabilities = ToolCapabilitySnapshot::from_definitions(
                &agent.tool_definitions(),
                &agent.disabled_tool_names(),
            );
            let role_prompt = definition.system_prompt.as_deref().unwrap_or_default();
            let compiled = self
                .prompt_compiler
                .compile_system(&SubagentSystemPromptInput {
                    actor: echo_agent::subagent::PromptActor::Subagent,
                    name: &definition.name,
                    description: &definition.description,
                    role_prompt,
                    capabilities: &capabilities,
                    boundary: SubagentExecutionBoundary {
                        access: definition.access_mode,
                        isolation: definition.isolation.as_deref().unwrap_or("context"),
                        can_delegate: definition.can_delegate,
                    },
                });
            agent.set_system_prompt(&compiled.system_prompt);
        }
    }

    #[cfg(test)]
    pub(crate) async fn tool_control_is_projected_for_test(&self, name: &str) -> bool {
        let projection_contains = self
            .disabled_tools_projection
            .read()
            .await
            .as_ref()
            .is_some_and(|disabled| disabled.contains(name));
        if !projection_contains || self.prompt_publications.is_empty() {
            return false;
        }
        for publication in self.prompt_publications.iter() {
            if !crate::tool_control::snapshot_disabled_tools(&publication.handle)
                .await
                .contains(name)
            {
                return false;
            }
        }
        true
    }

    async fn publish_inherited_generation(
        &self,
        runtime: &model_config::ModelRuntimeConfig,
        prepared: &PreparedRuntimeLlm,
        token_limit: usize,
    ) {
        *self.inherited_generation.write().await = SubagentRuntimeGeneration {
            model: runtime.model.clone(),
            llm_config: Some(prepared.config.clone()),
            llm_client: Some(prepared.client.clone()),
            max_tokens: runtime.max_tokens,
            token_limit,
            thinking: prepared.thinking.clone(),
        };
        for inherited in self.inherited_factories.iter() {
            self.registry
                .register_factory(inherited.definition.clone(), inherited.factory.clone())
                .await;
        }
    }

    async fn clear_inherited_generation(&self) {
        let mut generation = self.inherited_generation.write().await;
        generation.model.clear();
        generation.llm_config = None;
        generation.llm_client = None;
        generation.max_tokens = None;
        generation.thinking = None;
    }

    /// Republish the parent's reasoning-depth knob.
    ///
    /// Inherit-binding Subagents have no `thinking` of their own: update the
    /// shared generation (read by every future fork build) and the live
    /// registered handles. Fixed bindings keep their registration-time value.
    pub(crate) async fn apply_thinking(&self, thinking: Option<echo_agent::llm::ThinkingConfig>) {
        self.inherited_generation.write().await.thinking = thinking.clone();
        for inherited in self.inherited_factories.iter() {
            let thinking = thinking.clone();
            let _updated = inherited.handle.try_write(|agent| {
                if agent.thinking() != thinking.as_ref() {
                    agent.set_thinking(thinking);
                }
            });
        }
    }

    #[cfg(test)]
    pub(crate) async fn apply_inherited_client_for_test(
        &self,
        client: Arc<dyn LlmClient>,
    ) -> std::result::Result<(), String> {
        let model = client.model_name().to_owned();
        if model.trim().is_empty() {
            return Err("controlled inherited client has no model identity".into());
        }
        let mut current = self.inherited_generation.write().await;
        let mut next = current.clone();
        next.model = model.clone();
        next.llm_client = Some(client.clone());
        next.llm_config
            .as_mut()
            .ok_or_else(|| {
                "controlled inherited generation lost its original model config".to_string()
            })?
            .model = model.clone();
        let mut publications = Vec::with_capacity(self.inherited_factories.len());
        for inherited in self.inherited_factories.iter() {
            let (
                config,
                temperature,
                max_tokens,
                thinking,
                token_limit,
                critic_owner,
                cache_user_id,
            ) = inherited
                .handle
                .read(|agent| {
                    (
                        agent.llm_config().cloned(),
                        agent.config().get_temperature(),
                        agent.config().get_max_tokens(),
                        agent.thinking().cloned(),
                        agent.config().get_token_limit(),
                        agent.critic_owner().map(str::to_owned),
                        agent.config().get_cache_user_id().map(str::to_owned),
                    )
                })
                .await;
            let mut config = config.ok_or_else(|| {
                format!(
                    "controlled inherited handle '{}' lost its original model config",
                    inherited.definition.name,
                )
            })?;
            config.model = model.clone();
            let critic = if critic_owner.as_deref() == Some(EKO_MODEL_CRITIC_OWNER) {
                let mut critic = echo_agent::agent::critic::LlmCritic::new(client.clone())
                    .with_pass_threshold(7.0);
                if let Some(cache_user_id) = cache_user_id {
                    critic = critic.with_cache_user_id(cache_user_id);
                }
                echo_agent::agent::PreparedCriticUpdate::ReplaceOwned {
                    owner: EKO_MODEL_CRITIC_OWNER.into(),
                    critic: Arc::new(critic),
                }
            } else {
                echo_agent::agent::PreparedCriticUpdate::Preserve
            };
            publications.push(
                inherited
                    .handle
                    .prepare_model_generation(
                        config,
                        client.clone(),
                        temperature,
                        max_tokens,
                        thinking,
                        token_limit,
                        critic,
                    )
                    .await
                    .map_err(|error| {
                        format!(
                            "controlled inherited handle '{}' model preparation failed: {error}",
                            inherited.definition.name,
                        )
                    })?,
            );
        }
        // Every live target passed the same strict configured-client contract
        // before either it or a future fork observes the new generation.
        for publication in publications {
            publication.commit();
        }
        *current = next;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn fork_memory_store_for_test(
        &self,
        name: &str,
    ) -> Option<Arc<dyn echo_agent::memory::Store>> {
        self.fork_memory_stores
            .lock()
            .await
            .iter()
            .rev()
            .find(|(role, _)| role == name)
            .and_then(|(_, store)| store.upgrade())
    }

    #[cfg(test)]
    pub(crate) fn inherited_handle_for_test(&self, name: &str) -> Option<AgentHandle> {
        self.inherited_factories
            .iter()
            .find(|inherited| inherited.definition.name == name)
            .map(|inherited| inherited.handle.clone())
    }
}

/// Product-owned storage policy for complete oversized tool output.
///
/// Workspace conversations keep their logs beside the rest of the workspace
/// state so file tools can recover the complete output within their normal
/// readable scope. Global conversations fall back to EKO's user-data root.
/// Conversation deletion removes its scope, while the 30-day max age prevents
/// abandoned scopes from growing without bound.
pub fn tool_output_artifact_config(
    working_dir: Option<&std::path::Path>,
) -> echo_agent::tools::artifact::ToolOutputArtifactConfig {
    // Use the common artifact root. Tool outputs live under the framework's
    // conversation/run layout while application-owned user input lives under
    // `user-input/`; `read_artifact` and `grep` can therefore recover both
    // without teaching the generic framework an EKO-specific sibling path.
    let root_dir = working_dir
        .map(crate::workspace::layout::WorkspaceLayout::artifacts)
        .unwrap_or_else(|| crate::data_root::user_data_path("artifacts"));
    tool_output_artifact_config_at(root_dir)
}

/// Use the already captured product artifact root without interpreting it as cwd.
pub(crate) fn tool_output_artifact_config_at(
    root_dir: std::path::PathBuf,
) -> echo_agent::tools::artifact::ToolOutputArtifactConfig {
    echo_agent::tools::artifact::ToolOutputArtifactConfig::new(root_dir, "conversation_or_30d")
        .threshold_bytes(TOOL_OUTPUT_ARTIFACT_THRESHOLD_BYTES)
}

/// 产品运行规则：主模型维护安排，原运行时负责真实调用和目标验收。
pub(crate) const TASK_MANAGEMENT_GUIDE: &str = r#"

## Work And Delegation

Understand the goal, maintain optional Todo, work directly or delegate, read results and adjust progress. Echo has no application task graph or workflow mode.
- `todo_update/todo_list` record progress without executors, dependencies or claims. One item may use several calls; Agent completion never auto-completes Todo.
- `agent_tool` delegates bounded input to an independent child context. A role is a definition, `session_id` a stable child session, and `execution_id` one call. Continue only a session returned by a real call. Sessions share original workspace/database owners, not history; they do not automatically create worktrees.
- Foreground waits for actual results; background returns accepted. Use original session/execution targets for messages, waiting and cancellation. Accepted means queued, not read or complete; messages are consumed at safe boundaries and do not immediately interrupt tools.
- Wait for needed results before dependent calls. Runtime admission protects mutable sessions and deduplicates necessary entries; it neither schedules Todo dependencies nor guarantees exactly-once external effects.

### Scope And Results
- Preserve captured owner, scope, model/tools/depth, permissions and HITL. Parallel writers own distinct files or artifacts. GUI focus changes never select another workspace or database.
- Judge completion from the user objective and real tool/Agent results. Run needed verification or review through ordinary tools or child calls. Report unrun checks, failures, interruption and unknown effects honestly. Todo progress, tool success, Agent outcome, Turn end and delivery are separate facts; never invent success or delivery.

### Supervision And Control
- `check_run_status` observes a real Run; `cancel_run` requests cancellation, not confirmed settlement. Keep session/execution IDs separate from command cell IDs. Discover message/wait/control tools as needed; do not busy-poll.
- Retain the objective, saved results, budget and blockers. Compaction does not resume paused work. After process interruption, use a new Run with saved conversation/results; never blindly replay unknown writes.
"#;

/// Agent creation parameters (extracted from CLI args or config).
#[derive(Default)]
pub struct AgentCreateParams {
    /// 池驱动的会话由实际 invocation 准备规则；构造只发现角色定义。
    /// 独立构造及 primary 默认保持模型准入前的完整初始化。
    /// 完整快照供 reflection 等直接消费者读取；产品模型循环仍须经过
    /// drive_chat 的 invocation 准入，裸 chat 不能代替该入口。
    pub context_prepared_by_invocation: bool,
    /// Immutable host target; every invocation still supplies its actual cwd.
    pub file_system: Option<Arc<dyn echo_agent::tools::filesystem::FileSystem>>,
    pub sandbox_executor: Option<Arc<dyn echo_agent::sandbox::SandboxExecutor>>,
    /// Borrowed original local executor for application/User Skill sources;
    /// this is distinct from an SSH project's execution target.
    pub local_skill_executor: Option<Arc<dyn echo_agent::sandbox::SandboxExecutor>>,
    /// Local product data, deliberately separate from a remote project cwd.
    pub workspace_data_root: Option<std::path::PathBuf>,
    pub model: Option<String>,
    pub system_prompt: Option<String>,
    pub project: Option<String>,
    /// Optional session ID for checkpoint isolation (used by background tasks).
    pub session_id: Option<String>,
    /// Optional conversation ID — required for `RuntimeStateStore` checkpointing
    /// and `ConversationStore` transcript projection. The pool sets this to the
    /// pooled agent's conversation key so per-conversation state can survive
    /// process restarts.
    pub conversation_id: Option<String>,
    /// React loop checkpoint interval in iterations (0 = only at end).
    /// Used by background tasks to enable crash recovery.
    pub react_checkpoint_interval: Option<usize>,
    /// Shared runtime state store. When supplied, the agent
    /// will save `AgentCheckpoint`s + TaskNode DAG entries every iteration.
    pub state_store: Option<Arc<dyn RuntimeStateStore>>,
    /// Captured transcript owner; cwd never selects a different business store.
    pub conversation_store: Option<Arc<dyn echo_agent::memory::ConversationStore>>,
    /// Optional caller-supplied stable context to inject into the root system
    /// prompt. EKO's workspace instructions and hot memory use replaceable
    /// projections instead so they can refresh without rebuilding the agent.
    pub memory_context_suffix: Option<String>,
    /// Session-bound working directory (worktree path). Propagated to
    /// `ReactAgent.config.working_dir`, which `ExecuteStage` injects into every
    /// tool call's `ToolContext` — so shell/file/git tools run inside the
    /// isolated checkout. None = use process cwd (backward compatible).
    pub working_dir: Option<std::path::PathBuf>,
    /// TaskRuntime store handle. When supplied, `create_agent` registers the
    /// 普通Todo和运行控制工具的原TaskRuntime owner。
    pub task_runtime_store: Option<Arc<crate::tasks::task_runtime::TaskRuntimeStore>>,
    /// 显式 Trace 持久化 owner，注入后保留调用方的原实例。
    ///
    /// 未注入时按 workspace_data_root、working_dir、用户数据根的顺序，
    /// 通过共享解析函数选择与记忆及 Review 相同的 SQLite owner；打开失败
    /// 直接返回错误，不创建 JSONL 或静默关闭 Trace。
    pub run_store: Option<Arc<dyn echo_agent::trace::RunStore>>,
    pub command_cell_runtime:
        Option<Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>>,
    /// Application-generation owner for every blocking product-data phase
    /// reachable from this Agent and its tools.
    pub product_data_io: Option<crate::product_data_io::ProductDataIoService>,
    pub execution_scope: Option<crate::workspace::WorkspaceExecutionScope>,
}

/// Generate a fresh conversation id for the primary (non-pooled) agent.
///
/// Pooled GUI conversations use their frontend-provided conversation key. The
/// primary TUI/CLI agent has no such key, so give each process/session its own
/// id instead of writing every checkpoint to a shared "primary" row.
pub fn default_primary_conversation_id() -> String {
    format!("primary-{}", uuid::Uuid::new_v4())
}

/// Load or create the stable machine-scoped cache user id used by provider KV caches.
///
/// This id is shared by the primary agent and built-in subagents so repeated
/// project prompts land in the same provider cache partition across sessions.
pub fn load_or_create_cache_user_id() -> String {
    let path = crate::data_root::user_data_path("cache_user_id");

    if let Ok(existing) = std::fs::read_to_string(&path)
        && !existing.trim().is_empty()
    {
        return existing.trim().to_string();
    }

    let id = uuid::Uuid::new_v4().to_string();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, &id);
    tracing::info!(%id, "created new cache_user_id");
    id
}

/// Agent plus EKO-owned prompt assembly diagnostics.
pub struct CreatedAgent {
    pub agent: ReactAgent,
    pub prompt_assembly: crate::project::prompt::PromptAssembly,
    pub model_consumers: AgentModelConsumers,
    pub runtime_model: Option<model_config::ModelRuntimeConfig>,
    pub command_cell_runtime:
        Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
}

/// Prefer the already injected conversation owner. Immutable construction
/// parameters are only the fallback for explicit standalone embeddings.
pub(crate) fn agent_business_database(
    params: &AgentCreateParams,
) -> std::result::Result<echo_agent::sqlite::SqliteDatabase, String> {
    let conversation = params
        .conversation_store
        .as_ref()
        .and_then(|store| store.transaction_participant())
        .and_then(|value| value.downcast_ref::<echo_agent::memory::SqliteConversationStore>())
        .map(|store| store.database().clone());
    let task = params
        .task_runtime_store
        .as_ref()
        .and_then(|store| store.sqlite_database());
    match (conversation, task) {
        (Some(conversation), Some(task)) => {
            if !conversation.same_owner(&task) {
                return Err(
                    "Agent conversation and task stores have different original SQLite owners"
                        .into(),
                );
            }
            Ok(conversation)
        }
        (Some(database), None) | (None, Some(database)) => Ok(database),
        (None, None) => resolve_memory_database(params.workspace_data_root.as_deref())
            .map(|(_, database, _)| database)
            .map_err(|error| format!("Agent business database unavailable: {error}")),
    }
}

/// SQL adapter selection used by production and explicit-root factory tests.
fn default_trace_store(
    params: &AgentCreateParams,
) -> std::result::Result<Arc<dyn echo_agent::trace::RunStore>, String> {
    let database = agent_business_database(params)
        .map_err(|error| format!("trace business database unavailable: {error}"))?;
    echo_agent::trace::SqliteRunStore::for_database(database)
        .map(|store| Arc::new(store) as Arc<dyn echo_agent::trace::RunStore>)
        .map_err(|e| format!("trace business store unavailable: {e}"))
}

/// Create an Agent instance without retaining build diagnostics.
pub async fn create_agent(
    params: &AgentCreateParams,
    app_config: &EkoConfig,
) -> std::result::Result<ReactAgent, String> {
    create_agent_with_diagnostics(params, app_config)
        .await
        .map(|created| created.agent)
}

/// Create an agent and retain the application-owned prompt assembly report.
pub async fn create_agent_with_diagnostics(
    params: &AgentCreateParams,
    app_config: &EkoConfig,
) -> std::result::Result<CreatedAgent, String> {
    create_agent_with_diagnostics_and_event_bus(
        params,
        app_config,
        echo_agent::subagent::SubagentEventBus::new(),
        None,
    )
    .await
}

/// Create an Agent on an application-owned Subagent event transport.
///
/// The public factory intentionally starts an independent transport for
/// standalone embedders. AgentPool uses this crate-private entry point so the
/// bootstrap primary, pooled conversations, and workspace forks share one
/// framework bus.
pub(crate) async fn create_agent_with_diagnostics_and_event_bus(
    params: &AgentCreateParams,
    app_config: &EkoConfig,
    subagent_event_bus: echo_agent::subagent::SubagentEventBus,
    memory_store: Option<Arc<dyn echo_agent::memory::Store>>,
) -> std::result::Result<CreatedAgent, String> {
    // EKO can boot before the user configures a provider. An explicit selector
    // must still resolve, while an absent selector leaves the Agent detached
    // from LLM transport until the first model mutation is published.
    let runtime_model =
        match model_config::resolve_runtime_model(app_config, params.model.as_deref()) {
            Ok(runtime) => {
                model_config::validate_runtime_model_requirements(&runtime)?;
                Some(runtime)
            }
            Err(model_config::ModelSelectionError::NotConfigured) if params.model.is_none() => None,
            Err(error) => return Err(error.to_string()),
        };
    let model = runtime_model
        .as_ref()
        .map(|runtime| runtime.model.as_str())
        .unwrap_or_default();
    let max_tokens = runtime_model
        .as_ref()
        .and_then(|runtime| runtime.max_tokens);

    let base_system_prompt = params
        .system_prompt
        .as_deref()
        .unwrap_or(&app_config.agent.system_prompt);

    // Use PromptAssembler for modular, budget-aware prompt construction
    let model_window = effective_token_limit(app_config, runtime_model.as_ref());
    let mut assembler = PromptAssembler::default(
        base_system_prompt,
        Some(TASK_MANAGEMENT_GUIDE),
        None,
        model_window,
    );
    // Inject the unified instruction/profile context so the agent's system prompt
    // reflects EKO user/project/local instruction files. Dynamic long-term
    // memories stay query-dependent and are recalled per turn through the Store.
    if let Some(ref memory_suffix) = params.memory_context_suffix {
        assembler.add_instruction_context(memory_suffix);
    }

    // Resolve subagent .md scopes early so the role catalog can be injected
    // into the system prompt before build (same defs used by register_default_subagents).
    let file_system: Arc<dyn echo_agent::tools::filesystem::FileSystem> = params
        .file_system
        .clone()
        .unwrap_or_else(|| Arc::new(echo_agent::tools::files::LocalFileSystem));
    let project_candidate = params
        .project
        .as_ref()
        .map(std::path::PathBuf::from)
        .or_else(|| params.working_dir.clone());
    let subagent_user_home = dirs::home_dir();
    let prepare_files = file_system.clone();
    let file_preparation_started = std::time::Instant::now();
    let state_dir = params
        .workspace_data_root
        .as_deref()
        .map(crate::workspace::layout::WorkspaceLayout::state_dir);
    let default_local_files = params.file_system.is_none();
    let context_prepared_by_invocation = params.context_prepared_by_invocation;
    let instruction_cwd = params
        .working_dir
        .clone()
        .or_else(|| project_candidate.clone());
    let (
        subagent_project_root,
        discovered_subagents,
        mut project_context,
        instruction_snapshot,
        project_state_dir,
    ) = tokio::task::spawn_blocking(move || {
        crate::project::context::with_read_session(prepare_files.as_ref(), |prepare_files| {
            let root = project_candidate
                .map(|path| {
                    crate::utils::find_project_root_with_file_system(&path, prepare_files)
                        .map(|root| root.unwrap_or(path))
                })
                .transpose()?;
            let instruction_cwd = crate::project::context::project_context_working_dir(
                root.as_deref(),
                instruction_cwd.as_deref(),
            );
            let state_dir = state_dir.or_else(|| {
                default_local_files
                    .then(|| {
                        root.as_deref()
                            .map(crate::workspace::layout::WorkspaceLayout::state_dir)
                    })
                    .flatten()
            });
            let subagents = crate::subagent_loader::discover_subagents_with_file_system(
                root.as_deref(),
                subagent_user_home.as_deref(),
                prepare_files,
            )?;
            let context = root
                .as_deref()
                .filter(|_| !context_prepared_by_invocation)
                .map(|root| {
                    crate::project::context::load_project_context_with_file_system(
                        root,
                        prepare_files,
                    )
                })
                .transpose()?;
            let instructions = if context_prepared_by_invocation {
                None
            } else {
                Some(crate::unified_memory::load_resolved_instruction_projection(
                    instruction_cwd.as_deref(),
                    root.as_deref(),
                    state_dir.as_deref(),
                    prepare_files,
                )?)
            };
            Ok::<_, echo_agent::error::ReactError>((
                root,
                subagents,
                context,
                instructions,
                state_dir,
            ))
        })
    })
    .await
    .map_err(|error| format!("Project context preparation task failed: {error}"))?
    .map_err(|error| format!("Project context preparation failed: {error}"))?;
    tracing::info!(
        conversation_id = params.conversation_id.as_deref(),
        elapsed_ms = file_preparation_started.elapsed().as_millis(),
        deferred_to_invocation = params.context_prepared_by_invocation,
        "agent project definitions prepared"
    );
    let subagent_catalog_snapshot = Arc::new(
        crate::subagent_loader::SubagentCatalogSnapshot::from_definitions(&discovered_subagents),
    );
    for role in ["explorer", "reviewer", "summarizer", "implementer"] {
        if !subagent_catalog_snapshot.contains(role) {
            return Err(format!("Echo work role '{role}' is not registered"));
        }
    }
    let subagent_catalog = subagent_catalog_snapshot.prompt();
    assembler.add_subagent_catalog(&subagent_catalog);
    let prompt_assembly = assembler.assemble_with_report();
    let system_prompt = prompt_assembly.prompt.clone();

    // Determine config values from EkoConfig
    let token_limit = effective_token_limit(app_config, runtime_model.as_ref());
    let max_tool_output_tokens =
        resolved_max_tool_output_tokens(app_config.agent.max_tool_output_tokens);
    let local_sandbox: Arc<dyn echo_agent::sandbox::SandboxExecutor> = params
        .local_skill_executor
        .clone()
        .unwrap_or_else(|| Arc::new(echo_agent::sandbox::SandboxManager::local_sandbox()));
    let run_code_available = match params.sandbox_executor.as_ref() {
        Some(executor) => {
            executor
                .is_available_at(echo_agent::sandbox::IsolationLevel::OsSandbox)
                .await
        }
        None => {
            local_sandbox
                .is_available_at(echo_agent::sandbox::IsolationLevel::OsSandbox)
                .await
        }
    };
    let sandbox_manager: Arc<dyn echo_agent::sandbox::SandboxExecutor> = params
        .sandbox_executor
        .clone()
        .unwrap_or_else(|| local_sandbox.clone());
    if let Some(context) = project_context.as_mut() {
        crate::project::context::load_project_git_context(
            context,
            sandbox_manager.as_ref(),
            Vec::new(),
        )
        .await
        .map_err(|error| format!("Project Git context preparation failed: {error}"))?;
    }
    let product_data_io = match params.product_data_io.clone() {
        Some(product_data_io) => product_data_io,
        #[cfg(test)]
        None => crate::product_data_io::ProductDataIoService::new(),
        #[cfg(not(test))]
        None => {
            return Err(
                "Agent creation requires an application-owned product-data I/O service".to_string(),
            );
        }
    };
    let script_execution_profile_resolver: Arc<
        dyn echo_agent::tools::ScriptExecutionProfileResolver,
    > = Arc::new(
        crate::analysis_runtime::AnalyticsRuntime::with_product_data_io(product_data_io.clone())
            .with_project_environment(
                params
                    .task_runtime_store
                    .as_ref()
                    .and_then(|store| store.project_environment()),
            ),
    );
    let command_cell_runtime = match params.command_cell_runtime.clone() {
        Some(runtime) => runtime,
        None => {
            // The command-cell ledger is chat business state; bind it to the
            // shared business database owner, never to a file journal.
            let database = agent_business_database(params)?;
            let chat_events = Arc::new(
                crate::chat_event_log::ChatEventLog::from_database(database)
                    .map_err(|error| format!("open command-cell chat store: {error}"))?,
            );
            crate::tasks::task_runtime::command_cells::CommandCellRuntimeService::new(
                sandbox_manager.clone(),
                chat_events,
                product_data_io,
            )?
        }
    };
    let execution_scope = params.execution_scope.clone().unwrap_or_else(|| {
        crate::workspace::WorkspaceExecutionScope::global(
            params
                .working_dir
                .clone()
                .unwrap_or_else(|| std::path::PathBuf::from(".")),
        )
    });
    let command_cells = command_cell_runtime.scoped_for_agent(
        execution_scope.clone(),
        params.task_runtime_store.clone(),
        sandbox_manager.clone(),
    );
    let subagent_prompt_compiler: Arc<dyn SubagentPromptCompiler> =
        Arc::new(crate::subagent_prompt::EkoSubagentPromptCompiler);
    let subagent_registry = Arc::new(echo_agent::subagent::SubagentRegistry::with_event_bus(
        subagent_event_bus,
    ));
    if !run_code_available {
        tracing::warn!("OS sandbox unavailable; run_code will be disabled for this Echo runtime");
    }

    let artifact_config = params
        .conversation_store
        .as_ref()
        .and_then(|store| store.transaction_participant())
        .and_then(|value| value.downcast_ref::<echo_agent::memory::SqliteConversationStore>())
        .and_then(|store| store.database().path().parent())
        .filter(|root| root.is_absolute())
        .map(|root| tool_output_artifact_config_at(root.join("artifacts")))
        .unwrap_or_else(|| tool_output_artifact_config(params.workspace_data_root.as_deref()));
    // Use ReactAgentBuilder — mode is resolved at the CLI layer,
    // framework only receives model + system_prompt + tools.
    let mut builder = ReactAgentBuilder::new()
        .model(model)
        .name(&app_config.agent.name)
        .system_prompt(&system_prompt)
        .enable_tools()
        .file_system(file_system.clone())
        // EKO has already prepared its complete fallible instruction snapshot
        // above. Framework's synchronous local resolver must not read a local
        // namesake for a remote project on a later render.
        .auto_project_rules(false)
        .enable_memory()
        .command_cells(command_cells.clone())
        // 主模型负责工作安排。命令cell仍是原执行/取消原语，
        // 不承担图调度或Todo依赖。
        .enable_subagent()
        .subagent_registry(subagent_registry.clone())
        .subagent_prompt_compiler(subagent_prompt_compiler.clone())
        .register_agent_dispatch_tool()
        .enable_human_in_loop()
        // EKO 主 Agent 持续工作到完成或取消，不设置产品层固定轮数预算。
        .max_iterations(usize::MAX)
        .token_limit(token_limit)
        .visibility_horizon(eko_visibility_horizon(token_limit))
        .max_tool_output_tokens(max_tool_output_tokens)
        .tool_output_artifacts(artifact_config)
        .max_tokens(Some(max_tokens.unwrap_or(DEFAULT_MAX_TOKENS)))
        // 产品不请求temperature，显式None防止框架builder默认重新注入。
        .temperature(None)
        .tool_execution(echo_agent::tools::ToolExecutionConfig {
            timeout_ms: app_config.agent.tool_timeout_ms,
            ..Default::default()
        });

    // SSH 项目的 `file_system` 不是本机原生命名空间：`grep` 若走框架默认遍历，
    // 会把整棵候选树的正文经 SFTP 拉回本机。这里把内容搜索接到目标机器上执行，
    // 只回传结果记录。本机原生文件系统保持 `None`，行为与未接入接缝时一致。
    builder = with_remote_content_search(
        builder,
        file_system.paths_are_native(),
        sandbox_manager.clone(),
    );

    // ── Pass the resolved configured model to the LLM client ──
    // Without this, the agent falls back to env vars + echo-agent-models.yaml,
    // which may not exist (especially in GUI apps where shell env vars aren't inherited).
    let prepared_llm = runtime_model
        .as_ref()
        .map(prepare_runtime_llm)
        .transpose()?;
    let injected_llm_config = prepared_llm
        .as_ref()
        .map(|prepared| prepared.config.clone());
    if let (Some(runtime), Some(prepared)) = (runtime_model.as_ref(), prepared_llm.as_ref()) {
        tracing::info!(
            provider = %runtime.provider,
            model = %runtime.model,
            auth_source = %runtime.auth_source,
            has_base_url = runtime.base_url.is_some(),
            "Injecting LlmConfig from configured model"
        );
        builder = builder.configured_llm_client(prepared.client.clone(), prepared.config.clone());
    } else {
        tracing::info!("Starting without an LLM; waiting for the first configured model");
    }

    // Set session_id if provided (used by background tasks for checkpoint isolation)
    if let Some(ref sid) = params.session_id {
        builder = builder.session_id(sid.as_str());
    }

    // Set conversation_id if provided. `conversation_id` (distinct from `session_id`)
    // is what `save_runtime_checkpoint` and `ConversationStore` projection key on —
    // without it the framework's checkpoint helpers silently no-op.
    if let Some(ref cid) = params.conversation_id {
        builder = builder.conversation_id(cid.as_str());
    }

    // Bind the session working directory (worktree isolation). Propagated to
    // ReactAgent.config.working_dir, then into every tool's ToolContext via
    // ExecuteStage, so shell/file/git tools run inside the worktree.
    if let Some(ref wd) = params.working_dir {
        builder = builder.working_dir(wd.clone());
    }

    // Agent, Subagents and Review resolve the same explicit immutable data
    // root. SQL open failures abort creation before Framework default memory
    // can create a hidden file store.
    let subagent_memory_store = match memory_store {
        Some(store) => Some(store),
        None => {
            let database = agent_business_database(params)?;
            let scope = crate::state::business_schema::business_scope_id(&database);
            let store = echo_agent::memory::SqliteMemoryKv::new(database, scope)
                .map_err(|e| format!("memory business store unavailable: {e}"))?;
            Some(Arc::new(store) as Arc<dyn echo_agent::memory::Store>)
        }
    };
    if let Some(store) = subagent_memory_store.clone() {
        builder = builder.store(store);
    }

    // Set React loop checkpoint interval if provided (used by background tasks
    // to enable crash recovery — saves conversation history every N iterations)
    if let Some(interval) = params.react_checkpoint_interval
        && interval > 0
    {
        builder = builder.react_checkpoint_interval(interval);
    }

    // Trace 默认复用准确数据根的共享 SQL owner，与记忆及 Review 一致；
    // 显式 RunStore 保持调用方实例，SQL 初始化失败直接终止装配。
    let run_store: Arc<dyn echo_agent::trace::RunStore> = match params.run_store.clone() {
        Some(store) => store,
        None => {
            #[cfg(not(test))]
            {
                default_trace_store(params)?
            }
            #[cfg(test)]
            {
                if params.workspace_data_root.is_some() || params.working_dir.is_some() {
                    default_trace_store(params)?
                } else {
                    Arc::new(echo_agent::trace::InMemoryRunStore::new())
                }
            }
        }
    };
    builder = builder.with_run_store(run_store);

    // Resolve the subagent .md scopes: project root (params.project → working_dir
    // → auto-discover) and user home. Already resolved above for the prompt
    // catalog; reused here for worktree factory + registration.
    // Sprint 8: the same project root also seeds the worktree factory below.
    // (subagent_project_root / subagent_user_home computed before builder)

    // EKO owns the concrete worktree/workspace policies behind one framework
    // isolation boundary. A requested kind that cannot be established fails
    // rather than silently sharing the primary workspace.
    let isolation_provider: std::sync::Arc<dyn echo_agent::subagent::IsolationProvider> =
        if let Some(store) = params.task_runtime_store.as_ref() {
            Arc::new(store.project_isolation_provider(subagent_project_root.clone()))
        } else {
            if params.file_system.is_some() {
                return Err(
                    "Project provider requires its original TaskRuntime environment binding"
                        .to_string(),
                );
            }
            let repo_root = subagent_project_root
                .as_ref()
                .and_then(|root| crate::tasks::task_runtime::worktree::git_repo_root(root).ok());
            Arc::new(crate::tasks::task_runtime::worktree::EkoIsolationProvider::new(repo_root))
        };
    let builder = builder.subagent_isolation_provider(isolation_provider);

    // Reuse one canonical checkpoint store for ReAct and compiled team task
    // graphs. A caller-provided store is authoritative; otherwise Echo installs
    // its durable SQLite default. Without a conversation id the framework
    // has no checkpoint key, so the default store remains inert. Tests only
    // use a caller-provided state store and otherwise stay in memory.
    #[cfg(not(test))]
    let state_store = match params.state_store.clone() {
        Some(store) => Some(store),
        None => Some(Arc::new(
            echo_agent::state::SqliteRuntimeStateStore::from_database(agent_business_database(
                params,
            )?)
            .map_err(|error| format!("initialize runtime SQLite store: {error}"))?,
        ) as Arc<dyn RuntimeStateStore>),
    };
    #[cfg(test)]
    let state_store = params.state_store.clone();
    let builder = if let Some(state_store) = state_store {
        builder.state_store(state_store)
    } else {
        builder
    };

    let builder = if let Some(store) = params.conversation_store.clone() {
        builder.conversation_store(store)
    } else {
        builder
    };

    let mut agent = builder.build().map_err(|e| {
        tracing::error!("Failed to build agent: {e}");
        format!("Failed to initialize agent: {e}. Please check your configuration and try again.")
    })?;
    remove_application_graph_tools(&mut agent);
    // 父 Agent 持有刚才选定的记忆权威；默认 Subagent 复用其同一 Store 实例。
    // SQL owner 初始化失败已在装配阶段返回，不会改用 Framework 文件后端。
    let subagent_memory_store = agent.store().cloned();
    agent.set_sandbox_executor(sandbox_manager.clone());
    agent.set_default_skill_source(
        echo_agent::skills::external::loader::SkillFileSource::local(Some(local_sandbox.clone())),
    );
    install_eko_shell_policy(&mut agent, sandbox_manager.clone(), command_cells.clone());
    agent
        .tool_manager()
        .apply_script_execution_profile_resolver(script_execution_profile_resolver.clone());
    if let Some(instruction_snapshot) = instruction_snapshot.as_ref() {
        crate::unified_memory::apply_instruction_projection_snapshot(
            &mut agent,
            instruction_snapshot,
        )
        .await;
    }
    let project_message = crate::project::prompt::project_context_message(
        project_context.as_ref(),
        agent.config().get_token_limit(),
        sandbox_manager.name(),
    );
    agent.context().lock().await.replace_projection(
        crate::project::prompt::PROJECT_CONTEXT_PROJECTION,
        project_message,
    );
    configure_run_code_capability(&mut agent, run_code_available);
    agent.set_pre_model_context_projector(Some(std::sync::Arc::new(
        crate::turn_context::EkoContextProjector::new(
            crate::tasks::task_runtime::compact_context::task_runtime_projection_registry(),
            crate::turn_context::turn_prompt_context_registry(),
        )
        .with_command_cell_watches(command_cell_runtime.clone(), execution_scope.clone()),
    )));
    let cache_user_id = load_or_create_cache_user_id();
    agent.config_mut().set_cache_user_id(&cache_user_id);

    // Inject LlmCritic for self-verification. The critic scores the agent's
    // 原生最终回答候选；低于阈值（7.0）时注入反馈并继续原循环。
    // agent retries (up to verifier_max_retries=2).
    // The critic consumes the exact prepared transport used by the parent;
    // it never re-resolves global config or assumes Chat Completions.
    // Fail-open on errors (verify.rs:91-93) ensures the main flow is never
    // blocked if the critic LLM call fails.
    if let Some(prepared) = prepared_llm.as_ref() {
        agent.set_owned_critic(
            EKO_MODEL_CRITIC_OWNER,
            std::sync::Arc::new(
                echo_agent::agent::critic::LlmCritic::new(prepared.client.clone())
                    .with_pass_threshold(7.0)
                    .with_cache_user_id(cache_user_id.clone()),
            ),
        );
        agent.config_mut().set_verifier_enabled(true);
        tracing::info!(
            "main agent: Critic self-verification enabled (threshold=7.0, max_retries=2)"
        );
    }

    tracing::info!(
        has_llm_config = injected_llm_config.is_some(),
        model = %model,
        "main agent: registering default subagents with llm_config={}",
        injected_llm_config.as_ref().map(|c| c.model.as_str()).unwrap_or("NONE")
    );
    let model_consumers = register_default_subagents(
        &mut agent,
        app_config,
        SubagentRuntimeGeneration {
            model: model.to_string(),
            llm_config: injected_llm_config,
            llm_client: prepared_llm
                .as_ref()
                .map(|prepared| prepared.client.clone()),
            max_tokens,
            token_limit,
            thinking: prepared_llm
                .as_ref()
                .and_then(|prepared| prepared.thinking.clone()),
        },
        app_config.agent.tool_timeout_ms,
        max_tool_output_tokens,
        &cache_user_id,
        &discovered_subagents,
        subagent_prompt_compiler.clone(),
        subagent_registry,
        sandbox_manager,
        command_cells.clone(),
        script_execution_profile_resolver,
        run_code_available,
        subagent_memory_store,
        file_system.clone(),
        project_state_dir,
        params.working_dir.clone().or(subagent_project_root),
    )
    .await;
    crate::tasks::task_runtime::command_cells::install_watch_cell_tool(
        &mut agent,
        command_cell_runtime.clone(),
        execution_scope,
    );
    // 在发布Agent之前绑定原进程级Subagent配额，原执行owner持续保活。
    agent
        .set_subagent_admission(crate::tasks::task_runtime::executor::process_subagent_admission())
        .await;

    // Register default hooks
    register_default_hooks(&mut agent);

    // 普通Todo与运行控制使用原业务owner，不安装Framework默认内存图工具。
    if let Some(store) = &params.task_runtime_store {
        agent.add_tool(Box::new(
            crate::tasks::task_runtime::work_arrangement::WorkTodoUpdateTool::new(store.clone()),
        ));
        agent.add_tool(Box::new(
            crate::tasks::task_runtime::work_arrangement::WorkTodoListTool::new(store.clone()),
        ));
        agent.add_tool(Box::new(
            crate::tasks::task_runtime::task_tools::CheckRunStatusTool,
        ));
        agent.add_tool(Box::new(
            crate::tasks::task_runtime::task_tools::CancelRunTool,
        ));
    }

    Ok(CreatedAgent {
        agent,
        prompt_assembly,
        model_consumers,
        runtime_model,
        command_cell_runtime,
    })
}

/// Refresh every workspace-dependent context projection on an agent.
pub async fn refresh_dynamic_context(agent: &mut ReactAgent, root: Option<&std::path::Path>) {
    match crate::unified_memory::load_instruction_projection_strict(root) {
        Ok(snapshot) => {
            crate::unified_memory::apply_instruction_projection_snapshot(agent, &snapshot).await;
        }
        Err(error) => {
            tracing::warn!(%error, "failed to refresh instruction context projection");
        }
    }
    crate::project::prompt::refresh_project_context_projection(agent, root).await;
}

/// Fallible original-invocation preparation after its actual checkout cwd is
/// known. Callers must propagate this result before entering the first model.
/// No projection is changed until both file and command reads have settled.
pub async fn refresh_dynamic_context_with_file_system(
    agent: &mut ReactAgent,
    working_dir: Option<&std::path::Path>,
    local_state_dir: Option<&std::path::Path>,
    files: Arc<dyn echo_agent::tools::filesystem::FileSystem>,
    executor: Arc<dyn echo_agent::sandbox::SandboxExecutor>,
    resource_guards: Vec<echo_agent::tools::InvocationResourceGuard>,
) -> Result<(), String> {
    let prepared = prepare_dynamic_project_context(
        working_dir,
        local_state_dir,
        files,
        executor,
        resource_guards,
        agent.config().get_token_limit(),
    )
    .await?;
    prepared.publish_projections(agent).await;
    Ok(())
}

pub(crate) struct PreparedProjectContext {
    instructions: crate::unified_memory::InstructionProjectionSnapshot,
    project: Option<echo_agent::llm::types::Message>,
}

impl PreparedProjectContext {
    pub(crate) async fn publish_projections(self, agent: &mut ReactAgent) {
        crate::unified_memory::apply_instruction_projection_snapshot(agent, &self.instructions)
            .await;
        agent.context().lock().await.replace_projection(
            crate::project::prompt::PROJECT_CONTEXT_PROJECTION,
            self.project,
        );
    }

    pub(crate) fn projections(&self) -> Vec<echo_agent::compression::ContextProjection> {
        vec![
            self.instructions.projection(),
            echo_agent::compression::ContextProjection::replacing(
                crate::project::prompt::PROJECT_CONTEXT_PROJECTION,
                self.project.clone(),
            ),
        ]
    }

    /// Fresh default/Plugin Subagents share the original Domain-only renderer
    /// with these prepared project values, through one model projection slot.
    /// Strict reads already succeeded at the invocation's fallible entry. This
    /// immutable projection republishes those same facts after Execute resets
    /// or checkpoint restoration, preserving the original role root and using
    /// existing envelopes to replace older checkpoint facts without duplicates.
    pub(crate) async fn publish_for_fresh_subagent(self, agent: &mut ReactAgent) {
        agent
            .context()
            .lock()
            .await
            .apply_projections(&self.projections());
        agent.set_pre_model_context_projector(Some(Arc::new(self)));
    }
}

impl echo_agent::compression::PreModelContextProjector for PreparedProjectContext {
    fn project<'a>(
        &'a self,
        context: &'a echo_agent::compression::ProjectionContext,
    ) -> BoxFuture<'a, echo_agent::error::Result<Vec<echo_agent::compression::ContextProjection>>>
    {
        // No I/O or fallible preparation is deferred to the framework's
        // warning-only projector path. Its sole job is publishing read values.
        Box::pin(async move {
            let domain = crate::tasks::task_runtime::compact_context::TaskRuntimeContextProjector::domain_only(
                crate::tasks::task_runtime::compact_context::task_runtime_projection_registry(),
            );
            // The original Domain-only renderer reads its already-admitted,
            // fixed method from the same registry. It performs no file I/O.
            let mut projections =
                echo_agent::compression::PreModelContextProjector::project(&domain, context)
                    .await?;
            projections.extend(self.projections());
            Ok(projections)
        })
    }
}

pub(crate) async fn prepare_dynamic_project_context(
    working_dir: Option<&std::path::Path>,
    local_state_dir: Option<&std::path::Path>,
    files: Arc<dyn echo_agent::tools::filesystem::FileSystem>,
    executor: Arc<dyn echo_agent::sandbox::SandboxExecutor>,
    resource_guards: Vec<echo_agent::tools::InvocationResourceGuard>,
    model_window: usize,
) -> Result<PreparedProjectContext, String> {
    prepare_project_context_at_location(
        None,
        working_dir,
        local_state_dir,
        files,
        executor,
        resource_guards,
        model_window,
    )
    .await
}

/// 显式项目的根权威与实际cwd分开携带；raw补全不能被嵌套仓库重定向。
pub(crate) async fn prepare_project_context_at_location(
    project: Option<&std::path::Path>,
    working_dir: Option<&std::path::Path>,
    local_state_dir: Option<&std::path::Path>,
    files: Arc<dyn echo_agent::tools::filesystem::FileSystem>,
    executor: Arc<dyn echo_agent::sandbox::SandboxExecutor>,
    resource_guards: Vec<echo_agent::tools::InvocationResourceGuard>,
    model_window: usize,
) -> Result<PreparedProjectContext, String> {
    let project = project.map(std::path::Path::to_path_buf);
    let working_dir = working_dir.map(std::path::Path::to_path_buf);
    let local_state_dir = local_state_dir.map(std::path::Path::to_path_buf);
    let command_guards = resource_guards.clone();
    let (snapshot, mut context) = tokio::task::spawn_blocking(move || {
        let _physical_guards = resource_guards;
        crate::project::context::with_read_session(files.as_ref(), |files| {
            let root = project
                .as_deref()
                .or(working_dir.as_deref())
                .map(|path| {
                    crate::utils::find_project_root_with_file_system(path, files)
                        .map(|root| root.unwrap_or_else(|| path.to_path_buf()))
                })
                .transpose()?;
            let working_dir = crate::project::context::project_context_working_dir(
                root.as_deref(),
                working_dir.as_deref(),
            );
            let snapshot = crate::unified_memory::load_resolved_instruction_projection(
                working_dir.as_deref(),
                root.as_deref(),
                local_state_dir.as_deref(),
                files,
            )?;
            let context = root
                .as_deref()
                .map(|root| {
                    crate::project::context::load_project_context_with_file_system(root, files)
                })
                .transpose()?;
            Ok::<_, echo_agent::error::ReactError>((snapshot, context))
        })
    })
    .await
    .map_err(|error| format!("Project context preparation task failed: {error}"))?
    .map_err(|error| format!("Project context preparation failed: {error}"))?;
    if let Some(context) = context.as_mut() {
        crate::project::context::load_project_git_context(
            context,
            executor.as_ref(),
            command_guards,
        )
        .await
        .map_err(|error| error.to_string())?;
    }
    let message = crate::project::prompt::project_context_message(
        context.as_ref(),
        model_window,
        executor.name(),
    );
    Ok(PreparedProjectContext {
        instructions: snapshot,
        project: message,
    })
}

/// Echo在所有真实构造点移除框架的可选内存图默认值；不会改Framework公开能力。
pub(crate) fn remove_application_graph_tools(agent: &mut ReactAgent) {
    for name in [
        "task_create",
        "task_update",
        "task_list",
        "task_execute",
        "create_complex_task",
    ] {
        agent.remove_tool(name);
    }
}

/// 子角色保原能力上界，owner只从已校验的本次调用范围消费。
pub(crate) fn configure_subagent_work_tools(agent: &mut ReactAgent, readonly: bool) {
    remove_application_graph_tools(agent);
    // 仅替换原角色已具备的消息能力，不给root或不可通信角色增加入口。
    // Echo只有真实execution地址，Framework独立DAG的task_id定址不进入产品schema。
    if agent.tool_manager().get_tool("subagent_message").is_some() {
        agent.replace_tool(Box::new(
            echo_agent::subagent::SubagentMessageTool::invocations_only(),
        ));
    }
    agent.add_tool(Box::new(
        crate::tasks::task_runtime::work_arrangement::WorkTodoListTool::from_invocation(),
    ));
    if !readonly {
        agent.add_tool(Box::new(
            crate::tasks::task_runtime::work_arrangement::WorkTodoUpdateTool::from_invocation(),
        ));
    }
}

fn configure_run_code_capability(agent: &mut ReactAgent, available: bool) {
    if available {
        return;
    }
    if agent.remove_tool("run_code").is_some() {
        tracing::warn!(
            agent = %agent.model_name(),
            "run_code removed because no OS-level sandbox is available"
        );
    }
}

/// Register readonly subagents on the given agent.
///
/// Subagent definitions are **hot-loaded from `.md` files** (Sprint 6): project
/// scope `<root>/.echo/subagents/**/*.md` overrides user scope
/// `~/.echo/subagents/**/*.md`, which overrides the builtin defaults
/// compiled into the binary (`src/subagents/coding/*.md`). Editing a `.md`
/// prompt therefore takes effect on next agent build without recompiling.
///
/// 按原定义注册只读和writer角色。readonly与can_delegate分别控制能力与委派：
/// 声明可委派的只读角色仍由只读工厂装配，框架在原builder选择受限dispatch实例，
/// 不通过删除readonly开关或更换角色来放行。每次调用的工具正上界与深度仍由原scope收窄。
/// 领域方法继续来自原context/Skill，而不是由本注册函数另造运行权威。
#[allow(clippy::too_many_arguments)]
async fn register_default_subagents(
    agent: &mut ReactAgent,
    app_config: &EkoConfig,
    parent_generation: SubagentRuntimeGeneration,
    tool_timeout_ms: u64,
    max_tool_output_tokens: usize,
    cache_user_id: &str,
    subagents: &[crate::subagent_loader::SubagentDefinition],
    prompt_compiler: Arc<dyn SubagentPromptCompiler>,
    subagent_registry: Arc<echo_agent::subagent::SubagentRegistry>,
    sandbox_manager: Arc<dyn echo_agent::sandbox::SandboxExecutor>,
    command_cells: Arc<dyn echo_agent::tools::cell::CommandCellRegistry>,
    script_execution_profile_resolver: Arc<dyn echo_agent::tools::ScriptExecutionProfileResolver>,
    run_code_available: bool,
    memory_store: Option<Arc<dyn echo_agent::memory::Store>>,
    file_system: Arc<dyn echo_agent::tools::filesystem::FileSystem>,
    local_state_dir: Option<std::path::PathBuf>,
    default_cwd: Option<std::path::PathBuf>,
) -> AgentModelConsumers {
    #[cfg(test)]
    let fork_memory_stores = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let tool_output_artifacts = agent.tool_output_artifacts();
    let local_skill_source = agent.default_skill_source();
    // Child sessions retain the original physical owners. Their invocation
    // supplies a separate session/window identity; factories never open a DB.
    let conversation_store = agent.conversation_store().clone();
    let state_store = agent.state_store().clone();
    tracing::info!(
        count = subagents.len(),
        names = ?subagents.iter().map(|w| w.name.as_str()).collect::<Vec<_>>(),
        "Loaded subagent definitions from .md (project/user/builtin)"
    );

    struct BuiltSubagent {
        definition: echo_agent::subagent::SubagentDefinition,
        prompt_definition: crate::subagent_loader::SubagentDefinition,
        handle: crate::agent_handle::AgentHandle,
        fork_factory: Arc<dyn AgentFactory>,
        readonly: bool,
        isolate_worktree: bool,
        isolate_workspace: bool,
        has_team: bool,
        can_delegate: bool,
        inherits_parent_model: bool,
        tags: Vec<String>,
    }

    let inherited_generation = Arc::new(tokio::sync::RwLock::new(parent_generation.clone()));
    let disabled_tools_projection = Arc::new(tokio::sync::RwLock::new(None));
    let default_subagent_permissions = DefaultSubagentPermissions::default();
    let mut built_subagents: Vec<BuiltSubagent> = Vec::with_capacity(subagents.len());
    for subagent_def in subagents {
        // Sprint 9: register BOTH readonly and writer subagents. Readonly subagents
        // get the readonly tool subset (physical no-write enforcement); writer
        // subagents get the full tool set (shell/file/git) and run inside an
        // isolated git worktree when `isolate_worktree` is set (Sprint 8 wiring).
        // TaskRuntime may run disjoint exact owners concurrently; every writer
        // still gets a separate checkout and a reviewed integration boundary.
        let model_binding = subagent_model_binding(
            subagent_def.model.as_deref(),
            subagent_def.thinking.as_deref(),
            app_config,
            &parent_generation,
            &inherited_generation,
        );
        let initial_generation = model_binding.snapshot().await;
        let max_iterations = subagent_def.max_turns.unwrap_or(0);
        let isolation = crate::subagent_loader::subagent_isolation(subagent_def);
        // Per-subagent thinking: an explicit role spec wins; otherwise the
        // generation's (inherited parent or registration-time fixed) thinking.
        let initial_thinking =
            subagent_build_thinking(subagent_def.thinking.as_deref(), &initial_generation);
        let build_result = if subagent_def.readonly {
            build_readonly_subagent_agent(
                &subagent_def.name,
                &subagent_def.system_prompt,
                &initial_generation.model,
                initial_generation.llm_config.clone(),
                initial_generation.llm_client.clone(),
                initial_generation.max_tokens,
                initial_generation.token_limit,
                initial_thinking,
                tool_timeout_ms,
                max_tool_output_tokens,
                cache_user_id,
                max_iterations,
                subagent_def.can_delegate,
                prompt_compiler.clone(),
                subagent_registry.clone(),
                sandbox_manager.clone(),
                command_cells.clone(),
                memory_store.clone(),
                file_system.clone(),
            )
        } else {
            build_writer_subagent_agent(
                &subagent_def.name,
                &subagent_def.system_prompt,
                &initial_generation.model,
                initial_generation.llm_config.clone(),
                initial_generation.llm_client.clone(),
                initial_generation.max_tokens,
                initial_generation.token_limit,
                initial_thinking,
                tool_timeout_ms,
                max_tool_output_tokens,
                cache_user_id,
                max_iterations,
                subagent_def.can_delegate,
                prompt_compiler.clone(),
                subagent_registry.clone(),
                sandbox_manager.clone(),
                command_cells.clone(),
                script_execution_profile_resolver.clone(),
                run_code_available,
                memory_store.clone(),
                file_system.clone(),
            )
        };
        match build_result {
            Ok(mut subagent) => {
                if let Some(store) = conversation_store.as_ref() {
                    subagent.set_conversation_store(store.clone());
                }
                if let Some(store) = state_store.as_ref() {
                    subagent.set_state_store(store.clone());
                }
                // Readonly is a capability projection, not a local target.
                subagent.set_sandbox_executor(sandbox_manager.clone());
                subagent.tool_manager().set_native_execution_admission(Some(
                    crate::tasks::task_runtime::executor::process_execution_governor()
                        .native_shell_admission(),
                ));
                subagent.set_default_skill_source(local_skill_source.clone());
                let disabled_tools: std::collections::HashSet<String> = disabled_tools_projection
                    .read()
                    .await
                    .clone()
                    .unwrap_or_default();
                subagent.set_disabled_tools(
                    (!disabled_tools.is_empty()).then_some(disabled_tools.clone()),
                );
                let capabilities = ToolCapabilitySnapshot::from_definitions(
                    &subagent.tool_definitions(),
                    &disabled_tools,
                );
                let compiled_system = prompt_compiler.compile_system(&SubagentSystemPromptInput {
                    actor: echo_agent::subagent::PromptActor::Subagent,
                    name: &subagent_def.name,
                    description: &subagent_def.description,
                    role_prompt: &subagent_def.system_prompt,
                    capabilities: &capabilities,
                    boundary: SubagentExecutionBoundary {
                        access: if subagent_def.readonly {
                            SubagentAccessMode::ReadOnly
                        } else {
                            SubagentAccessMode::Write
                        },
                        isolation,
                        can_delegate: subagent_def.can_delegate,
                    },
                });
                subagent.replace_system_prompt(compiled_system.system_prompt);
                subagent.set_tool_output_artifacts(tool_output_artifacts.clone());
                let subagent_handle = crate::agent_handle::AgentHandle::new(subagent);

                let mut builder = SubagentBuilder::new(&subagent_def.name)
                    .description(&subagent_def.description)
                    .fork_mode();
                if subagent_def.readonly {
                    builder = builder.read_only();
                }
                if let Some(path) = subagent_def
                    .source
                    .strip_prefix("project:")
                    .or_else(|| subagent_def.source.strip_prefix("user:"))
                {
                    builder = builder.custom(path);
                }
                // Sprint 8/9: honor the frontmatter `worktree: true` flag (only
                // set for non-readonly writers; readonly subagents have it cleared
                // by the loader since they don't mutate files). This makes the
                // framework's dispatch_fork create an isolated worktree for the
                // writer (eko-fork-<label> branch).
                if subagent_def.isolate_worktree {
                    builder = builder.isolation("worktree");
                }
                // Sprint 10: honor the frontmatter `workspace: true` flag for
                // data/research subagents (per-subagent tmpdir, disjoint outputs).
                // Loader clears it when worktree is active (mutually exclusive).
                if subagent_def.isolate_workspace {
                    builder = builder.isolation("workspace");
                }
                // Sprint 11: if this .md declares a team (team_strategy +
                // manager + subagent team members), override execution_mode to Team and
                // attach the TeamSpec. dispatch_team resolves the named
                // manager/subagents from the registry at dispatch time.
                if let Some(spec) = subagent_def.team.clone() {
                    builder = builder.team(spec);
                }
                if let Some(ref m) = subagent_def.model {
                    builder = builder.model(m);
                }
                // 目录定义同样表达"未声明 = 不限"：显式写入 `usize::MAX`，
                // 避免注册信息（以及任何按定义构建的消费者）回落到框架 builder 的
                // 有限默认值上。
                builder = builder.max_iterations(subagent_def.max_turns.unwrap_or(usize::MAX));
                // Optional per-Subagent execution timeout. None keeps the
                // framework default.
                if let Some(timeout_secs) = subagent_def.timeout_secs {
                    builder = builder.timeout(timeout_secs);
                }
                if subagent_def.is_background {
                    builder = builder.background().tag("background");
                }
                if subagent_def.can_delegate {
                    builder = builder.can_delegate();
                }
                builder = builder.tag(format!("prompt_source:{}", subagent_def.source));
                builder = builder.tag(if subagent_def.readonly {
                    "capability:readonly"
                } else {
                    "capability:writer"
                });
                builder = builder.tag(if subagent_def.isolate_worktree {
                    "isolation:worktree"
                } else if subagent_def.isolate_workspace {
                    "isolation:workspace"
                } else {
                    "isolation:context"
                });
                for tag in &subagent_def.tags {
                    builder = builder.tag(tag);
                }
                let def = builder.build();
                let factory_def = subagent_def.clone();
                let factory_model_binding = model_binding.clone();
                let factory_cache_user_id = cache_user_id.to_string();
                let factory_sandbox_manager = sandbox_manager.clone();
                let factory_command_cells = command_cells.clone();
                let factory_script_execution_profile_resolver =
                    script_execution_profile_resolver.clone();
                let factory_tool_output_artifacts = tool_output_artifacts.clone();
                let factory_prompt_compiler = prompt_compiler.clone();
                let factory_subagent_registry = Arc::new(subagent_registry.for_cached_agent());
                #[cfg(test)]
                let factory_fork_memory_stores = fork_memory_stores.clone();
                let factory_memory_store = memory_store.clone();
                let factory_file_system = file_system.clone();
                let factory_local_skill_source = local_skill_source.clone();
                let factory_state_dir = local_state_dir.clone();
                let factory_conversation_store = conversation_store.clone();
                let factory_state_store = state_store.clone();
                let factory_default_cwd = default_cwd.clone();
                let factory_disabled_tools = Arc::clone(&disabled_tools_projection);
                let factory_permissions = default_subagent_permissions.clone();
                let fork_factory = Arc::new(FnAgentFactory::new(
                    move || -> BoxFuture<'static, echo_agent::error::Result<Box<dyn Agent>>> {
                        let subagent_def = factory_def.clone();
                        let model_binding = factory_model_binding.clone();
                        let cache_user_id = factory_cache_user_id.clone();
                        let sandbox_manager = factory_sandbox_manager.clone();
                        let command_cells = factory_command_cells.clone();
                        let script_execution_profile_resolver =
                            factory_script_execution_profile_resolver.clone();
                        let tool_output_artifacts = factory_tool_output_artifacts.clone();
                        let prompt_compiler = factory_prompt_compiler.clone();
                        let subagent_registry = factory_subagent_registry.clone();
                        #[cfg(test)]
                        let fork_memory_stores = factory_fork_memory_stores.clone();
                        let memory_store = factory_memory_store.clone();
                        let file_system = factory_file_system.clone();
                        let local_skill_source = factory_local_skill_source.clone();
                        let local_state_dir = factory_state_dir.clone();
                        let conversation_store = factory_conversation_store.clone();
                        let state_store = factory_state_store.clone();
                        let default_cwd = factory_default_cwd.clone();
                        let disabled_tools = Arc::clone(&factory_disabled_tools);
                        let permissions = factory_permissions.clone();
                        Box::pin(async move {
                            let model_generation = model_binding.snapshot().await;
                            let max_iterations = subagent_def.max_turns.unwrap_or(0);
                            // Re-resolve per fork build: role spec wins, else the
                            // snapshotted generation thinking (Inherit tracks the
                            // parent's hot-swaps, Fixed stays registration-time).
                            let thinking = subagent_build_thinking(
                                subagent_def.thinking.as_deref(),
                                &model_generation,
                            );
                            let catalog_registry = subagent_registry.clone();
                            let mut subagent = if subagent_def.readonly {
                                build_readonly_subagent_agent(
                                    &subagent_def.name,
                                    &subagent_def.system_prompt,
                                    &model_generation.model,
                                    model_generation.llm_config,
                                    model_generation.llm_client,
                                    model_generation.max_tokens,
                                    model_generation.token_limit,
                                    thinking,
                                    tool_timeout_ms,
                                    max_tool_output_tokens,
                                    &cache_user_id,
                                    max_iterations,
                                    subagent_def.can_delegate,
                                    prompt_compiler.clone(),
                                    subagent_registry,
                                    sandbox_manager.clone(),
                                    command_cells,
                                    memory_store,
                                    file_system.clone(),
                                )?
                            } else {
                                build_writer_subagent_agent(
                                    &subagent_def.name,
                                    &subagent_def.system_prompt,
                                    &model_generation.model,
                                    model_generation.llm_config,
                                    model_generation.llm_client,
                                    model_generation.max_tokens,
                                    model_generation.token_limit,
                                    thinking,
                                    tool_timeout_ms,
                                    max_tool_output_tokens,
                                    &cache_user_id,
                                    max_iterations,
                                    subagent_def.can_delegate,
                                    prompt_compiler.clone(),
                                    subagent_registry,
                                    sandbox_manager.clone(),
                                    command_cells,
                                    script_execution_profile_resolver,
                                    run_code_available,
                                    memory_store,
                                    file_system.clone(),
                                )?
                            };
                            if let Some(store) = conversation_store {
                                subagent.set_conversation_store(store);
                            }
                            if let Some(store) = state_store {
                                subagent.set_state_store(store);
                            }
                            subagent.set_sandbox_executor(sandbox_manager.clone());
                            subagent.tool_manager().set_native_execution_admission(Some(
                                crate::tasks::task_runtime::executor::process_execution_governor()
                                    .native_shell_admission(),
                            ));
                            subagent.set_default_skill_source(local_skill_source);
                            let disabled_tools: std::collections::HashSet<String> =
                                disabled_tools.read().await.clone().unwrap_or_default();
                            subagent.set_disabled_tools(
                                (!disabled_tools.is_empty()).then_some(disabled_tools.clone()),
                            );
                            let capabilities = ToolCapabilitySnapshot::from_definitions(
                                &subagent.tool_definitions(),
                                &disabled_tools,
                            );
                            let compiled_system =
                                prompt_compiler.compile_system(&SubagentSystemPromptInput {
                                    actor: echo_agent::subagent::PromptActor::Subagent,
                                    name: &subagent_def.name,
                                    description: &subagent_def.description,
                                    role_prompt: &subagent_def.system_prompt,
                                    capabilities: &capabilities,
                                    boundary: SubagentExecutionBoundary {
                                        access: if subagent_def.readonly {
                                            SubagentAccessMode::ReadOnly
                                        } else {
                                            SubagentAccessMode::Write
                                        },
                                        isolation: crate::subagent_loader::subagent_isolation(
                                            &subagent_def,
                                        ),
                                        can_delegate: subagent_def.can_delegate,
                                    },
                                });
                            subagent.replace_system_prompt(compiled_system.system_prompt);
                            subagent.set_tool_output_artifacts(tool_output_artifacts);
                            if subagent_def.can_delegate {
                                let definitions = catalog_registry.list_available().await;
                                subagent.sync_subagent_dispatch_catalog(&definitions);
                            }
                            #[cfg(test)]
                            if let Some(store) = subagent.store() {
                                fork_memory_stores
                                    .lock()
                                    .await
                                    .push((subagent_def.name.clone(), Arc::downgrade(store)));
                            }
                            Ok(boxed_project_agent_with_default_permissions(
                                crate::agent_handle::AgentHandle::new(subagent),
                                file_system,
                                sandbox_manager,
                                local_state_dir,
                                default_cwd,
                                Some(permissions),
                            )
                            .await)
                        })
                    },
                )) as Arc<dyn AgentFactory>;
                built_subagents.push(BuiltSubagent {
                    definition: def,
                    prompt_definition: subagent_def.clone(),
                    handle: subagent_handle,
                    fork_factory,
                    readonly: subagent_def.readonly,
                    isolate_worktree: subagent_def.isolate_worktree,
                    isolate_workspace: subagent_def.isolate_workspace,
                    has_team: subagent_def.team.is_some(),
                    can_delegate: subagent_def.can_delegate,
                    inherits_parent_model: subagent_def.model.is_none(),
                    tags: subagent_def.tags.clone(),
                });
            }
            Err(err) => tracing::warn!(
                subagent = %subagent_def.name,
                readonly = subagent_def.readonly,
                error = %err,
                "Failed to build default subagent"
            ),
        }
    }

    // Register every subagent on the primary agent.
    for built in &built_subagents {
        agent.register_subagent_with_definition(
            built.definition.clone(),
            boxed_project_agent_with_default_permissions(
                built.handle.clone(),
                file_system.clone(),
                sandbox_manager.clone(),
                local_state_dir.clone(),
                default_cwd.clone(),
                Some(default_subagent_permissions.clone()),
            )
            .await,
        );
        agent.register_subagent_factory(built.definition.clone(), built.fork_factory.clone());
        tracing::info!(
            subagent = %built.definition.name,
            readonly = built.readonly,
            isolate_worktree = built.isolate_worktree,
            isolate_workspace = built.isolate_workspace,
            has_team = built.has_team,
            tags = ?built.tags,
            "registered default subagent"
        );
    }
    let registered_definitions = subagent_registry.list_available().await;
    for built in &built_subagents {
        if built.can_delegate {
            built
                .handle
                .write(|subagent| {
                    subagent.sync_subagent_dispatch_catalog(&registered_definitions);
                })
                .await;
        }
    }
    let inherited_factories = built_subagents
        .iter()
        .filter(|built| built.inherits_parent_model)
        .map(|built| InheritedSubagentFactory {
            definition: built.definition.clone(),
            handle: built.handle.clone(),
            factory: built.fork_factory.clone(),
        })
        .collect();
    let prompt_publications = built_subagents
        .iter()
        .map(|built| SubagentPromptPublication {
            definition: built.prompt_definition.clone(),
            handle: built.handle.clone(),
            compiler: prompt_compiler.clone(),
        })
        .collect();
    AgentModelConsumers {
        inherited_generation,
        registry: subagent_registry,
        inherited_factories: Arc::new(inherited_factories),
        prompt_publications: Arc::new(prompt_publications),
        prompt_compiler,
        disabled_tools_projection,
        default_subagent_permissions,
        #[cfg(test)]
        fork_memory_stores,
    }
}

/// Build a **writer** subagent (Sprint 9): same as the readonly subagent
/// but with full write tools (shell/file/git) instead of the readonly subset.
/// Used for `Implementation`/`Debugging` tasks that route to Fork subagents in
/// isolated git worktrees. TaskRuntime runs disjoint exact owners concurrently,
/// while overlapping or unknown ownership is split into separate write waves.
#[allow(clippy::too_many_arguments)]
fn build_writer_subagent_agent(
    name: &str,
    prompt: &str,
    model: &str,
    llm_config: Option<LlmConfig>,
    mut llm_client: Option<Arc<dyn LlmClient>>,
    max_tokens: Option<u32>,
    token_limit: usize,
    thinking: Option<echo_agent::llm::ThinkingConfig>,
    tool_timeout_ms: u64,
    max_tool_output_tokens: usize,
    cache_user_id: &str,
    max_iterations: usize,
    can_delegate: bool,
    prompt_compiler: Arc<dyn SubagentPromptCompiler>,
    subagent_registry: Arc<echo_agent::subagent::SubagentRegistry>,
    sandbox_manager: Arc<dyn echo_agent::sandbox::SandboxExecutor>,
    command_cells: Arc<dyn echo_agent::tools::cell::CommandCellRegistry>,
    script_execution_profile_resolver: Arc<dyn echo_agent::tools::ScriptExecutionProfileResolver>,
    run_code_available: bool,
    memory_store: Option<Arc<dyn echo_agent::memory::Store>>,
    file_system: Arc<dyn echo_agent::tools::filesystem::FileSystem>,
) -> std::result::Result<ReactAgent, echo_agent::error::ReactError> {
    // Mirror build_readonly_subagent_agent, but OMIT `.readonly_tools()` → the
    // default `readonly_tools: false` triggers `register_all_tools`, giving the
    // writer shell/file/git write capability. Isolation is enforced physically
    // by the worktree (Sprint 8): the subagent's working_dir is bound to its own
    // worktree checkout, so writes can't reach the main workspace even though
    // the tools could.
    // `file_system` 会在 builder 链里被消费，先取出路径命名空间事实。
    let paths_are_native = file_system.paths_are_native();
    let mut builder = ReactAgentBuilder::new()
        .model(model)
        .name(name)
        .system_prompt(prompt)
        .enable_tools()
        .file_system(file_system)
        .auto_project_rules(false)
        // NO .readonly_tools() → full tool set (write capability).
        .register_subagent_message_tools()
        .token_limit(token_limit)
        .visibility_horizon(eko_visibility_horizon(token_limit))
        .max_tool_output_tokens(max_tool_output_tokens)
        .max_tokens(max_tokens.or(Some(DEFAULT_MAX_TOKENS)))
        .temperature(None)
        .tool_execution(echo_agent::tools::ToolExecutionConfig {
            timeout_ms: tool_timeout_ms,
            ..Default::default()
        })
        // 与主智能体共享同一进程级 registry；cell 自身通过同一个 sandbox
        // executor 执行，不会从前台策略静默降级为宿主机直连。
        .command_cells(command_cells.clone());

    builder = with_remote_content_search(builder, paths_are_native, sandbox_manager.clone());

    // Share the parent's workspace memory store. Without one the Subagent
    // runs without memory tools — the framework default would open an empty
    // `memory_path` that always fails its authority lease.
    if let Some(store) = memory_store {
        builder = builder.store(store);
    }

    // `0` = 不限轮数。必须显式写成 `usize::MAX`：若在这里跳过设置，
    // `ReactAgentBuilder` 的默认 10 轮会让未声明 `max_turns` 的角色在第 10 次
    // 迭代后以 `MaxIterationsExceeded` 终止（Subagent 与主 Agent 一样应当持续
    // 工作到完成或被取消）。
    builder = builder.max_iterations(if max_iterations == 0 {
        usize::MAX
    } else {
        max_iterations
    });

    if can_delegate {
        // Role capability is static. The original invocation's bound policy
        // controls current depth/visibility; consulting today's GUI default
        // here would break simultaneous old/new runs with different limits.
        builder = builder
            .enable_subagent()
            .subagent_registry(subagent_registry)
            .subagent_prompt_compiler(prompt_compiler)
            .register_agent_dispatch_tool();
    }

    let has_llm_config = llm_config.is_some();
    if let Some(config) = llm_config {
        tracing::info!(
            subagent_name = name,
            model = %config.model,
            has_auth = !config.api_key.is_empty(),
            "writer subagent: injecting LlmConfig"
        );
        builder = match llm_client.take() {
            Some(client) => builder.configured_llm_client(client, config),
            None => builder.llm_config(config),
        };
    } else {
        // No model configured is a supported first-run state; the parent
        // already emits the single "Starting without an LLM" INFO. Keep this
        // per-subagent note at debug so N subagents don't spam WARN for it.
        tracing::debug!(
            subagent_name = name,
            "writer subagent: no LlmConfig — will follow the first configured model"
        );
    }

    let mut subagent = builder.build()?;
    configure_subagent_work_tools(&mut subagent, false);
    crate::tasks::task_runtime::compact_context::install_domain_context_projection(&mut subagent);
    subagent.set_sandbox_executor(sandbox_manager.clone());
    install_eko_shell_policy(&mut subagent, sandbox_manager, command_cells);
    subagent
        .tool_manager()
        .apply_script_execution_profile_resolver(script_execution_profile_resolver);
    if let Some(client) = llm_client {
        subagent.set_llm_client(client);
    }
    // Per-subagent reasoning depth: role spec or inherited parent generation
    // thinking, applied to every chat request this subagent issues.
    subagent.set_thinking(thinking);
    configure_run_code_capability(&mut subagent, run_code_available);
    let has_client = subagent.llm_client().is_some();
    tracing::info!(
        subagent_name = name,
        has_llm_config,
        has_llm_client = has_client,
        model = %subagent.model_name(),
        "writer subagent built: LLM client status (full write tools)"
    );
    subagent.config_mut().set_cache_user_id(cache_user_id);
    Ok(subagent)
}

fn install_eko_shell_policy(
    agent: &mut ReactAgent,
    sandbox_manager: Arc<dyn echo_agent::sandbox::SandboxExecutor>,
    command_cells: Arc<dyn echo_agent::tools::cell::CommandCellRegistry>,
) {
    agent.tool_manager().set_native_execution_admission(Some(
        crate::tasks::task_runtime::executor::process_execution_governor().native_shell_admission(),
    ));
    // EKO is a local personal assistant. The application PermissionService is
    // the authority for automatic tool policy; retaining the framework's
    // generic fixed whitelist here would reject harmless full-auto commands
    // after permission had already been granted. The framework default stays
    // strict for other embedders, while EKO still keeps the shell tool's
    // dangerous blocklist and explicit-approval classifications.
    agent.replace_tool(Box::new(
        echo_agent::tools::shell::ShellTool::new()
            .with_command_policy(Arc::new(crate::permission::EkoCommandPolicy))
            .with_sandbox(sandbox_manager)
            .with_cell_launcher(command_cells),
    ));
}

/// 把 `grep` 的内容搜索接到项目实际所在的执行环境。
///
/// 只在本机原生命名空间之外注入：本机文件系统必须保持 `None`，否则框架会把
/// 一次本机遍历改走远端命令，行为与未接入接缝时不再逐字一致。Subagent 与
/// 主 Agent 共享同一注入规则，否则同一 SSH 会话里不同角色的 `grep` 会走两条
/// 语义不同（虽然结果应相同）的路径。
fn with_remote_content_search(
    builder: ReactAgentBuilder,
    paths_are_native: bool,
    executor: Arc<dyn echo_agent::sandbox::SandboxExecutor>,
) -> ReactAgentBuilder {
    if paths_are_native {
        return builder;
    }
    builder.content_search_provider(Some(Arc::new(crate::terminal::RemoteContentSearch::new(
        executor,
    ))))
}

#[allow(clippy::too_many_arguments)]
fn build_readonly_subagent_agent(
    name: &str,
    prompt: &str,
    model: &str,
    llm_config: Option<LlmConfig>,
    mut llm_client: Option<Arc<dyn LlmClient>>,
    max_tokens: Option<u32>,
    token_limit: usize,
    thinking: Option<echo_agent::llm::ThinkingConfig>,
    tool_timeout_ms: u64,
    max_tool_output_tokens: usize,
    cache_user_id: &str,
    max_iterations: usize,
    can_delegate: bool,
    prompt_compiler: Arc<dyn SubagentPromptCompiler>,
    subagent_registry: Arc<echo_agent::subagent::SubagentRegistry>,
    sandbox_manager: Arc<dyn echo_agent::sandbox::SandboxExecutor>,
    command_cells: Arc<dyn echo_agent::tools::cell::CommandCellRegistry>,
    memory_store: Option<Arc<dyn echo_agent::memory::Store>>,
    file_system: Arc<dyn echo_agent::tools::filesystem::FileSystem>,
) -> std::result::Result<ReactAgent, echo_agent::error::ReactError> {
    // `file_system` 会在 builder 链里被消费，先取出路径命名空间事实。
    let paths_are_native = file_system.paths_are_native();
    let mut builder = ReactAgentBuilder::new()
        .model(model)
        .name(name)
        .system_prompt(prompt)
        .enable_tools()
        .file_system(file_system)
        .auto_project_rules(false)
        // 工具快照落实只读；合法后代委派由框架受限实例继续承接同一调用上界。
        .readonly_tools()
        // In-tree communication tools: report/escalate to the run driver and
        // queue-only sibling messaging (uplink read from ToolContext).
        .register_subagent_message_tools()
        .token_limit(token_limit)
        .visibility_horizon(eko_visibility_horizon(token_limit))
        .max_tool_output_tokens(max_tool_output_tokens)
        .max_tokens(max_tokens.or(Some(DEFAULT_MAX_TOKENS)))
        .temperature(None)
        .tool_execution(echo_agent::tools::ToolExecutionConfig {
            timeout_ms: tool_timeout_ms,
            ..Default::default()
        })
        // Read-only Subagents cannot launch shell work, but may inspect command
        // cells already owned by their invocation scope.
        .command_cells(command_cells);

    builder = with_remote_content_search(builder, paths_are_native, sandbox_manager);

    // Share the parent's workspace memory store. Without one the Subagent
    // runs without memory tools — the framework default would open an empty
    // `memory_path` that always fails its authority lease.
    if let Some(store) = memory_store {
        builder = builder.store(store);
    }

    // 见 `build_writer_subagent_agent`：`0` = 不限轮数，显式落成 `usize::MAX`，
    // 不回落到框架默认的 10 轮。
    builder = builder.max_iterations(if max_iterations == 0 {
        usize::MAX
    } else {
        max_iterations
    });

    if can_delegate {
        // Keep the role menu reusable across bound limits 1/2/3. Runtime
        // invocation scope, not a global factory flag, authorizes descendants.
        builder = builder
            .enable_subagent()
            .subagent_registry(subagent_registry)
            .subagent_prompt_compiler(prompt_compiler)
            .register_agent_dispatch_tool();
    }

    let has_llm_config = llm_config.is_some();
    if let Some(config) = llm_config {
        tracing::info!(
            subagent_name = name,
            model = %config.model,
            has_auth = !config.api_key.is_empty(),
            "subagent: injecting LlmConfig"
        );
        builder = match llm_client.take() {
            Some(client) => builder.configured_llm_client(client, config),
            None => builder.llm_config(config),
        };
    } else {
        // No model configured is a supported first-run state; see the writer
        // builder note — keep the per-subagent line at debug.
        tracing::debug!(
            subagent_name = name,
            "subagent: no LlmConfig — will follow the first configured model"
        );
    }

    let mut subagent = builder.build()?;
    configure_subagent_work_tools(&mut subagent, true);
    crate::tasks::task_runtime::compact_context::install_domain_context_projection(&mut subagent);
    if let Some(client) = llm_client {
        subagent.set_llm_client(client);
    }
    // Per-subagent reasoning depth: role spec or inherited parent generation
    // thinking, applied to every chat request this subagent issues.
    subagent.set_thinking(thinking);
    let has_client = subagent.llm_client().is_some();
    tracing::info!(
        subagent_name = name,
        has_llm_config,
        has_llm_client = has_client,
        model = %subagent.model_name(),
        "subagent built: LLM client status"
    );
    subagent.config_mut().set_cache_user_id(cache_user_id);
    Ok(subagent)
}

#[cfg(test)]
mod current_source_factory_tests {
    use super::*;
    use echo_agent::agent::{Agent, AgentEvent};
    use futures::StreamExt;

    #[tokio::test]
    async fn explicit_data_root_trace_uses_its_sql_owner_and_preserves_injection()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let data_root = root.path().join("data");
        let project = root.path().join("project");
        std::fs::create_dir_all(&data_root)?;
        std::fs::create_dir_all(&project)?;
        let params = AgentCreateParams {
            workspace_data_root: Some(data_root.clone()),
            working_dir: Some(project.clone()),
            ..Default::default()
        };
        let created = create_agent_with_diagnostics(&params, &EkoConfig::default())
            .await
            .map_err(anyhow::Error::msg)?;
        let trace = created
            .agent
            .run_store()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("trace store missing"))?;
        trace
            .save(echo_agent::trace::Run {
                run_id: "owner-probe".into(),
                parent_run_id: None,
                agent_name: "trace-owner".into(),
                model: "fixture".into(),
                provider: None,
                turn_id: None,
                execution_id: None,
                session_id: "trace-owner".into(),
                status: echo_agent::trace::RunStatus::Running,
                input: "isolated trace".into(),
                events: Vec::new(),
                final_output: None,
                error: None,
                token_usage: Default::default(),
                timings: Default::default(),
                started_at: chrono::Utc::now(),
                finished_at: None,
            })
            .await?;
        let (state_root, database, _) = resolve_memory_database(Some(&data_root))?;
        let scope = echo_agent::trace::SqliteRunStore::scope_for(&database);
        let stored = database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT scope_id FROM echo_agent_trace_run WHERE trace_run_id='owner-probe'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))
        })?;
        assert_eq!(stored, scope);
        assert_eq!(
            state_root,
            crate::workspace::layout::WorkspaceLayout::state_dir(&data_root)
        );
        assert!(
            !crate::workspace::layout::WorkspaceLayout::state_dir(&project)
                .join("state.sqlite")
                .exists(),
            "working project overrode explicit product data root"
        );
        created.model_consumers.retire_registry_entries().await;
        let custom = Arc::new(echo_agent::trace::InMemoryRunStore::new())
            as Arc<dyn echo_agent::trace::RunStore>;
        let mut explicit = params;
        explicit.run_store = Some(custom.clone());
        let injected = create_agent_with_diagnostics(&explicit, &EkoConfig::default())
            .await
            .map_err(anyhow::Error::msg)?;
        assert!(
            injected
                .agent
                .run_store()
                .is_some_and(|store| Arc::ptr_eq(store, &custom))
        );
        injected.model_consumers.retire_registry_entries().await;
        Ok(())
    }

    #[test]
    fn corrupt_explicit_root_trace_database_fails_closed() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let state_root = crate::workspace::layout::WorkspaceLayout::state_dir(root.path());
        std::fs::create_dir_all(&state_root)?;
        let database = state_root.join("state.sqlite");
        std::fs::write(&database, b"invalid SQL trace authority")?;
        let error = match default_trace_store(&AgentCreateParams {
            workspace_data_root: Some(root.path().to_path_buf()),
            ..Default::default()
        }) {
            Ok(_) => return Err(anyhow::anyhow!("corrupt trace authority silently accepted")),
            Err(error) => error,
        };
        assert!(error.contains("trace business database unavailable"));
        assert_eq!(std::fs::read(database)?, b"invalid SQL trace authority");
        Ok(())
    }

    #[tokio::test]
    async fn factory_registry_retires_after_started_invocation_releases_resources()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let created = create_agent_with_diagnostics(
            &AgentCreateParams {
                working_dir: Some(root.path().to_path_buf()),
                conversation_id: Some("registry-retirement".into()),
                ..Default::default()
            },
            &EkoConfig::default(),
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let primary_tools = Arc::downgrade(created.agent.tool_manager());
        let primary_hooks = Arc::downgrade(created.agent.hook_registry());
        let primary_context = Arc::downgrade(created.agent.context());
        let primary_executor = Arc::downgrade(created.agent.subagent_executor());
        let inherited_factories = Arc::downgrade(&created.model_consumers.inherited_factories);
        let prompt_publications = Arc::downgrade(&created.model_consumers.prompt_publications);
        let mut child_owners = Vec::new();
        for publication in created.model_consumers.prompt_publications.iter() {
            let name = publication.definition.name.clone();
            let owners = publication
                .handle
                .read(|agent| {
                    (
                        Arc::downgrade(agent.tool_manager()),
                        Arc::downgrade(agent.hook_registry()),
                        Arc::downgrade(agent.subagent_registry()),
                        Arc::downgrade(agent.context()),
                        Arc::downgrade(agent.subagent_executor()),
                    )
                })
                .await;
            child_owners.push((name, Arc::downgrade(publication.handle.inner()), owners));
        }
        let registry = created.agent.subagent_registry().clone();
        let weak_registry = Arc::downgrade(&registry);
        let selected = created
            .agent
            .store()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("selected memory missing"))?;
        let weak_memory = Arc::downgrade(&selected);
        let name = registry
            .list_available()
            .await
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("default factory missing"))?
            .name;
        let running = registry
            .get_agent(&name)
            .await
            .ok_or_else(|| anyhow::anyhow!("factory invocation did not start"))?;
        drop(selected);
        // This call models the original lifecycle after its accepted work
        // drains; the test retains one returned instance as an actual reader.
        created.model_consumers.retire_registry_entries().await;
        drop(registry);
        drop(created);
        assert!(
            weak_memory.upgrade().is_some(),
            "started invocation lost its resource owner"
        );
        assert_eq!(running.name(), name);
        drop(running);
        eprintln!(
            "factory owner counts after retirement: registry={} selected_memory={} primary_tools={} primary_hooks={} primary_context={} primary_executor={} inherited_factories={} prompt_publications={}",
            weak_registry.strong_count(),
            weak_memory.strong_count(),
            primary_tools.strong_count(),
            primary_hooks.strong_count(),
            primary_context.strong_count(),
            primary_executor.strong_count(),
            inherited_factories.strong_count(),
            prompt_publications.strong_count()
        );
        for (name, handle, (tools, hooks, registry, context, executor)) in child_owners {
            eprintln!(
                "default child {name} owner counts: handle={} tools={} hooks={} registry={} context={} executor={}",
                handle.strong_count(),
                tools.strong_count(),
                hooks.strong_count(),
                registry.strong_count(),
                context.strong_count(),
                executor.strong_count()
            );
        }

        assert!(
            weak_registry.upgrade().is_none(),
            "retired registry retained a factory/agent cycle"
        );
        assert!(
            weak_memory.upgrade().is_none(),
            "retired factory retained the selected SQL owner"
        );
        Ok(())
    }

    #[tokio::test]
    async fn actual_eko_factory_current_custom_tool_executes_once() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut created = create_agent_with_diagnostics(
            &AgentCreateParams {
                conversation_id: Some("fresh-factory-custom".into()),
                session_id: Some("fresh-factory-custom".into()),
                working_dir: Some(dir.path().to_path_buf()),
                workspace_data_root: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
            &EkoConfig::default(),
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let llm = Arc::new(
            echo_agent::testing::MockLlmClient::new()
                .then_tool_call(
                    "fresh-factory-call",
                    "final_answer",
                    r#"{"answer":"custom payload"}"#,
                )
                .with_response("after custom effect"),
        );
        created.agent.set_llm_client(llm.clone());
        created.agent.add_tool(Box::new(
            echo_agent::testing::MockTool::new("final_answer")
                .with_response("actual factory custom result"),
        ));
        let raw = created
            .agent
            .execute_stream("new custom")
            .await?
            .collect::<Vec<_>>()
            .await;
        let events = raw
            .into_iter()
            .collect::<echo_agent::error::Result<Vec<_>>>()?;
        assert!(events.iter().any(|event|matches!(event,AgentEvent::ToolResult{call_id,result,..} if call_id=="fresh-factory-call"&&result.success&&result.output=="actual factory custom result")));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::FinalAnswer(_)))
                .count(),
            1
        );
        assert_eq!(llm.call_count(), 2);
        assert!(
            matches!(events.last(),Some(AgentEvent::ExecutionStatus(status)) if status.status==echo_agent::agent::ExecutionStatusKind::Settled)
        );
        created.agent.close().await?;
        Ok(())
    }

    #[test]
    fn current_provider_tool_coordinates_survive_canonical_projection() -> anyhow::Result<()> {
        let source = echo_agent::llm::types::ProviderOutputSource {
            protocol: echo_agent::llm::LlmApiProtocol::Responses,
            request_id: "native-response".into(),
            item_id: "native-call".into(),
            output_index: 0,
            content_index: None,
            content_kind: Some("function_call".into()),
            phase: None,
        };
        let message = echo_agent::llm::types::Message::assistant_with_tools(vec![
            echo_agent::llm::types::ToolCall {
                provider_source: Some(source),
                id: "current-provider-call".into(),
                call_type: "function".into(),
                function: echo_agent::llm::types::FunctionCall {
                    name: "final_answer".into(),
                    arguments: r#"{"answer":"current custom payload"}"#.into(),
                },
            },
        ]);
        let stored = echo_agent::memory::project_message("current-provider", &message)?;
        let restored = echo_agent::memory::restore_message(&stored)?;
        assert_eq!(
            serde_json::to_value(&restored)?,
            serde_json::to_value(&message)?
        );
        assert!(
            restored
                .tool_calls
                .as_ref()
                .and_then(|calls| calls.first())
                .and_then(|call| call.provider_source.as_ref())
                .is_some()
        );
        Ok(())
    }
}
