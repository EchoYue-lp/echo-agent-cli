use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::Utc;
use clap::Parser;
use echo_agent::sqlite::{
    CODEC_JSON, FORMAT_VERSION, SqliteBackupReceipt, SqliteDatabase, decode_sequence, get_content,
};
use echo_agent_app_core::api::state::{inspect_run_component_file, validate_run_component};
use echo_agent_app_core::api::tasks::task_runtime::store::{
    RunTurnClaimOutcome, RunTurnCompletion,
};
use echo_agent_app_core::api::tasks::task_runtime::work_arrangement::{
    WorkTodoInput, WorkTodoStatus,
};
use echo_agent_app_core::api::tasks::task_runtime::{
    Artifact, ArtifactKind, AttendedMode, DomainProfile, RunPauseReason, RunTurnOrigin,
    RunTurnStatus, TaskRunResumeIdentity, TaskRunStatus, TaskRuntimeStore, TurnVisibility,
    WorkArrangementStore, WorkTodoPage, task_goal_sha256,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const LEDGER_SCHEMA_VERSION: u32 = 4;
const HEARTBEAT_SECONDS: u64 = 30;
const RECOVERY_EVERY_ENDED_TURNS: u64 = 120;
const PROVIDER: &str = "deterministic_local_soak_v1";
const GOAL: &str =
    "Verify Echo long-horizon input, checkpoint, interruption, and accounting invariants";

#[derive(Debug, Parser)]
#[command(name = "task-runtime-soak")]
struct Args {
    /// Required real active duration. Only the ordered M5 gates are accepted.
    #[arg(long, env = "EKO_SOAK_HOURS")]
    hours: u64,

    /// Durable output directory. Defaults to .echo/soak/m5-{hours}h.
    #[arg(long, env = "EKO_SOAK_OUTPUT_DIR")]
    output_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SoakStatus {
    Running,
    Interrupted,
    Failed,
    Passed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SoakConfiguration {
    provider: String,
    heartbeat_seconds: u64,
    recovery_every_ended_turns: u64,
    external_network: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RuntimeMetrics {
    event_count: u64,
    event_tail_seq: i64,
    turns_ended: u64,
    turns_failed: u64,
    tokens_used: u64,
    compaction_count: u64,
    next_turn_ordinal: u64,
    failure_fingerprints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FinalEvidence {
    run_status: String,
    active_turn: bool,
    goal_sha256: String,
    database_id: String,
    database_format_version: i64,
    current_revision: u64,
    current_head_sequence: u64,
    event_row_count: u64,
    event_rows_sha256: String,
    run_state_sha256: String,
    work_state_sha256: String,
    backup_path: PathBuf,
    backup_bytes: u64,
    backup_sha256: String,
    backup_run_state_sha256: String,
}

/// Retain the actual owner used by every TaskRuntime mutation and backup.
struct SoakRuntime {
    store: Arc<TaskRuntimeStore>,
    database: SqliteDatabase,
}

impl std::ops::Deref for SoakRuntime {
    type Target = TaskRuntimeStore;

    fn deref(&self) -> &Self::Target {
        &self.store
    }
}

/// Exact current-row bookkeeping, checked against the run's CAS revision.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct SqliteAuthorityCut {
    head_sequence: u64,
    revision: u64,
    scope_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SoakLedger {
    schema_version: u32,
    duration_hours: u64,
    required_active_millis: u64,
    run_id: String,
    active_run_id: String,
    interrupted_run_ids: Vec<String>,
    commit: String,
    configuration: SoakConfiguration,
    status: SoakStatus,
    started_at: String,
    updated_at: String,
    completed_at: Option<String>,
    active_elapsed_millis: u64,
    process_starts: u64,
    runtime_reopens: u64,
    recoveries: u64,
    last_recovery_after_ended_turns: u64,
    metrics: RuntimeMetrics,
    failure_fingerprints: Vec<String>,
    final_evidence: Option<FinalEvidence>,
}

impl SoakLedger {
    fn new(hours: u64, required_active_millis: u64, run_id: String, commit: String) -> Self {
        let now = Utc::now().to_rfc3339();
        Self {
            schema_version: LEDGER_SCHEMA_VERSION,
            duration_hours: hours,
            required_active_millis,
            active_run_id: run_id.clone(),
            interrupted_run_ids: Vec::new(),
            run_id,
            commit,
            configuration: SoakConfiguration {
                provider: PROVIDER.to_string(),
                heartbeat_seconds: HEARTBEAT_SECONDS,
                recovery_every_ended_turns: RECOVERY_EVERY_ENDED_TURNS,
                external_network: false,
            },
            status: SoakStatus::Running,
            started_at: now.clone(),
            updated_at: now,
            completed_at: None,
            active_elapsed_millis: 0,
            process_starts: 0,
            runtime_reopens: 0,
            recoveries: 0,
            last_recovery_after_ended_turns: 0,
            metrics: RuntimeMetrics::default(),
            failure_fingerprints: Vec::new(),
            final_evidence: None,
        }
    }

    fn validate_resume(&self, hours: u64, commit: &str, run_id: &str) -> Result<()> {
        ensure!(
            self.schema_version == LEDGER_SCHEMA_VERSION,
            "soak ledger schema mismatch"
        );
        ensure!(self.duration_hours == hours, "soak duration mismatch");
        ensure!(self.commit == commit, "soak commit mismatch");
        ensure!(self.run_id == run_id, "soak run identity mismatch");
        ensure!(
            self.configuration.provider == PROVIDER
                && self.configuration.heartbeat_seconds == HEARTBEAT_SECONDS
                && self.configuration.recovery_every_ended_turns == RECOVERY_EVERY_ENDED_TURNS
                && !self.configuration.external_network,
            "soak configuration mismatch"
        );
        match self.status {
            SoakStatus::Running | SoakStatus::Interrupted => Ok(()),
            SoakStatus::Failed => bail!(
                "failed soak cannot be resumed; fix the failure and restart this duration in a new output directory"
            ),
            SoakStatus::Passed => bail!("this soak duration already passed"),
        }
    }

    fn update_active_elapsed(&mut self, base_millis: u64, process_started: std::time::Instant) {
        let process_millis =
            u64::try_from(process_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.active_elapsed_millis = base_millis.saturating_add(process_millis);
        self.updated_at = Utc::now().to_rfc3339();
    }

    fn merge_metrics(&mut self, metrics: RuntimeMetrics) {
        for fingerprint in &metrics.failure_fingerprints {
            if !self.failure_fingerprints.contains(fingerprint) {
                self.failure_fingerprints.push(fingerprint.clone());
            }
        }
        self.metrics = metrics;
    }

    fn record_fatal(&mut self, error: &anyhow::Error) {
        let detail = error
            .to_string()
            .chars()
            .filter(|character| !character.is_control())
            .take(600)
            .collect::<String>();
        let fingerprint = hex::encode(Sha256::digest(detail.as_bytes()));
        if !self.failure_fingerprints.contains(&fingerprint) {
            self.failure_fingerprints.push(fingerprint);
        }
        self.status = SoakStatus::Failed;
        self.updated_at = Utc::now().to_rfc3339();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        matches!(args.hours, 12 | 24 | 48),
        "--hours must be one of the ordered M5 gates: 12, 24, or 48"
    );
    let required_active_millis = args
        .hours
        .checked_mul(60)
        .and_then(|value| value.checked_mul(60))
        .and_then(|value| value.checked_mul(1_000))
        .ok_or_else(|| anyhow!("soak duration overflow"))?;
    let repo_root = git_repo_root()?;
    ensure_clean_worktree(&repo_root)?;
    let commit = git_head(&repo_root)?;
    let output_dir = args
        .output_dir
        .unwrap_or_else(|| repo_root.join(format!(".echo/soak/m5-{}h", args.hours)));
    run_soak(args.hours, required_active_millis, &commit, &output_dir).await
}

async fn run_soak(
    hours: u64,
    required_active_millis: u64,
    commit: &str,
    output_dir: &Path,
) -> Result<()> {
    std::fs::create_dir_all(output_dir)
        .with_context(|| format!("create soak output {}", output_dir.display()))?;
    let task_root = output_dir.join("tasks");
    let ledger_path = output_dir.join("ledger.json");
    let run_id = format!("m5-soak-{hours}h");
    let (mut ledger, created_ledger) =
        load_or_create_ledger(&ledger_path, hours, required_active_millis, &run_id, commit)?;
    if created_ledger
        && (task_root.join("state.sqlite").exists() || task_root.join(&run_id).exists())
    {
        bail!(
            "soak TaskRun exists without its ledger; use a new output directory instead of guessing elapsed time"
        );
    }
    ledger.validate_resume(hours, commit, &run_id)?;
    ledger.process_starts = ledger.process_starts.saturating_add(1);
    ledger.status = SoakStatus::Running;
    ledger.updated_at = Utc::now().to_rfc3339();
    write_ledger(&ledger_path, &ledger)?;

    let base_millis = ledger.active_elapsed_millis;
    let process_started = std::time::Instant::now();
    let mut store = match open_runtime(&task_root, &mut ledger).await {
        Ok(store) => store,
        Err(error) => {
            ledger.record_fatal(&error);
            ledger.update_active_elapsed(base_millis, process_started);
            write_ledger(&ledger_path, &ledger)?;
            return Err(error);
        }
    };
    let goal_sha256 = task_goal_sha256(GOAL);
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(HEARTBEAT_SECONDS),
        Duration::from_secs(HEARTBEAT_SECONDS),
    );
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let remaining = required_active_millis.saturating_sub(base_millis);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(remaining);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let cycle = run_cycle(&store, &ledger.active_run_id).and_then(|_| {
                    validate_soak_runtime(&store, &ledger, &goal_sha256)
                });
                let metrics = match cycle {
                    Ok(metrics) => metrics,
                    Err(error) => {
                        ledger.record_fatal(&error);
                        ledger.update_active_elapsed(base_millis, process_started);
                        let _ = store.request_pause_with_reason(
                            &ledger.active_run_id,
                            RunPauseReason::User,
                            Some("M5 soak stopped after a fatal invariant failure"),
                        );
                        write_ledger(&ledger_path, &ledger)?;
                        return Err(error);
                    }
                };
                ledger.merge_metrics(metrics.clone());
                if metrics.turns_ended > 0
                    && metrics.turns_ended % RECOVERY_EVERY_ENDED_TURNS == 0
                    && ledger.last_recovery_after_ended_turns < metrics.turns_ended
                {
                    ledger.runtime_reopens = ledger.runtime_reopens.saturating_add(1);
                    store = match open_runtime(&task_root, &mut ledger).await {
                        Ok(store) => store,
                        Err(error) => {
                            ledger.record_fatal(&error);
                            ledger.update_active_elapsed(base_millis, process_started);
                            write_ledger(&ledger_path, &ledger)?;
                            return Err(error);
                        }
                    };
                    ledger.last_recovery_after_ended_turns = metrics.turns_ended;
                    ledger.merge_metrics(validate_soak_runtime(&store, &ledger, &goal_sha256)?);
                }
                ledger.update_active_elapsed(base_millis, process_started);
                write_ledger(&ledger_path, &ledger)?;
            }
            signal = tokio::signal::ctrl_c() => {
                signal.context("install Ctrl-C handler")?;
                ledger.update_active_elapsed(base_millis, process_started);
                if let Ok(metrics) = validate_soak_runtime(&store, &ledger, &goal_sha256) {
                    ledger.merge_metrics(metrics);
                }
                ensure!(
                    store.request_pause_with_reason(
                        &ledger.active_run_id,
                        RunPauseReason::User,
                        Some("M5 soak interrupted; resume with the same command"),
                    )?,
                    "interrupted soak did not durably pause its TaskRun"
                );
                ledger.status = SoakStatus::Interrupted;
                write_ledger(&ledger_path, &ledger)?;
                bail!("soak interrupted after {} active milliseconds; resume the same command", ledger.active_elapsed_millis);
            }
            _ = tokio::time::sleep_until(deadline) => break,
        }
    }

    ledger.update_active_elapsed(base_millis, process_started);
    ensure!(
        ledger.active_elapsed_millis >= required_active_millis,
        "soak active duration ended before its required gate"
    );
    let before_pause = validate_soak_runtime(&store, &ledger, &goal_sha256)?;
    ledger.merge_metrics(before_pause);
    ensure!(
        store.request_pause_with_reason(
            &ledger.active_run_id,
            RunPauseReason::User,
            Some("M5 soak duration completed"),
        )?,
        "completed soak did not durably pause its TaskRun"
    );
    let metrics = validate_soak_runtime(&store, &ledger, &goal_sha256)?;
    ledger.merge_metrics(metrics);
    ledger.final_evidence = Some(final_evidence(
        &store,
        &task_root,
        &ledger.active_run_id,
        &goal_sha256,
    )?);
    ledger.status = SoakStatus::Passed;
    ledger.completed_at = Some(Utc::now().to_rfc3339());
    ledger.updated_at = Utc::now().to_rfc3339();
    write_ledger(&ledger_path, &ledger)?;
    println!("{}", serde_json::to_string_pretty(&ledger)?);
    Ok(())
}

fn load_or_create_ledger(
    path: &Path,
    hours: u64,
    required_active_millis: u64,
    run_id: &str,
    commit: &str,
) -> Result<(SoakLedger, bool)> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(|ledger| (ledger, false))
            .context("decode existing soak ledger"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((
            SoakLedger::new(
                hours,
                required_active_millis,
                run_id.to_string(),
                commit.to_string(),
            ),
            true,
        )),
        Err(error) => Err(error).context("read existing soak ledger"),
    }
}

async fn open_runtime(task_root: &Path, ledger: &mut SoakLedger) -> Result<SoakRuntime> {
    let database =
        SqliteDatabase::open_workspace_core(task_root.join("state.sqlite"), "test", "test")
            .context("open current-format SQLite TaskRuntime owner")?;
    let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "test",
    )?);
    let mut created = store.get_run(&ledger.active_run_id)?.is_none();
    if !created {
        let recovered = u64::try_from(store.recover_incomplete()?).unwrap_or(u64::MAX);
        ledger.recoveries = ledger.recoveries.saturating_add(recovered);
        let previous = store
            .get_run_state(&ledger.active_run_id)?
            .context("soak saved Run missing")?;
        if previous.run.status == TaskRunStatus::Interrupted {
            // Read the saved current facts, then create a different execution.
            // Nothing replays or changes the previous invocation's terminal state.
            let old_id = ledger.active_run_id.clone();
            let old_events = serde_json::to_value(store.list_events(&old_id, 0)?)?;
            let old_state = serde_json::to_value(&previous)?;
            ensure!(
                store
                    .resume_task_run_expected(&TaskRunResumeIdentity::capture(&previous))
                    .is_err(),
                "interrupted Run became resumable"
            );
            ensure!(
                previous.run.goal == GOAL,
                "saved user input drifted before continuation"
            );
            let next_id = format!(
                "{}-continued-{}",
                ledger.run_id,
                ledger.interrupted_run_ids.len() + 1
            );
            ensure!(
                store.get_run(&next_id)?.is_none(),
                "new Run exists without matching soak ledger; preserve it and use a new output directory"
            );
            ledger.interrupted_run_ids.push(old_id.clone());
            ledger.active_run_id = next_id;
            created = true;
            ensure!(
                serde_json::to_value(store.get_run_state(&old_id)?)?
                    == serde_json::to_value(Some(previous))?,
                "starting continuation rewrote the interrupted Run"
            );
            ensure!(
                serde_json::to_value(store.list_events(&old_id, 0)?)? == old_events,
                "starting continuation replayed an old effect"
            );
            ensure!(
                store
                    .get_run_state(&old_id)?
                    .map(serde_json::to_value)
                    .transpose()?
                    == Some(old_state),
                "saved current facts changed during continuation admission"
            );
        }
    }
    if created {
        store.create_run(
            &ledger.active_run_id,
            "test",
            &format!("soak:{}h", ledger.duration_hours),
            &format!("soak-root:{}h", ledger.duration_hours),
            DomainProfile::General,
            GOAL,
            "m5_soak",
            AttendedMode::Unattended,
        )?;
        store.configure_run_continuation(&ledger.active_run_id, true, false, None, None)?;
        store.transition_run(&ledger.active_run_id, TaskRunStatus::Running)?;
    }
    ensure_soak_work(&store, &ledger.active_run_id)?;
    let state = store
        .get_run_state(&ledger.active_run_id)?
        .context("soak run-state projection missing")?;
    match state.run.status {
        TaskRunStatus::Running => {}
        TaskRunStatus::Paused
            if state
                .continuation
                .as_ref()
                .and_then(|value| value.pause.as_ref())
                .is_some_and(|pause| pause.reason == RunPauseReason::User) =>
        {
            // Re-running this explicit soak command is the user's manual resume.
            store.resume_task_run_expected(&TaskRunResumeIdentity::capture(&state))?;
        }
        other => bail!("soak cannot continue from Run status {other:?}"),
    }
    Ok(SoakRuntime { store, database })
}

fn validate_soak_runtime(
    store: &TaskRuntimeStore,
    ledger: &SoakLedger,
    expected_goal: &str,
) -> Result<RuntimeMetrics> {
    let mut total = RuntimeMetrics::default();
    for run_id in ledger
        .interrupted_run_ids
        .iter()
        .chain(std::iter::once(&ledger.active_run_id))
    {
        let metrics = validate_runtime(store, run_id, expected_goal)?;
        total.event_count = total.event_count.saturating_add(metrics.event_count);
        total.event_tail_seq = total.event_tail_seq.saturating_add(metrics.event_tail_seq);
        total.turns_ended = total.turns_ended.saturating_add(metrics.turns_ended);
        total.turns_failed = total.turns_failed.saturating_add(metrics.turns_failed);
        total.tokens_used = total.tokens_used.saturating_add(metrics.tokens_used);
        total.compaction_count = total
            .compaction_count
            .saturating_add(metrics.compaction_count);
        total.next_turn_ordinal = metrics.next_turn_ordinal;
        for fingerprint in metrics.failure_fingerprints {
            if !total.failure_fingerprints.contains(&fingerprint) {
                total.failure_fingerprints.push(fingerprint);
            }
        }
    }
    Ok(total)
}

/// 普通工作安排不授执行成功，也不生成计划、claim或依赖边。
fn read_soak_work(store: &TaskRuntimeStore, run_id: &str) -> Result<WorkTodoPage> {
    let page = WorkArrangementStore::read_page(store, run_id, None, 100)?;
    ensure!(
        page.next_after_id.is_none(),
        "controlled soak work page unexpectedly truncated"
    );
    Ok(page)
}

fn ensure_soak_work(store: &Arc<TaskRuntimeStore>, run_id: &str) -> Result<()> {
    let page = read_soak_work(store, run_id)?;
    if page.items.is_empty() {
        let database = store
            .sqlite_database()
            .context("soak original work database missing")?;
        WorkArrangementStore::bind(store.clone(),run_id,database.product_data_generation())?.update(
            WorkTodoInput {todo_id:"soak-runtime-invariants".into(),
                content:"Maintain original checkpoint, continuation, accounting, and recovery invariants".into(),
                status:WorkTodoStatus::InProgress},0)?;
    }
    let page = read_soak_work(store, run_id)?;
    ensure!(
        page.items.len() == 1
            && page
                .items
                .iter()
                .all(|item| item.owner.owner_run_id == run_id
                    && item.item.todo_id == "soak-runtime-invariants"),
        "soak work arrangement identity drifted"
    );
    Ok(())
}

fn run_cycle(store: &TaskRuntimeStore, run_id: &str) -> Result<()> {
    let state = store
        .get_run_state(run_id)?
        .and_then(|snapshot| snapshot.continuation)
        .ok_or_else(|| anyhow!("soak continuation missing"))?;
    let ordinal = state.next_turn_ordinal.max(1);
    let turn_id = format!("soak-turn-{ordinal}");
    match store.claim_run_turn(
        run_id,
        &turn_id,
        RunTurnOrigin::Continuation,
        TurnVisibility::Internal,
    )? {
        RunTurnClaimOutcome::Started(_) => {}
        RunTurnClaimOutcome::NotSubmitted(reason) => {
            bail!("soak RunTurn was not submitted: {reason:?}")
        }
    }
    let usage_id = format!("soak-usage-{ordinal}");
    ensure!(
        !store.account_run_turn_usage(run_id, &turn_id, &usage_id, 1, 2)?,
        "unexpected token budget exhaustion"
    );
    ensure!(
        !store.account_run_turn_usage(run_id, &turn_id, &usage_id, 1, 2)?,
        "duplicate usage changed the budget outcome"
    );
    store.add_artifact(&Artifact {
        id: format!("soak-evidence-{ordinal}"),
        run_id: run_id.to_string(),
        execution_id: None,
        kind: ArtifactKind::Trace,
        title: format!("Soak heartbeat {ordinal}"),
        path: None,
        metadata: serde_json::json!({
            "provider": PROVIDER,
            "turn_ordinal": ordinal,
            "turn_id": turn_id,
            "external_network": false,
        }),
    })?;
    if ordinal % 10 == 0 {
        let compaction_id = format!("soak-compaction-{ordinal}");
        store.record_run_turn_compaction(run_id, &turn_id, &compaction_id)?;
        store.record_run_turn_compaction(run_id, &turn_id, &compaction_id)?;
    }
    let finished = store.finish_run_turn(
        run_id,
        RunTurnCompletion {
            turn_id: &turn_id,
            status: RunTurnStatus::Ended,
            elapsed_seconds: 1,
            final_message_id: Some(&format!("soak-message-{ordinal}")),
            error_fingerprint: None,
        },
    )?;
    ensure!(
        finished.active_turn.is_none(),
        "finished RunTurn remained active"
    );
    let replayed = store.finish_run_turn(
        run_id,
        RunTurnCompletion {
            turn_id: &turn_id,
            status: RunTurnStatus::Failed,
            elapsed_seconds: 99,
            final_message_id: None,
            error_fingerprint: Some("duplicate_must_not_replace_terminal"),
        },
    )?;
    ensure!(
        replayed
            .last_turn
            .as_ref()
            .is_some_and(|turn| turn.status == RunTurnStatus::Ended),
        "duplicate terminal delivery replaced the authoritative outcome"
    );
    Ok(())
}

fn validate_runtime(
    store: &TaskRuntimeStore,
    run_id: &str,
    expected_goal_sha256: &str,
) -> Result<RuntimeMetrics> {
    let events = store.list_events(run_id, 0)?;
    ensure!(!events.is_empty(), "soak event authority is empty");
    for (index, event) in events.iter().enumerate() {
        let expected = i64::try_from(index)
            .unwrap_or(i64::MAX)
            .checked_add(1)
            .ok_or_else(|| anyhow!("event sequence overflow"))?;
        ensure!(event.seq == expected, "non-contiguous event sequence");
        ensure!(event.run_id == run_id, "cross-run event detected");
    }
    let snapshot = store
        .get_run_state(run_id)?
        .ok_or_else(|| anyhow!("soak snapshot missing"))?;
    ensure!(
        snapshot.run.goal_sha256 == expected_goal_sha256,
        "TaskRun Goal hash drifted"
    );
    let database = store
        .sqlite_database()
        .context("soak original database owner missing")?;
    validate_run_component(&database)?;
    let work = read_soak_work(store, run_id)?;
    ensure!(
        work.items.len() == 1
            && work
                .items
                .iter()
                .all(|item| item.owner.owner_run_id == run_id),
        "ordinary work arrangement differs from original run ownership"
    );
    // 数据恢复只认当前SQL行；不再由全历史replay生成第二份当前状态。
    let continuation = snapshot
        .continuation
        .ok_or_else(|| anyhow!("soak continuation projection missing"))?;
    ensure!(
        continuation.active_turn.is_none(),
        "soak validation found an active RunTurn"
    );
    ensure!(
        continuation.blocker_audit.is_none(),
        "soak progress failed to clear blocker audit"
    );
    let mut turns_ended = 0_u64;
    let mut turns_failed = 0_u64;
    let mut fingerprints = BTreeSet::new();
    for event in &events {
        if event.event_type
            != echo_agent_app_core::api::tasks::task_runtime::RuntimeEventKind::RunTurnFinished
        {
            continue;
        }
        match event
            .payload
            .get("status")
            .and_then(serde_json::Value::as_str)
        {
            Some("ended") => turns_ended = turns_ended.saturating_add(1),
            Some("failed") => turns_failed = turns_failed.saturating_add(1),
            _ => {}
        }
        if let Some(fingerprint) = event
            .payload
            .get("error_fingerprint")
            .and_then(serde_json::Value::as_str)
        {
            fingerprints.insert(fingerprint.to_string());
        }
    }
    Ok(RuntimeMetrics {
        event_count: u64::try_from(events.len()).unwrap_or(u64::MAX),
        event_tail_seq: events.last().map(|event| event.seq).unwrap_or(0),
        turns_ended,
        turns_failed,
        tokens_used: continuation.tokens_used,
        compaction_count: u64::from(continuation.compaction_count),
        next_turn_ordinal: continuation.next_turn_ordinal,
        failure_fingerprints: fingerprints.into_iter().collect(),
    })
}

fn current_sqlite_cut(database: &SqliteDatabase, run_id: &str) -> Result<SqliteAuthorityCut> {
    let (row_revision, codec, payload) = database.read_blocking(None, |connection| {
        let (revision, content_id): (Vec<u8>, String) = connection
            .query_row(
                "SELECT r.revision, a.payload_content_id FROM echo_product_task_run r
             JOIN echo_product_task_record a ON a.run_id=r.run_id
             WHERE r.run_id=?1 AND a.record_kind='authority' AND a.record_id='current'",
                [run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| {
                echo_agent::error::ReactError::Other(format!(
                    "read current SQLite soak cut: {error}"
                ))
            })?;
        let (codec, payload) = get_content(connection, &content_id)?.ok_or_else(|| {
            echo_agent::error::MemoryError::SerializationError(
                "current SQLite soak cut is missing".into(),
            )
        })?;
        Ok((decode_sequence(&revision)?, codec, payload))
    })?;
    ensure!(
        codec == CODEC_JSON,
        "current SQLite soak cut has an unexpected codec"
    );
    let cut: SqliteAuthorityCut = serde_json::from_slice(&payload)?;
    ensure!(
        cut.revision == row_revision,
        "current SQLite soak cut differs from the run CAS revision"
    );
    ensure!(
        cut.scope_id == "test",
        "current SQLite soak cut belongs to another scope"
    );
    Ok(cut)
}

fn final_evidence(
    runtime: &SoakRuntime,
    task_root: &Path,
    run_id: &str,
    expected_goal_sha256: &str,
) -> Result<FinalEvidence> {
    let snapshot = runtime
        .get_run_state(run_id)?
        .ok_or_else(|| anyhow!("final run-state missing"))?;
    ensure!(
        snapshot.run.status == TaskRunStatus::Paused,
        "successful soak did not end Paused"
    );
    ensure!(
        snapshot.run.goal_sha256 == expected_goal_sha256,
        "final Goal hash drifted"
    );
    let work = read_soak_work(&runtime.store, run_id)?;
    validate_run_component(&runtime.database)?;
    let events = runtime.list_events(run_id, 0)?;
    let event_tail = events
        .last()
        .map(|event| u64::try_from(event.seq))
        .transpose()?
        .unwrap_or_default();
    let cut = current_sqlite_cut(&runtime.database, run_id)?;
    ensure!(
        cut.head_sequence == event_tail,
        "current SQLite state does not cover the event-row tail"
    );

    // Use the real owner's consistent SQLite snapshot. The Echo inspection
    // checks registered business-table shape and reports row counts; it does
    // not replay history or re-prove Goal/Review decisions.
    let backup_path = task_root.join(format!("final-durability-{}.sqlite", uuid::Uuid::new_v4()));
    let receipt = runtime.database.backup_to(&backup_path)?;
    let inventory = inspect_run_component_file(&receipt.path)?;
    ensure!(
        inventory.validated_records.get("work_todo").copied() == Some(1),
        "same production schema/row inventory did not retain the ordinary Todo"
    );
    ensure!(
        receipt.database_id == runtime.database.database_id(),
        "backup database identity drifted"
    );
    ensure!(
        receipt.format_version == FORMAT_VERSION,
        "backup is not the current SQLite format"
    );
    let backup = SqliteDatabase::open_workspace_core(
        &receipt.path,
        runtime.database.product_data_generation(),
        runtime
            .database
            .workspace_id()
            .context("soak owner has no workspace identity")?,
    )?;
    let cold = TaskRuntimeStore::open_for_workspace_sqlite(backup.clone(), "test")?;
    let cold_snapshot = cold
        .get_run_state(run_id)?
        .ok_or_else(|| anyhow!("backup current run-state missing"))?;
    let cold_work = read_soak_work(&cold, run_id)?;
    let cold_events = cold.list_events(run_id, 0)?;
    ensure!(
        serde_json::to_value(&cold_snapshot)? == serde_json::to_value(&snapshot)?,
        "cold SQLite backup does not restore the exact current run-state"
    );
    ensure!(
        serde_json::to_value(&cold_work)? == serde_json::to_value(&work)?,
        "cold SQLite backup does not restore the exact ordinary work arrangement"
    );
    ensure!(
        serde_json::to_value(&cold_events)? == serde_json::to_value(&events)?,
        "cold SQLite backup does not preserve the exact event rows"
    );
    ensure!(
        current_sqlite_cut(&backup, run_id)? == cut,
        "cold SQLite backup has a different current revision or head"
    );
    let backup_run_state_sha256 = hex::encode(Sha256::digest(
        echo_agent::utils::canonical_json::canonical_json_bytes(&cold_snapshot)?,
    ));
    drop(cold);
    drop(backup);
    let validated = SqliteBackupReceipt::inspect(&receipt.path)?;
    ensure!(
        validated == receipt,
        "validated SQLite backup receipt changed after cold read"
    );
    let backup_bytes = std::fs::read(&receipt.path)?;
    ensure!(
        u64::try_from(backup_bytes.len())? == receipt.bytes,
        "SQLite backup byte count changed"
    );
    Ok(FinalEvidence {
        run_status: snapshot.run.status.as_str().to_string(),
        active_turn: snapshot
            .continuation
            .as_ref()
            .is_some_and(|state| state.active_turn.is_some()),
        goal_sha256: expected_goal_sha256.to_string(),
        database_id: receipt.database_id,
        database_format_version: receipt.format_version,
        current_revision: cut.revision,
        current_head_sequence: cut.head_sequence,
        event_row_count: u64::try_from(events.len())?,
        event_rows_sha256: hex::encode(Sha256::digest(
            echo_agent::utils::canonical_json::canonical_json_bytes(&events)?,
        )),
        run_state_sha256: hex::encode(Sha256::digest(
            echo_agent::utils::canonical_json::canonical_json_bytes(&snapshot)?,
        )),
        work_state_sha256: hex::encode(Sha256::digest(
            echo_agent::utils::canonical_json::canonical_json_bytes(&work)?,
        )),
        backup_path: receipt.path,
        backup_bytes: receipt.bytes,
        backup_sha256: hex::encode(Sha256::digest(backup_bytes)),
        backup_run_state_sha256,
    })
}

fn write_ledger(path: &Path, ledger: &SoakLedger) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("soak ledger has no parent directory"))?;
    std::fs::create_dir_all(parent)?;
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), unique));
    let write_result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        serde_json::to_writer_pretty(&mut file, ledger)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
}

fn git_repo_root() -> Result<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("run git rev-parse --show-toplevel")?;
    ensure!(
        output.status.success(),
        "current directory is not a git repo"
    );
    let root = String::from_utf8(output.stdout)?.trim().to_string();
    ensure!(!root.is_empty(), "git returned an empty repository root");
    Ok(PathBuf::from(root))
}

fn git_head(repo_root: &Path) -> Result<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_root)
        .output()
        .context("read soak commit")?;
    ensure!(output.status.success(), "git rev-parse HEAD failed");
    let commit = String::from_utf8(output.stdout)?.trim().to_string();
    ensure!(!commit.is_empty(), "git returned an empty commit");
    Ok(commit)
}

fn ensure_clean_worktree(repo_root: &Path) -> Result<()> {
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(repo_root)
        .output()
        .context("inspect soak worktree")?;
    ensure!(output.status.success(), "git status failed");
    ensure!(
        output.stdout.is_empty(),
        "soak requires a clean committed worktree"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn short_driver_exercises_real_store_and_boot_recovery() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let task_root = temp.path().join("tasks");
        let mut ledger = SoakLedger::new(
            12,
            43_200_000,
            "m5-soak-test".to_string(),
            "test".to_string(),
        );
        let mut store = open_runtime(&task_root, &mut ledger).await?;
        let goal_sha256 = task_goal_sha256(GOAL);
        for _ in 0..3 {
            run_cycle(&store, &ledger.active_run_id)?;
        }
        let before = validate_soak_runtime(&store, &ledger, &goal_sha256)?;
        assert_eq!(before.turns_ended, 3);
        assert_eq!(before.tokens_used, 9);
        ledger.runtime_reopens = ledger.runtime_reopens.saturating_add(1);
        store = open_runtime(&task_root, &mut ledger).await?;
        assert_eq!(ledger.recoveries, 1);
        assert_ne!(ledger.active_run_id, ledger.run_id);
        assert_eq!(ledger.interrupted_run_ids, vec![ledger.run_id.clone()]);
        assert_eq!(
            store.get_run(&ledger.run_id)?.map(|run| run.status),
            Some(TaskRunStatus::Interrupted)
        );
        let interrupted = store
            .get_run_state(&ledger.run_id)?
            .context("interrupted Run missing")?;
        assert!(
            store
                .resume_task_run_expected(&TaskRunResumeIdentity::capture(&interrupted))
                .is_err()
        );
        assert!(store.direct_run_result(&ledger.run_id)?.is_none());
        assert_eq!(
            validate_runtime(&store, &ledger.active_run_id, &goal_sha256)?.turns_ended,
            0
        );
        let recovered = validate_soak_runtime(&store, &ledger, &goal_sha256)?;
        assert_eq!(recovered.turns_ended, 3);
        assert!(store.request_pause(&ledger.active_run_id)?);
        let evidence = final_evidence(&store, &task_root, &ledger.active_run_id, &goal_sha256)?;
        assert_eq!(evidence.run_status, "paused");
        assert!(!evidence.active_turn);
        assert_eq!(evidence.database_id, store.database.database_id());
        assert_eq!(evidence.database_format_version, FORMAT_VERSION);
        assert_eq!(evidence.run_state_sha256, evidence.backup_run_state_sha256);
        assert!(evidence.current_revision > 0);
        assert_eq!(evidence.current_head_sequence, evidence.event_row_count);
        assert!(evidence.backup_bytes > 0);
        assert!(evidence.backup_path.is_file());
        assert!(!task_root.join(&ledger.run_id).join("events.jsonl").exists());
        assert!(
            !task_root
                .join(&ledger.run_id)
                .join("checkpoint.json")
                .exists()
        );
        Ok(())
    }
}
