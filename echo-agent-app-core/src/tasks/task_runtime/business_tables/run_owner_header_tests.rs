//! Candidate lookup is read-only and never grants a Task control action.

use std::sync::Arc;

use echo_agent::sqlite::rusqlite::{StatementStatus, params};
use echo_agent::sqlite::{CODEC_JSON, DatabaseKind, SqliteDatabase};

use super::super::{AttendedMode, DomainProfile, TaskRuntimeStore};
use super::{RunOwnerHeader, load_run_owner_header};

fn fixture() -> anyhow::Result<(SqliteDatabase, Arc<TaskRuntimeStore>)> {
    let database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "run-owner-point",
        Some("scope-a"),
    )?;
    let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "scope-a",
    )?);
    for run in ["wanted", "another"] {
        store.create_run(
            run,
            "scope-a",
            &format!("conversation-{run}"),
            "message",
            DomainProfile::General,
            "original goal",
            "task",
            AttendedMode::Attended,
        )?;
    }
    Ok((database, store))
}

fn original_header() -> RunOwnerHeader {
    RunOwnerHeader {
        run_id: "wanted".into(),
        workspace_id: "scope-a".into(),
        conversation_id: "conversation-wanted".into(),
    }
}

fn read_footprint(database: &SqliteDatabase) -> anyhow::Result<(i64, i64, i64, i64, i64)> {
    Ok(database.read_blocking(None,|connection|{
        let version=connection.query_row("PRAGMA schema_version",[],|row|row.get::<_,i64>(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        connection.query_row("SELECT total_changes(),(SELECT count(*) FROM echo_product_task_run),(SELECT count(*) FROM echo_product_task_record),(SELECT count(*) FROM echo_agent_content_blob)",[],|row|Ok((version,row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))
    })?)
}

#[test]
fn run_owner_point_lookup_is_indexed_among_one_hundred_thousand_large_candidates()
-> anyhow::Result<()> {
    let (database, store) = fixture()?;
    database.transaction_blocking(None,|connection|{
        // Every unrelated row addresses a large immutable blob. Reuse that
        // body so this cardinality control does not allocate gigabytes.
        let large=echo_agent::sqlite::put_json(connection,CODEC_JSON,&serde_json::json!({"unselected_large_body":"foreign giant body🌿".repeat(20_000)}))?;
        let mut statement=connection.prepare("INSERT INTO echo_product_task_run(run_id,workspace_id,conversation_id,status,visible_in_task_ui,revision,payload_content_id,created_at,updated_at) SELECT ?1,workspace_id,conversation_id,status,visible_in_task_ui,revision,?2,created_at,updated_at FROM echo_product_task_run WHERE run_id='wanted'").map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        let mut goal = connection.prepare(
            "INSERT INTO echo_product_task_goal SELECT ?1,goal_content_id,goal_revision FROM echo_product_task_goal WHERE run_id='wanted'"
        ).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        for index in 0..100_000 {
            statement.execute(params![format!("unrelated-{index:06}"),large]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
            goal.execute(params![format!("unrelated-{index:06}")]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        }
        Ok(())
    })?;
    drop(store);
    let before = read_footprint(&database)?;
    assert_eq!(
        load_run_owner_header(&database, "scope-a", "wanted")?,
        Some(original_header())
    );
    assert_eq!(load_run_owner_header(&database, "scope-a", "absent")?, None);
    // Inspect the actual production SELECT, including its scope predicate,
    // content-header join and tombstone point lookup. No wall-time assertion.
    database.read_blocking(None, |connection| {
        let query = super::store::run_owner_point_query();
        let mut point = connection
            .prepare(&query)
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        let id = point
            .query_row(params!["wanted", "scope-a"], |row| row.get::<_, String>(0))
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(id, "wanted");
        assert_eq!(
            point.get_status(StatementStatus::FullscanStep),
            0,
            "explicit run lookup must not scan unrelated candidates"
        );
        assert_eq!(point.get_status(StatementStatus::Sort), 0);
        let mut explain = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        let rows = explain
            .query_map(params!["wanted", "scope-a"], |row| row.get::<_, String>(3))
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        let mut details = Vec::new();
        for row in rows {
            details.push(
                row.map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?,
            );
        }
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("SEARCH r ") && detail.contains("run_id=?")),
            "candidate access must use the existing run primary key: {details:?}"
        );
        assert!(
            !details.iter().any(|detail| detail.contains("SCAN r")),
            "candidate lookup must not enumerate current runs: {details:?}"
        );
        Ok(())
    })?;
    assert_eq!(
        read_footprint(&database)?,
        before,
        "point lookup must not initialize schema, runtime facts or content"
    );
    Ok(())
}

#[test]
fn run_owner_point_lookup_is_candidate_only_and_full_reader_rejects_foreign_payload()
-> anyhow::Result<()> {
    let (database, store) = fixture()?;
    database.transaction_blocking(None,|connection|connection.execute("UPDATE echo_product_task_run SET payload_content_id=(SELECT payload_content_id FROM echo_product_task_run WHERE run_id='another') WHERE run_id='wanted'",[]).map(|_|()).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    // The content metadata is valid, but the body belongs to another run.
    // Header selection is a candidate, never proof that an action is allowed.
    let before = read_footprint(&database)?;
    assert_eq!(
        load_run_owner_header(&database, "scope-a", "wanted")?,
        Some(original_header())
    );
    let actual = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), "scope-a")?;
    assert!(
        actual.get_run("wanted").is_err(),
        "the selected original runtime must validate full embedded identity before any control mutation"
    );
    assert_eq!(
        read_footprint(&database)?,
        before,
        "neither candidate selection nor rejected whole-state read may repair the original reference"
    );
    drop(store);
    Ok(())
}

#[test]
fn run_owner_point_lookup_preserves_foreign_scope_and_storage_errors() -> anyhow::Result<()> {
    let (database, store) = fixture()?;
    assert!(
        load_run_owner_header(&database, "scope-b", "wanted").is_err(),
        "foreign namespace must not be reported as missing"
    );
    assert!(load_run_owner_header(&database, "", "wanted").is_err());
    assert!(load_run_owner_header(&database, "scope-a", " ").is_err());
    assert_eq!(
        load_run_owner_header(&database, "scope-a", "genuinely-absent")?,
        None
    );
    store.remove_conversation("conversation-another")?;
    assert_eq!(
        load_run_owner_header(&database, "scope-a", "another")?,
        None
    );
    let no_task_schema = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "no-task-domain",
        Some("scope-a"),
    )?;
    assert!(
        load_run_owner_header(&no_task_schema, "scope-a", "wanted").is_err(),
        "an unavailable domain must not silently initialize or become absence"
    );
    let untouched = no_task_schema.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='echo_product_task_run'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    assert_eq!(untouched, 0);
    Ok(())
}

#[test]
fn run_owner_point_lookup_rejects_bad_content_headers_and_authority_without_body_scan()
-> anyhow::Result<()> {
    for failure in [
        "codec",
        "authority_scope",
        "authority_missing",
        "authority_too_large",
        "conversation_blank",
    ] {
        let (database, _store) = fixture()?;
        database.transaction_blocking(None,|connection|{
            match failure {
                "codec"=>{
                    let wrong=echo_agent::sqlite::put_text(connection,"valid bytes in the wrong codec")?;
                    connection.execute("UPDATE echo_product_task_run SET payload_content_id=?1 WHERE run_id='wanted'",[wrong]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                },
                "authority_scope"=>{
                    let wrong=echo_agent::sqlite::put_json(connection,CODEC_JSON,&super::state::TaskRuntimeAuthorityRecord {run_id:"wanted".into(),conversation_id:"conversation-wanted".into(),head_sequence:1,revision:1,scope_id:"foreign-logical-scope".into()})?;
                    connection.execute("UPDATE echo_product_task_record SET payload_content_id=?1 WHERE run_id='wanted' AND record_kind='authority'",[wrong]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                },
                "authority_missing"=>{connection.execute("DELETE FROM echo_product_task_record WHERE run_id='wanted' AND record_kind='authority'",[]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;},
                "authority_too_large"=>{
                    let wrong=echo_agent::sqlite::put_json(connection,CODEC_JSON,&serde_json::json!({"not_authority":"large authority corruption".repeat(10_000)}))?;
                    connection.execute("UPDATE echo_product_task_record SET payload_content_id=?1 WHERE run_id='wanted' AND record_kind='authority'",[wrong]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                },
                "conversation_blank"=>{connection.execute("UPDATE echo_product_task_run SET conversation_id='  ' WHERE run_id='wanted'",[]).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;},
                _=>unreachable!(),
            }
            Ok(())
        })?;
        let before = read_footprint(&database)?;
        assert!(
            load_run_owner_header(&database, "scope-a", "wanted").is_err(),
            "invalid candidate source must not appear as absence: {failure}"
        );
        assert_eq!(
            read_footprint(&database)?,
            before,
            "read error must not repair current owner metadata: {failure}"
        );
    }
    Ok(())
}
