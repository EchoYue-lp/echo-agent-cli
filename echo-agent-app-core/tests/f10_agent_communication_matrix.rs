//! F10：保留会话控制/地址组事实与普通子调用通信的真实边界。
//! 通过公开应用bootstrap/SQL服务验证，不建立人工Agent组控制台或图调度。
use anyhow::{Context, Result, ensure};
use echo_agent::memory::NewConversation;
use echo_agent_app_core::api::{
    agent_control::{
        AgentControlError, AgentControlService, AgentGroupAction, AgentGroupMemberInput,
        AgentGroupToolRequest, AgentHandoffRequest, AgentResumePolicy, AgentResumeRequest,
        AgentSpawnRequest, ConversationTarget,
    },
    agent_router::AgentAddress,
    config::EkoConfig,
    infra::AgentCreateParams,
    runtime::{AgentRuntime, ApplicationLifecycleReason, ApplicationServices},
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
const AGENT_CONTROL: &str = include_str!("../src/agent_control.rs");
const OPS: &str = include_str!("../src/state/agent_control_ops.rs");
const WORKSPACE: &str = include_str!("../src/state/workspace_service.rs");
const DELEGATION: &str = include_str!("../src/delegation_scope.rs");
const ORDINARY_CONTROL: &str = include_str!("../src/ordinary_invocation_control.rs");
const SUBAGENT_PROMPT: &str = include_str!("../src/subagent_prompt.rs");
const FACTORY: &str = include_str!("../src/infra/factory.rs");
#[test]
fn production_paths_wire_the_full_matrix() {
    for operation in ["Spawn", "Resume", "Handoff", "Group"] {
        assert!(AGENT_CONTROL.contains(&format!("AgentControlOperation::{operation}")));
    }
    assert!(OPS.contains("impl crate::agent_control::AgentControlAppOps"));
    // 普通调用的原scope/parent lineage替代已退役节点uplink，不伪造next attempt。
    for source in [
        "subagent_lineage",
        "ChatToolExecutionScope::capture_child",
        "fn scope_execution",
        "fn settled",
    ] {
        assert!(DELEGATION.contains(source));
    }
    assert!(DELEGATION.contains("AgentInvocationStatus::Running"));
    assert!(ORDINARY_CONTROL.contains("send_message_tracked"));
    assert!(ORDINARY_CONTROL.contains("wait_for_drained"));
    assert!(ORDINARY_CONTROL.contains("wait_for_turn_settled"));
    assert!(!ORDINARY_CONTROL.contains("queued_for_next_attempt"));
    assert!(SUBAGENT_PROMPT.contains("intent \"escalate\""));
    assert!(SUBAGENT_PROMPT.contains("host may display public progress and tool activity"));
    assert!(
        SUBAGENT_PROMPT.contains("User-facing answers and approval requests go through the parent")
    );
    assert!(SUBAGENT_PROMPT.contains("do not converse with the user directly"));
    assert!(FACTORY.contains("register_subagent_message_tools"));
    assert!(FACTORY.contains("SubagentMessageTool::invocations_only()"));
    assert!(FACTORY.contains("configure_subagent_work_tools"));
    assert!(WORKSPACE.contains("self.connection.primary_agent()"));
    assert!(AGENT_CONTROL.contains("validate_ordinary_tool_source"));
    assert!(AGENT_CONTROL.contains("ordinary Agent message source differs from this invocation"));
}
fn request(
    action: AgentGroupAction,
    id: Option<String>,
    name: Option<&str>,
    leader: bool,
) -> AgentGroupToolRequest {
    AgentGroupToolRequest {
        action,
        group_id: id,
        name: name.map(str::to_owned),
        leader: leader.then(|| ConversationTarget {
            workspace_id: "global".into(),
            conversation_id: "leader-conversation".into(),
            workspace_generation: None,
        }),
        members: leader.then(|| {
            vec![AgentGroupMemberInput {
                workspace_id: "global".into(),
                conversation_id: "member-conversation".into(),
                subagent_role: "implementer".into(),
                label: Some("writer".into()),
            }]
        }),
        limit: 32,
    }
}
async fn group_crud(service: &AgentControlService) -> Result<()> {
    let create = service
        .group(request(
            AgentGroupAction::Create,
            None,
            Some("matrix"),
            true,
        ))
        .await?;
    let id = create["group_id"]
        .as_str()
        .context("create lost group_id")?
        .to_owned();
    let list = service
        .group(request(AgentGroupAction::List, None, None, false))
        .await?;
    assert_eq!(list["count"], 1);
    assert_eq!(list["groups"][0]["group_id"], id);
    let mut empty_update = request(
        AgentGroupAction::Update,
        Some(id.clone()),
        Some("matrix-v2"),
        true,
    );
    empty_update.members = Some(Vec::new());
    assert!(matches!(
        service.group(empty_update).await,
        Err(AgentControlError::Invalid(message))
            if message.contains("Agent group requires at least one Subagent member")
    ));
    let unchanged = service
        .group(request(AgentGroupAction::List, None, None, false))
        .await?;
    assert_eq!(unchanged, list);

    let mut update_request = request(
        AgentGroupAction::Update,
        Some(id.clone()),
        Some("matrix-v2"),
        true,
    );
    update_request.members = Some(vec![AgentGroupMemberInput {
        workspace_id: "global".into(),
        conversation_id: "member-conversation".into(),
        subagent_role: "implementer".into(),
        label: Some("updated writer".into()),
    }]);
    let update = service.group(update_request).await?;
    assert_eq!(update["name"], "matrix-v2");
    assert_eq!(update["group_id"], id);
    assert_eq!(
        update["members"],
        json!([{
            "workspace_id": "global",
            "conversation_id": "member-conversation",
            "subagent_role": "implementer",
            "label": "updated writer",
        }])
    );
    let listed = service
        .group(request(AgentGroupAction::List, None, None, false))
        .await?;
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["groups"][0], update);
    let delete = service
        .group(request(
            AgentGroupAction::Delete,
            Some(id.clone()),
            None,
            false,
        ))
        .await?;
    assert_eq!(delete["deleted"], true);
    assert_eq!(delete["group_id"], id);
    assert_eq!(
        service
            .group(request(AgentGroupAction::List, None, None, false))
            .await?["count"],
        0
    );
    Ok(())
}
async fn missing_leader(service: &AgentControlService) -> Result<()> {
    assert!(matches!(
        service
            .group(request(
                AgentGroupAction::Create,
                None,
                Some("incomplete"),
                false
            ))
            .await,
        Err(AgentControlError::Invalid(_))
    ));
    assert_eq!(
        service
            .group(request(AgentGroupAction::List, None, None, false))
            .await?["count"],
        0
    );
    Ok(())
}
async fn absent_app_ops(service: &AgentControlService) -> Result<()> {
    assert!(matches!(
        service
            .spawn(AgentSpawnRequest {
                goal: "explore the matrix".into(),
                title: None,
                workspace_id: None,
                first_message: None,
                start: true
            })
            .await,
        Err(AgentControlError::Runtime(_))
    ));
    assert!(matches!(
        service
            .resume(AgentResumeRequest {
                workspace_id: "global".into(),
                conversation_id: "leader-conversation".into(),
                resume_policy: AgentResumePolicy::TaskRun,
                run_id: Some("absent-run".into()),
                text: None
            })
            .await,
        Err(AgentControlError::Runtime(_))
    ));
    assert!(matches!(
        service
            .handoff(AgentHandoffRequest {
                workspace_id: "global".into(),
                conversation_id: "leader-conversation".into(),
                destination_workspace_id: "other".into(),
                follow_up: None
            })
            .await,
        Err(AgentControlError::Runtime(_))
    ));
    Ok(())
}
async fn production_scenario(root: &Path, mode: &str) -> Result<()> {
    let runtime = AgentRuntime::bootstrap(
        &EkoConfig::default(),
        AgentCreateParams {
            context_prepared_by_invocation: true,
            working_dir: Some(root.into()),
            workspace_data_root: Some(root.join("user")),
            conversation_id: Some("leader-conversation".into()),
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
    for conversation in ["leader-conversation", "member-conversation"] {
        scoped
            .ensure_conversation(NewConversation {
                conversation_id: conversation.into(),
                user_id: "f10-isolated".into(),
                agent_type: None,
                title: Some(conversation.into()),
            })
            .await?;
    }
    let store = scoped.task_runtime().context("original runtime absent")?;
    let db = store
        .sqlite_database()
        .context("original SQLite owner absent")?;
    ensure!(db.same_owner(&scoped.sqlite_database().map_err(anyhow::Error::msg)?));
    // 无app_ops的read/control服务不得假造spawn/resume/handoff准入。
    let service = AgentControlService::for_invocation_reads(
        &scoped,
        app.agent_router.clone(),
        app.workspace.registry.clone(),
    )?;
    let assertions = match mode {
        "crud" => group_crud(&service).await,
        "missing-leader" => missing_leader(&service).await,
        "absent-app-ops" => absent_app_ops(&service).await,
        _ => Err(anyhow::anyhow!("unknown scenario")),
    };
    let fk = db.read_blocking(None, |connection| {
        let mut statement = connection
            .prepare("PRAGMA foreign_key_check")
            .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?;
        let mut rows = statement
            .query([])
            .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?;
        Ok(rows
            .next()
            .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?
            .is_none())
    })?;
    drop((service, db, store, scoped, app));
    let receipt = services
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    ensure!(
        receipt.is_clean(),
        "production lifecycle did not settle: {receipt:?}"
    );
    drop(runtime);
    assertions?;
    ensure!(fk, "group/control broke original foreign keys");
    std::fs::write(
        root.join("f10-report.json"),
        serde_json::to_vec_pretty(
            &json!({"scenario":mode,"foreign_keys_valid":fk,"actual_lifecycle_clean":true}),
        )?,
    )?;
    Ok(())
}
async fn isolated(selector: &str, mode: &str) -> Result<()> {
    const CHILD: &str = "ECHO_F10_ORIGINAL_MATRIX_CHILD";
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
            production_scenario(&root, mode),
        )
        .await?;
    }
    let evidence=workspace.join(".echo-semantic/local/sqlite-goal-20261113-r01/finalization-r01/no-dag-adoption-r101/f10-runs");
    std::fs::create_dir_all(&evidence)?;
    let root = tempfile::Builder::new()
        .prefix("original-matrix-")
        .tempdir_in(evidence)?
        .keep();
    std::fs::create_dir(root.join("user"))?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", selector, "--nocapture", "--test-threads=1"])
        .env(CHILD, &root)
        .env("EKO_DATA_DIR", root.join("user"))
        .output()?;
    std::fs::write(root.join("child.stdout"), &output.stdout)?;
    std::fs::write(root.join("child.stderr"), &output.stderr)?;
    std::fs::write(
        root.join("child-exit.json"),
        serde_json::to_vec_pretty(
            &json!({"exit_code":output.status.code(),"selector":selector,"scenario":mode}),
        )?,
    )?;
    ensure!(
        output.status.success(),
        "production matrix child failed; evidence={}",
        root.display()
    );
    let report: Value = serde_json::from_slice(&std::fs::read(root.join("f10-report.json"))?)?;
    assert_eq!(report["scenario"], mode);
    assert_eq!(report["foreign_keys_valid"], true);
    assert_eq!(report["actual_lifecycle_clean"], true);
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_crud_round_trips_through_the_tool_service() -> Result<()> {
    isolated("group_crud_round_trips_through_the_tool_service", "crud").await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_create_without_leader_is_rejected() -> Result<()> {
    isolated("group_create_without_leader_is_rejected", "missing-leader").await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_resume_handoff_fail_closed_without_app_ops() -> Result<()> {
    isolated(
        "spawn_resume_handoff_fail_closed_without_app_ops",
        "absent-app-ops",
    )
    .await
}
#[test]
fn agent_address_round_trips_for_group_authority() {
    let workspace = echo_agent_app_core::api::workspace::WorkspaceId::from_raw("global".into());
    let address = AgentAddress::new(workspace, "conv-1");
    assert_eq!(address.conversation_id, "conv-1");
    assert_eq!(address.workspace_id.as_str(), "global");
}
