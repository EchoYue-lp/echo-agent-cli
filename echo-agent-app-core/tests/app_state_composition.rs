//! 公开装配、原工作区归属与退出回执。每次启动都在独立进程和空用户根执行。
use anyhow::{Context, Result, ensure};
use echo_agent::{memory::NewConversation, tools::permission::PermissionMode};
use echo_agent_app_core::api::{
    config::EkoConfig,
    infra::AgentCreateParams,
    runtime::{
        AgentRuntime, ApplicationLifecycleOwner, ApplicationLifecycleReason, ApplicationServices,
    },
    scheduler::ScheduleService,
    workspace::WorkspaceKind,
};
use std::{path::Path, sync::Arc, time::Duration};

async fn composed_generation(root: &Path) -> Result<()> {
    let user = root.join("user");
    let runtime = AgentRuntime::bootstrap(
        &EkoConfig::default(),
        AgentCreateParams {
            context_prepared_by_invocation: true,
            working_dir: Some(root.into()),
            workspace_data_root: Some(user.clone()),
            conversation_id: Some("composition-chat".to_owned()),
            ..Default::default()
        },
        user.join("mcp.json"),
    )
    .await?;
    let services =
        ApplicationServices::compose(&runtime, None, None, PermissionMode::Default).await?;
    let app = services.app_state.clone();
    let checks = async {
        ensure!(app.connection.has_pool());
        ensure!(Arc::ptr_eq(
            app.command_cell_runtime
                .as_ref()
                .context("command owner missing")?,
            &runtime.command_cell_runtime
        ));
        ensure!(Arc::ptr_eq(
            app.connection.pool.as_ref().context("pool missing")?,
            &services.pool
        ));
        let schedule = ScheduleService::for_app(&app).map_err(anyhow::Error::msg)?;
        assert!(schedule.list_task_snapshots().await.is_empty());
        let access = app.workspace_access();
        let global = access.chat_runtime_for_scope("global").await?;
        let global_db = global.sqlite_database().map_err(anyhow::Error::msg)?;
        let tasks = global.task_runtime().context("missing global task owner")?;
        assert!(
            tasks
                .sqlite_database()
                .context("missing task database")?
                .same_owner(&global_db)
        );
        let conversation = global
            .ensure_conversation(NewConversation {
                conversation_id: "composition-chat".into(),
                user_id: "local-test".into(),
                agent_type: None,
                title: Some("original".into()),
            })
            .await?;
        assert_eq!(conversation.conversation_id, "composition-chat");
        let (created, new) = app
            .workspace_service()
            .create_workspace_owned(
                "secondary",
                WorkspaceKind::General,
                Some(root.join("secondary")),
            )
            .await?;
        assert!(new);
        let scoped = access.chat_runtime_for_scope(created.id.as_str()).await?;
        assert_eq!(scoped.execution_scope().workspace_id(), created.id.as_str());
        let secondary = scoped.sqlite_database().map_err(anyhow::Error::msg)?;
        assert!(!secondary.same_owner(&global_db));
        assert!(
            scoped
                .task_runtime()
                .context("missing local task owner")?
                .sqlite_database()
                .context("missing local database")?
                .same_owner(&secondary)
        );
        let before = app.workspace_access().current_workspace().await;
        assert!(
            access
                .workspace_control_for_generation(created.id.as_str(), "foreign-generation")
                .await
                .is_err()
        );
        assert_eq!(
            before.map(|v| v.id),
            app.workspace_access()
                .current_workspace()
                .await
                .map(|v| v.id)
        );
        drop(scoped);
        drop(secondary);
        app.workspace_service()
            .switch_workspace_registered(created.id.clone())
            .await?;
        assert_eq!(
            access
                .current_chat_runtime()
                .await?
                .execution_scope()
                .workspace_id(),
            created.id.as_str()
        );
        assert!(
            global
                .sqlite_database()
                .map_err(anyhow::Error::msg)?
                .same_owner(&global_db)
        );
        app.workspace_service().exit_workspace().await?;
        assert_eq!(
            access
                .current_chat_runtime()
                .await?
                .execution_scope()
                .workspace_id(),
            "global"
        );
        assert!(
            app.models()
                .set_default_model_owned("missing-configured-model")
                .await
                .is_err()
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    drop(app);
    let receipt = services
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    ensure!(
        receipt.is_clean(),
        "composition did not settle: {receipt:?}"
    );
    checks
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn composed_services_keep_the_original_scope_and_settle_once() -> Result<()> {
    const NAME: &str = "composed_services_keep_the_original_scope_and_settle_once";
    const CHILD: &str = "ECHO_R04_COMPOSITION_NONCE";
    if let Some(nonce) = std::env::var_os(CHILD) {
        let root = std::env::current_dir()?;
        ensure!(uuid::Uuid::parse_str(&nonce.to_string_lossy()).is_ok());
        ensure!(std::fs::read_to_string(root.join("child.nonce"))? == nonce.to_string_lossy());
        ensure!(
            std::env::var_os("EKO_DATA_DIR").map(std::path::PathBuf::from)
                == Some(root.join("user"))
        );
        return tokio::time::timeout(Duration::from_secs(90), composed_generation(&root)).await?;
    }
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    for sub in ["user", "home", "secondary"] {
        std::fs::create_dir(root.join(sub))?;
    }
    let nonce = uuid::Uuid::new_v4().to_string();
    std::fs::write(root.join("child.nonce"), &nonce)?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", NAME, "--test-threads=1", "--nocapture"])
        .current_dir(&root)
        .env(CHILD, &nonce)
        .env("HOME", root.join("home"))
        .env("EKO_DATA_DIR", root.join("user"))
        .output()?;
    let out = String::from_utf8_lossy(&child.stdout);
    ensure!(
        child.status.success() && out.contains("1 passed; 0 failed"),
        "composition child failed: {out} {}",
        String::from_utf8_lossy(&child.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn bootstrap_rollback_settles_command_flow_before_product_data_join() -> Result<()> {
    use echo_agent_app_core::api::{
        chat_event_log::ChatEventLog, product_data_io::ProductDataIoService,
        tasks::task_runtime::command_cells::CommandCellRuntimeService,
    };
    let temp = tempfile::tempdir()?;
    let io = ProductDataIoService::new();
    let events = Arc::new(ChatEventLog::open(
        temp.path().join("events"),
        Default::default(),
    )?);
    let cells = CommandCellRuntimeService::new(
        Arc::new(echo_agent::sandbox::SandboxManager::local_sandbox()),
        events,
        io.clone(),
    )
    .map_err(anyhow::Error::msg)?;
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut owner = ApplicationLifecycleOwner::new(cancel.clone());
    owner.bind_product_data_io(io);
    owner.bind_command_cell_runtime(cells);
    let receipt = tokio::time::timeout(Duration::from_secs(2), async {
        owner
            .settle(
                ApplicationLifecycleReason::BootstrapRollback,
                Some(anyhow::anyhow!("injected recovery failure")),
            )
            .await
            .wait_final()
            .await
    })
    .await?;
    assert!(cancel.is_cancelled());
    assert_eq!(
        receipt.reason,
        ApplicationLifecycleReason::BootstrapRollback
    );
    assert_eq!(
        receipt.primary_error.as_deref(),
        Some("injected recovery failure")
    );
    assert!(
        receipt.failures.is_empty(),
        "rollback left cleanup failures: {receipt:?}"
    );
    Ok(())
}
