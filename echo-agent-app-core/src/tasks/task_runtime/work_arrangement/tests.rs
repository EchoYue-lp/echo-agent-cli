use super::super::{AttendedMode, DomainProfile};
use super::*;
use echo_agent::sqlite::DatabaseKind;

pub(super) fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>)> {
    let database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "ordinary-work-generation",
        Some("ordinary-work-scope"),
    )?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "ordinary-work-scope",
    )?);
    for (id, conversation_id) in [
        ("parent-one", "conversation-parent-one"),
        ("parent-one-followup", "conversation-parent-one"),
        ("parent-two", "conversation-parent-two"),
    ] {
        runtime.create_run(
            id,
            "ordinary-work-scope",
            conversation_id,
            "message",
            DomainProfile::General,
            "ordinary user goal",
            "chat",
            AttendedMode::Attended,
        )?;
    }
    Ok((database, runtime))
}

#[test]
fn main_agent_todo_progress_never_creates_dag_or_completes_run() -> Result<()> {
    let (_, runtime) = fixture()?;
    let store =
        WorkArrangementStore::bind(runtime.clone(), "parent-one", "ordinary-work-generation")?;
    let before = runtime
        .get_run("parent-one")?
        .ok_or_else(|| anyhow::anyhow!("missing fixture run"))?;
    let created = store.update(
        WorkTodoInput {
            todo_id: "research".into(),
            content: "主模型自己完成🌿".into(),
            status: WorkTodoStatus::Pending,
        },
        0,
    )?;
    let done = store.update(
        WorkTodoInput {
            status: WorkTodoStatus::Completed,
            ..created.item
        },
        created.revision,
    )?;
    assert_eq!(done.item.status, WorkTodoStatus::Completed);
    assert_eq!(
        serde_json::to_value(&done)?
            .get("revision")
            .and_then(serde_json::Value::as_str),
        Some("2")
    );
    let after = runtime
        .get_run("parent-one")?
        .ok_or_else(|| anyhow::anyhow!("missing fixture run"))?;
    assert_eq!(before.status, after.status);
    assert!(serde_json::to_value(&after)?.get("plan_id").is_none());
    let database = runtime
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("original SQL owner missing"))?;
    let graphs:i64=database.read_blocking(None,|connection|connection.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')",[],|row|row.get(0)).map_err(react_error))?;
    assert_eq!(graphs, 0);
    assert_eq!(store.list(None, 1)?.items.len(), 1);
    assert_eq!(
        WorkArrangementStore::read_page(runtime.as_ref(), "parent-one", None, 1)?
            .items
            .len(),
        1
    );
    Ok(())
}

#[test]
fn todo_is_shared_by_followup_runs_only_within_the_original_database_conversation() -> Result<()> {
    let (database, runtime) = fixture()?;
    let first =
        WorkArrangementStore::bind(runtime.clone(), "parent-one", "ordinary-work-generation")?;
    let created = first.update(
        WorkTodoInput {
            todo_id: "continue-research".into(),
            content: "check the saved result".into(),
            status: WorkTodoStatus::InProgress,
        },
        0,
    )?;

    let followup = WorkArrangementStore::bind(
        runtime.clone(),
        "parent-one-followup",
        "ordinary-work-generation",
    )?;
    let page = followup.list(None, 10)?;
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].owner.owner_run_id, "parent-one-followup");
    assert_eq!(page.items[0].revision, created.revision);
    assert_eq!(page.items[0].item, created.item);

    let completed = followup.update(
        WorkTodoInput {
            status: WorkTodoStatus::Completed,
            ..created.item
        },
        created.revision,
    )?;
    assert_eq!(completed.revision, 2);
    let from_original_run = first
        .get("continue-research")?
        .ok_or_else(|| anyhow::anyhow!("original run no longer sees its session Todo"))?;
    assert_eq!(from_original_run.revision, completed.revision);
    assert_eq!(from_original_run.item, completed.item);
    assert_eq!(from_original_run.owner.owner_run_id, "parent-one");
    assert!(
        first
            .update(
                WorkTodoInput {
                    todo_id: completed.item.todo_id.clone(),
                    content: "stale writer payload".into(),
                    status: completed.item.status,
                },
                1,
            )
            .is_err_and(|error| error.to_string().contains("revision conflict"))
    );

    let unrelated =
        WorkArrangementStore::bind(runtime.clone(), "parent-two", "ordinary-work-generation")?;
    assert!(unrelated.list(None, 10)?.items.is_empty());
    let rows: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT count(*) FROM echo_product_task_todo WHERE conversation_id='conversation-parent-one'",
                    [],
                    |row| row.get(0),
                )
                .map_err(react_error)
        })?;
    assert_eq!(rows, 1, "multiple Runs must update one session current row");
    Ok(())
}

#[test]
fn identical_conversation_ids_in_distinct_sqlite_owners_do_not_share_todos() -> Result<()> {
    let (first_database, first_runtime) = fixture()?;
    let first = WorkArrangementStore::bind(
        first_runtime.clone(),
        "parent-one",
        "ordinary-work-generation",
    )?;
    first.update(
        WorkTodoInput {
            todo_id: "private-item".into(),
            content: "first physical owner".into(),
            status: WorkTodoStatus::Pending,
        },
        0,
    )?;

    let second_database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "ordinary-work-generation-second",
        Some("ordinary-work-scope"),
    )?;
    let second_runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        second_database,
        "ordinary-work-scope",
    )?);
    second_runtime.create_run(
        "parent-one",
        "ordinary-work-scope",
        "conversation-parent-one",
        "message",
        DomainProfile::General,
        "same logical session id, another database",
        "chat",
        AttendedMode::Attended,
    )?;
    let second = WorkArrangementStore::bind(
        second_runtime,
        "parent-one",
        "ordinary-work-generation-second",
    )?;
    assert!(second.list(None, 10)?.items.is_empty());
    second.update(
        WorkTodoInput {
            todo_id: "private-item".into(),
            content: "second physical owner".into(),
            status: WorkTodoStatus::Completed,
        },
        0,
    )?;
    assert_eq!(
        first.get("private-item")?.map(|todo| todo.item.content),
        Some("first physical owner".into())
    );
    assert_eq!(first_database.workspace_id(), Some("ordinary-work-scope"));
    Ok(())
}

#[test]
fn task_runtime_conversation_cleanup_is_idempotent_and_scope_bound() -> Result<()> {
    let (database, runtime) = fixture()?;
    for (run_id, todo_id) in [
        ("parent-one", "first-run-todo"),
        ("parent-one-followup", "followup-run-todo"),
        ("parent-two", "other-conversation-todo"),
    ] {
        WorkArrangementStore::bind(runtime.clone(), run_id, "ordinary-work-generation")?.update(
            WorkTodoInput {
                todo_id: todo_id.into(),
                content: format!("todo from {run_id}"),
                status: WorkTodoStatus::Pending,
            },
            0,
        )?;
    }
    assert_eq!(
        runtime.remove_conversation_work_todos("conversation-parent-one")?,
        2
    );
    assert_eq!(
        runtime.remove_conversation_work_todos("conversation-parent-one")?,
        0,
        "aggregate deletion retry is an idempotent no-op"
    );
    assert!(
        WorkArrangementStore::bind(
            runtime.clone(),
            "parent-one-followup",
            "ordinary-work-generation",
        )?
        .list(None, 10)?
        .items
        .is_empty()
    );
    assert_eq!(
        WorkArrangementStore::bind(runtime.clone(), "parent-two", "ordinary-work-generation",)?
            .list(None, 10)?
            .items
            .len(),
        1
    );
    let rows: i64 = database.read_blocking(None, |connection| {
        connection
            .query_row("SELECT count(*) FROM echo_product_task_todo", [], |row| {
                row.get(0)
            })
            .map_err(react_error)
    })?;
    assert_eq!(rows, 1);
    assert!(runtime.remove_conversation_work_todos("  ").is_err());
    Ok(())
}

#[test]
fn concurrent_todo_writers_observe_one_atomic_entity_revision() -> Result<()> {
    let (_, runtime) = fixture()?;
    let store = WorkArrangementStore::bind(runtime, "parent-one", "ordinary-work-generation")?;
    store.update(
        WorkTodoInput {
            todo_id: "item".into(),
            content: "original".into(),
            status: WorkTodoStatus::Pending,
        },
        0,
    )?;
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let handles = ["writer-a", "writer-b"]
        .into_iter()
        .map(|content| {
            let store = store.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store
                    .update(
                        WorkTodoInput {
                            todo_id: "item".into(),
                            content: content.into(),
                            status: WorkTodoStatus::InProgress,
                        },
                        1,
                    )
                    .is_ok()
            })
        })
        .collect::<Vec<_>>();
    let mut successes = 0;
    for handle in handles {
        if handle
            .join()
            .map_err(|_| anyhow::anyhow!("todo writer thread failed"))?
        {
            successes += 1;
        }
    }
    assert_eq!(successes, 1);
    assert_eq!(store.get("item")?.map(|value| value.revision), Some(2));
    Ok(())
}

#[test]
fn todo_rollback_keeps_original_current_fact_and_canonical_swap_is_rejected() -> Result<()> {
    let (database, runtime) = fixture()?;
    let store =
        WorkArrangementStore::bind(runtime.clone(), "parent-one", "ordinary-work-generation")?;
    for id in ["a", "b"] {
        store.update(
            WorkTodoInput {
                todo_id: id.into(),
                content: format!("item {id}"),
                status: WorkTodoStatus::Pending,
            },
            0,
        )?;
    }
    database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TRIGGER refuse_todo_update BEFORE UPDATE ON echo_product_task_todo BEGIN SELECT RAISE(ABORT,'original todo write refusal'); END;").map_err(react_error))?;
    assert!(
        store
            .update(
                WorkTodoInput {
                    todo_id: "a".into(),
                    content: "cannot commit".into(),
                    status: WorkTodoStatus::Completed
                },
                1
            )
            .is_err()
    );
    assert_eq!(
        store.get("a")?.map(|value| value.item.content),
        Some("item a".into())
    );
    database.transaction_blocking(None,|connection|connection.execute_batch("DROP TRIGGER refuse_todo_update; UPDATE echo_product_task_todo SET payload_content_id=(SELECT payload_content_id FROM echo_product_task_todo WHERE conversation_id='conversation-parent-one' AND todo_id='b') WHERE conversation_id='conversation-parent-one' AND todo_id='a';").map_err(react_error))?;
    assert!(store.get("a").is_err());
    assert!(WorkArrangementStore::bind(runtime, "parent-one", "another-generation").is_err());
    Ok(())
}

#[tokio::test]
async fn todo_tools_reject_missing_invocation_owner_without_creating_runs() -> Result<()> {
    use echo_agent::tools::Tool;
    let (database, runtime) = fixture()?;
    let tool = WorkTodoUpdateTool::new(runtime);
    assert!(
        tool.execute_with_context(Default::default(), &Default::default())
            .await
            .is_err()
    );
    assert!(
        WorkTodoUpdateTool::from_invocation()
            .execute_with_context(Default::default(), &Default::default())
            .await
            .is_err()
    );
    assert!(
        WorkTodoListTool::from_invocation()
            .execute_with_context(Default::default(), &Default::default())
            .await
            .is_err()
    );
    let count: i64 = database.read_blocking(None, |connection| {
        connection
            .query_row("SELECT count(*) FROM echo_product_task_todo", [], |row| {
                row.get(0)
            })
            .map_err(react_error)
    })?;
    assert_eq!(count, 0);
    Ok(())
}
