//! SQLite 当前业务表的受控性能消费者。
//!
//! 历史背景数据由单事务 SQL 夹具准备，只用于增加无关历史规模；活动状态和所有
//! 测量调用走真实 Store API。准备成本单列，不把批量造数称为产品行为验收。

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use echo_agent::{
    agent::{AssistantMessageBlock, AssistantPhase},
    delivery::{DeliveryEnvelope, DeliveryStore, SqliteDeliveryStore},
    llm::types::{FunctionCall, Message, MessageContent, ToolCall},
    memory::{
        self, ConversationStore, NewConversation, PersistenceCallContext, StoreHistoryPage,
        StoreHistoryPageRequest,
    },
    scheduler::{
        CronTask, ScheduleConfig, ScheduleOccurrenceDraft, ScheduleSettlement, ScheduleStore,
    },
    sqlite::{CODEC_JSON, SqliteDatabase, put_json},
    state::AgentCheckpoint,
};
use echo_agent_app_core::api::{
    infra,
    scheduler::open_business_schedule_store,
    tasks::task_runtime::{AttendedMode, DomainProfile, TaskRunStatus, TaskRuntimeStore},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

mod sqlite_performance_space {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/sqlite_performance_space.rs"
    ));
}

const PAGE: usize = 50;
const TASK_PAGE: usize = 20;
const REPEATS: usize = 5;
const BUDGET: usize = 524_288;
const CONVERSATION: &str = "performance-main";
const ACTIVE_RUN: &str = "performance-active-run";
const SYNTHETIC_BYTES: usize = 5_292_436;

fn error(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Other(error.to_string())
}
fn elapsed(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn new_conversation(id: &str) -> NewConversation {
    NewConversation {
        conversation_id: id.to_string(),
        user_id: "synthetic-only".to_string(),
        agent_type: None,
        title: Some(id.to_string()),
    }
}
fn owner(store: &dyn ConversationStore) -> Result<SqliteDatabase> {
    memory::SqliteConversationTransaction::for_store(store)
        .map(|participant| participant.database().clone())
        .context("production factory SQLite owner")
}
fn output_root() -> Result<PathBuf> {
    let root = PathBuf::from(
        std::env::var("ECHO_SQLITE_PERFORMANCE_ROOT")
            .context("explicit ECHO_SQLITE_PERFORMANCE_ROOT required")?,
    );
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("workspace")?;
    ensure!(
        root.is_absolute() && root.starts_with(repository.join(".echo-semantic/local")),
        "performance evidence must stay in workspace"
    );
    ensure!(
        !root.exists(),
        "fresh output root required; earlier failures and samples are retained"
    );
    fs::create_dir_all(&root)?;
    Ok(root)
}
fn free_space(root: &Path) -> Result<()> {
    let output = std::process::Command::new("/bin/df")
        .arg("-k")
        .arg(root)
        .output()?;
    ensure!(output.status.success(), "df failed");
    let text = String::from_utf8(output.stdout)?;
    let available: u64 = text
        .lines()
        .last()
        .and_then(|line| line.split_whitespace().nth(3))
        .context("df available bytes")?
        .parse()?;
    ensure!(
        available >= 5 * 1024 * 1024,
        "below 5 GiB floor; no next case started"
    );
    Ok(())
}
fn sample(
    rows: &mut Vec<Value>,
    size: usize,
    operation: &str,
    repetition: usize,
    started: Instant,
    details: Value,
) {
    let value = json!({"history_size":size,"operation":operation,"repetition":repetition,"elapsed_ms":elapsed(started),"details":details});
    println!("sample={value}");
    rows.push(value);
}
async fn history_page(
    store: &dyn ConversationStore,
    snapshot: Option<String>,
    before: Option<String>,
) -> Result<StoreHistoryPage> {
    Ok(store
        .get_history_page(
            PersistenceCallContext::with_timeout(Duration::from_secs(60))?,
            StoreHistoryPageRequest {
                conversation_id: CONVERSATION.to_string(),
                snapshot,
                before,
                limit: PAGE,
                byte_budget: BUDGET,
            },
        )
        .await?)
}

/// Same message/part counts and duplicated raw/approved arrays as the recorded
/// 5.29 MB sample, with synthetic text and exact serialized byte size.
fn shaped_sample() -> Result<Vec<Message>> {
    let mut messages = Vec::new();
    for i in 0..3 {
        messages.push(Message::system(format!("synthetic system {i}")));
    }
    for i in 0..23 {
        messages.push(Message::user(format!("synthetic user {i}")));
    }
    let mut count = 0usize;
    for i in 0..33usize {
        let mut message = Message::assistant(format!("synthetic assistant {i}"));
        if i < 32 {
            let parts = if i == 31 {
                4_789usize.saturating_sub(count)
            } else {
                149
            };
            let mut blocks = Vec::with_capacity(parts);
            for j in 0..parts {
                blocks.push(AssistantMessageBlock {
                    provider_source: None,
                    block_id: format!("block-{}", i % 36),
                    request_id: format!("synthetic-request-{i}"),
                    sequence: u64::MAX
                        .saturating_sub(10_000)
                        .saturating_add(u64::try_from(j)?),
                    phase: AssistantPhase::Commentary,
                    delta: "synthetic Δ".to_string(),
                    complete: j.saturating_add(1) == parts,
                    provider: Some("synthetic-no-network".to_string()),
                    reasoning: None,
                });
            }
            count = count.saturating_add(parts);
            message.assistant_blocks = Some(blocks.clone());
            message.approved_assistant_blocks = Some(blocks);
        }
        if i == 32 {
            // This is an explicit synthetic serialization sample, not a claim
            // that 52 external tools executed. Its original ToolResult rows
            // still require one matching declared call each in the checkpoint.
            message.tool_calls = Some(
                (0..52)
                    .map(|ordinal| ToolCall {
                        provider_source: None,
                        id: format!("call-{ordinal}"),
                        call_type: "function".to_string(),
                        function: FunctionCall {
                            name: "synthetic_read".to_string(),
                            arguments: json!({"synthetic_ordinal":ordinal}).to_string(),
                        },
                    })
                    .collect(),
            );
        }
        messages.push(message);
    }
    for i in 0..52 {
        messages.push(Message::tool_result(
            format!("call-{i}"),
            "synthetic_read".to_string(),
            format!("synthetic tool output {i}"),
        ));
    }
    ensure!(
        messages.len() == 111 && count == 4_789,
        "synthetic sample shape drift"
    );
    let bytes = serde_json::to_vec(&messages)?.len();
    ensure!(
        bytes <= SYNTHETIC_BYTES,
        "synthetic block metadata exceeds sample size"
    );
    let tail = messages.last_mut().context("sample tail")?;
    let text = tail.content.as_text_ref().context("text tail")?.to_string();
    tail.content = MessageContent::Text(format!(
        "{text}{}",
        "x".repeat(SYNTHETIC_BYTES.saturating_sub(bytes))
    ));
    ensure!(
        serde_json::to_vec(&messages)?.len() == SYNTHETIC_BYTES,
        "sample exact byte size drift"
    );
    Ok(messages)
}

fn ensure_template(valid: bool, message: &str) -> echo_agent::error::Result<()> {
    if valid { Ok(()) } else { Err(error(message)) }
}
fn replace_identity(value: &mut Value, original: &str, replacement: &str) {
    match value {
        Value::String(value) if value == original => *value = replacement.to_string(),
        Value::Array(values) => {
            for value in values {
                replace_identity(value, original, replacement);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                replace_identity(value, original, replacement);
            }
        }
        _ => {}
    }
}

/// Historical preparation is deliberately a fixture, never production-write
/// qualification. Templates originate from successful production methods.
fn prepare_history(
    database: &SqliteDatabase,
    count: usize,
    scope: &str,
    template: &echo_agent_app_core::api::tasks::task_runtime::TaskRun,
    schedule_id: &str,
    generation: &str,
    scheduled_at: DateTime<Utc>,
) -> Result<Value> {
    database.transaction_blocking(None, |connection| {
        let (delivery_id, target_key, status, revision, current_attempt_id, envelope_id, updated_at): (String,String,String,Vec<u8>,Option<String>,String,String) = connection.query_row(
            "SELECT delivery_id,target_key,status,revision,current_attempt_id,envelope_content_id,updated_at FROM echo_product_notification_obligation WHERE scope_id=?1 AND status='turn_settled' LIMIT 1",
            [scope], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?))).map_err(error)?;
        let (_, raw_envelope) = echo_agent::sqlite::get_content(connection, &envelope_id)?.ok_or_else(|| error("template envelope missing"))?;
        let envelope: Value = serde_json::from_slice(&raw_envelope).map_err(error)?;
        let mut attempt_statement = connection.prepare("SELECT attempt_id,attempt,status,payload_content_id FROM echo_product_notification_attempt WHERE scope_id=?1 AND delivery_id=?2 ORDER BY attempt").map_err(error)?;
        let attempts = attempt_statement.query_map(echo_agent::sqlite::rusqlite::params![scope,delivery_id], |row| Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?,row.get::<_,String>(2)?,row.get::<_,String>(3)?))).map_err(error)?.collect::<std::result::Result<Vec<_>,_>>().map_err(error)?;
        ensure_template(!attempts.is_empty() && current_attempt_id.is_some(),"terminal delivery template must include its real settled attempt")?;
        let (goal_id,run_revision,goal_revision,visible): (String,Vec<u8>,Vec<u8>,i64) = connection.query_row("SELECT goal_content_id,revision,goal_revision,visible_in_task_ui FROM echo_product_task_run JOIN echo_product_task_goal USING(run_id) WHERE run_id=?1", [&template.run_id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).map_err(error)?;
        ensure_template(template.status == TaskRunStatus::Cancelled && visible == 1,"TaskRun fixture must clone a producer-created terminal visible run")?;
        let mut record_statement = connection.prepare("SELECT record_kind,record_id,status,position,payload_content_id FROM echo_product_task_record WHERE run_id=?1 ORDER BY record_kind,position,record_id").map_err(error)?;
        let records = record_statement.query_map([&template.run_id], |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?,row.get::<_,Vec<u8>>(3)?,row.get::<_,String>(4)?))).map_err(error)?.collect::<std::result::Result<Vec<_>,_>>().map_err(error)?;
        let mut decoded_records = Vec::new();
        for (kind,id,status,position,payload_id) in records {
            let (_,bytes) = echo_agent::sqlite::get_content(connection,&payload_id)?.ok_or_else(||error("template TaskRun record missing"))?;
            decoded_records.push((kind,id,status,position,serde_json::from_slice::<Value>(&bytes).map_err(error)?));
        }
        // 同一事务内模板不变。复制前读取一次，避免按 scope 反复扫描已生成的历史。
        // The occurrence is a valid definition snapshot from the same
        // production constructor; it is not a made-up JSON payload.
        let occurrence_payload: String = connection.query_row("SELECT payload_content_id FROM echo_product_occurrence WHERE scope_id=?1 AND delivery_id=?2",echo_agent::sqlite::rusqlite::params![scope,delivery_id],|row|row.get(0)).map_err(error)?;
        for i in 0..count {
            let id = format!("historical-{i:08}");
            let mut run = template.clone();
            run.run_id = id.clone(); run.conversation_id = format!("unrelated-{i:08}");
            let content = put_json(connection,CODEC_JSON,&run)?;
            connection.execute("INSERT INTO echo_product_task_run(run_id,workspace_id,conversation_id,status,visible_in_task_ui,revision,payload_content_id,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                echo_agent::sqlite::rusqlite::params![id,scope,run.conversation_id,run.status.as_str(),visible,run_revision,content,run.created_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos,true),run.updated_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos,true)]).map_err(error)?;
            connection.execute("INSERT INTO echo_product_task_goal(run_id,goal_content_id,goal_revision) VALUES(?1,?2,?3)",
                echo_agent::sqlite::rusqlite::params![id,goal_id,goal_revision]).map_err(error)?;
            for (kind,record_id,record_status,position,payload) in &decoded_records {
                let mut payload = payload.clone();
                replace_identity(&mut payload,&template.run_id,&id);
                replace_identity(&mut payload,&template.conversation_id,&run.conversation_id);
                let content = put_json(connection,CODEC_JSON,&payload)?;
                connection.execute("INSERT INTO echo_product_task_record(run_id,record_kind,record_id,status,position,payload_content_id) VALUES(?1,?2,?3,?4,?5,?6)",
                    echo_agent::sqlite::rusqlite::params![id,kind,record_id,record_status,position,content]).map_err(error)?;
            }
            let mut payload = envelope.clone();
            let object = payload.get_mut("envelope").and_then(Value::as_object_mut).ok_or_else(|| error("delivery template missing envelope"))?;
            object.insert("message_id".to_string(),json!(id));
            let retained_bytes = serde_json::to_vec(payload.get("envelope").ok_or_else(||error("envelope disappeared"))?).map_err(error)?.len();
            payload.as_object_mut().ok_or_else(||error("stored envelope is not an object"))?.insert("retained_bytes".to_string(),json!(retained_bytes));
            let payload_id = put_json(connection,CODEC_JSON,&payload)?;
            connection.execute("INSERT INTO echo_product_notification_obligation(scope_id,delivery_id,target_key,status,revision,current_attempt_id,next_attempt_at,envelope_content_id,updated_at) VALUES(?1,?2,?3,?4,?5,?6,NULL,?7,?8)",
                echo_agent::sqlite::rusqlite::params![scope,id,format!("cron-scheduler\u{1f}{id}"),status,revision,current_attempt_id,payload_id,updated_at]).map_err(error)?;
            for (attempt_id,attempt,status,payload_id) in &attempts {
                connection.execute("INSERT INTO echo_product_notification_attempt(scope_id,delivery_id,attempt_id,attempt,status,payload_content_id) VALUES(?1,?2,?3,?4,?5,?6)",
                    echo_agent::sqlite::rusqlite::params![scope,id,attempt_id,attempt,status,payload_id]).map_err(error)?;
            }
            let timestamp = scheduled_at.checked_sub_signed(chrono::Duration::seconds(i64::try_from(i).map_err(error)?.saturating_add(1))).ok_or_else(||error("timestamp overflow"))?;
            connection.execute("INSERT INTO echo_product_occurrence(scope_id,occurrence_id,schedule_id,schedule_generation,scheduled_at,status,delivery_id,payload_content_id) VALUES(?1,?2,?3,?4,?5,'settled',?2,?6)",
                echo_agent::sqlite::rusqlite::params![scope,id,schedule_id,generation,timestamp.to_rfc3339(),occurrence_payload]).map_err(error)?;
        }
        Ok(json!({"method":"single SQLite transaction cloning producer-created cancelled TaskRun/current record rows and settled delivery/attempt/occurrence snapshots; background fixture only","task_rows":count,"terminal_delivery_rows":count,"terminal_occurrence_rows":count,"template_delivery":delivery_id,"template_target":target_key,"template_status":status,"task_template_status":"cancelled","attempts_per_delivery":attempts.len()}))
    }).map_err(Into::into)
}

fn query_plans(database: &SqliteDatabase) -> Result<Value> {
    database.read_blocking(None, |connection| {
        let queries = [
            ("message_deep_page", "SELECT id FROM echo_product_message WHERE conversation_id='performance-main' AND canonical_ordinal<=50000 ORDER BY canonical_ordinal DESC LIMIT 51"),
            ("task_page", "SELECT run_id FROM echo_product_task_run WHERE visible_in_task_ui=1 AND status='cancelled' ORDER BY created_at DESC,run_id DESC LIMIT 21"),
            ("occurrence_pending", "SELECT occurrence_id FROM echo_product_occurrence WHERE scope_id='global' AND status='pending' ORDER BY scheduled_at,occurrence_id LIMIT 51"),
            ("delivery_pending", "SELECT delivery_id FROM echo_product_notification_obligation WHERE scope_id='global' AND status='persisted' ORDER BY next_attempt_at,delivery_id LIMIT 51"),
        ];
        let mut values = serde_json::Map::new();
        for (name, sql) in queries {
            let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).map_err(error)?;
            let result = statement.query_map([], |row| row.get::<_,String>(3)).map_err(error)?.collect::<std::result::Result<Vec<_>,_>>().map_err(error)?;
            values.insert(name.to_string(), json!(result));
        }
        Ok(Value::Object(values))
    }).map_err(Into::into)
}

fn source_snapshot() -> Result<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("workspace source root")?;
    let mut paths = Vec::new();
    // Ask each real Git repository for tracked and nonignored new inputs. This
    // covers every workspace crate (including build.rs/examples/tests), Cargo
    // manifests/locks, toolchain and .cargo configuration, not selected src dirs.
    for repository in ["echo-agent", "echo-agent-cli"] {
        let output = std::process::Command::new("git")
            .args([
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ])
            .current_dir(root.join(repository))
            .output()?;
        ensure!(
            output.status.success(),
            "cannot enumerate actual Rust/Cargo source inputs"
        );
        for name in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
        {
            let relative = PathBuf::from(String::from_utf8(name.to_vec())?);
            let filename = relative
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if relative
                .extension()
                .is_some_and(|extension| extension == "rs")
                || matches!(
                    filename,
                    "Cargo.toml" | "Cargo.lock" | "rust-toolchain" | "rust-toolchain.toml"
                )
                || relative
                    .components()
                    .any(|part| part.as_os_str() == ".cargo")
            {
                let path = root.join(repository).join(relative);
                if path.is_file() {
                    paths.push(path);
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    ensure!(!paths.is_empty(), "Rust/Cargo input inventory is empty");
    let mut hasher = Sha256::new();
    for path in paths {
        let name = path.strip_prefix(root)?.to_string_lossy();
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update(Sha256::digest(fs::read(path)?));
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Launching the current test executable guarantees a new address space and
/// an empty SQLite owner registry. The live parent retains the source owner;
/// no OS cache flushing or exclusive-machine cold-disk claim is made.
fn run_fresh_process_probe(
    case: &Path,
    database: &SqliteDatabase,
    history_size: usize,
    repetition: usize,
    expected_window_sha256: &str,
) -> Result<Value> {
    let evidence = case.join("process-probes");
    fs::create_dir_all(&evidence)?;
    let prefix = format!("repetition-{repetition}");
    let report_path = evidence.join(format!("{prefix}.report.json"));
    ensure!(
        !report_path.exists(),
        "fresh process probe report already exists"
    );
    let executable = std::env::current_exe()?;
    let process_started = Instant::now();
    let output = std::process::Command::new(&executable)
        .args([
            "--exact",
            "fresh_process_business_recovery_probe",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("ECHO_SQLITE_PERFORMANCE_PROBE_CASE", case)
        .env("ECHO_SQLITE_PERFORMANCE_PROBE_REPORT", &report_path)
        .env(
            "ECHO_SQLITE_PERFORMANCE_PROBE_DATABASE_ID",
            database.database_id(),
        )
        .env(
            "ECHO_SQLITE_PERFORMANCE_PROBE_WINDOW_SHA256",
            expected_window_sha256,
        )
        .env(
            "ECHO_SQLITE_PERFORMANCE_PROBE_HISTORY_SIZE",
            history_size.to_string(),
        )
        .env(
            "ECHO_SQLITE_PERFORMANCE_PROBE_PARENT_PID",
            std::process::id().to_string(),
        )
        .env_remove("ECHO_SQLITE_PERFORMANCE_ROOT")
        .output()?;
    let process_wall_ms = elapsed(process_started);
    let stdout_path = evidence.join(format!("{prefix}.stdout.log"));
    let stderr_path = evidence.join(format!("{prefix}.stderr.log"));
    fs::write(&stdout_path, &output.stdout)?;
    fs::write(&stderr_path, &output.stderr)?;
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        output.status.signal()
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let receipt = json!({"executable":executable,"argv":["--exact","fresh_process_business_recovery_probe","--ignored","--nocapture","--test-threads=1"],
        "process_wall_ms":process_wall_ms,"exit_code":output.status.code(),"signal":signal,
        "stdout_path":stdout_path,"stderr_path":stderr_path,"report_path":report_path,
        "stdout_sha256":digest(&output.stdout),"stderr_sha256":digest(&output.stderr)});
    fs::write(
        evidence.join(format!("{prefix}.receipt.json")),
        serde_json::to_vec_pretty(&receipt)?,
    )?;
    ensure!(
        output.status.success(),
        "fresh process recovery probe failed; raw receipt: {}",
        evidence.join(format!("{prefix}.receipt.json")).display()
    );
    let details: Value = serde_json::from_slice(&fs::read(report_path)?)?;
    ensure!(
        details.get("database_id").and_then(Value::as_str) == Some(database.database_id()),
        "child opened another database identity"
    );
    let child_pid = details
        .get("pid")
        .and_then(Value::as_u64)
        .context("child process identity")?;
    ensure!(
        child_pid != u64::from(std::process::id()),
        "cold probe reused the parent process"
    );
    Ok(json!({"receipt":receipt,"recovery":details,
        "qualification":"new process, new SQLite owner registry, retained OS page cache; physical cold-disk latency is not measured"}))
}

/// Only invoked by the matrix in a fresh process. It opens and reads the
/// existing prepared case; it does not generate fixtures or run the matrix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "internal exact child-process probe; requires an existing matrix case"]
async fn fresh_process_business_recovery_probe() -> Result<()> {
    let probe_started = Instant::now();
    let case =
        PathBuf::from(std::env::var("ECHO_SQLITE_PERFORMANCE_PROBE_CASE").context("probe case")?);
    let report_path = PathBuf::from(
        std::env::var("ECHO_SQLITE_PERFORMANCE_PROBE_REPORT").context("probe report")?,
    );
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("workspace")?;
    ensure!(
        case.is_absolute() && case.starts_with(repository.join(".echo-semantic/local")),
        "probe must read an explicit workspace evidence case"
    );
    ensure!(
        case.join("state.sqlite").is_file(),
        "probe must not create a new database/fixture"
    );
    ensure!(
        report_path.starts_with(case.join("process-probes")) && !report_path.exists(),
        "probe report must be a fresh case evidence file"
    );
    let expected_database_id = std::env::var("ECHO_SQLITE_PERFORMANCE_PROBE_DATABASE_ID")?;
    let expected_window_sha256 = std::env::var("ECHO_SQLITE_PERFORMANCE_PROBE_WINDOW_SHA256")?;
    let history_size: usize =
        std::env::var("ECHO_SQLITE_PERFORMANCE_PROBE_HISTORY_SIZE")?.parse()?;
    let parent_pid: u32 = std::env::var("ECHO_SQLITE_PERFORMANCE_PROBE_PARENT_PID")?.parse()?;
    ensure!(
        parent_pid != std::process::id(),
        "probe requires another process"
    );
    let phase = Instant::now();
    let conversation = infra::create_conversation_store_in(&case)?;
    let database = owner(conversation.as_ref())?;
    let database_open_ms = elapsed(phase);
    ensure!(
        database.database_id() == expected_database_id,
        "existing case identity changed"
    );
    let scope = database.workspace_id().context("probe scope")?.to_string();
    let phase = Instant::now();
    let runtime = infra::create_runtime_state_store_in(&case)?;
    let runtime_owner_open_ms = elapsed(phase);
    let phase = Instant::now();
    let tasks = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), &scope)?;
    let task_owner_open_ms = elapsed(phase);
    let phase = Instant::now();
    let current = tasks
        .get_run(ACTIVE_RUN)?
        .context("fixed active TaskRun missing")?;
    let task_current_read_ms = elapsed(phase);
    ensure!(
        current.goal == "fixed active goal" && current.status == TaskRunStatus::Pending,
        "fixed current TaskRun was rebuilt or changed"
    );
    let phase = Instant::now();
    let checkpoint = runtime
        .get_checkpoint(CONVERSATION)
        .await?
        .context("existing window checkpoint")?;
    let checkpoint_read_ms = elapsed(phase);
    let phase = Instant::now();
    let messages = checkpoint.restore_runtime_payload()?.messages;
    let typed_hydrate_ms = elapsed(phase);
    ensure!(messages.len() == 111, "window shape lost messages");
    ensure!(
        digest(&serde_json::to_vec(&messages)?) == expected_window_sha256,
        "window state changed during new-process recovery"
    );
    let phase = Instant::now();
    let first = history_page(conversation.as_ref(), None, None).await?;
    let first_page_ms = elapsed(phase);
    ensure!(
        first.messages.len() == PAGE
            && first.snapshot.frozen_message_count == history_size.to_string(),
        "new-process bounded page did not preserve fixture identity/count"
    );
    let phase = Instant::now();
    let schedule = open_business_schedule_store(&database)?;
    let schedule_owner_open_ms = elapsed(phase);
    let phase = Instant::now();
    let pending = schedule.unsettled_occurrences(PAGE)?;
    let in_flight = schedule.in_flight_claims(PAGE)?;
    let pending_query_ms = elapsed(phase);
    ensure!(
        pending.is_empty() && in_flight.is_empty(),
        "unrelated terminal cron history became active after restart"
    );
    let report = json!({"pid":std::process::id(),"parent_pid":parent_pid,"database_id":database.database_id(),"scope":scope,
        "history_size":history_size,"window_messages":messages.len(),"first_page_messages":first.messages.len(),
        "pending_occurrences":pending.len(),"in_flight_occurrences":in_flight.len(),"probe_internal_total_ms":elapsed(probe_started),
        "phases_ms":{"database_open":database_open_ms,"runtime_owner_open":runtime_owner_open_ms,"task_owner_open":task_owner_open_ms,
            "task_current_read":task_current_read_ms,"checkpoint_read":checkpoint_read_ms,"typed_hydrate":typed_hydrate_ms,
            "message_first_page":first_page_ms,"schedule_owner_open":schedule_owner_open_ms,"pending_current_queries":pending_query_ms},
        "qualification":"new process and new SQLite owner; OS page cache retained; existing current state only, no fixture generation or event replay"});
    fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
    println!("recovery-probe={report}");
    tasks
        .shutdown_operations()
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

/// Reuse the independently executed real public-driver scenario from the same
/// frozen source; do not invent admission/send/COMMIT timings from constants
/// or force a second producer path into the historical data benchmark.
fn actual_public_driver_metrics(source_snapshot: &str) -> Result<Value> {
    let Some(path) =
        std::env::var_os("ECHO_SQLITE_PUBLIC_DRIVER_METRICS_REPORT").map(PathBuf::from)
    else {
        return Ok(
            json!({"status":"not_measured_here","reason":"coordinator must run test-utils fresh_root_production_assembly and provide its same-source acceptance-report.json for the actual public driver phase metrics"}),
        );
    };
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("workspace")?;
    ensure!(
        path.is_absolute() && path.starts_with(repository.join(".echo-semantic/local")),
        "public-driver report must be explicit workspace evidence"
    );
    let bytes = fs::read(&path)?;
    let report: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        report.get("source_snapshot_sha256").and_then(Value::as_str) == Some(source_snapshot),
        "public-driver metrics came from another source snapshot"
    );
    let actual = report
        .get("public_driver_contract")
        .context("real public-driver metrics are absent")?;
    ensure!(
        actual.get("ordinary_no_plan").and_then(Value::as_bool) == Some(true),
        "public driver did not qualify actual ordinary no-Plan behavior"
    );
    for name in [
        "minimal_input_registration_commit",
        "driver_until_returned_terminal",
        "input_terminal_commit",
    ] {
        ensure!(
            actual
                .get("timings_ns")
                .and_then(|values| values.get(name))
                .and_then(Value::as_u64)
                .is_some(),
            "actual public driver timing {name} is missing"
        );
    }
    ensure!(
        actual
            .get("chat_write_metrics")
            .and_then(|values| values.get("committed_events"))
            .and_then(Value::as_u64)
            .is_some_and(|count| count > 0),
        "actual batch observation is absent"
    );
    Ok(
        json!({"status":"actual_same_source_separate_public_driver_scenario","source_report":path,"source_report_sha256":digest(&bytes),"result":actual,
        "qualification":"reused actual public-runtime admission/streaming/terminal scenario, not SQL background fixture timing; external transport and per-checkpoint internal COMMIT costs remain explicitly not_measured when unavailable"}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "representative 1k/10k/100k history measurement; run alone after final source freeze"]
async fn representative_business_history_matrix() -> Result<()> {
    let source_before = source_snapshot()?;
    let public_driver_phase_metrics = actual_public_driver_metrics(&source_before)?;
    let root = output_root()?;
    let total = Instant::now();
    let shaped = shaped_sample()?;
    let shape_bytes = serde_json::to_vec(&shaped)?;
    fs::write(root.join("synthetic-5292436.json"), &shape_bytes)?;
    fs::write(
        root.join("execution-start.json"),
        serde_json::to_vec_pretty(
            &json!({"status":"started; final result only in natural test exit and final report", "source_snapshot_sha256":source_before,"planned_sizes":[1000,10000,100000], "sample_sha256":digest(&shape_bytes)}),
        )?,
    )?;
    let mut rows = Vec::new();
    let mut cases = Vec::new();
    for size in [1_000usize, 10_000, 100_000] {
        free_space(&root)?;
        let case = root.join(format!("history-{size}"));
        fs::create_dir_all(&case)?;
        let preparation = Instant::now();
        let conversation = infra::create_conversation_store_in(&case)?;
        let runtime = infra::create_runtime_state_store_in(&case)?;
        let database = owner(conversation.as_ref())?;
        let scope = database.workspace_id().context("scope")?.to_string();
        // These synthetic cases use the original factory's global owner. Its
        // persisted generation is the same token as global control admission,
        // not a Plan revision or an invented benchmark generation label.
        let task_workspace_generation = database.product_data_generation().to_string();
        conversation
            .create_conversation(new_conversation(CONVERSATION))
            .await?;
        let messages: Vec<Message> = (0..size)
            .map(|i| Message::user(format!("synthetic message {i:08}: 中文🧪")))
            .collect();
        conversation
            .save_messages(
                CONVERSATION,
                &memory::project_messages(CONVERSATION, &messages)?,
            )
            .await?;
        let mut tasks =
            TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), scope.clone())?;
        echo_agent_app_core::api::state::validate_run_component(&database)?;
        tasks.create_run(
            ACTIVE_RUN,
            &scope,
            CONVERSATION,
            "root-input",
            DomainProfile::General,
            "fixed active goal",
            "agent_task_plan",
            AttendedMode::Attended,
        )?;
        let schedule = open_business_schedule_store(&database)?;
        let now = Utc::now();
        let cron = CronTask::new(
            "performance-cron",
            "0 * * * *",
            "synthetic performance payload",
        );
        let definition = ScheduleConfig::for_task(&cron, 0, Some(now))?;
        schedule.store_schedule(&definition)?;
        schedule.admit_occurrence(&ScheduleOccurrenceDraft::for_task(&cron, now)?)?;
        let claim = schedule
            .claim_occurrence(now)?
            .context("template cron claim")?;
        schedule.begin_occurrence_effect(&claim, now)?;
        ensure!(
            schedule.settle_occurrence_claim(&claim, &ScheduleSettlement::settled(None), now)?,
            "template cron settlement"
        );
        tasks.create_run(
            "historical-template",
            &scope,
            "historical-template-conversation",
            "historical-template-input",
            DomainProfile::General,
            "cancelled background fixture template",
            "agent_task_plan",
            AttendedMode::Attended,
        )?;
        let historical_template =
            tasks.transition_run("historical-template", TaskRunStatus::Cancelled)?;
        let historical = prepare_history(
            &database,
            size,
            &scope,
            &historical_template,
            &definition.schedule_id,
            &definition.generation,
            now,
        )?;
        let mut checkpoint = AgentCheckpoint::new(CONVERSATION);
        checkpoint.payload = AgentCheckpoint::prepare_payload(shaped.clone(), None)?;
        runtime.save_checkpoint(&checkpoint).await?;
        let native_reference_counts = database.read_blocking(None, |connection| {
            let (raw, approved, matching, bodies): (i64, i64, i64, i64) = connection
                .query_row(
                    "WITH messages AS (
                         SELECT CAST(inline_message AS TEXT) AS payload
                         FROM echo_product_runtime_checkpoint_message
                         WHERE runtime_state_id = ?1
                     )
                     SELECT COALESCE(SUM(json_array_length(payload, '$.raw')), 0),
                            COALESCE(SUM(json_array_length(payload, '$.approved')), 0),
                            COALESCE(SUM(CASE
                                WHEN json_extract(payload, '$.raw') = json_extract(payload, '$.approved')
                                THEN json_array_length(payload, '$.raw') ELSE 0 END), 0),
                            COALESCE(SUM(json_array_length(payload, '$.parts')), 0)
                     FROM messages",
                    [CONVERSATION],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .map_err(error)?;
            ensure_template(
                raw == 4_789 && approved == raw && matching == raw && bodies == raw,
                "5.29 MB raw/approved occurrences must share one ordered set of block bodies",
            )?;
            Ok(json!({"raw":raw,"approved":approved,"shared_positions":matching,"block_bodies":bodies}))
        })?;
        // Validate a representative cloned current row through the public
        // owner before timing; SQL fixture scale cannot hide malformed payloads.
        ensure!(
            tasks
                .get_run("historical-00000000")?
                .is_some_and(|run| run.status == TaskRunStatus::Cancelled),
            "cloned terminal TaskRun is invalid"
        );
        let representative_delivery: SqliteDeliveryStore<String, Value> = SqliteDeliveryStore::new(
            database.clone(),
            scope.clone(),
            "cron-scheduler".to_string(),
            "cron-scheduler\u{1f}historical-00000000",
        )
        .with_tables(echo_agent_app_core::api::scheduler::schedule_sqlite::NOTIFICATION_TABLES);
        ensure!(
            representative_delivery
                .record("historical-00000000")?
                .is_some_and(|record| record.terminal && record.attempt_id.is_some()),
            "cloned terminal delivery/attempt is invalid"
        );
        let preparation_ms = elapsed(preparation);
        // A prefix ending near the midpoint is a stable deep keyset; preparing
        // its snapshot/cursor is not charged to the repeated page samples.
        let first = history_page(conversation.as_ref(), None, None).await?;
        let deep_before = first.next_before_id.clone();
        let snapshot = first.snapshot.snapshot_id.clone();
        ensure!(
            first.messages.len() == PAGE && first.has_more,
            "message fixture missing first page"
        );
        let mut deep = first.clone();
        for _ in 0..(size / PAGE / 2) {
            let Some(before) = deep.next_before_id.clone() else {
                break;
            };
            deep =
                history_page(conversation.as_ref(), Some(snapshot.clone()), Some(before)).await?;
        }
        let midpoint_before = deep.next_before_id.clone().or(deep_before);
        for repetition in 0..REPEATS {
            let measured = Instant::now();
            let page = history_page(conversation.as_ref(), None, None).await?;
            sample(
                &mut rows,
                size,
                "message_first_page",
                repetition,
                measured,
                json!({"count":page.messages.len()}),
            );
            let measured = Instant::now();
            let page = history_page(
                conversation.as_ref(),
                Some(snapshot.clone()),
                midpoint_before.clone(),
            )
            .await?;
            sample(
                &mut rows,
                size,
                "message_deep_page",
                repetition,
                measured,
                json!({"count":page.messages.len()}),
            );
            let measured = Instant::now();
            let page = tasks.query_task_runs_page(
                &task_workspace_generation,
                &[TaskRunStatus::Cancelled],
                TASK_PAGE,
                None,
            )?;
            ensure!(
                page.items.len() == TASK_PAGE,
                "bounded task inventory first page must use the actual product cap"
            );
            let continuation = page
                .next_continuation
                .as_deref()
                .context("task first page must expose its real continuation")?;
            sample(
                &mut rows,
                size,
                "task_current_list_page",
                repetition,
                measured,
                json!({"count":page.items.len(),"task_page_size":TASK_PAGE,"workspace_generation":task_workspace_generation,"page_number":1}),
            );
            let measured = Instant::now();
            let next = tasks.query_task_runs_page(
                &task_workspace_generation,
                &[TaskRunStatus::Cancelled],
                TASK_PAGE,
                Some(continuation),
            )?;
            ensure!(
                next.items.len() == TASK_PAGE && next.next_continuation.is_some(),
                "bounded task continuation page lost original filter/generation/count contract"
            );
            ensure!(
                next.items
                    .iter()
                    .all(|run| !page.items.iter().any(|prior| prior.run_id == run.run_id)),
                "task continuation repeated first-page rows"
            );
            sample(
                &mut rows,
                size,
                "task_current_continuation_page",
                repetition,
                measured,
                json!({"count":next.items.len(),"task_page_size":TASK_PAGE,"workspace_generation":task_workspace_generation,"page_number":2}),
            );
            // TaskRuntime owns the process business lease. Drain/drop the parent
            // producer before the independent child is allowed to recover it.
            tasks
                .shutdown_operations()
                .await
                .map_err(anyhow::Error::msg)?;
            drop(tasks);
            let measured = Instant::now();
            let probe =
                run_fresh_process_probe(&case, &database, size, repetition, &digest(&shape_bytes))?;
            sample(
                &mut rows,
                size,
                "fresh_process_database_open_and_business_recovery",
                repetition,
                measured,
                probe,
            );
            tasks = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), scope.clone())?;
            let measured = Instant::now();
            let stored = runtime
                .get_checkpoint(CONVERSATION)
                .await?
                .context("typed snapshot")?;
            let loaded = stored.restore_runtime_payload()?.messages;
            sample(
                &mut rows,
                size,
                "window_read_and_typed_hydrate",
                repetition,
                measured,
                json!({"messages":loaded.len(),"synthetic_json_bytes":shape_bytes.len()}),
            );
            ensure!(
                serde_json::to_vec(&loaded)? == shape_bytes,
                "typed 5.29MB shape changed"
            );
            let measured = Instant::now();
            runtime.save_checkpoint(&checkpoint).await?;
            sample(
                &mut rows,
                size,
                "window_save",
                repetition,
                measured,
                json!({"messages":shaped.len()}),
            );
            let measured = Instant::now();
            let next = schedule.claim_occurrence(now)?;
            ensure!(next.is_none(), "all background occurrences are terminal");
            sample(
                &mut rows,
                size,
                "cron_claim_with_only_unrelated_history",
                repetition,
                measured,
                json!({"claimed":false}),
            );
            let measured = Instant::now();
            let pending = schedule.in_flight_claims(PAGE)?;
            ensure!(
                pending.is_empty(),
                "settled history leaked into active effects"
            );
            sample(
                &mut rows,
                size,
                "cron_in_flight_current_query",
                repetition,
                measured,
                json!({"count":pending.len()}),
            );
        }
        let route = "performance-active-route".to_string();
        let delivery: SqliteDeliveryStore<String, Value> = SqliteDeliveryStore::new(
            database.clone(),
            scope.clone(),
            route.clone(),
            "performance-active-target",
        )
        .with_tables(echo_agent_app_core::api::scheduler::schedule_sqlite::NOTIFICATION_TABLES);
        delivery.enqueue(
            DeliveryEnvelope::new("active-delivery".to_string(), route, json!({"fixed":true})),
            now,
        )?;
        for repetition in 0..REPEATS {
            let measured = Instant::now();
            ensure!(
                delivery.pending()?.len() == 1,
                "fixed delivery was hidden by settled history"
            );
            sample(
                &mut rows,
                size,
                "delivery_fixed_pending_query",
                repetition,
                measured,
                json!({"active":1,"unrelated_terminal":size}),
            );
        }
        let owned = database.clone();
        let (entered_tx, entered_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let held = std::thread::spawn(move || {
            owned.transaction_blocking(None, |connection| {
                connection
                    .execute(
                        "UPDATE echo_product_task_run SET updated_at=updated_at WHERE run_id=?1",
                        [ACTIVE_RUN],
                    )
                    .map_err(error)?;
                entered_tx.send(()).map_err(error)?;
                release_rx.recv().map_err(error)?;
                Ok(())
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(10))?;
        let releasing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(75));
            release_tx.send(())
        });
        let measured = Instant::now();
        database.transaction_blocking(None, |connection| {
            connection
                .execute(
                    "UPDATE echo_product_task_run SET updated_at=updated_at WHERE run_id=?1",
                    [ACTIVE_RUN],
                )
                .map_err(error)?;
            Ok(())
        })?;
        sample(
            &mut rows,
            size,
            "concurrent_writer_wait",
            0,
            measured,
            json!({"controlled_hold_ms":75}),
        );
        releasing
            .join()
            .map_err(|_| anyhow::anyhow!("release thread panicked"))??;
        held.join()
            .map_err(|_| anyhow::anyhow!("writer thread panicked"))??;
        let plans = query_plans(&database)?;
        let disk = sqlite_performance_space::measure(
            &database,
            &case,
            &case.join("uploads"),
            &case.join("artifacts"),
            None,
            Some(&case.join("process-probes")),
        )?;
        cases.push(json!({"history_size":size,"message_count":size,"preparation_ms":preparation_ms,"background_preparation":historical,"native_reference_counts":native_reference_counts,"space":disk,"query_plans":plans,
            "cold_open_qualification":"new independent test-binary process opens the existing SQLite database and restores fixed current business state; OS page cache is not flushed"}));
        fs::write(root.join("samples.json"), serde_json::to_vec_pretty(&rows)?)?;
        fs::write(root.join("cases.json"), serde_json::to_vec_pretty(&cases)?)?;
        println!("completed synthetic size {size}; preparation {preparation_ms:.3}ms");
        tasks
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg)?;
    }
    ensure!(
        source_snapshot()? == source_before,
        "production source changed during performance measurement"
    );
    let report = json!({"source_snapshot_sha256":source_before,"sample_count":rows.len(),"repeats":REPEATS,"message_page_size":PAGE,"task_page_size":TASK_PAGE,"page_limit":PAGE,"page_limit_scope":"messages only; TaskRun inventory uses its actual product cap20","byte_budget":BUDGET,"sample_bytes":shape_bytes.len(),"sample_sha256":digest(&shape_bytes),
        "synthetic_shape":{"messages":111,"system":3,"user":23,"assistant":33,"tool":52,"raw_parts":4789,"duplicated_approved_parts":4789},
        "total_ms":elapsed(total),"cases":cases,"samples":rows,"public_driver_phase_metrics":public_driver_phase_metrics,
        "qualification":"synthetic headless production store API measurements; background SQL fixtures are not product-write qualification",
        "not_measured":["manual GUI <=1 second","IPC/browser rendering","real Provider","physical cold OS cache","original file baseline on this final source","100k Subagent executions"]});
    fs::write(
        root.join("performance-report.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    println!(
        "performance-report={}",
        root.join("performance-report.json").display()
    );
    Ok(())
}
