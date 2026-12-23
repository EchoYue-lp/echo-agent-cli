use super::super::{AttendedMode, DomainProfile};
use super::*;
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>, AgentInvocationStore)> {
    let database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "session-admission-generation",
        Some("scope"),
    )?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "scope",
    )?);
    runtime.create_run(
        "owner",
        "scope",
        "parent-conversation",
        "message",
        DomainProfile::General,
        "ordinary work",
        "chat",
        AttendedMode::Attended,
    )?;
    let store =
        AgentInvocationStore::bind(runtime.clone(), "owner", "session-admission-generation")?;
    store.register_session(AgentSessionInput {
        session_id: "session".into(),
        agent_id: "agent".into(),
        agent_role: "researcher".into(),
        conversation_id: "child-conversation".into(),
    })?;
    Ok((database, runtime, store))
}

fn call(
    execution: &str,
    status: AgentInvocationStatus,
    outcome: Option<AgentInvocationOutcome>,
) -> AgentInvocationInput {
    AgentInvocationInput {
        execution_id: execution.into(),
        session_id: "session".into(),
        parent_run_id: "owner".into(),
        parent_execution_id: Some("parent-execution".into()),
        turn_id: format!("turn-{execution}"),
        status,
        outcome,
        result: None,
    }
}

#[test]
fn two_store_handles_share_session_admission_and_failed_settlement_allows_continuation()
-> Result<()> {
    let (_, runtime, first) = fixture()?;
    let second = AgentInvocationStore::bind(runtime, "owner", "session-admission-generation")?;
    first.record_call(call("original", AgentInvocationStatus::Accepted, None), 0)?;
    assert!(
        second
            .record_call(call("parallel", AgentInvocationStatus::Accepted, None), 0)
            .is_err()
    );
    assert!(
        second
            .record_call(call("original", AgentInvocationStatus::Accepted, None), 0)
            .is_err(),
        "accepted retry must not authorize a second producer"
    );
    assert!(second.call("parallel")?.is_none());
    first.record_call(call("original", AgentInvocationStatus::Running, None), 1)?;
    assert!(
        second
            .record_call(call("parallel", AgentInvocationStatus::Accepted, None), 0)
            .is_err()
    );
    first.record_call(
        call(
            "original",
            AgentInvocationStatus::Settled,
            Some(AgentInvocationOutcome::Failed),
        ),
        2,
    )?;
    let continued =
        second.record_call(call("continued", AgentInvocationStatus::Accepted, None), 0)?;
    assert_eq!(continued.invocation.status, AgentInvocationStatus::Accepted);
    assert_eq!(
        first.call("original")?.map(|call| call.invocation.outcome),
        Some(Some(AgentInvocationOutcome::Failed))
    );
    Ok(())
}

#[test]
fn competing_session_acceptances_commit_only_one_call() -> Result<()> {
    let (_, runtime, first) = fixture()?;
    let second = AgentInvocationStore::bind(runtime, "owner", "session-admission-generation")?;
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let handles = [(first.clone(), "one"), (second, "two")]
        .into_iter()
        .map(|(store, execution)| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store
                    .record_call(call(execution, AgentInvocationStatus::Accepted, None), 0)
                    .is_ok()
            })
        })
        .collect::<Vec<_>>();
    let mut accepted = 0;
    for handle in handles {
        if handle
            .join()
            .map_err(|_| anyhow::anyhow!("session admission thread failed"))?
        {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 1);
    assert_eq!(first.list_calls(Some("session"), None, 256)?.items.len(), 1);
    Ok(())
}

#[test]
fn cold_reopen_does_not_release_accepted_or_unknown_session_and_missing_pointer_is_rejected()
-> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("state.sqlite");
    {
        let database =
            SqliteDatabase::open_workspace_core(&path, "cold-session-generation", "scope")?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database, "scope",
        )?);
        runtime.create_run(
            "owner",
            "scope",
            "parent-conversation",
            "message",
            DomainProfile::General,
            "ordinary work",
            "chat",
            AttendedMode::Attended,
        )?;
        let store = AgentInvocationStore::bind(runtime, "owner", "cold-session-generation")?;
        store.register_session(AgentSessionInput {
            session_id: "session".into(),
            agent_id: "agent".into(),
            agent_role: "researcher".into(),
            conversation_id: "child-conversation".into(),
        })?;
        store.record_call(call("original", AgentInvocationStatus::Accepted, None), 0)?;
    }
    {
        let database =
            SqliteDatabase::open_workspace_core(&path, "cold-session-generation", "scope")?;
        let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database, "scope",
        )?);
        let store =
            AgentInvocationStore::locate_session(runtime, "session", "cold-session-generation")?
                .ok_or_else(|| anyhow::anyhow!("cold session lost"))?;
        assert_eq!(
            store.call("original")?.map(|call| call.invocation.status),
            Some(AgentInvocationStatus::Accepted)
        );
        assert!(
            store
                .record_call(
                    call("must-not-retry", AgentInvocationStatus::Accepted, None),
                    0
                )
                .is_err()
        );
        store.record_call(
            call(
                "original",
                AgentInvocationStatus::Settled,
                Some(AgentInvocationOutcome::Unknown),
            ),
            1,
        )?;
    }
    let database = SqliteDatabase::open_workspace_core(&path, "cold-session-generation", "scope")?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "scope",
    )?);
    let store =
        AgentInvocationStore::locate_session(runtime, "session", "cold-session-generation")?
            .ok_or_else(|| anyhow::anyhow!("unknown session lost"))?;
    assert_eq!(
        store.call("original")?.map(|call| call.invocation.outcome),
        Some(Some(AgentInvocationOutcome::Unknown))
    );
    assert!(
        store
            .record_call(
                call("must-not-retry", AgentInvocationStatus::Accepted, None),
                0
            )
            .is_err()
    );
    database.transaction_blocking(None,|connection|connection.execute("DELETE FROM echo_product_task_record WHERE run_id='owner' AND record_kind='session_active_invocation'",[]).map(|_|()).map_err(super::super::work_arrangement::react_error))?;
    assert!(store.session("session").is_err());
    assert!(
        store
            .record_call(
                call("missing-pointer", AgentInvocationStatus::Accepted, None),
                0
            )
            .is_err()
    );
    Ok(())
}
