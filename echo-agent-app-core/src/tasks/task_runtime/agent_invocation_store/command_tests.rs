use super::super::{AttendedMode, DomainProfile};
use super::*;
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};
use sha2::{Digest, Sha256};

fn message_sha(message: &str) -> String {
    Sha256::digest(message.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>, AgentInvocationStore)> {
    let database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "command-generation",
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
    let store = AgentInvocationStore::bind(runtime.clone(), "owner", "command-generation")?;
    store.register_session(AgentSessionInput {
        session_id: "session".into(),
        agent_id: "agent".into(),
        agent_role: "researcher".into(),
        conversation_id: "child-conversation".into(),
    })?;
    let call = AgentInvocationInput {
        execution_id: "execution".into(),
        session_id: "session".into(),
        parent_run_id: "owner".into(),
        parent_execution_id: Some("parent-execution".into()),
        turn_id: "turn".into(),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    };
    store.record_call(call.clone(), 0)?;
    store.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Running,
            ..call
        },
        1,
    )?;
    Ok((database, runtime, store))
}
fn request() -> AgentInvocationCommandInput {
    AgentInvocationCommandInput {
        command_id: "command".into(),
        execution_id: "execution".into(),
        session_id: "session".into(),
        operation: AgentInvocationCommandOperation::SendMessage,
        message_sha256: Some(message_sha("original follow-up instruction")),
        phase: AgentInvocationCommandPhase::Persisted,
        observation: None,
        detail: None,
    }
}

#[test]
fn same_command_competing_handles_grant_only_one_original_framework_effect() -> Result<()> {
    let (_, runtime, first) = fixture()?;
    let second = AgentInvocationStore::bind(runtime, "owner", "command-generation")?;
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let handles = [first.clone(), second]
        .into_iter()
        .map(|store| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store
                    .record_command(request(), 0)
                    .map(|receipt| !receipt.replayed)
            })
        })
        .collect::<Vec<_>>();
    let mut granted = 0;
    for handle in handles {
        if handle
            .join()
            .map_err(|_| anyhow::anyhow!("command writer thread failed"))??
        {
            granted += 1;
        }
    }
    assert_eq!(granted, 1);
    assert!(
        first
            .command("command")?
            .is_some_and(|value| value.replayed)
    );
    assert!(
        first
            .record_command(
                AgentInvocationCommandInput {
                    message_sha256: Some(message_sha("different instruction")),
                    ..request()
                },
                0
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn command_turn_settlement_preserves_independent_invocation_and_goal_facts() -> Result<()> {
    let (_, runtime, store) = fixture()?;
    let original_goal = serde_json::to_value(runtime.get_run("owner")?)?;
    let mut receipt = store.record_command(request(), 0)?;
    for phase in [
        AgentInvocationCommandPhase::MailboxAccepted,
        AgentInvocationCommandPhase::Drained,
        AgentInvocationCommandPhase::TurnSettled,
    ] {
        receipt = store.record_command(
            AgentInvocationCommandInput {
                phase,
                ..receipt.command
            },
            receipt.revision,
        )?;
    }
    assert_eq!(
        receipt.command.phase,
        AgentInvocationCommandPhase::TurnSettled
    );
    let call = store
        .call("execution")?
        .ok_or_else(|| anyhow::anyhow!("missing original call"))?;
    assert_eq!(call.invocation.status, AgentInvocationStatus::Running);
    assert_eq!(call.invocation.outcome, None);
    assert_eq!(
        serde_json::to_value(runtime.get_run("owner")?)?,
        original_goal,
        "command turn settlement cannot sign a different Goal/Run current result"
    );
    assert!(
        store
            .record_command(
                AgentInvocationCommandInput {
                    phase: AgentInvocationCommandPhase::MailboxAccepted,
                    ..request()
                },
                receipt.revision
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn unknown_command_is_not_reissued_and_only_real_tracking_can_advance_it() -> Result<()> {
    let (_, _, store) = fixture()?;
    let original = store.record_command(request(), 0)?;
    let unknown = store.record_command(
        AgentInvocationCommandInput {
            observation: Some(AgentInvocationCommandObservation::Unknown),
            detail: Some("original framework response was lost".into()),
            ..request()
        },
        original.revision,
    )?;
    assert!(store.record_command(request(), unknown.revision).is_err());
    assert_eq!(
        store
            .command("command")?
            .and_then(|record| record.command.observation),
        Some(AgentInvocationCommandObservation::Unknown)
    );
    assert!(
        store
            .record_command(
                AgentInvocationCommandInput {
                    command_id: "foreign-target".into(),
                    session_id: "another-session".into(),
                    ..request()
                },
                0
            )
            .is_err()
    );
    let observed = store.record_command(
        AgentInvocationCommandInput {
            phase: AgentInvocationCommandPhase::MailboxAccepted,
            ..request()
        },
        unknown.revision,
    )?;
    assert_eq!(
        observed.command.phase,
        AgentInvocationCommandPhase::MailboxAccepted
    );
    assert_eq!(observed.command.observation, None);
    Ok(())
}

#[test]
fn command_persistence_failure_rolls_back_request_and_keeps_previous_actual_receipt() -> Result<()>
{
    let (database, _, store) = fixture()?;
    database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TRIGGER refuse_invocation_command_insert BEFORE INSERT ON echo_product_task_record WHEN NEW.record_kind='agent_invocation_command' BEGIN SELECT RAISE(ABORT,'original command persistence refusal'); END;").map_err(super::super::work_arrangement::react_error))?;
    assert!(store.record_command(request(), 0).is_err());
    assert!(store.command("command")?.is_none());
    database.transaction_blocking(None, |connection| {
        connection
            .execute_batch("DROP TRIGGER refuse_invocation_command_insert;")
            .map_err(super::super::work_arrangement::react_error)
    })?;
    let original = store.record_command(request(), 0)?;
    database.transaction_blocking(None,|connection|connection.execute_batch("CREATE TRIGGER refuse_invocation_command_update BEFORE UPDATE ON echo_product_task_record WHEN OLD.record_kind='agent_invocation_command' BEGIN SELECT RAISE(ABORT,'original command settlement refusal'); END;").map_err(super::super::work_arrangement::react_error))?;
    assert!(
        store
            .record_command(
                AgentInvocationCommandInput {
                    phase: AgentInvocationCommandPhase::MailboxAccepted,
                    ..request()
                },
                original.revision
            )
            .is_err()
    );
    let current = store
        .command("command")?
        .ok_or_else(|| anyhow::anyhow!("lost persisted command"))?;
    assert_eq!(current.revision, original.revision);
    assert_eq!(
        current.command.phase,
        AgentInvocationCommandPhase::Persisted
    );
    assert!(
        current.replayed,
        "external accepted but failed SQL update must not grant a second send"
    );
    Ok(())
}
