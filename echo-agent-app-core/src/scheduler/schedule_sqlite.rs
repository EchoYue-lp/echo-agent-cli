//! Echo composition adapter for the framework's generic SQLite schedule store.
//!
//! The DDL, delivery-backed admission/claim/settlement and all reusable tests
//! live in `echo_agent`. Echo only injects its database-owned business scope;
//! there is no second SQLite scheduler store here.

use echo_agent::sqlite::SqliteDatabase;

pub use echo_agent::scheduler::{
    SCHEDULE_DDL, SqliteScheduleStore, ensure_schedule_schema, open_schedule_store,
};

/// Open the generic schedule store for Echo's database-owned business scope.
///
/// Workspace databases use the workspace id and the user-level database uses
/// the constant `user`; the generic framework store never guesses that scope.
pub fn open_business_schedule_store(
    database: &SqliteDatabase,
) -> anyhow::Result<SqliteScheduleStore> {
    open_schedule_store(
        database,
        crate::state::business_schema::business_scope_id(database),
    )
    .map_err(anyhow::Error::new)
}
