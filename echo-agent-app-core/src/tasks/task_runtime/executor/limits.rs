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
use tokio::sync::Semaphore;

/// Process-wide EKO resource ceiling shared by every workspace and TaskRun.
/// Per-run limits still apply; a dispatch must hold both permits, so opening
/// more workspace hosts cannot multiply provider or machine concurrency.
pub(crate) struct ProcessExecutionGovernor {
    write: Arc<Semaphore>,
    shell: Arc<Semaphore>,
    llm: Arc<Semaphore>,
}

static PROCESS_EXECUTION_GOVERNOR: std::sync::LazyLock<Arc<ProcessExecutionGovernor>> =
    std::sync::LazyLock::new(|| {
        let limits = EkoExecutionLimits::default();
        Arc::new(ProcessExecutionGovernor {
            write: Arc::new(Semaphore::new(limits.max_concurrent_writes.max(1))),
            shell: Arc::new(Semaphore::new(limits.max_concurrent_shells.max(1))),
            llm: Arc::new(Semaphore::new(limits.max_parallel_llm_calls.max(1))),
        })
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
    #[cfg(test)]
    pub(crate) fn shell_semaphore(&self) -> Arc<Semaphore> {
        self.shell.clone()
    }

    /// Product resource policy for background command cells.
    ///
    /// The framework's cell runner awaits this in the Queued phase, after the
    /// launch call has already returned its receipt. That keeps the process-wide
    /// `shell = 1` ceiling without making an admitted cell's receipt wait for a
    /// slot that a long-running command may hold for an hour.
    pub(crate) fn shell_admission(&self) -> Arc<dyn CommandCellResourceAdmission> {
        echo_agent::tools::native_execution::command_cell_resource_admission(
            self.native_shell_admission(),
        )
    }

    /// 同一进程 shell 政策供所有 Agent 托管原生命令使用。
    pub(crate) fn native_shell_admission(
        &self,
    ) -> Arc<dyn echo_agent::tools::NativeExecutionResourceAdmission> {
        Arc::new(ProcessShellResourceAdmission {
            shell: self.shell.clone(),
        })
    }

    /// Admit one process-wide model request. The permit belongs to the
    /// request or stream owner and therefore remains held until the provider
    /// future or stream is physically dropped.
    pub(crate) async fn acquire_llm(
        &self,
        cancel: &CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<
        echo_agent::tools::InvocationResourceGuard,
        echo_agent::tools::NativeExecutionAdmissionError,
    > {
        use echo_agent::tools::NativeExecutionAdmissionError;
        let permit = match deadline {
            Some(deadline) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(NativeExecutionAdmissionError::Cancelled),
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                        return Err(NativeExecutionAdmissionError::Deadline)
                    }
                    result = self.llm.clone().acquire_owned() => {
                        result.map_err(|_| NativeExecutionAdmissionError::Closed)?
                    }
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(NativeExecutionAdmissionError::Cancelled),
                    result = self.llm.clone().acquire_owned() => {
                        result.map_err(|_| NativeExecutionAdmissionError::Closed)?
                    }
                }
            }
        };
        if cancel.is_cancelled() {
            return Err(NativeExecutionAdmissionError::Cancelled);
        }
        Ok(echo_agent::tools::InvocationResourceGuard::new(permit))
    }

    /// Admit one process-wide mutating tool effect. The permit is returned as
    /// an invocation guard so the framework can retain it through retries and
    /// physical stream draining.
    pub(crate) async fn acquire_write(
        &self,
        cancel: &CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<
        echo_agent::tools::InvocationResourceGuard,
        echo_agent::tools::NativeExecutionAdmissionError,
    > {
        use echo_agent::tools::NativeExecutionAdmissionError;
        let permit = match deadline {
            Some(deadline) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(NativeExecutionAdmissionError::Cancelled),
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                        return Err(NativeExecutionAdmissionError::Deadline)
                    }
                    result = self.write.clone().acquire_owned() => {
                        result.map_err(|_| NativeExecutionAdmissionError::Closed)?
                    }
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(NativeExecutionAdmissionError::Cancelled),
                    result = self.write.clone().acquire_owned() => {
                        result.map_err(|_| NativeExecutionAdmissionError::Closed)?
                    }
                }
            }
        };
        if cancel.is_cancelled() {
            return Err(NativeExecutionAdmissionError::Cancelled);
        }
        Ok(echo_agent::tools::InvocationResourceGuard::new(permit))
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

/// Product resource admission for one background command cell.
///
/// Echo caps concurrent shells at one process-wide slot. The framework cell
/// runner awaits this after the cell is accepted, so the launch receipt never
/// waits for an unrelated long-running command, while the slot is still held
/// until the admitted process drains.
struct ProcessShellResourceAdmission {
    shell: Arc<Semaphore>,
}

impl ProcessShellResourceAdmission {
    async fn acquire(
        &self,
        cancel: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<
        echo_agent::tools::InvocationResourceGuard,
        echo_agent::tools::NativeExecutionAdmissionError,
    > {
        use echo_agent::tools::NativeExecutionAdmissionError;
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(NativeExecutionAdmissionError::Cancelled),
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => return Err(NativeExecutionAdmissionError::Deadline),
            result = self.shell.clone().acquire_owned() => result.map_err(|_| NativeExecutionAdmissionError::Closed)?,
        };
        Ok(echo_agent::tools::InvocationResourceGuard::new(permit))
    }
}

impl echo_agent::tools::NativeExecutionResourceAdmission for ProcessShellResourceAdmission {
    fn admit<'a>(
        &'a self,
        cancel: &'a CancellationToken,
        deadline: std::time::Instant,
    ) -> futures::future::BoxFuture<
        'a,
        Result<
            echo_agent::tools::InvocationResourceGuard,
            echo_agent::tools::NativeExecutionAdmissionError,
        >,
    > {
        Box::pin(self.acquire(cancel, deadline))
    }
}

/// EKO product-resource limits. Only the Subagent cap is passed to the
/// framework DAG kernel; write, shell, and LLM limits stay in the application.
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
mod exec_event_typescript_contract_tests {
    use super::{ExecEvent, ExecEventScope, RuntimeEventKind, SubagentEventMetadata};
    use ts_rs::TS;

    #[test]
    fn export_exec_event_typescript_contract() -> Result<(), String> {
        ExecEventScope::export().map_err(|error| error.to_string())?;
        RuntimeEventKind::export().map_err(|error| error.to_string())?;
        SubagentEventMetadata::export().map_err(|error| error.to_string())?;
        ExecEvent::export().map_err(|error| error.to_string())?;
        Ok(())
    }

    #[test]
    fn app_owned_exec_event_serializes_absent_framework_metadata_as_null() -> Result<(), String> {
        let value = serde_json::to_value(ExecEvent::run(
            "workspace-1",
            "conversation-1",
            "run-1",
            RuntimeEventKind::RunStarted,
            serde_json::json!({}),
        ))
        .map_err(|error| error.to_string())?;
        assert!(
            value
                .get("framework_event")
                .is_some_and(serde_json::Value::is_null)
        );
        Ok(())
    }
}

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
        let limits = EkoExecutionLimits::default();
        Arc::new(Self {
            write: Arc::new(Semaphore::new(limits.max_concurrent_writes.max(1))),
            shell: Arc::new(Semaphore::new(limits.max_concurrent_shells.max(1))),
            llm: Arc::new(Semaphore::new(limits.max_parallel_llm_calls.max(1))),
        })
    }

    pub(crate) fn snapshot_for_test(&self) -> ProcessExecutionResourceSnapshot {
        self.snapshot()
    }
}

#[cfg(test)]
mod resource_admission_tests {
    use super::*;

    #[test]
    fn subagent_admission_shares_five_slots_across_workspace_keys() -> anyhow::Result<()> {
        use echo_agent::agent::KeyedExecutionAdmissionError;
        const CHILD: &str = "ECHO_SUBAGENT_ADMISSION_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            let executable = std::env::current_exe()?;
            let output = std::process::Command::new(executable)
                .args([
                    "subagent_admission_shares_five_slots_across_workspace_keys",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .output()?;
            anyhow::ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let owner = process_subagent_admission();
        let peer = process_subagent_admission();
        let governor = process_execution_governor();
        let mut held = Vec::new();
        for workspace in ["global", "A", "B", "A", "B"] {
            held.push(
                owner
                    .issue(format!("{workspace}/child-{}", held.len()))
                    .map_err(|err| anyhow::anyhow!("{err:?}"))?,
            );
            assert_eq!(governor.snapshot().subagent_active, held.len());
        }
        assert_eq!(governor.snapshot().subagent_limit, 5);
        assert!(matches!(
            peer.issue("B/overflow"),
            Err(KeyedExecutionAdmissionError::ProcessCapacity)
        ));
        held.pop();
        let next = peer
            .issue("B/retry")
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        assert_eq!(governor.snapshot().subagent_active, 5);
        drop((held, next));
        assert_eq!(governor.snapshot().subagent_active, 0);
        Ok(())
    }

    #[tokio::test]
    async fn write_admission_reaches_capacity_and_returns_to_zero() -> Result<(), String> {
        let governor = ProcessExecutionGovernor::isolated_for_test();
        let cancel = CancellationToken::new();
        let mut guards = Vec::new();
        for _ in 0..EkoExecutionLimits::default().max_concurrent_writes {
            guards.push(
                governor
                    .acquire_write(&cancel, None)
                    .await
                    .map_err(|error| error.to_string())?,
            );
        }
        assert_eq!(governor.snapshot_for_test().write_active, 4);

        let process = governor.clone();
        let waiting_cancel = CancellationToken::new();
        let waiting_cancel_for_task = waiting_cancel.clone();
        let waiting =
            tokio::spawn(
                async move { governor.acquire_write(&waiting_cancel_for_task, None).await },
            );
        tokio::task::yield_now().await;
        waiting_cancel.cancel();
        assert!(matches!(
            waiting.await.map_err(|error| error.to_string())?,
            Err(echo_agent::tools::NativeExecutionAdmissionError::Cancelled)
        ));
        drop(guards);
        assert_eq!(process.snapshot_for_test().write_active, 0);
        Ok(())
    }
}
