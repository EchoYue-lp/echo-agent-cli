//! Primary-role tool-catalog assembly shared by the global and workspace
//! execution owners.
//!
//! A primary `ToolManager` is a real tool catalog. The global primary and each
//! workspace fork own an independent manager; pooled conversation agents share
//! that manager through `ReactAgent::share_tool_manager`. Echo adds six
//! scheduler tools on top of the framework/task-tool assembly. This module owns
//! that installation and makes the same entry usable for every primary owner:
//! global startup, every workspace fork, and the startup catch-up for
//! executions opened before the scheduler program was published.
//!
//! The binding is keyed by the actual catalog: the live agent, its real
//! ToolManager, the shared scheduler-tool program, the TaskRuntime owner and the
//! six installed tool objects (weak witnesses). It is never keyed by workspace
//! names, a process-wide flag, or a pooled manager wrapper.

use std::sync::Arc;

use echo_agent::tools::{Tool, ToolManager, ToolSchemaStats};

use crate::agent_handle::AgentHandle;

/// The six model-facing scheduler tools owned by S/Echo scheduling.
pub(crate) const PRIMARY_SCHEDULER_TOOL_NAMES: &[&str] =
    crate::scheduler::tools::SCHEDULE_TOOL_NAMES;

/// Existing product schema budget for the invocation's first model request.
pub(crate) const PRIMARY_REQUEST_SCHEMA_BYTE_BUDGET: usize = 16_000;
pub(crate) const PRIMARY_REQUEST_SCHEMA_TOKEN_BUDGET: usize = 4_000;

/// Which primary catalog an installation belongs to. This is diagnostic and
/// identity input; the actual catalog identity is captured from live objects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PrimaryToolOwner {
    Global,
    Workspace { workspace_id: String },
}

impl PrimaryToolOwner {
    fn label(&self) -> String {
        match self {
            Self::Global => "global".to_string(),
            Self::Workspace { workspace_id } => workspace_id.clone(),
        }
    }
}

type PrimaryToolFactory = dyn Fn() -> Vec<Box<dyn Tool>> + Send + Sync;

/// The six scheduler tools plus the single scheduling service that owns them.
///
/// One program is built per application generation and handed to the global
/// pool; workspace forks inherit the same `Arc` so every primary talks to the
/// same `SchedulerRunner` and notification port. The program never retains an
/// `AppState`: the production notification port is the original weak bridge.
pub(crate) struct PrimaryToolProgram {
    factory: Arc<PrimaryToolFactory>,
}

impl PrimaryToolProgram {
    /// Production construction: exactly the six tools from `scheduler_tools`
    /// over the shared scheduler service.
    pub(crate) fn for_scheduler(service: Arc<crate::scheduler::ScheduleService>) -> Arc<Self> {
        Arc::new(Self {
            factory: Arc::new(move || {
                crate::scheduler::tools::scheduler_tools(Arc::clone(&service))
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_tools(
        factory: impl Fn() -> Vec<Box<dyn Tool>> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            factory: Arc::new(factory),
        })
    }

    fn materialize(&self) -> Vec<Box<dyn Tool>> {
        (self.factory)()
    }
}

/// Live identities that make one physical tool catalog distinct.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PrimaryCatalogIdentity {
    owner: PrimaryToolOwner,
    agent: usize,
    tool_manager: usize,
    program: usize,
    task_runtime: Option<usize>,
}

struct PublishedPrimaryToolBinding {
    identity: PrimaryCatalogIdentity,
    /// Weak references to the six tools this assembly installed. Replacing or
    /// removing one changes the witness and forces a reinstall instead of a
    /// silent reuse of a stale registration.
    witnesses: Vec<std::sync::Weak<dyn Tool>>,
    install_generation: u64,
}

#[derive(Default)]
struct PrimaryToolBindingState {
    published: Option<PublishedPrimaryToolBinding>,
}

/// Non-persistent publication state for one primary catalog.
///
/// The mutex is the installation admission: concurrent callers share one
/// publication and a caller cancelled mid-install drops the guard without
/// publishing, so the next call retries. The slot holds no strong references
/// and therefore cannot keep a retired workspace reachable.
pub(crate) struct PrimaryToolBindingSlot {
    state: tokio::sync::Mutex<PrimaryToolBindingState>,
    #[cfg(test)]
    attempts: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    installs: std::sync::atomic::AtomicUsize,
}

impl PrimaryToolBindingSlot {
    pub(crate) fn new() -> Self {
        Self {
            state: tokio::sync::Mutex::new(PrimaryToolBindingState::default()),
            #[cfg(test)]
            attempts: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            installs: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn install_count(&self) -> usize {
        self.installs.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn attempt_count(&self) -> usize {
        self.attempts.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PrimaryToolInstallOutcome {
    Installed {
        first: bool,
        added: usize,
        replaced: usize,
    },
    Reused,
    Failed {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PrimaryToolInstallReceipt {
    pub(crate) owner: PrimaryToolOwner,
    pub(crate) installed_names: Vec<&'static str>,
    pub(crate) outcome: PrimaryToolInstallOutcome,
    pub(crate) schema_stats: ToolSchemaStats,
}

fn log_primary_tool_receipt(receipt: &PrimaryToolInstallReceipt) {
    match &receipt.outcome {
        PrimaryToolInstallOutcome::Installed {
            first,
            added,
            replaced,
        } => {
            tracing::info!(
                owner = ?receipt.owner,
                first = *first,
                added = *added,
                replaced = *replaced,
                installed = receipt.installed_names.len(),
                tool_count = receipt.schema_stats.tool_count,
                schema_bytes = receipt.schema_stats.schema_bytes,
                estimated_tokens = receipt.schema_stats.estimated_tokens,
                "primary scheduler tools assembled"
            );
        }
        PrimaryToolInstallOutcome::Reused => {
            tracing::debug!(
                owner = ?receipt.owner,
                installed = receipt.installed_names.len(),
                tool_count = receipt.schema_stats.tool_count,
                schema_bytes = receipt.schema_stats.schema_bytes,
                estimated_tokens = receipt.schema_stats.estimated_tokens,
                "primary scheduler tools reused"
            );
        }
        PrimaryToolInstallOutcome::Failed { reason } => {
            tracing::warn!(
                owner = ?receipt.owner,
                %reason,
                "primary scheduler tool assembly failed"
            );
        }
    }
    if !receipt_within_budget(&receipt.schema_stats) {
        tracing::warn!(
            owner = ?receipt.owner,
            schema_bytes = receipt.schema_stats.schema_bytes,
            estimated_tokens = receipt.schema_stats.estimated_tokens,
            byte_budget = PRIMARY_REQUEST_SCHEMA_BYTE_BUDGET,
            token_budget = PRIMARY_REQUEST_SCHEMA_TOKEN_BUDGET,
            "primary tool request schema exceeds the existing budget"
        );
    }
}

fn failed_receipt(
    owner: PrimaryToolOwner,
    reason: String,
    schema_stats: ToolSchemaStats,
) -> PrimaryToolInstallReceipt {
    let receipt = PrimaryToolInstallReceipt {
        owner,
        installed_names: Vec::new(),
        outcome: PrimaryToolInstallOutcome::Failed { reason },
        schema_stats,
    };
    log_primary_tool_receipt(&receipt);
    receipt
}

/// Measure the first-turn request surface the same way `chat_driver` and the
/// TaskRun executor select it (`initial_visible_tools` over the real catalog).
async fn measure_primary_schema(agent: &AgentHandle) -> ToolSchemaStats {
    let (definitions, names) = agent
        .read(|agent| {
            (
                echo_agent::agent::Agent::tool_definitions(agent),
                agent.tool_names(),
            )
        })
        .await;
    let visible = crate::tool_exposure::initial_visible_tools(&names);
    let selected = definitions
        .into_iter()
        .filter(|definition| visible.contains(&definition.function.name))
        .collect::<Vec<_>>();
    match ToolManager::schema_stats_for(&selected) {
        Ok(stats) => stats,
        Err(error) => {
            tracing::warn!(%error, "primary tool request schema could not be measured");
            ToolSchemaStats {
                tool_count: selected.len(),
                schema_bytes: usize::MAX,
                estimated_tokens: usize::MAX,
            }
        }
    }
}

fn schedule_tools_complete(names: &[String]) -> bool {
    PRIMARY_SCHEDULER_TOOL_NAMES
        .iter()
        .all(|required| names.iter().any(|current| current.as_str() == *required))
}

/// Install the six scheduler tools into one real primary catalog exactly once.
///
/// The same function serves the global primary (`PrimaryToolOwner::Global`) and
/// every workspace primary (`PrimaryToolOwner::Workspace`). Reuse is decided by
/// the published catalog identity plus the six live tool witnesses; removing or
/// replacing one of the six triggers one reinstall pass. A program that does
/// not produce all six canonical names fails before any write. A read-only
/// agent is rejected by the framework's own `replace_tool` guard and therefore
/// reports `Failed` without publishing a binding.
pub(crate) async fn install_primary_tools(
    agent: &AgentHandle,
    owner: PrimaryToolOwner,
    program: &Arc<PrimaryToolProgram>,
    task_runtime: Option<&Arc<crate::tasks::task_runtime::TaskRuntimeStore>>,
    slot: &PrimaryToolBindingSlot,
) -> PrimaryToolInstallReceipt {
    #[cfg(test)]
    slot.attempts
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut state = slot.state.lock().await;

    let agent_key = Arc::as_ptr(agent.inner()) as usize;
    let tool_manager_key = agent
        .read(|agent| Arc::as_ptr(agent.tool_manager()) as usize)
        .await;
    let identity = PrimaryCatalogIdentity {
        owner: owner.clone(),
        agent: agent_key,
        tool_manager: tool_manager_key,
        program: Arc::as_ptr(program) as usize,
        task_runtime: task_runtime.map(|store| Arc::as_ptr(store) as usize),
    };

    let current_witnesses = agent
        .read(|agent| {
            PRIMARY_SCHEDULER_TOOL_NAMES
                .iter()
                .map(|name| agent.tool_manager().get_tool(name))
                .collect::<Vec<_>>()
        })
        .await;

    let unchanged = state.published.as_ref().is_some_and(|published| {
        published.identity == identity
            && published.witnesses.len() == current_witnesses.len()
            && published
                .witnesses
                .iter()
                .zip(current_witnesses.iter())
                .all(|(witness, current)| {
                    current.as_ref().is_some_and(|current| {
                        witness
                            .upgrade()
                            .is_some_and(|witness| Arc::ptr_eq(&witness, current))
                    })
                })
    });
    if unchanged {
        let schema_stats = measure_primary_schema(agent).await;
        if !receipt_within_budget(&schema_stats) {
            return failed_receipt(
                owner,
                "primary request tool schema exceeds the product budget".to_string(),
                schema_stats,
            );
        }
        let receipt = PrimaryToolInstallReceipt {
            owner,
            installed_names: PRIMARY_SCHEDULER_TOOL_NAMES.to_vec(),
            outcome: PrimaryToolInstallOutcome::Reused,
            schema_stats,
        };
        log_primary_tool_receipt(&receipt);
        return receipt;
    }

    // Validate the program before touching the catalog: an incomplete program
    // must not leave a partially installed surface behind.
    let tools = program.materialize();
    let materialized_names = tools
        .iter()
        .map(|tool| tool.name().to_string())
        .collect::<Vec<_>>();
    if tools.len() != PRIMARY_SCHEDULER_TOOL_NAMES.len()
        || !schedule_tools_complete(&materialized_names)
    {
        let reason = format!(
            "scheduler tool program for {} produced {}/{} canonical names",
            owner.label(),
            materialized_names
                .iter()
                .filter(|name| PRIMARY_SCHEDULER_TOOL_NAMES.contains(&name.as_str()))
                .count(),
            PRIMARY_SCHEDULER_TOOL_NAMES.len()
        );
        let schema_stats = measure_primary_schema(agent).await;
        return failed_receipt(owner, reason, schema_stats);
    }

    let (added, replaced, complete, witnesses) = agent
        .write(move |agent| {
            let mut added = 0_usize;
            let mut replaced = 0_usize;
            for tool in tools {
                if agent.replace_tool(tool).is_some() {
                    replaced = replaced.saturating_add(1);
                } else {
                    added = added.saturating_add(1);
                }
            }
            crate::subagent_prompt::refresh_primary_system_prompt(
                agent,
                &crate::tool_exposure::disabled_tools(),
            );
            let names = agent.tool_names();
            let complete = schedule_tools_complete(&names);
            let witnesses: Vec<std::sync::Weak<dyn Tool>> = PRIMARY_SCHEDULER_TOOL_NAMES
                .iter()
                .filter_map(|name| {
                    agent
                        .tool_manager()
                        .get_tool(name)
                        .map(|tool| Arc::downgrade(&tool))
                })
                .collect();
            (added, replaced, complete, witnesses)
        })
        .await;

    let schema_stats = measure_primary_schema(agent).await;
    if !complete || witnesses.len() != PRIMARY_SCHEDULER_TOOL_NAMES.len() {
        let reason = format!(
            "scheduler tools for {} are incomplete after installation ({}/{} present)",
            owner.label(),
            witnesses.len(),
            PRIMARY_SCHEDULER_TOOL_NAMES.len()
        );
        return failed_receipt(owner, reason, schema_stats);
    }

    if !receipt_within_budget(&schema_stats) {
        return failed_receipt(
            owner,
            "primary request tool schema exceeds the product budget".to_string(),
            schema_stats,
        );
    }

    let first = state.published.is_none();
    let install_generation = state
        .published
        .as_ref()
        .map(|published| published.install_generation)
        .unwrap_or(0)
        .saturating_add(1);
    state.published = Some(PublishedPrimaryToolBinding {
        identity,
        witnesses,
        install_generation,
    });
    #[cfg(test)]
    slot.installs
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

    let receipt = PrimaryToolInstallReceipt {
        owner,
        installed_names: PRIMARY_SCHEDULER_TOOL_NAMES.to_vec(),
        outcome: PrimaryToolInstallOutcome::Installed {
            first,
            added,
            replaced,
        },
        schema_stats,
    };
    log_primary_tool_receipt(&receipt);
    receipt
}

/// 最终模型请求在插件刷新、工具发现及模型切换后仍遵循同一预算。
pub(crate) fn validate_model_tool_schema(
    request: &echo_agent::llm::ChatRequest,
) -> echo_agent::error::Result<()> {
    let stats = ToolManager::schema_stats_for(request.tools.as_deref().unwrap_or_default())
        .map_err(|error| {
            echo_agent::error::ReactError::Other(format!("tool schema measurement failed: {error}"))
        })?;
    if !receipt_within_budget(&stats) {
        return Err(echo_agent::error::ReactError::Other(format!(
            "tool_schema_budget_exceeded: {} bytes and {} tokens exceed {}/{}",
            stats.schema_bytes,
            stats.estimated_tokens,
            PRIMARY_REQUEST_SCHEMA_BYTE_BUDGET,
            PRIMARY_REQUEST_SCHEMA_TOKEN_BUDGET,
        )));
    }
    Ok(())
}

fn receipt_within_budget(stats: &ToolSchemaStats) -> bool {
    stats.schema_bytes <= PRIMARY_REQUEST_SCHEMA_BYTE_BUDGET
        && stats.estimated_tokens <= PRIMARY_REQUEST_SCHEMA_TOKEN_BUDGET
}

/// Application-startup entry: build the shared scheduler program once from the
/// original scheduler runner/notification owner, bind it to the global pool
/// (which installs the global primary) and catch up any already-loaded
/// workspace primaries. I's `AppState::register_scheduler_tools` calls this
/// after the scheduler/cron runtime exists and before external traffic.
///
/// A missing runner or pool is reported and returns `None`; this function
/// never borrows another catalog or installs globally into a workspace.
pub(crate) async fn install_scheduler_tools_for_app(
    state: &Arc<crate::state::AppState>,
) -> Option<PrimaryToolInstallReceipt> {
    if state.scheduler.runner.is_none() {
        tracing::warn!("scheduled task tools require a running scheduler");
        return None;
    }
    let service = match crate::scheduler::ScheduleService::for_app(state) {
        Ok(service) => service,
        Err(error) => {
            tracing::warn!(%error, "scheduled task tools require the original scheduler service");
            return None;
        }
    };
    let program = PrimaryToolProgram::for_scheduler(Arc::new(service));
    let Some(pool) = state.connection.pool.clone() else {
        tracing::warn!("scheduled task tools require the application AgentPool");
        return None;
    };
    // Bind before installing so a concurrent workspace fork inherits the same
    // program; the pool method then ensures the global primary exactly once.
    let global = pool.bind_primary_tool_program(program.clone()).await;

    let mut failures = Vec::new();
    match state.workspace.runtimes.loaded_execution_controls().await {
        Ok(controls) => {
            for (workspace_id, _generation, runtime, _lease) in controls {
                let owner = PrimaryToolOwner::Workspace {
                    workspace_id: workspace_id.to_string(),
                };
                if let Some(receipt) = runtime
                    .pool()
                    .ensure_primary_tool_assembly_with(owner.clone(), program.clone())
                    .await
                {
                    tracing::info!(
                        owner = ?receipt.owner,
                        outcome = ?receipt.outcome,
                        schema_bytes = receipt.schema_stats.schema_bytes,
                        estimated_tokens = receipt.schema_stats.estimated_tokens,
                        "loaded workspace primary scheduler tools reconciled"
                    );
                    if let PrimaryToolInstallOutcome::Failed { reason } = &receipt.outcome {
                        failures.push(format!("{}: {reason}", owner.label()));
                    }
                } else {
                    failures.push(format!(
                        "{}: scheduler tool assembly receipt is unavailable",
                        owner.label()
                    ));
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, "scheduled task tools could not inspect loaded workspace primaries");
            failures.push(format!(
                "loaded workspace primaries are unavailable: {error}"
            ));
        }
    }
    aggregate_install_receipts(global, failures)
}

fn aggregate_install_receipts(
    global: Option<PrimaryToolInstallReceipt>,
    failures: Vec<String>,
) -> Option<PrimaryToolInstallReceipt> {
    if failures.is_empty() {
        return global;
    }
    let stats = global
        .as_ref()
        .map(|receipt| receipt.schema_stats.clone())
        .unwrap_or(ToolSchemaStats {
            tool_count: 0,
            schema_bytes: usize::MAX,
            estimated_tokens: usize::MAX,
        });
    Some(failed_receipt(
        PrimaryToolOwner::Global,
        failures.join(" | "),
        stats,
    ))
}

#[cfg(test)]
struct TestScheduleTool {
    name: &'static str,
}

#[cfg(test)]
impl Tool for TestScheduleTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "test scheduler tool"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    fn execute_with_context<'a>(
        &'a self,
        _parameters: echo_agent::tools::ToolParameters,
        _ctx: &'a echo_agent::tools::ToolContext,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<echo_agent::tools::ToolResult>>
    {
        Box::pin(async move {
            Ok(echo_agent::tools::ToolResult::success(
                "test scheduler tool",
            ))
        })
    }
}

/// Test-only program over the canonical six names, backed by inert tools.
#[cfg(test)]
pub(crate) fn test_primary_tool_program() -> Arc<PrimaryToolProgram> {
    test_primary_tool_program_with(PRIMARY_SCHEDULER_TOOL_NAMES)
}

#[cfg(test)]
pub(crate) fn test_primary_tool_program_with(
    names: &'static [&'static str],
) -> Arc<PrimaryToolProgram> {
    PrimaryToolProgram::for_tools(move || {
        names
            .iter()
            .map(|name| Box::new(TestScheduleTool { name }) as Box<dyn Tool>)
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::agent::{AgentInvocationContext, AgentRunSnapshot, ReactAgentBuilder};
    use echo_agent::testing::MockLlmClient;
    use echo_agent::tools::{ToolContext, ToolParameters, ToolSchemaStats, ToolSearchTool};
    use std::collections::HashSet;

    async fn test_agent() -> anyhow::Result<AgentHandle> {
        let agent = ReactAgentBuilder::new()
            .llm_client(Arc::new(MockLlmClient::new()))
            .system_prompt("primary tool assembly test")
            .enable_tools()
            .build()?;
        Ok(AgentHandle::new(agent))
    }

    fn request_surface_names(snapshot: &AgentRunSnapshot) -> Vec<String> {
        snapshot
            .tools
            .tools_for_llm()
            .into_iter()
            .map(|definition| definition.function.name)
            .collect()
    }

    async fn tool_search_context(
        agent: &AgentHandle,
        visible_tools: HashSet<String>,
    ) -> anyhow::Result<(Arc<ToolManager>, AgentRunSnapshot, ToolContext)> {
        let snapshot = agent
            .read(|agent| {
                AgentRunSnapshot::from_agent_with_invocation(
                    agent,
                    &AgentInvocationContext {
                        visible_tools: Some(visible_tools),
                        ..Default::default()
                    },
                )
            })
            .await;
        let visibility = snapshot
            .tools
            .visibility
            .clone()
            .ok_or_else(|| anyhow::anyhow!("invocation visibility missing"))?;
        let manager = agent.read(|agent| agent.tool_manager().clone()).await;
        let context = ToolContext {
            tool_visibility: Some(visibility),
            ..Default::default()
        };
        Ok((manager, snapshot, context))
    }

    #[tokio::test]
    async fn primary_tool_binding_installs_six_once_for_a_real_catalog_identity()
    -> anyhow::Result<()> {
        let agent = test_agent().await?;
        let slot = PrimaryToolBindingSlot::new();
        let program = test_primary_tool_program();

        let first =
            install_primary_tools(&agent, PrimaryToolOwner::Global, &program, None, &slot).await;
        assert_eq!(first.installed_names, PRIMARY_SCHEDULER_TOOL_NAMES.to_vec());
        assert_eq!(
            first.outcome,
            PrimaryToolInstallOutcome::Installed {
                first: true,
                added: 6,
                replaced: 0,
            }
        );
        assert!(receipt_within_budget(&first.schema_stats));

        let names = agent.read(|agent| agent.tool_names()).await;
        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            assert_eq!(
                names
                    .iter()
                    .filter(|name| name.as_str() == *required)
                    .count(),
                1,
                "catalog contains duplicate {required}"
            );
        }
        let visible = crate::tool_exposure::initial_visible_tools(&names);
        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            assert!(
                visible.contains(*required),
                "first-turn surface lacks {required}"
            );
        }

        let second =
            install_primary_tools(&agent, PrimaryToolOwner::Global, &program, None, &slot).await;
        assert_eq!(second.outcome, PrimaryToolInstallOutcome::Reused);
        assert_eq!(slot.install_count(), 1);
        assert_eq!(slot.attempt_count(), 2);
        let after = agent.read(|agent| agent.tool_names()).await;
        assert_eq!(names.len(), after.len());
        Ok(())
    }

    #[tokio::test]
    async fn replaced_or_removed_tool_witness_triggers_reinstall() -> anyhow::Result<()> {
        let agent = test_agent().await?;
        let slot = PrimaryToolBindingSlot::new();
        let program = test_primary_tool_program();
        let first =
            install_primary_tools(&agent, PrimaryToolOwner::Global, &program, None, &slot).await;
        assert!(matches!(
            first.outcome,
            PrimaryToolInstallOutcome::Installed { first: true, .. }
        ));

        agent
            .write(|agent| {
                agent.remove_tool("schedule_create");
            })
            .await;
        let after_remove =
            install_primary_tools(&agent, PrimaryToolOwner::Global, &program, None, &slot).await;
        assert_eq!(
            after_remove.outcome,
            PrimaryToolInstallOutcome::Installed {
                first: false,
                added: 1,
                replaced: 5,
            }
        );
        assert_eq!(slot.install_count(), 2);

        agent
            .write(|agent| {
                agent.replace_tool(Box::new(TestScheduleTool {
                    name: "schedule_list",
                }));
            })
            .await;
        let after_replace =
            install_primary_tools(&agent, PrimaryToolOwner::Global, &program, None, &slot).await;
        assert_eq!(
            after_replace.outcome,
            PrimaryToolInstallOutcome::Installed {
                first: false,
                added: 0,
                replaced: 6,
            }
        );
        assert_eq!(slot.install_count(), 3);
        let restored = agent
            .read(|agent| agent.tool_manager().get_tool("schedule_list"))
            .await
            .ok_or_else(|| anyhow::anyhow!("schedule_list missing after reinstall"))?;
        assert_eq!(restored.description(), "test scheduler tool");
        Ok(())
    }

    #[tokio::test]
    async fn independent_primaries_each_receive_six_scheduler_tools() -> anyhow::Result<()> {
        let a = test_agent().await?;
        let b = test_agent().await?;
        let program = test_primary_tool_program();
        let slot_a = PrimaryToolBindingSlot::new();
        let slot_b = PrimaryToolBindingSlot::new();
        let receipt_a = install_primary_tools(
            &a,
            PrimaryToolOwner::Workspace {
                workspace_id: "workspace-a".to_string(),
            },
            &program,
            None,
            &slot_a,
        )
        .await;
        let receipt_b = install_primary_tools(
            &b,
            PrimaryToolOwner::Workspace {
                workspace_id: "workspace-b".to_string(),
            },
            &program,
            None,
            &slot_b,
        )
        .await;
        assert!(matches!(
            receipt_a.outcome,
            PrimaryToolInstallOutcome::Installed {
                first: true,
                added: 6,
                replaced: 0,
            }
        ));
        assert!(matches!(
            receipt_b.outcome,
            PrimaryToolInstallOutcome::Installed {
                first: true,
                added: 6,
                replaced: 0,
            }
        ));
        let manager_a = a.read(|agent| agent.tool_manager().clone()).await;
        let manager_b = b.read(|agent| agent.tool_manager().clone()).await;
        assert!(!Arc::ptr_eq(&manager_a, &manager_b));
        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            assert!(manager_a.get_tool(required).is_some());
            assert!(manager_b.get_tool(required).is_some());
        }
        Ok(())
    }

    #[tokio::test]
    async fn pooled_view_reuses_primary_schedule_registration_without_second_install()
    -> anyhow::Result<()> {
        let primary = test_agent().await?;
        let slot = PrimaryToolBindingSlot::new();
        let program = test_primary_tool_program();
        let receipt =
            install_primary_tools(&primary, PrimaryToolOwner::Global, &program, None, &slot).await;
        assert!(matches!(
            receipt.outcome,
            PrimaryToolInstallOutcome::Installed { first: true, .. }
        ));
        let manager = primary.read(|agent| agent.tool_manager().clone()).await;

        let pooled = {
            let agent = ReactAgentBuilder::new()
                .llm_client(Arc::new(MockLlmClient::new()))
                .system_prompt("pooled tool assembly test")
                .enable_tools()
                .enable_subagent()
                .build()?;
            AgentHandle::new(agent)
        };
        pooled
            .write(|agent| agent.share_tool_manager(manager.clone(), None))
            .await;

        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            let primary_tool = primary
                .read(|agent| agent.tool_manager().get_tool(required))
                .await;
            let pooled_tool = pooled
                .read(|agent| agent.tool_manager().get_tool(required))
                .await;
            let primary_tool =
                primary_tool.ok_or_else(|| anyhow::anyhow!("primary missing {required}"))?;
            let pooled_tool =
                pooled_tool.ok_or_else(|| anyhow::anyhow!("pooled view missing {required}"))?;
            assert!(
                Arc::ptr_eq(&primary_tool, &pooled_tool),
                "pooled view for {required} is not the primary registration"
            );
        }
        assert_eq!(slot.install_count(), 1);
        let pooled_names = pooled.read(|agent| agent.tool_names()).await;
        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            assert!(pooled_names.iter().any(|name| name == required));
        }
        Ok(())
    }

    #[tokio::test]
    async fn disabled_schedule_tool_is_hidden_and_tool_search_cannot_activate_it()
    -> anyhow::Result<()> {
        let agent = test_agent().await?;
        let slot = PrimaryToolBindingSlot::new();
        let program = test_primary_tool_program();
        install_primary_tools(&agent, PrimaryToolOwner::Global, &program, None, &slot).await;

        let snapshot = agent
            .read(|agent| {
                let mut disabled = HashSet::new();
                disabled.insert("schedule_pause".to_string());
                AgentRunSnapshot::from_agent_with_invocation(
                    agent,
                    &AgentInvocationContext {
                        visible_tools: Some(HashSet::from(["tool_search".to_string()])),
                        disabled_tools: Some(disabled),
                        ..Default::default()
                    },
                )
            })
            .await;
        let visible = request_surface_names(&snapshot);
        assert!(!visible.contains(&"schedule_pause".to_string()));
        let visibility = snapshot
            .tools
            .visibility
            .clone()
            .ok_or_else(|| anyhow::anyhow!("invocation visibility missing"))?;
        assert!(!visibility.is_eligible("schedule_pause"));
        assert!(visibility.is_eligible("schedule_create"));

        let manager = agent.read(|agent| agent.tool_manager().clone()).await;
        let context = ToolContext {
            tool_visibility: Some(visibility.clone()),
            ..Default::default()
        };
        let search = ToolSearchTool::new(Arc::downgrade(&manager));
        let result = search
            .execute_with_context(
                ToolParameters::from([
                    ("query".to_string(), serde_json::json!("schedule")),
                    ("limit".to_string(), serde_json::json!(10)),
                ]),
                &context,
            )
            .await
            .map_err(|error| anyhow::anyhow!("tool_search failed: {error}"))?;
        assert!(result.success);
        assert!(result.output.contains("schedule_create"));
        assert!(!result.output.contains("schedule_pause"));
        assert!(!visibility.is_visible("schedule_pause"));
        Ok(())
    }

    #[tokio::test]
    async fn tool_search_discovers_and_activates_schedule_tools_by_name_or_schedule()
    -> anyhow::Result<()> {
        let agent = test_agent().await?;
        let slot = PrimaryToolBindingSlot::new();
        let program = test_primary_tool_program();
        install_primary_tools(&agent, PrimaryToolOwner::Global, &program, None, &slot).await;

        let (manager, snapshot, context) =
            tool_search_context(&agent, HashSet::from(["tool_search".to_string()])).await?;
        let visibility = snapshot
            .tools
            .visibility
            .clone()
            .ok_or_else(|| anyhow::anyhow!("invocation visibility missing"))?;
        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            assert!(
                !visibility.is_visible(required),
                "{required} should start in the deferred catalog"
            );
            assert!(visibility.is_eligible(required));
        }
        let search = ToolSearchTool::new(Arc::downgrade(&manager));
        let result = search
            .execute_with_context(
                ToolParameters::from([
                    ("query".to_string(), serde_json::json!("schedule")),
                    ("limit".to_string(), serde_json::json!(10)),
                ]),
                &context,
            )
            .await
            .map_err(|error| anyhow::anyhow!("tool_search failed: {error}"))?;
        assert!(result.success);
        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            assert!(
                result.output.contains(*required),
                "tool_search missed {required}"
            );
            assert!(
                visibility.is_visible(required),
                "tool_search did not activate {required}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn readonly_or_restricted_invocation_cannot_expose_or_activate_schedule_tools()
    -> anyhow::Result<()> {
        let agent = test_agent().await?;
        let slot = PrimaryToolBindingSlot::new();
        let program = test_primary_tool_program();
        install_primary_tools(&agent, PrimaryToolOwner::Global, &program, None, &slot).await;
        let names = agent.read(|agent| agent.tool_names()).await;
        let visible = crate::tool_exposure::initial_visible_tools(&names);

        let readonly_snapshot = agent
            .read(|agent| {
                AgentRunSnapshot::from_agent_with_invocation(
                    agent,
                    &AgentInvocationContext {
                        visible_tools: Some(visible),
                        tool_access: Some(echo_agent::tools::ToolAccess::ReadOnly),
                        ..Default::default()
                    },
                )
            })
            .await;
        let readonly_names = request_surface_names(&readonly_snapshot);
        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            assert!(!readonly_names.contains(&required.to_string()));
        }
        let visibility = readonly_snapshot
            .tools
            .visibility
            .clone()
            .ok_or_else(|| anyhow::anyhow!("readonly invocation visibility missing"))?;
        assert!(!visibility.is_eligible("schedule_create"));

        let restricted_snapshot = agent
            .read(|agent| {
                AgentRunSnapshot::from_agent_with_invocation(
                    agent,
                    &AgentInvocationContext {
                        allowed_tools: Some(HashSet::from(["read_file".to_string()])),
                        ..Default::default()
                    },
                )
            })
            .await;
        let restricted_names = request_surface_names(&restricted_snapshot);
        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            assert!(!restricted_names.contains(&required.to_string()));
        }
        let visibility = restricted_snapshot
            .tools
            .visibility
            .clone()
            .ok_or_else(|| anyhow::anyhow!("restricted invocation visibility missing"))?;
        assert!(!visibility.is_eligible("schedule_create"));
        Ok(())
    }

    #[tokio::test]
    async fn incomplete_program_fails_without_publishing_or_borrowing_another_catalog()
    -> anyhow::Result<()> {
        let agent = test_agent().await?;
        let slot = PrimaryToolBindingSlot::new();
        let incomplete = test_primary_tool_program_with(&PRIMARY_SCHEDULER_TOOL_NAMES[..5]);
        let failed =
            install_primary_tools(&agent, PrimaryToolOwner::Global, &incomplete, None, &slot).await;
        assert!(matches!(
            failed.outcome,
            PrimaryToolInstallOutcome::Failed { .. }
        ));
        assert_eq!(slot.install_count(), 0);
        let names = agent.read(|agent| agent.tool_names()).await;
        for required in PRIMARY_SCHEDULER_TOOL_NAMES {
            assert!(!names.iter().any(|name| name == required));
        }

        let full = test_primary_tool_program();
        let retry =
            install_primary_tools(&agent, PrimaryToolOwner::Global, &full, None, &slot).await;
        assert_eq!(
            retry.outcome,
            PrimaryToolInstallOutcome::Installed {
                first: true,
                added: 6,
                replaced: 0,
            }
        );
        assert_eq!(slot.install_count(), 1);
        Ok(())
    }

    fn isolated_budget_child() -> anyhow::Result<bool> {
        const ENV: &str = "ECHO_06A_PRIMARY_BUDGET_CHILD";
        if std::env::var_os(ENV).is_some() {
            return Ok(false);
        }
        let selector =
            "tool_assembly::tests::three_domain_primary_request_schema_stays_within_budget";
        let temp = tempfile::tempdir()?.keep();
        let executable = std::env::current_exe()?;
        let output = std::process::Command::new(&executable)
            .args(["--exact", selector, "--nocapture"])
            .env(ENV, "1")
            .env("EKO_DATA_DIR", temp.join("user-data"))
            .output()?;
        crate::runtime::persist_isolated_native_test_output(&temp, selector, &executable, &output)?;
        assert!(
            output.status.success(),
            "isolated 06a budget test failed:{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(true)
    }

    #[tokio::test]
    async fn three_domain_primary_request_schema_stays_within_budget() -> anyhow::Result<()> {
        if isolated_budget_child()? {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let global_dir = root.path().join("global");
        std::fs::create_dir_all(&global_dir)?;
        let mut config = crate::config::EkoConfig::default();
        config.model.default_model_id = Some("fixture:06a-budget".to_string());
        config.model_providers.insert(
            "fixture".to_string(),
            crate::config::ModelProviderConfig {
                base_url: Some("http://127.0.0.1:9/v1".to_string()),
                requires_api_key: false,
                ..Default::default()
            },
        );
        config
            .configured_models
            .push(crate::config::ConfiguredModel {
                id: "fixture:06a-budget".to_string(),
                provider: "fixture".to_string(),
                model: "06a-budget-model".to_string(),
                ..Default::default()
            });
        let runtime = crate::runtime::AgentRuntime::bootstrap(
            &config,
            crate::infra::AgentCreateParams {
                working_dir: Some(global_dir),
                ..Default::default()
            },
            root.path().join("missing-mcp.json"),
        )
        .await?;
        let services = crate::runtime::ApplicationServices::compose(
            &runtime,
            None,
            None,
            echo_agent::tools::permission::PermissionMode::Default,
        )
        .await?;
        let state = services.app_state.clone();

        let mut scopes = Vec::new();
        scopes.push((
            "global".to_string(),
            state
                .workspace_access()
                .chat_runtime_for_scope("global")
                .await?,
        ));
        for (name, directory) in [
            ("06a-budget-a", "workspace-a"),
            ("06a-budget-b", "workspace-b"),
        ] {
            let path = root.path().join(directory);
            std::fs::create_dir_all(&path)?;
            let workspace = state.workspace.registry.create_at(
                name,
                crate::workspace::WorkspaceKind::General,
                path,
            )?;
            scopes.push((
                name.to_string(),
                state
                    .workspace_access()
                    .chat_runtime_for_scope(workspace.id.as_str())
                    .await?,
            ));
        }

        let mut managers = Vec::new();
        for (scope, scope_runtime) in &scopes {
            let agent = scope_runtime.primary_agent();
            let names = agent.read(|agent| agent.tool_names()).await;
            for required in PRIMARY_SCHEDULER_TOOL_NAMES {
                assert!(
                    names.iter().any(|name| name == required),
                    "scope {scope} did not register scheduler tool {required}"
                );
            }
            // 对每个真实装配域分别按名称激活，避免只用手写注册表验证延迟工具。
            for deferred in [
                "list_dir",
                "diff",
                "recall",
                "search_memory",
                "list_cells",
                "watch_cell",
                "interrupt_command_cell_watch",
            ] {
                let visible = crate::tool_exposure::initial_visible_tools(&names);
                assert!(!visible.contains(deferred));
                let (manager, snapshot, context) = tool_search_context(&agent, visible).await?;
                let search = manager
                    .get_tool("tool_search")
                    .ok_or_else(|| anyhow::anyhow!("missing tool_search"))?;
                let result = search
                    .execute_with_context(
                        ToolParameters::from([
                            ("query".into(), serde_json::json!(deferred)),
                            ("limit".into(), serde_json::json!(1)),
                        ]),
                        &context,
                    )
                    .await?;
                assert!(
                    result.success
                        && request_surface_names(&snapshot)
                            .iter()
                            .any(|name| name == deferred),
                    "{scope} cannot discover {deferred}: {}",
                    result.output
                );
                let stats = ToolManager::schema_stats_for(&snapshot.tools.tools_for_llm())?;
                assert!(
                    stats.schema_bytes <= PRIMARY_REQUEST_SCHEMA_BYTE_BUDGET
                        && stats.estimated_tokens <= PRIMARY_REQUEST_SCHEMA_TOKEN_BUDGET,
                    "{scope} {deferred} {stats:?}"
                );
            }
            let profiles = [
                ("chat", crate::tool_exposure::initial_visible_tools(&names)),
                (
                    "task-run",
                    crate::tool_exposure::initial_visible_tools_for_task_run(&names),
                ),
            ];
            for (profile, visible) in profiles {
                for required in PRIMARY_SCHEDULER_TOOL_NAMES {
                    assert!(
                        visible.contains(*required),
                        "scope {scope} {profile} surface did not expose scheduler tool {required}"
                    );
                }
                let snapshot = agent
                    .read(|agent| {
                        AgentRunSnapshot::from_agent_with_invocation(
                            agent,
                            &AgentInvocationContext {
                                visible_tools: Some(visible),
                                disabled_tools: Some(crate::tool_exposure::disabled_tools()),
                                ..Default::default()
                            },
                        )
                    })
                    .await;
                let definitions = snapshot.tools.tools_for_llm();
                let stats: ToolSchemaStats = ToolManager::schema_stats_for(&definitions)?;
                assert!(
                    (14..=27).contains(&stats.tool_count),
                    "{scope} {profile}: {stats:?}"
                );
                eprintln!(
                    "06a primary request schema scope={scope} profile={profile} tools={} schema_bytes={} estimated_tokens={}",
                    stats.tool_count, stats.schema_bytes, stats.estimated_tokens
                );
                assert!(
                    stats.schema_bytes <= PRIMARY_REQUEST_SCHEMA_BYTE_BUDGET,
                    "scope {scope} {profile} schema bytes {} exceed {}",
                    stats.schema_bytes,
                    PRIMARY_REQUEST_SCHEMA_BYTE_BUDGET
                );
                assert!(
                    stats.estimated_tokens <= PRIMARY_REQUEST_SCHEMA_TOKEN_BUDGET,
                    "scope {scope} {profile} estimated tokens {} exceed {}",
                    stats.estimated_tokens,
                    PRIMARY_REQUEST_SCHEMA_TOKEN_BUDGET
                );
            }
            managers.push(agent.read(|agent| agent.tool_manager().clone()).await);
        }
        for left in 0..managers.len() {
            for right in (left + 1)..managers.len() {
                assert!(
                    !Arc::ptr_eq(&managers[left], &managers[right]),
                    "primary catalogs must be independent per scope"
                );
            }
        }
        Ok(())
    }
    #[test]
    fn workspace_install_failure_closes_global_startup_gate() {
        let receipt = PrimaryToolInstallReceipt {
            owner: PrimaryToolOwner::Global,
            installed_names: PRIMARY_SCHEDULER_TOOL_NAMES.to_vec(),
            outcome: PrimaryToolInstallOutcome::Reused,
            schema_stats: ToolSchemaStats {
                tool_count: 6,
                schema_bytes: 100,
                estimated_tokens: 25,
            },
        };
        let result = aggregate_install_receipts(
            Some(receipt),
            vec!["workspace-a: installation failed".into()],
        );
        assert!(
            matches!(result.map(|receipt| receipt.outcome), Some(PrimaryToolInstallOutcome::Failed { reason }) if reason.contains("workspace-a"))
        );
        assert!(matches!(
            aggregate_install_receipts(None, vec!["workspace list failed".into()])
                .map(|receipt| receipt.outcome),
            Some(PrimaryToolInstallOutcome::Failed { .. })
        ));
    }

    #[test]
    fn schema_budget_rejects_unknown_and_oversized_measurements() {
        assert!(receipt_within_budget(&ToolSchemaStats {
            tool_count: 6,
            schema_bytes: 16_000,
            estimated_tokens: 4_000
        }));
        assert!(!receipt_within_budget(&ToolSchemaStats {
            tool_count: 6,
            schema_bytes: 16_001,
            estimated_tokens: 4_000
        }));
        assert!(!receipt_within_budget(&ToolSchemaStats {
            tool_count: 6,
            schema_bytes: 16_000,
            estimated_tokens: 4_001
        }));
        assert!(!receipt_within_budget(&ToolSchemaStats {
            tool_count: 6,
            schema_bytes: usize::MAX,
            estimated_tokens: usize::MAX
        }));
    }

    #[test]
    fn final_request_schema_rejects_large_discovered_tools_without_dropping_them() {
        let tool = echo_agent::llm::ToolDefinition {
            tool_type: "function".into(),
            function: echo_agent::llm::types::FunctionSpec {
                name: "custom_mcp_tool".into(),
                description: "description".repeat(2000),
                parameters: serde_json::json!({"type":"object"}),
                strict: None,
            },
        };
        let request = echo_agent::llm::ChatRequest::new(Vec::new()).with_tools(vec![tool]);
        assert!(
            validate_model_tool_schema(&request)
                .is_err_and(|error| error.to_string().contains("tool_schema_budget_exceeded"))
        );
        assert_eq!(request.tools.as_ref().map(Vec::len), Some(1));
        assert!(validate_model_tool_schema(&echo_agent::llm::ChatRequest::default()).is_ok());
    }
}
