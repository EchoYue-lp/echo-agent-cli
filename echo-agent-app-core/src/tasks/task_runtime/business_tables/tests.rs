//! 无图存储仍执行原 current/CAS/receipt/source 约束；旧图源码与断言映射见r101归档。
use super::super::types::{RuntimeEventKind, TaskRunStatus};
use super::authority::{SqliteRunAuthority, TaskRuntimeCommand};
use super::records::RuntimeJournalEvent;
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
        for table in ["echo_product_task_run","echo_product_task_record","echo_product_task_todo","echo_product_task_operation_receipt"] {
            let columns=connection.prepare(&format!("PRAGMA table_info({table})")).map_err(error)?
                .query_map([],|row|row.get::<_,String>(1)).map_err(error)?.collect::<std::result::Result<Vec<_>,_>>().map_err(error)?;
            assert!(!columns.iter().any(|column|["task_id","subagent_run_id","plan_revision","claim_id"].contains(&column.as_str())));
        }
        let todo_columns=connection.prepare("PRAGMA table_info(echo_product_task_todo)").map_err(error)?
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
            "SELECT \"table\" FROM pragma_foreign_key_list('echo_product_task_todo') WHERE \"from\"='payload_content_id'",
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
                "INSERT INTO echo_product_task_todo(conversation_id,todo_id,status,revision,payload_content_id,updated_at) VALUES(?1,?2,?3,?4,?5,'2026-11-17T00:00:00Z')",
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
        "CREATE TABLE echo_product_task_run(run_id TEXT PRIMARY KEY)",
        "CREATE TABLE echo_product_task_record(run_id TEXT,task_id TEXT)",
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
                "DELETE FROM echo_product_task_record WHERE record_kind='event'",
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
                "SELECT group_concat(operation_id) FROM echo_product_task_operation_receipt WHERE run_id = 'run'",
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
                "SELECT count(*) FROM echo_product_task_record WHERE record_kind='event'",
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
        connection.execute("UPDATE echo_product_task_operation_receipt SET result_content_id=?1 WHERE run_id='run' AND operation_id='create'",[body]).map_err(error)?;Ok(())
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
                "run"=>{connection.execute("UPDATE echo_product_task_run SET payload_content_id=(SELECT payload_content_id FROM echo_product_task_run WHERE run_id='two') WHERE run_id='one'",[]).map_err(error)?;},
                "authority"=>{connection.execute("UPDATE echo_product_task_record SET position=?1 WHERE run_id='one' AND record_kind='authority'",[encode_sequence(9).to_vec()]).map_err(error)?;},
                "residual"=>{connection.execute("UPDATE echo_product_task_record SET payload_content_id=(SELECT payload_content_id FROM echo_product_task_record WHERE run_id='two' AND record_kind='fold_residual') WHERE run_id='one' AND record_kind='fold_residual'",[]).map_err(error)?;},
                "goal"=>{let other=echo_agent::sqlite::put_text(connection,"foreign Goal")?;connection.execute("UPDATE echo_product_task_goal SET goal_content_id=?1 WHERE run_id='one'",[other]).map_err(error)?;},
                "sha"=>{connection.execute("UPDATE echo_agent_content_blob SET sha256=zeroblob(32) WHERE content_id=(SELECT payload_content_id FROM echo_product_task_run WHERE run_id='one')",[]).map_err(error)?;},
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
    database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TABLE echo_agent_commit_probe(id TEXT REFERENCES echo_product_task_run(run_id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER refuse_actual_commit AFTER INSERT ON echo_product_task_run BEGIN INSERT INTO echo_agent_commit_probe VALUES('missing-original-owner'); END;").map_err(error))?;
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
        let (runs,receipts,content):(i64,i64,i64)=connection.query_row("SELECT (SELECT count(*) FROM echo_product_task_run),(SELECT count(*) FROM echo_product_task_operation_receipt),(SELECT count(*) FROM echo_agent_content_blob)",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).map_err(error)?;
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
        super::records::RuntimeJournalEvent::new(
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
        connection.execute("INSERT INTO echo_product_task_record(run_id,record_kind,record_id,status,position,payload_content_id) VALUES('run','plan_head','retired',NULL,?1,?2)",echo_agent::sqlite::rusqlite::params![encode_sequence(1).to_vec(),body]).map_err(error)?;Ok(())
    })?;
    assert!(ensure_task_runtime_schema(&database).is_err());
    assert!(authority(&database, "run").is_err());
    let (present,kinds):(bool,i64)=database.read_blocking(None,|connection|connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='echo_agent_plan_task'),(SELECT count(*) FROM echo_product_task_record WHERE record_kind='plan_head')",[],|row|Ok((row.get(0)?,row.get(1)?))).map_err(error))?;
    assert!(!present);
    assert_eq!(kinds, 1);
    let fresh = super::tests::database()?;
    fresh.transaction_blocking(None, |connection| {
        connection
            .execute_batch("CREATE TABLE echo_product_chat_control(original_current TEXT);")
            .map_err(error)
    })?;
    assert!(ensure_task_runtime_schema(&fresh).is_err());
    let created: bool = fresh.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='echo_product_task_run')",
                [],
                |row| row.get(0),
            )
            .map_err(error)
    })?;
    assert!(!created);
    Ok(())
}

fn conversation_run(
    store: &super::super::TaskRuntimeStore,
    id: &str,
    conversation: &str,
    goal: &str,
) -> Result<()> {
    use super::super::{AttendedMode, DomainProfile, TaskRunExecutionProfile};

    store.create_run_with_profile(
        id,
        &store.active_workspace_id(),
        conversation,
        "message",
        DomainProfile::General,
        goal,
        "chat",
        AttendedMode::Attended,
        TaskRunExecutionProfile::conversation_turn(),
    )?;
    Ok(())
}

#[test]
fn conversation_query_skips_10k_unrelated_runs_and_deletes_all_matches() -> Result<()> {
    check_unrelated_conversation_runs(10_000)
}

#[test]
fn conversation_query_skips_1k_and_100k_unrelated_runs_and_deletes_all_matches() -> Result<()> {
    check_unrelated_conversation_runs(1_000)?;
    check_unrelated_conversation_runs(100_000)
}

fn check_unrelated_conversation_runs(unrelated: usize) -> Result<()> {
    use super::super::TaskRuntimeStore;
    use echo_agent::sqlite::rusqlite::params;

    let db = database()?;
    let store = TaskRuntimeStore::open_for_workspace_sqlite(db.clone(), SCOPE)?;
    let foreign = TaskRuntimeStore::open_for_workspace_sqlite(db.clone(), "other")?;
    let key = "chat:'_%:exact";
    conversation_run(&foreign, "foreign", key, "keep")?;
    conversation_run(&store, "template", "elsewhere", "keep")?;
    // 使用持久化后的 updated_at，创建回执的时间可能早于 RunCreated。
    let mut template = store
        .get_run("template")?
        .ok_or_else(|| anyhow::anyhow!("missing template"))?;
    // 独立归属记录与头列一致。随后只错绑一条无关的 Run 正文，旧全量读取必须撞到它。
    db.transaction_blocking(None, |connection| {
        let mut insert = connection
            .prepare(
                "INSERT INTO echo_product_task_run
                 (run_id,workspace_id,conversation_id,status,visible_in_task_ui,revision,
                  payload_content_id,created_at,updated_at)
                 SELECT ?1,workspace_id,?2,status,visible_in_task_ui,revision,
                        ?3,created_at,updated_at
                 FROM echo_product_task_run WHERE run_id='template'",
            )
            .map_err(error)?;
        let mut insert_goal = connection.prepare(
            "INSERT INTO echo_product_task_goal SELECT ?1,goal_content_id,goal_revision FROM echo_product_task_goal WHERE run_id='template'"
        ).map_err(error)?;
        for index in 0..unrelated {
            template.run_id = format!("unrelated-{index}");
            template.conversation_id = format!("elsewhere-{index}");
            let content = echo_agent::sqlite::put_json(connection, CODEC_JSON, &template)?;
            assert_eq!(
                insert
                    .execute(params![template.run_id, template.conversation_id, content])
                    .map_err(error)?,
                1
            );
            assert_eq!(insert_goal.execute([&template.run_id]).map_err(error)?, 1);
            let owner = super::state::TaskRuntimeAuthorityRecord {
                run_id: template.run_id.clone(),
                conversation_id: template.conversation_id.clone(),
                scope_id: SCOPE.to_owned(),
                revision: 1,
                head_sequence: 1,
            };
            let reference = echo_agent::sqlite::put_json(connection, CODEC_JSON, &owner)?;
            connection.execute(
                "INSERT INTO echo_product_task_record(run_id,record_kind,record_id,position,payload_content_id)
                 VALUES(?1,'authority','current',?2,?3)",
                params![template.run_id, encode_sequence(1).to_vec(), reference],
            ).map_err(error)?;
        }
        Ok(())
    })?;
    assert_eq!(
        store.list_runs_in(&[TaskRunStatus::Pending])?.len(),
        unrelated.saturating_add(1)
    );
    db.transaction_blocking(None, |connection| {
        let damaged = connection
            .execute(
                "UPDATE echo_product_task_run SET payload_content_id=(
                SELECT payload_content_id FROM echo_product_task_run WHERE run_id='template'
             ) WHERE run_id=?1",
                [format!("unrelated-{}", unrelated.saturating_sub(1))],
            )
            .map_err(error)?;
        assert_eq!(damaged, 1);
        Ok(())
    })?;
    assert!(store.list_runs_in(&[TaskRunStatus::Pending]).is_err());
    assert!(store.list_runs_for_conversation(key)?.is_empty());
    let ids = ["local-a", "local-b", "local-c", "local-d", "local-e"];
    assert!(store.occurrence_candidates(key)?.is_empty());
    for (index, id) in ids.iter().enumerate() {
        conversation_run(&store, id, key, "shared goal")?;
        assert_eq!(
            store.occurrence_candidates(key)?.len(),
            index.saturating_add(1).min(2)
        );
    }
    let runs = store.list_runs_for_conversation(key)?;
    let mut found: Vec<_> = runs.iter().map(|run| run.run_id.as_str()).collect();
    found.sort_unstable();
    assert_eq!(found, ids);
    assert!(runs.iter().all(|run| run.workspace_id == SCOPE
        && run.conversation_id == key
        && run.goal == "shared goal"));
    assert!(runs.windows(2).all(|pair| matches!(pair, [a, b]
        if (a.created_at, &a.run_id) > (b.created_at, &b.run_id))));
    assert_eq!(store.occurrence_candidates(key)?.len(), 2);
    store.remove_conversation(key)?;
    assert!(store.list_runs_for_conversation(key)?.is_empty());
    assert!(store.occurrence_candidates(key)?.is_empty());
    for id in ids {
        assert!(store.get_run(id)?.is_none());
    }
    assert!(store.get_run("template")?.is_some());
    assert!(foreign.get_run("foreign")?.is_some());
    let count: i64 = db.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT COUNT(*) FROM echo_product_task_record WHERE record_kind='deletion'",
                [],
                |row| row.get(0),
            )
            .map_err(error)
    })?;
    assert_eq!(count, 5);
    Ok(())
}

#[test]
fn deletion_rejects_displaced_conversation_before_any_run_is_removed() -> Result<()> {
    use super::super::TaskRuntimeStore;
    use echo_agent::sqlite::rusqlite::params;

    let db = database()?;
    let store = TaskRuntimeStore::open_for_workspace_sqlite(db.clone(), SCOPE)?;
    conversation_run(&store, "a-visible", "original", "first")?;
    conversation_run(&store, "b-displaced", "original", "second")?;
    conversation_run(&store, "c-unrelated", "other", "keep")?;
    let change_header = |from: &str, to: &str| -> Result<()> {
        db.transaction_blocking(None, |connection| {
            let changed = connection
                .execute(
                    "UPDATE echo_product_task_run SET conversation_id=?1
                 WHERE run_id='b-displaced' AND conversation_id=?2",
                    params![to, from],
                )
                .map_err(error)?;
            assert_eq!(changed, 1);
            Ok(())
        })?;
        Ok(())
    };
    assert_eq!(store.runs_for_conversation_deletion("original")?.len(), 2);
    change_header("original", "other")?;
    // 仅变更索引列。不改原正文、摘要、修订或独立的 authority/current。
    db.read_blocking(None, |connection| {
        validate_task_runtime_schema(connection).map_err(error)?;
        let broken: i64 = connection
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| row.get(0))
            .map_err(error)?;
        assert_eq!(broken, 0);
        let indexed: i64 = connection
            .query_row(
                "SELECT count(*) FROM echo_product_task_run WHERE workspace_id=?1 AND conversation_id='original'",
                [SCOPE], |row| row.get(0),
            )
            .map_err(error)?;
        assert_eq!(indexed, 1);
        Ok(())
    })?;
    // 同一个 SQLite owner 上重建 TaskRuntimeStore，排除命中旧 Run 缓存。
    drop(store);
    let store = TaskRuntimeStore::open_for_workspace_sqlite(db.clone(), SCOPE)?;
    assert!(store.get_run("b-displaced").is_err());
    for id in ["original", "other"] {
        assert!(store.runs_for_conversation_deletion(id).is_err());
        assert!(store.remove_conversation(id).is_err());
    }
    db.read_blocking(None, |connection| {
        let changes: i64 = connection
            .query_row(
                "SELECT (SELECT count(*) FROM echo_product_task_record WHERE record_kind='deletion')
                  + (SELECT count(*) FROM echo_product_task_run WHERE revision<>?1)",
                [encode_sequence(1).to_vec()],
                |row| row.get(0),
            )
            .map_err(error)?;
        assert_eq!(changes, 0);
        Ok(())
    })?;
    change_header("other", "original")?;
    store.remove_conversation("original")?;
    assert!(store.get_run("a-visible")?.is_none());
    assert!(store.get_run("b-displaced")?.is_none());
    assert!(store.get_run("c-unrelated")?.is_some());
    Ok(())
}

#[test]
fn deletion_requires_a_verified_owner_without_expanding_conversation_queries() -> Result<()> {
    use super::super::TaskRuntimeStore;

    for sql in [
        "DELETE FROM echo_product_task_record
         WHERE run_id='elsewhere' AND record_kind='authority' AND record_id='current'",
        "UPDATE echo_agent_content_blob SET sha256=zeroblob(32) WHERE content_id=(
             SELECT payload_content_id FROM echo_product_task_record
             WHERE run_id='elsewhere' AND record_kind='authority' AND record_id='current')",
    ] {
        let db = database()?;
        let store = TaskRuntimeStore::open_for_workspace_sqlite(db.clone(), SCOPE)?;
        conversation_run(&store, "visible", "original", "first")?;
        conversation_run(&store, "elsewhere", "other", "second")?;
        db.transaction_blocking(None, |connection| {
            assert_eq!(connection.execute(sql, []).map_err(error)?, 1);
            Ok(())
        })?;
        // 常规读取仍只处理命中行。无法证明完整归属时不能据此删除。
        assert_eq!(store.list_runs_for_conversation("original")?.len(), 1);
        assert_eq!(store.occurrence_candidates("original")?.len(), 1);
        assert!(store.remove_conversation("original").is_err());
        assert!(store.get_run("visible")?.is_some());
    }
    Ok(())
}

#[test]
fn occurrence_lookup_caps_at_two_and_keeps_unavailable_distinct() -> Result<()> {
    use super::super::TaskRuntimeStore;
    use crate::scheduler::{cron_conversation_id, management::occurrence_run_view};
    use echo_agent::scheduler::{SchedulerOccurrenceRef, SchedulerTrigger};

    let db = database()?;
    let store = TaskRuntimeStore::open_for_workspace_sqlite(db.clone(), SCOPE)?;
    let occurrence = SchedulerOccurrenceRef {
        task_id: "task:a".into(),
        definition_id: "original".into(),
        occurrence_id: "manual:42".into(),
        scheduled_at: event_time(),
        trigger: SchedulerTrigger::Manual,
    };
    let key = cron_conversation_id(&occurrence.task_id, &occurrence.occurrence_id);
    let lookup = || occurrence_run_view(Some(&store), &occurrence);
    assert_eq!(
        occurrence_run_view(None, &occurrence)["lookup"],
        "store_unavailable"
    );
    assert_eq!(lookup()["lookup"], "not_created");
    conversation_run(&store, "removed", &key, "removed")?;
    store.remove_conversation(&key)?;
    assert_eq!(lookup()["lookup"], "not_created");
    conversation_run(&store, "one", &key, "first")?;
    let unique = lookup();
    assert_eq!(unique["lookup"], "found");
    assert_eq!(unique["run"]["run_id"], "one");
    conversation_run(&store, "two", &key, "second")?;
    assert_eq!(lookup()["lookup"], "ambiguous");
    conversation_run(&store, "three", &key, "third")?;
    let all = store.list_runs_for_conversation(&key)?;
    let [first, second, third] = all.as_slice() else {
        anyhow::bail!("expected three live runs");
    };
    let damage = |id: &str| -> Result<()> {
        db.transaction_blocking(None, |connection| {
            let changed = connection.execute(
                "UPDATE echo_agent_content_blob SET sha256=zeroblob(32)
                 WHERE content_id=(SELECT payload_content_id FROM echo_product_task_run WHERE run_id=?1)",
                [id],
            ).map_err(error)?;
            assert_eq!(changed, 1);
            Ok(())
        })?;
        Ok(())
    };
    // 第三条损坏不应进入定位读，但删除必须发现它并在写任何墓碑前失败。
    damage(&third.run_id)?;
    let bounded = store.occurrence_candidates(&key)?;
    assert_eq!(
        bounded.iter().map(|run| &run.run_id).collect::<Vec<_>>(),
        [&first.run_id, &second.run_id]
    );
    assert_eq!(lookup()["lookup"], "ambiguous");
    assert!(store.list_runs_for_conversation(&key).is_err());
    assert!(store.remove_conversation(&key).is_err());
    assert_eq!(store.occurrence_candidates(&key)?.len(), 2);
    damage(&second.run_id)?;
    assert!(store.occurrence_candidates(&key).is_err());
    let unavailable = lookup();
    assert_eq!(unavailable["lookup"], "unavailable");
    assert!(unavailable["run"].is_null());
    assert!(unavailable["error"].is_string());
    Ok(())
}

#[test]
fn conversation_query_checks_goal_identity_digest_and_hash_windows() -> Result<()> {
    use super::super::TaskRuntimeStore;

    for (goal, corrupt) in [
        ("original".to_owned(),
         "UPDATE echo_agent_content_blob SET sha256=zeroblob(32)
          WHERE content_id=(SELECT goal_content_id FROM echo_product_task_goal WHERE run_id='target')"),
        ("original".to_owned(),
         "UPDATE echo_product_task_goal SET goal_content_id=(
              SELECT goal_content_id FROM echo_product_task_goal WHERE run_id='other'
          ) WHERE run_id='target'"),
        ("original".to_owned(),
         "UPDATE echo_product_task_run SET payload_content_id=(
              SELECT payload_content_id FROM echo_product_task_run WHERE run_id='other'
          ) WHERE run_id='target'"),
        ("original".to_owned(),
         "INSERT INTO echo_agent_content_hash_window(content_id,window_index,byte_length,sha256)
          SELECT payload_content_id,0,1,zeroblob(32) FROM echo_product_task_run WHERE run_id='target'"),
        ("x".repeat(70_000),
         "DELETE FROM echo_agent_content_hash_window WHERE window_index=0
          AND content_id=(SELECT goal_content_id FROM echo_product_task_goal WHERE run_id='target')"),
    ] {
        // 长目标的派生文件也随本用例的隔离目录一起释放。
        let dir = tempfile::tempdir()?;
        let db = SqliteDatabase::open_workspace_core(dir.path().join("state.sqlite"), "conversation-query", SCOPE)?;
        let store = TaskRuntimeStore::open_for_workspace_sqlite(db.clone(), SCOPE)?;
        conversation_run(&store, "target", "wanted", &goal)?;
        conversation_run(&store, "other", "elsewhere", "different")?;
        let before = store.list_runs_for_conversation("wanted")?;
        assert_eq!(before.first().map(|run| run.goal.as_str()), Some(goal.as_str()));
        db.transaction_blocking(None, |connection| {
            assert_eq!(connection.execute(corrupt, []).map_err(error)?, 1);
            Ok(())
        })?;
        assert!(store.list_runs_for_conversation("wanted").is_err());
        assert!(store.occurrence_candidates("wanted").is_err());
        assert_eq!(store.list_runs_for_conversation("elsewhere")?.len(), 1);
    }
    Ok(())
}

/// 计数只在这个夹具的私有 SQLite 连接内生效。分别统计 UPDATE 行数及其列集合。
fn install_run_counters(db: &SqliteDatabase) -> Result<()> {
    db.transaction_blocking(None, |c| {
        c.execute_batch(
            "CREATE TEMP TABLE run_counts(headers INTEGER, full_headers INTEGER, facts INTEGER);
             INSERT INTO run_counts VALUES(0,0,0);
             CREATE TEMP TRIGGER count_header AFTER UPDATE ON main.echo_product_task_run
             BEGIN UPDATE run_counts SET headers=headers+1; END;
             CREATE TEMP TRIGGER count_full_header
             AFTER UPDATE OF payload_content_id ON main.echo_product_task_run
             BEGIN UPDATE run_counts SET full_headers=full_headers+1; END;
             CREATE TEMP TRIGGER count_fact AFTER UPDATE ON main.echo_product_task_record
             BEGIN UPDATE run_counts SET facts=facts+1; END;",
        )
        .map_err(error)
    })?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct RunWriteCounts {
    headers: i64,
    full_headers: i64,
    facts: i64,
    blobs: i64,
    bytes: i64,
    events: i64,
    receipts: i64,
}

fn run_write_counts(db: &SqliteDatabase) -> Result<RunWriteCounts> {
    Ok(db.read_blocking(None, |c| {
        c.query_row(
            "SELECT headers,full_headers,facts,
                (SELECT count(*) FROM echo_agent_content_blob),
                (SELECT coalesce(sum(byte_length),0) FROM echo_agent_content_blob),
                (SELECT count(*) FROM echo_product_task_record WHERE record_kind='event'),
                (SELECT count(*) FROM echo_product_task_operation_receipt)
             FROM temp.run_counts",
            [],
            |row| {
                Ok(RunWriteCounts {
                    headers: row.get(0)?,
                    full_headers: row.get(1)?,
                    facts: row.get(2)?,
                    blobs: row.get(3)?,
                    bytes: row.get(4)?,
                    events: row.get(5)?,
                    receipts: row.get(6)?,
                })
            },
        )
        .map_err(error)
    })?)
}

fn usage_event(index: i64) -> RuntimeJournalEvent {
    RuntimeJournalEvent::new(
        "run",
        None,
        RuntimeEventKind::RunTurnUsageAccounted,
        serde_json::json!({
            "turn_id":"turn", "event_id":format!("usage-{index}"),
            "input_tokens":2, "output_tokens":3, "elapsed_seconds":1
        }),
        event_time(),
    )
}

fn compact_event() -> RuntimeJournalEvent {
    // 与用量共享同一个字符串，两个事实族仍须分别判重。
    RuntimeJournalEvent::new(
        "run",
        None,
        RuntimeEventKind::RunTurnCompacted,
        serde_json::json!({"turn_id":"turn","event_id":"usage-0"}),
        event_time(),
    )
}

fn start_long_run(db: &SqliteDatabase) -> Result<Arc<SqliteRunAuthority>> {
    let run = authority(db, "run")?;
    let goal = "长目标 🌱 ".repeat(1024);
    let event = |kind, payload| RuntimeJournalEvent::new("run", None, kind, payload, event_time());
    run.apply(command("setup", vec![
        event(RuntimeEventKind::RunCreated, serde_json::json!({
            "goal":goal, "goal_revision":1, "goal_sha256":super::super::types::task_goal_sha256(&goal),
            "domain_profile":"general","workspace_id":SCOPE,"conversation_id":"conversation-run",
            "root_message_id":"turn","route":"chat","attended_mode":"attended","attachments":[],
            "created_at":event_time(),"execution_profile":{"provenance":"interactive","subagent_depth_limit":1}
        })),
        event(RuntimeEventKind::RunStatusChanged, serde_json::json!({"from":"pending","to":"running"})),
        event(RuntimeEventKind::RunContinuationConfigured, serde_json::json!({"enabled":true})),
        event(RuntimeEventKind::RunTurnStarted, serde_json::json!({"turn_id":"turn","origin":"user","ordinal":1})),
        compact_event(),
    ])?)?;
    Ok(run)
}

// 用持有值的原格式封装生成独立对照，验证实际入库字节和关联的事件。
fn assert_format_11_bytes(db: &SqliteDatabase, run: &SqliteRunAuthority, count: i64) -> Result<()> {
    let state = run.current_state();
    let head = state.head_sequence;
    let original = state.fold.split_authority();
    let expected = serde_json::json!({
        "run_id":"run","scope_id":SCOPE,"head_sequence":head,"value":original.residual
    });
    let event = usage_event(count - 1)
        .project(head)
        .map_err(|_| anyhow::anyhow!("usage sequence overflow"))?;
    for (kind, key, value) in [
        ("fold_residual", "current".to_owned(), expected),
        (
            "event",
            super::state::event_record_id(head),
            serde_json::to_value(event)?,
        ),
    ] {
        let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(&value)?;
        db.read_blocking(None, |c| {
            let reference: String = c
                .query_row(
                    "SELECT payload_content_id FROM echo_product_task_record
                 WHERE run_id='run' AND record_kind=?1 AND record_id=?2",
                    echo_agent::sqlite::rusqlite::params![kind, key],
                    |r| r.get(0),
                )
                .map_err(error)?;
            let (codec, stored) = echo_agent::sqlite::get_content(c, &reference)?
                .ok_or_else(|| error("missing current content"))?;
            assert_eq!(codec, CODEC_JSON);
            assert_eq!(stored, bytes);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn long_run_single_commits_measure_writes_and_recover_earliest_facts() -> Result<()> {
    use std::time::Instant;
    for count in [10_i64, 100, 1000] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("run.sqlite");
        let db = SqliteDatabase::open_workspace_core(&path, "long-run", SCOPE)?;
        ensure_task_runtime_schema(&db)?;
        let run = start_long_run(&db)?;
        install_run_counters(&db)?;
        let before = run_write_counts(&db)?;
        let initial_revision = run.revision();
        let initial_head = run.head_sequence();
        let start = Instant::now();
        for index in 0..count {
            let response = run.apply(TaskRuntimeCommand::new(
                format!("usage-op-{index}"),
                "append_events",
                vec![usage_event(index)],
            )?)?;
            assert!(!response.replayed);
            assert_eq!(response.applied_sequences.len(), 1);
            assert_eq!(response.applied_events.len(), 1);
        }
        let apply_ns = start.elapsed().as_nanos();
        let after = run_write_counts(&db)?;
        let n = u64::try_from(count)?;
        assert_eq!(run.revision(), initial_revision + n);
        assert_eq!(run.head_sequence(), initial_head + n);
        assert_eq!(after.headers - before.headers, count);
        assert_eq!(after.full_headers - before.full_headers, 0);
        assert_eq!(after.facts - before.facts, 2 * count);
        assert_eq!(after.events - before.events, count);
        assert_eq!(after.receipts - before.receipts, count);
        assert!(after.blobs > before.blobs && after.bytes > before.bytes);
        assert_format_11_bytes(&db, &run, count)?;
        let expected = serde_json::to_value(run.run_state()?)?;
        db.transaction_blocking(None, |c| {
            let removed = c
                .execute(
                    "DELETE FROM echo_product_task_record WHERE record_kind='event'",
                    [],
                )
                .map_err(error)?;
            assert_eq!(u64::try_from(removed).map_err(error)?, initial_head + n);
            Ok(())
        })?;
        drop(run);
        drop(db);
        let reopening = Instant::now();
        let db = SqliteDatabase::open_workspace_core(&path, "long-run", SCOPE)?;
        let run = authority(&db, "run")?;
        let restored = run.run_state()?;
        let reopen_ns = reopening.elapsed().as_nanos();
        assert_eq!(serde_json::to_value(&restored)?, expected);
        assert_eq!(run.revision(), initial_revision + n);
        assert_eq!(run.head_sequence(), initial_head + n);
        let replay = run.apply(TaskRuntimeCommand::new(
            "usage-op-0",
            "append_events",
            vec![usage_event(0)],
        )?)?;
        assert!(replay.replayed && replay.applied_events.is_empty());
        assert_eq!(replay.resulting_revision, initial_revision + 1);
        assert_eq!(run.revision(), initial_revision + n);
        // 使用新操作号，让真实 reducer 而非回执短路判断最早的两条事实。
        for (id, event) in [
            ("usage-again", usage_event(0)),
            ("compact-again", compact_event()),
        ] {
            let receipt = run.apply(TaskRuntimeCommand::new(id, "append_events", vec![event])?)?;
            assert!(!receipt.replayed);
        }
        let state = run
            .run_state()?
            .ok_or_else(|| anyhow::anyhow!("missing restored Run"))?;
        assert_eq!(
            state.event_index.accounted_usage.len(),
            usize::try_from(count)?
        );
        assert!(state.event_index.accounted_usage.contains("usage-0"));
        assert_eq!(state.event_index.accounted_compactions.len(), 1);
        assert!(state.event_index.accounted_compactions.contains("usage-0"));
        let totals = state
            .continuation
            .ok_or_else(|| anyhow::anyhow!("missing continuation"))?;
        assert_eq!(
            (
                totals.tokens_used,
                totals.time_used_seconds,
                totals.compaction_count
            ),
            (5 * n, n, 1)
        );
        let active = totals
            .active_turn
            .ok_or_else(|| anyhow::anyhow!("missing active turn"))?;
        assert_eq!(
            (
                active.input_tokens,
                active.output_tokens,
                active.compaction_count
            ),
            (2 * n, 3 * n, 1)
        );
        eprintln!(
            "04a {}",
            serde_json::json!({
                "single_commits":count,"run_updates":after.headers-before.headers,
                "full_run_updates":after.full_headers-before.full_headers,
                "record_updates":after.facts-before.facts,"event_inserts":after.events-before.events,
                "receipt_inserts":after.receipts-before.receipts,
                "blob_delta":after.blobs-before.blobs,"blob_byte_delta":after.bytes-before.bytes,
                "apply_ns":apply_ns,"reopen_ns":reopen_ns
            })
        );
    }
    Ok(())
}

#[test]
fn same_value_record_skips_only_exact_match_and_changed_header_is_written() -> Result<()> {
    use super::state::TaskRecordKind;
    let db = database()?;
    ensure_task_runtime_schema(&db)?;
    let run = authority(&db, "run")?;
    run.apply(command("create", vec![run_created("run")])?)?;
    install_run_counters(&db)?;
    db.transaction_blocking(None, |c| {
        let first = echo_agent::sqlite::put_json(c,CODEC_JSON,&serde_json::json!({"n":1}))?;
        let second = echo_agent::sqlite::put_json(c,CODEC_JSON,&serde_json::json!({"n":2}))?;
        for (status,position,content,changes) in [
            (None,1,&first,1_i64), (None,1,&first,0),
            (Some(""),1,&first,1), (Some(""),2,&first,1),
            (Some(""),2,&second,1), (Some(""),2,&second,0),
            (None,2,&second,1),
        ] {
            super::store::insert_record(c,"run",TaskRecordKind::Artifact,"probe",status,position,content)
                .map_err(error)?;
            let changed:i64=c.query_row("SELECT changes()",[],|r|r.get(0)).map_err(error)?;
            assert_eq!(changed,changes);
        }
        c.execute("DELETE FROM echo_product_task_record WHERE run_id='run' AND record_id='probe' AND record_kind='artifact'",[]).map_err(error)?;
        Ok(())
    })?;
    let transition = RuntimeJournalEvent::new(
        "run",
        None,
        RuntimeEventKind::RunStatusChanged,
        serde_json::json!({"from":"pending","to":"running"}),
        event_time(),
    );
    run.apply(command("start", vec![transition])?)?;
    let counts = run_write_counts(&db)?;
    assert_eq!(
        (counts.headers, counts.full_headers, counts.facts),
        (1, 1, 6)
    );
    assert_eq!(
        run.run_state()?.map(|s| s.run.status),
        Some(TaskRunStatus::Running)
    );
    Ok(())
}

#[test]
fn failed_usage_receipt_rolls_back_borrowed_residual_and_retry_commits_once() -> Result<()> {
    let db = database()?;
    ensure_task_runtime_schema(&db)?;
    let run = start_long_run(&db)?;
    install_run_counters(&db)?;
    let before = run_write_counts(&db)?;
    let original = serde_json::to_value(run.run_state()?)?;
    let version = (run.revision(), run.head_sequence());
    db.transaction_blocking(None,|c| c.execute_batch(
        "CREATE TEMP TRIGGER reject_usage_receipt BEFORE INSERT ON main.echo_product_task_operation_receipt
         WHEN NEW.operation_id='rejected-usage' BEGIN SELECT RAISE(ABORT,'injected usage receipt failure'); END;"
    ).map_err(error))?;
    let request =
        || TaskRuntimeCommand::new("rejected-usage", "append_events", vec![usage_event(0)]);
    let failure = run
        .apply(request()?)
        .err()
        .ok_or_else(|| anyhow::anyhow!("missing receipt failure"))?;
    assert!(
        failure
            .to_string()
            .contains("injected usage receipt failure")
    );
    assert_eq!(run_write_counts(&db)?, before);
    assert_eq!((run.revision(), run.head_sequence()), version);
    assert_eq!(serde_json::to_value(run.run_state()?)?, original);
    db.transaction_blocking(None, |c| {
        c.execute_batch("DROP TRIGGER temp.reject_usage_receipt;")
            .map_err(error)
    })?;
    assert_eq!(
        serde_json::to_value(authority(&db, "run")?.run_state()?)?,
        original
    );
    assert!(!run.apply(request()?)?.replayed);
    assert!(run.apply(request()?)?.replayed);
    let counts = run_write_counts(&db)?;
    assert_eq!(
        (counts.headers, counts.full_headers, counts.facts),
        (1, 0, 2)
    );
    assert_eq!(counts.receipts, before.receipts + 1);
    assert_eq!(counts.events, before.events + 1);
    assert_eq!(
        run.run_state()?
            .and_then(|s| s.continuation)
            .map(|c| c.tokens_used),
        Some(5)
    );
    Ok(())
}

#[test]
fn plain_update_cannot_overwrite_a_displaced_run_header() -> Result<()> {
    let db = database()?;
    ensure_task_runtime_schema(&db)?;
    let run = authority(&db, "run")?;
    run.apply(command("create", vec![run_created("run")])?)?;
    // 仅损坏头列，持有原 revision。单条普通配置更新不走回执预查，必须由写事务拦截。
    db.transaction_blocking(None, |c| {
        let changed = c
            .execute(
                "UPDATE echo_product_task_run SET conversation_id='other' WHERE run_id='run'",
                [],
            )
            .map_err(error)?;
        assert_eq!(changed, 1);
        Ok(())
    })?;
    install_run_counters(&db)?;
    let before = run_write_counts(&db)?;
    let config = RuntimeJournalEvent::new(
        "run",
        None,
        RuntimeEventKind::RunContinuationConfigured,
        serde_json::json!({"enabled":true}),
        event_time(),
    );
    let result = run.apply(TaskRuntimeCommand::new(
        "config",
        "append_events",
        vec![config],
    )?);
    assert!(result.is_err_and(|e| {
        e.to_string()
            .contains("lost its original scope or conversation")
    }));
    assert_eq!(run_write_counts(&db)?, before);
    assert_eq!((run.revision(), run.head_sequence()), (1, 1));
    assert!(authority(&db, "run").is_err());
    Ok(())
}
