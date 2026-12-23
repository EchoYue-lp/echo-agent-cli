use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use clap::{Parser, ValueEnum};
use echo_agent::agent::AgentEvent;
use echo_agent::human_loop::{
    HumanLoopKind, HumanLoopProvider, HumanLoopRequest, HumanLoopResponse,
};
use echo_agent::memory::NewConversation;
use echo_agent::tools::cell::{CommandCellOwner, CommandCellRequest};
use echo_agent_app_core::api::agent_control::{
    AgentControlService, AgentMessageRequest, AgentTarget, OrdinaryInvocationTarget,
};
use echo_agent_app_core::api::agent_pool::agent_execution_resource_snapshot;
use echo_agent_app_core::api::chat_driver::{ChatDriverEvent, ChatSink, TurnOutcome};
use echo_agent_app_core::api::chat_event_log::{
    ChatEventEnvelope, ChatSurface, bind_scoped_surface_chat_sink,
};
use echo_agent_app_core::api::chat_resources::ChatResources;
use echo_agent_app_core::api::config;
use echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface;
use echo_agent_app_core::api::prepared_turn::{PreparedUserTurn, UserTurnInput};
use echo_agent_app_core::api::runtime::{AgentRuntime, ApplicationServices};
use echo_agent_app_core::api::tasks::task_runtime::agent_invocation_store::{
    AgentInvocationOutcome, AgentInvocationStatus, AgentInvocationStore,
};
use echo_agent_app_core::api::tasks::task_runtime::command_cells::CommandCellWatchReceipt;
use echo_agent_app_core::api::tasks::task_runtime::store::RunTurnClaimOutcome;
use echo_agent_app_core::api::tasks::task_runtime::{
    AttendedMode, DomainProfile, RunTurnOrigin, RunTurnStatus, RuntimeEventKind, TaskRunStatus,
    TurnVisibility, process_execution_resource_snapshot,
};
use echo_agent_app_core::api::workspace::WorkspaceKind;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const WORKSPACE_COUNT: usize = 3;
const CONVERSATIONS_PER_WORKSPACE: usize = 3;
const CELL_WAVE_SECONDS: u64 = 60;
const RESTART_COUNT: u64 = 2;
const COMMAND_CELL_WATCH_SECONDS: u64 = 60;
const COMMAND_CELL_WATCH_READY_WAIT: Duration = Duration::from_secs(120);
const CONTROL_RUN_ID: &str = "lh6-control-run";
const CONTROL_TURN_ID: &str = "lh6-control-turn";
const RETRY_FINGERPRINT: &str = "lh6-injected-provider-5xx";

#[derive(Debug, Parser)]
#[command(name = "lh6-product-soak")]
struct Args {
    #[arg(long, default_value_t = 7_200)]
    duration_seconds: u64,
    #[arg(long)]
    output_dir: PathBuf,
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    project: PathBuf,
    /// Acceptance evidence tier. Omitted non-probe runs remain the final two-hour gate.
    #[arg(long, value_enum)]
    acceptance_tier: Option<AcceptanceTier>,
    /// Exercise the complete path without producing acceptance evidence.
    #[arg(long, default_value_t = false)]
    probe: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum AcceptanceTier {
    OneHour,
    FinalTwoHour,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum EvidenceTier {
    Probe,
    OneHour,
    FinalTwoHour,
}

impl EvidenceTier {
    fn from_args(args: &Args) -> Result<Self> {
        match (args.probe, args.acceptance_tier) {
            (true, Some(_)) => Err(anyhow!("--probe cannot be combined with --acceptance-tier")),
            (true, None) => Ok(Self::Probe),
            (false, Some(AcceptanceTier::OneHour)) => Ok(Self::OneHour),
            (false, Some(AcceptanceTier::FinalTwoHour) | None) => Ok(Self::FinalTwoHour),
        }
    }

    fn minimum_duration_seconds(self) -> u64 {
        match self {
            Self::Probe => 60,
            Self::OneHour => 3_600,
            Self::FinalTwoHour => 7_200,
        }
    }

    fn validate_duration(self, duration_seconds: u64) -> Result<()> {
        let minimum_seconds = self.minimum_duration_seconds();
        ensure!(
            duration_seconds >= minimum_seconds,
            "LH6 {self:?} duration must be at least {minimum_seconds} seconds"
        );
        Ok(())
    }

    fn completion_status(self) -> &'static str {
        match self {
            Self::Probe => "probe_passed",
            Self::OneHour | Self::FinalTwoHour => "passed",
        }
    }
}

#[derive(Debug, Clone)]
struct Address {
    workspace_id: String,
    conversation_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SurfaceCounts {
    gui: u64,
    tui: u64,
    cli: u64,
    channel: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PeakResources {
    agent_active: usize,
    agent_limit: usize,
    subagent_active: usize,
    subagent_limit: usize,
    shell_active: usize,
    shell_limit: usize,
    write_active: usize,
    write_limit: usize,
    llm_active: usize,
    llm_limit: usize,
}

impl PeakResources {
    fn observe(&mut self) -> Result<()> {
        let agent = agent_execution_resource_snapshot();
        let execution = process_execution_resource_snapshot();
        ensure!(
            agent.active <= agent.limit,
            "Agent execution limit exceeded"
        );
        ensure!(
            execution.within_limits(),
            "TaskRuntime process limit exceeded"
        );
        self.agent_active = self.agent_active.max(agent.active);
        self.agent_limit = agent.limit;
        self.subagent_active = self.subagent_active.max(execution.subagent_active);
        self.subagent_limit = execution.subagent_limit;
        self.shell_active = self.shell_active.max(execution.shell_active);
        self.shell_limit = execution.shell_limit;
        self.write_active = self.write_active.max(execution.write_active);
        self.write_limit = execution.write_limit;
        self.llm_active = self.llm_active.max(execution.llm_active);
        self.llm_limit = execution.llm_limit;
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Ledger {
    schema_version: u32,
    status: String,
    tier: EvidenceTier,
    cli_commit: String,
    framework_commit: String,
    provider_id: String,
    model_id: String,
    started_at: String,
    completed_at: Option<String>,
    required_duration_seconds: u64,
    actual_duration_millis: u64,
    workspaces: usize,
    conversations: usize,
    provider_turns: u64,
    provider_failures: u64,
    command_cells: u64,
    command_cell_watch_ready: u64,
    hitl_responses: u64,
    controlled_restarts: u64,
    provider_retry_injections: u64,
    compactions: u64,
    subagent_controls: u64,
    terminal_events: u64,
    identity_failures: u64,
    duplicate_terminal_failures: u64,
    resource_failures: u64,
    surface_counts: SurfaceCounts,
    peak_resources: PeakResources,
    workspace_database_sha256: BTreeMap<String, String>,
}

impl Ledger {
    fn new(
        tier: EvidenceTier,
        cli_commit: String,
        framework_commit: String,
        provider_id: String,
        model_id: String,
        required_duration_seconds: u64,
    ) -> Self {
        Self {
            schema_version: 3,
            status: "running".to_string(),
            tier,
            cli_commit,
            framework_commit,
            provider_id,
            model_id,
            started_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
            required_duration_seconds,
            actual_duration_millis: 0,
            workspaces: WORKSPACE_COUNT,
            conversations: WORKSPACE_COUNT.saturating_mul(CONVERSATIONS_PER_WORKSPACE),
            provider_turns: 0,
            provider_failures: 0,
            command_cells: 0,
            command_cell_watch_ready: 0,
            hitl_responses: 0,
            controlled_restarts: 0,
            provider_retry_injections: 0,
            compactions: 0,
            subagent_controls: 0,
            terminal_events: 0,
            identity_failures: 0,
            duplicate_terminal_failures: 0,
            resource_failures: 0,
            surface_counts: SurfaceCounts::default(),
            peak_resources: PeakResources::default(),
            workspace_database_sha256: BTreeMap::new(),
        }
    }

    fn required_duration_millis(&self) -> u64 {
        self.required_duration_seconds.saturating_mul(1_000)
    }
}

struct LedgerFailureGuard {
    path: PathBuf,
    armed: bool,
}

impl LedgerFailureGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LedgerFailureGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(bytes) = std::fs::read(&self.path) else {
            return;
        };
        let Ok(mut ledger) = serde_json::from_slice::<Ledger>(&bytes) else {
            return;
        };
        ledger.status = "failed".to_string();
        ledger.completed_at = Some(chrono::Utc::now().to_rfc3339());
        if let Ok(bytes) = serde_json::to_vec_pretty(&ledger) {
            let _ = echo_agent::utils::fs::atomic_write(&self.path, &bytes);
        }
    }
}

struct AutoHitlProvider {
    responses: AtomicU64,
}

impl AutoHitlProvider {
    fn new() -> Self {
        Self {
            responses: AtomicU64::new(0),
        }
    }
}

impl HumanLoopProvider for AutoHitlProvider {
    fn request(
        &self,
        request: HumanLoopRequest,
    ) -> BoxFuture<'_, echo_agent::error::Result<HumanLoopResponse>> {
        self.responses.fetch_add(1, Ordering::AcqRel);
        Box::pin(async move {
            Ok(match request.kind {
                HumanLoopKind::Approval => HumanLoopResponse::Approved,
                HumanLoopKind::Input => HumanLoopResponse::Text("lh6-hitl-response".to_string()),
                HumanLoopKind::Selection => HumanLoopResponse::Selection {
                    selection: request
                        .options
                        .as_ref()
                        .and_then(|options| options.first())
                        .cloned()
                        .unwrap_or_else(|| "continue".to_string()),
                    instructions: Some("LH6 automated acceptance response".to_string()),
                },
            })
        })
    }
}

#[derive(Default)]
struct SinkMetrics {
    terminal_events: u64,
    typed_watch_receipts: u64,
}

struct MetricsSink {
    metrics: Arc<Mutex<SinkMetrics>>,
}

impl ChatSink for MetricsSink {
    fn on_event(&self, _event: ChatDriverEvent) -> bool {
        false
    }

    fn on_journaled_event(&self, envelope: ChatEventEnvelope) -> bool {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let ChatDriverEvent::Agent(event) = envelope.payload {
            match event.payload {
                AgentEvent::ToolResult { name, result, .. }
                    if name == "watch_cell"
                        && result.success
                        && serde_json::from_str::<CommandCellWatchReceipt>(&result.output)
                            .is_ok() =>
                {
                    metrics.typed_watch_receipts = metrics.typed_watch_receipts.saturating_add(1);
                }
                AgentEvent::FinalAnswer(_) | AgentEvent::Cancelled | AgentEvent::Error { .. } => {
                    metrics.terminal_events = metrics.terminal_events.saturating_add(1);
                }
                _ => {}
            }
        }
        true
    }
}

struct ProductContext {
    runtime: AgentRuntime,
    services: ApplicationServices,
    hitl_registration: Option<echo_agent_app_core::api::hitl::HitlProviderRegistration>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let tier = EvidenceTier::from_args(&args)?;
    tier.validate_duration(args.duration_seconds)?;
    ensure!(args.config.is_file(), "provider config does not exist");
    ensure!(args.project.is_dir(), "project root does not exist");
    echo_agent_cli::configure_data_root()?;
    let repo_root = git_repo_root()?;
    let framework_root = sibling_framework_root(&repo_root)?;
    if !args.probe {
        ensure_clean_worktree(&repo_root)?;
        ensure_clean_worktree(&framework_root)?;
    }
    let cli_commit = git_head(&repo_root)?;
    let framework_commit = git_head(&framework_root)?;
    std::fs::create_dir_all(&args.output_dir)?;
    let ledger_path = args.output_dir.join("ledger.json");
    ensure!(
        !ledger_path.exists(),
        "refusing to overwrite an existing LH6 ledger"
    );

    let config_path = args.config.to_string_lossy().to_string();
    let mut app_config = config::load_config(Some(&config_path)).map_err(anyhow::Error::msg)?;
    config::apply_env_overrides(&mut app_config);
    let runtime_model =
        echo_agent_app_core::api::model_config::resolve_runtime_model(&app_config, None)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let mut ledger = Ledger::new(
        tier,
        cli_commit,
        framework_commit,
        runtime_model.provider.clone(),
        runtime_model.id.clone(),
        args.duration_seconds,
    );
    write_ledger(&ledger_path, &ledger)?;
    let mut failure_guard = LedgerFailureGuard::new(ledger_path.clone());

    let hitl = Arc::new(AutoHitlProvider::new());
    let started = std::time::Instant::now();
    let addresses = address_list();
    let mut context = Some(bootstrap(&args, &app_config, hitl.clone()).await?);
    ensure_workspaces(
        context
            .as_ref()
            .ok_or_else(|| anyhow!("product context is missing"))?,
        &args.output_dir,
    )?;
    inject_control_events(
        context
            .as_ref()
            .ok_or_else(|| anyhow!("product context is missing"))?,
        &addresses,
        &mut ledger,
    )
    .await?;
    run_provider_wave(
        context
            .as_ref()
            .ok_or_else(|| anyhow!("product context is missing"))?,
        &addresses,
        0,
        true,
        &mut ledger,
    )
    .await?;
    exercise_hitl(
        context
            .as_ref()
            .ok_or_else(|| anyhow!("product context is missing"))?,
        &mut ledger,
    )
    .await?;
    ledger.actual_duration_millis =
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    write_ledger(&ledger_path, &ledger)?;

    let restart_at = [
        args.duration_seconds / 3,
        args.duration_seconds.saturating_mul(2) / 3,
    ];
    let mut next_restart = 0_usize;
    let mut next_cell_wave = 0_u64;
    loop {
        let elapsed_seconds = started.elapsed().as_secs();
        ledger.actual_duration_millis =
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if elapsed_seconds >= next_cell_wave {
            run_cell_wave(
                context
                    .as_ref()
                    .ok_or_else(|| anyhow!("product context is missing"))?,
                &addresses,
                &mut ledger,
            )
            .await?;
            next_cell_wave = elapsed_seconds.saturating_add(CELL_WAVE_SECONDS);
        }
        if let Some(deadline) = restart_at.get(next_restart).copied()
            && elapsed_seconds >= deadline
        {
            let previous = context
                .take()
                .ok_or_else(|| anyhow!("product context is missing before restart"))?;
            previous.shutdown().await?;
            let restarted = bootstrap(&args, &app_config, hitl.clone()).await?;
            ensure_workspaces(&restarted, &args.output_dir)?;
            context = Some(restarted);
            ledger.controlled_restarts = ledger.controlled_restarts.saturating_add(1);
            next_restart = next_restart.saturating_add(1);
            run_provider_wave(
                context
                    .as_ref()
                    .ok_or_else(|| anyhow!("product context is missing after restart"))?,
                &addresses,
                u64::try_from(next_restart).unwrap_or(u64::MAX),
                true,
                &mut ledger,
            )
            .await?;
            exercise_hitl(
                context
                    .as_ref()
                    .ok_or_else(|| anyhow!("product context is missing"))?,
                &mut ledger,
            )
            .await?;
            write_ledger(&ledger_path, &ledger)?;
        }
        if ledger.actual_duration_millis >= ledger.required_duration_millis()
            && next_restart >= restart_at.len()
        {
            break;
        }
        ledger.peak_resources.observe()?;
        write_ledger(&ledger_path, &ledger)?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    run_provider_wave(
        context
            .as_ref()
            .ok_or_else(|| anyhow!("product context is missing"))?,
        &addresses,
        3,
        false,
        &mut ledger,
    )
    .await?;
    let final_context = context
        .take()
        .ok_or_else(|| anyhow!("product context is missing at shutdown"))?;
    let database_paths = final_context.workspace_database_paths().await?;
    final_context.shutdown().await?;

    ensure!(ledger.controlled_restarts == RESTART_COUNT);
    ensure!(ledger.provider_failures == 0);
    ensure!(ledger.identity_failures == 0);
    ensure!(ledger.duplicate_terminal_failures == 0);
    ensure!(ledger.resource_failures == 0);
    ensure!(
        ledger.command_cell_watch_ready >= 2,
        "fewer than two CommandCellWatch results were observed"
    );
    ensure!(
        ledger.hitl_responses >= 2,
        "fewer than two HITL responses were observed"
    );
    ensure!(ledger.compactions >= 1);
    ensure!(ledger.provider_retry_injections >= 1);
    ensure!(ledger.subagent_controls >= 1);
    ensure!(ledger.peak_resources.agent_active > 0);
    ledger.actual_duration_millis =
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    for (workspace, path) in database_paths {
        let mut bytes = std::fs::File::open(&path)
            .with_context(|| format!("open settled workspace database {}", path.display()))?;
        let mut sha256 = Sha256::new();
        std::io::copy(&mut bytes, &mut sha256)?;
        ledger
            .workspace_database_sha256
            .insert(workspace, format!("{:x}", sha256.finalize()));
    }
    ledger.status = tier.completion_status().to_string();
    ledger.completed_at = Some(chrono::Utc::now().to_rfc3339());
    write_ledger(&ledger_path, &ledger)?;
    failure_guard.disarm();
    println!("{}", serde_json::to_string_pretty(&ledger)?);
    Ok(())
}

async fn bootstrap(
    args: &Args,
    app_config: &echo_agent_app_core::api::config::EkoConfig,
    hitl: Arc<AutoHitlProvider>,
) -> Result<ProductContext> {
    let conversation_store = Some(echo_agent_app_core::api::infra::create_conversation_store()?);
    let params = echo_agent_app_core::api::infra::AgentCreateParams {
        model: None,
        system_prompt: None,
        project: Some(args.project.to_string_lossy().to_string()),
        session_id: None,
        conversation_id: Some("lh6-bootstrap".to_string()),
        react_checkpoint_interval: None,
        state_store: None,
        memory_context_suffix: None,
        working_dir: Some(args.project.clone()),
        task_runtime_store: None,
        command_cell_runtime: None,
        product_data_io: None,
        execution_scope: None,
        ..Default::default()
    };
    let mcp_path =
        echo_agent_app_core::api::mcp_config_runtime::resolve_mcp_config_path(None, app_config);
    let runtime = AgentRuntime::bootstrap(app_config, params, mcp_path).await?;
    let hitl_registration = runtime
        .hitl_dispatcher
        .register_owned("lh6-soak", hitl)
        .await;
    let explicit_config = args.config.to_string_lossy();
    let services = ApplicationServices::compose(
        &runtime,
        Some(explicit_config.as_ref()),
        conversation_store,
        echo_agent::tools::permission::PermissionMode::BypassPermissions,
    )
    .await
    .map_err(|error| anyhow::anyhow!("LH6 application bootstrap rolled back: {error}"))?;
    Ok(ProductContext {
        runtime,
        services,
        hitl_registration: Some(hitl_registration),
    })
}

impl ProductContext {
    async fn workspace_database_paths(&self) -> Result<BTreeMap<String, PathBuf>> {
        let mut paths = BTreeMap::new();
        for index in 0..WORKSPACE_COUNT {
            let workspace = format!("lh6-workspace-{index}");
            let runtime = self
                .services
                .app_state
                .workspace_access()
                .chat_runtime_for_scope(&workspace)
                .await?;
            let database = runtime.sqlite_database().map_err(anyhow::Error::msg)?;
            ensure!(database.workspace_id() == Some(workspace.as_str()));
            ensure!(!paths.values().any(|existing| existing == database.path()));
            paths.insert(workspace, database.path().to_owned());
        }
        Ok(paths)
    }

    async fn shutdown(mut self) -> Result<()> {
        self.hitl_registration.take();
        self.services
            .settle(
                echo_agent_app_core::api::runtime::ApplicationLifecycleReason::Shutdown,
                None,
            )
            .await
            .into_result()
            .map_err(anyhow::Error::new)
    }
}

fn address_list() -> Vec<Address> {
    let mut addresses = Vec::new();
    for workspace in 0..WORKSPACE_COUNT {
        for conversation in 0..CONVERSATIONS_PER_WORKSPACE {
            addresses.push(Address {
                workspace_id: format!("lh6-workspace-{workspace}"),
                conversation_id: format!("lh6-conversation-{workspace}-{conversation}"),
            });
        }
    }
    addresses
}

fn ensure_workspaces(context: &ProductContext, output_dir: &Path) -> Result<()> {
    let existing = context.services.app_state.workspace.registry.list()?;
    for workspace in 0..WORKSPACE_COUNT {
        let name = format!("lh6-workspace-{workspace}");
        if existing.iter().any(|item| item.id.as_str() == name) {
            continue;
        }
        context.services.app_state.workspace.registry.create_at(
            &name,
            WorkspaceKind::General,
            output_dir.join("workspaces").join(&name),
        )?;
    }
    Ok(())
}

fn surfaces(index: usize) -> (ForegroundTurnSurface, ChatSurface) {
    match index % 4 {
        0 => (ForegroundTurnSurface::Gui, ChatSurface::Gui),
        1 => (ForegroundTurnSurface::Tui, ChatSurface::Tui),
        2 => (ForegroundTurnSurface::Cli, ChatSurface::Cli),
        _ => (ForegroundTurnSurface::Channel, ChatSurface::Channel),
    }
}

async fn run_provider_wave(
    context: &ProductContext,
    addresses: &[Address],
    wave: u64,
    require_command_cell_watch: bool,
    ledger: &mut Ledger,
) -> Result<()> {
    let futures = addresses.iter().enumerate().map(|(index, address)| {
        drive_one(
            context,
            address,
            index,
            wave,
            require_command_cell_watch && index == 0,
            wave == 0 && index == 1,
        )
    });
    let joined = futures::future::join_all(futures);
    tokio::pin!(joined);
    let mut sampler = tokio::time::interval(Duration::from_millis(10));
    sampler.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let outcomes = loop {
        tokio::select! {
            outcomes = &mut joined => break outcomes,
            _ = sampler.tick() => ledger.peak_resources.observe()?,
        }
    };
    for outcome in outcomes {
        match outcome {
            Ok(evidence) => {
                ledger.provider_turns = ledger.provider_turns.saturating_add(1);
                ledger.terminal_events = ledger
                    .terminal_events
                    .saturating_add(evidence.terminal_events);
                ledger.command_cell_watch_ready = ledger
                    .command_cell_watch_ready
                    .saturating_add(evidence.command_cell_watch_ready);
                ledger.subagent_controls = ledger
                    .subagent_controls
                    .saturating_add(evidence.subagent_controls);
                match evidence.surface {
                    ForegroundTurnSurface::Gui => {
                        ledger.surface_counts.gui = ledger.surface_counts.gui.saturating_add(1)
                    }
                    ForegroundTurnSurface::Tui => {
                        ledger.surface_counts.tui = ledger.surface_counts.tui.saturating_add(1)
                    }
                    ForegroundTurnSurface::Cli => {
                        ledger.surface_counts.cli = ledger.surface_counts.cli.saturating_add(1)
                    }
                    ForegroundTurnSurface::Channel => {
                        ledger.surface_counts.channel =
                            ledger.surface_counts.channel.saturating_add(1)
                    }
                    ForegroundTurnSurface::Agent => {}
                }
            }
            Err(error) => {
                ledger.provider_failures = ledger.provider_failures.saturating_add(1);
                return Err(error);
            }
        }
        ledger.peak_resources.observe()?;
    }
    Ok(())
}

struct TurnEvidence {
    surface: ForegroundTurnSurface,
    terminal_events: u64,
    command_cell_watch_ready: u64,
    subagent_controls: u64,
}

async fn drive_one(
    context: &ProductContext,
    address: &Address,
    index: usize,
    wave: u64,
    require_command_cell_watch: bool,
    require_subagent_control: bool,
) -> Result<TurnEvidence> {
    let scoped = context
        .services
        .app_state
        .workspace_access()
        .chat_runtime_for_scope(&address.workspace_id)
        .await?;
    scoped
        .ensure_conversation(NewConversation {
            conversation_id: address.conversation_id.clone(),
            user_id: "lh6-soak".to_string(),
            agent_type: None,
            title: Some(format!("LH6 {}", address.conversation_id)),
        })
        .await?;
    let turn_id = format!("lh6-provider-{wave}-{index}-{}", uuid::Uuid::new_v4());
    let (foreground_surface, chat_surface) = surfaces(index);
    let lease = scoped
        .begin_turn(
            &context.services.app_state.session.foreground_turns,
            foreground_surface,
            &address.conversation_id,
            turn_id.clone(),
        )
        .await?;
    let pool_execution = scoped.agent_for_turn(&address.conversation_id).await?;
    let agent = pool_execution.agent();
    let metrics = Arc::new(Mutex::new(SinkMetrics::default()));
    let renderer: Arc<dyn ChatSink> = Arc::new(MetricsSink {
        metrics: metrics.clone(),
    });
    let chat_events = scoped.chat_events();
    let sink = bind_scoped_surface_chat_sink(
        chat_surface,
        renderer,
        &scoped,
        Some(address.conversation_id.clone()),
        turn_id.clone(),
    )?;
    let prompt = if require_command_cell_watch {
        format!(
            "LH6 acceptance wave {wave}. Use shell with background=true to run exactly `sleep {COMMAND_CELL_WATCH_SECONDS}; printf LH6_CELL_{wave}`. Immediately call watch_cell for that cell. While it runs, compute 17*19, then report the typed cell terminal phase and exit code after the deterministic command-cell-watch result."
        )
    } else if require_subagent_control {
        "Use tool_search if needed and invoke agent_tool exactly once with agent_name=summarizer, mode=sync and background=false. Ask the summarizer to return the marker LH6_CHILD_RESULT without using tools. Wait for its result and report the marker.".into()
    } else {
        format!(
            "Reply exactly `LH6_OK_{wave}_{index}` and do not call tools. This is a real-provider reliability probe."
        )
    };
    let spill = echo_agent_app_core::api::prepared_turn::resolve_user_input_spill_dir(Some(
        scoped.execution_scope().root(),
    ));
    let turn = PreparedUserTurn::build(UserTurnInput {
        text: &prompt,
        attachments: &[],
        spill_dir: &spill,
        conversation_id: Some(&address.conversation_id),
        turn_id: Some(&turn_id),
    })?;
    let resources = Arc::new(ChatResources {
        execution_scope: scoped.execution_scope().clone(),
        workspace_io_receipt: Some(scoped.workspace_io_receipt()),
        pool: scoped.pool(),
        store: scoped.task_runtime(),
        sink,
        webhook_emitter: Some(context.services.app_state.webhook.emitter.clone()),
        conv_id: Some(address.conversation_id.clone()),
        root_message_id: turn_id.clone(),
        attachments: turn.inline_attachment_refs(),
        cancel: lease.cancellation_token(),
        review_integration: scoped.review_integration(),
        memory_generation: None,
        human_loop_provider: Some(context.runtime.hitl_dispatcher.clone()),
        notification_source: None,
    });
    // 与GUI保持同一原lease/driver路径，性能探针不重复支付工厂上下文准备。
    let held_execution = Arc::new(Mutex::new(Some(pool_execution)));
    lease.retain_execution(held_execution.clone());
    let outcome = echo_agent_app_core::api::chat_driver::with_foreground_pool_execution(
        Arc::downgrade(&held_execution),
        Box::pin(
            echo_agent_app_core::api::foreground_turn::drive_foreground_chat(
                lease, &agent, &turn, resources,
            ),
        ),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    ensure!(matches!(outcome, TurnOutcome::Completed));
    drop(held_execution);

    if require_command_cell_watch {
        let typed_watch_receipts = metrics
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .typed_watch_receipts;
        ensure!(
            typed_watch_receipts == 1,
            "watch_cell did not return exactly one successful typed receipt"
        );
        tokio::time::timeout(COMMAND_CELL_WATCH_READY_WAIT, async {
            loop {
                let replay = chat_events.replay(
                        &address.workspace_id,
                        Some(&address.conversation_id),
                        &turn_id,
                        0,
                    )
                    .map_err(|error| anyhow!(error.to_string()))?;
                if replay.events.iter().any(|event| {
                    matches!(event.payload, ChatDriverEvent::CommandCellWatchReady { .. })
                }) {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| {
            anyhow!(
                "successful watch_cell receipt did not publish CommandCellWatch Ready within {} seconds",
                COMMAND_CELL_WATCH_READY_WAIT.as_secs()
            )
        })??;
    }
    let terminal_events = metrics
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .terminal_events;
    ensure!(
        terminal_events == 1,
        "foreground terminal was not exact-once"
    );
    let replay = chat_events
        .replay(
            &address.workspace_id,
            Some(&address.conversation_id),
            &turn_id,
            0,
        )
        .map_err(|error| anyhow!(error.to_string()))?;
    let current_turn_events = replay
        .events
        .iter()
        .filter(|event| event.root_turn_id == turn_id)
        .collect::<Vec<_>>();
    let durable_command_cell_watch_ready = current_turn_events
        .iter()
        .filter(|event| matches!(event.payload, ChatDriverEvent::CommandCellWatchReady { .. }))
        .count();
    if require_command_cell_watch {
        ensure!(
            durable_command_cell_watch_ready == 1,
            "watch_cell did not publish exactly one durable CommandCellWatch Ready fact"
        );
    }
    ensure!(
        !current_turn_events.is_empty(),
        "foreground journal has no events for the current root turn"
    );
    ensure!(
        current_turn_events.iter().all(|event| {
            event.workspace_id == address.workspace_id
                && event.conversation_id.as_deref() == Some(address.conversation_id.as_str())
        }),
        "foreground event crossed its exact address"
    );
    let subagent_controls = if require_subagent_control {
        let executor = agent.read(|agent| agent.subagent_executor().clone()).await;
        let app = &context.services.app_state;
        let control = AgentControlService::for_invocations(
            &scoped,
            &executor,
            app.agent_router.clone(),
            app.workspace.registry.clone(),
        )?;
        let store = scoped
            .task_runtime()
            .context("workspace TaskRuntime is unavailable")?;
        verify_subagent_control(&control, &store, address, &turn_id, &current_turn_events).await?;
        1
    } else {
        0
    };
    Ok(TurnEvidence {
        surface: foreground_surface,
        terminal_events,
        command_cell_watch_ready: u64::try_from(durable_command_cell_watch_ready)
            .unwrap_or(u64::MAX),
        subagent_controls,
    })
}

async fn verify_subagent_control(
    control: &AgentControlService,
    store: &echo_agent_app_core::api::tasks::TaskRuntimeStore,
    address: &Address,
    turn_id: &str,
    events: &[&ChatEventEnvelope],
) -> Result<()> {
    let mut results = events.iter().filter_map(|event| {
        let ChatDriverEvent::Agent(envelope) = &event.payload else {
            return None;
        };
        match &envelope.payload {
            AgentEvent::ToolResult { name, result, .. }
                if name == "agent_tool" && envelope.turn_id.as_str() == turn_id =>
            {
                Some(result)
            }
            _ => None,
        }
    });
    let result = results
        .next()
        .context("foreground journal has no original agent_tool result")?;
    ensure!(
        result.success && results.next().is_none(),
        "expected one successful agent_tool result"
    );
    let mut output: serde_json::Value = serde_json::from_str(&result.output)?;
    let original = output
        .as_object_mut()
        .context("agent_tool result is not an object")?;
    let execution = original
        .remove("execution_id")
        .context("agent_tool result has no execution_id")?;
    let session = original
        .remove("session_id")
        .context("agent_tool result has no session_id")?;
    let execution = execution.as_str().context("invalid child execution ID")?;
    let session = session.as_str().context("invalid child session ID")?;
    original.remove("delegated_invocations");
    let (call, saved) = AgentInvocationStore::read_execution_result(store, execution)?
        .context("original child execution is absent from the workspace database")?;
    let parent = store
        .get_run(&call.invocation.parent_run_id)?
        .context("original parent Run is absent")?;
    ensure!(
        call.owner.scope_id == address.workspace_id
            && call.invocation.execution_id == execution
            && call.invocation.session_id == session
            && call.invocation.agent_role == "summarizer"
            && parent.workspace_id == address.workspace_id
            && parent.conversation_id == address.conversation_id
            && parent.root_message_id == turn_id,
        "child result crossed its original workspace, conversation, or root turn"
    );
    ensure!(
        call.invocation.status == AgentInvocationStatus::Settled
            && call.invocation.outcome == Some(AgentInvocationOutcome::Completed)
            && saved.as_ref() == Some(&output),
        "child SQL terminal result differs from the original tool result"
    );
    let target = AgentTarget::AgentInvocation {
        target: OrdinaryInvocationTarget {
            workspace_id: call.owner.scope_id.clone(),
            parent_run_id: call.invocation.parent_run_id.clone(),
            session_id: session.to_owned(),
            execution_id: execution.to_owned(),
            scope_generation: call.owner.product_data_generation.clone(),
        },
    };
    let inspected = control.inspect(target.clone()).await?;
    ensure!(
        inspected.status == "settled" && inspected.outcome.as_deref() == Some("completed"),
        "inspection did not preserve the actual child result"
    );
    let request = AgentMessageRequest {
        target: target.clone(),
        command_id: Some(format!("{turn_id}-late-guidance")),
        text: "LH6 late guidance must not launch work".into(),
        message_id: None,
        correlation_id: None,
        delivery: Default::default(),
        from: None,
    };
    let rejected = control.message(request.clone()).await?;
    let replay = control.message(request).await?;
    ensure!(
        rejected.target == target
            && rejected.status == "rejected"
            && !rejected.duplicate
            && replay.target == target
            && replay.status == "rejected"
            && replay.command_id == rejected.command_id
            && replay.duplicate,
        "settled child accepted late guidance or changed its rejection on repeat"
    );
    ensure!(
        AgentInvocationStore::read_execution_result(store, execution)? == Some((call, saved)),
        "late guidance changed the original settled child result"
    );
    Ok(())
}

async fn run_cell_wave(
    context: &ProductContext,
    addresses: &[Address],
    ledger: &mut Ledger,
) -> Result<()> {
    for (index, address) in addresses.iter().enumerate() {
        let scoped_runtime = context
            .services
            .app_state
            .workspace_access()
            .chat_runtime_for_scope(&address.workspace_id)
            .await?;
        let task_runtime = scoped_runtime.task_runtime().ok_or_else(|| {
            anyhow!(
                "workspace '{}' has no scoped TaskRuntimeStore",
                address.workspace_id
            )
        })?;
        let registry = context
            .runtime
            .command_cell_runtime
            .for_chat_events(scoped_runtime.chat_events())
            .scoped(scoped_runtime.execution_scope().clone(), Some(task_runtime));
        let root_turn_id = format!("lh6-cell-wave-{}-{index}", ledger.command_cells);
        let receipt = registry
            .launch(CommandCellRequest {
                command: "sleep 1; printf LH6_DIRECT_CELL".to_string(),
                timeout_secs: Some(10),
                owner: CommandCellOwner {
                    conversation_id: Some(address.conversation_id.clone()),
                    message_id: Some(root_turn_id),
                    call_id: Some(format!("lh6-direct-call-{}-{index}", ledger.command_cells)),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map_err(|error| anyhow!(error.to_string()))?;
        ledger.peak_resources.observe()?;
        let mut cursor = 0_u64;
        let terminal = loop {
            let delta = registry
                .wait(&receipt.cell_id, cursor, 20_000)
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            cursor = delta.next_cursor;
            if delta.snapshot.phase.is_terminal() {
                break delta;
            }
        };
        ensure!(terminal.snapshot.phase.is_terminal());
        ledger.command_cells = ledger.command_cells.saturating_add(1);
    }
    Ok(())
}

async fn exercise_hitl(context: &ProductContext, ledger: &mut Ledger) -> Result<()> {
    use echo_agent::human_loop::HumanLoopProvider as _;
    let response = context
        .runtime
        .hitl_dispatcher
        .request(HumanLoopRequest::input("LH6 controlled HITL input"))
        .await?;
    ensure!(matches!(response, HumanLoopResponse::Text(_)));
    ledger.hitl_responses = ledger.hitl_responses.saturating_add(1);
    Ok(())
}

async fn inject_control_events(
    context: &ProductContext,
    addresses: &[Address],
    ledger: &mut Ledger,
) -> Result<()> {
    let address = addresses
        .first()
        .ok_or_else(|| anyhow!("LH6 address list is empty"))?;
    let scoped = context
        .services
        .app_state
        .workspace_access()
        .chat_runtime_for_scope(&address.workspace_id)
        .await?;
    let store = scoped
        .task_runtime()
        .ok_or_else(|| anyhow!("workspace TaskRuntime is unavailable"))?;
    let run_id = CONTROL_RUN_ID;
    if store.get_run(run_id)?.is_none() {
        store.create_run(
            run_id,
            &address.workspace_id,
            &address.conversation_id,
            "lh6-control-root",
            DomainProfile::General,
            "Exercise provider retry and compaction",
            "task",
            AttendedMode::Attended,
        )?;
        store.transition_run(run_id, TaskRunStatus::Running)?;
        store.configure_run_continuation(run_id, true, false, None, None)?;
        match store.claim_run_turn(
            run_id,
            CONTROL_TURN_ID,
            RunTurnOrigin::User,
            TurnVisibility::Internal,
        )? {
            RunTurnClaimOutcome::Started(_) => {}
            RunTurnClaimOutcome::NotSubmitted(reason) => {
                return Err(anyhow!("LH6 control turn was not submitted: {reason:?}"));
            }
        }
        store.record_run_turn_compaction(run_id, CONTROL_TURN_ID, "lh6-compaction")?;
        store.finish_run_turn(
            run_id,
            echo_agent_app_core::api::tasks::task_runtime::store::RunTurnCompletion {
                turn_id: CONTROL_TURN_ID,
                status: RunTurnStatus::Ended,
                elapsed_seconds: 1,
                final_message_id: Some("lh6-control-message"),
                error_fingerprint: None,
            },
        )?;
        store.schedule_provider_retry(run_id, RETRY_FINGERPRINT)?;
    }
    let events = store.list_events(run_id, 0)?;
    ledger.compactions = u64::try_from(
        events
            .iter()
            .filter(|event| {
                event.event_type == RuntimeEventKind::RunTurnCompacted
                    && event
                        .payload
                        .get("turn_id")
                        .and_then(serde_json::Value::as_str)
                        == Some(CONTROL_TURN_ID)
            })
            .count(),
    )?;
    ledger.provider_retry_injections = u64::try_from(
        events
            .iter()
            .filter(|event| {
                event.event_type == RuntimeEventKind::RunProviderRetryScheduled
                    && event
                        .payload
                        .get("error_fingerprint")
                        .and_then(serde_json::Value::as_str)
                        == Some(RETRY_FINGERPRINT)
            })
            .count(),
    )?;
    ensure!(
        ledger.compactions == 1 && ledger.provider_retry_injections == 1,
        "control Run lost its original compaction or retry event"
    );
    Ok(())
}

fn write_ledger(path: &Path, ledger: &Ledger) -> Result<()> {
    echo_agent::utils::fs::atomic_write(path, &serde_json::to_vec_pretty(ledger)?)
        .map_err(anyhow::Error::from)
}

fn git_repo_root() -> Result<PathBuf> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("run git rev-parse")?;
    ensure!(output.status.success(), "not inside a git repository");
    Ok(PathBuf::from(String::from_utf8(output.stdout)?.trim()))
}

fn git_head(root: &Path) -> Result<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root)
        .output()?;
    ensure!(output.status.success(), "failed to read git HEAD");
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

fn sibling_framework_root(cli_root: &Path) -> Result<PathBuf> {
    let parent = cli_root
        .parent()
        .ok_or_else(|| anyhow!("CLI repository has no parent directory"))?;
    let framework_root = parent.join("echo-agent");
    ensure!(
        framework_root.is_dir(),
        "framework sibling does not exist at {}",
        framework_root.display()
    );
    Ok(framework_root)
}

fn ensure_clean_worktree(root: &Path) -> Result<()> {
    let output = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(root)
        .output()?;
    ensure!(output.status.success(), "failed to inspect git worktree");
    ensure!(
        output.stdout.is_empty(),
        "soak requires a clean committed worktree"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(extra: &[&str]) -> Result<Args, clap::Error> {
        let mut args = vec![
            "lh6-product-soak",
            "--output-dir",
            "/tmp/lh6-output",
            "--config",
            "/tmp/lh6-config.yaml",
            "--project",
            "/tmp/lh6-project",
        ];
        args.extend_from_slice(extra);
        Args::try_parse_from(args)
    }

    #[test]
    fn one_hour_tier_rejects_3599_and_accepts_3600_seconds() -> Result<()> {
        let args = parse_args(&[
            "--acceptance-tier",
            "one-hour",
            "--duration-seconds",
            "3600",
        ])?;
        let tier = EvidenceTier::from_args(&args)?;
        assert_eq!(tier, EvidenceTier::OneHour);
        assert!(tier.validate_duration(3_599).is_err());
        tier.validate_duration(3_600)?;
        assert_eq!(tier.completion_status(), "passed");
        Ok(())
    }

    #[test]
    fn default_final_tier_rejects_7199_and_accepts_7200_seconds() -> Result<()> {
        let args = parse_args(&["--duration-seconds", "7200"])?;
        let tier = EvidenceTier::from_args(&args)?;
        assert_eq!(tier, EvidenceTier::FinalTwoHour);
        assert!(tier.validate_duration(7_199).is_err());
        tier.validate_duration(7_200)?;
        assert_eq!(tier.completion_status(), "passed");

        let explicit = parse_args(&[
            "--acceptance-tier",
            "final-two-hour",
            "--duration-seconds",
            "7200",
        ])?;
        assert_eq!(
            EvidenceTier::from_args(&explicit)?,
            EvidenceTier::FinalTwoHour
        );
        Ok(())
    }

    #[test]
    fn probe_is_separate_and_never_emits_passed_acceptance() -> Result<()> {
        let args = parse_args(&["--probe", "--duration-seconds", "60"])?;
        let tier = EvidenceTier::from_args(&args)?;
        assert_eq!(tier, EvidenceTier::Probe);
        tier.validate_duration(60)?;
        assert_eq!(tier.completion_status(), "probe_passed");
        assert_ne!(tier.completion_status(), "passed");

        let conflicting = parse_args(&[
            "--probe",
            "--acceptance-tier",
            "one-hour",
            "--duration-seconds",
            "3600",
        ])?;
        assert!(EvidenceTier::from_args(&conflicting).is_err());
        Ok(())
    }

    #[test]
    fn ledger_serializes_tier_durations_shas_and_existing_counters() -> Result<()> {
        let mut ledger = Ledger::new(
            EvidenceTier::OneHour,
            "cli-sha".to_string(),
            "framework-sha".to_string(),
            "provider".to_string(),
            "provider:model".to_string(),
            3_600,
        );
        ledger.actual_duration_millis = 3_600_001;
        let value = serde_json::to_value(ledger)?;

        assert_eq!(value.get("tier"), Some(&serde_json::json!("one-hour")));
        assert_eq!(
            value.get("required_duration_seconds"),
            Some(&serde_json::json!(3_600))
        );
        assert_eq!(
            value.get("actual_duration_millis"),
            Some(&serde_json::json!(3_600_001))
        );
        assert_eq!(value.get("cli_commit"), Some(&serde_json::json!("cli-sha")));
        assert_eq!(
            value.get("framework_commit"),
            Some(&serde_json::json!("framework-sha"))
        );
        for counter in [
            "workspaces",
            "conversations",
            "provider_turns",
            "provider_failures",
            "command_cells",
            "command_cell_watch_ready",
            "hitl_responses",
            "controlled_restarts",
            "provider_retry_injections",
            "compactions",
            "subagent_controls",
            "terminal_events",
            "identity_failures",
            "duplicate_terminal_failures",
            "resource_failures",
        ] {
            assert!(
                value.get(counter).is_some(),
                "missing ledger counter {counter}"
            );
        }
        for evidence in [
            "surface_counts",
            "peak_resources",
            "workspace_database_sha256",
        ] {
            assert!(
                value.get(evidence).is_some(),
                "missing ledger evidence {evidence}"
            );
        }
        Ok(())
    }
}
