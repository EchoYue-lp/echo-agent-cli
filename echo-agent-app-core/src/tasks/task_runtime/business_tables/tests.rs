//! 无图存储仍执行原 current/CAS/receipt/source 约束；旧图源码与断言映射见r101归档。
use super::super::run_authority::RuntimeJournalEvent;
use super::super::types::{RuntimeEventKind, TaskRunStatus};
use super::authority::{SqliteRunAuthority, TaskRuntimeCommand};
use super::{ensure_task_runtime_schema, validate_task_runtime_schema};
use anyhow::Result;
use echo_agent::sqlite::{CODEC_JSON, DatabaseKind, SqliteDatabase, encode_sequence};
use std::sync::Arc;

pub(super) const SCOPE: &str = "workspace-1";
pub(super) fn event_time() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(1_763_000_000, 0).unwrap_or_else(chrono::Utc::now)
}
pub(super) fn database() -> Result<SqliteDatabase> {
    Ok(SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "task-runtime-tests",
        Some(SCOPE),
    )?)
}
pub(super) fn run_created(run_id: &str) -> RuntimeJournalEvent {
    RuntimeJournalEvent::new(
        run_id,
        None,
        RuntimeEventKind::RunCreated,
        serde_json::json!({
            "goal":"ship the vertical slice","goal_revision":1,"goal_sha256":super::super::types::task_goal_sha256("ship the vertical slice"),"domain_profile":"general",
            "workspace_id":SCOPE,"conversation_id":format!("conversation-{run_id}"),"root_message_id":"message-1",
            "route":"chat","attended_mode":"attended","attachments":[],"created_at":event_time(),
            "execution_profile":{"provenance":"interactive","subagent_depth_limit":1},"domain_binding":null,"project_binding":null
        }),
        event_time(),
    )
}
pub(super) fn note(run_id: &str, text: &str) -> RuntimeJournalEvent {
    RuntimeJournalEvent::new(
        run_id,
        None,
        RuntimeEventKind::Note,
        serde_json::json!({"kind":"progress","message":text}),
        event_time(),
    )
}
pub(super) fn command(
    operation: &str,
    events: Vec<RuntimeJournalEvent>,
) -> Result<TaskRuntimeCommand> {
    Ok(TaskRuntimeCommand::new(operation, "test", events)?)
}
pub(super) fn authority(
    database: &SqliteDatabase,
    run_id: &str,
) -> Result<Arc<SqliteRunAuthority>> {
    Ok(SqliteRunAuthority::open(database.clone(), SCOPE, run_id)?)
}
fn error(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Other(error.to_string())
}

#[test]
fn schema_creation_is_idempotent_and_matches_the_designed_tables() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    ensure_task_runtime_schema(&database)?;
    database.read_blocking(None,|connection|{
        validate_task_runtime_schema(connection).map_err(error)?;
        let graph:i64=connection.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')",[],|row|row.get(0)).map_err(error)?;
        assert_eq!(graph,0);
        for table in ["echo_agent_task_run","echo_agent_task_record","echo_agent_work_todo","echo_agent_task_operation_receipt"] {
            let columns=connection.prepare(&format!("PRAGMA table_info({table})")).map_err(error)?
                .query_map([],|row|row.get::<_,String>(1)).map_err(error)?.collect::<std::result::Result<Vec<_>,_>>().map_err(error)?;
            assert!(!columns.iter().any(|column|["task_id","subagent_run_id","plan_revision","claim_id"].contains(&column.as_str())));
        }
        let todo_columns=connection.prepare("PRAGMA table_info(echo_agent_work_todo)").map_err(error)?
            .query_map([],|row|row.get::<_,String>(1)).map_err(error)?
            .collect::<std::result::Result<Vec<_>,_>>().map_err(error)?;
        assert_eq!(
            todo_columns,
            vec![
                "conversation_id",
                "todo_id",
                "status",
                "revision",
                "payload_content_id",
                "updated_at",
            ]
        );
        let todo_fk: String = connection.query_row(
            "SELECT \"table\" FROM pragma_foreign_key_list('echo_agent_work_todo') WHERE \"from\"='payload_content_id'",
            [], |row| row.get(0),
        ).map_err(error)?;
        assert_eq!(todo_fk, "echo_agent_content_blob");
        let broken:i64=connection.query_row("SELECT count(*) FROM pragma_foreign_key_check",[],|row|row.get(0)).map_err(error)?;
        assert_eq!(broken,0);
        Ok(())
    })?;
    Ok(())
}

#[test]
fn session_todo_key_is_conversation_scoped_and_uses_the_original_content_pool() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    database.transaction_blocking(None, |connection| {
        let first = echo_agent::sqlite::put_json(connection, CODEC_JSON, &serde_json::json!({"text":"first"}))
            .map_err(error)?;
        let second = echo_agent::sqlite::put_json(connection, CODEC_JSON, &serde_json::json!({"text":"second"}))
            .map_err(error)?;
        let row = |conversation: &str, todo: &str, status: &str, revision: Vec<u8>, content: &str| {
            connection.execute(
                "INSERT INTO echo_agent_work_todo(conversation_id,todo_id,status,revision,payload_content_id,updated_at) VALUES(?1,?2,?3,?4,?5,'2026-11-17T00:00:00Z')",
                echo_agent::sqlite::rusqlite::params![conversation,todo,status,revision,content],
            ).map_err(error)
        };
        row("conversation-a", "one", "pending", encode_sequence(1).to_vec(), &first)?;
        // The same todo id in another conversation belongs to an independent list.
        row("conversation-b", "one", "completed", encode_sequence(4).to_vec(), &second)?;
        assert!(row(
            "conversation-a",
            "one",
            "completed",
            encode_sequence(2).to_vec(),
            &second,
        )
        .is_err());
        assert!(row(
            "conversation-a",
            "two",
            "unknown",
            encode_sequence(1).to_vec(),
            &first,
        )
        .is_err());
        assert!(row(
            "conversation-a",
            "two",
            "pending",
            vec![0, 1],
            &first,
        )
        .is_err());
        assert!(row(
            "conversation-a",
            "two",
            "pending",
            encode_sequence(1).to_vec(),
            "missing-content",
        )
        .is_err());
        Ok(())
    })?;
    Ok(())
}

#[test]
fn old_graph_partial_or_wrong_shape_is_rejected_without_rewriting_original() -> Result<()> {
    for ddl in [
        "CREATE TABLE echo_agent_plan_task(task_id TEXT)",
        "CREATE TABLE echo_agent_task_run(run_id TEXT PRIMARY KEY)",
        "CREATE TABLE echo_agent_task_record(run_id TEXT,task_id TEXT)",
    ] {
        let database = database()?;
        database.transaction_blocking(None, |connection| {
            connection.execute_batch(ddl).map_err(error)
        })?;
        let before=database.read_blocking(None,|connection|{
            connection.prepare("SELECT name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY name").map_err(error)?
                .query_map([],|row|Ok((row.get::<_,String>(0)?,row.get::<_,Option<String>>(1)?))).map_err(error)?
                .collect::<std::result::Result<Vec<_>,_>>().map_err(error)
        })?;
        assert!(ensure_task_runtime_schema(&database).is_err());
        let after=database.read_blocking(None,|connection|{
            connection.prepare("SELECT name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY name").map_err(error)?
                .query_map([],|row|Ok((row.get::<_,String>(0)?,row.get::<_,Option<String>>(1)?))).map_err(error)?
                .collect::<std::result::Result<Vec<_>,_>>().map_err(error)
        })?;
        assert_eq!(before, after);
    }
    Ok(())
}

#[test]
fn save_reopen_recovers_the_same_current_state_without_replay() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let original = authority(&database, "run")?;
    original.apply(command("create", vec![run_created("run")])?)?;
    original.apply(command("progress", vec![note("run", "original progress")])?)?;
    let before = serde_json::to_value(original.run_state()?)?;
    database.transaction_blocking(None, |connection| {
        connection
            .execute(
                "DELETE FROM echo_agent_task_record WHERE record_kind='event'",
                [],
            )
            .map(|_| ())
            .map_err(error)
    })?;
    drop(original);
    let reopened = authority(&database, "run")?;
    assert_eq!(serde_json::to_value(reopened.run_state()?)?, before);
    assert_eq!(reopened.revision(), 2);
    assert_eq!(reopened.head_sequence(), 2);
    Ok(())
}

#[test]
fn plain_continuation_config_restores_without_an_operation_receipt() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let run = authority(&database, "run")?;
    run.apply(command("create", vec![run_created("run")])?)?;
    let event = RuntimeJournalEvent::new(
        "run",
        None,
        RuntimeEventKind::RunContinuationConfigured,
        serde_json::json!({"enabled": true, "token_budget": 1200}),
        event_time(),
    );
    let receipt = run.apply(TaskRuntimeCommand::new(
        "config",
        "append_events",
        vec![event],
    )?)?;
    assert_eq!(receipt.resulting_revision, 2);
    database.read_blocking(None, |connection| {
        super::store::validate_restore_run(
            connection, database.database_id(), database.product_data_generation(), "run",
        ).map_err(error)?;
        let ids = connection
            .query_row(
                "SELECT group_concat(operation_id) FROM echo_agent_task_operation_receipt WHERE run_id = 'run'",
                [],
                |row| row.get::<_, String>(0),
            )
            .map_err(error)?;
        assert_eq!(ids, "create");
        Ok(())
    })?;
    let restored = authority(&database, "run")?.run_state()?.unwrap();
    assert_eq!(restored.continuation.unwrap().token_budget, Some(1200));
    Ok(())
}

#[test]
fn same_operation_returns_its_receipt_and_a_different_digest_conflicts() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let authority = authority(&database, "run")?;
    let original = authority.apply(command("create", vec![run_created("run")])?)?;
    let replayed = authority.apply(command("create", vec![run_created("run")])?)?;
    assert!(replayed.replayed);
    assert_eq!(replayed.result_content_id, original.result_content_id);
    assert_eq!(replayed.applied_sequences, original.applied_sequences);
    assert!(replayed.applied_events.is_empty());
    assert_eq!(authority.revision(), 1);
    assert!(
        authority
            .apply(command("create", vec![note("run", "different")])?)
            .is_err()
    );
    Ok(())
}

#[test]
fn stale_revision_write_is_rejected() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let first = authority(&database, "run")?;
    first.apply(command("create", vec![run_created("run")])?)?;
    let stale = authority(&database, "run")?;
    first.apply(command("progress", vec![note("run", "committed")])?)?;
    assert!(
        stale
            .apply(command("stale", vec![note("run", "stale")])?)
            .is_err()
    );
    assert_eq!(authority(&database, "run")?.revision(), 2);
    Ok(())
}

#[test]
fn deleted_runs_do_not_resurrect_and_keep_original_evidence() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let original = authority(&database, "run")?;
    original.apply(command("create", vec![run_created("run")])?)?;
    original.delete("delete", event_time())?;
    assert!(original.is_deleted());
    assert!(
        original
            .apply(command("late", vec![note("run", "late")])?)
            .is_err()
    );
    let reopened = authority(&database, "run")?;
    assert!(reopened.is_deleted());
    assert_eq!(reopened.revision(), 2);
    assert_eq!(reopened.head_sequence(), 1);
    database.read_blocking(None, |connection| {
        let events: i64 = connection
            .query_row(
                "SELECT count(*) FROM echo_agent_task_record WHERE record_kind='event'",
                [],
                |row| row.get(0),
            )
            .map_err(error)?;
        assert_eq!(events, 1);
        Ok(())
    })?;
    Ok(())
}

#[test]
fn original_domain_rules_still_reject_foreign_run_identity() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let original = authority(&database, "run")?;
    assert!(
        original
            .apply(command("foreign", vec![run_created("other")])?)
            .is_err()
    );
    assert!(original.run_state()?.is_none());
    original.apply(command("create", vec![run_created("run")])?)?;
    assert_eq!(
        original.run_state()?.map(|state| state.run.status),
        Some(TaskRunStatus::Pending)
    );
    Ok(())
}

#[test]
fn replay_rejects_original_receipt_with_rebound_operation_identity() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let original = authority(&database, "run")?;
    original.apply(command("create", vec![run_created("run")])?)?;
    database.transaction_blocking(None,|connection|{
        let body=echo_agent::sqlite::put_json(connection,CODEC_JSON,&serde_json::json!({"run_id":"another-run","operation_id":"create","operation_kind":"test","resulting_revision":1,"head_sequence":1,"applied_sequences":[1]}))?;
        connection.execute("UPDATE echo_agent_task_operation_receipt SET result_content_id=?1 WHERE run_id='run' AND operation_id='create'",[body]).map_err(error)?;Ok(())
    })?;
    assert!(
        original
            .apply(command("create", vec![run_created("run")])?)
            .is_err()
    );
    Ok(())
}

#[test]
fn canonical_foreign_current_payloads_and_authority_head_are_rejected() -> Result<()> {
    for corruption in ["run", "authority", "residual", "goal", "sha"] {
        let database = database()?;
        ensure_task_runtime_schema(&database)?;
        for run in ["one", "two"] {
            authority(&database, run)?.apply(command(run, vec![run_created(run)])?)?;
        }
        database.transaction_blocking(None,|connection|{
            match corruption {
                "run"=>{connection.execute("UPDATE echo_agent_task_run SET payload_content_id=(SELECT payload_content_id FROM echo_agent_task_run WHERE run_id='two') WHERE run_id='one'",[]).map_err(error)?;},
                "authority"=>{connection.execute("UPDATE echo_agent_task_record SET position=?1 WHERE run_id='one' AND record_kind='authority'",[encode_sequence(9).to_vec()]).map_err(error)?;},
                "residual"=>{connection.execute("UPDATE echo_agent_task_record SET payload_content_id=(SELECT payload_content_id FROM echo_agent_task_record WHERE run_id='two' AND record_kind='fold_residual') WHERE run_id='one' AND record_kind='fold_residual'",[]).map_err(error)?;},
                "goal"=>{let other=echo_agent::sqlite::put_text(connection,"foreign Goal")?;connection.execute("UPDATE echo_agent_task_run SET goal_content_id=?1 WHERE run_id='one'",[other]).map_err(error)?;},
                "sha"=>{connection.execute("UPDATE echo_agent_content_blob SET sha256=zeroblob(32) WHERE content_id=(SELECT payload_content_id FROM echo_agent_task_run WHERE run_id='one')",[]).map_err(error)?;},
                _=>{},
            }
            Ok(())
        })?;
        assert!(
            authority(&database, "one").is_err(),
            "{corruption} current damage must not be repaired from history"
        );
    }
    Ok(())
}

#[test]
fn commit_failure_preserves_rows_receipts_and_full_content_transaction() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let original = authority(&database, "run")?;
    database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TABLE echo_agent_commit_probe(id TEXT REFERENCES echo_agent_task_run(run_id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER refuse_actual_commit AFTER INSERT ON echo_agent_task_run BEGIN INSERT INTO echo_agent_commit_probe VALUES('missing-original-owner'); END;").map_err(error))?;
    let before: i64 = database.read_blocking(None, |connection| {
        connection
            .query_row("SELECT count(*) FROM echo_agent_content_blob", [], |row| {
                row.get(0)
            })
            .map_err(error)
    })?;
    assert!(
        original
            .apply(command("create", vec![run_created("run")])?)
            .is_err()
    );
    assert_eq!(original.revision(), 0);
    assert!(original.run_state()?.is_none());
    database.read_blocking(None,|connection|{
        let (runs,receipts,content):(i64,i64,i64)=connection.query_row("SELECT (SELECT count(*) FROM echo_agent_task_run),(SELECT count(*) FROM echo_agent_task_operation_receipt),(SELECT count(*) FROM echo_agent_content_blob)",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).map_err(error)?;
        assert_eq!((runs,receipts,content),(0,0,before));Ok(())
    })?;
    Ok(())
}

#[test]
fn cancelled_and_terminal_run_statuses_reject_late_or_stale_transitions() -> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let original = authority(&database, "run")?;
    original.apply(command("create", vec![run_created("run")])?)?;
    let change = |from: &str, to: &str| {
        super::super::run_authority::RuntimeJournalEvent::new(
            "run",
            None,
            RuntimeEventKind::RunStatusChanged,
            serde_json::json!({"from":from,"to":to}),
            event_time(),
        )
    };
    assert!(
        original
            .apply(command("illegal", vec![change("pending", "completed")])?)
            .is_err()
    );
    original.apply(command("cancel", vec![change("pending", "cancelled")])?)?;
    assert_eq!(
        original.run_state()?.map(|state| state.run.status),
        Some(TaskRunStatus::Cancelled)
    );
    assert!(
        original
            .apply(command("late", vec![change("cancelled", "running")])?)
            .is_err()
    );
    assert!(
        original
            .apply(command("stale-source", vec![change("pending", "running")])?)
            .is_err()
    );
    let reopened = authority(&database, "run")?;
    assert_eq!(
        reopened.run_state()?.map(|state| state.run.status),
        Some(TaskRunStatus::Cancelled)
    );
    Ok(())
}

#[test]
fn graph_current_record_and_missing_component_are_rejected_without_automatic_recreation()
-> Result<()> {
    let database = database()?;
    ensure_task_runtime_schema(&database)?;
    let original = authority(&database, "run")?;
    original.apply(command("create", vec![run_created("run")])?)?;
    database.transaction_blocking(None,|connection|{
        let body=echo_agent::sqlite::put_json(connection,CODEC_JSON,&serde_json::json!({"retired":"graph current"}))?;
        connection.execute("INSERT INTO echo_agent_task_record(run_id,record_kind,record_id,status,position,payload_content_id) VALUES('run','plan_head','retired',NULL,?1,?2)",echo_agent::sqlite::rusqlite::params![encode_sequence(1).to_vec(),body]).map_err(error)?;Ok(())
    })?;
    assert!(ensure_task_runtime_schema(&database).is_err());
    assert!(authority(&database, "run").is_err());
    let (present,kinds):(bool,i64)=database.read_blocking(None,|connection|connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='echo_agent_plan_task'),(SELECT count(*) FROM echo_agent_task_record WHERE record_kind='plan_head')",[],|row|Ok((row.get(0)?,row.get(1)?))).map_err(error))?;
    assert!(!present);
    assert_eq!(kinds, 1);
    let fresh = super::tests::database()?;
    fresh.transaction_blocking(None, |connection| {
        connection
            .execute_batch("CREATE TABLE echo_agent_chat_control(original_current TEXT);")
            .map_err(error)
    })?;
    assert!(ensure_task_runtime_schema(&fresh).is_err());
    let created: bool = fresh.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='echo_agent_task_run')",
                [],
                |row| row.get(0),
            )
            .map_err(error)
    })?;
    assert!(!created);
    Ok(())
}
