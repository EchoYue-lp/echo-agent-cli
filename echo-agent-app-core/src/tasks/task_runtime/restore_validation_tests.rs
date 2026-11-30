use super::super::work_arrangement::{WorkArrangementStore, WorkTodoInput, WorkTodoStatus};
use super::super::{AttendedMode, DomainProfile, TaskRuntimeStore};
use echo_agent::sqlite::rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) fn evidence_root(name: &str) -> anyhow::Result<PathBuf> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| anyhow::anyhow!("restore evidence workspace missing"))?;
    let root = workspace
        .join(".echo-semantic/local/sqlite-restore-functional")
        .join(format!("{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root)?;
    Ok(root)
}

#[test]
fn readonly_component_inspection_counts_current_rows_without_replay() -> anyhow::Result<()> {
    let root = evidence_root("lightweight-current")?;
    let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
        root.join("source.sqlite"),
        "restore-test-generation",
        "workspace-test",
    )?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "workspace-test",
    )?);
    // 原产品顺序先注册 Run authority，再注册只读 inventory 要求的空 ToolRepo。
    crate::tool_execution::ensure_tool_execution_schema(&database)?;
    runtime.create_run(
        "running-run",
        "workspace-test",
        "conversation",
        "root",
        DomainProfile::General,
        "ordinary task",
        "restore-test",
        AttendedMode::Attended,
    )?;
    runtime.transition_run("running-run", super::super::TaskRunStatus::Running)?;
    let arrangement = WorkArrangementStore::bind(
        runtime.clone(),
        "running-run",
        database.product_data_generation(),
    )?;
    arrangement.update(
        WorkTodoInput {
            todo_id: "todo".into(),
            content: "retain current work".into(),
            status: WorkTodoStatus::Pending,
        },
        0,
    )?;

    let backup_path = root.join("backup.sqlite");
    database.backup_to(&backup_path)?;
    let bytes_before = std::fs::read(&backup_path)?;
    let inventory = crate::state::inspect_run_component_file(&backup_path)?;
    assert_eq!(inventory.runs, 1);
    assert_eq!(inventory.validated_records.get("work_todo"), Some(&1));
    assert_eq!(inventory.validated_records.get("tool_execution"), Some(&0));
    assert_eq!(std::fs::read(&backup_path)?, bytes_before);
    let connection = Connection::open_with_flags(
        &backup_path,
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let status: String = connection.query_row(
        "SELECT status FROM echo_agent_task_run WHERE run_id='running-run'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(status, "running");
    assert!(!runtime.is_run_active("running-run"));
    let transcript_session_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM echo_agent_conversation WHERE conversation_id='conversation')",
        [],
        |row| row.get(0),
    )?;
    assert!(
        !transcript_session_exists,
        "fixture conversation must be synthetic"
    );

    let orphan_path = root.join("orphan-todo.sqlite");
    database.backup_to(&orphan_path)?;
    {
        let connection = Connection::open(&orphan_path)?;
        let content_id = echo_agent::sqlite::put_json(
            &connection,
            echo_agent::sqlite::CODEC_JSON,
            &WorkTodoInput {
                todo_id: "orphan".into(),
                content: "missing session owner".into(),
                status: WorkTodoStatus::Pending,
            },
        )?;
        connection.execute(
            "INSERT INTO echo_agent_work_todo(conversation_id,todo_id,status,revision,payload_content_id,updated_at) VALUES('missing-conversation','orphan','pending',?1,?2,'2026-11-17T00:00:00Z')",
            echo_agent::sqlite::rusqlite::params![
                echo_agent::sqlite::encode_sequence(1).to_vec(),
                content_id,
            ],
        )?;
    }
    echo_agent::sqlite::SqliteBackupReceipt::inspect(&orphan_path)?;
    assert!(
        crate::state::inspect_run_component_file(&orphan_path).is_err(),
        "session-scoped Todo without its original conversation must be rejected"
    );
    Ok(())
}

#[test]
fn corrupted_sqlite_is_rejected_without_modifying_the_input() -> anyhow::Result<()> {
    let root = evidence_root("damaged-snapshot")?;
    let bad = root.join("bad.sqlite");
    std::fs::write(&bad, b"not a sqlite database")?;
    let before = std::fs::read(&bad)?;
    assert!(crate::state::inspect_run_component_file(&bad).is_err());
    assert_eq!(std::fs::read(&bad)?, before);
    Ok(())
}
