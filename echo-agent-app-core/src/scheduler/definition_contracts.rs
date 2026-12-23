//! 通过框架定义仓库和应用指定的产品表验证同一 SQLite 事务、退休与触发历史。
use super::{CronTask, CronTaskStatus, open_schedule_store, schedule_sqlite::SCHEDULE_TABLES};
use anyhow::{Context, Result};
use echo_agent::{
    agent::CancellationToken,
    scheduler::{
        CronTaskEdit, DefinitionChange, ExpectedDefinition, HostChange, ScheduleConfig,
        ScheduleOccurrenceDraft, ScheduleStore, SqliteDefinitionStore,
    },
    sqlite::{DatabaseKind, SqliteDatabase},
};

fn definitions(db: &SqliteDatabase) -> Result<SqliteDefinitionStore> {
    Ok(SqliteDefinitionStore::open_with_tables(
        db,
        "workspace",
        SCHEDULE_TABLES,
    )?)
}

fn apply(store: &SqliteDefinitionStore, change: DefinitionChange) -> Result<Option<CronTask>> {
    let receipt = store.compare_and_apply(change, &CancellationToken::new(), |_, _, _, _| {
        Ok((HostChange::Unchanged, ()))
    })?;
    assert!(receipt.changed);
    Ok(receipt.current)
}

fn database() -> Result<SqliteDatabase> {
    Ok(SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "definition-test",
        Some("workspace"),
    )?)
}

#[test]
fn definitions_share_schedule_rows_and_retirement_preserves_occurrence_history() -> Result<()> {
    let db = database()?;
    let store = definitions(&db)?;
    let occurrences = open_schedule_store(&db, "workspace")?.with_authoritative_definitions();
    let first = apply(
        &store,
        DefinitionChange::Create(CronTask::new("first", "0 9 * * *", "source")),
    )?
    .context("missing first")?;
    let config = occurrences
        .load_schedule(&first.id)?
        .context("missing row")?;
    assert_eq!(config.payload, serde_json::to_value(&first)?);
    let draft = ScheduleOccurrenceDraft {
        schedule_id: first.id.clone(),
        generation: first.definition_id.clone(),
        scheduled_at: chrono::Utc::now(),
        occurrence_id: None,
        payload: serde_json::json!({"task":first}),
    };
    assert!(occurrences.admit_occurrence(&draft)?.was_enqueued());
    let disabled = apply(
        &store,
        DefinitionChange::Update {
            expected: ExpectedDefinition::from_task(&first),
            edit: None,
            status: Some(CronTaskStatus::Disabled),
        },
    )?
    .context("lost disabled definition")?;
    assert_eq!(disabled.control_revision, 1);
    assert!(
        !occurrences
            .load_schedule(&first.id)?
            .context("missing control")?
            .enabled
    );
    assert!(occurrences.store_schedule(&config).is_err());
    let edited = apply(
        &store,
        DefinitionChange::Update {
            expected: ExpectedDefinition::from_task(&disabled),
            edit: Some(CronTaskEdit {
                name: "edited".into(),
                cron_expr: "5 9 * * *".into(),
                prompt: "next".into(),
                timezone: None,
                metadata: None,
            }),
            status: None,
        },
    )?
    .context("lost edit")?;
    assert_ne!(edited.definition_id, first.definition_id);
    assert!(
        apply(
            &store,
            DefinitionChange::Retire(ExpectedDefinition::from_task(&edited))
        )?
        .is_none()
    );
    let reopened = definitions(&db)?;
    assert!(reopened.list()?.is_empty());
    assert!(occurrences.load_schedule(&first.id)?.is_none());
    assert_eq!(occurrences.occurrence_history(0, 8)?.len(), 1);
    assert!(occurrences.store_schedule(&config).is_err());
    let replacement =
        apply(&reopened, DefinitionChange::Create(first.clone()))?.context("lost replacement")?;
    assert_ne!(replacement.definition_id, edited.definition_id);
    assert_ne!(replacement.definition_id, first.definition_id);
    assert!(replacement.control_revision > edited.control_revision);
    db.read_blocking(None,|connection|{
        let counts:(i64,i64)=connection.query_row(
            "SELECT (SELECT count(*) FROM echo_product_schedule),(SELECT count(*) FROM sqlite_schema WHERE name IN ('echo_agent_memory_kv','echo_agent_schedule','echo_agent_delivery'))",
            [],|row|Ok((row.get(0)?,row.get(1)?))).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(counts,(1,0));
        Ok(())
    })?;
    Ok(())
}

#[test]
fn definition_batch_failure_rolls_back_each_row_and_its_content() -> Result<()> {
    let db = database()?;
    let store = definitions(&db)?;
    for id in ["a", "b"] {
        let mut task = CronTask::new(id, "0 9 * * *", id);
        task.id = id.into();
        apply(&store, DefinitionChange::Create(task))?.context("missing inserted definition")?;
    }
    let original = store.list()?;
    let bytes = || {
        db.read_blocking(None, |tx| {
            tx.query_row(
                "SELECT count(*),sum(byte_length) FROM echo_agent_content_blob",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })
    };
    let before = bytes()?;
    let batch = || {
        original
            .iter()
            .map(|task| DefinitionChange::Update {
                expected: ExpectedDefinition::from_task(task),
                status: Some(CronTaskStatus::Disabled),
                edit: None,
            })
            .collect::<Vec<_>>()
    };
    db.transaction_blocking(None,|tx|tx.execute_batch("CREATE TRIGGER reject_second BEFORE UPDATE ON echo_product_schedule WHEN NEW.schedule_id='b' BEGIN SELECT RAISE(ABORT,'injected second definition failure'); END;").map_err(|e|echo_agent::error::ReactError::Other(e.to_string())))?;
    let error = store
        .compare_and_apply_batch(batch(), &CancellationToken::new())
        .err()
        .context("accepted broken batch")?;
    assert!(
        error
            .to_string()
            .contains("injected second definition failure"),
        "{error}"
    );
    assert_eq!(store.list()?, original);
    assert_eq!(bytes()?, before);
    db.transaction_blocking(None, |tx| {
        tx.execute_batch("DROP TRIGGER reject_second")
            .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))
    })?;
    assert_eq!(
        store
            .compare_and_apply_batch(batch(), &CancellationToken::new())?
            .len(),
        2
    );
    assert!(
        store
            .list()?
            .iter()
            .all(|task| task.status == CronTaskStatus::Disabled)
    );
    assert!(
        store
            .compare_and_apply_batch(batch(), &CancellationToken::new())
            .is_err()
    );
    Ok(())
}

#[test]
fn old_same_root_definition_file_is_not_read_or_adopted() -> Result<()> {
    let root = tempfile::tempdir()?;
    let stale = root.path().join("scheduler/tasks.json");
    std::fs::create_dir(root.path().join("scheduler"))?;
    std::fs::write(&stale, b"{not a current definition file")?;
    let db = SqliteDatabase::open_workspace_core(
        root.path().join("state.sqlite"),
        "fresh-definition-test",
        "workspace",
    )?;
    assert!(definitions(&db)?.list()?.is_empty());
    assert_eq!(std::fs::read(&stale)?, b"{not a current definition file");
    Ok(())
}

#[test]
fn stale_cache_cannot_replace_callback_summary_or_its_due_time() -> Result<()> {
    let db = database()?;
    let store = definitions(&db)?;
    let occurrences = open_schedule_store(&db, "workspace")?.with_authoritative_definitions();
    let first = apply(
        &store,
        DefinitionChange::Create(CronTask::new("summary", "0 9 * * *", "source")),
    )?
    .context("missing definition")?;
    let mut stale = occurrences
        .load_schedule(&first.id)?
        .context("missing row")?;
    store.update_last_run(&first, "committed summary")?;
    let current = occurrences
        .load_schedule(&first.id)?
        .context("missing summary")?;
    stale.next_due_at = Some(chrono::Utc::now() - chrono::Duration::days(1));
    occurrences.store_schedule(&stale)?;
    assert_eq!(occurrences.load_schedule(&first.id)?, Some(current));
    let latest = store.load(&first.id)?.context("missing current")?;
    assert_eq!(latest.last_result.as_deref(), Some("committed summary"));
    let no_due = ScheduleConfig::for_task(&latest, latest.control_revision, None)?;
    occurrences.store_schedule(&no_due)?;
    assert!(
        occurrences
            .load_schedule(&first.id)?
            .and_then(|row| row.next_due_at)
            .is_some()
    );
    Ok(())
}
