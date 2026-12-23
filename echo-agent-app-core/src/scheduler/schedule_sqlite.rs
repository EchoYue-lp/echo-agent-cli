//! Echo composition adapter for the framework's generic SQLite schedule store.
//!
//! The DDL, delivery-backed admission/claim/settlement and all reusable tests
//! live in `echo_agent`. Echo only injects its database-owned business scope;
//! there is no second SQLite scheduler store here.

use echo_agent::sqlite::SqliteDatabase;

pub use echo_agent::scheduler::SqliteScheduleStore;
use echo_agent::{delivery::SqliteDeliveryTables, scheduler::SqliteScheduleTables};

/// 在产品数据库中，所有通知来源共用同一组投递表和原始尝试。
pub const NOTIFICATION_TABLES: SqliteDeliveryTables = SqliteDeliveryTables::new(
    "echo_product_notification_obligation",
    "echo_product_notification_attempt",
);
pub(crate) const SCHEDULE_TABLES: SqliteScheduleTables = SqliteScheduleTables::new(
    "echo_product_schedule",
    "echo_product_occurrence",
    NOTIFICATION_TABLES,
);

pub fn ensure_schedule_schema(database: &SqliteDatabase) -> echo_agent::error::Result<()> {
    SCHEDULE_TABLES.ensure(database)
}

pub fn open_schedule_store(
    database: &SqliteDatabase,
    scope_id: impl Into<String>,
) -> echo_agent::error::Result<SqliteScheduleStore> {
    SqliteScheduleStore::open(database, scope_id, SCHEDULE_TABLES)
}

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
