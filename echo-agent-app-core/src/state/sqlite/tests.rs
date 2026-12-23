use super::*;

fn query_error(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Other(error.to_string())
}

#[test]
fn old_workspace_format_is_rejected_without_changing_the_file() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("state.sqlite");
    let identity = crate::workspace::WorkspaceIoIdentity::global(root.path());
    drop(SqliteDatabase::open_workspace_core(
        &path,
        identity.host_generation(),
        identity.workspace_id(),
    )?);
    let original = std::fs::read(&path)?;
    assert!(open_workspace_database_in(root.path(), &identity).is_err());
    #[cfg(feature = "channels")]
    assert!(open_existing_workspace_database(&path, &identity).is_err());
    assert!(remove_closed_workspace_database(&path, &identity).is_err());
    assert_eq!(std::fs::read(&path)?, original);
    Ok(())
}

#[test]
fn partial_application_schema_is_rejected_before_write() -> anyhow::Result<()> {
    for (kind, object) in [
        ("TABLE", "echo_exec_output_chunk"),
        ("INDEX", "idx_compact_dialogue"),
        ("INDEX", "idx_echo_checkpoint_message_target"),
        ("TRIGGER", "echo_product_im_output_retire"),
    ] {
        let root = tempfile::tempdir()?;
        let path = root.path().join("state.sqlite");
        let identity = crate::workspace::WorkspaceIoIdentity::global(root.path());
        let database = open_workspace_database_in(root.path(), &identity)?;
        database.transaction_blocking(None, move |connection| {
            connection
                .execute_batch(&format!("DROP {kind} {object}"))
                .map_err(query_error)
        })?;
        drop(database);
        let original = std::fs::read(&path)?;

        let error = open_workspace_database_in(root.path(), &identity)
            .err()
            .ok_or_else(|| anyhow::anyhow!("partial format accepted without {object}"))?;
        assert!(error.to_string().contains(object), "{error}");
        #[cfg(feature = "channels")]
        assert!(open_existing_workspace_database(&path, &identity).is_err());
        assert!(crate::application_backup::inspect_application_snapshot(&path).is_err());
        assert!(remove_closed_workspace_database(&path, &identity).is_err());
        assert_eq!(std::fs::read(&path)?, original);
    }
    Ok(())
}

#[cfg(feature = "channels")]
#[test]
fn compact_workspace_uses_same_owner_for_discovery_and_validates_retirement() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let path = root.path().join("state.sqlite");
    let identity = crate::workspace::WorkspaceIoIdentity::global(root.path());
    assert!(open_existing_workspace_database(&path, &identity)?.is_none());
    let database = open_workspace_database_in(root.path(), &identity)?;
    assert!(database.uses_application_schema(&TRANSCRIPT_FORMAT));
    let transcript = TranscriptStore::for_owner(database);
    transcript.create_conversation("owned", 1)?;
    let discovered = open_existing_workspace_database(&path, &identity)?
        .ok_or_else(|| anyhow::anyhow!("compact workspace missing"))?;
    assert!(discovered.same_owner(transcript.database()));
    assert!(remove_closed_workspace_database(&path, &identity).is_err());
    assert!(path.is_file());
    let backup = root.path().join("snapshot.sqlite");
    discovered.backup_to(&backup)?;
    let inventory = crate::state::inspect_run_component_file(&backup)?;
    assert_eq!(inventory.database_id, discovered.database_id());
    drop(discovered);
    drop(transcript);
    assert!(remove_closed_workspace_database(&path, &identity)?);
    assert!(open_existing_workspace_database(&path, &identity)?.is_none());
    Ok(())
}

#[test]
fn app_open_rejects_retired_component_before_initializing_product_tables() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir()?;
    let path = root.path().join("state.sqlite");
    let database = SqliteDatabase::open_workspace_core(&path, "global", "global")?;
    database.transaction_blocking(None, |connection| {
        connection
            .execute_batch("CREATE TABLE echo_agent_plan_task(task_id TEXT PRIMARY KEY);")
            .map_err(query_error)
    })?;
    drop(database);
    let original = Sha256::digest(std::fs::read(&path)?);
    let error = open_global_database_in(root.path())
        .err()
        .ok_or_else(|| anyhow::anyhow!("retired component was accepted"))?;
    assert!(
        error
            .to_string()
            .contains("unsupported Echo graph component"),
        "{error}"
    );
    assert_eq!(Sha256::digest(std::fs::read(&path)?), original);
    let connection = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
        path,
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let projections: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('echo_agent_history_entry','echo_product_task_run','echo_product_chat_turn')",
            [], |row| row.get(0))?;
    assert_eq!(
        projections, 0,
        "unsupported existing components must be rejected before product initialization"
    );
    Ok(())
}

#[test]
fn sqlite_workspace_owner_survives_project_relink_but_rejects_host_recreation() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let mut workspace: crate::workspace::Workspace = serde_json::from_value(serde_json::json!({
        "id":"identity-test","name":"Identity test","root":root.path(),"kind":{"type":"general"},
        "metadata":{"tags":[],"project_root_revision":1,"project_location":{"kind":"local","path":root.path()}},
        "created_at":"2026-11-13T00:00:00Z","last_active":"2026-11-13T00:00:00Z"
    }))?;
    let first = open_workspace_database_in(
        root.path(),
        &crate::workspace::WorkspaceIoIdentity::workspace(&workspace),
    )?;
    let generation = workspace.opaque_product_data_generation();
    workspace.metadata.project_root_revision = 2;
    workspace.metadata.project_location = crate::workspace::ProjectLocation::Local {
        path: root.path().join("relinked"),
    };
    assert_ne!(generation, workspace.opaque_product_data_generation());
    let reopened = open_workspace_database_in(
        root.path(),
        &crate::workspace::WorkspaceIoIdentity::workspace(&workspace),
    )?;
    assert!(first.same_owner(&reopened));
    workspace.created_at += chrono::TimeDelta::seconds(1);
    assert!(
        open_workspace_database_in(
            root.path(),
            &crate::workspace::WorkspaceIoIdentity::workspace(&workspace)
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn app_sqlite_schema_adds_three_workspace_tables_idempotently() -> anyhow::Result<()> {
    let database =
        SqliteDatabase::open_in_memory(DatabaseKind::Workspace, "schema-test", Some("workspace"))?;
    ensure_workspace_schema(&database)?;
    ensure_workspace_schema(&database)?;
    database.read_blocking(None, |connection| {
            let count: i64 = connection
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND (name GLOB 'echo_agent_*' OR name GLOB 'echo_product_*' OR name GLOB 'echo_exec_*')", [], |row| row.get(0))
                .map_err(query_error)?;
            // Core framework tables + the five application tables + every
            // registered business table (the exact presence of each business
            // table is asserted in `business_schema_tests`).
            assert!(
                count >= echo_agent::sqlite::FRAMEWORK_CORE_TABLE_COUNT as i64 + 5,
                "workspace schema unexpectedly lost tables: {count}"
            );
            let broken: i64 = connection
                .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| row.get(0))
                .map_err(query_error)?;
            assert_eq!(broken, 0);
            Ok(())
        })?;
    Ok(())
}

#[test]
fn app_sqlite_schema_rejects_user_database_without_adding_tables() -> anyhow::Result<()> {
    let database = SqliteDatabase::open_in_memory(DatabaseKind::User, "schema-test", None)?;
    let schema = || {
        database.read_blocking(None, |connection| {
                let mut statement = connection
                    .prepare("SELECT name, COALESCE(sql, '') FROM sqlite_schema WHERE type='table' AND (name GLOB 'echo_agent_*' OR name GLOB 'echo_product_*' OR name GLOB 'echo_exec_*') ORDER BY name")
                    .map_err(query_error)?;
                statement
                    .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
                    .map_err(query_error)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(query_error)
            })
    };
    let before = schema()?;
    assert_eq!(before.len(), 10);
    assert!(ensure_workspace_schema(&database).is_err());
    assert_eq!(schema()?, before);
    Ok(())
}
