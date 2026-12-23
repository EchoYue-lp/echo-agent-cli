//! 04d 联合夹具（Q0 新增）：应用格式临时库、固定调用链、整库快照、失败注入、
//! 生产恢复校验与真实子进程 harness。
//!
//! 只走 `echo_agent_app_core::api::*` 与 `echo_agent::*` 的**公开面**：这是 `tests/`
//! integration test 的限制；in-crate 的 `src/stream_storage_tests.rs` 不引入本文件。
//! 不打开用户库、真实账号或 GUI；每个 fixture 使用自己的 `TempDir`。

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use echo_agent::memory::{ConversationStore, SqliteConversationTransaction};
use echo_agent::sqlite::SqliteDatabase;
use echo_agent::sqlite::rusqlite::types::ValueRef;
use echo_agent_app_core::api::infra;
use echo_agent_app_core::api::state::inspect_run_component_file;
use echo_agent_app_core::api::tasks::task_runtime::agent_invocation_store::{
    AgentInvocationCommandInput, AgentInvocationCommandOperation, AgentInvocationCommandPhase,
    AgentInvocationInput, AgentInvocationOutcome, AgentInvocationResultInput,
    AgentInvocationStatus, AgentInvocationStore, AgentSessionInput,
};
use echo_agent_app_core::api::tasks::task_runtime::restore_validation::RunRestoreInventory;
use echo_agent_app_core::api::tasks::task_runtime::{
    AttendedMode, DomainProfile, TaskRuntimeStore,
};
use serde_json::{Value, json};

pub const RUN_FIRST: &str = "run-1";
pub const RUN_LATER: &str = "run-2";
pub const RUN_CONTROL: &str = "run-x";
pub const CONV_FIRST: &str = "conv-1";
pub const CONV_LATER: &str = "conv-2";
pub const CONV_CONTROL: &str = "conv-x";
pub const SESSION: &str = "child-A";
pub const EXE_FIRST: &str = "exe-1";
pub const EXE_LATER: &str = "exe-2";
pub const EXE_CONTROL: &str = "exe-x";
pub const CHILD_CONVERSATION: &str = "conv-child";
pub const RESULT_SUMMARY: &str = "04d original tool result";

pub fn react_error(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Other(error.to_string())
}

pub fn session_input(session_id: &str) -> AgentSessionInput {
    AgentSessionInput {
        session_id: session_id.to_string(),
        agent_id: session_id.to_string(),
        agent_role: "researcher".to_string(),
        conversation_id: CHILD_CONVERSATION.to_string(),
    }
}

/// 固定结果正文（同一 fixture 内可复算 content witness）。
pub fn result_value() -> Value {
    json!({
        "status": "completed",
        "summary": RESULT_SUMMARY,
        "bytes": "固定正文🙂",
    })
}

pub fn accepted(execution: &str, parent: &str, session: &str) -> AgentInvocationInput {
    AgentInvocationInput {
        execution_id: execution.to_string(),
        session_id: session.to_string(),
        parent_run_id: parent.to_string(),
        parent_execution_id: None,
        turn_id: format!("turn-{execution}"),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    }
}

pub fn running(execution: &str, parent: &str, session: &str) -> AgentInvocationInput {
    let mut input = accepted(execution, parent, session);
    input.status = AgentInvocationStatus::Running;
    input
}

/// `outcome == Completed` 时带固定 result；其它 outcome 不带 result。
pub fn settled(
    execution: &str,
    parent: &str,
    session: &str,
    outcome: AgentInvocationOutcome,
) -> AgentInvocationInput {
    let mut input = accepted(execution, parent, session);
    input.status = AgentInvocationStatus::Settled;
    input.outcome = Some(outcome);
    if outcome == AgentInvocationOutcome::Completed {
        input.result = Some(AgentInvocationResultInput {
            source_execution_id: execution.to_string(),
            source_event_id: Some("04d-source-event".to_string()),
            value: result_value(),
        });
    }
    input
}

pub fn command_input(
    command_id: &str,
    execution: &str,
    session: &str,
) -> AgentInvocationCommandInput {
    AgentInvocationCommandInput {
        command_id: command_id.to_string(),
        execution_id: execution.to_string(),
        session_id: session.to_string(),
        operation: AgentInvocationCommandOperation::Interrupt,
        message_sha256: None,
        phase: AgentInvocationCommandPhase::Persisted,
        observation: None,
        detail: None,
    }
}

/// 04d 联合 fixture：一个 `TempDir` 下的应用格式文件库（`user/state.sqlite`）。
pub struct Joint04d {
    pub root_path: PathBuf,
    pub user_dir: PathBuf,
    pub database: SqliteDatabase,
    pub conversations: Arc<dyn ConversationStore>,
    pub runtime: Arc<TaskRuntimeStore>,
    pub scope: String,
    pub generation: String,
    _owner: Option<tempfile::TempDir>,
}

impl Joint04d {
    /// 新根：建应用格式库 + `run-1`/`run-2`/`run-x` + `child-A`（owner `run-1`）。
    pub fn new() -> Result<Self> {
        let owner = tempfile::Builder::new()
            .prefix("echo-04d-joint-")
            .tempdir()
            .context("04d: create temp root")?;
        let root_path = owner.path().to_path_buf();
        let mut fixture = Self::open_existing(root_path)?;
        fixture._owner = Some(owner);
        fixture.create_runs()?;
        Ok(fixture)
    }

    /// 打开已存在的 04d 根（同进程重开 / 子进程）；不 re-create runs / session。
    pub fn open_existing(root_path: PathBuf) -> Result<Self> {
        let user_dir = root_path.join("user");
        let conversations = infra::create_conversation_store_in(&user_dir)
            .map_err(|error| anyhow!("04d: create_conversation_store_in: {error:#}"))?;
        let participant = SqliteConversationTransaction::for_store(conversations.as_ref())
            .context("04d: conversation store has no SQLite participant")?;
        let database = participant.database().clone();
        let scope = database
            .workspace_id()
            .context("04d: application database has no workspace id")?
            .to_string();
        let generation = database.product_data_generation().to_string();
        let runtime = Arc::new(
            TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), scope.clone())
                .map_err(|error| anyhow!("04d: open TaskRuntimeStore: {error:#}"))?,
        );
        Ok(Self {
            root_path,
            user_dir,
            database,
            conversations,
            runtime,
            scope,
            generation,
            _owner: None,
        })
    }

    fn create_runs(&mut self) -> Result<()> {
        for (run, conversation, message, goal) in [
            (RUN_FIRST, CONV_FIRST, "msg-1", "04d first parent"),
            (RUN_LATER, CONV_LATER, "msg-2", "04d continuation parent"),
            (RUN_CONTROL, CONV_CONTROL, "msg-x", "04d unrelated control"),
        ] {
            self.runtime
                .create_run(
                    run,
                    &self.scope,
                    conversation,
                    message,
                    DomainProfile::General,
                    goal,
                    "chat",
                    AttendedMode::Attended,
                )
                .map_err(|error| anyhow!("04d: create_run {run}: {error}"))?;
        }
        let first = self.bind(RUN_FIRST)?;
        first
            .register_session(session_input(SESSION))
            .map_err(|error| anyhow!("04d: register_session {SESSION}: {error:#}"))?;
        Ok(())
    }

    pub fn bind(&self, owner_run: &str) -> Result<AgentInvocationStore> {
        AgentInvocationStore::bind(self.runtime.clone(), owner_run, &self.generation)
            .map_err(|error| anyhow!("04d: bind invocation owner {owner_run}: {error:#}"))
    }

    pub fn register_session(&self, owner_run: &str, session_id: &str) -> Result<()> {
        self.bind(owner_run)?
            .register_session(session_input(session_id))
            .map(|_| ())
            .map_err(|error| anyhow!("04d: register_session {session_id}: {error:#}"))
    }

    /// 释放全部 DB 句柄但保留同一个 TempDir：子进程 / 同进程重开的入口。
    pub fn detach(self) -> Result<(PathBuf, Option<tempfile::TempDir>)> {
        let Self {
            root_path,
            user_dir: _,
            database,
            conversations,
            runtime,
            scope: _,
            generation: _,
            _owner,
        } = self;
        drop(database);
        drop(conversations);
        drop(runtime);
        Ok((root_path, _owner))
    }

    /// 同进程重开：消费旧句柄，重新打开同一 `user/state.sqlite`（不 re-create）。
    pub fn reopen(self) -> Result<Self> {
        let Self {
            root_path,
            _owner,
            database,
            conversations,
            runtime,
            ..
        } = self;
        drop((database, conversations, runtime));
        let mut next = Self::open_existing(root_path)?;
        next._owner = _owner;
        Ok(next)
    }

    /// 只读生产恢复校验：先 `backup_to` 一致快照，再 `inspect_run_component_file`；
    /// 断言检查过程不改写输入字节。
    pub fn inspect(&self) -> Result<RunRestoreInventory> {
        let path = self
            .root_path
            .join(format!("04d-inspect-{}.sqlite", uuid::Uuid::new_v4()));
        self.database
            .backup_to(&path)
            .map_err(|error| anyhow!("04d: backup_to for inspect: {error}"))?;
        let before = std::fs::read(&path)?;
        let inventory = inspect_run_component_file(&path)
            .map_err(|error| anyhow!("04d: inspect_run_component_file: {error:#}"))?;
        ensure!(
            std::fs::read(&path)? == before,
            "04d: inspect_run_component_file modified its read-only input"
        );
        Ok(inventory)
    }

    pub fn event_count(&self, run_id: &str) -> Result<usize> {
        Ok(self
            .runtime
            .list_events(run_id, 0)
            .map_err(|error| anyhow!("04d: list_events {run_id}: {error}"))?
            .len())
    }

    pub fn delete_events(&self, run_id: &str) -> Result<usize> {
        self.database
            .transaction_blocking(None, |connection| {
                connection
                    .execute(
                        "DELETE FROM echo_product_task_record WHERE run_id=?1 AND record_kind='event'",
                        echo_agent::sqlite::rusqlite::params![run_id],
                    )
                    .map_err(react_error)
            })
            .map_err(|error| anyhow!("04d: delete events for {run_id}: {error}"))
    }
}

// ── 整库行快照（主库当前状态） ───────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbSnapshot {
    pub runs: Vec<Value>,
    pub records: Vec<Value>,
    pub content: Vec<Value>,
    pub tool_executions: Vec<Value>,
    pub tool_chunks: Vec<Value>,
    pub receipts: Vec<Value>,
}

impl DbSnapshot {
    pub fn capture(database: &SqliteDatabase) -> Result<Self> {
        Ok(Self {
            runs: query_rows(
                database,
                "SELECT run_id,workspace_id,conversation_id,status,hex(revision) AS revision_hex,\
                        goal_content_id,hex(goal_revision) AS goal_revision_hex,payload_content_id,created_at,updated_at \
                 FROM echo_product_task_run LEFT JOIN echo_product_task_goal USING(run_id) ORDER BY run_id",
            )?,
            records: query_rows(
                database,
                "SELECT run_id,record_kind,record_id,status,hex(position) AS position_hex,payload_content_id \
                 FROM echo_product_task_record ORDER BY run_id,record_kind,record_id",
            )?,
            content: query_rows(
                database,
                "SELECT content_id,codec,byte_length,hex(sha256) AS sha256_hex,length(payload) AS payload_len \
                 FROM echo_agent_content_blob ORDER BY content_id",
            )?,
            tool_executions: query_rows(
                database,
                "SELECT detail_ref,invocation_key,conversation_id,run_id,status,payload_content_id,updated_at \
                 FROM echo_product_tool_execution ORDER BY detail_ref",
            )?,
            tool_chunks: query_rows(
                database,
                "SELECT execution_id,stream_id,byte_offset,byte_length,is_terminal,hex(position) AS position_hex,content_ref \
                 FROM echo_exec_output_chunk ORDER BY execution_id,stream_id,position",
            )?,
            receipts: query_rows(
                database,
                "SELECT run_id,operation_id,hex(resulting_revision) AS resulting_revision_hex,result_content_id \
                 FROM echo_product_task_operation_receipt ORDER BY run_id,operation_id",
            )?,
        })
    }

    pub fn diff(&self, other: &Self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, left, right) in [
            ("task_run", &self.runs, &other.runs),
            ("task_record", &self.records, &other.records),
            ("content_blob", &self.content, &other.content),
            (
                "tool_execution",
                &self.tool_executions,
                &other.tool_executions,
            ),
            ("tool_output_chunk", &self.tool_chunks, &other.tool_chunks),
            ("operation_receipt", &self.receipts, &other.receipts),
        ] {
            let left: BTreeSet<String> = left.iter().map(|value| value.to_string()).collect();
            let right: BTreeSet<String> = right.iter().map(|value| value.to_string()).collect();
            for only in left.difference(&right).take(8) {
                out.push(format!("{name} only-before: {only}"));
            }
            for only in right.difference(&left).take(8) {
                out.push(format!("{name} only-after: {only}"));
            }
        }
        out
    }

    pub fn assert_same(&self, other: &Self, label: &str) -> Result<()> {
        let diff = self.diff(other);
        ensure!(
            diff.is_empty(),
            "04d[{label}] database snapshot changed: {}",
            diff.join(" | ")
        );
        Ok(())
    }
}

fn query_rows(database: &SqliteDatabase, sql: &str) -> Result<Vec<Value>> {
    database
        .read_blocking(None, |connection| {
            let mut statement = connection.prepare(sql).map_err(react_error)?;
            let columns: Vec<String> = statement
                .column_names()
                .map(|name| name.to_string())
                .collect();
            let mut rows = statement.query([]).map_err(react_error)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(react_error)? {
                let mut object = serde_json::Map::new();
                for (index, name) in columns.iter().enumerate() {
                    let value = match row.get_ref(index).map_err(react_error)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Integer(number) => json!(number),
                        ValueRef::Real(number) => json!(number),
                        ValueRef::Text(bytes) => {
                            Value::String(String::from_utf8_lossy(bytes).into_owned())
                        }
                        ValueRef::Blob(bytes) => {
                            Value::String(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
                        }
                    };
                    object.insert(name.clone(), value);
                }
                out.push(Value::Object(object));
            }
            Ok(out)
        })
        .map_err(|error| anyhow!("04d snapshot query: {error}"))
}

// ── 提交前错误注入：SQLite trigger（04b parent_link_atomicity_tests 同法） ──

fn assert_trigger_token(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | ' ')),
        "04d: unsafe trigger token {value:?}"
    );
    Ok(())
}

pub fn install_record_trigger(
    database: &SqliteDatabase,
    name: &str,
    record_kind: &str,
    marker: &str,
) -> Result<()> {
    assert_trigger_token(name)?;
    assert_trigger_token(record_kind)?;
    assert_trigger_token(marker)?;
    let sql = format!(
        "CREATE TRIGGER \"{name}\" BEFORE INSERT ON echo_product_task_record \
         WHEN NEW.record_kind='{record_kind}' \
         BEGIN SELECT RAISE(ABORT,'{marker}'); END;"
    );
    database
        .transaction_blocking(None, |connection| {
            connection.execute_batch(&sql).map_err(react_error)
        })
        .map_err(|error| anyhow!("04d: install trigger {name}: {error}"))?;
    Ok(())
}

pub fn drop_record_trigger(database: &SqliteDatabase, name: &str) -> Result<()> {
    assert_trigger_token(name)?;
    let sql = format!("DROP TRIGGER IF EXISTS \"{name}\";");
    database
        .transaction_blocking(None, |connection| {
            connection.execute_batch(&sql).map_err(react_error)
        })
        .map_err(|error| anyhow!("04d: drop trigger {name}: {error}"))?;
    Ok(())
}

/// 只读查询：`hex(sha256)` 与 content blob 行对 result pin 的对照。
pub fn content_sha_hex(database: &SqliteDatabase, content_id: &str) -> Result<String> {
    database
        .read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT hex(sha256) FROM echo_agent_content_blob WHERE content_id=?1",
                    echo_agent::sqlite::rusqlite::params![content_id],
                    |row| row.get::<_, String>(0),
                )
                .map_err(react_error)
        })
        .map_err(|error| anyhow!("04d: read content sha for {content_id}: {error}"))
}

pub fn scalar_i64(database: &SqliteDatabase, sql: &str, param: &str) -> Result<i64> {
    database
        .read_blocking(None, |connection| {
            connection
                .query_row(sql, [param], |row| row.get::<_, i64>(0))
                .map_err(react_error)
        })
        .map_err(|error| anyhow!("04d scalar query: {error}"))
}

// ── 真实子进程 harness（复用 04b `cold_owner_recovery_tests` 的 current_exe 模式） ──

pub fn write_invocation_manifest(
    root: &Path,
    selector: &str,
    parent_pid: u32,
    nonce: &str,
) -> Result<()> {
    std::fs::write(
        root.join("invocation.json"),
        serde_json::to_vec(&json!({
            "selector": selector,
            "nonce": nonce,
            "parent_pid": parent_pid,
        }))?,
    )?;
    Ok(())
}

pub fn verify_invocation_manifest(root: &Path, selector: &str, nonce: &str) -> Result<()> {
    let manifest: Value = serde_json::from_slice(&std::fs::read(root.join("invocation.json"))?)?;
    ensure!(
        manifest.get("selector").and_then(Value::as_str) == Some(selector)
            && manifest.get("nonce").and_then(Value::as_str) == Some(nonce),
        "04d: child has no original invocation proof (selector/nonce mismatch)"
    );
    let parent_pid = manifest
        .get("parent_pid")
        .and_then(Value::as_u64)
        .context("04d: parent pid missing in invocation manifest")?;
    ensure!(
        parent_pid != u64::from(std::process::id()),
        "04d: child must be an independent process, not the parent test"
    );
    Ok(())
}

pub fn child_role() -> Option<(String, PathBuf, String)> {
    let role = std::env::var("ARCH04D_ROLE").ok()?;
    let root = PathBuf::from(std::env::var("ARCH04D_ROOT").ok()?);
    let nonce = std::env::var("ARCH04D_NONCE").ok()?;
    Some((role, root, nonce))
}

pub fn spawn_role(
    selector: &str,
    role: &str,
    root: &Path,
    nonce: &str,
) -> Result<std::process::Child> {
    let program = std::env::current_exe().context("04d: current test executable")?;
    std::process::Command::new(program)
        .arg(selector)
        .args(["--exact", "--nocapture", "--test-threads=1"])
        .env("ARCH04D_ROLE", role)
        .env("ARCH04D_ROOT", root)
        .env("ARCH04D_NONCE", nonce)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("04d: spawn child role {role}"))
}

pub fn wait_role(child: std::process::Child, role: &str) -> Result<String> {
    let output = child.wait_with_output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    ensure!(
        output.status.success(),
        "04d child {role} failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    ensure!(
        stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
        "04d child {role} did not run exactly the selected test:\n{stdout}\n{stderr}"
    );
    Ok(stdout)
}

pub fn run_role(selector: &str, role: &str, root: &Path, nonce: &str) -> Result<String> {
    wait_role(spawn_role(selector, role, root, nonce)?, role)
}

pub fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

pub fn wait_for_files(paths: &[PathBuf], timeout: std::time::Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if paths.iter().all(|path| path.is_file()) {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "04d: timed out waiting for ready files: {:?}",
                paths
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
