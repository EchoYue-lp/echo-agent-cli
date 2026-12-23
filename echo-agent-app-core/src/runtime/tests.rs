use super::*;
use echo_agent::intent::IntentClassifier;

fn run_isolated_bootstrap_test(name: &str) -> anyhow::Result<bool> {
    if std::env::var_os("EKO_BOOTSTRAP_ISOLATED").is_some() {
        return Ok(false);
    }
    let temp = tempfile::tempdir()?.keep();
    let executable = std::env::current_exe()?;
    let output = std::process::Command::new(&executable)
        .args(["--exact", name, "--nocapture"])
        .env("EKO_BOOTSTRAP_ISOLATED", "1")
        .env("EKO_DATA_DIR", temp.join("user-data"))
        .output()?;
    persist_isolated_native_test_output(&temp, name, &executable, &output)?;
    assert!(
        output.status.success(),
        "isolated bootstrap test failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(true)
}

async fn global_research_receipt_consumer_case(
    name: &str,
    separate_working_dir: bool,
) -> anyhow::Result<()> {
    const CHILD: &str = "ECHO_RESEARCH_RECEIPT_CHILD";
    const ROOT: &str = "ECHO_RESEARCH_RECEIPT_ROOT";
    if std::env::var(CHILD).ok().as_deref() != Some(name) {
        let root = tempfile::tempdir()?.keep().canonicalize()?;
        let startup = root.join("startup-c");
        std::fs::create_dir_all(&startup)?;
        std::fs::create_dir_all(root.join("working-p"))?;
        let executable = std::env::current_exe()?;
        let output = std::process::Command::new(&executable)
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .current_dir(&startup)
            .env(CHILD, name)
            .env(ROOT, &root)
            .env("EKO_DATA_DIR", root.join("user-data"))
            .output()?;
        persist_isolated_native_test_output(&root, name, &executable, &output)?;
        anyhow::ensure!(
            output.status.success(),
            "original research receipt child failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }
    let root = PathBuf::from(
        std::env::var_os(ROOT)
            .ok_or_else(|| anyhow::anyhow!("research receipt fixture root unavailable"))?,
    );
    let startup = std::env::current_dir()?.canonicalize()?;
    assert_eq!(startup, root.join("startup-c").canonicalize()?);
    let working_dir = if separate_working_dir {
        root.join("working-p").canonicalize()?
    } else {
        startup.clone()
    };
    let user_data = root.join("user-data");
    assert_eq!(crate::data_root::user_data_dir(), user_data);
    // Normal bootstrap captures C itself. U supplies storage and P supplies
    // execution cwd; this fixture never derives either target from the other.
    let runtime = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        AgentRuntime::bootstrap(
            &EkoConfig::default(),
            AgentCreateParams {
                working_dir: Some(working_dir.clone()),
                ..Default::default()
            },
            root.join("missing-mcp.json"),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("research bootstrap exceeded original 15-second budget"))??;
    let model = Arc::new(echo_agent::testing::MockLlmClient::new());
    runtime
        .agent_handle
        .write(|agent| agent.set_llm_client(model.clone()))
        .await;
    let services = ApplicationServices::compose(
        &runtime,
        None,
        None,
        echo_agent::tools::permission::PermissionMode::Default,
    )
    .await?;
    let observed = async {
            anyhow::ensure!(runtime.execution_scope.root() == startup.as_path(),
                "bootstrap changed its original startup scope");
            anyhow::ensure!(services.app_state.workspace.global_execution_root == startup,
                "compose changed the captured global root");
            anyhow::ensure!(runtime.agent_handle.read(|agent| agent.working_dir()).await ==
                Some(working_dir.clone()), "explicit execution cwd changed");
            let scoped = services.app_state.workspace_access().global_chat_runtime();
            let database = scoped.sqlite_database().map_err(anyhow::Error::msg)?;
            anyhow::ensure!(runtime.command_cell_runtime.chat_events().sqlite_database()?.same_owner(&database),
                "command cells and scope lost their original database owner");
            anyhow::ensure!(runtime.agent_handle.read(|agent| {
                agent.conversation_store().as_ref()
                    .and_then(|store| echo_agent::memory::SqliteConversationTransaction::for_store(store.as_ref()))
                    .is_some_and(|store| store.database().same_owner(&database))
            }).await, "primary and scope lost their original conversation database owner");
            let io = scoped.workspace_io_invocation();
            anyhow::ensure!(io.data_root() == startup.as_path(),
                "original receipt changed its captured scope root");
            let context = echo_agent::tools::ToolContext {
                working_dir: Some(working_dir.clone()),
                resource_guards: io.resource_guards(),
                ..Default::default()
            };
            let tool = runtime.agent_handle.read(|agent| {
                agent.tool_manager().get_tool("research_library")
            }).await.ok_or_else(|| anyhow::anyhow!("bootstrap research_library descriptor absent"))?;
            let result = tool.execute_with_context(
                std::collections::HashMap::from([("action".into(), serde_json::json!("list_sources"))]),
                &context,
            ).await?;
            eprintln!("RESEARCH_ORIGINAL_RECEIPT_CONSUMER:separate_working_dir={separate_working_dir}; success={}; model_calls={}; outcome={result:?}", result.success, model.call_count());
            drop((tool, context, io, scoped, database));
            anyhow::ensure!(model.call_count() == 0, "local library read unexpectedly called the model");
            Ok::<_, anyhow::Error>(result)
        }.await;
    // Close the real application even when its registered consumer rejects
    // the valid original receipt; no failed result is rewritten by cleanup.
    let settled = services
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    settled.into_result()?;
    let result = observed?;
    assert!(
        result.success,
        "registered research_library rejected its captured original receipt: {result:?}"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&result.output)?,
        serde_json::json!([])
    );
    assert_eq!(model.call_count(), 0);
    Ok(())
}

#[tokio::test]
async fn global_research_library_accepts_original_receipt_with_matching_working_dir()
-> anyhow::Result<()> {
    global_research_receipt_consumer_case(
            "runtime::tests::global_research_library_accepts_original_receipt_with_matching_working_dir",
            false,
        ).await
}

#[tokio::test]
async fn global_research_library_accepts_original_receipt_with_separate_working_dir()
-> anyhow::Result<()> {
    global_research_receipt_consumer_case(
            "runtime::tests::global_research_library_accepts_original_receipt_with_separate_working_dir",
            true,
        ).await
}

#[test]
fn scheduler_uses_sqlite_and_never_reads_retired_file() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let retired = temp.path().join("scheduler_store");
    std::fs::write(&retired, b"{ invalid retired file")?;
    // 06d：旧 `open_scheduler_store` 已删；生产的唯一调度存储入口是
    // `open_business_schedule_store`（同一个全局 SQLite owner）。
    let database = crate::state::sqlite::open_global_database_in(temp.path())?;
    let _store = crate::scheduler::open_business_schedule_store(&database)?;
    assert_eq!(std::fs::read(retired)?, b"{ invalid retired file");
    assert!(temp.path().join("state.sqlite").is_file());
    Ok(())
}

#[test]
fn scheduler_corrupt_sqlite_fails_without_file_or_memory_fallback() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("state.sqlite");
    let corrupt = b"invalid sqlite business database";
    std::fs::write(&path, corrupt)?;
    let opened = crate::state::sqlite::open_global_database_in(temp.path())
        .and_then(|database| crate::scheduler::open_business_schedule_store(&database));
    assert!(opened.is_err());
    assert_eq!(std::fs::read(path)?, corrupt);
    assert!(!temp.path().join("scheduler_store").exists());
    Ok(())
}

#[tokio::test]
async fn compose_installs_scheduler_and_control_capabilities_before_opening_cron_gate()
-> anyhow::Result<()> {
    const NAME: &str = "runtime::tests::compose_installs_scheduler_and_control_capabilities_before_opening_cron_gate";
    if run_isolated_bootstrap_test(NAME)? {
        return Ok(());
    }
    let (_temp, _runtime, services) = runtime_services_for_retention_test().await?;
    let state = services.app_state.clone();
    // `cron_runtime.resolve` is the same weak bridge an early cron callback
    // awaits; reaching this line proves compose opened the gate.
    let runtime = state
        .scheduler
        .cron_runtime
        .resolve("global")
        .await
        .map_err(|error| anyhow::anyhow!("cron gate did not open: {error}"))?;
    let names = runtime
        .primary_agent()
        .read(|agent| agent.tool_names())
        .await;
    for required in crate::tool_assembly::PRIMARY_SCHEDULER_TOOL_NAMES {
        assert!(
            names.iter().any(|name| name == required),
            "primary catalog is missing scheduler tool {required}"
        );
    }
    for required in [
        "agent_list",
        "agent_inspect",
        "agent_message",
        "agent_followup",
        "agent_wait",
        "agent_interrupt",
        "agent_spawn",
        "agent_resume",
        "agent_handoff",
        "agent_group",
    ] {
        assert!(
            names.iter().any(|name| name.as_str() == required),
            "primary catalog is missing agent control tool {required}"
        );
    }
    #[cfg(feature = "channels")]
    assert!(state.scheduler.weixin_notifications.is_bound());
    assert!(state.tasks.service.is_some());
    assert!(state.connection.pool.is_some());

    let settled = services
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    settled.into_result()?;
    Ok(())
}

async fn bootstrap_review_fixture(
    root: Option<PathBuf>,
    fixture_dir: &std::path::Path,
) -> anyhow::Result<AgentRuntime> {
    bootstrap_review_fixture_with_project(root, None, fixture_dir).await
}

async fn bootstrap_review_fixture_with_project(
    root: Option<PathBuf>,
    project: Option<String>,
    fixture_dir: &std::path::Path,
) -> anyhow::Result<AgentRuntime> {
    // Capture one production storage owner explicitly. Execution cwd and
    // the selected instruction project do not choose storage implicitly.
    let (_, database, workspace) = infra::resolve_memory_database(root.as_deref())?;
    let execution_root = root.clone().unwrap_or_else(|| PathBuf::from("."));
    let execution_scope = match workspace.as_ref() {
        Some(workspace) => {
            crate::workspace::WorkspaceExecutionScope::workspace(&workspace.id, execution_root)
        }
        None => crate::workspace::WorkspaceExecutionScope::global(execution_root),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        AgentRuntime::bootstrap(
            &EkoConfig::default(),
            AgentCreateParams {
                working_dir: root.clone(),
                project,
                workspace_data_root: root,
                execution_scope: Some(execution_scope),
                state_store: Some(crate::state::sqlite::runtime_state_store(database.clone())?),
                conversation_store: Some(crate::state::sqlite::conversation_store(database)?),
                ..Default::default()
            },
            fixture_dir.join("missing-mcp.json"),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("bootstrap did not settle within 15 seconds"))?
}

async fn projected_test_instructions(agent: &AgentHandle) -> String {
    let context = agent.read(|agent| agent.context().clone()).await;
    context
        .lock()
        .await
        .messages()
        .iter()
        .filter_map(|message| message.content.as_text_ref())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn bootstrap_keeps_explicit_project_context_with_workspace_memory_owner() -> anyhow::Result<()>
{
    use crate::workspace::{WorkspaceKind, layout::WorkspaceLayout, registry::WorkspaceRegistry};

    if run_isolated_bootstrap_test(
        "runtime::tests::bootstrap_keeps_explicit_project_context_with_workspace_memory_owner",
    )? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let registry = WorkspaceRegistry::with_base_dir(temp.path().join("workspaces"))?;
    let workspace = registry.create_at(
        "explicit-project",
        WorkspaceKind::General,
        temp.path().join("workspace"),
    )?;
    let linked_project = temp.path().join("linked-project");
    let explicit_project = temp.path().join("explicit-project");
    for directory in [&linked_project, &explicit_project] {
        // 真实 Git 准备不能借用夹具父目录中的仓库；在本目录初始化并核对根。
        let directory = directory.as_path();
        std::fs::create_dir_all(directory)?;
        let initialized = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(directory)
            .output()?;
        if !initialized.status.success() {
            return Err(anyhow::anyhow!(
                "fixture git init failed ({}): {}",
                initialized.status,
                String::from_utf8_lossy(&initialized.stderr),
            ));
        }
        let toplevel = std::process::Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(directory)
            .output()?;
        if !toplevel.status.success() {
            return Err(anyhow::anyhow!(
                "fixture git root discovery failed ({}): {}",
                toplevel.status,
                String::from_utf8_lossy(&toplevel.stderr),
            ));
        }
        let reported_root = String::from_utf8(toplevel.stdout)?;
        assert_eq!(
            std::path::Path::new(reported_root.trim()).canonicalize()?,
            directory.canonicalize()?,
            "fixture git must use its own project root",
        );
    }
    std::fs::write(
        linked_project.join("AGENTS.md"),
        "LINKED_PROJECT_P_INSTRUCTION",
    )?;
    std::fs::write(
        explicit_project.join("AGENTS.md"),
        "EXPLICIT_PROJECT_Q_INSTRUCTION",
    )?;
    let workspace = registry.link_project(&workspace.id, linked_project)?;
    let explicit_project = explicit_project.canonicalize()?;
    let runtime = bootstrap_review_fixture_with_project(
        Some(workspace.root.clone()),
        Some(explicit_project.display().to_string()),
        temp.path(),
    )
    .await?;
    assert_eq!(runtime.project_root.as_ref(), Some(&explicit_project));
    let prompt = projected_test_instructions(&runtime.agent_handle).await;
    let review = runtime
        .review_integration
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("bootstrap Review owner is missing"))?;
    let generation = review.lease_generation()?;
    assert!(
        generation
            .matches_workspace_binding(
                &WorkspaceLayout::state_dir(&workspace.root.canonicalize()?),
                workspace.id.as_str(),
                &workspace.opaque_product_data_generation(),
            )
            .map_err(anyhow::Error::msg)?
    );
    let memory_store = generation.memory_store();
    generation
        .layer_manager()?
        .write_memory(
            "bootstrap-owner-probe",
            "same business owner",
            echo_agent::memory::MemoryMeta::new(
                echo_agent::memory::MemoryType::ProjectFact,
                echo_agent::memory::MemorySource::ExplicitSave,
                "bootstrap-owner",
            ),
        )
        .await?;
    let agent_store = runtime
        .agent_handle
        .read(|agent| agent.store().cloned())
        .await
        .ok_or_else(|| anyhow::anyhow!("Agent memory Store missing"))?;
    assert!(
        agent_store
            .get(
                echo_agent::evolution::layer::WARM_NAMESPACE,
                "bootstrap-owner-probe"
            )
            .await?
            .is_some(),
        "Review commit was invisible to the Agent Store"
    );
    let (_, owner, _) = crate::infra::resolve_memory_database(Some(&workspace.root))?;
    let scope = crate::state::business_schema::business_scope_id(&owner);
    let store = echo_agent::memory::SqliteMemoryKv::new(owner, scope)?;
    assert!(
        echo_agent::memory::Store::get(
            &store,
            echo_agent::evolution::layer::WARM_NAMESPACE,
            "bootstrap-owner-probe"
        )
        .await?
        .is_some(),
        "Review commit used a different physical owner or namespace"
    );

    drop(generation);
    let pool = runtime
        .init_pool(
            crate::agent_pool::PoolConfig {
                enable_background_agent: false,
                ..Default::default()
            },
            None,
        )
        .await?;
    pool.set_llm_client_override_for_test(Arc::new(echo_agent::testing::MockLlmClient::new()))
        .await;
    let existing_seed = pool.acquire("explicit-existing").await?;
    let existing_seed_agent = existing_seed.agent();
    drop(existing_seed);
    let hosts = crate::workspace::runtime::WorkspaceRuntimeRegistry::new();
    let host = hosts.get_or_open(workspace).await?;
    let execution = host.get_or_open_execution(&pool).await?;
    assert!(Arc::ptr_eq(review, &execution.review_integration()));
    let workspace_pool = execution.pool();
    let existing_workspace = workspace_pool.acquire("linked-existing").await?;
    let existing_workspace_agent = existing_workspace.agent();
    drop(existing_workspace);
    let rule = "EXPLICIT_AND_LINKED_COMMON_RULE";
    echo_agent::memory::TypedMemoryStore::new(memory_store)
        .put_typed(
            echo_agent::evolution::layer::WARM_NAMESPACE,
            "explicit-project-rule",
            rule,
            echo_agent::memory::MemoryMeta::new(
                echo_agent::memory::MemoryType::ProjectFact,
                echo_agent::memory::MemorySource::ExplicitSave,
                "explicit-project-regression",
            )
            .with_confidence(0.99),
        )
        .await?;
    let proposal = review
        .historical_rule_for_test("explicit-project-rule")
        .await?;
    assert_eq!(
        proposal.proposal.rule_text,
        format!("- **Project fact**: {rule}")
    );
    review.promote_reviewed_rule(&proposal).await?;
    let future_seed = pool.acquire("explicit-future").await?;
    let future_seed_agent = future_seed.agent();
    drop(future_seed);
    let future_workspace = workspace_pool.acquire("linked-future").await?;
    let future_workspace_agent = future_workspace.agent();
    drop(future_workspace);
    let seed_prompts = [
        projected_test_instructions(&runtime.agent_handle).await,
        projected_test_instructions(&existing_seed_agent).await,
        projected_test_instructions(&future_seed_agent).await,
    ];
    let workspace_prompts = [
        projected_test_instructions(&execution.primary_agent()).await,
        projected_test_instructions(&existing_workspace_agent).await,
        projected_test_instructions(&future_workspace_agent).await,
    ];
    hosts.shutdown().await?;
    let mut lifecycle = runtime.lifecycle_owner(tokio_util::sync::CancellationToken::new())?;
    lifecycle.bind_pool(pool);
    lifecycle
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .into_result()?;
    assert!(
        prompt.contains("EXPLICIT_PROJECT_Q_INSTRUCTION"),
        "bootstrap lost explicit project Q instructions; linked project P loaded: {}",
        prompt.contains("LINKED_PROJECT_P_INSTRUCTION")
    );
    assert!(
        !prompt.contains("LINKED_PROJECT_P_INSTRUCTION"),
        "bootstrap installed another target's linked-project instructions"
    );
    for text in seed_prompts {
        assert!(
            text.contains("EXPLICIT_PROJECT_Q_INSTRUCTION"),
            "seed lost explicit project context"
        );
        assert!(
            !text.contains("LINKED_PROJECT_P_INSTRUCTION"),
            "seed acquired Host project instructions"
        );
        assert!(text.contains(rule), "seed missed shared rule promotion");
    }
    for text in workspace_prompts {
        assert!(
            text.contains("LINKED_PROJECT_P_INSTRUCTION"),
            "Host lost linked project context"
        );
        assert!(
            !text.contains("EXPLICIT_PROJECT_Q_INSTRUCTION"),
            "Host acquired seed project instructions"
        );
        assert!(text.contains(rule), "Host missed shared rule promotion");
    }
    Ok(())
}

#[tokio::test]
async fn bootstrap_recovers_workspace_review_before_publishing_runtime() -> anyhow::Result<()> {
    use crate::evolution::background_review_owner::{ReviewReceiptStore, ReviewTerminal};
    use crate::workspace::{WorkspaceKind, layout::WorkspaceLayout, registry::WorkspaceRegistry};

    if run_isolated_bootstrap_test(
        "runtime::tests::bootstrap_recovers_workspace_review_before_publishing_runtime",
    )? {
        return Ok(());
    }

    let temp = tempfile::tempdir()?;
    let registry = WorkspaceRegistry::new()?;
    let workspace = registry.create_at(
        "restart-workspace",
        WorkspaceKind::General,
        temp.path().join("workspace"),
    )?;
    let state_dir = WorkspaceLayout::state_dir(&workspace.root);
    let receipts = ReviewReceiptStore::open_in_workspace_root(&state_dir, &workspace)
        .map_err(anyhow::Error::msg)?;
    receipts
        .admit(
            "workspace-before-exit".to_string(),
            echo_agent::evolution::ReviewIdentity::for_run("workspace-review"),
            workspace.id.as_str(),
            &workspace.opaque_product_data_generation(),
            None,
        )
        .map_err(anyhow::Error::msg)?;
    drop(receipts);

    // 应用primary走global入口，原workspace在自己的host激活时先恢复Review再发布执行。
    let runtime = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        AgentRuntime::bootstrap(
            &EkoConfig::default(),
            AgentCreateParams::default(),
            temp.path().join("missing-mcp.json"),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("bootstrap did not settle within 15 seconds"))??;
    let services = ApplicationServices::compose(
        &runtime,
        None,
        None,
        echo_agent::tools::permission::PermissionMode::Default,
    )
    .await?;
    let host = services
        .app_state
        .workspace
        .runtimes
        .get_or_open(workspace.clone())
        .await?;
    let execution = host.get_or_open_execution(&services.pool).await?;
    let receipt = ReviewReceiptStore::open_in_workspace_root(&state_dir, &workspace)
        .map_err(anyhow::Error::msg)?
        .receipt("workspace-before-exit")
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("workspace recovery lost the admitted operation"))?;
    assert_eq!(receipt.authority_scope, workspace.id.as_str());
    assert!(matches!(
        receipt.terminal,
        Some(ReviewTerminal::Interrupted { .. })
    ));

    let bootstrap_review = runtime
        .review_integration
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("bootstrap Review owner is missing"))?;
    let workspace_review = execution.review_integration();
    assert!(!Arc::ptr_eq(bootstrap_review, &workspace_review));
    assert!(!Arc::ptr_eq(&services.pool, &execution.pool()));
    let generation = workspace_review.lease_generation()?;
    assert!(
        generation
            .matches_workspace_binding(
                &state_dir,
                workspace.id.as_str(),
                &workspace.opaque_product_data_generation(),
            )
            .map_err(anyhow::Error::msg)?
    );
    let same_execution = host.get_or_open_execution(&services.pool).await?;
    assert!(Arc::ptr_eq(&execution, &same_execution));
    assert!(Arc::ptr_eq(
        &workspace_review,
        &same_execution.review_integration()
    ));
    assert_eq!(
        host.resources().business_database().workspace_id(),
        Some(workspace.id.as_str())
    );

    assert!(
        services
            .app_state
            .review_integration
            .as_ref()
            .is_some_and(|review| Arc::ptr_eq(bootstrap_review, review))
    );
    let primary_store = runtime
        .agent_handle
        .read(|agent| agent.store().cloned())
        .await
        .ok_or_else(|| anyhow::anyhow!("bootstrap memory store is missing"))?;
    let workspace_store = execution
        .primary_agent()
        .read(|agent| agent.store().cloned())
        .await
        .ok_or_else(|| anyhow::anyhow!("workspace memory store is missing"))?;
    assert!(!Arc::ptr_eq(&primary_store, &workspace_store));
    assert!(Arc::ptr_eq(&workspace_store, &generation.memory_store()));
    let same_workspace_store = same_execution
        .primary_agent()
        .read(|agent| agent.store().cloned())
        .await
        .ok_or_else(|| anyhow::anyhow!("reused workspace memory store is missing"))?;
    assert!(Arc::ptr_eq(&workspace_store, &same_workspace_store));
    assert_eq!(
        services.app_state.workspace.global_execution_root.as_path(),
        runtime.execution_scope.root()
    );
    assert_eq!(runtime.execution_scope.workspace_id(), "global");
    services
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .into_result()?;
    Ok(())
}

#[tokio::test]
async fn application_compose_rejects_workspace_primary_with_original_rollback() -> anyhow::Result<()>
{
    const NAME: &str =
        "runtime::tests::application_compose_rejects_workspace_primary_with_original_rollback";
    if run_isolated_bootstrap_test(NAME)? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let registry =
        crate::workspace::registry::WorkspaceRegistry::with_base_dir(temp.path().join("registry"))?;
    let workspace = registry.create_at(
        "unsupported-primary",
        crate::workspace::WorkspaceKind::General,
        temp.path().join("workspace"),
    )?;
    let runtime = bootstrap_review_fixture(Some(workspace.root.clone()), temp.path()).await?;
    assert_eq!(
        runtime.execution_scope.workspace_id(),
        workspace.id.as_str()
    );
    let error = ApplicationServices::compose(
        &runtime,
        None,
        None,
        echo_agent::tools::permission::PermissionMode::Default,
    )
    .await
    .err()
    .ok_or_else(|| {
        anyhow::anyhow!("workspace primary was silently composed as a global application")
    })?;
    let original = error
        .downcast_ref::<ApplicationLifecycleError>()
        .ok_or_else(|| {
            anyhow::anyhow!("unsupported primary lost its original typed rollback receipt")
        })?;
    let receipt = original.receipt.clone().wait_final().await;
    let expected = format!(
        "Echo application compose requires a global primary; workspace '{}' must execute through its registered workspace host",
        workspace.id.as_str()
    );
    assert_eq!(
        receipt.reason,
        ApplicationLifecycleReason::BootstrapRollback
    );
    assert_eq!(receipt.primary_error.as_deref(), Some(expected.as_str()));
    assert!(
        receipt.failures.is_empty(),
        "unsupported-primary rollback failed: {receipt}"
    );
    assert!(receipt.physically_final);
    assert!(receipt.continuation.is_none());
    assert!(!runtime.product_data_io.has_unsettled_flows());
    assert!(
        runtime
            .lifecycle_retention
            .publications
            .borrow()
            .as_ref()
            .is_some_and(|publication| publication.final_receipt)
    );
    Ok(())
}

#[tokio::test]
async fn bootstrap_recovers_project_review_with_global_identity() -> anyhow::Result<()> {
    use crate::evolution::background_review_owner::{ReviewReceiptStore, ReviewTerminal};
    use crate::workspace::layout::WorkspaceLayout;

    if run_isolated_bootstrap_test(
        "runtime::tests::bootstrap_recovers_project_review_with_global_identity",
    )? {
        return Ok(());
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("plain-project");
    std::fs::create_dir_all(&root)?;
    let state_dir = WorkspaceLayout::state_dir(&root);
    let receipts =
        ReviewReceiptStore::open_in_global_root(&state_dir).map_err(anyhow::Error::msg)?;
    receipts
        .admit(
            "global-before-exit".to_string(),
            echo_agent::evolution::ReviewIdentity::for_run("global-review"),
            "global",
            "global",
            None,
        )
        .map_err(anyhow::Error::msg)?;
    drop(receipts);
    let runtime = bootstrap_review_fixture(Some(root), temp.path()).await?;
    let receipt = ReviewReceiptStore::open_in_global_root(&state_dir)
        .map_err(anyhow::Error::msg)?
        .receipt("global-before-exit")
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("global recovery lost the admitted operation"))?;
    assert_eq!(receipt.authority_scope, "global");
    assert_eq!(receipt.workspace_generation, "global");
    assert!(matches!(
        receipt.terminal,
        Some(ReviewTerminal::Interrupted { .. })
    ));
    runtime
        .lifecycle_owner(tokio_util::sync::CancellationToken::new())?
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .into_result()?;
    Ok(())
}

#[tokio::test]
async fn bootstrap_refuses_foreign_workspace_review_without_publishing_runtime()
-> anyhow::Result<()> {
    use crate::evolution::background_review_owner::ReviewReceiptStore;
    use crate::workspace::{WorkspaceKind, layout::WorkspaceLayout, registry::WorkspaceRegistry};

    if run_isolated_bootstrap_test(
        "runtime::tests::bootstrap_refuses_foreign_workspace_review_without_publishing_runtime",
    )? {
        return Ok(());
    }

    let temp = tempfile::tempdir()?;
    let registry = WorkspaceRegistry::with_base_dir(temp.path().join("workspaces"))?;
    let workspace = registry.create_at(
        "foreign-review",
        WorkspaceKind::General,
        temp.path().join("workspace"),
    )?;
    let state_dir = WorkspaceLayout::state_dir(&workspace.root);
    let receipts = ReviewReceiptStore::open_in_workspace_root(&state_dir, &workspace)
        .map_err(anyhow::Error::msg)?;
    receipts
        .admit(
            "foreign-before-exit".to_string(),
            echo_agent::evolution::ReviewIdentity::for_run("foreign-review"),
            workspace.id.as_str(),
            "foreign-generation",
            None,
        )
        .map_err(anyhow::Error::msg)?;
    let error = match bootstrap_review_fixture(Some(workspace.root), temp.path()).await {
        Ok(runtime) => {
            runtime
                .lifecycle_owner(tokio_util::sync::CancellationToken::new())?
                .settle(ApplicationLifecycleReason::Shutdown, None)
                .await
                .into_result()?;
            anyhow::bail!("bootstrap published an Agent with foreign recovery debt");
        }
        Err(error) => error,
    };
    assert!(error.to_string().contains("different workspace generation"));
    assert!(
        receipts
            .receipt("foreign-before-exit")
            .map_err(anyhow::Error::msg)?
            .is_some_and(|receipt| receipt.terminal.is_none())
    );
    Ok(())
}

#[test]
fn bootstrap_cwd_recovers_workspace_and_global_review_owners() -> anyhow::Result<()> {
    use crate::evolution::background_review_owner::{ReviewReceiptStore, ReviewTerminal};
    use crate::workspace::{WorkspaceKind, layout::WorkspaceLayout, registry::WorkspaceRegistry};

    let temp = tempfile::tempdir()?;
    let registry = WorkspaceRegistry::with_base_dir(temp.path().join("workspaces"))?;
    let workspace = registry.create_at(
        "cwd-review",
        WorkspaceKind::General,
        temp.path().join("workspace"),
    )?;
    std::fs::create_dir(workspace.root.join(".git"))?;
    assert_eq!(
        crate::utils::find_project_root(&workspace.root).as_ref(),
        Some(&workspace.root)
    );
    let state_dir = WorkspaceLayout::state_dir(&workspace.root);
    let receipts = ReviewReceiptStore::open_in_workspace_root(&state_dir, &workspace)
        .map_err(anyhow::Error::msg)?;
    receipts
        .admit(
            "cwd-before-exit".to_string(),
            echo_agent::evolution::ReviewIdentity::for_run("cwd-review"),
            workspace.id.as_str(),
            &workspace.opaque_product_data_generation(),
            None,
        )
        .map_err(anyhow::Error::msg)?;
    drop(receipts);

    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "runtime::tests::bootstrap_workspace_cwd_child",
            "--nocapture",
        ])
        .current_dir(&workspace.root)
        .env("EKO_BOOTSTRAP_WORKSPACE_FIXTURE", temp.path())
        .env("EKO_DATA_DIR", temp.path().join("child-data"))
        .output()?;
    assert!(
        output.status.success(),
        "fresh-process bootstrap failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let receipt = ReviewReceiptStore::open_in_workspace_root(&state_dir, &workspace)
        .map_err(anyhow::Error::msg)?
        .receipt("cwd-before-exit")
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("fresh-process recovery lost its receipt"))?;
    assert_eq!(
        receipt.workspace_generation,
        workspace.opaque_product_data_generation()
    );
    assert!(
        receipt.terminal.is_none(),
        "cwd alone must not adopt or recover another workspace's state"
    );

    // Only cwd is an existing project-free volume root. All writable fixtures remain owned here.
    let global_cwd = std::path::PathBuf::from("/");
    assert!(crate::utils::find_project_root(&global_cwd).is_none());
    let global_root = temp.path().join("global-data");
    let receipts =
        ReviewReceiptStore::open_in_global_root(&global_root).map_err(anyhow::Error::msg)?;
    receipts
        .admit(
            "global-cwd-before-exit".to_string(),
            echo_agent::evolution::ReviewIdentity::for_run("global-cwd-review"),
            "global",
            "global",
            None,
        )
        .map_err(anyhow::Error::msg)?;
    drop(receipts);
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "runtime::tests::bootstrap_workspace_cwd_child",
            "--nocapture",
        ])
        .current_dir(&global_cwd)
        .env("EKO_BOOTSTRAP_WORKSPACE_FIXTURE", temp.path())
        .env("EKO_DATA_DIR", &global_root)
        .output()?;
    assert!(
        output.status.success(),
        "global-root bootstrap failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt = ReviewReceiptStore::open_in_global_root(&global_root)
        .map_err(anyhow::Error::msg)?
        .receipt("global-cwd-before-exit")
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("global-root bootstrap lost its receipt"))?;
    assert_eq!(receipt.authority_scope, "global");
    assert_eq!(receipt.workspace_generation, "global");
    assert!(matches!(
        receipt.terminal,
        Some(ReviewTerminal::Interrupted { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn bootstrap_workspace_cwd_child() -> anyhow::Result<()> {
    let Some(fixture_dir) = std::env::var_os("EKO_BOOTSTRAP_WORKSPACE_FIXTURE") else {
        return Ok(());
    };
    let (state_root, _, workspace) = crate::infra::resolve_memory_database(None)?;
    assert!(workspace.is_none());
    assert_eq!(
        state_root,
        PathBuf::from(
            std::env::var_os("EKO_DATA_DIR")
                .ok_or_else(|| anyhow::anyhow!("owned global fixture root missing"))?
        )
    );
    let runtime = bootstrap_review_fixture(None, &PathBuf::from(fixture_dir)).await?;
    runtime
        .lifecycle_owner(tokio_util::sync::CancellationToken::new())?
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .into_result()?;
    Ok(())
}

#[tokio::test]
async fn lifecycle_broadcasts_root_cancel_before_joining_background_tasks() {
    let cancel = tokio_util::sync::CancellationToken::new();
    let task_cancel = cancel.clone();
    let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task_observed = Arc::clone(&observed);
    let task = tokio::spawn(async move {
        task_cancel.cancelled().await;
        task_observed.store(true, std::sync::atomic::Ordering::Release);
    });
    let mut owner = ApplicationLifecycleOwner::new(cancel);
    owner.track_background_task("cancellation observer", task);

    let receipt = owner
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await;

    assert!(receipt.is_clean(), "unexpected receipt: {receipt}");
    assert!(observed.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio::test]
async fn lifecycle_receipt_aggregates_primary_and_join_failures() {
    let task = tokio::spawn(std::future::pending::<()>());
    task.abort();
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.track_background_task("aborted fixture", task);

    let receipt = owner
        .settle(
            ApplicationLifecycleReason::BootstrapRollback,
            Some(anyhow::anyhow!("injected bootstrap failure")),
        )
        .await;

    assert_eq!(
        receipt.primary_error.as_deref(),
        Some("injected bootstrap failure")
    );
    assert_eq!(receipt.failures.len(), 1);
    assert_eq!(
        receipt
            .failures
            .first()
            .map(|failure| failure.owner.as_str()),
        Some("aborted fixture")
    );
    assert!(receipt.into_result().is_err());
}

#[test]
fn lifecycle_receipt_aggregates_analysis_cleanup_failures() {
    use crate::product_data_io::{AnalysisCancelReceipt, AnalysisRunReceipt};

    let run = |owner_id: &str| AnalysisRunReceipt {
        workspace_id: "workspace-a".to_string(),
        workspace_generation: "generation-a".to_string(),
        analysis_id: "analysis-a".to_string(),
        owner_id: owner_id.to_string(),
    };
    let mut receipt = ApplicationLifecycleReceipt::new(ApplicationLifecycleReason::Shutdown, None);
    record_analysis_cleanup_outcomes(
        &mut receipt,
        vec![
            AnalysisCancelReceipt::Joined {
                receipt: run("joined"),
                execution_error: Some("cancelled as requested".to_string()),
            },
            AnalysisCancelReceipt::CleanupTimedOut {
                receipt: run("timed-out"),
                timeout_seconds: 30,
            },
            AnalysisCancelReceipt::CleanupFailed {
                receipt: run("failed"),
                error: "join failed".to_string(),
            },
        ],
    );

    assert_eq!(receipt.failures.len(), 2);
    assert_eq!(
        receipt
            .failures
            .first()
            .map(|failure| failure.owner.as_str()),
        Some("analysis run timed-out")
    );
    assert!(
        receipt
            .failures
            .first()
            .is_some_and(|failure| failure.error.contains("30 seconds"))
    );
    assert_eq!(
        receipt
            .failures
            .get(1)
            .map(|failure| failure.owner.as_str()),
        Some("analysis run failed")
    );
    assert_eq!(
        receipt
            .failures
            .get(1)
            .map(|failure| failure.error.as_str()),
        Some("join failed")
    );
}

#[tokio::test]
async fn lifecycle_begin_closes_external_admission_before_join() {
    let begun = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let begin_observed = Arc::clone(&begun);
    let join_observed = Arc::clone(&begun);
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.track_external_owner(
        "surface fixture",
        move || {
            begin_observed.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        },
        async move {
            if join_observed.load(std::sync::atomic::Ordering::Acquire) {
                Ok(())
            } else {
                Err("join started before admission closed".to_string())
            }
        },
    );

    let receipt = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    assert!(begun.load(std::sync::atomic::Ordering::Acquire));
    let receipt = owner.join(receipt).await;
    assert!(receipt.is_clean(), "unexpected receipt: {receipt}");
}

#[tokio::test]
async fn lifecycle_joins_extension_settlement_before_specialist_teardown() -> Result<(), String> {
    let product_data_io = crate::product_data_io::ProductDataIoService::new();
    let extension_settlement = product_data_io
        .begin_owned_flow("extension settlement fixture")
        .map_err(|error| error.to_string())?;
    let (teardown_started_tx, mut teardown_started_rx) = tokio::sync::oneshot::channel();
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.bind_product_data_io(product_data_io.clone());
    owner.install_specialist_teardown_probe(teardown_started_tx);

    let receipt = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    if product_data_io
        .begin_owned_flow("late extension settlement fixture")
        .is_ok()
    {
        return Err("phase one left extension settlement admission open".to_string());
    }
    let settlement = owner.start_join(receipt);

    if tokio::time::timeout(
        std::time::Duration::from_millis(50),
        &mut teardown_started_rx,
    )
    .await
    .is_ok()
    {
        return Err(
            "specialist teardown started before accepted extension settlement completed"
                .to_string(),
        );
    }

    extension_settlement.settle(None);
    tokio::time::timeout(std::time::Duration::from_secs(1), &mut teardown_started_rx)
        .await
        .map_err(|_| "specialist teardown did not start after extension settlement".to_string())?
        .map_err(|_| "specialist teardown probe closed without a signal".to_string())?;
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(1), settlement.wait())
        .await
        .map_err(|_| "application lifecycle settlement timed out".to_string())?;
    if !receipt.is_clean() {
        return Err(format!("unexpected lifecycle receipt: {receipt}"));
    }
    Ok(())
}

struct RootDropProof(Arc<std::sync::atomic::AtomicBool>);

impl Drop for RootDropProof {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

impl crate::tasks::task_runtime::store::RunDriverExecutionReceipt for RootDropProof {
    fn release(self: Box<Self>) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(async move {
            drop(self);
        })
    }
}

async fn runtime_services_for_retention_test()
-> anyhow::Result<(tempfile::TempDir, AgentRuntime, ApplicationServices)> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project)?;
    let mut config = EkoConfig::default();
    config.model.default_model_id = Some("fixture:test-model".to_string());
    config.model_providers.insert(
        "fixture".to_string(),
        crate::config::ModelProviderConfig {
            base_url: Some("http://127.0.0.1:9/v1".to_string()),
            requires_api_key: false,
            ..Default::default()
        },
    );
    config
        .configured_models
        .push(crate::config::ConfiguredModel {
            id: "fixture:test-model".to_string(),
            provider: "fixture".to_string(),
            model: "test-model".to_string(),
            ..Default::default()
        });
    let runtime = AgentRuntime::bootstrap(
        &config,
        AgentCreateParams {
            working_dir: Some(project),
            ..Default::default()
        },
        temp.path().join("missing-mcp.json"),
    )
    .await?;
    let services = ApplicationServices::compose(
        &runtime,
        None,
        None,
        echo_agent::tools::permission::PermissionMode::Default,
    )
    .await?;
    Ok((temp, runtime, services))
}

#[tokio::test]
async fn aggregate_scheduler_unknown_preserves_original_slot_on_reobservation() -> anyhow::Result<()>
{
    const NAME: &str =
        "runtime::tests::aggregate_scheduler_unknown_preserves_original_slot_on_reobservation";
    if run_isolated_bootstrap_test(NAME)? {
        return Ok(());
    }
    use crate::state::scheduler_shutdown_tests::SchedulerFixture;
    use std::sync::atomic::Ordering;

    let directory = tempfile::tempdir()?;
    let mut scheduler = SchedulerFixture::new(true).await?;
    let original = scheduler.original_result().await?;
    let primary = AgentHandle::new(
        echo_agent::prelude::ReactAgentBuilder::new()
            .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
            .build()?,
    );
    let weak_agent = Arc::downgrade(primary.inner());
    let io = crate::product_data_io::ProductDataIoService::new();
    let mut state = AppState::from_shared(
        primary.clone(),
        None,
        Arc::new(HitlDispatcher::new()),
        None,
        None,
        EkoConfig::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            directory.path().join("mcp.json"),
            Default::default(),
        )),
        io.clone(),
    )?;
    state.scheduler = scheduler.take_scheduler()?;
    let state = Arc::new(state);
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.bind_app_state(state.clone());
    owner.bind_primary_agent(primary);
    owner.bind_product_data_io(io.clone());
    let root = owner
        .retention
        .upgrade()
        .ok_or_else(|| anyhow::anyhow!("original Root absent"))?;
    let normal = io.begin_owned_flow("scheduler-independent normal future")?;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let normal_task = tokio::spawn(async move {
        let result = normal
            .run_async("held original normal operation", async move {
                let _ = entered_tx.send(());
                release_rx.await.map_err(|error| error.to_string())
            })
            .await;
        normal.settle(result.as_ref().err().map(ToString::to_string));
        result
    });
    entered_rx.await?;
    let initial = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let settlement = owner.start_join(initial);
    let mut observer = Box::pin(settlement.clone().wait());
    let normal_was_pending = futures::poll!(observer.as_mut()).is_pending();
    // Always release and join the same ordinary source before reporting a
    // regression, including on the original false-final implementation.
    release_tx
        .send(())
        .map_err(|_| anyhow::anyhow!("ordinary source vanished"))?;
    let normal_result = normal_task.await??;
    normal_result.map_err(anyhow::Error::msg)?;
    let first = tokio::time::timeout(std::time::Duration::from_secs(3), observer).await?;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if !root
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .polling
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let first_retained = first.continuation.is_some();
    let owner_normal_drained = root
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .owner
        .as_ref()
        .is_some_and(|(owner, _)| owner.normal_drained);
    let first_final = root
        .publications
        .borrow()
        .as_ref()
        .is_some_and(|p| p.final_receipt);
    let has_scheduler_diagnostic = first
        .failures
        .iter()
        .any(|failure| failure.owner == "scheduler");
    let mut second_retained = false;
    if first_retained {
        let mut publication = root.publications.subscribe();
        publication.borrow_and_update();
        root.note_progress();
        tokio::time::timeout(std::time::Duration::from_secs(3), publication.changed()).await??;
        second_retained = publication
            .borrow()
            .as_ref()
            .is_some_and(|p| !p.final_receipt);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if !root
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .polling
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await?;
    }
    let callback_held =
        scheduler.capacity.available_permits() == 0 && scheduler.drops.load(Ordering::SeqCst) == 0;
    let agent_reachable = weak_agent.upgrade().is_some();
    let calls = scheduler.calls.load(Ordering::SeqCst);
    let identity = scheduler
        .identity
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .ok_or_else(|| anyhow::anyhow!("original identity absent"))?;
    // This joins the actual test-owned backend only. No canonical
    // occurrence completion is injected and Unknown is never turned Ok.
    scheduler.finish_backend().await?;
    drop(first);
    drop(settlement);
    drop(root);
    drop(state);
    let final_drops = scheduler.drops.load(Ordering::SeqCst);
    println!(
        "scheduler aggregate: ordinary_pending={normal_was_pending} first_retained={first_retained} first_final={first_final} normal_drained={owner_normal_drained} second_retained={second_retained} callback_held={callback_held} agent_reachable={agent_reachable} calls={calls} final_drops={final_drops}"
    );
    assert!(
        matches!(original, Err(echo_agent::error::ReactError::ExecutionNotSettled { run_id, execution_id: Some(execution_id) }) if run_id == identity.0 && execution_id == identity.1)
    );
    assert!(normal_was_pending);
    assert!(has_scheduler_diagnostic);
    assert!(
        first_retained && !first_final && owner_normal_drained,
        "scheduler Unknown escaped the original lifecycle retention decision"
    );
    assert!(
        second_retained,
        "normal_drained skipped the original scheduler on the next poll"
    );
    assert!(callback_held && agent_reachable);
    assert_eq!(calls, 1);
    assert_eq!(final_drops, 1);
    Ok(())
}

#[tokio::test]
async fn aggregate_no_runtime_observation_keeps_single_flight_until_publication()
-> anyhow::Result<()> {
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    let receipt = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let root = owner
        .initial_retention
        .take()
        .ok_or_else(|| anyhow::anyhow!("original root missing"))?;
    owner.armed = false;
    root.state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .owner = Some((owner, receipt));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *root
        .before_no_runtime_publication
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(move || {
        let _ = entered_tx.send(());
        let _ = release_rx.recv();
    }));
    let foreign = root.clone();
    let thread = std::thread::spawn(move || foreign.kick());
    entered_rx.await?;
    root.note_progress();
    tokio::task::yield_now().await;
    assert!(
        root.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .polling
    );
    assert!(root.publications.borrow().is_none());
    release_tx.send(())?;
    thread
        .join()
        .map_err(|_| anyhow::anyhow!("test owner thread panicked"))?;
    root.kick();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !root
            .publications
            .borrow()
            .as_ref()
            .is_some_and(|published| published.final_receipt)
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(
        root.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .owner
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn aggregate_foreign_join_unwind_retains_explicit_bundle_and_drains_later_owner()
-> anyhow::Result<()> {
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let original = RootDropProof(dropped.clone());
    let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let completion = completed.clone();
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    let store = Arc::new(crate::tasks::task_runtime::TaskRuntimeStore::new_in_memory()?);
    owner.bind_task_runtime(store.clone());
    store.create_run(
        "panic-original",
        &store.active_workspace_id(),
        "conversation",
        "message",
        crate::tasks::task_runtime::DomainProfile::General,
        "goal",
        "task",
        crate::tasks::task_runtime::AttendedMode::Attended,
    )?;
    store.transition_run(
        "panic-original",
        crate::tasks::task_runtime::TaskRunStatus::Running,
    )?;
    let client = Arc::new(echo_agent::testing::MockLlmClient::new().with_model_name("test-model"));
    let agent = crate::agent_handle::AgentHandle::new(
        echo_agent::agent::ReactAgentBuilder::new()
            .model("test-model")
            .llm_client(client.clone())
            .build()?,
    );
    let weak_agent = Arc::downgrade(agent.inner());
    let pool =
        Arc::new(crate::agent_pool::AgentPool::new_for_test(agent, None, None, 2, false).await);
    pool.set_llm_client_override_for_test(client).await;
    owner.bind_pool(pool.clone());
    let execution = pool.acquire("panic-original").await?;
    let explicit_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let explicit_proof = explicit_dropped.clone();
    let admission = store.reserve_run_driver_admission(
        "panic-original".into(),
        echo_agent::agent::CancellationToken::new(),
    )?;
    let registered = store.register_observed_run_driver::<()>(
        admission,
        store.lease_active_workspace_generation()?,
    )?;
    let observed = registered
        .start(move |mut resources| async move {
            resources.retain(RootDropProof(explicit_proof))?;
            resources.retain(execution)?;
            Err(crate::chat_driver::ChatTurnError::Observation {
                run_id: "panic-original".into(),
                execution_id: None,
            })
        })
        .await?;
    assert!(matches!(
        observed,
        Err(crate::chat_driver::ChatTurnError::Observation { .. })
    ));
    owner.track_external_owner(
        "foreign original",
        || Ok(()),
        futures::future::poll_fn(move |_| {
            // This specific poll_fn fixture retains its own capture. The
            // framework makes no such guarantee for arbitrary async unwinding.
            std::hint::black_box(&original);
            std::panic::resume_unwind(Box::new("actual foreign poll unwind"))
        }),
    );
    owner.track_external_owner("independent actual owner", || Ok(()), async move {
        completion.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    });
    let receipt = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let settlement = owner.start_join(receipt);
    let receipt =
        tokio::time::timeout(std::time::Duration::from_secs(2), settlement.clone().wait()).await?;
    assert!(!receipt.is_clean());
    assert!(receipt.continuation.is_some());
    assert!(!explicit_dropped.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(pool.active_execution_count(), 1);
    assert!(weak_agent.upgrade().is_some());
    assert_eq!(
        store
            .active_run_driver_receipt_count()
            .map_err(anyhow::Error::msg)?,
        2
    );
    assert!(completed.load(std::sync::atomic::Ordering::Acquire));
    assert!(!dropped.load(std::sync::atomic::Ordering::Acquire));
    let repeated =
        tokio::time::timeout(std::time::Duration::from_secs(2), settlement.clone().wait()).await?;
    assert!(repeated.continuation.is_some());
    assert!(!dropped.load(std::sync::atomic::Ordering::Acquire));
    // No matching proof exists: only dropping ALL test-owned roots releases
    // captures; this is not a physical-completion or recovery assertion.
    drop(receipt);
    drop(repeated);
    drop(settlement);
    Ok(())
}

#[tokio::test]
async fn aggregate_analysis_final_publication_resumes_original_root_without_waiter_retry()
-> anyhow::Result<()> {
    const NAME: &str = "runtime::tests::aggregate_analysis_final_publication_resumes_original_root_without_waiter_retry";
    if run_isolated_bootstrap_test(NAME)? {
        return Ok(());
    }
    let (_temp, runtime, mut services) = runtime_services_for_retention_test().await?;
    let analysis = services.app_state.session.analysis_runs.clone();
    let data = services
        .app_state
        .workspace_access()
        .product_data_for_scope("global", "global")
        .await?;
    let (runner_release, runner_held) = tokio::sync::oneshot::channel();
    let (at_publication, publication_held) = tokio::sync::oneshot::channel();
    let (publish, publication_release) = tokio::sync::oneshot::channel();
    let _original = data.start_analysis_monitor_barrier_fixture(
        "original-monitor",
        runner_held,
        Box::pin(async move {
            let _ = at_publication.send(());
            let _ = publication_release.await;
        }),
    )?;
    runner_release
        .send(())
        .map_err(|_| anyhow::anyhow!("original runner vanished"))?;
    publication_held.await?;
    let initial = services.begin_shutdown(ApplicationLifecycleReason::Shutdown, None)?;
    // Exercise the original 30-second monitor drain budget, unchanged.
    let observation =
        tokio::time::timeout(std::time::Duration::from_secs(35), services.join(initial)).await?;
    let root = observation
        .continuation
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("root did not retain unfinished analysis publication"))?;
    assert!(
        runtime
            .lifecycle_retention
            .publications
            .borrow()
            .as_ref()
            .is_some_and(|published| !published.final_receipt)
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while root
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .polling
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    publish
        .send(())
        .map_err(|_| anyhow::anyhow!("original monitor vanished"))?;
    // Observe the original publication only. Do not call Settlement.wait(),
    // kick() or note_progress() to hide a missing post-commit wakeup.
    let mut final_publication = root.publications.subscribe();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if final_publication
                .borrow()
                .as_ref()
                .is_some_and(|publication| publication.final_receipt)
            {
                break;
            }
            final_publication
                .changed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    assert!(!analysis.has_retained_owners());
    drop(data);
    drop(observation);
    drop(runtime);
    Ok(())
}

fn typed_root_retention_observation(
    phase: &str,
    root: &Arc<ApplicationLifecycleRetention>,
    store: &crate::tasks::task_runtime::TaskRuntimeStore,
    effects: &std::sync::atomic::AtomicUsize,
    dropped: &std::sync::atomic::AtomicBool,
) -> serde_json::Value {
    let (polling, parked_owner, normal_drained, revision, io_unsettled) = {
        let state = root.state.lock().unwrap_or_else(|error| error.into_inner());
        (
            state.polling,
            state.owner.is_some(),
            state.owner.as_ref().map(|(owner, _)| owner.normal_drained),
            state.revision,
            state
                .owner
                .as_ref()
                .and_then(|(owner, _)| owner.product_data_io.as_ref())
                .map(|io| io.has_unsettled_flows()),
        )
    };
    let resources = root
        .driver_resources
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .len();
    serde_json::json!({"phase":phase,"root_strong_count":Arc::strong_count(root),"polling":polling,
            "parked_owner":parked_owner,"normal_drained":normal_drained,"revision":revision,"io_unsettled":io_unsettled,
            "driver_resource_bundles":resources,"driver_count":store.active_run_driver_count(),
            "driver_resources_unsettled":store.has_unsettled_driver_resources(),
            "run_status":store.get_run("root-unknown").map(|run|run.map(|run|run.status)).map_err(|error|error.to_string()),
            "effects":effects.load(std::sync::atomic::Ordering::SeqCst),"drop_proof":dropped.load(std::sync::atomic::Ordering::Acquire)})
}

#[tokio::test]
async fn typed_shutdown_error_alone_retains_original_root_until_matching_backend_completion()
-> anyhow::Result<()> {
    use crate::tasks::task_runtime::store::RunTurnCompletion;
    use crate::tasks::task_runtime::{
        NativeAgentSource, RunTurnOrigin, RunTurnStatus, TurnVisibility,
    };
    use echo_agent::runtime::{AgentTurnDriver, EventSink, SinkControl, TurnRequest};
    const NAME: &str = "runtime::tests::typed_shutdown_error_alone_retains_original_root_until_matching_backend_completion";
    if run_isolated_bootstrap_test(NAME)? {
        return Ok(());
    }
    let (temp, runtime, mut services) = runtime_services_for_retention_test().await?;
    let store = services
        .app_state
        .tasks
        .runtime
        .clone()
        .ok_or_else(|| anyhow::anyhow!("store absent"))?;
    let weak_root = Arc::downgrade(&runtime.lifecycle_retention);
    let weak_state = Arc::downgrade(&services.app_state);
    let weak_analysis = Arc::downgrade(&services.app_state.session.analysis_runs);
    let weak_agent = Arc::downgrade(runtime.agent_handle.inner());
    store.create_run(
        "root-unknown",
        &store.active_workspace_id(),
        "conversation",
        "message",
        crate::tasks::task_runtime::DomainProfile::General,
        "goal",
        "task",
        crate::tasks::task_runtime::AttendedMode::Attended,
    )?;
    store.transition_run(
        "root-unknown",
        crate::tasks::task_runtime::TaskRunStatus::Running,
    )?;
    // Produce a genuine finite Turn before shutdown, but keep its result
    // pending until the original physical backend returns below.
    struct FiniteTurnSource<'a> {
        store: &'a crate::tasks::task_runtime::TaskRuntimeStore,
        source: NativeAgentSource,
    }
    #[async_trait::async_trait]
    impl EventSink for FiniteTurnSource<'_> {
        async fn on_event(
            &self,
            envelope: echo_agent::agent::EventEnvelope,
        ) -> echo_agent::error::Result<SinkControl> {
            if matches!(
                &envelope.payload,
                echo_agent::agent::AgentEvent::AssistantMessage { .. }
                    | echo_agent::agent::AgentEvent::ExecutionStatus(_)
                    | echo_agent::agent::AgentEvent::FinalAnswer(_)
                    | echo_agent::agent::AgentEvent::Error { .. }
                    | echo_agent::agent::AgentEvent::Cancelled
            ) {
                self.store.record_native_agent_event_for(
                        "root-unknown", &self.source,
                        serde_json::json!({"kind":"native_agent_event","execution_id":envelope.execution_id,"agent_envelope":envelope}),
                    ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            }
            Ok(SinkControl::Continue)
        }
    }
    const FINITE_TURN: &str = "typed-root-finite-turn";
    const FINITE_EXECUTION: &str = "typed-root-finite-execution";
    store.configure_run_continuation("root-unknown", true, false, None, None)?;
    assert!(matches!(
        store.claim_run_turn(
            "root-unknown",
            FINITE_TURN,
            RunTurnOrigin::User,
            TurnVisibility::Visible,
        )?,
        crate::tasks::task_runtime::store::RunTurnClaimOutcome::Started(_)
    ));
    let identity = echo_agent::agent::EventIdentity::new("typed-root-finite-stream", FINITE_TURN)?
        .with_conversation_id("conversation")?
        .with_run_id("root-unknown")?
        .with_message_id("message")?
        .with_execution_id(FINITE_EXECUTION)?;
    let source = store.bind_native_primary_source("root-unknown", &identity)?;
    let finite_receipt = AgentTurnDriver
        .drive(
            &echo_agent::testing::MockAgent::new("typed-root-source")
                .with_response("original accepted answer"),
            TurnRequest::new(identity, "produce the original finite result").invocation(
                echo_agent::agent::AgentInvocationContext {
                    runtime: Some(echo_agent::tools::ExternalRunContext {
                        conversation_id: Some("conversation".into()),
                        run_id: Some("root-unknown".into()),
                        turn_id: Some(FINITE_TURN.into()),
                        message_id: Some("message".into()),
                        execution_id: Some(FINITE_EXECUTION.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            &FiniteTurnSource {
                store: &store,
                source,
            },
        )
        .await?;
    assert!(matches!(
        finite_receipt.outcome,
        echo_agent::runtime::TurnOutcome::Completed
    ));
    assert!(
        store
            .direct_result_for_turn("root-unknown", FINITE_TURN)?
            .is_none()
    );
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (scope_tx, scope_rx) = tokio::sync::oneshot::channel();
    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
    let effects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend_effects = effects.clone();
    let backend = tokio::spawn(async move {
        let owner = scope_rx.await?;
        finish_rx.await?;
        backend_effects.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok::<String, tokio::sync::oneshot::error::RecvError>(owner)
    });
    let admission = store.reserve_run_driver_admission(
        "root-unknown".to_string(),
        echo_agent::agent::CancellationToken::new(),
    )?;
    let registration = store.register_observed_run_driver::<()>(
        admission,
        store.lease_active_workspace_generation()?,
    )?;
    let proof = dropped.clone();
    let observed = registration
        .start(move |mut owner| async move {
            owner.retain(RootDropProof(proof))?;
            let _ = scope_tx.send(owner.execution_context_id());
            Err(crate::chat_driver::ChatTurnError::Observation {
                run_id: "root-unknown".to_string(),
                execution_id: None,
            })
        })
        .await?;
    assert!(
        matches!(observed, Err(crate::chat_driver::ChatTurnError::Observation { ref run_id, .. }) if run_id == "root-unknown")
    );
    let normal = runtime
        .product_data_io
        .begin_owned_flow("independent actual normal write")?;
    let (normal_entered, entered) = tokio::sync::oneshot::channel();
    let (normal_release, normal_hold) = tokio::sync::oneshot::channel();
    let output = temp.path().join("normal-output");
    let output_task = output.clone();
    let normal_task = tokio::spawn(async move {
        let result = normal
            .run_async("write original normal output", async move {
                let _ = normal_entered.send(());
                normal_hold.await.map_err(|error| error.to_string())?;
                tokio::fs::write(output_task, "normal 中文🙂")
                    .await
                    .map_err(|error| error.to_string())
            })
            .await;
        normal.settle(result.as_ref().err().map(ToString::to_string));
        result
    });
    entered.await?;
    let initial = services.begin_shutdown(ApplicationLifecycleReason::Shutdown, None)?;
    let receipt = {
        let join = services.join(initial);
        tokio::pin!(join);
        assert!(futures::poll!(join.as_mut()).is_pending());
        normal_release
            .send(())
            .map_err(|_| anyhow::anyhow!("normal producer vanished"))?;
        let completed_normal_write = normal_task.await??;
        completed_normal_write.map_err(anyhow::Error::msg)?;
        assert_eq!(tokio::fs::read_to_string(output).await?, "normal 中文🙂");
        eprintln!(
            "TYPED_ROOT_RETENTION:{}",
            typed_root_retention_observation(
                "join.before",
                &runtime.lifecycle_retention,
                &store,
                &effects,
                &dropped
            )
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), join)
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "typed shutdown timeout: {}",
                    typed_root_retention_observation(
                        "join.timeout",
                        &runtime.lifecycle_retention,
                        &store,
                        &effects,
                        &dropped
                    )
                )
            })?
    };
    let error = anyhow::Error::new(receipt.into_error());
    drop(runtime);
    let lifecycle = error
        .downcast_ref::<ApplicationLifecycleError>()
        .ok_or_else(|| anyhow::anyhow!("typed lifecycle error lost"))?;
    let root = lifecycle
        .receipt
        .continuation
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("typed error lost original root"))?;
    eprintln!(
        "TYPED_ROOT_RETENTION:{}",
        typed_root_retention_observation("strong-root.before", root, &store, &effects, &dropped)
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while Arc::strong_count(root) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "typed shutdown timeout: {}",
            typed_root_retention_observation(
                "strong-root.timeout",
                root,
                &store,
                &effects,
                &dropped
            )
        )
    })?;
    assert!(weak_state.upgrade().is_some());
    assert!(weak_analysis.upgrade().is_some());
    assert!(!dropped.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(store.begin_workspace_transition().await.is_err());
    assert!(
        store
            .reserve_run_driver_admission(
                "root-unknown".to_string(),
                echo_agent::agent::CancellationToken::new()
            )
            .is_err()
    );
    assert_eq!(
        store.get_run("root-unknown")?.map(|run| run.status),
        Some(crate::tasks::task_runtime::TaskRunStatus::Running)
    );
    {
        let original_agent = weak_agent
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("original Agent was destroyed"))?;
        assert!(
            original_agent
                .read()
                .await
                .tool_names()
                .iter()
                .any(|name| name == "read_file")
        );
        assert!(
            !original_agent
                .read()
                .await
                .tool_names()
                .iter()
                .any(|name| matches!(
                    name.as_str(),
                    "task_create"
                        | "task_update"
                        | "task_list"
                        | "task_execute"
                        | "create_complex_task"
                )),
            "retained lifecycle owner must keep current non-graph product capabilities"
        );
    }
    let observer = ApplicationLifecycleSettlement {
        result: root.publications.subscribe(),
        fallback: lifecycle.receipt.clone(),
        retention: root.clone(),
    };
    finish_tx
        .send(())
        .map_err(|_| anyhow::anyhow!("original backend disappeared"))?;
    let owner = backend.await??;
    assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst), 1);
    store.finish_run_turn_with_result(
        "root-unknown",
        RunTurnCompletion {
            turn_id: finite_receipt.turn_id.as_str(),
            status: RunTurnStatus::Ended,
            elapsed_seconds: finite_receipt
                .elapsed
                .as_secs()
                .saturating_add(u64::from(finite_receipt.elapsed.subsec_nanos() > 0)),
            final_message_id: finite_receipt
                .final_message_id
                .as_ref()
                .map(|id| id.as_str()),
            error_fingerprint: None,
        },
        None,
        Some(finite_receipt.final_answer.as_deref()),
    )?;
    assert_eq!(
        store.get_run("root-unknown")?.map(|run| run.status),
        Some(crate::tasks::task_runtime::TaskRunStatus::Running),
        "the finite result cannot settle the still-unconfirmed physical owner"
    );
    store
        .complete_joined_owner_for_test("root-unknown", &owner)
        .await?;
    eprintln!(
        "TYPED_ROOT_RETENTION:{}",
        typed_root_retention_observation("backend-matched", root, &store, &effects, &dropped)
    );
    let _receipt = tokio::time::timeout(std::time::Duration::from_secs(3), observer.wait())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "typed shutdown timeout: {}",
                typed_root_retention_observation(
                    "observer.timeout",
                    root,
                    &store,
                    &effects,
                    &dropped
                )
            )
        })?;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let final_published = root
                .publications
                .borrow()
                .as_ref()
                .is_some_and(|publication| publication.final_receipt);
            if final_published {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "typed shutdown timeout: {}",
            typed_root_retention_observation(
                "final-publication.timeout",
                root,
                &store,
                &effects,
                &dropped
            )
        )
    })?;
    eprintln!(
        "TYPED_ROOT_RETENTION:{}",
        typed_root_retention_observation(
            "final-publication.observed",
            root,
            &store,
            &effects,
            &dropped
        )
    );
    assert!(dropped.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        store.get_run("root-unknown")?.map(|run| run.status),
        Some(crate::tasks::task_runtime::TaskRunStatus::Completed)
    );
    drop(store);
    drop(_receipt);
    drop(error);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while weak_root.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await.map_err(|_| anyhow::anyhow!("typed shutdown timeout: phase=weak-root-release root_strong={} state_alive={} analysis_alive={} agent_alive={} effects={} drop_proof={}",
            weak_root.strong_count(), weak_state.strong_count()>0, weak_analysis.strong_count()>0, weak_agent.strong_count()>0,
            effects.load(std::sync::atomic::Ordering::SeqCst), dropped.load(std::sync::atomic::Ordering::Acquire)))?;
    assert!(weak_state.upgrade().is_none());
    assert!(weak_analysis.upgrade().is_none());
    assert!(weak_agent.upgrade().is_none());
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn channel_pending_observation_is_not_a_final_cleanup_failure() -> anyhow::Result<()> {
    use crate::channel_runtime::test_support;
    use std::sync::atomic::Ordering;
    let (plugin, mut probe) = test_support::channel(true, false, false);
    let channels = crate::channel_runtime::ChannelRuntime::with_original_test_plugin(
        std::sync::Weak::new(),
        plugin,
    )
    .map_err(anyhow::Error::msg)?;
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.bind_channel_runtime(channels);
    let initial = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let settlement = owner.start_join(initial);
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), settlement.wait()).await;
    let entered =
        tokio::time::timeout(std::time::Duration::from_secs(2), probe.started.notified()).await;
    // 包括观察失败时也先释放真实producer；不通过额外kick或预join掩盖首次Pending。
    probe
        .release
        .take()
        .ok_or_else(|| anyhow::anyhow!("original stop release missing"))?
        .send(())
        .map_err(|_| anyhow::anyhow!("original stop owner vanished"))?;
    entered?;
    let first = first?;
    let was_pending = first.continuation.is_some() && !first.physically_final && !first.is_clean();
    let initial_failures = first.failures.clone();
    // wait_final只订阅原进度，原stop postcommit负责唤醒同一个Root。
    let final_receipt =
        tokio::time::timeout(std::time::Duration::from_secs(2), first.wait_final()).await?;
    assert!(
        was_pending,
        "pending cleanup escaped original resource retention"
    );
    assert!(
        initial_failures.is_empty(),
        "in-flight cleanup was recorded as a failure: {initial_failures:?}"
    );
    assert!(final_receipt.physically_final && final_receipt.continuation.is_none());
    assert!(
        final_receipt.is_clean(),
        "normal original stop became a permanent failure: {final_receipt}"
    );
    assert_eq!(probe.stops.load(Ordering::SeqCst), 1);
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn channel_postcommit_finalizes_original_root_without_an_external_wait_kick()
-> anyhow::Result<()> {
    use crate::channel_runtime::test_support;
    use std::sync::atomic::Ordering;
    let (plugin, mut probe) = test_support::channel(true, false, false);
    let channels = crate::channel_runtime::ChannelRuntime::with_original_test_plugin(
        std::sync::Weak::new(),
        plugin,
    )
    .map_err(anyhow::Error::msg)?;
    let weak_channels = Arc::downgrade(&channels);
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.bind_channel_runtime(channels.clone());
    let (dependency_closed, dependency_observer) = tokio::sync::oneshot::channel();
    owner.specialist_teardown_started = Some(dependency_closed);
    let root = owner
        .retention
        .upgrade()
        .ok_or_else(|| anyhow::anyhow!("root absent"))?;
    let mut publications = root.publications.subscribe();
    let initial = owner.begin_shutdown(
        ApplicationLifecycleReason::Shutdown,
        Some(anyhow::anyhow!("original desktop exit error")),
    );
    let settlement = owner.start_join(initial);
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), settlement.wait()).await?;
    tokio::time::timeout(std::time::Duration::from_secs(2), probe.started.notified()).await?;
    assert!(first.continuation.is_some());
    assert!(!first.physically_final);
    assert_eq!(probe.stops.load(Ordering::SeqCst), 1);
    let waiter = tokio::spawn(first.clone().wait_final());
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());
    waiter.abort();
    assert!(waiter.await.is_err());
    drop(channels);
    assert!(weak_channels.upgrade().is_some());
    assert!(
        !root
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .owner
            .as_ref()
            .is_some_and(|(owner, _)| owner.primary_closed)
    );
    probe
        .release
        .take()
        .ok_or_else(|| anyhow::anyhow!("release absent"))?
        .send(())
        .map_err(|_| anyhow::anyhow!("original stop owner vanished"))?;
    // Observe publication directly: no Settlement.wait/note_progress/kick
    // is allowed to make this post-commit completion happen.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if publications
                .borrow()
                .as_ref()
                .is_some_and(|p| p.final_receipt)
            {
                break;
            }
            publications
                .changed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    dependency_observer.await?;
    let final_receipt =
        tokio::time::timeout(std::time::Duration::from_secs(2), first.wait_final()).await?;
    assert!(final_receipt.physically_final);
    assert!(final_receipt.continuation.is_none());
    assert_eq!(
        final_receipt.primary_error.as_deref(),
        Some("original desktop exit error")
    );
    assert!(final_receipt.into_result().is_err());
    assert_eq!(probe.stops.load(Ordering::SeqCst), 1);
    assert!(weak_channels.upgrade().is_none());
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn channel_stop_error_keeps_original_dependencies_and_repeated_wait_does_not_retry()
-> anyhow::Result<()> {
    use crate::channel_runtime::test_support;
    use std::sync::atomic::Ordering;
    let directory = tempfile::tempdir()?;
    let base = directory.path().join("sqlite-runtime");
    let conversations = crate::infra::create_conversation_store_in(&base)?;
    let runtime_state = crate::infra::create_runtime_state_store_in(&base)?;
    let primary = AgentHandle::new(
        echo_agent::prelude::ReactAgentBuilder::new()
            .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
            .conversation_store(conversations.clone())
            .state_store(runtime_state.clone())
            .build()?,
    );
    let state = Arc::new(AppState::from_shared(
        primary.clone(),
        None,
        Arc::new(HitlDispatcher::new()),
        Some(conversations),
        Some(runtime_state),
        EkoConfig::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            directory.path().join("mcp.json"),
            Default::default(),
        )),
        crate::product_data_io::ProductDataIoService::new(),
    )?);
    let weak_state = Arc::downgrade(&state);
    let (plugin, probe) = test_support::channel(false, true, false);
    let channels = crate::channel_runtime::ChannelRuntime::with_original_test_plugin(
        Arc::downgrade(&state),
        plugin,
    )
    .map_err(anyhow::Error::msg)?;
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.bind_app_state(state.clone());
    owner.bind_primary_agent(primary);
    owner.bind_channel_runtime(channels.clone());
    drop(state);
    let root = owner
        .retention
        .upgrade()
        .ok_or_else(|| anyhow::anyhow!("root absent"))?;
    let mut publications = root.publications.subscribe();
    let initial = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let settlement = owner.start_join(initial);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let failed = publications.borrow().as_ref().is_some_and(|p| {
                p.receipt
                    .failures
                    .iter()
                    .any(|failure| failure.error.contains("mock_stop_error"))
            });
            if failed {
                break;
            }
            publications
                .changed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    for _ in 0..3 {
        let observed = settlement.clone().wait().await;
        assert!(observed.continuation.is_some());
        assert!(!observed.physically_final);
    }
    // Cached wait can move the original owner into its single-flight poll.
    // Wait only for that poll, then inspect the parked owner under one lock.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            {
                let state = root.state.lock().unwrap_or_else(|error| error.into_inner());
                if !state.polling {
                    assert!(state.owner.as_ref().is_some_and(|(owner, _)| {
                        !owner.primary_closed && owner.channel_runtime.is_some()
                    }));
                    break;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(probe.stops.load(Ordering::SeqCst), 1);
    // A changed test flag is not physical evidence. Only a successful
    // explicit stop of the original handle can wake legal final cleanup.
    probe.fail.store(false, Ordering::SeqCst);
    channels
        .retry_original_stop_for_test()
        .await
        .map_err(anyhow::Error::msg)?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if publications
                .borrow()
                .as_ref()
                .is_some_and(|p| p.final_receipt)
            {
                break;
            }
            publications
                .changed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let final_receipt = publications
        .borrow()
        .as_ref()
        .map(|publication| publication.receipt.clone())
        .ok_or_else(|| anyhow::anyhow!("original final publication missing"))?;
    assert!(final_receipt.physically_final && !final_receipt.is_clean());
    assert!(
        final_receipt
            .failures
            .iter()
            .any(|failure| failure.error.contains("mock_stop_error")),
        "legal cleanup retry erased the original failed stop fact"
    );
    assert_eq!(probe.stops.load(Ordering::SeqCst), 2);
    assert!(
        weak_state.upgrade().is_none(),
        "final cleanup retained the original application owner"
    );
    Ok(())
}

#[cfg(feature = "channels")]
#[tokio::test]
async fn channel_cleanup_unwind_retains_original_slot_without_repolling_the_producer()
-> anyhow::Result<()> {
    use crate::channel_runtime::test_support;
    use std::sync::atomic::Ordering;
    let (plugin, probe) = test_support::channel(false, false, true);
    let channels = crate::channel_runtime::ChannelRuntime::with_original_test_plugin(
        std::sync::Weak::new(),
        plugin,
    )
    .map_err(anyhow::Error::msg)?;
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.bind_channel_runtime(channels.clone());
    let root = owner
        .retention
        .upgrade()
        .ok_or_else(|| anyhow::anyhow!("root absent"))?;
    let mut publications = root.publications.subscribe();
    let initial = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let settlement = owner.start_join(initial);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if publications.borrow().as_ref().is_some_and(|p| {
                p.receipt.failures.iter().any(|failure| {
                    failure
                        .error
                        .contains("Original cleanup producer unavailable")
                })
            }) {
                break;
            }
            publications
                .changed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    for _ in 0..3 {
        let observed = settlement.clone().wait().await;
        assert!(observed.continuation.is_some());
        assert!(!observed.physically_final);
    }
    // The cached wait may have started the same original owner's poll.
    // Quiescence is the observation boundary, not the assertion's outcome.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            {
                let state = root.state.lock().unwrap_or_else(|error| error.into_inner());
                if !state.polling {
                    assert!(state.owner.as_ref().is_some_and(|(owner, _)| {
                        !owner.primary_closed
                            && owner
                                .channel_runtime
                                .as_ref()
                                .is_some_and(|original| Arc::ptr_eq(original, &channels))
                    }));
                    break;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(probe.stops.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn final_wait_requires_original_final_evidence_and_preserves_diagnostics()
-> anyhow::Result<()> {
    let missing = ApplicationLifecycleReceipt::new(ApplicationLifecycleReason::Shutdown, None)
        .wait_final()
        .await;
    assert!(!missing.physically_final);
    assert!(missing.into_result().is_err());
    let (sender, receiver) = tokio::sync::watch::channel(None);
    drop(sender);
    let closed = ApplicationLifecycleReceipt::new(ApplicationLifecycleReason::Shutdown, None)
        .wait_final_publications(receiver)
        .await;
    assert!(!closed.physically_final);
    assert!(closed.into_result().is_err());
    let owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    let mut final_receipt = owner
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await;
    assert!(final_receipt.physically_final);
    final_receipt.record("original completed cleanup", "completed error");
    let final_receipt = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        final_receipt.wait_final(),
    )
    .await?;
    assert!(final_receipt.physically_final);
    assert_eq!(final_receipt.failures.len(), 1);
    assert!(final_receipt.into_result().is_err());
    Ok(())
}

#[tokio::test]
async fn dropping_join_waiter_does_not_abandon_owned_settlement() {
    let join_started = Arc::new(tokio::sync::Notify::new());
    let release_join = Arc::new(tokio::sync::Notify::new());
    let settled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let join_started_task = Arc::clone(&join_started);
    let release_join_task = Arc::clone(&release_join);
    let settled_task = Arc::clone(&settled);
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.track_external_owner("parked settlement", || Ok(()), async move {
        join_started_task.notify_one();
        release_join_task.notified().await;
        settled_task.store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    });
    let receipt = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let settlement = owner.start_join(receipt);
    let observer = settlement.clone();
    let waiter = tokio::spawn(settlement.wait());
    join_started.notified().await;
    waiter.abort();
    let _ = waiter.await;
    release_join.notify_one();

    let receipt = tokio::time::timeout(std::time::Duration::from_secs(1), observer.wait())
        .await
        .unwrap_or_else(|_| {
            ApplicationLifecycleReceipt::new(
                ApplicationLifecycleReason::Shutdown,
                Some(anyhow::anyhow!("owned settlement timed out")),
            )
        });
    assert!(receipt.is_clean(), "unexpected receipt: {receipt}");
    assert!(settled.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio::test(flavor = "current_thread")]
async fn application_shutdown_joins_blocking_operation_after_caller_abort() -> Result<(), String> {
    let store = Arc::new(
        crate::tasks::task_runtime::TaskRuntimeStore::new_in_memory()
            .map_err(|error| error.to_string())?,
    );
    let operation = crate::tasks::task_runtime::TaskRuntimeOperation::new(store.clone());
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let caller = tokio::spawn(async move {
        operation
            .run_owned("application shutdown barrier", move || {
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .map_err(|error| {
                        crate::tasks::task_runtime::StoreError::InvalidPlan(error.to_string())
                    })?;
                Ok(())
            })
            .await
    });
    entered_rx
        .await
        .map_err(|_| "blocking operation did not enter".to_string())?;
    caller.abort();
    let _ = caller.await;

    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.bind_task_runtime(store.clone());
    let receipt = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let rejected = crate::tasks::task_runtime::TaskRuntimeOperation::new(store.clone())
        .run_owned("late application operation", || Ok(()))
        .await;
    if !rejected.is_err_and(|error| error.to_string().contains("admission is closed")) {
        return Err("application phase one did not close TaskRuntime operations".to_string());
    }
    let settlement = owner.start_join(receipt);
    let waiter = tokio::spawn(settlement.wait());
    tokio::task::yield_now().await;
    if waiter.is_finished() {
        return Err("application shutdown crossed an active TaskRuntime operation".to_string());
    }
    release_tx
        .send(())
        .map_err(|error| format!("failed to release blocking operation: {error}"))?;
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .map_err(|_| "application settlement timed out".to_string())?
        .map_err(|error| format!("application settlement failed to join: {error}"))?;
    if !receipt.is_clean() {
        return Err(format!("unexpected lifecycle receipt: {receipt}"));
    }
    if store.active_operation_count() != 0 {
        return Err("TaskRuntime operation supervisor remained active".to_string());
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn application_shutdown_closes_project_pty_before_host_io_teardown() -> anyhow::Result<()> {
    const NAME: &str =
        "runtime::tests::application_shutdown_closes_project_pty_before_host_io_teardown";
    if run_isolated_bootstrap_test(NAME)? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let code = temp.path().join("project-code");
    std::fs::create_dir(&code)?;
    std::fs::write(code.join("keep.txt"), "user code")?;
    let primary = AgentHandle::new(
        echo_agent::agent::ReactAgentBuilder::new()
            .model("mock-model")
            .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
            .build()?,
    );
    let io = crate::product_data_io::ProductDataIoService::new();
    let state = Arc::new(AppState::from_shared(
        primary.clone(),
        None,
        Arc::new(HitlDispatcher::new()),
        None,
        None,
        EkoConfig::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            temp.path().join("mcp.json"),
            Default::default(),
        )),
        io.clone(),
    )?);
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
    owner.bind_app_state(state.clone());
    owner.bind_primary_agent(primary);
    owner.bind_product_data_io(io);
    let (workspace, _) = state
        .workspace_service()
        .create_project_workspace_owned(
            "pty-project",
            crate::workspace::WorkspaceKind::General,
            crate::workspace::ProjectSource::ExistingLocal { path: code.clone() },
        )
        .await?;
    let project = state
        .workspace_access()
        .project_resources_for_workspace(
            workspace.id.as_str(),
            &workspace.opaque_product_data_generation(),
        )
        .await?;
    state
        .terminal
        .create_with_shell_and_resources_for_test(
            "owned-project-pty".to_string(),
            Some(project.working_dir().to_path_buf()),
            "/bin/sh".to_string(),
            project.resource_guards(),
        )
        .await
        .map_err(anyhow::Error::msg)?;
    drop(project);
    let busy_before = state
        .workspace_access()
        .ensure_workspace_idle_for_delete(&workspace.id)
        .await
        .is_err();
    let controls_before = state
        .workspace
        .runtimes
        .activity_snapshot()
        .await?
        .into_iter()
        .find(|activity| activity.workspace_id == workspace.id)
        .map(|activity| activity.active_controls)
        .unwrap_or(0);
    let initial = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let receipt = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        owner.start_join(initial).wait(),
    )
    .await?;
    assert!(receipt.is_clean(), "project PTY did not settle: {receipt}");
    assert!(busy_before);
    assert_eq!(controls_before, 1);
    assert!(state.terminal.list().is_empty());
    let controls_after = state
        .workspace
        .runtimes
        .activity_snapshot()
        .await?
        .into_iter()
        .find(|activity| activity.workspace_id == workspace.id)
        .map(|activity| activity.active_controls)
        .unwrap_or(0);
    assert_eq!(controls_after, 0);
    assert_eq!(std::fs::read_to_string(code.join("keep.txt"))?, "user code");
    Ok(())
}

fn make_test_classifier() -> KeywordClassifier {
    let mut c = KeywordClassifier::new();
    c.add_skill_keywords("coding", &["写代码", "编程", "调试", "debug", "实现"]);
    c.add_skill_keywords("paper-search", &["论文检索", "arxiv", "文献检索", "找论文"]);
    c.add_skill_keywords(
        "evidence-medicine",
        &["医学文献", "pubmed", "临床试验", "循证"],
    );
    c
}

#[test]
fn test_classifier_routes_coding_query() -> anyhow::Result<()> {
    let c = make_test_classifier();
    let intent = tokio::runtime::Runtime::new()?.block_on(c.classify("帮我写代码实现排序", &[]));
    assert!(
        matches!(intent, echo_agent::intent::Intent::SkillRequired { ref skill_name, .. } if skill_name == "coding"),
        "Should route to coding, got {:?}",
        intent
    );
    Ok(())
}

#[test]
fn test_classifier_routes_research_query() -> anyhow::Result<()> {
    let c = make_test_classifier();
    let rt = tokio::runtime::Runtime::new()?;
    let intent = rt.block_on(c.classify("帮我搜索 arxiv 上的论文", &[]));
    assert!(
        matches!(intent, echo_agent::intent::Intent::SkillRequired { ref skill_name, .. } if skill_name == "paper-search"),
        "arxiv should match paper-search, got {:?}",
        intent
    );
    Ok(())
}

#[test]
fn test_classifier_routes_medical_query() -> anyhow::Result<()> {
    let c = make_test_classifier();
    let rt = tokio::runtime::Runtime::new()?;
    let intent = rt.block_on(c.classify("搜索 pubmed 上关于骨质疏松的文献", &[]));
    assert!(
        matches!(intent, echo_agent::intent::Intent::SkillRequired { ref skill_name, .. } if skill_name == "evidence-medicine"),
        "PubMed should route to evidence-medicine, got {:?}",
        intent
    );
    Ok(())
}

#[test]
fn test_classifier_no_match_returns_fallback() -> anyhow::Result<()> {
    let c = make_test_classifier();
    let rt = tokio::runtime::Runtime::new()?;
    let intent = rt.block_on(c.classify("今天天气怎么样", &[]));
    assert!(
        matches!(intent, echo_agent::intent::Intent::Fallback),
        "Weather should be Fallback, got {:?}",
        intent
    );
    Ok(())
}

#[test]
fn test_classifier_empty_returns_fallback() -> anyhow::Result<()> {
    let c = KeywordClassifier::new();
    let rt = tokio::runtime::Runtime::new()?;
    let intent = rt.block_on(c.classify("帮我写代码", &[]));
    assert!(matches!(intent, echo_agent::intent::Intent::Fallback));
    Ok(())
}

#[test]
fn test_classifier_word_boundary_no_false_positive() -> anyhow::Result<()> {
    let mut c = KeywordClassifier::new();
    c.add_skill_keywords("coding", &["bug"]);
    let rt = tokio::runtime::Runtime::new()?;
    let intent = rt.block_on(c.classify("I am debugging the code", &[]));
    assert!(
        matches!(intent, echo_agent::intent::Intent::Fallback),
        "'debugging' should not trigger 'bug', got {:?}",
        intent
    );
    let intent = rt.block_on(c.classify("there is a bug in my code", &[]));
    assert!(
        matches!(intent, echo_agent::intent::Intent::SkillRequired { .. }),
        "Standalone 'bug' should trigger coding, got {:?}",
        intent
    );
    Ok(())
}
