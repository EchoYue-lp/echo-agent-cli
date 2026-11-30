//! Application business-table schema registration.
//!
//! The SQLite business tables are product policy, so each domain module owns
//! the DDL for the tables it is the single writer of, plus an idempotent
//! `ensure_*_schema(&SqliteDatabase)` entry point. This module is the one place
//! that runs those entry points while opening a workspace/user database, so a
//! domain can add tables without editing the shared owner.
//!
//! Registration is deliberately explicit: a table only becomes part of the new
//! format when its owning module is listed below. The database metadata identity
//! (see `echo_agent::sqlite::ensure_schema`) is unchanged by adding tables, so
//! 已存在组件必须先通过精确shape校验；旧图/部分schema拒绝且原件保持，不升级。
//!
//! Conventions every registered domain must follow:
//!
//! - table names use the `echo_agent_` prefix and are created with
//!   `CREATE TABLE IF NOT EXISTS` exactly as designed in
//!   `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/chapters/
//!   01-数据库表设计.md`;
//! - current business state is a real row set, never a single whole-domain
//!   snapshot blob; only non-relational detail lives in a content reference;
//! - business rows, content references and the original operation receipt are
//!   committed in one `SqliteDatabase::transaction_blocking` call;
//! - no domain opens a JSONL event journal as a parallel authority.

use echo_agent::sqlite::SqliteDatabase;

/// 在任何Core/业务初始化可能写入前，只读核已有Echo运行组件。
/// 空组件可在原新建流程创建；旧图、部分authority或异形必须保原件拒绝。
pub(crate) fn inspect_existing_run_component(path: &std::path::Path) -> anyhow::Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let connection = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
        path,
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    crate::tasks::task_runtime::business_tables::inspect_task_runtime_schema(&connection)?;
    Ok(())
}

/// The stable business scope key for delivery/schedule/evolution/trace rows.
///
/// Workspace databases use their identified workspace; the user-level database
/// uses a constant so global rows never collide with workspace rows even when a
/// workspace id is missing from an older row.
pub(crate) fn business_scope_id(database: &SqliteDatabase) -> String {
    match database.kind() {
        echo_agent::sqlite::DatabaseKind::Workspace => database
            .workspace_id()
            .map(str::to_owned)
            .unwrap_or_else(|| "workspace".to_string()),
        echo_agent::sqlite::DatabaseKind::User => "user".to_string(),
    }
}

/// The single business database owner shared by every product store.
///
/// Production always passes the SQLite conversation store's database, so task,
/// chat, delivery, schedule, evolution, tool and trace rows can be committed in
/// the same transaction as transcript/runtime state. Test or memory-only
/// compositions get a private in-memory core database instead of silently
/// falling back to a file journal.
pub(crate) fn shared_business_database(
    conversation_store: Option<&std::sync::Arc<dyn echo_agent::memory::ConversationStore>>,
) -> anyhow::Result<SqliteDatabase> {
    if let Some(database) = conversation_store
        .and_then(|store| store.transaction_participant())
        .and_then(|value| value.downcast_ref::<echo_agent::memory::SqliteConversationStore>())
        .map(|store| store.database().clone())
    {
        return Ok(database);
    }
    let database = SqliteDatabase::open_in_memory_core(
        echo_agent::sqlite::DatabaseKind::Workspace,
        "in-memory-business",
        Some("workspace"),
    )?;
    crate::state::sqlite::ensure_workspace_schema(&database)?;
    Ok(database)
}

/// Create every registered business table in the open database.
///
/// Idempotent: every domain uses `CREATE TABLE IF NOT EXISTS`, so reopening an
/// already-initialised file performs no write beyond reading the schema.
/// Business retention holders (design `### 工具输出、Trace 与保留引用`).
///
/// The design makes retention a relation, not a generic journal pin/floor. No
/// store consumes it yet, so only the exchange shape is created here; adding a
/// row is the owning business transaction's job.
const RETENTION_REF_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_retention_ref (
    scope_id TEXT NOT NULL,
    holder_id TEXT NOT NULL,
    resource_kind TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    expires_at TEXT,
    PRIMARY KEY (scope_id, holder_id, resource_kind, resource_id)
);
CREATE INDEX IF NOT EXISTS idx_retention_resource ON echo_agent_retention_ref(resource_kind, resource_id, expires_at);
"#;

fn ensure_retention_ref_schema(database: &SqliteDatabase) -> anyhow::Result<()> {
    database
        .transaction_blocking(None, |connection| {
            connection
                .execute_batch(RETENTION_REF_DDL)
                .map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "create retention reference table: {error}"
                    ))
                })
        })
        .map_err(anyhow::Error::new)?;
    Ok(())
}

pub(crate) fn ensure_business_schema(database: &SqliteDatabase) -> anyhow::Result<()> {
    crate::tasks::task_runtime::business_tables::ensure_task_runtime_schema(database)?;
    ensure_retention_ref_schema(database)?;
    crate::conversation_deletion::ensure_conversation_deletion_schema(database)?;
    crate::agent_router::ensure_agent_router_schema(database)?;
    // Order matters only where one table references another created here:
    // delivery must exist before schedule_occurrence, and mutation operations
    // before the change entries that point at them.
    crate::chat_event_log::ensure_chat_event_schema(database)?;
    echo_agent::delivery::ensure_delivery_schema(database)?;
    crate::scheduler::ensure_schedule_schema(database)?;
    echo_agent::evolution::ensure_evolution_schema(database)?;
    crate::evolution::ensure_evolution_schema(database)?;
    echo_agent::memory::SqliteMemoryKv::ensure_schema(database)?;
    crate::tool_execution::ensure_tool_execution_schema(database)?;
    echo_agent::trace::ensure_trace_schema(database)?;
    Ok(())
}

/// 显式检查当前Echo业务表形状。SQLite完整性/FK/content SHA由Core备份receipt负责。
/// 此函数不恢复Run、不解析历史Goal证明或初始化生产者。
pub fn validate_run_component(database: &SqliteDatabase) -> anyhow::Result<()> {
    database
        .read_blocking(None, |connection| {
            let transaction = connection
                .unchecked_transaction()
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            crate::tasks::task_runtime::business_tables::validate_task_runtime_schema(&transaction)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            transaction
                .commit()
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })
        .map_err(Into::into)
}

/// 返回原SQL身份与SQLite当前业务行数。不会把Goal/Review/source证明当作
/// 通用备份准入条件，也不会写入/初始化备份文件。
pub fn inspect_run_component_file(
    path: &std::path::Path,
) -> anyhow::Result<crate::tasks::task_runtime::restore_validation::RunRestoreInventory> {
    let core = echo_agent::sqlite::SqliteBackupReceipt::inspect(path)?;
    let connection = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
        path,
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let transaction = connection.unchecked_transaction()?;
    use anyhow::Context;
    crate::tasks::task_runtime::business_tables::validate_task_runtime_schema(&transaction)
        .context("Echo business schema shape")?;
    let inventory =
        crate::tasks::task_runtime::restore_validation::validate_current_records(&transaction)
            .context("Echo current row inventory")?;
    anyhow::ensure!(
        inventory.database_id == core.database_id
            && inventory.product_data_generation == core.product_data_generation,
        "restored current records differ from their original Core identity"
    );
    transaction.commit()?;
    Ok(inventory)
}

/// 备份恢复前只读检查Core完整性与Echo表形状；不重验历史Goal/Review证明。
pub fn validate_run_component_file(path: &std::path::Path) -> anyhow::Result<()> {
    inspect_run_component_file(path).map(|_| ())
}
