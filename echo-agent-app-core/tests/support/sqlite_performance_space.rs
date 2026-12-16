use anyhow::{Result, ensure};
use echo_agent::{error::ReactError, sqlite::SqliteDatabase};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

fn optional_file_size(path: &Path) -> io::Result<Option<u64>> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata.len())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn sqlite_error(error: echo_agent::sqlite::rusqlite::Error) -> ReactError {
    ReactError::Other(format!("SQLite performance space sample: {error}"))
}

fn nonnegative(value: i64, field: &str) -> Result<u64, ReactError> {
    u64::try_from(value)
        .map_err(|error| ReactError::Other(format!("invalid SQLite {field}: {error}")))
}

pub(super) fn measure(
    database: &SqliteDatabase,
    fixture: &Path,
    uploads: &Path,
    artifacts: &Path,
    external_input: Option<&Path>,
    evidence: Option<&Path>,
) -> Result<Value> {
    let fixture = fixture.canonicalize()?;
    let database_path = database.path();
    ensure!(
        database_path.starts_with(&fixture),
        "SQLite file is outside the fixture"
    );
    let sidecar = |suffix: &str| {
        let mut path = database_path.as_os_str().to_os_string();
        path.push(suffix);
        PathBuf::from(path)
    };
    let wal = sidecar("-wal");
    let shm = sidecar("-shm");
    let database_bytes = fs::metadata(database_path)?.len();
    let wal_size = optional_file_size(&wal)?;
    let shm_size = optional_file_size(&shm)?;
    let sqlite = database.read_blocking(None, |connection| {
        let page_size = connection
            .query_row("PRAGMA main.page_size", [], |row| row.get(0))
            .map_err(sqlite_error)?;
        let page_count = connection
            .query_row("PRAGMA main.page_count", [], |row| row.get(0))
            .map_err(sqlite_error)?;
        let page_size = nonnegative(page_size, "page size")?;
        let page_count = nonnegative(page_count, "page count")?;
        let mut statement = connection
            .prepare(
                "SELECT d.name, SUM(d.pgsize), COALESCE(s.type = 'index', 0)
             FROM dbstat AS d LEFT JOIN main.sqlite_schema AS s ON s.name = d.name
             WHERE d.schema = 'main' GROUP BY d.name ORDER BY d.name",
            )
            .map_err(sqlite_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .map_err(sqlite_error)?;
        let mut table_and_index_bytes = serde_json::Map::new();
        let mut index_bytes_by_name = serde_json::Map::new();
        let mut index_bytes = 0_u64;
        for row in rows {
            let (name, bytes, is_index) = row.map_err(sqlite_error)?;
            let bytes = nonnegative(bytes, "B-tree size")?;
            if is_index {
                index_bytes_by_name.insert(name.clone(), json!(bytes));
                index_bytes += bytes;
            }
            table_and_index_bytes.insert(name, json!(bytes));
        }
        Ok(json!({
            "page_size": page_size, "page_count": page_count,
            "dbstat_available": true,
            "table_and_index_bytes": table_and_index_bytes,
            "index_bytes_by_name": index_bytes_by_name, "index_bytes": index_bytes,
        }))
    })?;

    let external_input = external_input.map(Path::canonicalize).transpose()?;
    let evidence = evidence.map(Path::canonicalize).transpose()?;
    let user_inputs = artifacts.join("user-input");
    let mut attachment_bytes = 0;
    let mut user_input_bytes = 0;
    let mut tool_output_bytes = 0;
    let mut external_files_bytes = 0;
    let mut evidence_files_bytes = 0;
    let mut other_files_bytes = 0;
    let mut directories: Vec<PathBuf> = vec![fixture];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                directories.push(path);
            } else if file_type.is_file() && path != database_path && path != wal && path != shm {
                let bytes = entry.metadata()?.len();
                if path.starts_with(uploads) {
                    attachment_bytes += bytes;
                } else if path.starts_with(&user_inputs) {
                    user_input_bytes += bytes;
                } else if path.starts_with(artifacts) {
                    tool_output_bytes += bytes;
                } else if external_input.as_deref() == Some(path.as_path()) {
                    external_files_bytes += bytes;
                } else if evidence
                    .as_deref()
                    .is_some_and(|root| path.starts_with(root))
                {
                    evidence_files_bytes += bytes;
                } else {
                    other_files_bytes += bytes;
                }
            }
        }
    }
    Ok(json!({
        "database_bytes": database_bytes, "wal_bytes": wal_size.unwrap_or(0),
        "wal_present": wal_size.is_some(), "shm_bytes": shm_size.unwrap_or(0),
        "shm_present": shm_size.is_some(), "sqlite": sqlite,
        "managed_files_bytes": attachment_bytes + user_input_bytes + tool_output_bytes,
        "attachment_bytes": attachment_bytes, "user_input_bytes": user_input_bytes,
        "tool_output_bytes": tool_output_bytes,
        "external_files_bytes": external_files_bytes,
        "evidence_files_bytes": evidence_files_bytes, "other_fixture_files_bytes": other_files_bytes,
        "scope": "logical file lengths inside the isolated fixture; SQLite page sizes include main-schema B-tree allocation, and indexes are the sqlite_schema index objects; symlinks and unrelated external roots are excluded",
    }))
}
