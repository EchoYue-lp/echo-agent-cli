//! Application business-table schema registration.
//!
//! Each domain owns its DDL. The application format creates the registered
//! schema in the SQLite identity transaction and verifies it on open and
//! snapshot inspection. Independent stores can initialize their own domain.
//!
//! Conventions every registered domain must follow:
//!
//! - 格式 12 中应用负责 echo_product_*，执行内核负责 echo_exec_*。
//!   共享内容池、元数据和可独立使用的框架组件沿用各自的表。
//! - current business state is a real row set, never a single whole-domain
//!   snapshot blob; only non-relational detail lives in a content reference;
//! - business rows, content references and the original operation receipt are
//!   committed in one `SqliteDatabase::transaction_blocking` call;
//! - no domain opens a JSONL event journal as a parallel authority.

use std::{collections::BTreeMap, sync::OnceLock};

use echo_agent::{
    error::{MemoryError, Result as StorageResult},
    sqlite::{SqliteDatabase, rusqlite::Connection},
};

use crate::scheduler::schedule_sqlite::{NOTIFICATION_TABLES, SCHEDULE_TABLES};

const APPLICATION_DDL: &[&str] = &[
    echo_agent::sqlite::EXECUTION_DDL,
    super::transcript::TRANSCRIPT_DDL,
    super::transcript::COMPACT_IM_OUTPUT_DDL,
    super::runtime::CHECKPOINT_DDL,
    super::sqlite::WORKSPACE_PROJECTION_DDL,
    crate::tasks::task_runtime::business_tables::TASK_RUNTIME_DDL,
    crate::conversation_deletion::CONVERSATION_DELETE_OPERATION_DDL,
    crate::agent_router::AGENT_ROUTER_DDL,
    crate::chat_event_log::CHAT_EVENT_DDL,
    echo_agent::evolution::MUTATION_OPERATION_DDL,
    echo_agent::evolution::CHANGE_ENTRY_DDL,
    crate::evolution::sqlite_ops::EVIDENCE_CANDIDATE_DDL,
    crate::evolution::sqlite_ops::REVIEW_OPERATION_DDL,
    echo_agent::memory::MEMORY_KV_DDL,
    echo_agent::memory::MEMORY_KV_FTS_DDL,
    crate::tool_execution::TOOL_EXECUTION_DDL,
    echo_agent::trace::TRACE_RUN_DDL,
];

pub(super) fn create_application_schema(connection: &Connection) -> StorageResult<()> {
    for ddl in APPLICATION_DDL.iter().copied().chain([
        NOTIFICATION_TABLES.ddl().as_str(),
        SCHEDULE_TABLES.ddl().as_str(),
    ]) {
        connection.execute_batch(ddl).map_err(schema_error)?;
    }
    Ok(())
}

type SchemaObjects = BTreeMap<String, (String, String)>;

fn schema_objects(connection: &Connection) -> StorageResult<SchemaObjects> {
    let mut statement = connection
        .prepare("SELECT name,type,sql FROM sqlite_schema WHERE sql IS NOT NULL")
        .map_err(schema_error)?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))
        .map_err(schema_error)?;
    rows.collect::<Result<_, _>>()
        .map_err(|error| schema_error(error).into())
}

pub(super) fn validate_application_schema(connection: &Connection) -> StorageResult<()> {
    static EXPECTED: OnceLock<Result<SchemaObjects, String>> = OnceLock::new();
    let expected = EXPECTED.get_or_init(|| {
        let build = || -> StorageResult<SchemaObjects> {
            let reference = Connection::open_in_memory().map_err(schema_error)?;
            create_application_schema(&reference)?;
            schema_objects(&reference)
        };
        build().map_err(|error| error.to_string())
    });
    let expected = expected.as_ref().map_err(schema_error)?;
    let actual = schema_objects(connection)?;
    for (name, definition) in expected {
        if actual.get(name) != Some(definition) {
            return Err(MemoryError::Unsupported(format!(
                "Echo SQLite business schema is missing or incompatible at {name}"
            ))
            .into());
        }
    }
    // 基础四表由 SqliteDatabase 在注册前创建。额外的旧产品表或另一套执行表都不得并存。
    for (name, (kind, _)) in &actual {
        if kind == "table"
            && !expected.contains_key(name)
            && !matches!(
                name.as_str(),
                "sqlite_sequence"
                    | "echo_agent_database_metadata"
                    | "echo_agent_content_blob"
                    | "echo_agent_content_hash_window"
                    | "echo_agent_memory_kv_head"
            )
        {
            return Err(MemoryError::Unsupported(format!(
                "unexpected table in Echo application schema: {name}"
            ))
            .into());
        }
    }
    crate::tasks::task_runtime::business_tables::validate_task_runtime_schema(connection)
        .map_err(|error| schema_error(error).into())
}

fn schema_error(error: impl std::fmt::Display) -> MemoryError {
    MemoryError::IoError(format!("Echo SQLite business schema: {error}"))
}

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
    if let Some(participant) = conversation_store.and_then(|store| {
        echo_agent::memory::SqliteConversationTransaction::for_store(store.as_ref())
    }) {
        return Ok(participant.database().clone());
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
pub(crate) fn ensure_business_schema(database: &SqliteDatabase) -> anyhow::Result<()> {
    crate::tasks::task_runtime::business_tables::ensure_task_runtime_schema(database)?;
    crate::conversation_deletion::ensure_conversation_deletion_schema(database)?;
    crate::agent_router::ensure_agent_router_schema(database)?;
    // Order matters only where one table references another created here:
    // delivery must exist before schedule_occurrence, and mutation operations
    // before the change entries that point at them.
    crate::chat_event_log::ensure_chat_event_schema(database)?;
    NOTIFICATION_TABLES.ensure(database)?;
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
    let core = crate::application_backup::inspect_application_snapshot(path)?;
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
        "restored current records differ from their original database identity"
    );
    transaction.commit()?;
    Ok(inventory)
}

/// 备份恢复前只读检查Core完整性与Echo表形状；不重验历史Goal/Review证明。
pub fn validate_run_component_file(path: &std::path::Path) -> anyhow::Result<()> {
    inspect_run_component_file(path).map(|_| ())
}
