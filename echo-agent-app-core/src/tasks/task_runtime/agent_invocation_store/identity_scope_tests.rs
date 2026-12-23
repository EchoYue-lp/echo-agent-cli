use super::super::{AttendedMode, DomainProfile};
use super::*;
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

const GENERATION: &str = "identity-scope-generation";

fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>, AgentInvocationStore)> {
    let database =
        SqliteDatabase::open_in_memory_core(DatabaseKind::Workspace, GENERATION, Some("scope"))?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "scope",
    )?);
    // The run component must be initialized before another Echo owner
    // table exists: inspect_task_runtime_schema treats an initialized
    // database with a missing run component as damaged authority.
    crate::tool_execution::ensure_tool_execution_schema(&database)?;
    for id in ["first-parent", "later-parent", "third-parent"] {
        runtime.create_run(
            id,
            "scope",
            &format!("conversation-{id}"),
            "message",
            DomainProfile::General,
            "ordinary work",
            "chat",
            AttendedMode::Attended,
        )?;
    }
    let store = AgentInvocationStore::bind(runtime.clone(), "first-parent", GENERATION)?;
    store.register_session(session_input())?;
    Ok((database, runtime, store))
}

fn session_input() -> AgentSessionInput {
    AgentSessionInput {
        session_id: "session".into(),
        agent_id: "agent-entity".into(),
        agent_role: "researcher".into(),
        conversation_id: "child-conversation".into(),
    }
}

fn accepted(execution: &str, parent: &str) -> AgentInvocationInput {
    AgentInvocationInput {
        execution_id: execution.into(),
        session_id: "session".into(),
        parent_run_id: parent.into(),
        parent_execution_id: None,
        turn_id: format!("turn-{execution}"),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    }
}

fn running(execution: &str, parent: &str) -> AgentInvocationInput {
    AgentInvocationInput {
        status: AgentInvocationStatus::Running,
        ..accepted(execution, parent)
    }
}

fn failed_with_result(
    execution: &str,
    parent: &str,
    value: Option<serde_json::Value>,
) -> AgentInvocationInput {
    AgentInvocationInput {
        status: AgentInvocationStatus::Settled,
        outcome: Some(AgentInvocationOutcome::Failed),
        result: value.map(|value| AgentInvocationResultInput {
            source_execution_id: execution.into(),
            source_event_id: None,
            value,
        }),
        ..accepted(execution, parent)
    }
}

fn command_input(command_id: &str, execution: &str) -> AgentInvocationCommandInput {
    AgentInvocationCommandInput {
        command_id: command_id.into(),
        execution_id: execution.into(),
        session_id: "session".into(),
        operation: AgentInvocationCommandOperation::Interrupt,
        message_sha256: None,
        phase: AgentInvocationCommandPhase::Persisted,
        observation: None,
        detail: None,
    }
}

fn validate_restore(
    database: &SqliteDatabase,
) -> Result<super::super::restore_validation::RunRestoreInventory> {
    Ok(database.read_blocking(None, |connection| {
        super::super::restore_validation::validate_current_records(connection)
            .map_err(super::super::work_arrangement::react_error)
    })?)
}

fn session_owner_count(database: &SqliteDatabase) -> Result<i64> {
    Ok(database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_product_task_record t JOIN echo_product_task_run r ON r.run_id=t.run_id WHERE t.record_kind='agent_session' AND t.record_id='session'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(super::super::work_arrangement::react_error)
        })?)
}

#[test]
fn same_ids_are_isolated_by_scope_and_never_rebound() -> Result<()> {
    let (database, runtime, store) = fixture()?;
    let first = store.record_call(accepted("call", "first-parent"), 0)?;
    assert_eq!(first.owner.owner_run_id, "first-parent");

    let other = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "another-scope",
    )?);
    other.create_run(
        "foreign-owner",
        "another-scope",
        "foreign-conversation",
        "message",
        DomainProfile::General,
        "foreign work",
        "chat",
        AttendedMode::Attended,
    )?;
    let foreign = AgentInvocationStore::bind(other.clone(), "foreign-owner", GENERATION)?;
    foreign.register_session(session_input())?;
    let foreign_call = foreign.record_call(accepted("call", "foreign-owner"), 0)?;
    assert_eq!(foreign_call.owner.owner_run_id, "foreign-owner");
    database.read_blocking(None,|tx| {
            let (calls,scopes):(i64,i64)=tx.query_row(
                "SELECT count(DISTINCT execution_id),count(DISTINCT scope_id) FROM echo_exec_execution WHERE kind='subagent' AND status='admitted'",
                [],|row|Ok((row.get(0)?,row.get(1)?))
            ).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
            assert_eq!((calls,scopes),(2,2));
            Ok(())
        })?;

    // 同一物理库、不同逻辑 scope：同 session / execution id 各归各的 owner。
    assert_eq!(session_owner_count(&database)?, 2);
    let local_owner = AgentInvocationStore::locate_session(runtime.clone(), "session", GENERATION)?
        .ok_or_else(|| anyhow::anyhow!("local session owner missing"))?;
    assert_eq!(
        local_owner
            .call("call")?
            .map(|call| call.owner.owner_run_id),
        Some("first-parent".to_string())
    );
    let foreign_owner = AgentInvocationStore::locate_session(other.clone(), "session", GENERATION)?
        .ok_or_else(|| anyhow::anyhow!("foreign session owner missing"))?;
    assert_eq!(
        foreign_owner
            .call("call")?
            .map(|call| call.owner.owner_run_id),
        Some("foreign-owner".to_string())
    );
    assert_eq!(
        AgentInvocationStore::read_execution(runtime.as_ref(), "call")?
            .map(|call| call.owner.owner_run_id),
        Some("first-parent".to_string())
    );
    assert_eq!(
        AgentInvocationStore::read_execution(other.as_ref(), "call")?
            .map(|call| call.owner.owner_run_id),
        Some("foreign-owner".to_string())
    );

    // 同 scope 内任何 owner 都不能被换绑，也不能用原 execution id 重新接纳。
    let replacement = AgentInvocationStore::bind(runtime.clone(), "later-parent", GENERATION)?;
    assert!(replacement.register_session(session_input()).is_err());
    assert!(
        store
            .record_call(accepted("call", "later-parent"), 0)
            .is_err()
    );
    assert!(
        foreign
            .record_call(accepted("call", "foreign-owner"), 0)
            .is_err()
    );
    assert!(validate_restore(&database).is_ok());
    Ok(())
}

#[test]
fn sql_allows_cross_run_duplicate_session_owner_but_service_and_restore_refuse() -> Result<()> {
    let (database, runtime, store) = fixture()?;
    store.record_call(accepted("call", "first-parent"), 0)?;
    assert!(validate_restore(&database).is_ok());

    // 旁路直写：绕过 register_session，把同一个 session 再挂到 later-parent
    // （并写足 head），证明 SQL 的 run 局部主键本身拦不住跨 Run 重号。
    let later = AgentInvocationStore::bind(runtime.clone(), "later-parent", GENERATION)?;
    database.transaction_blocking(None, |connection| {
        super::save_record(
            connection,
            &later.owner.identity,
            SESSION_KIND,
            session_input(),
            0,
        )
        .map_err(super::super::work_arrangement::react_error)?;
        super::save_record(
            connection,
            &later.owner.identity,
            SESSION_HEAD_KIND,
            SessionInvocationHead {
                session_id: "session".into(),
                execution_id: None,
            },
            0,
        )
        .map_err(super::super::work_arrangement::react_error)?;
        Ok(())
    })?;
    assert_eq!(session_owner_count(&database)?, 2);

    // 读路径、恢复入口、写事务内 owner 复核与 restore 校验全部 fail closed。
    assert!(AgentInvocationStore::locate_session(runtime.clone(), "session", GENERATION).is_err());
    assert!(store.call("call").is_err());
    assert!(AgentInvocationStore::read_execution(runtime.as_ref(), "call").is_err());
    assert!(AgentInvocationStore::recover_interrupted_calls(runtime.as_ref()).is_err());
    assert!(
        later
            .record_call(accepted("blocked", "later-parent"), 0)
            .is_err()
    );
    assert!(
        store
            .record_call(accepted("blocked-too", "first-parent"), 0)
            .is_err()
    );
    assert!(validate_restore(&database).is_err());
    Ok(())
}

#[test]
fn parent_tombstone_blocks_late_result_and_command_advance_but_keeps_original_reads() -> Result<()>
{
    let (database, runtime, store) = fixture()?;
    let accepted_call = store.record_call(accepted("late-call", "later-parent"), 0)?;
    let running_call =
        store.record_call(running("late-call", "later-parent"), accepted_call.revision)?;
    let command = store.record_command(command_input("late-command", "late-call"), 0)?;
    let parent_owner = AgentInvocationStore::bind(runtime.clone(), "later-parent", GENERATION)?
        .owner
        .identity
        .clone();
    let epoch = runtime.owner_process_epoch()?.to_string();

    super::super::business_tables::authority::SqliteRunAuthority::open(
        database.clone(),
        "scope",
        "later-parent",
    )?
    .delete("delete-lost-parent", chrono::Utc::now())?;

    // 原调用、原命令仍按 owner 只读；晚到结果写被拒。
    assert_eq!(
        store.call("late-call")?.map(|call| call.invocation.status),
        Some(AgentInvocationStatus::Running)
    );
    let original_command = store
        .command("late-command")?
        .ok_or_else(|| anyhow::anyhow!("original command disappeared"))?;
    assert_eq!(original_command.command, command.command);
    let late_write = store.record_call(
        failed_with_result(
            "late-call",
            "later-parent",
            Some(serde_json::json!({"late": true})),
        ),
        running_call.revision,
    );
    assert!(
        late_write.is_err(),
        "a tombstoned parent must refuse late result/state writes"
    );

    // exact replay 仍只读原记录；任何 phase 推进被拒（G2）。
    let replay =
        store.record_command(original_command.command.clone(), original_command.revision)?;
    assert!(replay.replayed);
    let mut advanced = original_command.command.clone();
    advanced.phase = AgentInvocationCommandPhase::MailboxAccepted;
    assert!(
        store
            .record_command(advanced, original_command.revision)
            .is_err()
    );

    // effect 入口在同一个已删父 Run 上同样拒绝。
    let refused = database.transaction_blocking(None, |connection| {
        AgentInvocationStore::validate_effect_source(
            connection,
            AgentInvocationEffectSource {
                parent_owner: &parent_owner,
                session_id: "session",
                execution_id: "late-call",
                conversation_id: "child-conversation",
                turn_id: "turn-late-call",
                role: Some("researcher"),
                producer_epoch: &epoch,
            },
        )
        .map_err(super::super::work_arrangement::react_error)
    });
    assert!(refused.is_err());

    // 保留的墓碑事实仍通过生产恢复校验（只读）。
    validate_restore(&database)?;
    Ok(())
}

#[test]
fn continuation_after_parent_tombstone_keeps_original_owner_and_new_parent_link() -> Result<()> {
    let (database, runtime, store) = fixture()?;
    let first = store.record_call(accepted("call-one", "first-parent"), 0)?;
    let first_running = store.record_call(running("call-one", "first-parent"), first.revision)?;
    store.record_call(
        failed_with_result("call-one", "first-parent", None),
        first_running.revision,
    )?;

    let second = store.record_call(accepted("call-two", "later-parent"), 0)?;
    let second_running = store.record_call(running("call-two", "later-parent"), second.revision)?;
    store.record_call(
        failed_with_result(
            "call-two",
            "later-parent",
            Some(serde_json::json!({"exact": u64::MAX})),
        ),
        second_running.revision,
    )?;

    // 删除的是真实父 Run（later-parent），stable owner 仍是 first-parent。
    super::super::business_tables::authority::SqliteRunAuthority::open(
        database.clone(),
        "scope",
        "later-parent",
    )?
    .delete("delete-parent-after-settle", chrono::Utc::now())?;

    let continued = store.record_call(accepted("call-three", "third-parent"), 0)?;
    assert_eq!(continued.owner.owner_run_id, "first-parent");
    assert_eq!(continued.invocation.parent_run_id, "third-parent");

    let third_page =
        AgentInvocationStore::read_parent_page(runtime.as_ref(), "third-parent", None, 256)?;
    assert_eq!(third_page.items.len(), 1);
    assert_eq!(third_page.items[0].owner.owner_run_id, "first-parent");
    assert_eq!(third_page.items[0].invocation.execution_id, "call-three");
    assert!(
        AgentInvocationStore::read_parent_page(runtime.as_ref(), "later-parent", None, 256)
            .is_err()
    );

    // 原父 Run 的调用与结果仍按原 stable owner 可读；原 link 行未被级联清理。
    let retained = AgentInvocationStore::read_execution_result(runtime.as_ref(), "call-two")?
        .ok_or_else(|| anyhow::anyhow!("retained call-two disappeared"))?;
    assert_eq!(retained.0.owner.owner_run_id, "first-parent");
    assert_eq!(
        retained
            .1
            .and_then(|value| value.get("exact").and_then(serde_json::Value::as_u64)),
        Some(u64::MAX)
    );
    assert_eq!(store.list_calls(Some("session"), None, 256)?.items.len(), 3);
    validate_restore(&database)?;
    Ok(())
}

#[test]
fn owner_tombstone_keeps_original_records_for_restore_but_refuses_new_work() -> Result<()> {
    let (database, runtime, store) = fixture()?;
    let accepted_call = store.record_call(accepted("owned-call", "first-parent"), 0)?;
    let running_call = store.record_call(
        running("owned-call", "first-parent"),
        accepted_call.revision,
    )?;
    store.record_call(
        failed_with_result(
            "owned-call",
            "first-parent",
            Some(serde_json::json!({"max": u64::MAX})),
        ),
        running_call.revision,
    )?;
    store.record_command(command_input("owned-command", "owned-call"), 0)?;

    super::super::business_tables::authority::SqliteRunAuthority::open(
        database.clone(),
        "scope",
        "first-parent",
    )?
    .delete("delete-owned-owner", chrono::Utc::now())?;

    assert!(store.call("owned-call").is_err());
    assert!(AgentInvocationStore::locate_session(runtime.clone(), "session", GENERATION).is_err());
    assert!(
        store
            .record_call(accepted("new-owned", "first-parent"), 0)
            .is_err()
    );
    // 只读生产恢复校验仍接受保留的六类原事实。
    validate_restore(&database)?;
    Ok(())
}
