//! Echo's thin adapter from the existing cron definition contract to rows.
//!
//! `CronTaskStore` still owns definition validation and mutation rules. Its
//! one aggregate Store value is only the interface shape: this adapter never
//! persists that aggregate. Each current definition is the same schedule row
//! queried by the due/occurrence store, and removal retires that row while its
//! occurrence foreign keys retain their original target.

use super::{CronTask, CronTaskStatus};
use echo_agent::error::{MemoryError, ReactError, Result};
use echo_agent::memory::{Store, StoreItem};
use echo_agent::scheduler::definition_generation;
use echo_agent::sqlite::rusqlite::{Connection, Transaction, params};
use echo_agent::sqlite::{
    CODEC_JSON, SqliteDatabase, decode_sequence, encode_sequence, get_content, put_json,
};
use futures::future::BoxFuture;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

const NAMESPACE: &[&str] = &["scheduler", "cron_tasks"];
const KEY: &str = "all_cron_tasks";

#[derive(Clone)]
pub struct SqliteCronDefinitionStore {
    database: SqliteDatabase,
    scope_id: String,
}

fn invalid(message: impl std::fmt::Display) -> ReactError {
    MemoryError::TransientNoCommit(message.to_string()).into()
}

fn check_address(namespace: &[&str], key: &str) -> Result<()> {
    if namespace != NAMESPACE || key != KEY {
        return Err(MemoryError::Unsupported(
            "cron definition adapter only accepts its typed aggregate address".to_string(),
        )
        .into());
    }
    Ok(())
}

impl SqliteCronDefinitionStore {
    pub fn new(database: SqliteDatabase, scope_id: impl Into<String>) -> Result<Self> {
        let scope_id = scope_id.into();
        if scope_id.is_empty() {
            return Err(invalid("cron definition scope is empty"));
        }
        super::ensure_schedule_schema(&database).map_err(invalid)?;
        Ok(Self { database, scope_id })
    }

    pub fn for_database(database: SqliteDatabase) -> Result<Self> {
        let scope = crate::state::business_schema::business_scope_id(&database);
        Self::new(database, scope)
    }

    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    fn load(connection: &Connection, scope_id: &str) -> Result<Vec<CronTask>> {
        let mut statement = connection.prepare("SELECT schedule_id,generation,revision,enabled,payload_content_id FROM echo_agent_schedule WHERE scope_id=?1 AND retired=0 ORDER BY schedule_id").map_err(invalid)?;
        let mut rows = statement.query([scope_id]).map_err(invalid)?;
        let mut tasks = Vec::new();
        while let Some(row) = rows.next().map_err(invalid)? {
            let id: String = row.get(0).map_err(invalid)?;
            let generation: String = row.get(1).map_err(invalid)?;
            let revision: Vec<u8> = row.get(2).map_err(invalid)?;
            let enabled: bool = row.get(3).map_err(invalid)?;
            let content_id: String = row.get(4).map_err(invalid)?;
            let (codec, bytes) = get_content(connection, &content_id)?
                .ok_or_else(|| invalid("cron definition content is missing"))?;
            if codec != CODEC_JSON {
                return Err(invalid("cron definition has an unsupported content codec"));
            }
            let mut task: CronTask = serde_json::from_slice(&bytes).map_err(invalid)?;
            if task.id != id || definition_generation(&task) != generation {
                return Err(invalid(
                    "cron definition payload belongs to another identity",
                ));
            }
            // Indexed current columns are the control authority, including
            // writes made through ScheduleStore's compare-and-set API.
            task.control_revision = decode_sequence(&revision)?;
            task.status = if enabled {
                CronTaskStatus::Enabled
            } else {
                CronTaskStatus::Disabled
            };
            tasks.push(task);
        }
        Ok(tasks)
    }

    fn save(transaction: &Transaction<'_>, scope_id: &str, tasks: &[CronTask]) -> Result<()> {
        let current: BTreeMap<String, CronTask> = Self::load(transaction, scope_id)?
            .into_iter()
            .map(|task| (task.id.clone(), task))
            .collect();
        let mut ids = HashSet::new();
        for task in tasks {
            if task.id.is_empty() || !ids.insert(task.id.as_str()) {
                return Err(invalid(
                    "cron definition list contains an empty or duplicate identity",
                ));
            }
            if let Some(previous) = current.get(&task.id) {
                if previous == task {
                    continue;
                }
                if task.control_revision < previous.control_revision {
                    return Err(invalid("cron definition control revision is stale"));
                }
                if task.control_revision == previous.control_revision {
                    let mut expected = previous.clone();
                    expected.last_run_at = task.last_run_at.clone();
                    expected.last_result = task.last_result.clone();
                    if expected != *task {
                        return Err(invalid(
                            "same-revision cron definition change is not a callback summary",
                        ));
                    }
                } else if previous.control_revision.checked_add(1) != Some(task.control_revision) {
                    return Err(invalid(
                        "cron definition revision skipped its current predecessor",
                    ));
                }
            }
            let generation = definition_generation(task);
            let content_id = put_json(transaction, CODEC_JSON, task)?;
            let due = if task.status == CronTaskStatus::Enabled {
                task.next_run()
                    .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
            } else {
                None
            };
            transaction.execute("INSERT INTO echo_agent_schedule
                (scope_id,schedule_id,generation,revision,enabled,retired,next_due_at,payload_content_id)
                VALUES (?1,?2,?3,?4,?5,0,?6,?7)
                ON CONFLICT(scope_id,schedule_id) DO UPDATE SET
                    generation=excluded.generation,revision=excluded.revision,enabled=excluded.enabled,
                    retired=0,next_due_at=excluded.next_due_at,payload_content_id=excluded.payload_content_id",
                params![scope_id,task.id,generation,encode_sequence(task.control_revision).as_slice(),task.status==CronTaskStatus::Enabled,due,content_id]).map_err(invalid)?;
        }
        for (id, previous) in &current {
            if ids.contains(id.as_str()) {
                continue;
            }
            let revision = previous
                .control_revision
                .checked_add(1)
                .ok_or_else(|| invalid("cron retirement revision exhausted"))?;
            transaction.execute("UPDATE echo_agent_schedule SET retired=1,enabled=0,next_due_at=NULL,revision=?1 WHERE scope_id=?2 AND schedule_id=?3", params![encode_sequence(revision).as_slice(),scope_id,id]).map_err(invalid)?;
        }
        Ok(())
    }
}

impl Store for SqliteCronDefinitionStore {
    fn put<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
        value: Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            check_address(namespace, key)?;
            let tasks: Vec<CronTask> = match value {
                Value::String(value) => serde_json::from_str(&value).map_err(invalid)?,
                value => serde_json::from_value(value).map_err(invalid)?,
            };
            let scope = self.scope_id.clone();
            self.database
                .transaction(None, move |transaction| {
                    Self::save(transaction, &scope, &tasks)
                })
                .await
        })
    }

    fn get<'a>(
        &'a self,
        namespace: &'a [&'a str],
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<StoreItem>>> {
        Box::pin(async move {
            check_address(namespace, key)?;
            let scope = self.scope_id.clone();
            let tasks = self
                .database
                .read(None, move |connection| Self::load(connection, &scope))
                .await?;
            let value = serde_json::to_value(tasks).map_err(invalid)?;
            Ok(Some(StoreItem::new(
                NAMESPACE.iter().map(|part| (*part).to_string()).collect(),
                KEY.to_string(),
                value,
            )))
        })
    }

    fn search<'a>(
        &'a self,
        namespace: &'a [&'a str],
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
        Box::pin(async move {
            let item = self.get(namespace, KEY).await?;
            Ok(item
                .filter(|item| limit > 0 && item.value.to_string().contains(query))
                .into_iter()
                .collect())
        })
    }

    fn delete<'a>(&'a self, namespace: &'a [&'a str], key: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            check_address(namespace, key)?;
            let scope = self.scope_id.clone();
            self.database
                .transaction(None, move |transaction| {
                    let current = Self::load(transaction, &scope)?;
                    Self::save(transaction, &scope, &[])?;
                    Ok(!current.is_empty())
                })
                .await
        })
    }

    fn list_namespaces<'a>(
        &'a self,
        prefix: Option<&'a [&'a str]>,
    ) -> BoxFuture<'a, Result<Vec<Vec<String>>>> {
        Box::pin(async move {
            if prefix.is_some_and(|prefix| !NAMESPACE.starts_with(prefix)) {
                return Ok(Vec::new());
            }
            Ok(vec![
                NAMESPACE.iter().map(|part| (*part).to_string()).collect(),
            ])
        })
    }

    fn list<'a>(&'a self, namespace: &'a [&'a str]) -> BoxFuture<'a, Result<Vec<StoreItem>>> {
        Box::pin(async move { Ok(self.get(namespace, KEY).await?.into_iter().collect()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::{CronTaskStore, open_schedule_store};
    use echo_agent::scheduler::{
        CronTaskEdit, ScheduleConfig, ScheduleOccurrenceDraft, ScheduleStore,
    };
    use echo_agent::sqlite::DatabaseKind;
    use std::sync::Arc;

    fn database() -> anyhow::Result<SqliteDatabase> {
        Ok(SqliteDatabase::open_in_memory_core(
            DatabaseKind::Workspace,
            "definition-test",
            Some("workspace"),
        )?)
    }

    #[tokio::test]
    async fn definitions_share_schedule_rows_and_retirement_preserves_occurrence_history()
    -> anyhow::Result<()> {
        let database = database()?;
        let backend = Arc::new(SqliteCronDefinitionStore::new(
            database.clone(),
            "workspace",
        )?);
        let definitions = CronTaskStore::from_store(backend.clone());
        let occurrences =
            open_schedule_store(&database, "workspace")?.with_authoritative_definitions();
        let first = definitions
            .add(CronTask::new("first", "0 9 * * *", "source"))
            .await?;
        let config = occurrences
            .load_schedule(&first.id)?
            .ok_or_else(|| anyhow::anyhow!("missing definition row"))?;
        assert_eq!(config.payload, serde_json::to_value(&first)?);
        let draft = ScheduleOccurrenceDraft {
            schedule_id: first.id.clone(),
            generation: first.definition_id.clone(),
            scheduled_at: chrono::Utc::now(),
            occurrence_id: None,
            payload: serde_json::json!({"task": first}),
        };
        occurrences.admit_occurrence(&draft)?;
        assert!(
            definitions
                .set_status(&first.id, CronTaskStatus::Disabled)
                .await?
        );
        let disabled = definitions
            .get(&first.id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing disabled definition"))?;
        assert_eq!(disabled.control_revision, 1);
        assert!(
            !occurrences
                .load_schedule(&first.id)?
                .ok_or_else(|| anyhow::anyhow!("missing current control"))?
                .enabled
        );
        assert!(
            occurrences.store_schedule(&config).is_err(),
            "a cached pre-disable row must not overwrite current control"
        );
        let edited = definitions
            .edit(
                &disabled,
                CronTaskEdit {
                    name: "edited".to_string(),
                    cron_expr: "5 9 * * *".to_string(),
                    prompt: "next".to_string(),
                    timezone: None,
                    metadata: None,
                },
            )
            .await?;
        assert_ne!(edited.definition_id, first.definition_id);
        assert!(definitions.remove_exact(&first.id).await?);
        let reopened = CronTaskStore::from_store(Arc::new(SqliteCronDefinitionStore::new(
            database.clone(),
            "workspace",
        )?));
        assert!(reopened.load_all().await?.is_empty());
        assert!(occurrences.load_schedule(&first.id)?.is_none());
        assert_eq!(occurrences.occurrence_history(0, 8)?.len(), 1);
        assert!(
            occurrences.store_schedule(&config).is_err(),
            "retired generation stays retired after stale cache sync"
        );
        let replacement = reopened.add(first.clone()).await?;
        assert_ne!(replacement.definition_id, edited.definition_id);
        assert_ne!(replacement.definition_id, first.definition_id);
        let counts: (i64, i64) = database.read_blocking(None, |connection| {
            connection.query_row("SELECT (SELECT count(*) FROM echo_agent_schedule),(SELECT count(*) FROM sqlite_schema WHERE name='echo_agent_memory_kv')", [], |row| Ok((row.get(0)?, row.get(1)?))).map_err(invalid)
        })?;
        assert_eq!(
            counts,
            (1, 0),
            "definition state is per schedule row, never an aggregate KV blob"
        );
        Ok(())
    }

    #[tokio::test]
    async fn definition_batch_failure_rolls_back_each_row_and_its_content() -> anyhow::Result<()> {
        let database = database()?;
        let backend = Arc::new(SqliteCronDefinitionStore::new(
            database.clone(),
            "workspace",
        )?);
        let definitions = CronTaskStore::from_store(backend.clone());
        let mut a = CronTask::new("a", "0 9 * * *", "first");
        a.id = "a".to_string();
        let mut b = CronTask::new("b", "0 9 * * *", "second");
        b.id = "b".to_string();
        definitions.add(a).await?;
        definitions.add(b).await?;
        let original = definitions.load_all().await?;
        let before: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(invalid)
        })?;
        database.transaction_blocking(None, |transaction| transaction.execute_batch("CREATE TRIGGER reject_second BEFORE UPDATE ON echo_agent_schedule WHEN NEW.schedule_id='b' BEGIN SELECT RAISE(ABORT,'injected second definition failure'); END;").map_err(invalid))?;
        let mut changed = original.clone();
        for task in &mut changed {
            task.status = CronTaskStatus::Disabled;
            task.control_revision = task.control_revision.saturating_add(1);
        }
        assert!(
            backend
                .put(NAMESPACE, KEY, serde_json::to_value(changed)?)
                .await
                .is_err()
        );
        assert_eq!(definitions.load_all().await?, original);
        let after: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM echo_agent_content_blob", [], |row| {
                    row.get(0)
                })
                .map_err(invalid)
        })?;
        assert_eq!(before, after);
        Ok(())
    }

    #[tokio::test]
    async fn old_same_root_definition_file_is_not_read_or_adopted() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let stale = directory.path().join("scheduler/tasks.json");
        std::fs::create_dir_all(
            stale
                .parent()
                .ok_or_else(|| anyhow::anyhow!("missing fixture parent"))?,
        )?;
        std::fs::write(&stale, b"{not a current definition file")?;
        let database = SqliteDatabase::open_workspace_core(
            directory.path().join("state.sqlite"),
            "fresh-definition-test",
            "workspace",
        )?;
        let definitions =
            CronTaskStore::from_store(Arc::new(SqliteCronDefinitionStore::for_database(database)?));
        assert!(definitions.load_all().await?.is_empty());
        assert_eq!(std::fs::read(&stale)?, b"{not a current definition file");
        Ok(())
    }

    #[tokio::test]
    async fn stale_cache_cannot_replace_callback_summary_or_its_due_time() -> anyhow::Result<()> {
        let database = database()?;
        let definitions = CronTaskStore::from_store(Arc::new(SqliteCronDefinitionStore::new(
            database.clone(),
            "workspace",
        )?));
        let occurrences =
            open_schedule_store(&database, "workspace")?.with_authoritative_definitions();
        let first = definitions
            .add(CronTask::new("summary", "0 9 * * *", "source"))
            .await?;
        let stale = occurrences
            .load_schedule(&first.id)?
            .ok_or_else(|| anyhow::anyhow!("missing row"))?;
        definitions
            .update_last_run(&first.id, "committed summary")
            .await?;
        let current = occurrences
            .load_schedule(&first.id)?
            .ok_or_else(|| anyhow::anyhow!("missing summary"))?;
        let mut stale_config = stale;
        stale_config.next_due_at = Some(chrono::Utc::now() - chrono::Duration::days(1));
        occurrences.store_schedule(&stale_config)?;
        assert_eq!(occurrences.load_schedule(&first.id)?, Some(current));
        let latest = definitions
            .get(&first.id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing latest"))?;
        assert_eq!(latest.last_result.as_deref(), Some("committed summary"));
        let no_due = ScheduleConfig::for_task(&latest, latest.control_revision, None)?;
        occurrences.store_schedule(&no_due)?;
        assert!(
            occurrences
                .load_schedule(&first.id)?
                .and_then(|row| row.next_due_at)
                .is_some(),
            "admission must not clear the already indexed next due time"
        );
        Ok(())
    }
}
