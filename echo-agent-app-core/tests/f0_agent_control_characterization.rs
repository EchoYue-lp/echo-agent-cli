//! F0：原会话路由与普通调用控制；图专用原断言保存在Goal evidence。
//! Source断言只签装配表面；运行断言经公开bootstrap取得原scope/SQL，不手造调用行。
use anyhow::{Context, Result, ensure};
use echo_agent::memory::NewConversation;
use echo_agent_app_core::api::{
    agent_control::{
        AgentControlError, AgentControlService, AgentTarget, OrdinaryInvocationTarget,
    },
    agent_router::AgentAddress,
    config::EkoConfig,
    infra::AgentCreateParams,
    runtime::{AgentRuntime, ApplicationLifecycleReason, ApplicationServices},
    tasks::task_runtime::{
        AttendedMode, DomainProfile, RunGoalActorSource, StoreError,
        agent_invocation_store::AgentInvocationCommandPhase,
    },
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
const AGENT_ROUTER_INBOX: &str = include_str!("../src/agent_router/inbox.rs");
const AGENT_ROUTER_ROUTER: &str = include_str!("../src/agent_router/router.rs");
const ORDINARY_CONTROL: &str = include_str!("../src/ordinary_invocation_control.rs");
const DELEGATION: &str = include_str!("../src/delegation_scope.rs");
const TASK_RUNTIME_REGISTER: &str = include_str!("../src/tasks/task_runtime/register.rs");
const TASK_RUNTIME_TYPES: &str = include_str!("../src/tasks/task_runtime/types.rs");
const TOOL_EXPOSURE: &str = include_str!("../src/tool_exposure.rs");
const INFRA: &str = include_str!("../src/infra/factory.rs");
const DELIVERY: &str = include_str!("../src/state/agent_delivery.rs");
const DIRECTORY: &str = include_str!("../src/state/agent_directory.rs");
const WORKSPACE: &str = include_str!("../src/state/workspace_service.rs");
const STATE_TESTS: &str = include_str!("../src/state/tests.rs");
const AGENT_CONTROL: &str = include_str!("../src/agent_control.rs");
const FRAMEWORK_AGENT_TOOL: &str =
    include_str!("../../../echo-agent/src/tools/builtin/agent_dispatch.rs");
const FRAMEWORK_REACT: &str = include_str!("../../../echo-agent/src/agent/react/mod.rs");
#[test]
fn authority_definitions_register_and_reach_production_paths() {
    assert!(AGENT_ROUTER_INBOX.contains("pub struct AgentRouter"));
    for symbol in [
        "pub async fn enqueue",
        "pub async fn pending",
        "pub async fn records",
    ] {
        assert!(AGENT_ROUTER_ROUTER.contains(symbol));
    }
    for symbol in [
        "load_ordinary_invocation",
        "message_ordinary_invocation",
        "interrupt_ordinary_invocation",
    ] {
        assert!(ORDINARY_CONTROL.contains(symbol));
    }
    for symbol in [
        "fn started",
        "fn agent_ready",
        "fn settled",
        "fn scope_execution",
    ] {
        assert!(DELEGATION.contains(symbol));
    }
    for state in ["Accepted", "Running", "Settled"] {
        assert!(DELEGATION.contains(&format!("AgentInvocationStatus::{state}")));
    }
    assert!(FRAMEWORK_AGENT_TOOL.contains("pub struct AgentDispatchTool"));
    assert!(FRAMEWORK_AGENT_TOOL.contains("\"agent_tool\""));
    assert!(FRAMEWORK_REACT.contains("AgentDispatchTool::new"));
    assert!(FRAMEWORK_REACT.contains("config.register_agent_dispatch_tool"));
    assert!(INFRA.contains("register_agent_dispatch_tool"));
    assert!(TASK_RUNTIME_REGISTER.contains("register_run_tools_on_agent"));
    assert!(TASK_RUNTIME_REGISTER.contains("remove_application_retired_tools"));
    assert!(INFRA.contains("remove_application_graph_tools"));
    assert!(INFRA.contains("remove_application_retired_tools"));
    for symbol in [
        "WorkTodoUpdateTool::new",
        "WorkTodoListTool::new",
        "CheckRunStatusTool",
        "CancelRunTool",
    ] {
        assert!(TASK_RUNTIME_REGISTER.contains(symbol));
    }
    assert!(!TASK_RUNTIME_REGISTER.contains("ExecuteTaskTool::new"));
    for retired in ["GoalCheckTool", "GoalCompleteTool"] {
        assert!(!TASK_RUNTIME_REGISTER.contains(retired));
    }
    assert!(TOOL_EXPOSURE.contains("WORK_ARRANGEMENT_TOOLS"));
    for tool in [
        "agent_list",
        "agent_message",
        "agent_followup",
        "agent_wait",
    ] {
        assert!(AGENT_CONTROL.contains(&format!("\"{tool}\"")));
    }
    assert!(DELIVERY.contains("self.owner.agent_router.enqueue(message).await?"));
    assert!(DELIVERY.contains("self.kick_agent_delivery(target)?"));
}
#[test]
fn conversation_address_and_ordinary_invocation_identity_are_distinct_axes() -> Result<()> {
    let source = AgentAddress::new(
        echo_agent_app_core::api::workspace::WorkspaceId::from_name("workspace-a"),
        "conversation-1",
    );
    let other = AgentAddress::new(
        echo_agent_app_core::api::workspace::WorkspaceId::from_name("workspace-b"),
        "conversation-1",
    );
    assert_ne!(source, other);
    assert_eq!(source.workspace_id.as_str(), "workspace-a");
    assert_eq!(source.conversation_id, "conversation-1");
    // Pure wire fixture: no current invocation is inserted or considered live.
    let target = OrdinaryInvocationTarget {
        workspace_id: "workspace-a".into(),
        parent_run_id: "run-1".into(),
        session_id: "session-1".into(),
        execution_id: "execution-1".into(),
        scope_generation: "durable-generation".into(),
    };
    let encoded = serde_json::to_value(AgentTarget::AgentInvocation {
        target: target.clone(),
    })?;
    assert_eq!(encoded["type"], "agent_invocation");
    for field in [
        "workspace_id",
        "parent_run_id",
        "session_id",
        "execution_id",
        "scope_generation",
    ] {
        assert!(
            encoded.get(field).is_some(),
            "identity field missing: {field}"
        );
    }
    for retired in [
        "task_id",
        "plan_revision",
        "attempt",
        "claim_id",
        "command_id",
        "conversation_id",
    ] {
        assert!(
            encoded.get(retired).is_none(),
            "unrelated identity copied: {retired}"
        );
    }
    assert_eq!(
        serde_json::from_value::<AgentTarget>(encoded)?,
        AgentTarget::AgentInvocation { target }
    );
    assert!(TASK_RUNTIME_TYPES.contains("pub workspace_id: String"));
    assert!(TASK_RUNTIME_TYPES.contains("pub conversation_id: String"));
    Ok(())
}
async fn original_scope_rejections(root: &Path) -> Result<()> {
    let runtime = AgentRuntime::bootstrap(
        &EkoConfig::default(),
        AgentCreateParams {
            context_prepared_by_invocation: true,
            working_dir: Some(root.into()),
            workspace_data_root: Some(root.join("user")),
            conversation_id: Some("f0-conversation".into()),
            ..Default::default()
        },
        root.join("user/mcp.json"),
    )
    .await?;
    let services = ApplicationServices::compose(
        &runtime,
        None,
        None,
        echo_agent::tools::permission::PermissionMode::Default,
    )
    .await?;
    let app = services.app_state.clone();
    let scoped = app
        .workspace_access()
        .chat_runtime_for_scope("global")
        .await?;
    scoped
        .ensure_conversation(NewConversation {
            conversation_id: "f0-conversation".into(),
            user_id: "f0-isolated".into(),
            agent_type: None,
            title: Some("F0 control source".into()),
        })
        .await?;
    let store = scoped
        .task_runtime()
        .context("original TaskRuntime absent")?;
    let db = store
        .sqlite_database()
        .context("original database absent")?;
    ensure!(db.same_owner(&scoped.sqlite_database().map_err(anyhow::Error::msg)?));
    let service = AgentControlService::for_invocation_reads(
        &scoped,
        app.agent_router.clone(),
        app.workspace.registry.clone(),
    )?;
    let assertions = async {
        let run = store.create_run("f0-run", "global", "f0-conversation", "f0-message", DomainProfile::General, "original goal", "agent_autonomous", AttendedMode::Attended)?;
        let before = store.list_events(&run.run_id, 0)?.len();
        let error = store.update_run_goal(&run.run_id, run.goal_revision + 1, "must not replace original goal", "stale caller", RunGoalActorSource::Cli).err().context("stale Goal revision was accepted")?;
        assert!(matches!(error, StoreError::GoalConflict { .. }));
        assert_eq!(store.get_run(&run.run_id)?.context("original run disappeared")?.goal_sha256, run.goal_sha256);
        assert_eq!(store.list_events(&run.run_id, 0)?.len(), before);
        let original = OrdinaryInvocationTarget { workspace_id: "global".into(), parent_run_id: run.run_id.clone(), session_id: "absent-original-session".into(), execution_id: "absent-original-execution".into(), scope_generation: db.product_data_generation().into() };
        let mut foreign = original.clone(); foreign.workspace_id = "different-owner".into();
        assert!(matches!(service.inspect(AgentTarget::AgentInvocation { target:foreign }).await, Err(AgentControlError::TargetUnavailable(_))));
        let mut incomplete = original.clone(); incomplete.scope_generation.clear();
        assert!(matches!(service.inspect(AgentTarget::AgentInvocation { target:incomplete }).await, Err(AgentControlError::Invalid(_))));
        let mut stale = original.clone(); stale.scope_generation.push_str("-retired");
        assert!(matches!(service.inspect(AgentTarget::AgentInvocation { target:stale }).await, Err(AgentControlError::Runtime(_))));
        assert!(matches!(service.inspect(AgentTarget::AgentInvocation { target:original }).await, Err(AgentControlError::Runtime(_))));
        let count = db.read_blocking(None, |connection| connection.query_row("SELECT COUNT(*) FROM echo_product_task_record WHERE record_kind IN ('agent_session','agent_invocation','agent_invocation_command')", [], |row| row.get::<_, i64>(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
        assert_eq!(count, 0, "cold inspection fabricated current sessions/calls/commands");
        assert_eq!(store.list_events(&run.run_id, 0)?.len(), before); Ok::<(), anyhow::Error>(())
    }.await;
    drop((service, store, db, scoped, app));
    let receipt = services
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    ensure!(
        receipt.is_clean(),
        "original lifecycle did not settle: {receipt:?}"
    );
    drop(runtime);
    assertions?;
    std::fs::write(
        root.join("f0-report.json"),
        serde_json::to_vec_pretty(
            &json!({ "goal_conflict_rejected":true,"foreign_incomplete_stale_absent_rejected":4,"fabricated_current_rows":0,"lifecycle_clean":true }),
        )?,
    )?;
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_goal_and_ordinary_scope_are_rejected_without_manufacturing_current_rows()
-> Result<()> {
    const SELECTOR: &str =
        "stale_goal_and_ordinary_scope_are_rejected_without_manufacturing_current_rows";
    const CHILD: &str = "ECHO_F0_ORIGINAL_SCOPE_CHILD";
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("workspace absent")?;
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        ensure!(root.is_absolute() && root.starts_with(workspace.join(".echo-semantic/local")));
        ensure!(std::env::var_os("EKO_DATA_DIR").map(PathBuf::from) == Some(root.join("user")));
        return tokio::time::timeout(
            std::time::Duration::from_secs(90),
            original_scope_rejections(&root),
        )
        .await?;
    }
    let evidence=workspace.join(".echo-semantic/local/sqlite-goal-20261113-r01/finalization-r01/no-dag-adoption-r101/f0-runs");
    std::fs::create_dir_all(&evidence)?;
    let root = tempfile::Builder::new()
        .prefix("original-scope-")
        .tempdir_in(evidence)?
        .keep();
    std::fs::create_dir(root.join("user"))?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", SELECTOR, "--nocapture", "--test-threads=1"])
        .env(CHILD, &root)
        .env("EKO_DATA_DIR", root.join("user"))
        .output()?;
    std::fs::write(root.join("child.stdout"), &output.stdout)?;
    std::fs::write(root.join("child.stderr"), &output.stderr)?;
    std::fs::write(
        root.join("child-exit.json"),
        serde_json::to_vec_pretty(&json!({"exit_code":output.status.code(),"selector":SELECTOR}))?,
    )?;
    ensure!(
        output.status.success(),
        "production child failed; evidence={}",
        root.display()
    );
    let report: Value = serde_json::from_slice(&std::fs::read(root.join("f0-report.json"))?)?;
    assert_eq!(report["foreign_incomplete_stale_absent_rejected"], 4);
    assert_eq!(report["fabricated_current_rows"], 0);
    assert_eq!(report["lifecycle_clean"], true);
    Ok(())
}
#[test]
fn stale_workspace_is_checked_by_original_conversation_and_invocation_owners() {
    assert!(DIRECTORY.contains("ConversationNotFound {"));
    assert!(WORKSPACE.contains("workspace '{workspace_id}' is not registered"));
    assert!(DIRECTORY.contains("async fn validate_agent_address("));
    assert!(ORDINARY_CONTROL.contains("target.workspace_id"));
    assert!(
        ORDINARY_CONTROL.contains("call.owner.product_data_generation != target.scope_generation")
    );
    assert!(AGENT_CONTROL.contains("validate_workspace_generation"));
}
#[test]
fn cold_start_and_active_message_boundaries_remain_separate_from_invocation_control() {
    assert!(
        STATE_TESTS
            .contains("async fn agent_delivery_cold_starts_target_and_routes_correlated_reply")
    );
    assert!(STATE_TESTS.contains("live_message.message_id = \"live-steer\""));
    assert!(
        STATE_TESTS
            .contains("record.phase == crate::agent_router::AgentDeliveryPhase::TurnSettled")
    );
    assert!(
        STATE_TESTS
            .contains("assert_eq!(live_record.turn_id.as_deref(), Some(\"active-target-turn\"))")
    );
    assert!(ORDINARY_CONTROL.contains("AgentInvocationCommandPhase"));
    assert!(ORDINARY_CONTROL.contains("send_message_tracked"));
    assert!(AGENT_CONTROL.contains("pub async fn wait"));
    assert!(AGENT_CONTROL.contains("pub async fn followup"));
    assert!(!ORDINARY_CONTROL.contains("pub async fn wait"));
    assert!(!ORDINARY_CONTROL.contains("pub async fn followup"));
}
#[test]
fn control_receipt_phase_preserves_queue_consumption_and_turn_settlement() -> Result<()> {
    for (phase, wire) in [
        (AgentInvocationCommandPhase::Persisted, "persisted"),
        (
            AgentInvocationCommandPhase::MailboxAccepted,
            "mailbox_accepted",
        ),
        (AgentInvocationCommandPhase::Drained, "drained"),
        (AgentInvocationCommandPhase::TurnSettled, "turn_settled"),
    ] {
        assert_eq!(serde_json::to_value(phase)?, json!(wire));
    }
    Ok(())
}
