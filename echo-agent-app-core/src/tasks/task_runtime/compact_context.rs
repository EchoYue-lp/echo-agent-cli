//! Compression-safe TaskRuntime context capsules.
//!
//! EKO's task runtime state is an application-layer concern: run status, plan
//! user Goal, ordinary work-list progress, invocation facts and GUI trace projections do not belong in the
//! generic `echo-agent` framework. When the main-agent context is prepared or
//! compacted mid-task, however, the LLM still needs a concise recovery view of
//! the active run. This module derives that view from the SQLite current-state
//! `TaskRuntimeStore`; the framework projection envelope protects it.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock, Weak};

use echo_agent::agent::ReactAgent;
use echo_agent::compression::{
    ContextProjection, PreModelContextProjector, ProjectionContext, projection_content_version,
};
use echo_agent::error::Result as AgentResult;
use echo_agent::llm::types::Message;
use futures::future::BoxFuture;
use sha2::{Digest, Sha256};

use super::agent_invocation_store::AgentInvocationPage;
use super::store::TaskRuntimeStore;
use super::types::BackgroundCellState;
use super::work_arrangement::{WorkTodoPage, WorkTodoStatus};

/// Stable application marker identifying the run-level recovery projection.
pub const RUNTIME_RECOVERY_MARKER: &str = "[eko_runtime_recovery_capsule]";
const RAW_INPUT_HISTORY_MARKER: &str = "[eko_original_input_history]";
const CANONICAL_GOAL_REFERENCE_MARKER: &str = "[eko_canonical_goal_reference]";
/// Current Run request text is projected independently from volatile recovery state.
pub const RUNTIME_GOAL_MARKER: &str = "[eko_run_goal_contract]";
/// 有界预算的近似剩余量投影（追加式版本，按 5% 台阶变化）。
pub const RUNTIME_BUDGET_MARKER: &str = "[eko_run_budget]";
pub(crate) const DOMAIN_METHOD_MARKER: &str = "[eko_bound_domain_method]";

/// 共用原 typed failure 的 machine code 分类，不能解析展示文字或改自动重试语义。
pub(crate) fn is_required_context_unavailable(failure: &echo_agent::error::AgentFailure) -> bool {
    failure.category == echo_agent::error::AgentFailureCategory::Other
        && failure.code == "required_context_unavailable"
}

/// Marker emitted by the EKO Subagent prompt compiler for planned invocations.
/// Protecting it keeps the per-task brief alive if a Subagent compact runs
/// before the Subagent finishes.
pub const TASK_CONTEXT_MARKER: &str = "[task_context]";

pub(crate) const MAX_GOAL_CHARS: usize = 420;
const MAX_GOAL_CONTRACT_CHARS: usize = 8_000;
pub(crate) const MAX_TASK_TITLE_CHARS: usize = 96;
const MAX_SUMMARY_CHARS: usize = 260;

/// Projects the authoritative SQLite current TaskRuntime facts at every model boundary.
pub struct TaskRuntimeContextProjector {
    registry: Arc<TaskRuntimeProjectionRegistry>,
    domain_only: bool,
}

impl TaskRuntimeContextProjector {
    pub fn new(registry: Arc<TaskRuntimeProjectionRegistry>) -> Self {
        Self {
            registry,
            domain_only: false,
        }
    }

    pub(crate) fn domain_only(registry: Arc<TaskRuntimeProjectionRegistry>) -> Self {
        Self {
            registry,
            domain_only: true,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DomainMethodProjection {
    binding: crate::domain_plugin::DomainBindingRef,
    instructions: String,
}

struct ProjectionRegistration {
    id: uuid::Uuid,
    store: Arc<TaskRuntimeStore>,
    retention: Weak<TaskRuntimeProjectionRegistrationInner>,
    // A projection of already admitted immutable RunCreated data. This dies
    // with the original registration token; it is not another mutable store.
    domain_method: Option<DomainMethodProjection>,
}

/// 仅为已接纳调用提供上下文投影。业务执行必须显式捕获原owner，不能从此兜底。
pub struct TaskRuntimeProjectionRegistry {
    registrations: RwLock<HashMap<String, ProjectionRegistration>>,
}

impl TaskRuntimeProjectionRegistry {
    pub fn new() -> Self {
        Self {
            registrations: RwLock::new(HashMap::new()),
        }
    }

    pub fn register(
        self: &Arc<Self>,
        run_id: impl Into<String>,
        store: Arc<TaskRuntimeStore>,
    ) -> TaskRuntimeProjectionRegistration {
        let mut registrations = self
            .registrations
            .write()
            .unwrap_or_else(|error| error.into_inner());
        self.register_locked(run_id.into(), store, &mut registrations)
    }

    fn register_locked(
        self: &Arc<Self>,
        run_id: String,
        store: Arc<TaskRuntimeStore>,
        registrations: &mut HashMap<String, ProjectionRegistration>,
    ) -> TaskRuntimeProjectionRegistration {
        let id = uuid::Uuid::new_v4();
        let inner = Arc::new(TaskRuntimeProjectionRegistrationInner {
            registry: self.clone(),
            run_id: run_id.clone(),
            id,
        });
        registrations.insert(
            run_id,
            ProjectionRegistration {
                id,
                store,
                retention: Arc::downgrade(&inner),
                domain_method: None,
            },
        );
        TaskRuntimeProjectionRegistration { _inner: inner }
    }

    /// Reuse the actual run owner's registration rather than overwriting its
    /// token when a task tool or cross-workspace physical invocation retains it.
    pub(crate) fn retain_for_invocation(
        self: &Arc<Self>,
        run_id: &str,
        store: Arc<TaskRuntimeStore>,
    ) -> Result<TaskRuntimeProjectionRegistration, String> {
        // Capture before publishing an invocation guard. The framework's
        // pre-model projector is observational (errors do not stop execution),
        // so a required method cannot depend on another fallible disk/operation
        // read after this original, fallible application admission boundary.
        let domain_method = store
            .get_run_state(run_id)
            .map_err(|error| error.to_string())?
            .and_then(|snapshot| {
                snapshot
                    .domain_binding
                    .map(|binding| (snapshot.run.domain_binding, binding))
            })
            .map(|(reference, binding)| {
                binding.validate()?;
                if reference.as_ref() != Some(&binding.reference()) {
                    return Err(
                        "TaskRun method projection does not match its original binding".to_string(),
                    );
                }
                Ok(DomainMethodProjection {
                    binding: binding.reference(),
                    instructions: binding.prompt_instructions(),
                })
            })
            .transpose()?;
        let mut registrations = self
            .registrations
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = registrations.get_mut(run_id) {
            if !Arc::ptr_eq(&existing.store, &store) {
                return Err("TaskRun projection is owned by another original store".to_string());
            }
            if existing.domain_method.is_some() && existing.domain_method != domain_method {
                return Err(
                    "TaskRun method projection cannot change its original binding".to_string(),
                );
            }
            if let Some(inner) = existing.retention.upgrade() {
                existing.domain_method = domain_method;
                return Ok(TaskRuntimeProjectionRegistration { _inner: inner });
            }
        }
        let token = self.register_locked(run_id.to_string(), store, &mut registrations);
        if let Some(registration) = registrations.get_mut(run_id) {
            registration.domain_method = domain_method;
        }
        Ok(token)
    }

    pub(crate) fn store(&self, run_id: &str) -> Option<Arc<TaskRuntimeStore>> {
        self.registrations
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(run_id)
            .map(|registration| Arc::clone(&registration.store))
    }

    fn domain_method(&self, run_id: &str) -> Option<String> {
        self.registrations
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(run_id)
            .and_then(|registration| registration.domain_method.as_ref())
            .map(|projection| format!("{DOMAIN_METHOD_MARKER}\n{}", projection.instructions))
    }

    pub fn contains(&self, run_id: &str) -> bool {
        self.registrations
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .contains_key(run_id)
    }
}

impl Default for TaskRuntimeProjectionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct TaskRuntimeProjectionRegistration {
    _inner: Arc<TaskRuntimeProjectionRegistrationInner>,
}

struct TaskRuntimeProjectionRegistrationInner {
    registry: Arc<TaskRuntimeProjectionRegistry>,
    run_id: String,
    id: uuid::Uuid,
}

impl Drop for TaskRuntimeProjectionRegistrationInner {
    fn drop(&mut self) {
        let mut registrations = self
            .registry
            .registrations
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let owns_registration = registrations
            .get(&self.run_id)
            .is_some_and(|registration| registration.id == self.id);
        if owns_registration {
            registrations.remove(&self.run_id);
        }
    }
}

static TASK_RUNTIME_PROJECTION_REGISTRY: LazyLock<Arc<TaskRuntimeProjectionRegistry>> =
    LazyLock::new(|| Arc::new(TaskRuntimeProjectionRegistry::new()));

pub fn task_runtime_projection_registry() -> Arc<TaskRuntimeProjectionRegistry> {
    Arc::clone(&TASK_RUNTIME_PROJECTION_REGISTRY)
}

impl PreModelContextProjector for TaskRuntimeContextProjector {
    fn validate_model_request<'a>(
        &'a self,
        context: &'a ProjectionContext,
        request: &'a echo_agent::llm::ChatRequest,
        artifacts: Option<&'a echo_agent::tools::artifact::ToolOutputArtifactConfig>,
    ) -> BoxFuture<'a, AgentResult<()>> {
        Box::pin(async move {
            if self.domain_only {
                return Ok(());
            }
            let derived = context
                .turn_id
                .as_deref()
                .map(super::task_tools::formal_run_id_for_turn);
            let Some(run_id) = context.run_id.as_deref().or(derived.as_deref()) else {
                return Ok(());
            };
            let Some(store) = self.registry.store(run_id) else {
                return Ok(());
            };
            crate::tool_assembly::validate_model_tool_schema(request)?;
            let run_id = run_id.to_string();
            let model_tools = request
                .tools
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|tool| tool.function.name.clone())
                .collect::<std::collections::HashSet<_>>();
            let artifacts = artifacts.cloned();
            let advertised = raw_history_reference_from_request(request, &run_id);
            let goals = goal_references_from_request(request, &run_id);
            let observed_reads = observed_artifact_reads(request);
            let visible = request
                .messages
                .iter()
                .filter(|message| message.role == echo_agent::llm::types::Role::User)
                .filter_map(|message| message.content.as_text())
                .collect::<Vec<_>>();
            super::executor::TaskRuntimeOperation::new(store)
                .run_store("validate original input history context", move |store| {
                    let mut required = Vec::new();
                    let mut visible = visible;
                    if let Some(goal) = store.canonical_goal_reference(&run_id)?
                        && let Some(text) = verified_artifact_text(&goal.artifact, &observed_reads)
                    {
                        visible.push(text);
                    }
                    let current = store
                        .get_run(&run_id)?
                        .ok_or_else(|| super::store::StoreError::RunNotFound(run_id.clone()))?;
                    let goal_visible = visible.iter().any(|message| {
                        message == &current.goal
                            || message.contains(&format!("Goal: {}\n", current.goal))
                            || message.contains(&format!(
                                "Current user goal{}:\n{}\n",
                                if current.goal.chars().count() > MAX_GOAL_CONTRACT_CHARS {
                                    " (bounded; original input remains available in the conversation history)"
                                } else {
                                    ""
                                },
                                current.goal.chars().take(MAX_GOAL_CONTRACT_CHARS).collect::<String>()
                            ))
                    });
                    if !goal_visible {
                        let mut current_goal = None;
                        for goal in goals {
                            if store.qualify_canonical_goal_reference(&run_id, &goal).is_ok() {
                                current_goal = Some(goal);
                                break;
                            }
                        }
                        let goal = current_goal.ok_or_else(|| {
                            super::store::StoreError::InvalidPlan(
                                "最终主模型请求缺少准确当前Goal版本的host可读全文引用".to_string(),
                            )
                        })?;
                        required.push(goal.artifact);
                    }
                    let mut qualified = None;
                    let mut rejected = None;
                    for candidate in advertised {
                        match store.qualify_raw_input_history_reference(&run_id, &candidate) {
                            Ok(()) => {
                                qualified = Some(candidate);
                                break;
                            }
                            Err(error) => rejected = Some(error),
                        }
                    }
                    match qualified {
                        Some(reference) if reference.source_records != 0 => {
                            if let Some(artifact) = &reference.artifact
                                && let Some(text) = verified_artifact_text(artifact, &observed_reads)
                            {
                                for line in text.lines().skip(1) {
                                    if let Ok(record) = serde_json::from_str::<serde_json::Value>(line)
                                        && let Some(body) = record
                                            .pointer("/event/payload/input_snapshot/payload/text")
                                            .or_else(|| record.pointer("/event/payload/text"))
                                            .and_then(serde_json::Value::as_str)
                                    {
                                        visible.push(body.to_string());
                                    }
                                }
                            }
                            let omitted = store.raw_input_history_needs_reader(&run_id, &reference, &visible)?;
                            if omitted || model_tools.contains("read_artifact") {
                                required.push(reference.artifact.ok_or_else(|| {
                                    super::store::StoreError::InvalidPlan("原文历史缺文件引用".to_string())
                                })?);
                            }
                        }
                        Some(_) => {}
                        None => {
                            if store.raw_input_history_reference(&run_id, None)?.source_records != 0 {
                                return Err(rejected.unwrap_or_else(|| super::store::StoreError::InvalidPlan(
                                    "最终主模型请求缺少完整原始输入历史入口".to_string(),
                                )));
                            }
                        }
                    }
                        if required.is_empty() {
                            return Ok(());
                        }
                        if !model_tools.contains("read_artifact") {
                            return Err(super::store::StoreError::InvalidPlan(
                                "本次最终模型工具范围无法读取必要原文；保持原工具上界并等待恢复"
                                    .to_string(),
                            ));
                        }
                        let config = artifacts.ok_or_else(|| {
                            super::store::StoreError::InvalidPlan(
                                "本次执行缺少原host artifact配置，不能读取必要原文".to_string(),
                            )
                        })?;
                        for artifact in required {
                            let descriptor = echo_agent::tools::artifact::ToolOutputArtifactRef {
                                path: artifact.path,
                                artifact_bytes: artifact.bytes,
                                payload_bytes: artifact.bytes,
                                sha256: artifact.sha256.ok_or_else(|| {
                                    super::store::StoreError::InvalidPlan(
                                        "必要原文SHA缺失".to_string(),
                                    )
                                })?,
                                retention: config.retention.clone(),
                            };
                            echo_agent::tools::files::artifact::read_artifact_page(
                                &config,
                                &descriptor,
                                None,
                                echo_agent::tools::files::artifact::ArtifactPageLimit::Bytes(1),
                            )
                            .map_err(|error| {
                                super::store::StoreError::InvalidPlan(format!(
                                    "本次调用无法读取必要原文：{error}"
                                ))
                            })?;
                        }
                    Ok(())
                })
                .await
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })
    }

    fn is_required(&self) -> bool {
        !self.domain_only
    }

    fn project<'a>(
        &'a self,
        context: &'a ProjectionContext,
    ) -> BoxFuture<'a, AgentResult<Vec<ContextProjection>>> {
        Box::pin(async move {
            let derived_run_id = context
                .turn_id
                .as_deref()
                .map(super::task_tools::formal_run_id_for_turn);
            let run_id = context.run_id.as_deref().or(derived_run_id.as_deref());
            let domain = run_id.and_then(|run_id| self.registry.domain_method(run_id));
            if self.domain_only {
                // Actual invocation resources retain this same registration.
                // General None still clears an earlier domain marker.
                return Ok(vec![ContextProjection::replacing(
                    DOMAIN_METHOD_MARKER,
                    domain.map(Message::user),
                )]);
            }
            let store = run_id.and_then(|run_id| self.registry.store(run_id));
            let (goal, recovery, budget, raw_history) = match (run_id, store) {
                (Some(run_id), Some(store)) => {
                    let run_id = run_id.to_string();
                    super::executor::TaskRuntimeOperation::new(store)
                        .run_store("project TaskRuntime model context", move |store| {
                            let recovery =
                                match build_runtime_recovery_capsule_checked(&store, &run_id)? {
                                    Some(recovery) => recovery,
                                    None => {
                                        let run = store.get_run(&run_id)?.ok_or_else(|| {
                                            super::store::StoreError::RunNotFound(run_id.clone())
                                        })?;
                                        format!(
                                            "{RUNTIME_RECOVERY_MARKER}\nGoal: {}\n",
                                            truncate_chars(&run.goal, MAX_GOAL_CHARS),
                                        )
                                    }
                                };
                            Ok((
                                build_runtime_goal_contract_checked(&store, &run_id)?,
                                Some(recovery),
                                build_runtime_budget_projection_checked(&store, &run_id)?,
                                Some(store.raw_input_history_reference(&run_id, None)?),
                            ))
                        })
                        .await
                        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?
                }
                _ => (None, None, None, None),
            };
            // 固定指令留在 boundary；运行事实按语义版本追加在已见历史之后，使
            // provider 前缀在同一 generation 内保持逐字节稳定。
            let mut projections = Vec::with_capacity(4);
            projections.push(ContextProjection::replacing(
                RUNTIME_GOAL_MARKER,
                goal.map(Message::user),
            ));
            for (marker, text) in [
                (RUNTIME_RECOVERY_MARKER, recovery),
                (RUNTIME_BUDGET_MARKER, budget),
            ] {
                projections.push(ContextProjection::versioned(
                    marker,
                    projection_content_version(&[
                        run_id.unwrap_or_default(),
                        if text.is_some() { "present" } else { "cleared" },
                        text.as_deref().unwrap_or_default(),
                    ]),
                    text.map(Message::user),
                ));
            }
            if let Some(reference) = raw_history {
                let text = format_raw_history_reference(&reference)
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                projections.push(ContextProjection::versioned(
                    RAW_INPUT_HISTORY_MARKER,
                    raw_history_source_version(&reference)
                        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?,
                    Some(Message::user(text)),
                ));
            } else {
                projections.push(ContextProjection::versioned(
                    RAW_INPUT_HISTORY_MARKER,
                    projection_content_version(&[run_id.unwrap_or_default(), "cleared"]),
                    None,
                ));
            }
            projections.push(ContextProjection::replacing(
                DOMAIN_METHOD_MARKER,
                domain.map(Message::user),
            ));
            Ok(projections)
        })
    }
}

fn format_raw_history_reference(
    reference: &super::store::RawInputHistoryReference,
) -> Result<String, super::store::StoreError> {
    let mut rendered = format!(
        "{RAW_INPUT_HISTORY_MARKER}\nreference: {}\n",
        serde_json::to_string(reference)?
    );
    if let Some(artifact) = &reference.artifact {
        rendered.push_str(&format!(
            "path: {}\nbytes: {}\nsha256: {}\n",
            artifact.path.display(),
            artifact.bytes,
            artifact
                .sha256
                .as_deref()
                .ok_or_else(|| super::store::StoreError::InvalidPlan(
                    "原文历史引用SHA缺失".to_string()
                ))?
        ));
    }
    rendered.push_str("这是准确Run/原journal前缀的原始输入来源记录，包含接纳与投递事实；Accepted不等于已理解或已执行。用read_artifact分页读取必要早期原文，结合历史理解，不自动改Goal或计划。\n[eko_original_input_history_end]\n\n");
    Ok(rendered)
}

/// 原始输入历史引用的**来源身份**版本。
///
/// 只排除观察 frontier；其余完整来源、scope 与 locator 字段都属于语义身份。
/// 同内容恢复到新 host 路径时，也必须让模型获得可重新资格校验的当前引用。
fn raw_history_source_version(
    reference: &super::store::RawInputHistoryReference,
) -> Result<String, super::store::StoreError> {
    let mut identity = serde_json::to_value(reference)?;
    let fields = identity
        .as_object_mut()
        .ok_or_else(|| super::store::StoreError::InvalidPlan("原文来源引用不是对象".into()))?;
    fields.remove("observed_through_sequence");
    let canonical = echo_agent::utils::canonical_json::canonical_json_bytes(&identity)?;
    Ok(format!("{:x}", Sha256::digest(canonical)))
}

/// 有界预算的近似剩余量，按 5% 台阶量化。
///
/// 精确的每步用量会持续改写此前已经送入模型的 capsule；按台阶量化把"可见变化"
/// 限制在有限次数内，同时仍向模型传达还剩多少额度。无界预算不产生任何投影。
fn build_runtime_budget_projection_checked(
    store: &TaskRuntimeStore,
    run_id: &str,
) -> Result<Option<String>, super::store::StoreError> {
    let Some(state) = store.get_run_state(run_id)? else {
        return Ok(None);
    };
    let Some(continuation) = state.continuation.as_ref() else {
        return Ok(None);
    };
    if !continuation.enabled {
        return Ok(None);
    }
    if continuation.token_budget.is_none() && continuation.time_budget_seconds.is_none() {
        return Ok(None);
    }

    let mut out = String::new();
    out.push_str(RUNTIME_BUDGET_MARKER);
    out.push('\n');
    out.push_str(
        "Approximate remaining allowance, coarsened to 5% steps on purpose: exact per-step \
         numbers would invalidate the prompt cache on every iteration. Use it only to pace \
         effort; completion is decided by TaskRuntime blockers, not by these numbers.\n",
    );
    if let Some(budget) = continuation.token_budget {
        let percent = coarsened_remaining_percent(continuation.tokens_used, budget);
        out.push_str(&format!(
            "- tokens: about {percent}% remaining (limit: {} tokens)\n",
            budget
        ));
    }
    if let Some(budget) = continuation.time_budget_seconds {
        let percent = coarsened_remaining_percent(continuation.time_used_seconds, budget);
        out.push_str(&format!(
            "- time: about {percent}% remaining (limit: {}s)\n",
            budget
        ));
    }
    out.push_str("[eko_run_budget_end]\n");
    Ok(Some(out))
}

/// 剩余额度百分比，向下取整到 5% 台阶。
fn coarsened_remaining_percent(used: u64, budget: u64) -> u64 {
    if budget == 0 {
        return 0;
    }
    let remaining = budget.saturating_sub(used);
    // u128 中间值可容纳任意 u64 预算乘 100，避免饱和乘法错误显示剩余量。
    let remaining_percent = ((u128::from(remaining) * 100) / u128::from(budget)) as u64;
    (remaining_percent / 5) * 5
}

type ObservedArtifactRead = (Option<String>, String);

fn observed_artifact_reads(request: &echo_agent::llm::ChatRequest) -> Vec<ObservedArtifactRead> {
    let mut calls = std::collections::HashMap::<String, Option<String>>::new();
    let mut reads = Vec::new();
    for message in &request.messages {
        if message.role == echo_agent::llm::types::Role::Assistant
            && let Some(tool_calls) = &message.tool_calls
        {
            for call in tool_calls {
                calls.remove(&call.id);
                if call.function.name == "read_artifact"
                    && let Ok(parameters) =
                        serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                {
                    calls.insert(
                        call.id.clone(),
                        parameters
                            .get("expected_sha256")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string),
                    );
                }
            }
        }
        if message.role == echo_agent::llm::types::Role::Tool
            && message
                .name
                .as_deref()
                .is_none_or(|name| name == "read_artifact")
            && let Some(call) = message
                .tool_call_id
                .as_ref()
                .and_then(|id| calls.remove(id))
            && let Some(output) = message.content.as_text_ref()
        {
            reads.push((call, output.to_string()));
        }
    }
    reads
}

fn utf8_segment(text: &str, start: u64, end: u64) -> Option<String> {
    let start = usize::try_from(start).ok()?;
    let end = usize::try_from(end).ok()?;
    // 原artifact范围是字节坐标；保字节长度和双侧字符边界，实际取文仍沿字符迭代器。
    if start > end
        || end > text.len()
        || !text.is_char_boundary(start)
        || !text.is_char_boundary(end)
    {
        return None;
    }
    Some(
        text.char_indices()
            .skip_while(|(offset, _)| *offset < start)
            .take_while(|(offset, _)| *offset < end)
            .map(|(_, ch)| ch)
            .collect(),
    )
}

/// 只承认实际请求中已配对reader结果的完整字节覆盖及同一SHA，不把本地缓存内容冒模型可见。
fn verified_artifact_text(
    artifact: &crate::prepared_turn::InputResourceRef,
    reads: &[ObservedArtifactRead],
) -> Option<String> {
    let expected = artifact.sha256.as_deref()?;
    let mut pages = Vec::new();
    for (sha, output) in reads {
        if sha
            .as_deref()
            .is_some_and(|sha| !sha.eq_ignore_ascii_case(expected))
        {
            continue;
        }
        let Some((body, notice)) = output.rsplit_once("\n\n[Artifact ") else {
            continue;
        };
        let Some(range) = notice
            .strip_prefix("page: bytes ")
            .or_else(|| notice.strip_prefix("complete: bytes "))
        else {
            continue;
        };
        let Some((offsets, rest)) = range.split_once(" of ") else {
            continue;
        };
        let Some((start, end)) = offsets.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (start.parse::<u64>(), end.parse::<u64>()) else {
            continue;
        };
        let Some(total) = rest
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect::<String>()
            .parse::<u64>()
            .ok()
        else {
            continue;
        };
        if total != artifact.bytes
            || end > total
            || end.checked_sub(start) != u64::try_from(body.len()).ok()
        {
            continue;
        }
        pages.push((start, end, body));
    }
    pages.sort_by_key(|(start, end, _)| (*start, *end));
    let mut text = String::new();
    let mut covered = 0_u64;
    for (start, end, body) in pages {
        if start > covered {
            return None;
        }
        let overlap = covered.min(end).checked_sub(start)?;
        if utf8_segment(&text, start, covered.min(end))? != utf8_segment(body, 0, overlap)? {
            return None;
        }
        if end > covered {
            text.push_str(&utf8_segment(body, overlap, end.checked_sub(start)?)?);
            covered = end;
        }
    }
    if covered != artifact.bytes || hex::encode(Sha256::digest(text.as_bytes())) != expected {
        return None;
    }
    Some(text)
}

fn raw_history_reference_from_request(
    request: &echo_agent::llm::ChatRequest,
    run_id: &str,
) -> Vec<super::store::RawInputHistoryReference> {
    let mut references = Vec::new();
    for message in &request.messages {
        let Some(text) = message.content.as_text_ref() else {
            continue;
        };
        // 引用现在是独立投影，不再要求它与 recovery capsule 同一条消息。
        let Some((_, block)) = text.split_once(RAW_INPUT_HISTORY_MARKER) else {
            continue;
        };
        let Some(encoded) = block
            .lines()
            .find_map(|line| line.strip_prefix("reference: "))
        else {
            continue;
        };
        // 用户历史也可能引用过capsule示例；只收可解码候选，再由原store核精确来源。
        if let Ok(reference) =
            serde_json::from_str::<super::store::RawInputHistoryReference>(encoded)
            && reference.run_id == run_id
        {
            references.push(reference);
        }
    }
    references.sort_by_key(|reference| std::cmp::Reverse(reference.observed_through_sequence));
    references
}

fn goal_references_from_request(
    request: &echo_agent::llm::ChatRequest,
    run_id: &str,
) -> Vec<super::store::CanonicalGoalReference> {
    let mut references = Vec::new();
    for message in &request.messages {
        let Some(text) = message.content.as_text_ref() else {
            continue;
        };
        let Some((_, block)) = text.split_once(CANONICAL_GOAL_REFERENCE_MARKER) else {
            continue;
        };
        let Some(encoded) = block
            .lines()
            .find_map(|line| line.strip_prefix("reference: "))
        else {
            continue;
        };
        if let Ok(reference) = serde_json::from_str::<super::store::CanonicalGoalReference>(encoded)
            && reference.run_id == run_id
        {
            references.push(reference);
        }
    }
    references.sort_by_key(|reference| std::cmp::Reverse(reference.goal_revision));
    references
}

fn format_goal_reference(
    reference: &super::store::CanonicalGoalReference,
) -> Result<String, super::store::StoreError> {
    Ok(format!(
        "\n{CANONICAL_GOAL_REFERENCE_MARKER}\nreference: {}\npath: {}\nbytes: {}\nsha256: {}\n这是当前TaskRun用户目标的host全文引用；它只恢复用户输入，不表示验收结果。\n[eko_canonical_goal_reference_end]\n",
        serde_json::to_string(reference)?,
        reference.artifact.path.display(),
        reference.artifact.bytes,
        reference.goal_sha256
    ))
}

/// Adhoc factory Agents consume the same persisted rules without inheriting
/// another turn's transient selection or adding General planning instructions.
pub(crate) fn install_domain_context_projection(agent: &mut ReactAgent) {
    agent.set_pre_model_context_projector(Some(Arc::new(
        TaskRuntimeContextProjector::domain_only(task_runtime_projection_registry()),
    )));
}

/// Derive a compact, compression-safe view of the active runtime state.
pub fn build_runtime_goal_contract(store: &TaskRuntimeStore, run_id: &str) -> Option<String> {
    build_runtime_goal_contract_checked(store, run_id)
        .ok()
        .flatten()
}

fn build_runtime_goal_contract_checked(
    store: &TaskRuntimeStore,
    run_id: &str,
) -> Result<Option<String>, super::store::StoreError> {
    let Some(run) = store.get_run(run_id)? else {
        return Ok(None);
    };
    let objective = run
        .goal
        .chars()
        .take(MAX_GOAL_CONTRACT_CHARS)
        .collect::<String>();
    let objective_truncated = run.goal.chars().count() > MAX_GOAL_CONTRACT_CHARS;
    let goal_reference = store.canonical_goal_reference(run_id)?;
    let mut contract = format!(
        "{RUNTIME_GOAL_MARKER}\nRun: id={}\nCurrent user goal{}:\n{}\n",
        run.run_id,
        if objective_truncated {
            let artifact = goal_reference.as_ref().ok_or_else(|| {
                super::store::StoreError::InvalidPlan("长Goal缺本机可读引用".to_string())
            })?;
            format!(
                " (bounded here; recover the full original user input with host read_artifact: {}; sha256={})",
                artifact.artifact.path.display(),
                artifact.goal_sha256
            )
        } else {
            String::new()
        },
        objective,
    );
    if let Some(reference) = goal_reference {
        contract.push_str(&format_goal_reference(&reference)?);
    }
    Ok(Some(contract))
}

/// Derive a compact, compression-safe view of the active runtime state.
pub fn build_runtime_recovery_capsule(store: &TaskRuntimeStore, run_id: &str) -> Option<String> {
    build_runtime_recovery_capsule_checked(store, run_id)
        .ok()
        .flatten()
}

/// 执行投影必须观察真实原文/物化错误，不能降为空投影后继续模型调用。
fn build_runtime_recovery_capsule_checked(
    store: &TaskRuntimeStore,
    run_id: &str,
) -> Result<Option<String>, super::store::StoreError> {
    let state = store
        .get_run_state(run_id)?
        .ok_or_else(|| super::store::StoreError::RunNotFound(run_id.to_string()))?;
    let run = state.run;
    let continuation = state.continuation;
    let recent_constraints = state.recent_constraints;
    let raw_history = store.raw_input_history_reference(run_id, None)?;
    let goal_reference = store.canonical_goal_reference(run_id)?;
    let todos = store.work_arrangement_page(run_id, None, 12)?;
    let calls = store.agent_invocation_page(run_id, None, 12)?;
    let cells = store.list_background_cells(run_id)?;
    if todos.items.is_empty()
        && calls.items.is_empty()
        && recent_constraints.is_empty()
        && raw_history.source_records == 0
        && goal_reference.is_none()
        && cells.is_empty()
        && continuation.as_ref().is_none_or(|state| !state.enabled)
    {
        return Ok(None);
    }

    let mut out = String::new();
    out.push_str(RUNTIME_RECOVERY_MARKER);
    out.push('\n');
    out.push_str(
        "Purpose: recover active TaskRuntime state after context compression. \
         Continue unfinished work from this capsule; do not treat it as a new user request. \
         SQLite current state remains authoritative; the main Agent chooses the next work. Todo status, invocation outcome, Run result, Goal judgment and delivery are separate facts. \
         Progress never proves Agent, Goal or delivery success.\n",
    );
    out.push_str(&format!(
        "Run: id={}, status={}, route={}, domain={}\nGoal: {}\n",
        run.run_id,
        run.status.as_str(),
        run.route,
        run.domain_profile.as_str(),
        truncate_chars(&run.goal, MAX_GOAL_CHARS),
    ));
    if let Some(continuation) = continuation {
        // 每步精确的 tokens_used/剩余时间不再写进这个已被模型看过的快照：它们
        // 会随每一步变化，从而让整段 prompt 的早部前缀失效。有界预算的近似剩余量
        // 由独立的 `RUNTIME_BUDGET_MARKER` 追加式投影承载。
        out.push_str(&format!(
            "Continuation: active_turn={}, last_turn={}, turns_next={}, compactions={}, deferred={}, pause={}\n",
            continuation
                .active_turn
                .as_ref()
                .map(|turn| format!("{}#{}", turn.turn_id, turn.ordinal))
                .unwrap_or_else(|| "none".to_string()),
            continuation
                .last_turn
                .as_ref()
                .map(|turn| format!("{}:{}", turn.turn_id, turn.status.as_str()))
                .unwrap_or_else(|| "none".to_string()),
            continuation.next_turn_ordinal,
            continuation.compaction_count,
            continuation.deferred,
            continuation
                .pause
                .as_ref()
                .map(|pause| pause.reason.as_str())
                .unwrap_or("none"),
        ));
    }

    // ADR 0037: incremental user constraints recorded via run steers are as
    // binding as the Goal — surface them in the compression-safe capsule so
    // narrowed context cannot silently drop them.
    if !recent_constraints.is_empty() {
        out.push_str("Recent user constraints:\n");
        // journal 保留全文；受保护 capsule 只放有界预览和可恢复原文引用。
        // 最近四条仍仅是本切片展示，不代表全部有效要求已得到覆盖。
        for steer in recent_constraints
            .iter()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let turn_preview = truncate_chars(&steer.turn_id, MAX_TASK_TITLE_CHARS);
            if steer.text.chars().count() <= crate::prepared_turn::PREVIEW_CHARS {
                out.push_str(&format!("- (turn {turn_preview}) {}\n", steer.text));
                continue;
            }
            let artifact = store.recorded_user_steer_artifact(run_id, steer)?;
            out.push_str(&format!(
                "- (turn {turn_preview}) {}\n",
                crate::prepared_turn::build_original_message_reference(&steer.text, &artifact),
            ));
        }
        out.push('\n');
    }

    if let Some(reference) = goal_reference {
        out.push_str(&format_goal_reference(&reference)?);
    }

    push_work_arrangement(&mut out, &todos);
    push_agent_invocations(&mut out, &calls);
    push_background_cells(&mut out, &cells);

    Ok(Some(out))
}

fn push_background_cells(out: &mut String, cells: &[BackgroundCellState]) {
    let mut active = cells
        .iter()
        .filter(|cell| cell.is_active())
        .collect::<Vec<_>>();
    active.sort_by_key(|cell| cell.started_at);
    if !active.is_empty() {
        out.push_str("Active background cells:\n");
        for cell in active.into_iter().take(6) {
            out.push_str(&format!(
                "- [{}] {} ({}, {} bytes); use wait(cell_id={}, cursor=0) to observe or stop_cell to cancel\n",
                cell.phase,
                truncate_chars(&cell.name, MAX_TASK_TITLE_CHARS),
                cell.cell_id,
                cell.total_output_bytes,
                cell.cell_id,
            ));
        }
    }

    let mut terminal = cells
        .iter()
        .filter(|cell| !cell.is_active())
        .collect::<Vec<_>>();
    terminal.sort_by_key(|cell| std::cmp::Reverse(cell.finished_at));
    if terminal.is_empty() {
        return;
    }
    out.push_str("Recent background cell results:\n");
    for cell in terminal.into_iter().take(4) {
        out.push_str(&format!(
            "- [{}] {} ({}, exit={}, {} bytes)",
            cell.phase,
            truncate_chars(&cell.name, MAX_TASK_TITLE_CHARS),
            cell.cell_id,
            cell.exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "none".to_string()),
            cell.total_output_bytes,
        ));
        if let Some(excerpt) = &cell.output_excerpt {
            out.push_str(&format!(
                "; output={}",
                truncate_chars(excerpt, MAX_SUMMARY_CHARS)
            ));
        }
        if let Some(path) = &cell.artifact_path {
            out.push_str(&format!("; artifact={}", truncate_chars(path, 220)));
        }
        out.push('\n');
    }
}

fn push_work_arrangement(out: &mut String, page: &WorkTodoPage) {
    if page.items.is_empty() && page.next_after_id.is_none() {
        return;
    }
    out.push_str("Work arrangement (model progress only):\n");
    for todo in &page.items {
        let status = match todo.item.status {
            WorkTodoStatus::Pending => "pending",
            WorkTodoStatus::InProgress => "in_progress",
            WorkTodoStatus::Completed => "completed",
        };
        out.push_str(&format!(
            "- [{}] {} (todo={}, revision={})\n",
            status,
            truncate_chars(&todo.item.content, MAX_SUMMARY_CHARS),
            todo.item.todo_id,
            todo.revision
        ));
    }
    if let Some(after) = page.next_after_id.as_ref() {
        out.push_str(&format!("Work arrangement is partial; more current items follow cursor {}. Unread items are not empty or completed.\n",truncate_chars(after,MAX_TASK_TITLE_CHARS)));
    }
}

fn push_agent_invocations(out: &mut String, page: &AgentInvocationPage) {
    if page.items.is_empty() && page.next_after_id.is_none() {
        return;
    }
    out.push_str("Agent invocation facts (not Todo or Goal completion):\n");
    for call in &page.items {
        let value = &call.invocation;
        out.push_str(&format!("- session={}, execution={}, role={}, status={:?}, outcome={:?}, source_run={}, turn={}\n",
            truncate_chars(&value.session_id,MAX_TASK_TITLE_CHARS),truncate_chars(&value.execution_id,MAX_TASK_TITLE_CHARS),
            truncate_chars(&value.agent_role,MAX_TASK_TITLE_CHARS),value.status,value.outcome,
            truncate_chars(&value.parent_run_id,MAX_TASK_TITLE_CHARS),truncate_chars(&value.turn_id,MAX_TASK_TITLE_CHARS)));
        if let Some(result) = value.result.as_ref() {
            out.push_str(&format!("  Original result: content={}, sha256={}, bytes={}, source_execution={}; body not loaded by this capsule.\n",
                result.content_id,result.sha256,result.byte_length,truncate_chars(&result.source_execution_id,MAX_TASK_TITLE_CHARS)));
        }
    }
    if let Some(after) = page.next_after_id.as_ref() {
        out.push_str(&format!(
            "Invocation page is partial; next cursor {}.\n",
            truncate_chars(after, MAX_TASK_TITLE_CHARS)
        ));
    }
    out.push_str("This is the current record owner's bounded page. Related sessions may retain a different original owner Run; do not infer no other work from an empty page or replay completed effects.\n");
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut truncated = false;
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    if truncated {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests;
