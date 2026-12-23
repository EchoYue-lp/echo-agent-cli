use super::super::agent_invocation_store::{
    AgentInvocationCommandInput, AgentInvocationCommandOperation, AgentInvocationCommandPhase,
    AgentInvocationInput, AgentInvocationOutcome, AgentInvocationResultInput,
    AgentInvocationStatus, AgentInvocationStore, AgentSessionInput,
};
use super::super::work_arrangement::{WorkArrangementStore, WorkTodoInput, WorkTodoStatus};
use super::super::{AttendedMode, DomainProfile, TaskRuntimeStore};
use echo_agent::sqlite::rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) fn evidence_root(name: &str) -> anyhow::Result<PathBuf> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| anyhow::anyhow!("restore evidence workspace missing"))?;
    let root = workspace
        .join(".echo-semantic/local/sqlite-restore-functional")
        .join(format!("{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root)?;
    Ok(root)
}

fn invocation_input(execution: &str, parent: &str) -> AgentInvocationInput {
    AgentInvocationInput {
        execution_id: execution.into(),
        session_id: "session".into(),
        parent_run_id: parent.into(),
        parent_execution_id: None,
        turn_id: "turn".into(),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    }
}

#[test]
fn readonly_component_inspection_counts_current_rows_without_replay() -> anyhow::Result<()> {
    let root = evidence_root("lightweight-current")?;
    let database = crate::state::sqlite::open_workspace_database(
        &root.join("source.sqlite"),
        "restore-test-generation",
        "workspace-test",
    )?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "workspace-test",
    )?);
    // 原产品顺序先注册 Run authority，再注册只读 inventory 要求的空 ToolRepo。
    crate::tool_execution::ensure_tool_execution_schema(&database)?;
    runtime.create_run(
        "running-run",
        "workspace-test",
        "conversation",
        "root",
        DomainProfile::General,
        "ordinary task",
        "restore-test",
        AttendedMode::Attended,
    )?;
    runtime.transition_run("running-run", super::super::TaskRunStatus::Running)?;
    let arrangement = WorkArrangementStore::bind(
        runtime.clone(),
        "running-run",
        database.product_data_generation(),
    )?;
    arrangement.update(
        WorkTodoInput {
            todo_id: "todo".into(),
            content: "retain current work".into(),
            status: WorkTodoStatus::Pending,
        },
        0,
    )?;

    let backup_path = root.join("backup.sqlite");
    database.backup_to(&backup_path)?;
    let bytes_before = std::fs::read(&backup_path)?;
    let inventory = crate::state::inspect_run_component_file(&backup_path)?;
    assert_eq!(inventory.runs, 1);
    assert_eq!(inventory.validated_records.get("work_todo"), Some(&1));
    assert_eq!(inventory.validated_records.get("tool_execution"), Some(&0));
    assert_eq!(std::fs::read(&backup_path)?, bytes_before);
    let connection = Connection::open_with_flags(
        &backup_path,
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let status: String = connection.query_row(
        "SELECT status FROM echo_product_task_run WHERE run_id='running-run'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(status, "running");
    assert!(!runtime.is_run_active("running-run"));
    let transcript_session_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM echo_product_conversation WHERE conversation_id='conversation')",
        [],
        |row| row.get(0),
    )?;
    assert!(
        !transcript_session_exists,
        "fixture conversation must be synthetic"
    );

    let orphan_path = root.join("orphan-todo.sqlite");
    database.backup_to(&orphan_path)?;
    {
        let connection = Connection::open(&orphan_path)?;
        let content_id = echo_agent::sqlite::put_json(
            &connection,
            echo_agent::sqlite::CODEC_JSON,
            &WorkTodoInput {
                todo_id: "orphan".into(),
                content: "missing session owner".into(),
                status: WorkTodoStatus::Pending,
            },
        )?;
        connection.execute(
            "INSERT INTO echo_product_task_todo(conversation_id,todo_id,status,revision,payload_content_id,updated_at) VALUES('missing-conversation','orphan','pending',?1,?2,'2026-11-17T00:00:00Z')",
            echo_agent::sqlite::rusqlite::params![
                echo_agent::sqlite::encode_sequence(1).to_vec(),
                content_id,
            ],
        )?;
    }
    crate::application_backup::inspect_application_snapshot(&orphan_path)?;
    assert!(
        crate::state::inspect_run_component_file(&orphan_path).is_err(),
        "session-scoped Todo without its original conversation must be rejected"
    );
    Ok(())
}

#[test]
fn corrupted_sqlite_is_rejected_without_modifying_the_input() -> anyhow::Result<()> {
    let root = evidence_root("damaged-snapshot")?;
    let bad = root.join("bad.sqlite");
    std::fs::write(&bad, b"not a sqlite database")?;
    let before = std::fs::read(&bad)?;
    assert!(crate::state::inspect_run_component_file(&bad).is_err());
    assert_eq!(std::fs::read(&bad)?, before);
    Ok(())
}

#[test]
fn restore_validation_rejects_tampered_invocation_identity_without_rewriting_snapshot()
-> anyhow::Result<()> {
    let root = evidence_root("invocation-identity")?;
    let database = crate::state::sqlite::open_workspace_database(
        &root.join("source.sqlite"),
        "restore-invocation-generation",
        "workspace-test",
    )?;
    crate::tool_execution::ensure_tool_execution_schema(&database)?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "workspace-test",
    )?);
    runtime.create_run(
        "owner-run",
        "workspace-test",
        "owner-conversation",
        "message",
        DomainProfile::General,
        "ordinary task",
        "restore-test",
        AttendedMode::Attended,
    )?;
    runtime.create_run(
        "other-run",
        "workspace-test",
        "other-conversation",
        "message",
        DomainProfile::General,
        "other task",
        "restore-test",
        AttendedMode::Attended,
    )?;
    let calls = AgentInvocationStore::bind(
        runtime.clone(),
        "owner-run",
        database.product_data_generation(),
    )?;
    calls.register_session(AgentSessionInput {
        session_id: "session".into(),
        agent_id: "agent".into(),
        agent_role: "researcher".into(),
        conversation_id: "child-conversation".into(),
    })?;
    let accepted = calls.record_call(invocation_input("execution", "owner-run"), 0)?;
    let running = calls.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Running,
            ..invocation_input("execution", "owner-run")
        },
        accepted.revision,
    )?;
    calls.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Completed),
            result: Some(AgentInvocationResultInput {
                source_execution_id: "execution".into(),
                source_event_id: None,
                value: serde_json::json!({"ok": true}),
            }),
            ..invocation_input("execution", "owner-run")
        },
        running.revision,
    )?;
    calls.record_command(
        AgentInvocationCommandInput {
            command_id: "command".into(),
            execution_id: "execution".into(),
            session_id: "session".into(),
            operation: AgentInvocationCommandOperation::Interrupt,
            message_sha256: None,
            phase: AgentInvocationCommandPhase::Persisted,
            observation: None,
            detail: None,
        },
        0,
    )?;

    let backup_path = root.join("backup.sqlite");
    database.backup_to(&backup_path)?;
    // 真实有效夹具必须先通过；新增的六类调用只读校验不得误拒正常快照。
    let valid = crate::state::inspect_run_component_file(&backup_path)?;
    assert_eq!(valid.validated_records.get("agent_session"), Some(&1));
    assert_eq!(
        valid.validated_records.get("session_active_invocation"),
        Some(&1)
    );
    assert_eq!(valid.validated_records.get("agent_invocation"), Some(&1));
    assert_eq!(
        valid.validated_records.get("agent_invocation_result"),
        Some(&1)
    );
    assert_eq!(
        valid.validated_records.get("agent_invocation_link"),
        Some(&1)
    );
    assert_eq!(
        valid.validated_records.get("agent_invocation_command"),
        Some(&1)
    );

    let tamper: [(&str, &str); 6] = [
        (
            "missing-link",
            "DELETE FROM echo_product_task_record WHERE record_kind='agent_invocation_link'",
        ),
        (
            "missing-head",
            "DELETE FROM echo_product_task_record WHERE record_kind='session_active_invocation'",
        ),
        (
            "missing-result-pin",
            "DELETE FROM echo_product_task_record WHERE record_kind='agent_invocation_result'",
        ),
        (
            "forged-status",
            "UPDATE echo_product_task_record SET status='forged' WHERE record_kind='agent_invocation'",
        ),
        (
            "duplicate-session-owner",
            "INSERT INTO echo_product_task_record(run_id,record_kind,record_id,status,position,payload_content_id) \
             SELECT 'other-run',record_kind,record_id,status,position,payload_content_id \
             FROM echo_product_task_record WHERE run_id='owner-run' AND record_kind='agent_session'",
        ),
        (
            "duplicate-execution-owner",
            "INSERT INTO echo_product_task_record(run_id,record_kind,record_id,status,position,payload_content_id) \
             SELECT 'other-run',record_kind,record_id,status,position,payload_content_id \
             FROM echo_product_task_record WHERE run_id='owner-run' AND record_kind='agent_invocation'",
        ),
    ];
    for (label, statement) in tamper {
        let path = root.join(format!("{label}.sqlite"));
        std::fs::copy(&backup_path, &path)?;
        {
            let connection = Connection::open(&path)?;
            connection.execute_batch(statement)?;
        }
        let before = std::fs::read(&path)?;
        assert!(
            crate::state::inspect_run_component_file(&path).is_err(),
            "{label} snapshot was accepted"
        );
        assert_eq!(
            std::fs::read(&path)?,
            before,
            "{label} inspection rewrote the snapshot"
        );
    }
    Ok(())
}

#[test]
fn restore_validation_accepts_consistent_result_notice_and_rejects_tampered_obligation()
-> anyhow::Result<()> {
    use super::super::weixin_delivery::{WeixinDeliveryTarget, notification_id};
    use super::super::{
        OccurrenceIdentity, OccurrenceRunRequest, TaskRunExecutionProfile, TaskRunStatus,
    };

    let root = evidence_root("result-notice-obligation")?;
    let database = crate::state::sqlite::open_workspace_database(
        &root.join("source.sqlite"),
        "restore-result-notice-generation",
        "workspace-test",
    )?;
    crate::tool_execution::ensure_tool_execution_schema(&database)?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "workspace-test",
    )?);
    let identity = OccurrenceIdentity {
        workspace_id: "workspace-test".to_string(),
        occurrence_id: "scheduled:notice-validation".to_string(),
        scheduler_task_id: "notice-task".to_string(),
        scheduled_at: chrono::Utc::now(),
    };
    let run_id = identity.run_id();
    let target = WeixinDeliveryTarget {
        source_im: None,
        wecom: None,
        account_id: "original-account".to_string(),
        credential_generation: "generation-uuid".to_string(),
        peer_id: "original-peer".to_string(),
        context_ref: "opaque-original-context-reference".to_string(),
        workspace_id: "workspace-test".to_string(),
        channel_conversation: "original-conversation".to_string(),
        definition_id: "original-definition".to_string(),
    };
    let request = OccurrenceRunRequest {
        identity: identity.clone(),
        conversation_id: "cron-notice-validation-conversation".to_string(),
        root_message_id: String::new(),
        domain_profile: DomainProfile::General,
        goal: "record a result notice obligation".to_string(),
        route: "cron".to_string(),
        attended_mode: AttendedMode::Unattended,
        execution_profile: TaskRunExecutionProfile::long_running(),
    };
    runtime.get_or_create_occurrence_run_with_weixin(&request, Some(&target))?;
    runtime.transition_run(&run_id, TaskRunStatus::Running)?;
    runtime.transition_run(&run_id, TaskRunStatus::Failed)?;
    let notice_id = notification_id(&run_id, &target)?;
    let notice_count: i64 = database.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT count(*) FROM echo_product_task_record \
                 WHERE run_id=?1 AND record_kind='result_notice_v1' AND record_id=?2",
                echo_agent::sqlite::rusqlite::params![run_id, notice_id],
                |row| row.get(0),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    assert_eq!(
        notice_count, 1,
        "terminal settlement must record exactly one result notice obligation"
    );

    let backup_path = root.join("backup.sqlite");
    database.backup_to(&backup_path)?;
    let valid = crate::state::inspect_run_component_file(&backup_path)?;
    assert_eq!(valid.validated_records.get("result_notice_v1"), Some(&1));

    let tamper: [(&str, &str); 3] = [
        (
            "forged-state",
            "UPDATE echo_product_task_record SET status='forged' WHERE record_kind='result_notice_v1'",
        ),
        (
            "forged-identity",
            "UPDATE echo_product_task_record SET record_id='forged-notice-identity' WHERE record_kind='result_notice_v1'",
        ),
        (
            "missing-admission",
            "DELETE FROM echo_product_task_record WHERE record_kind='admission'",
        ),
    ];
    for (label, statement) in tamper {
        let path = root.join(format!("{label}.sqlite"));
        std::fs::copy(&backup_path, &path)?;
        {
            let connection = Connection::open(&path)?;
            connection.execute_batch(statement)?;
        }
        let before = std::fs::read(&path)?;
        assert!(
            crate::state::inspect_run_component_file(&path).is_err(),
            "{label} snapshot was accepted"
        );
        assert_eq!(
            std::fs::read(&path)?,
            before,
            "{label} inspection rewrote the snapshot"
        );
    }
    Ok(())
}
