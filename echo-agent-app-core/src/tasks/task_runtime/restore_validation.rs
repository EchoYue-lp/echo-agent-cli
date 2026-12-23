//! 应用备份/恢复的显式只读预检。只检查原当前行与引用，不创建/恢复运行者。
//! 各领域复用自己的typed helper；这里不拥有私有业务payload或状态转换。
use anyhow::{Context, Result, ensure};
use echo_agent::sqlite::rusqlite::{Connection, OptionalExtension, params};
use echo_agent::sqlite::{CODEC_JSON, decode_sequence, get_content};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use super::work_arrangement::{WorkRecordIdentity, WorkTodoInput, WorkTodoStatus};

const INVOCATION_RESTORE_KINDS: [&str; 6] = [
    "agent_session",
    "session_active_invocation",
    "agent_invocation",
    "agent_invocation_result",
    "agent_invocation_link",
    "agent_invocation_command",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRestoreInventory {
    pub database_id: String,
    pub product_data_generation: String,
    pub runs: u64,
    pub validated_records: BTreeMap<String, u64>,
}

/// Read-only structural inventory for an application SQLite snapshot. Core
/// inspection owns integrity/FK/content SHA checks; this counts app rows,
/// checks the registered table shape, and re-validates the six persisted
/// Agent invocation record kinds against their original owner identity.
/// It never replays Goal/Review history or creates an execution owner.
pub(crate) fn validate_current_records(connection: &Connection) -> Result<RunRestoreInventory> {
    super::business_tables::validate_task_runtime_schema(connection)?;
    let (database_id, generation): (String, String) = connection.query_row(
        "SELECT database_id,product_data_generation FROM echo_agent_database_metadata WHERE singleton=1",
        [], |row| Ok((row.get(0)?,row.get(1)?)),
    )?;
    ensure!(
        !database_id.is_empty() && !generation.is_empty(),
        "backup lost original database identity"
    );
    let mut report = RunRestoreInventory {
        database_id,
        product_data_generation: generation,
        runs: u64::try_from(connection.query_row(
            "SELECT COUNT(*) FROM echo_product_task_run",
            [],
            |row| row.get::<_, i64>(0),
        )?)?,
        validated_records: BTreeMap::new(),
    };
    let mut statement = connection.prepare(
        "SELECT record_kind,COUNT(*) FROM echo_product_task_record WHERE record_kind<>'work_todo' GROUP BY record_kind ORDER BY record_kind",
    )?;
    let counts = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for count in counts {
        let (kind, rows) = count?;
        report.validated_records.insert(kind, u64::try_from(rows)?);
    }
    let validated_invocations = validate_invocation_restore_records(
        connection,
        &report.database_id,
        &report.product_data_generation,
    )?;
    let counted_invocations = INVOCATION_RESTORE_KINDS
        .iter()
        .map(|kind| report.validated_records.get(*kind).copied().unwrap_or(0))
        .sum::<u64>();
    ensure!(
        validated_invocations == counted_invocations,
        "restored invocation validation count disagrees with current record inventory"
    );
    let validated_native_sources = super::store::validate_restore_native_source_records(
        connection,
        &report.database_id,
        &report.product_data_generation,
    )?;
    let counted_native_sources = ["native_primary_source", "native_fact"]
        .iter()
        .map(|kind| report.validated_records.get(*kind).copied().unwrap_or(0))
        .sum::<u64>();
    ensure!(
        validated_native_sources == counted_native_sources,
        "restored native source validation count disagrees with current record inventory"
    );
    // 05e：终态通知义务资格（result_notice_v1）的只读恢复校验。它只证明
    // 「终态时写下的原义务」身份/结果/原 admission 一致，不触发任何通知。
    let validated_result_notices =
        super::business_tables::result_notice::validate_result_notice_records(connection)?;
    let counted_result_notices = report
        .validated_records
        .get("result_notice_v1")
        .copied()
        .unwrap_or(0);
    ensure!(
        validated_result_notices == counted_result_notices,
        "restored result notice validation count disagrees with current record inventory"
    );
    let todos = validate_session_todos(connection)?;
    report.validated_records.insert("work_todo".into(), todos);
    let tools: i64 = connection.query_row(
        "SELECT COUNT(*) FROM echo_product_tool_execution",
        [],
        |row| row.get(0),
    )?;
    report
        .validated_records
        .insert("tool_execution".into(), u64::try_from(tools)?);
    Ok(report)
}

/// 六类调用当前事实的只读恢复核验：先做 SQL 聚合唯一性检查，再按原 Run
/// owner 逐条复用既有 typed restore validator。不取得 producer、不结算、不写回。
fn validate_invocation_restore_records(
    connection: &Connection,
    database_id: &str,
    generation: &str,
) -> Result<u64> {
    for kind in ["agent_session", "agent_invocation"] {
        let duplicate: Option<(String, String, i64)> = connection
            .query_row(
                "SELECT r.workspace_id,t.record_id,COUNT(*) \
                 FROM echo_product_task_record t JOIN echo_product_task_run r ON r.run_id=t.run_id \
                 WHERE t.record_kind=?1 \
                 GROUP BY r.workspace_id,t.record_id HAVING COUNT(*)>1 LIMIT 1",
                [kind],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((scope, record_id, count)) = duplicate {
            anyhow::bail!("restored {kind} has {count} owners in scope {scope}: {record_id}");
        }
    }
    let mut statement = connection.prepare(
        "SELECT run_id,record_kind,record_id FROM echo_product_task_record \
         WHERE record_kind IN ('agent_session','session_active_invocation','agent_invocation', \
           'agent_invocation_result','agent_invocation_link','agent_invocation_command') \
         ORDER BY run_id,record_kind,record_id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut owners: BTreeMap<String, WorkRecordIdentity> = BTreeMap::new();
    let mut validated = 0_u64;
    for (run_id, kind, record_id) in rows {
        let owner = match owners.entry(run_id.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(super::business_tables::validate_restore_run(
                    connection,
                    database_id,
                    generation,
                    &run_id,
                )?)
            }
        };
        ensure!(
            super::agent_invocation_store::validate_restore_record(
                connection, owner, &kind, &record_id
            )?,
            "restored invocation record kind is unsupported: {kind}"
        );
        validated = validated
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("restored invocation count overflow"))?;
    }
    Ok(validated)
}

fn validate_session_todos(connection: &Connection) -> Result<u64> {
    let mut statement = connection.prepare(
        "SELECT conversation_id,todo_id,status,revision,payload_content_id FROM echo_product_task_todo ORDER BY conversation_id,todo_id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let (database_id, generation, workspace_id): (String, String, Option<String>) =
        connection.query_row(
            "SELECT database_id,product_data_generation,workspace_id FROM echo_agent_database_metadata WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
    let workspace_id = workspace_id.context("session Todo database has no workspace identity")?;
    let mut conversations = BTreeSet::new();
    for (conversation_id, todo_id, status, revision, content_id) in &rows {
        ensure!(
            !conversation_id.trim().is_empty() && !todo_id.trim().is_empty(),
            "restored session Todo has an empty conversation or id"
        );
        if conversations.insert(conversation_id.as_str()) {
            let mut run_statement = connection.prepare(
                "SELECT run_id FROM echo_product_task_run WHERE conversation_id=?1 AND workspace_id=?2 ORDER BY run_id",
            )?;
            let run_ids = run_statement
                .query_map(params![conversation_id, workspace_id], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut validated_owner = false;
            let mut owner_errors = Vec::new();
            for run_id in run_ids {
                let owner = match super::business_tables::validate_restore_run(
                    connection,
                    &database_id,
                    &generation,
                    &run_id,
                ) {
                    Ok(owner) => owner,
                    Err(error) => {
                        owner_errors.push(format!("{run_id}: {error:#}"));
                        continue;
                    }
                };
                if owner.owner_conversation_id.as_str() == conversation_id.as_str()
                    && owner.scope_id == workspace_id
                {
                    validated_owner = true;
                    break;
                }
                owner_errors.push(format!("{run_id}: typed owner coordinates disagree"));
            }
            ensure!(
                validated_owner,
                "restored session Todo has no valid same-database/workspace TaskRun: {}",
                owner_errors.join("; ")
            );
        }
        ensure!(
            decode_sequence(revision)? > 0,
            "restored session Todo revision must be positive"
        );
        let stored_status = match status.as_str() {
            "pending" => WorkTodoStatus::Pending,
            "in_progress" => WorkTodoStatus::InProgress,
            "completed" => WorkTodoStatus::Completed,
            other => anyhow::bail!("restored session Todo has unsupported status {other}"),
        };
        let byte_length: i64 = connection.query_row(
            "SELECT byte_length FROM echo_agent_content_blob WHERE content_id=?1",
            [content_id],
            |row| row.get(0),
        )?;
        ensure!(
            (0..=65_536).contains(&byte_length),
            "restored session Todo payload exceeds its bound"
        );
        let (codec, payload) = get_content(connection, content_id)?
            .ok_or_else(|| anyhow::anyhow!("restored session Todo payload is missing"))?;
        ensure!(
            codec == CODEC_JSON,
            "restored session Todo payload uses an unsupported codec"
        );
        let item: WorkTodoInput = serde_json::from_slice(&payload)?;
        ensure!(
            item.todo_id == *todo_id && item.status == stored_status,
            "restored session Todo row disagrees with its typed current payload"
        );
        ensure!(
            item.todo_id.chars().count() <= 256
                && !item.todo_id.trim().is_empty()
                && item.content.chars().count() <= 4096
                && !item.content.trim().is_empty(),
            "restored session Todo exceeds its bounded id/content size"
        );
    }
    Ok(u64::try_from(rows.len())?)
}

#[cfg(test)]
#[path = "restore_validation_tests.rs"]
pub(crate) mod tests;
