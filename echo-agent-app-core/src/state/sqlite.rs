//! Application policy and projections sharing the workspace database owner.

use std::{path::Path, sync::Arc};

use echo_agent::{
    error::MemoryError,
    memory::ConversationStore,
    sqlite::{DatabaseKind, SqliteDatabase},
    state::RuntimeStateStore,
};

use super::transcript::{TRANSCRIPT_FORMAT, TranscriptStore};

#[cfg(feature = "channels")]
pub(crate) fn open_existing_workspace_database(
    path: &Path,
    identity: &crate::workspace::WorkspaceIoIdentity,
) -> anyhow::Result<Option<SqliteDatabase>> {
    Ok(SqliteDatabase::open_existing_application_workspace(
        path,
        identity.host_generation(),
        identity.workspace_id(),
        &TRANSCRIPT_FORMAT,
    )?)
}

pub(crate) fn remove_closed_workspace_database(
    path: &Path,
    identity: &crate::workspace::WorkspaceIoIdentity,
) -> anyhow::Result<bool> {
    Ok(SqliteDatabase::remove_closed_application_workspace(
        path,
        identity.host_generation(),
        identity.workspace_id(),
        &TRANSCRIPT_FORMAT,
    )?)
}

pub(crate) fn conversation_store(
    database: SqliteDatabase,
) -> echo_agent::error::Result<Arc<dyn ConversationStore>> {
    require_workspace_schema(&database)?;
    Ok(Arc::new(TranscriptStore::for_owner(database)))
}

pub(crate) fn runtime_state_store(
    database: SqliteDatabase,
) -> echo_agent::error::Result<Arc<dyn RuntimeStateStore>> {
    require_workspace_schema(&database)?;
    Ok(Arc::new(
        TranscriptStore::for_owner(database).runtime_store()?,
    ))
}

fn require_workspace_schema(database: &SqliteDatabase) -> echo_agent::error::Result<()> {
    if !database.uses_application_schema(&TRANSCRIPT_FORMAT) {
        return Err(MemoryError::Unsupported(
            "workspace does not use the current Echo SQLite schema".into(),
        )
        .into());
    }
    Ok(())
}

/// Open the database for this immutable host identity, independent of UI focus
/// and project execution relinks. Accepted operations keep this exact owner.
pub(crate) fn open_workspace_database_in(
    state_root: &std::path::Path,
    identity: &crate::workspace::WorkspaceIoIdentity,
) -> anyhow::Result<SqliteDatabase> {
    echo_agent::utils::fs::create_dir_all_durable(state_root)?;
    open_workspace_database(
        &state_root.join("state.sqlite"),
        identity.host_generation(),
        identity.workspace_id(),
    )
}

pub(crate) fn open_workspace_database(
    path: &Path,
    generation: &str,
    workspace: &str,
) -> anyhow::Result<SqliteDatabase> {
    crate::state::business_schema::inspect_existing_run_component(path)?;
    Ok(SqliteDatabase::open_application(
        path,
        DatabaseKind::Workspace,
        generation,
        Some(workspace),
        &TRANSCRIPT_FORMAT,
    )?)
}

pub(crate) fn open_global_database_in(
    state_root: impl AsRef<std::path::Path>,
) -> anyhow::Result<SqliteDatabase> {
    let root = state_root.as_ref();
    open_workspace_database_in(root, &crate::workspace::WorkspaceIoIdentity::global(root))
}

/// The five application tables are separate from the Framework's core tables.
/// This creates only the current format; it never imports file authorities.
pub(crate) fn ensure_workspace_schema(database: &SqliteDatabase) -> anyhow::Result<()> {
    anyhow::ensure!(
        database.kind() == DatabaseKind::Workspace
            && database.workspace_id().is_some_and(|id| !id.is_empty()),
        "Echo projections require an identified workspace database"
    );
    crate::tasks::task_runtime::business_tables::ensure_task_runtime_schema(database)?;
    database
        .transaction_blocking(None, |connection| {
            connection
                .execute_batch(WORKSPACE_PROJECTION_DDL)
                .map_err(|error| {
                    echo_agent::error::ReactError::Other(format!(
                        "create workspace SQLite projections: {error}"
                    ))
                })?;
            Ok(())
        })
        .map_err(anyhow::Error::new)?;
    // Business tables are owned by their domain modules; this runs every
    // registered domain's idempotent `ensure_*_schema` in the same owner.
    crate::state::business_schema::ensure_business_schema(database)
}

pub(super) const WORKSPACE_PROJECTION_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_conversation_visibility (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    archived INTEGER NOT NULL CHECK (archived IN (0, 1)),
    epoch BLOB CHECK (epoch IS NULL OR (typeof(epoch) = 'blob' AND length(epoch) = 8)),
    transfer_content_id TEXT REFERENCES echo_agent_content_blob(content_id)
);
CREATE INDEX IF NOT EXISTS idx_visibility_archived ON echo_agent_conversation_visibility(archived, conversation_id);

CREATE TABLE IF NOT EXISTS echo_agent_internal_turn_receipt (
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation_visibility(conversation_id) ON DELETE CASCADE,
    epoch BLOB NOT NULL CHECK (typeof(epoch) = 'blob' AND length(epoch) = 8),
    delivery_id TEXT NOT NULL,
    start_index BLOB CHECK (start_index IS NULL OR (typeof(start_index) = 'blob' AND length(start_index) = 8)),
    instruction_digest TEXT,
    settled INTEGER NOT NULL CHECK (settled IN (0, 1)),
    PRIMARY KEY (conversation_id, epoch, delivery_id),
    CHECK (settled = 1 OR (start_index IS NOT NULL AND instruction_digest IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS idx_internal_turn_pending ON echo_agent_internal_turn_receipt(conversation_id, epoch, settled, delivery_id);

CREATE TABLE IF NOT EXISTS echo_agent_internal_turn_message (
    conversation_id TEXT NOT NULL,
    epoch BLOB NOT NULL CHECK (typeof(epoch) = 'blob' AND length(epoch) = 8),
    delivery_id TEXT NOT NULL,
    message_id INTEGER NOT NULL CHECK (message_id > 0),
    PRIMARY KEY (conversation_id, epoch, delivery_id, message_id),
    FOREIGN KEY (conversation_id, epoch, delivery_id)
        REFERENCES echo_agent_internal_turn_receipt(conversation_id, epoch, delivery_id) ON DELETE CASCADE,
    FOREIGN KEY (message_id, conversation_id)
        REFERENCES echo_agent_message(id, conversation_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_internal_turn_page ON echo_agent_internal_turn_message(conversation_id, epoch, message_id);

CREATE TABLE IF NOT EXISTS echo_agent_conversation_handoff (
    operation_id TEXT PRIMARY KEY,
    source_workspace_id TEXT NOT NULL,
    destination_workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    source_database_id TEXT NOT NULL,
    destination_database_id TEXT NOT NULL,
    source_epoch BLOB NOT NULL CHECK (typeof(source_epoch) = 'blob' AND length(source_epoch) = 8),
    phase TEXT NOT NULL CHECK (phase IN ('prepared', 'target_imported', 'source_retired')),
    completed INTEGER NOT NULL CHECK (completed IN (0, 1)),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    CHECK (completed = 0 OR phase = 'source_retired')
);
CREATE INDEX IF NOT EXISTS idx_handoff_pending ON echo_agent_conversation_handoff(completed, operation_id);
CREATE INDEX IF NOT EXISTS idx_handoff_source ON echo_agent_conversation_handoff(source_workspace_id, conversation_id, completed);
CREATE INDEX IF NOT EXISTS idx_handoff_destination ON echo_agent_conversation_handoff(destination_workspace_id, conversation_id, completed);

"#;

#[cfg(test)]
mod tests {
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
            ("TABLE", "echo_agent_tool_output_chunk"),
            ("INDEX", "idx_compact_dialogue"),
            ("INDEX", "idx_echo_checkpoint_message_target"),
            ("TRIGGER", "echo_agent_im_output_retire"),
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
    fn compact_workspace_uses_same_owner_for_discovery_and_validates_retirement()
    -> anyhow::Result<()> {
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
    fn app_open_rejects_retired_component_before_initializing_product_tables() -> anyhow::Result<()>
    {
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
            "SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('echo_agent_history_entry','echo_agent_task_run','echo_agent_chat_turn')",
            [], |row| row.get(0))?;
        assert_eq!(
            projections, 0,
            "unsupported existing components must be rejected before product initialization"
        );
        Ok(())
    }

    #[test]
    fn sqlite_workspace_owner_survives_project_relink_but_rejects_host_recreation()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut workspace: crate::workspace::Workspace = serde_json::from_value(
            serde_json::json!({
                "id":"identity-test","name":"Identity test","root":root.path(),"kind":{"type":"general"},
                "metadata":{"tags":[],"project_root_revision":1,"project_location":{"kind":"local","path":root.path()}},
                "created_at":"2026-11-13T00:00:00Z","last_active":"2026-11-13T00:00:00Z"
            }),
        )?;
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
        let database = SqliteDatabase::open_in_memory(
            DatabaseKind::Workspace,
            "schema-test",
            Some("workspace"),
        )?;
        ensure_workspace_schema(&database)?;
        ensure_workspace_schema(&database)?;
        database.read_blocking(None, |connection| {
            let count: i64 = connection
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name LIKE 'echo_agent_%'", [], |row| row.get(0))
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
                    .prepare("SELECT name, COALESCE(sql, '') FROM sqlite_schema WHERE type='table' AND name LIKE 'echo_agent_%' ORDER BY name")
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
}
