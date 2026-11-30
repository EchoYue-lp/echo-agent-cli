//! R4 integration contracts for the app-core physical boundary.
//!
//! Cross-module consumers use this file to verify the supported facade and
//! wire-level behavior. Authority-specific state-machine tests remain next to
//! their implementation because they require private seams.

use echo_agent_app_core::api::{
    AppState,
    agent_router::AgentAddress,
    chat_event_log::ChatEventRetention,
    tasks::task_runtime::{
        AttendedMode, DomainProfile, TaskRun, TaskRunStatus,
        agent_invocation_store::{AgentInvocationInput, AgentInvocationStatus},
        task_goal_sha256,
        work_arrangement::{WorkRecordIdentity, WorkTodo, WorkTodoInput, WorkTodoStatus},
    },
};

#[test]
fn facade_exposes_each_app_authority_without_duplicate_types() -> Result<(), String> {
    let address = AgentAddress::new(
        echo_agent_app_core::api::workspace::WorkspaceId::from_name("r4-workspace"),
        "r4-conversation",
    );
    assert_eq!(address.conversation_id, "r4-conversation");

    // Public wire fixtures only; these values do not register a runtime or
    // manufacture SQL current records/live invocation authority.
    let run = TaskRun {
        domain_binding: None,
        run_id: "run:r4".to_string(),
        workspace_id: "r4-workspace".to_string(),
        conversation_id: "r4-conversation".to_string(),
        root_message_id: "r4-message".to_string(),
        domain_profile: DomainProfile::General,
        goal_revision: 1,
        goal: "r4-goal".to_string(),
        goal_sha256: task_goal_sha256("r4-goal"),
        status: TaskRunStatus::Pending,
        route: "agent_autonomous".to_string(),
        attended_mode: AttendedMode::Attended,
        attachments: Vec::new(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    assert_eq!(run.run_id, "run:r4");
    let todo = WorkTodo {
        owner: WorkRecordIdentity {
            database_id: "r4-wire-db".into(),
            product_data_generation: "r4-durable-generation".into(),
            scope_id: run.workspace_id.clone(),
            scope_generation: "r4-durable-generation".into(),
            owner_run_id: run.run_id.clone(),
            owner_conversation_id: run.conversation_id.clone(),
        },
        revision: 1,
        item: WorkTodoInput {
            todo_id: "r4-todo".into(),
            content: "Inspect original boundary".into(),
            status: WorkTodoStatus::Pending,
        },
    };
    let call = AgentInvocationInput {
        execution_id: "r4-execution".into(),
        session_id: "r4-session".into(),
        parent_run_id: run.run_id.clone(),
        parent_execution_id: None,
        turn_id: "r4-child-turn".into(),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    };
    assert_eq!(todo.owner.owner_run_id, call.parent_run_id);
    assert_ne!(todo.item.todo_id, call.execution_id);
    let run_wire = serde_json::to_value(&run).map_err(|error| error.to_string())?;
    assert!(run_wire.get("plan_id").is_none());
    let restored: TaskRun =
        serde_json::from_value(run_wire.clone()).map_err(|error| error.to_string())?;
    assert_eq!(
        serde_json::to_value(restored).map_err(|error| error.to_string())?,
        run_wire
    );
    let todo_wire = serde_json::to_value(&todo).map_err(|error| error.to_string())?;
    assert_eq!(todo_wire["revision"], "1");
    for retired in ["task_id", "dependencies", "executor", "claim_id"] {
        assert!(todo_wire.get(retired).is_none());
    }
    assert_eq!(
        serde_json::from_value::<WorkTodo>(todo_wire).map_err(|error| error.to_string())?,
        todo
    );

    let _retention = ChatEventRetention::default();
    let _app_state: Option<AppState> = None;
    Ok(())
}

#[test]
fn physical_authority_split_and_bypass_contract_are_present() {
    let lib = include_str!("../src/lib.rs");
    let facade = include_str!("../src/api/mod.rs");
    for module in [
        "agent_pool",
        "agent_router",
        "chat_event_log",
        "extension_control",
        "infra",
        "plugin_runtime",
        "state",
        "tasks",
    ] {
        assert!(
            lib.contains(&format!("pub(crate) mod {module};")),
            "implementation module escaped facade: {module}"
        );
        assert!(
            facade.contains(&format!("pub mod {module}")),
            "facade omitted authority module: {module}"
        );
    }
    let source_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for old_path in [
        "agent_pool.rs",
        "agent_router.rs",
        "chat_event_log.rs",
        "extension_control.rs",
        "infra.rs",
        "plugin_runtime.rs",
        "state.rs",
        "tasks/task_runtime/store.rs",
        "tasks/task_runtime/executor.rs",
    ] {
        assert!(
            !source_root.join(old_path).exists(),
            "deleted aggregate path still exists: {old_path}"
        );
    }
}

#[test]
fn retention_wire_round_trip_stays_facade_compatible() -> Result<(), String> {
    let address = AgentAddress::new(
        echo_agent_app_core::api::workspace::WorkspaceId::from_name("wire-workspace"),
        "wire-conversation",
    );
    let encoded = serde_json::to_string(&address).map_err(|error| error.to_string())?;
    let decoded: AgentAddress =
        serde_json::from_str(&encoded).map_err(|error| error.to_string())?;
    assert_eq!(decoded, address);
    let call = AgentInvocationInput {
        execution_id: "wire-execution".into(),
        session_id: "wire-session".into(),
        parent_run_id: "wire-run".into(),
        parent_execution_id: None,
        turn_id: "wire-child-turn".into(),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    };
    let value = serde_json::to_value(&call).map_err(|error| error.to_string())?;
    for retired in ["task_id", "attempt", "plan_revision", "claim_id"] {
        assert!(value.get(retired).is_none());
    }
    let restored: AgentInvocationInput =
        serde_json::from_value(value).map_err(|error| error.to_string())?;
    assert_eq!(restored, call);
    let _retention = ChatEventRetention::default();
    Ok(())
}
