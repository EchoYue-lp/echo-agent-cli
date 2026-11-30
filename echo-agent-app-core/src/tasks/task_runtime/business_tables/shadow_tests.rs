//! 轻量 Run 原生产 shadow 的事务、分页、归属与直接恢复回归。
use super::super::store::{TaskRuntimeShadow, TaskRuntimeStore};
use super::super::types::{AttendedMode, DomainProfile, RuntimeEventKind, RuntimeTaskEvent};
use super::shadow::SqliteTaskShadow;
use super::tests::{SCOPE, note, run_created};
use anyhow::Result;
use echo_agent::sqlite::rusqlite::params;
use echo_agent::sqlite::{CODEC_JSON, SqliteDatabase, encode_sequence};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn error(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Other(error.to_string())
}
fn open_database(directory: &std::path::Path) -> Result<SqliteDatabase> {
    Ok(SqliteDatabase::open_workspace_core(
        directory.join("state.sqlite"),
        "shadow-current-tests",
        SCOPE,
    )?)
}
fn open_store(database: SqliteDatabase) -> Result<Arc<TaskRuntimeStore>> {
    Ok(Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database, SCOPE,
    )?))
}
fn create_run(store: &TaskRuntimeStore, id: &str, conversation: &str, goal: &str) -> Result<()> {
    store.create_run(
        id,
        SCOPE,
        conversation,
        "message",
        DomainProfile::General,
        goal,
        "chat",
        AttendedMode::Attended,
    )?;
    Ok(())
}
fn identities(events: &[RuntimeTaskEvent]) -> Result<Vec<serde_json::Value>> {
    Ok(events
        .iter()
        .map(serde_json::to_value)
        .collect::<std::result::Result<Vec<_>, _>>()?)
}

#[test]
fn sqlite_store_saves_reopens_and_recovers_the_same_rows_without_replay() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let before;
    {
        let database = open_database(directory.path())?;
        let store = open_store(database.clone())?;
        create_run(&store, "run", "conversation-run", "original Goal")?;
        store
            .shadow
            .append_event_batch("run", vec![note("run", "progress")])?;
        before = serde_json::to_value(store.get_run_state("run")?)?;
        database.transaction_blocking(None, |connection| {
            connection
                .execute(
                    "DELETE FROM echo_agent_task_record WHERE record_kind='event'",
                    [],
                )
                .map(|_| ())
                .map_err(error)
        })?;
    }
    let reopened = open_store(open_database(directory.path())?)?;
    assert_eq!(
        serde_json::to_value(reopened.get_run_state("run")?)?,
        before
    );
    Ok(())
}

#[test]
fn same_batch_is_idempotent_and_foreign_content_cannot_change_original_receipt() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = open_database(directory.path())?;
    super::ensure_task_runtime_schema(&database)?;
    let shadow = SqliteTaskShadow::open(database.clone(), SCOPE)?;
    let original = vec![run_created("run")];
    shadow.publish_initial_event_batch("run", original)?;
    let first = shadow.append_event_batch("run", vec![note("run", "identical")])?;
    let second = shadow.append_event_batch("run", vec![note("run", "identical")])?;
    assert_eq!(first.apply.first_sequence, second.apply.first_sequence);
    assert_eq!(first.apply.last_sequence, second.apply.last_sequence);
    assert_eq!(shadow.read_events_after("run", 0)?.len(), 2);
    assert!(
        shadow
            .append_event_batch("run", vec![note("another-run", "foreign")])
            .is_err()
    );
    Ok(())
}

#[test]
fn removed_runs_are_not_readable_and_keep_their_evidence() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = open_database(directory.path())?;
    super::ensure_task_runtime_schema(&database)?;
    let shadow = SqliteTaskShadow::open(database.clone(), SCOPE)?;
    shadow.publish_initial_event_batch("run", vec![run_created("run")])?;
    shadow.remove_runs(&["run".to_string()])?;
    assert!(shadow.read_run_state("run")?.is_none());
    assert!(
        shadow
            .append_event_batch("run", vec![note("run", "late")])
            .is_err()
    );
    assert!(shadow.list_run_ids()?.is_empty());
    let event_count: i64 = database.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT count(*) FROM echo_agent_task_record WHERE record_kind='event'",
                [],
                |row| row.get(0),
            )
            .map_err(error)
    })?;
    assert_eq!(event_count, 1);
    Ok(())
}

#[test]
fn committed_events_page_in_order_by_identity_and_survive_reopen() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let expected;
    {
        let database = open_database(directory.path())?;
        super::ensure_task_runtime_schema(&database)?;
        let shadow = SqliteTaskShadow::open(database.clone(), SCOPE)?;
        shadow.publish_initial_event_batch("run", vec![run_created("run")])?;
        for index in 0..7 {
            shadow.append_event_batch("run", vec![note("run", &format!("page-{index}"))])?;
        }
        expected = identities(&shadow.read_events_after("run", 0)?)?;
        assert_eq!(expected.len(), 8);
        let mut cursor = 0;
        let mut collected = Vec::new();
        let mut pages = 0;
        loop {
            let page = shadow.read_events_after_bounded("run", cursor, 2)?;
            if page.is_empty() {
                break;
            }
            cursor = page
                .last()
                .and_then(|event| u64::try_from(event.seq).ok())
                .ok_or_else(|| anyhow::anyhow!("page has invalid last sequence"))?;
            collected.extend(identities(&page)?);
            pages += 1;
        }
        assert_eq!(pages, 4);
        assert_eq!(collected, expected);
        let (rows,max):(i64,Vec<u8>)=database.read_blocking(None,|connection|connection.query_row("SELECT count(*),max(position) FROM echo_agent_task_record WHERE record_kind='event'",[],|row|Ok((row.get(0)?,row.get(1)?))).map_err(error))?;
        assert_eq!(rows, 8);
        assert_eq!(max, encode_sequence(8));
    }
    let database = open_database(directory.path())?;
    let shadow = SqliteTaskShadow::open(database, SCOPE)?;
    assert_eq!(identities(&shadow.read_events_after("run", 0)?)?, expected);
    assert_eq!(
        identities(&shadow.read_events_after("run", 6)?)?,
        expected.get(6..).unwrap_or_default()
    );
    Ok(())
}

#[test]
fn failed_commit_does_not_publish_rows_receipts_or_hooks() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = open_database(directory.path())?;
    super::ensure_task_runtime_schema(&database)?;
    let shadow = SqliteTaskShadow::open(database.clone(), SCOPE)?;
    let count = Arc::new(AtomicUsize::new(0));
    let hooks = count.clone();
    shadow.try_attach_event_hook(Arc::new(move |_| {
        hooks.fetch_add(1, Ordering::SeqCst);
    }));
    // 先在合法 schema 下捕获原空 authority，使下面实际进入提交路径。
    assert!(shadow.read_run_state("run")?.is_none());
    database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TABLE echo_agent_commit_probe(id TEXT REFERENCES echo_agent_task_run(run_id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER reject_real_commit AFTER INSERT ON echo_agent_task_run BEGIN INSERT INTO echo_agent_commit_probe VALUES('absent-parent'); END;").map_err(error))?;
    let failure = shadow
        .publish_initial_event_batch("run", vec![run_created("run")])
        .err()
        .ok_or_else(|| anyhow::anyhow!("deferred FK did not reject the actual COMMIT"))?;
    assert!(
        failure
            .to_string()
            .contains("FOREIGN KEY constraint failed"),
        "expected the original deferred-FK COMMIT failure, got {failure}"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    // 先移除任务自有的故障注入，再经原严格 shape reader 检查回滚结果。
    database.transaction_blocking(None, |connection| {
        connection
            .execute_batch("DROP TRIGGER reject_real_commit;")
            .map_err(error)
    })?;
    assert!(shadow.read_run_state("run")?.is_none());
    let (runs,receipts,effects):(i64,i64,i64)=database.read_blocking(None,|connection|connection.query_row("SELECT (SELECT count(*) FROM echo_agent_task_run),(SELECT count(*) FROM echo_agent_task_operation_receipt),(SELECT count(*) FROM echo_agent_commit_probe)",[],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).map_err(error))?;
    assert_eq!((runs, receipts, effects), (0, 0, 0));
    Ok(())
}

#[test]
fn run_scope_mismatch_is_rejected_before_commit_and_on_reopen() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = open_database(directory.path())?;
    super::ensure_task_runtime_schema(&database)?;
    let foreign = SqliteTaskShadow::open(database.clone(), "another-scope")?;
    assert!(
        foreign
            .publish_initial_event_batch("run", vec![run_created("run")])
            .is_err()
    );
    let original = SqliteTaskShadow::open(database.clone(), SCOPE)?;
    original.publish_initial_event_batch("run", vec![run_created("run")])?;
    assert!(foreign.read_run_state("run").is_err());
    assert_eq!(original.list_run_ids()?, vec!["run"]);
    assert!(foreign.list_run_ids()?.is_empty());
    Ok(())
}

#[test]
fn indexed_header_queries_do_not_hydrate_unselected_run_state() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = open_database(directory.path())?;
    let store = open_store(database.clone())?;
    create_run(&store, "one", "conversation-one", "original")?;
    create_run(&store, "two", "conversation-two", "unselected")?;
    database.transaction_blocking(None, |connection| {
        let invalid = echo_agent::sqlite::put_json(
            connection,
            CODEC_JSON,
            &serde_json::json!({"invalid":"canonical unrelated body"}),
        )?;
        connection
            .execute(
                "UPDATE echo_agent_task_run SET payload_content_id=?1 WHERE run_id='two'",
                [invalid],
            )
            .map_err(error)?;
        Ok(())
    })?;
    let query = super::super::file_store::RunHeaderQuery {
        workspace_id: Some(SCOPE),
        conversation_id: Some("conversation-one"),
        visible_only: false,
        statuses: &[],
        upper: None,
        after: None,
        limit: Some(1),
    };
    let selected = store
        .shadow
        .query_run_headers(&query)?
        .ok_or_else(|| anyhow::anyhow!("SQL query unexpectedly unsupported"))?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected.first().map(|run| run.run_id.as_str()), Some("one"));
    // 直接 SQL 破坏未推进原 revision；冷重开验证实际正文 reader，不能借 live cache 代签。
    drop(store);
    let reopened = open_store(database)?;
    assert!(reopened.get_run("two").is_err());
    Ok(())
}

#[test]
fn goal_current_requirements_and_evidence_survive_history_trim_without_forged_completion()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = open_database(directory.path())?;
    super::ensure_task_runtime_schema(&database)?;
    let shadow = SqliteTaskShadow::open(database.clone(), SCOPE)?;
    shadow.publish_initial_event_batch("run", vec![run_created("run")])?;
    let requirement = serde_json::json!({"requirement_id":"goal1-requirement","goal_revision":1,"title":"actual test","description":"preserve exact source","requirement_sha256":"00".repeat(32),"required_artifacts":[],"execution_checks":["actual test"],"acceptance_criteria":[]});
    let evidence = serde_json::json!({"evidence_id":"actual-source-evidence","requirement_id":"goal1-requirement","goal_revision":1,"kind":"test","source_event_seq":"1","status":"failed","producer_identity":"actual-execution","subject":"original failed test","sha256":null,"details":"actual exit 101"});
    let events = vec![
        super::super::run_authority::RuntimeJournalEvent::new(
            "run",
            Some("actual-execution".into()),
            RuntimeEventKind::GoalRequirementRecorded,
            serde_json::json!({"requirement":requirement}),
            super::tests::event_time(),
        ),
        super::super::run_authority::RuntimeJournalEvent::new(
            "run",
            Some("actual-execution".into()),
            RuntimeEventKind::GoalEvidenceRecorded,
            serde_json::json!({"evidence":evidence}),
            super::tests::event_time(),
        ),
    ];
    shadow.append_event_batch("run", events)?;
    database.transaction_blocking(None, |connection| {
        connection
            .execute(
                "DELETE FROM echo_agent_task_record WHERE record_kind='event'",
                [],
            )
            .map(|_| ())
            .map_err(error)
    })?;
    let requirements = shadow.read_goal_requirements("run")?;
    let evidence = shadow.read_goal_evidence("run")?;
    assert_eq!(requirements.len(), 1);
    assert_eq!(evidence.len(), 1);
    assert_eq!(
        evidence.first().map(|item| item.status),
        Some(super::super::types::RequirementEvidenceStatus::Failed)
    );
    assert_eq!(
        shadow.read_run_state("run")?.map(|state| state.run.status),
        Some(super::super::types::TaskRunStatus::Pending)
    );
    Ok(())
}

#[test]
fn objective_artifact_and_raw_input_history_are_bounded() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let database = open_database(directory.path())?;
    let store = open_store(database.clone())?;

    // A Goal above the in-context bound spills to its derived artifact.
    let long_goal = format!("{}TAIL-OF-THE-GOAL", "goal detail ".repeat(900));
    assert!(long_goal.chars().count() > 8_000);
    create_run(&store, "run-f", "conv-f", &long_goal)?;
    let spilled = store
        .objective_artifact_path("run-f")
        .ok_or("oversized Goal must spill a recoverable artifact")?;
    assert_eq!(std::fs::read_to_string(&spilled)?, long_goal);
    assert!(
        spilled.starts_with(store.active_shadow_root()),
        "the derived view lives under the diagnostic root"
    );

    // Original user input: two steers, no accepted initial Goal.
    store.record_run_steer("run-f", "turn-1", "first constraint")?;
    let first = store.raw_input_history_reference("run-f", None)?;
    assert_eq!(first.source_records, 1);
    assert_eq!(first.last_source_sequence, first.observed_through_sequence);
    assert!(first.inline_initial_text.is_none());
    let artifact = first
        .artifact
        .as_ref()
        .ok_or("raw history artifact missing")?;
    let text = std::fs::read_to_string(&artifact.path)?;
    let lines = text.lines().count();
    assert_eq!(
        lines,
        usize::try_from(first.source_records)? + 1,
        "one header line plus exactly the stored source records"
    );
    let header: serde_json::Value =
        serde_json::from_str(text.lines().next().ok_or("raw history header missing")?)?;
    assert_eq!(
        header.get("kind").and_then(|value| value.as_str()),
        Some("original_input_history")
    );
    assert_eq!(
        header
            .get("source_records")
            .and_then(serde_json::Value::as_u64),
        Some(first.source_records)
    );
    assert!(
        text.contains("first constraint"),
        "the stored raw source keeps the original text"
    );
    assert!(
        !text.contains("TAIL-OF-THE-GOAL"),
        "the raw source does not borrow the Goal text"
    );

    // A later append must not invalidate the already published prefix.
    store.record_run_steer("run-f", "turn-2", "second constraint")?;
    store.qualify_raw_input_history_reference("run-f", &first)?;
    let second = store.raw_input_history_reference("run-f", None)?;
    assert_eq!(second.source_records, 2);
    assert_eq!(second.last_source_sequence, first.last_source_sequence + 1);
    let second_text = std::fs::read_to_string(
        &second
            .artifact
            .as_ref()
            .ok_or("raw history artifact missing")?
            .path,
    )?;
    assert_eq!(
        second_text.lines().count(),
        usize::try_from(second.source_records)? + 1
    );
    assert!(
        second_text.contains("second constraint") && second_text.contains("first constraint"),
        "the bounded prefix keeps both stored records"
    );

    // A cut beyond the committed head is refused rather than fabricated.
    let beyond = store.raw_input_history_reference("run-f", Some(second.last_source_sequence + 5));
    assert!(beyond.is_err(), "an uncommitted cut is not qualified");
    Ok(())
}

#[test]
fn original_native_and_direct_result_sources_survive_pruning_with_single_body_and_reject_foreign_pin()
-> Result<()> {
    use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity};
    let directory = tempfile::tempdir()?;
    let database = open_database(directory.path())?;
    super::ensure_task_runtime_schema(&database)?;
    let shadow = SqliteTaskShadow::open(database.clone(), SCOPE)?;
    shadow.publish_initial_event_batch("run", vec![run_created("run")])?;
    let answer = "原生完整结果🌿".repeat(10_000);
    let identity = EventIdentity::new("original-native-stream", "original-turn")?
        .with_conversation_id("conversation-run")?
        .with_message_id("message")?
        .with_run_id("run")?;
    let envelope = EventEnvelope::new(&identity, 1, None, AgentEvent::FinalAnswer(answer.clone()))?;
    let event_id = envelope.event_id.to_string();
    let native = super::super::run_authority::RuntimeJournalEvent::new(
        "run",
        None,
        RuntimeEventKind::Note,
        serde_json::json!({"kind":"native_agent_event","execution_id":null,"agent":null,"agent_envelope":envelope}),
        envelope.timestamp,
    );
    shadow.append_event_batch("run", vec![native])?;
    shadow.append_event_batch("run",vec![super::super::run_authority::RuntimeJournalEvent::new("run",None,RuntimeEventKind::RunTurnFinished,serde_json::json!({"turn_id":"receipt-turn","status":"completed","direct_result":{"source":"receipt","final_answer":answer,"final_message_id":"message"}}),super::tests::event_time())])?;
    database.transaction_blocking(None, |connection| {
        connection
            .execute(
                "DELETE FROM echo_agent_task_record WHERE record_kind='event'",
                [],
            )
            .map(|_| ())
            .map_err(error)
    })?;
    drop(shadow);
    let reopened = SqliteTaskShadow::open(database.clone(), SCOPE)?;
    let native = reopened
        .current_native_fact("run", &event_id)?
        .ok_or_else(|| anyhow::anyhow!("native source lost after pruning"))?;
    let actual = super::super::terminal_records::native_envelope(&native)?;
    assert!(matches!(actual.payload,AgentEvent::FinalAnswer(text) if text==answer));
    let direct = reopened
        .current_direct_result("run", "receipt-turn")?
        .ok_or_else(|| anyhow::anyhow!("direct result lost after pruning"))?;
    assert_eq!(
        direct
            .payload
            .pointer("/direct_result/final_answer")
            .and_then(serde_json::Value::as_str),
        Some(answer.as_str())
    );
    let copies: i64 = database.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT count(*) FROM echo_agent_content_blob WHERE codec=?1 AND payload=?2",
                params![echo_agent::sqlite::CODEC_TEXT, answer.as_bytes()],
                |row| row.get(0),
            )
            .map_err(error)
    })?;
    assert_eq!(
        copies, 1,
        "native/direct result text shares one immutable body"
    );
    database.transaction_blocking(None,|connection|{
        let foreign=echo_agent::sqlite::put_text(connection,"foreign result")?;
        connection.execute("UPDATE echo_agent_task_record SET payload_content_id=?1 WHERE record_kind='native_body'",[foreign]).map_err(error)?;Ok(())
    })?;
    assert!(
        reopened.current_native_fact("run", &event_id).is_err(),
        "content SHA-valid but foreign body pin must be rejected"
    );
    Ok(())
}

#[test]
fn goal_required_fact_status_and_canonical_cross_entity_payload_cannot_hide_requirements()
-> Result<()> {
    for corruption in ["status", "canonical-foreign"] {
        let directory = tempfile::tempdir()?;
        let database = open_database(directory.path())?;
        super::ensure_task_runtime_schema(&database)?;
        let shadow = SqliteTaskShadow::open(database.clone(), SCOPE)?;
        shadow.publish_initial_event_batch("run", vec![run_created("run")])?;
        for id in ["first", "second"] {
            let requirement = serde_json::json!({"requirement_id":id,"goal_revision":1,"title":id,"description":"original requirement","requirement_sha256":"0".repeat(64),"required_artifacts":[],"execution_checks":[],"acceptance_criteria":[]});
            shadow.append_event_batch(
                "run",
                vec![super::super::run_authority::RuntimeJournalEvent::new(
                    "run",
                    None,
                    RuntimeEventKind::GoalRequirementRecorded,
                    serde_json::json!({"requirement":requirement}),
                    super::tests::event_time(),
                )],
            )?;
        }
        database.transaction_blocking(None,|connection|{
            let sql=if corruption=="status" {"UPDATE echo_agent_task_record SET status='goal_revision:2' WHERE run_id='run' AND record_kind='goal_requirement' AND record_id='first'"}
                else {"UPDATE echo_agent_task_record SET payload_content_id=(SELECT payload_content_id FROM echo_agent_task_record WHERE run_id='run' AND record_kind='goal_requirement' AND record_id='second') WHERE run_id='run' AND record_kind='goal_requirement' AND record_id='first'"};
            connection.execute(sql,[]).map_err(error)?;Ok(())
        })?;
        assert!(
            shadow.read_goal_requirements("run").is_err(),
            "{corruption} cannot turn required work into an empty successful Goal"
        );
    }
    Ok(())
}
