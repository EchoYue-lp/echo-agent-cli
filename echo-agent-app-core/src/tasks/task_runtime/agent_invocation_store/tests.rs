use super::super::{AttendedMode, DomainProfile};
use super::*;
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

fn fixture() -> Result<(SqliteDatabase, Arc<TaskRuntimeStore>, AgentInvocationStore)> {
    let database = SqliteDatabase::open_in_memory_core(
        DatabaseKind::Workspace,
        "independent-invocation-generation",
        Some("scope"),
    )?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "scope",
    )?);
    for id in ["first-parent", "later-parent"] {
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
    let store = AgentInvocationStore::bind(
        runtime.clone(),
        "first-parent",
        "independent-invocation-generation",
    )?;
    store.register_session(AgentSessionInput {
        session_id: "session".into(),
        agent_id: "agent-entity".into(),
        agent_role: "researcher".into(),
        conversation_id: "child-conversation".into(),
    })?;
    Ok((database, runtime, store))
}

fn accepted(execution: &str, parent: &str) -> AgentInvocationInput {
    AgentInvocationInput {
        execution_id: execution.into(),
        session_id: "session".into(),
        parent_run_id: parent.into(),
        parent_execution_id: Some(format!("execution-{parent}")),
        turn_id: format!("turn-{execution}"),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    }
}

#[test]
fn effect_source_uses_actual_parent_link_inside_the_original_transaction() -> Result<()> {
    let (database, runtime, store) = fixture()?;
    let first = store.record_call(accepted("first", "first-parent"), 0)?;
    store.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Rejected),
            ..accepted("first", "first-parent")
        },
        first.revision,
    )?;
    let second = store.record_call(accepted("continued", "later-parent"), 0)?;
    store.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Running,
            ..accepted("continued", "later-parent")
        },
        second.revision,
    )?;
    let epoch = runtime.owner_process_epoch()?;
    let parent = database.read_blocking(None, |connection| {
        super::super::work_arrangement::related_record_identity(
            connection,
            &store.owner.identity,
            "later-parent",
        )
        .map_err(super::super::work_arrangement::react_error)
    })?;
    database.transaction_blocking(None, |connection| {
        AgentInvocationStore::validate_effect_source(
            connection,
            AgentInvocationEffectSource {
                parent_owner: &parent,
                session_id: "session",
                execution_id: "continued",
                conversation_id: "child-conversation",
                turn_id: "turn-continued",
                role: Some("researcher"),
                producer_epoch: epoch,
            },
        )
        .map_err(super::super::work_arrangement::react_error)
    })?;
    for (label, session, execution, conversation, turn, role, producer) in [
        (
            "session",
            "other-session",
            "continued",
            "child-conversation",
            "turn-continued",
            Some("researcher"),
            epoch,
        ),
        (
            "execution",
            "session",
            "other-execution",
            "child-conversation",
            "turn-continued",
            Some("researcher"),
            epoch,
        ),
        (
            "conversation",
            "session",
            "continued",
            "other-conversation",
            "turn-continued",
            Some("researcher"),
            epoch,
        ),
        (
            "turn",
            "session",
            "continued",
            "child-conversation",
            "other-turn",
            Some("researcher"),
            epoch,
        ),
        (
            "role",
            "session",
            "continued",
            "child-conversation",
            "turn-continued",
            Some("other-role"),
            epoch,
        ),
        (
            "missing-role",
            "session",
            "continued",
            "child-conversation",
            "turn-continued",
            None,
            epoch,
        ),
        (
            "epoch",
            "session",
            "continued",
            "child-conversation",
            "turn-continued",
            Some("researcher"),
            "foreign-epoch",
        ),
    ] {
        let refused = database.transaction_blocking(None, |connection| {
            AgentInvocationStore::validate_effect_source(
                connection,
                AgentInvocationEffectSource {
                    parent_owner: &parent,
                    session_id: session,
                    execution_id: execution,
                    conversation_id: conversation,
                    turn_id: turn,
                    role,
                    producer_epoch: producer,
                },
            )
            .map_err(super::super::work_arrangement::react_error)
        });
        assert!(
            refused.is_err(),
            "incorrect {label} gained child effect admission"
        );
    }
    let rejected=database.transaction_blocking(None,|connection|{
            connection.execute("DELETE FROM echo_product_task_record WHERE run_id='later-parent' AND record_kind='agent_invocation_link' AND record_id='continued'",[])
                .map_err(super::super::work_arrangement::react_error)?;
            AgentInvocationStore::validate_effect_source(connection,AgentInvocationEffectSource {
                parent_owner:&parent,session_id:"session",execution_id:"continued",
                conversation_id:"child-conversation",turn_id:"turn-continued",role:Some("researcher"),producer_epoch:epoch,
            }).map_err(super::super::work_arrangement::react_error)
        });
    assert!(rejected.is_err());
    let restored = AgentInvocationStore::read_execution(runtime.as_ref(), "continued")?
        .ok_or_else(|| anyhow::anyhow!("failed effect validation changed original call/link"))?;
    assert_eq!(restored.owner.owner_run_id, "first-parent");
    assert_eq!(restored.invocation.parent_run_id, "later-parent");
    assert_eq!(restored.invocation.status, AgentInvocationStatus::Running);
    Ok(())
}

#[test]
fn restore_checks_each_original_invocation_reference_without_settling_live_calls() -> Result<()> {
    let (database, runtime, store) = fixture()?;
    let accepted_call = store.record_call(accepted("restore-call", "first-parent"), 0)?;
    let running = store.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Running,
            ..accepted("restore-call", "first-parent")
        },
        accepted_call.revision,
    )?;
    database.read_blocking(None, |connection| {
        for (kind, id) in [
            (SESSION_KIND, "session"),
            (SESSION_HEAD_KIND, "session"),
            (CALL_KIND, "restore-call"),
            (LINK_KIND, "restore-call"),
        ] {
            assert!(
                validate_restore_record(connection, &store.owner.identity, kind, id)
                    .map_err(super::super::work_arrangement::react_error)?
            );
        }
        assert!(
            !validate_restore_record(connection, &store.owner.identity, "work_todo", "absent")
                .map_err(super::super::work_arrangement::react_error)?
        );
        Ok(())
    })?;
    assert_eq!(
        store
            .call("restore-call")?
            .map(|call| call.invocation.status),
        Some(AgentInvocationStatus::Running)
    );
    store.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Failed),
            result: Some(AgentInvocationResultInput {
                source_execution_id: "restore-call".into(),
                source_event_id: None,
                value: serde_json::json!({"failure":"kept","max":u64::MAX}),
            }),
            ..accepted("restore-call", "first-parent")
        },
        running.revision,
    )?;
    database.read_blocking(None, |connection| {
        assert!(
            validate_restore_record(
                connection,
                &store.owner.identity,
                "agent_invocation_result",
                "restore-call"
            )
            .map_err(super::super::work_arrangement::react_error)?
        );
        Ok(())
    })?;
    for (deleted_kind, checked_kind, checked_id) in [
        (SESSION_KIND, SESSION_HEAD_KIND, "session"),
        (CALL_KIND, LINK_KIND, "restore-call"),
        (CALL_KIND, "agent_invocation_result", "restore-call"),
    ] {
        let rejected = database.transaction_blocking(None, |connection| {
            connection
                .execute(
                    "DELETE FROM echo_product_task_record WHERE run_id=?1 AND record_kind=?2",
                    params![store.owner.identity.owner_run_id, deleted_kind],
                )
                .map_err(super::super::work_arrangement::react_error)?;
            validate_restore_record(connection, &store.owner.identity, checked_kind, checked_id)
                .map(|_| ())
                .map_err(super::super::work_arrangement::react_error)
        });
        assert!(rejected.is_err(), "orphan {checked_kind} was accepted");
    }
    let original = AgentInvocationStore::read_execution_result(runtime.as_ref(), "restore-call")?
        .ok_or_else(|| anyhow::anyhow!("restore validation changed original result"))?;
    assert_eq!(
        original.0.invocation.outcome,
        Some(AgentInvocationOutcome::Failed)
    );
    assert_eq!(
        original
            .1
            .and_then(|value| value.get("max").and_then(serde_json::Value::as_u64)),
        Some(u64::MAX)
    );
    Ok(())
}

#[test]
fn retained_deleted_owner_is_restore_valid_but_never_effect_admitted() -> Result<()> {
    use super::super::business_tables;
    use super::super::work_arrangement::{WorkArrangementStore, WorkTodoInput, WorkTodoStatus};
    let (database, runtime, store) = fixture()?;
    let call = store.record_call(accepted("retained-call", "first-parent"), 0)?;
    store.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Running,
            ..accepted("retained-call", "first-parent")
        },
        call.revision,
    )?;
    WorkArrangementStore::bind(
        runtime.clone(),
        "first-parent",
        database.product_data_generation(),
    )?
    .update(
        WorkTodoInput {
            todo_id: "retained-todo".into(),
            content: "unfinished work stays unfinished".into(),
            status: WorkTodoStatus::InProgress,
        },
        0,
    )?;
    business_tables::authority::SqliteRunAuthority::open(
        database.clone(),
        "scope",
        "first-parent",
    )?
    .delete("retained-owner-deletion", chrono::Utc::now())?;
    assert!(
        store.call("retained-call").is_err(),
        "normal lookup accepted a deleted owner"
    );
    let epoch = runtime.owner_process_epoch()?;
    database.read_blocking(None, |connection| {
        let owner = business_tables::validate_restore_run(
            connection,
            database.database_id(),
            database.product_data_generation(),
            "first-parent",
        )
        .map_err(super::super::work_arrangement::react_error)?;
        for (kind, id) in [
            ("authority", "current"),
            ("fold_residual", "current"),
            ("deletion", "deleted"),
        ] {
            assert!(
                business_tables::validate_restore_record(connection, &owner, kind, id)
                    .map_err(super::super::work_arrangement::react_error)?
            );
        }
        assert!(
            super::super::work_arrangement::validate_restore_record(
                connection,
                &owner,
                "work_todo",
                "retained-todo"
            )
            .map_err(super::super::work_arrangement::react_error)?
        );
        for (kind, id) in [
            (SESSION_KIND, "session"),
            (SESSION_HEAD_KIND, "session"),
            (CALL_KIND, "retained-call"),
            (LINK_KIND, "retained-call"),
        ] {
            assert!(
                validate_restore_record(connection, &owner, kind, id)
                    .map_err(super::super::work_arrangement::react_error)?
            );
        }
        let retained = read_execution_in_connection(connection, &owner, "retained-call")
            .map_err(super::super::work_arrangement::react_error)?
            .ok_or_else(|| {
                super::super::work_arrangement::react_error("restored invocation disappeared")
            })?;
        assert_eq!(retained.invocation.status, AgentInvocationStatus::Running);
        assert_eq!(retained.invocation.outcome, None);
        assert!(retained.invocation.result.is_none());
        assert!(
            AgentInvocationStore::validate_effect_source(
                connection,
                AgentInvocationEffectSource {
                    parent_owner: &owner,
                    session_id: "session",
                    execution_id: "retained-call",
                    conversation_id: "child-conversation",
                    turn_id: "turn-retained-call",
                    role: Some("researcher"),
                    producer_epoch: epoch,
                }
            )
            .is_err(),
            "restore validation revived a deleted effect owner"
        );
        Ok(())
    })?;
    Ok(())
}

#[test]
fn same_session_continues_across_parent_turns_and_failure_remains_failed() -> Result<()> {
    let (database, runtime, store) = fixture()?;
    let first = store.record_call(accepted("call-one", "first-parent"), 0)?;
    let running = AgentInvocationInput {
        status: AgentInvocationStatus::Running,
        ..accepted("call-one", "first-parent")
    };
    let running = store.record_call(running, first.revision)?;
    let terminal = AgentInvocationInput {
        status: AgentInvocationStatus::Settled,
        outcome: Some(AgentInvocationOutcome::Failed),
        result: Some(AgentInvocationResultInput {
            source_execution_id: "call-one".into(),
            source_event_id: None,
            value: serde_json::json!({"error":"original model failure","exact":18_446_744_073_709_551_615_u64}),
        }),
        ..accepted("call-one", "first-parent")
    };
    let failed = store.record_call(terminal.clone(), running.revision)?;
    assert_eq!(failed.invocation.status, AgentInvocationStatus::Settled);
    assert_eq!(
        failed.invocation.outcome,
        Some(AgentInvocationOutcome::Failed)
    );
    assert_eq!(
        store.record_call(terminal, running.revision)?.revision,
        failed.revision
    );
    let later = AgentInvocationStore::locate_session(
        runtime.clone(),
        "session",
        "independent-invocation-generation",
    )?
    .ok_or_else(|| anyhow::anyhow!("lost original session"))?;
    let second = later.record_call(accepted("call-two", "later-parent"), 0)?;
    assert_eq!(second.owner.owner_run_id, "first-parent");
    assert_eq!(second.invocation.parent_run_id, "later-parent");
    assert_eq!(later.list_calls(Some("session"), None, 256)?.items.len(), 2);
    let count: i64 = database.read_blocking(None, |connection| {
            connection
                .query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')", [], |row| {
                    row.get(0)
                })
                .map_err(super::super::work_arrangement::react_error)
        })?;
    assert_eq!(count, 0);
    let exact = AgentInvocationStore::read_execution_result(runtime.as_ref(), "call-one")?
        .ok_or_else(|| anyhow::anyhow!("exact original call disappeared"))?;
    assert_eq!(exact.0.owner.owner_run_id, "first-parent");
    assert_eq!(
        exact
            .1
            .and_then(|value| value.get("exact").and_then(serde_json::Value::as_u64)),
        Some(u64::MAX)
    );
    assert!(AgentInvocationStore::read_execution(runtime.as_ref(), "genuinely-absent")?.is_none());
    assert_eq!(
        later
            .result("call-one")?
            .and_then(|value| value.get("exact").and_then(serde_json::Value::as_u64)),
        Some(u64::MAX)
    );
    assert_eq!(
        AgentInvocationStore::read_page(runtime.as_ref(), "first-parent", None, 256)?
            .items
            .len(),
        2
    );
    let todos = super::super::work_arrangement::WorkArrangementStore::bind(
        runtime,
        "first-parent",
        "independent-invocation-generation",
    )?;
    todos.update(
        super::super::work_arrangement::WorkTodoInput {
            todo_id: "todo".into(),
            content: "main owns progress".into(),
            status: super::super::work_arrangement::WorkTodoStatus::Completed,
        },
        0,
    )?;
    assert_eq!(
        later.call("call-one")?.map(|call| call.invocation.outcome),
        Some(Some(AgentInvocationOutcome::Failed))
    );
    Ok(())
}

#[test]
fn unstarted_success_late_outcome_and_session_replacement_are_rejected() -> Result<()> {
    let (_, _, store) = fixture()?;
    let first = store.record_call(accepted("call", "first-parent"), 0)?;
    let success = AgentInvocationInput {
        status: AgentInvocationStatus::Settled,
        outcome: Some(AgentInvocationOutcome::Completed),
        ..accepted("call", "first-parent")
    };
    assert!(store.record_call(success, first.revision).is_err());
    let rejected = AgentInvocationInput {
        status: AgentInvocationStatus::Settled,
        outcome: Some(AgentInvocationOutcome::Rejected),
        ..accepted("call", "first-parent")
    };
    let rejected = store.record_call(rejected, first.revision)?;
    assert!(
        store
            .record_call(
                AgentInvocationInput {
                    status: AgentInvocationStatus::Settled,
                    outcome: Some(AgentInvocationOutcome::Failed),
                    ..accepted("call", "first-parent")
                },
                rejected.revision
            )
            .is_err()
    );
    assert!(
        store
            .register_session(AgentSessionInput {
                session_id: "session".into(),
                agent_id: "replacement".into(),
                agent_role: "researcher".into(),
                conversation_id: "child-conversation".into()
            })
            .is_err()
    );
    Ok(())
}

#[test]
fn result_source_and_source_parent_scope_are_validated_before_commit() -> Result<()> {
    let (database, runtime, store) = fixture()?;
    store.record_call(accepted("call", "first-parent"), 0)?;
    let running = store.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Running,
            ..accepted("call", "first-parent")
        },
        1,
    )?;
    let wrong = AgentInvocationInput {
        status: AgentInvocationStatus::Settled,
        outcome: Some(AgentInvocationOutcome::Failed),
        result: Some(AgentInvocationResultInput {
            source_execution_id: "another-call".into(),
            source_event_id: None,
            value: serde_json::json!("must not commit"),
        }),
        ..accepted("call", "first-parent")
    };
    assert!(store.record_call(wrong, running.revision).is_err());
    assert_eq!(
        store.call("call")?.map(|value| value.invocation.status),
        Some(AgentInvocationStatus::Running)
    );
    let other = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database,
        "another-scope",
    )?);
    other.create_run(
        "foreign-parent",
        "another-scope",
        "foreign-conversation",
        "message",
        DomainProfile::General,
        "foreign goal",
        "chat",
        AttendedMode::Attended,
    )?;
    assert!(
        store
            .record_call(accepted("foreign-child", "foreign-parent"), 0)
            .is_err()
    );
    assert!(
        AgentInvocationStore::locate_session(
            other,
            "session",
            "independent-invocation-generation"
        )?
        .is_none()
    );
    let replacement =
        AgentInvocationStore::bind(runtime, "later-parent", "independent-invocation-generation")?;
    assert!(
        replacement
            .register_session(AgentSessionInput {
                session_id: "session".into(),
                agent_id: "agent-entity".into(),
                agent_role: "researcher".into(),
                conversation_id: "child-conversation".into()
            })
            .is_err()
    );
    Ok(())
}
