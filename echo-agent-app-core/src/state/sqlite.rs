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
    // 独立框架 ConversationStore 的消息由其原格式持有。只调整产品投影的外键目标。
    let projections = if database.uses_application_schema(&TRANSCRIPT_FORMAT) {
        std::borrow::Cow::Borrowed(WORKSPACE_PROJECTION_DDL)
    } else {
        std::borrow::Cow::Owned(
            WORKSPACE_PROJECTION_DDL
                .replace(
                    "REFERENCES echo_product_conversation(",
                    "REFERENCES echo_agent_conversation(",
                )
                .replace(
                    "REFERENCES echo_product_message(",
                    "REFERENCES echo_agent_message(",
                ),
        )
    };
    database
        .transaction_blocking(None, |connection| {
            connection.execute_batch(&projections).map_err(|error| {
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
CREATE TABLE IF NOT EXISTS echo_product_conversation_visibility (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_product_conversation(conversation_id) ON DELETE CASCADE,
    archived INTEGER NOT NULL CHECK (archived IN (0, 1)),
    epoch BLOB CHECK (epoch IS NULL OR (typeof(epoch) = 'blob' AND length(epoch) = 8)),
    transfer_content_id TEXT REFERENCES echo_agent_content_blob(content_id)
);
CREATE INDEX IF NOT EXISTS idx_visibility_archived ON echo_product_conversation_visibility(archived, conversation_id);

CREATE TABLE IF NOT EXISTS echo_product_internal_turn_receipt (
    conversation_id TEXT NOT NULL REFERENCES echo_product_conversation_visibility(conversation_id) ON DELETE CASCADE,
    epoch BLOB NOT NULL CHECK (typeof(epoch) = 'blob' AND length(epoch) = 8),
    delivery_id TEXT NOT NULL,
    start_index BLOB CHECK (start_index IS NULL OR (typeof(start_index) = 'blob' AND length(start_index) = 8)),
    instruction_digest TEXT,
    settled INTEGER NOT NULL CHECK (settled IN (0, 1)),
    PRIMARY KEY (conversation_id, epoch, delivery_id),
    CHECK (settled = 1 OR (start_index IS NOT NULL AND instruction_digest IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS idx_internal_turn_pending ON echo_product_internal_turn_receipt(conversation_id, epoch, settled, delivery_id);

CREATE TABLE IF NOT EXISTS echo_product_internal_turn_message (
    conversation_id TEXT NOT NULL,
    epoch BLOB NOT NULL CHECK (typeof(epoch) = 'blob' AND length(epoch) = 8),
    delivery_id TEXT NOT NULL,
    message_id INTEGER NOT NULL CHECK (message_id > 0),
    PRIMARY KEY (conversation_id, epoch, delivery_id, message_id),
    FOREIGN KEY (conversation_id, epoch, delivery_id)
        REFERENCES echo_product_internal_turn_receipt(conversation_id, epoch, delivery_id) ON DELETE CASCADE,
    FOREIGN KEY (message_id, conversation_id)
        REFERENCES echo_product_message(id, conversation_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_internal_turn_page ON echo_product_internal_turn_message(conversation_id, epoch, message_id);

CREATE TABLE IF NOT EXISTS echo_product_conversation_handoff (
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
CREATE INDEX IF NOT EXISTS idx_handoff_pending ON echo_product_conversation_handoff(completed, operation_id);
CREATE INDEX IF NOT EXISTS idx_handoff_source ON echo_product_conversation_handoff(source_workspace_id, conversation_id, completed);
CREATE INDEX IF NOT EXISTS idx_handoff_destination ON echo_product_conversation_handoff(destination_workspace_id, conversation_id, completed);

"#;

#[cfg(test)]
mod tests;
