use super::super::{AttendedMode, DomainProfile};
use super::*;
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};
#[test]
fn parent_link_and_original_acceptance_commit_together_and_missing_link_never_hides_a_call()
-> Result<()> {
    let database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "parent-link-generation",
        Some("scope"),
    )?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "scope",
    )?);
    runtime.create_run(
        "owner",
        "scope",
        "conversation",
        "message",
        DomainProfile::General,
        "original work",
        "chat",
        AttendedMode::Attended,
    )?;
    let store = AgentInvocationStore::bind(runtime.clone(), "owner", "parent-link-generation")?;
    store.register_session(AgentSessionInput {
        session_id: "session".into(),
        agent_id: "agent".into(),
        agent_role: "researcher".into(),
        conversation_id: "child-conversation".into(),
    })?;
    let input = AgentInvocationInput {
        execution_id: "execution".into(),
        session_id: "session".into(),
        parent_run_id: "owner".into(),
        parent_execution_id: Some("parent".into()),
        turn_id: "turn".into(),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    };
    database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TRIGGER refuse_parent_invocation_link BEFORE INSERT ON echo_product_task_record WHEN NEW.record_kind='agent_invocation_link' BEGIN SELECT RAISE(ABORT,'original parent link persistence failure'); END;").map_err(super::super::work_arrangement::react_error))?;
    assert!(store.record_call(input.clone(), 0).is_err());
    assert!(store.call("execution")?.is_none());
    assert!(
        AgentInvocationStore::read_parent_page(&runtime, "owner", None, 256)?
            .items
            .is_empty()
    );
    database.transaction_blocking(None, |connection| {
        connection
            .execute_batch("DROP TRIGGER refuse_parent_invocation_link;")
            .map_err(super::super::work_arrangement::react_error)
    })?;
    store.record_call(input, 0)?;
    assert_eq!(
        AgentInvocationStore::read_parent_page(&runtime, "owner", None, 256)?
            .items
            .len(),
        1
    );
    database.transaction_blocking(None, |connection| {
        connection
            .execute(
                "DELETE FROM echo_product_task_record WHERE record_kind='agent_invocation_link'",
                [],
            )
            .map(|_| ())
            .map_err(super::super::work_arrangement::react_error)
    })?;
    assert!(
        store.call("execution").is_err(),
        "a lost derived link cannot silently become another original owner or an untracked successful call"
    );
    Ok(())
}
