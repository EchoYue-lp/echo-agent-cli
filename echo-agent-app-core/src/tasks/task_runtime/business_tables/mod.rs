//! Echo 无图运行的 SQLite 当前权威：轻量 Run、逐条事实与原操作回执。
//! 内容池/FK、逻辑 scope、checked revision CAS、真实来源与必要有界历史保持。
//! Framework 独立 DAG 不由此组件初始化；旧应用图组件明确拒绝，不升级或重放。

pub(crate) mod authority;
pub(crate) mod records;
pub(crate) mod repository;
pub(crate) mod result_notice;
pub(crate) mod state;
mod store;

#[cfg(test)]
pub(crate) use store::RunOwnerHeader;
#[cfg(any(feature = "channels", test))]
pub(crate) use store::load_run_owner_header;
#[cfg(test)]
pub(crate) use store::validate_restore_record;
pub(crate) use store::{load_run_state_in_connection, terminal_runs_with_unsettled_owners};
pub(crate) use store::{runs_for_conversation_deletion, validate_restore_run};
pub(crate) use store::{
    visit_snapshot_attachments, visit_snapshot_run_artifact_paths, visit_snapshot_run_command_cells,
};

#[cfg(test)]
mod run_owner_header_tests;
#[cfg(test)]
mod shadow_tests;
#[cfg(test)]
mod tests;

use echo_agent::sqlite::{SqliteDatabase, rusqlite::Connection};
use std::collections::BTreeMap;

pub(crate) const TASK_RUNTIME_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_product_task_run (
    run_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    status TEXT NOT NULL,
    visible_in_task_ui INTEGER NOT NULL CHECK (visible_in_task_ui IN (0, 1)),
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_task_run_list ON echo_product_task_run(visible_in_task_ui, created_at DESC, run_id DESC);
CREATE INDEX IF NOT EXISTS idx_task_run_status ON echo_product_task_run(visible_in_task_ui, status, created_at DESC, run_id DESC);
CREATE INDEX IF NOT EXISTS idx_task_run_conversation ON echo_product_task_run(conversation_id, created_at DESC, run_id DESC);

CREATE TABLE IF NOT EXISTS echo_product_task_goal (
    run_id TEXT PRIMARY KEY NOT NULL REFERENCES echo_product_task_run(run_id) ON DELETE CASCADE,
    goal_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    goal_revision BLOB NOT NULL CHECK (typeof(goal_revision)='blob' AND length(goal_revision)=8)
);
CREATE TABLE IF NOT EXISTS echo_product_task_record (
    run_id TEXT NOT NULL REFERENCES echo_product_task_run(run_id) ON DELETE CASCADE,
    record_kind TEXT NOT NULL,
    record_id TEXT NOT NULL,
    status TEXT,
    position BLOB NOT NULL CHECK (typeof(position) = 'blob' AND length(position) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (run_id, record_kind, record_id)
);
CREATE INDEX IF NOT EXISTS idx_task_record_page ON echo_product_task_record(run_id, record_kind, position, record_id);
CREATE INDEX IF NOT EXISTS idx_task_record_identity ON echo_product_task_record(record_kind, record_id, run_id);
CREATE INDEX IF NOT EXISTS idx_task_record_pending ON echo_product_task_record(record_kind, status, run_id, record_id);

CREATE TABLE IF NOT EXISTS echo_product_task_todo (
    conversation_id TEXT NOT NULL,
    todo_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending','in_progress','completed')),
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (conversation_id, todo_id)
);
CREATE TABLE IF NOT EXISTS echo_product_task_operation_receipt (
    run_id TEXT NOT NULL REFERENCES echo_product_task_run(run_id) ON DELETE CASCADE,
    operation_id TEXT NOT NULL,
    request_digest BLOB NOT NULL CHECK (length(request_digest) = 32),
    resulting_revision BLOB NOT NULL CHECK (typeof(resulting_revision) = 'blob' AND length(resulting_revision) = 8),
    result_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (run_id, operation_id)
);
"#;

const RETIRED_TABLES: [&str; 3] = [
    "echo_agent_plan_task",
    "echo_agent_task_dependency",
    "echo_agent_subagent_run",
];
const RETIRED_KINDS: [&str; 6] = [
    "plan_head",
    "command",
    "attempt_snapshot",
    "attempt_revision",
    "output",
    "plan_task",
];

type ComponentObjects = BTreeMap<String, (String, String, Option<String>)>;

fn component_objects(connection: &Connection) -> anyhow::Result<ComponentObjects> {
    let mut statement=connection.prepare("SELECT name,type,tbl_name,sql FROM sqlite_schema WHERE tbl_name IN ('echo_product_task_run','echo_product_task_goal','echo_product_task_record','echo_product_task_todo','echo_product_task_operation_receipt') ORDER BY name")?;
    let mut objects = BTreeMap::new();
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })? {
        let (name, kind, table, sql) = row?;
        let sql = sql.map(|sql| {
            sql.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase()
        });
        objects.insert(name, (kind, table, sql));
    }
    Ok(objects)
}

/// 只读组件形状门槛。空组件返回false；部分/旧图/异形明确拒绝，原件不变。
pub(crate) fn inspect_task_runtime_schema(connection: &Connection) -> anyhow::Result<bool> {
    for table in RETIRED_TABLES {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
            [table],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            !exists,
            "unsupported Echo graph component {table}; use a fresh no-graph scope; original preserved"
        );
    }
    let legacy: Option<String> = connection.query_row(
        "SELECT min(name) FROM sqlite_schema WHERE type='table' AND name IN (
            'echo_agent_task_run','echo_agent_task_record','echo_agent_work_todo',
            'echo_agent_task_operation_receipt','echo_agent_tool_execution','echo_agent_tool_output_chunk',
            'echo_agent_chat_turn','echo_agent_chat_control','echo_agent_schedule','echo_agent_delivery'
        )", [], |row| row.get(0))?;
    if let Some(table) = legacy {
        anyhow::bail!(
            "unsupported legacy Echo business table {table}; use a fresh root; original preserved"
        );
    }
    let actual = component_objects(connection)?;
    if actual.is_empty() {
        // 若其它Echo业务组件已存在，全部运行表消失也是权威损坏，不能当新建。
        let initialized:bool=connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name IN ('echo_product_chat_turn','echo_product_chat_control','echo_product_conversation_delete_operation','echo_product_tool_execution','echo_product_occurrence','echo_product_review_candidate'))",[],|row|row.get(0))?;
        anyhow::ensure!(
            !initialized,
            "Echo run component is missing from an initialized product database; original preserved"
        );
        return Ok(false);
    }
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(TASK_RUNTIME_DDL)?;
    anyhow::ensure!(
        actual == component_objects(&expected)?,
        "unsupported/partial Echo run component shape; existing data preserved without migration"
    );
    for kind in RETIRED_KINDS {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM echo_product_task_record WHERE record_kind=?1)",
            [kind],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            !exists,
            "retired Echo graph current record {kind}; existing data preserved without replay"
        );
    }
    Ok(true)
}

/// 应用备份/恢复必须在任何业务初始化前调用；Framework Core 格式不认识 Echo 组件。
pub(crate) fn validate_task_runtime_schema(connection: &Connection) -> anyhow::Result<()> {
    anyhow::ensure!(
        inspect_task_runtime_schema(connection)?,
        "Echo run component is missing; refusing backup/current authority adoption"
    );
    Ok(())
}

pub(crate) fn ensure_task_runtime_schema(database: &SqliteDatabase) -> anyhow::Result<()> {
    database.transaction_blocking(None, |connection| {
        let exists = inspect_task_runtime_schema(connection)
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        if !exists {
            connection
                .execute_batch(TASK_RUNTIME_DDL)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        }
        validate_task_runtime_schema(connection)
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    echo_agent::sqlite::ensure_execution_schema(database)?;
    Ok(())
}
