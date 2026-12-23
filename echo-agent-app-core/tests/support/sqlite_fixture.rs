//! 使用真实应用格式创建合成库。工具投影、恢复和分块由原生产读写者完成。
use echo_agent::{error::ReactError, sqlite::SqliteDatabase};

pub fn workspace_database(
    path: &std::path::Path,
) -> Result<SqliteDatabase, Box<dyn std::error::Error>> {
    Ok(echo_agent_app_core::api::state::TranscriptStore::open(
        path,
        "tool-execution-test-generation",
        "workspace-1",
    )?
    .database()
    .clone())
}

pub fn sqlite_failure(error: echo_agent::sqlite::rusqlite::Error) -> ReactError {
    ReactError::Other(error.to_string())
}

pub fn count_rows(database: &SqliteDatabase, sql: &str) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(database.read_blocking(None, |connection| {
        connection
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .map_err(sqlite_failure)
    })?)
}
