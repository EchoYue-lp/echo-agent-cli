// Schema acceptance for the Echo business-table route.
//
// These assertions encode the invariants the design makes about the on-disk
// shape rather than about any one store API:
//
// - every product business table from `chapters/01-数据库表设计.md` exists;
// - 每一张表的前缀与逻辑写入者一致。
// - foreign keys and reference closure hold after schema creation;
// - the optional generic journal tables are **absent** from an Echo database,
//   so a file/journal route cannot be resurrected by schema defaults.
//
// The test is intentionally table-level: a store that forgets to register its
// DDL fails here even when its own unit tests use a private database.

use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

const BUSINESS_TABLES: &[&str] = &[
    "echo_product_task_run",
    "echo_product_task_goal",
    "echo_product_task_todo",
    "echo_exec_execution",
    "echo_exec_lease",
    "echo_exec_command_cell",
    "echo_exec_tool_call",
    "echo_product_task_record",
    "echo_product_task_operation_receipt",
    "echo_product_chat_turn",
    "echo_product_chat_control",
    "echo_product_chat_projection",
    "echo_product_chat_usage",
    "echo_product_chat_change",
    "echo_product_notification_obligation",
    "echo_product_notification_attempt",
    "echo_product_schedule",
    "echo_product_occurrence",
    "echo_agent_memory_kv",
    "echo_product_review_candidate",
    "echo_product_review_operation",
    "echo_agent_mutation_operation",
    "echo_agent_change_entry",
    "echo_product_tool_execution",
    "echo_exec_output_chunk",
    "echo_agent_trace_run",
    "echo_agent_trace_event",
    "echo_product_conversation_delete_operation",
    "echo_product_agent_inbox_target",
    "echo_product_agent_group",
];

const RETIRED_AND_OPTIONAL_TABLES: &[&str] = &[
    "echo_agent_delivery",
    "echo_agent_delivery_attempt",
    "echo_agent_schedule",
    "echo_agent_schedule_occurrence",
    "echo_agent_tool_execution",
    "echo_agent_tool_output_chunk",
    "echo_agent_task_run",
    "echo_agent_chat_turn",
    "echo_agent_history_entry",
    "echo_agent_retention_ref",
    "echo_agent_plan_task",
    "echo_agent_task_dependency",
    "echo_agent_subagent_run",
    "echo_agent_journal_stream",
    "echo_agent_journal_batch",
    "echo_agent_journal_event",
    "echo_agent_read_projection",
    "echo_agent_read_projection_item",
    "echo_agent_retention_pin",
];

fn open_workspace_database() -> anyhow::Result<SqliteDatabase> {
    let database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "business-schema-test",
        Some("workspace"),
    )?;
    Ok(database)
}

#[test]
fn every_designed_business_table_exists_with_prefix_and_closed_references() -> anyhow::Result<()> {
    let database = open_workspace_database()?;
    crate::state::sqlite::ensure_workspace_schema(&database)?;
    database.read_blocking(None, |connection| {
        for table in BUSINESS_TABLES {
            let exists: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            assert_eq!(exists, 1, "missing business table {table}");
        }
        let ordinary: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_list WHERE schema='main' AND type='table' AND (name GLOB 'echo_agent_*' OR name GLOB 'echo_product_*' OR name GLOB 'echo_exec_*')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(ordinary, 57);
        let unprefixed: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' \
                 AND name NOT GLOB 'echo_agent_*' AND name NOT GLOB 'echo_product_*' AND name NOT GLOB 'echo_exec_*' AND name NOT GLOB 'sqlite_*'",
                [],
                |row| row.get(0),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(unprefixed, 0, "application tables must keep the prefix");
        let broken: i64 = connection
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(broken, 0, "schema must not leave dangling references");
        Ok(())
    })?;
    Ok(())
}

#[test]
fn echo_database_does_not_create_optional_journal_tables() -> anyhow::Result<()> {
    let database = open_workspace_database()?;
    crate::state::sqlite::ensure_workspace_schema(&database)?;
    database.read_blocking(None, |connection| {
        for table in RETIRED_AND_OPTIONAL_TABLES {
            let exists: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            assert_eq!(
                exists, 0,
                "Echo must not create retired graph or optional journal table {table}"
            );
        }
        Ok(())
    })?;
    Ok(())
}

#[test]
fn opening_twice_is_idempotent_and_preserves_rows() -> anyhow::Result<()> {
    let database = open_workspace_database()?;
    crate::state::sqlite::ensure_workspace_schema(&database)?;
    database.transaction_blocking(None, |connection| {
        echo_agent::sqlite::put_text(connection, "schema-probe").map(|_| ())
    })?;
    crate::state::sqlite::ensure_workspace_schema(&database)?;
    database.read_blocking(None, |connection| {
        let rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                row.get(0)
            })
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(rows, 1);
        Ok(())
    })?;
    Ok(())
}
