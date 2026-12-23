// 原进程资源上界、运行观察和错误合同。
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use echo_agent::agent::ExecutionAdmission;
use echo_agent::agent::{Agent, AgentEvent, CancellationToken};
use echo_agent::runtime::{
    AgentTurnDriver, EventSink, SinkControl, TurnMode, TurnOutcome, TurnReceipt, TurnRequest,
};
use echo_agent::tools::cell::CommandCellResourceAdmission;
use echo_agent::tools::native_execution::ResourceAdmission;
use tokio::sync::Semaphore;

/// 每个进程只装配一组跨工作区共享的配额，具体等待和物理释放由框架执行。
pub(crate) struct ProcessExecutionGovernor {
    write: ResourceAdmission,
    shell: ResourceAdmission,
    llm: ResourceAdmission,
    #[cfg(test)]
    shell_slots: Arc<Semaphore>,
}

static PROCESS_EXECUTION_GOVERNOR: std::sync::LazyLock<Arc<ProcessExecutionGovernor>> =
    std::sync::LazyLock::new(|| {
        Arc::new(ProcessExecutionGovernor::new(EkoExecutionLimits::default()))
    });

static PROCESS_SUBAGENT_ADMISSION: std::sync::LazyLock<Arc<ExecutionAdmission>> =
    std::sync::LazyLock::new(|| {
        Arc::new(ExecutionAdmission::with_capacity(
            EkoExecutionLimits::default().max_concurrent_subagents,
        ))
    });

pub(crate) fn process_subagent_admission() -> Arc<ExecutionAdmission> {
    PROCESS_SUBAGENT_ADMISSION.clone()
}

pub(crate) fn process_execution_governor() -> Arc<ProcessExecutionGovernor> {
    PROCESS_EXECUTION_GOVERNOR.clone()
}

impl ProcessExecutionGovernor {
    fn new(limits: EkoExecutionLimits) -> Self {
        let shell = Arc::new(Semaphore::new(limits.max_concurrent_shells));
        Self {
            write: ResourceAdmission::from_semaphore(Arc::new(Semaphore::new(
                limits.max_concurrent_writes,
            ))),
            shell: ResourceAdmission::from_semaphore(shell.clone()),
            llm: ResourceAdmission::from_semaphore(Arc::new(Semaphore::new(
                limits.max_parallel_llm_calls,
            ))),
            #[cfg(test)]
            shell_slots: shell,
        }
    }

    #[cfg(test)]
    pub(crate) fn shell_semaphore(&self) -> Arc<Semaphore> {
        self.shell_slots.clone()
    }

    pub(crate) fn shell_admission(&self) -> Arc<dyn CommandCellResourceAdmission> {
        echo_agent::tools::native_execution::command_cell_resource_admission(
            self.native_shell_admission(),
        )
    }

    pub(crate) fn native_shell_admission(
        &self,
    ) -> Arc<dyn echo_agent::tools::NativeExecutionResourceAdmission> {
        Arc::new(self.shell.clone())
    }

    pub(crate) fn model_admission(&self) -> ResourceAdmission {
        self.llm.clone()
    }

    pub(crate) async fn acquire_write(
        &self,
        cancel: &CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<
        echo_agent::tools::InvocationResourceGuard,
        echo_agent::tools::NativeExecutionAdmissionError,
    > {
        self.write.acquire(cancel, deadline).await
    }

    fn snapshot(&self) -> ProcessExecutionResourceSnapshot {
        let limits = EkoExecutionLimits::default();
        ProcessExecutionResourceSnapshot {
            subagent_active: PROCESS_SUBAGENT_ADMISSION.active_count(),
            subagent_limit: limits.max_concurrent_subagents,
            write_active: limits
                .max_concurrent_writes
                .saturating_sub(self.write.available_permits()),
            write_limit: limits.max_concurrent_writes,
            shell_active: limits
                .max_concurrent_shells
                .saturating_sub(self.shell.available_permits()),
            shell_limit: limits.max_concurrent_shells,
            llm_active: limits
                .max_parallel_llm_calls
                .saturating_sub(self.llm.available_permits()),
            llm_limit: limits.max_parallel_llm_calls,
        }
    }
}

use super::store::{StoreError, TaskRuntimeStore};
use super::types::*;

/// Echo 的并发上限。所有宿主入口共享框架的执行准入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EkoExecutionLimits {
    pub max_concurrent_subagents: usize,
    pub max_concurrent_writes: usize,
    pub max_concurrent_shells: usize,
    pub max_parallel_llm_calls: usize,
}

impl Default for EkoExecutionLimits {
    fn default() -> Self {
        Self {
            max_concurrent_subagents: 5,
            max_concurrent_writes: 4,
            max_concurrent_shells: 1,
            max_parallel_llm_calls: 4,
        }
    }
}

/// Content-free process resource counters for diagnostics and soak evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProcessExecutionResourceSnapshot {
    pub subagent_active: usize,
    pub subagent_limit: usize,
    pub write_active: usize,
    pub write_limit: usize,
    pub shell_active: usize,
    pub shell_limit: usize,
    pub llm_active: usize,
    pub llm_limit: usize,
}

impl ProcessExecutionResourceSnapshot {
    pub fn within_limits(self) -> bool {
        self.subagent_active <= self.subagent_limit
            && self.write_active <= self.write_limit
            && self.shell_active <= self.shell_limit
            && self.llm_active <= self.llm_limit
    }
}

pub fn process_execution_resource_snapshot() -> ProcessExecutionResourceSnapshot {
    PROCESS_EXECUTION_GOVERNOR.snapshot()
}

/// Scope of an execution-flow event on the unified frontend channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "ExecEventScope")]
pub enum ExecEventScope {
    Run,
    Subagent,
}

/// Framework-owned identity and ordering attached to an EKO Subagent event.
///
/// The application keeps this metadata separate from its workspace address so
/// replay can validate both authorities without parsing execution-id formats.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[ts(export, rename = "SubagentEventMetadata")]
pub struct SubagentEventMetadata {
    pub schema_version: u16,
    pub event_id: String,
    pub content_hash: String,
    #[ts(type = "number")]
    pub sequence: u64,
    pub stream_id: String,
    pub turn_id: String,
    pub message_id: Option<String>,
    pub execution_id: String,
    pub parent_event_id: Option<String>,
    pub timestamp: String,
    pub parent_agent: String,
    pub agent_name: String,
    pub agent_session_id: Option<String>,
    pub child_conversation_id: Option<String>,
    pub child_turn_id: Option<String>,
    pub child_message_id: Option<String>,
    pub parent_execution_id: Option<String>,
    pub agent_path: Option<String>,
}

/// A lightweight execution-flow event committed as
/// `ChatDriverEvent::Execution` for every surface.
///
/// Replaces the pre-unification trace pair. `event` is typed inside the
/// runtime and serializes to the frontend's snake_case event name. `payload`
/// carries event-specific fields
/// (`content`/`name`/`args`/...) as a flat JSON object.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[ts(export, rename = "ExecEvent")]
pub struct ExecEvent {
    pub workspace_id: String,
    pub conversation_id: String,
    pub run_id: String,
    pub scope: ExecEventScope,
    /// 原普通Agent调用execution身份；Run事件缺省。
    pub execution_id: Option<String>,
    pub event: RuntimeEventKind,
    pub agent: Option<String>,
    #[ts(type = "unknown")]
    pub payload: serde_json::Value,
    /// Present only for events projected from the framework's authoritative
    /// Subagent envelope. Existing EKO run/task events remain compatible.
    #[serde(default)]
    pub framework_event: Option<SubagentEventMetadata>,
}

impl ExecEvent {
    /// Construct a run-level event (no task_id).
    pub fn run(
        workspace_id: impl Into<String>,
        conversation_id: impl Into<String>,
        run_id: impl Into<String>,
        event: RuntimeEventKind,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            conversation_id: conversation_id.into(),
            run_id: run_id.into(),
            scope: ExecEventScope::Run,
            execution_id: None,
            event,
            agent: None,
            payload,
            framework_event: None,
        }
    }

    /// 普通委派真实调用的观察事件，不生成PlanTask/claim。
    pub fn invocation(
        workspace_id: impl Into<String>,
        conversation_id: impl Into<String>,
        run_id: impl Into<String>,
        execution_id: impl Into<String>,
        event: RuntimeEventKind,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            conversation_id: conversation_id.into(),
            run_id: run_id.into(),
            scope: ExecEventScope::Subagent,
            execution_id: Some(execution_id.into()),
            event,
            agent: None,
            payload,
            framework_event: None,
        }
    }

    /// Attach the agent/role name. Builder-style for call-site readability.
    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    pub fn with_framework_event(mut self, metadata: SubagentEventMetadata) -> Self {
        self.framework_event = Some(metadata);
        self
    }
}

#[cfg(test)]
#[path = "limits/exec_event_typescript_contract_tests.rs"]
mod exec_event_typescript_contract_tests;

/// Sink closure that receives [`ExecEvent`]s. Interactive surfaces bridge this
/// into their shared `ChatDriverEvent` stream; unattended runs rely on the
/// append-only TaskRuntime store and may omit a live sink.
pub type ExecSink = Arc<dyn Fn(ExecEvent) + Send + Sync>;

/// Emit `ev` to `sink` if present. Single chokepoint so every emit site is
/// uniform and grep-friendly.
fn emit_exec(sink: Option<&ExecSink>, ev: ExecEvent) {
    if let Some(sink) = sink {
        sink(ev);
    }
}

/// Outcome of executing a whole run.
#[derive(Debug, Clone)]
pub enum RunOutcome {
    Completed,
    /// 原执行进程失效后已由新owner收敛；不能恢复同一Run。
    Interrupted,
    Failed {
        error: String,
    },
    Cancelled,
    /// 原Run暂停，仍可由原owner恢复。
    Paused {
        error: String,
    },
}

/// Error returned by the executor.
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error(transparent)]
    Framework(#[from] echo_agent::error::ReactError),
    #[error("run {0} not found")]
    RunNotFound(String),
    #[error("run {0} is in state {1:?}, expected Running")]
    NotRunning(String, TaskRunStatus),
    #[error("primary agent required to dispatch subagents")]
    NoAgent,
    #[error("store: {0}")]
    Store(#[from] StoreError),
    #[error("subagent dispatch failed: {0}")]
    Delegate(String),
    #[error("{0}")]
    Other(String),
}

impl From<ExecError> for super::store::RunDriverFailure {
    fn from(error: ExecError) -> Self {
        match error {
            ExecError::Framework(source) => Self::from(source),
            other => Self::Error(other.to_string()),
        }
    }
}

#[cfg(test)]
impl ProcessExecutionGovernor {
    /// 独立夹具模拟一个产品实例，复用真实默认政策与准入机制。
    /// 同一实例内的 Chat/Run 仍共享容量 1；生产全局接线另走真实构造器验证。
    pub(crate) fn isolated_for_test() -> Arc<Self> {
        Arc::new(Self::new(EkoExecutionLimits::default()))
    }

    pub(crate) fn snapshot_for_test(&self) -> ProcessExecutionResourceSnapshot {
        self.snapshot()
    }
}

#[cfg(test)]
#[path = "limits/resource_admission_tests.rs"]
mod resource_admission_tests;
