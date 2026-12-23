#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::agent::ReactAgentBuilder;
    use echo_agent::testing::MockLlmClient;

    async fn seed_curated_draft(
        echo_agent_dir: &std::path::Path,
        name: &str,
        draft_path: &std::path::Path,
    ) -> Result<(), String> {
        use echo_agent::evolution::{
            SkillApprovalArtifact, SkillMeta, SkillMutationKind, SkillMutationOutcome,
            SkillMutationRequest,
        };

        // The mutation audit is a business table on the shared owner; the test
        // directory supplies an isolated state root, never a JSONL file.
        let database = crate::state::sqlite::open_global_database_in(echo_agent_dir)
            .map_err(|error| error.to_string())?;
        let authority =
            crate::evolution::review_integration::skill_mutation_authority_with_database(
                &database,
                echo_agent_dir,
            )
            .map_err(|e| e.to_string())?;
        let before = authority
            .curator()
            .load_state()
            .map_err(|error| error.to_string())?;
        let mut after = before.clone();
        let now = chrono::Utc::now();
        after.skills.insert(
            name.to_string(),
            SkillMeta {
                name: name.to_string(),
                path: Some(
                    echo_agent::evolution::SkillFileMutation::canonical_path(draft_path)
                        .map_err(|error| error.to_string())?,
                ),
                lifecycle: echo_agent::evolution::SkillLifecycle::Draft,
                created_at: now,
                last_used_at: now,
                last_modified_at: now,
                pinned: false,
                agent_created: true,
                superseded_by: None,
            },
        );
        let request = SkillMutationRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            entity_key: name.to_string(),
            kind: SkillMutationKind::Draft,
            reason: "test fixture Draft".to_string(),
            files: Vec::new(),
            curator_before: before,
            curator_after: after,
            rollback_of: None,
        };
        let preview = authority
            .preview(&request)
            .map_err(|error| error.to_string())?;
        let approval = SkillApprovalArtifact::new(
            uuid::Uuid::new_v4().to_string(),
            preview.operation_digest,
            "eko:test-fixture",
            now,
        );
        match authority
            .apply(request, approval)
            .await
            .map_err(|error| error.to_string())?
        {
            SkillMutationOutcome::Applied(_) | SkillMutationOutcome::AlreadyApplied(_) => Ok(()),
            outcome => Err(format!("Draft fixture did not settle: {outcome:?}")),
        }
    }

    async fn skill_projection_present(
        agent: &crate::agent_handle::AgentHandle,
        name: &str,
    ) -> bool {
        context_projection_present(agent, format!("echo-agent:skill:{name}")).await
    }

    async fn context_projection_present(
        agent: &crate::agent_handle::AgentHandle,
        marker: String,
    ) -> bool {
        agent
            .read_async(|agent| {
                Box::pin(async move { agent.context().lock().await.has_projection(&marker) })
            })
            .await
    }

    struct FanoutFixture {
        temp: tempfile::TempDir,
        state: Arc<AppState>,
        seed_pool: Arc<crate::agent_pool::AgentPool>,
        workspaces: Vec<crate::workspace::Workspace>,
    }

    impl FanoutFixture {
        async fn finish(&self) -> Result<(), String> {
            self.state
                .workspace.shutdown_workspace_runtimes()
                .await
                .map_err(|error| error.to_string())?;
            self.seed_pool.shutdown().await?;
            self.state.task_runtime_service().shutdown_command_cells().await?;
            self.state.session.product_data_io.join_shutdown().await
        }
    }

    async fn fanout_fixture(workspace_count: usize) -> Result<FanoutFixture, String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let skill_root = temp.path().join("skills");
        let skill = skill_root.join("fanout-skill");
        std::fs::create_dir_all(&skill).map_err(|error| error.to_string())?;
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: fanout-skill\ndescription: fanout fixture\n---\nfanout",
        )
        .map_err(|error| error.to_string())?;
        let primary = crate::agent_handle::AgentHandle::new(
            ReactAgentBuilder::new()
                .llm_client(Arc::new(MockLlmClient::new()))
                .system_prompt("extension fanout test")
                .enable_tools()
                .working_dir(temp.path())
                .build()
                .map_err(|error| error.to_string())?,
        );
        let mcp = Arc::new(crate::mcp_config_runtime::McpConfigRuntime::new(
            temp.path().join("mcp.json"),
            Default::default(),
        ));
        let plugin_runtime = crate::plugin_runtime::PluginRuntimeService::new_for_test(
            primary.clone(),
            temp.path().to_path_buf(),
            temp.path().join("plugins.json"),
            temp.path().join("plugin-data"),
        )
        .await
        .map_err(|error| error.to_string())?;
        let conversation_store =
            crate::infra::create_conversation_store_in(temp.path().join("global-state"))
                .map_err(|e| e.to_string())?;
        let mut state = AppState::from_shared(
            primary.clone(),
            None,
            Arc::new(crate::hitl::HitlDispatcher::new()),
            Some(conversation_store.clone()),
            None,
            Default::default(),
            mcp,
            crate::product_data_io::ProductDataIoService::new(),
        )
        .map_err(|error| error.to_string())?
        .with_plugin_runtime(Some(plugin_runtime.clone()));
        let command_cells =
            crate::tasks::task_runtime::command_cells::CommandCellRuntimeService::new(
                Arc::new(echo_agent::sandbox::SandboxManager::local_sandbox()),
                state.storage.chat_events.clone(),
                state.session.product_data_io.clone(),
            )?;
        state = state
            .with_command_cell_runtime(command_cells.clone())
            .map_err(|error| error.to_string())?;
        let seed_pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(primary, None, None, 8, false)
                .await
                .with_workspace_fork_services_for_test(
                    command_cells,
                    state.session.product_data_io.clone(),
                )
                .map_err(|error| error.to_string())?,
        );
        seed_pool
            .update_mcp_config_snapshot(Default::default())
            .await;
        plugin_runtime
            .bind_agent_pool(Arc::downgrade(&seed_pool))
            .await
            .map_err(|error| error.to_string())?;
        seed_pool.apply_conversation_store(conversation_store).await;
        state.set_pool(seed_pool.clone());
        state.skills_hub = Arc::new(tokio::sync::RwLock::new(SkillsHub::with_root(
            skill_root.clone(),
        )));
        let enabled_config_path = temp.path().join("enabled-skills.json");
        state.extension_control = Arc::new(ExtensionControlService::with_enabled_config_path(
            enabled_config_path.clone(),
        ));
        let registry = Arc::new(
            crate::workspace::registry::WorkspaceRegistry::with_base_dir(
                temp.path().join("workspaces"),
            )
            .map_err(|error| error.to_string())?,
        );
        let mut workspaces = Vec::new();
        for index in 0..workspace_count {
            let name = format!("workspace-{index}");
            workspaces.push(
                registry
                    .create_at(
                        &name,
                        crate::workspace::WorkspaceKind::General,
                        temp.path().join(&name),
                    )
                    .map_err(|error| error.to_string())?,
            );
        }
        state.workspace.registry = registry;
        let state = Arc::new(state);
        for workspace in &workspaces {
            state
                .workspace_service().switch_workspace(workspace.clone())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(FanoutFixture {
            temp,
            state,
            seed_pool,
            workspaces,
        })
    }

    async fn begin_shutdown_after_extension_admission(
        state: &Arc<AppState>,
    ) -> Result<tokio::task::JoinHandle<Result<(), String>>, String> {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        state.task_runtime_service().shutdown_command_cells().await?;
        state.session.product_data_io.begin_shutdown()?;
        let product_data_io = state.session.product_data_io.clone();
        let shutdown = tokio::spawn(async move { product_data_io.join_shutdown().await });
        tokio::task::yield_now().await;
        if shutdown.is_finished() {
            shutdown.await.map_err(|error| error.to_string())??;
            return Err(
                "extension mutation was not admitted into ProductData lifecycle".to_string(),
            );
        }
        Ok(shutdown)
    }

    async fn hook_test_target(
        fixture: &FanoutFixture,
        workspace_index: usize,
        source_name: &str,
        matcher: &str,
    ) -> Result<
        (
            crate::extension_commands::ExtensionRequestScope,
            crate::state::ScopedChatRuntime,
        ),
        String,
    > {
        use echo_agent::skills::hooks::{HookAction, HookEvent, HookRule, HooksDefinition};

        let workspace = fixture
            .workspaces
            .get(workspace_index)
            .ok_or_else(|| "Hook Test workspace fixture is missing".to_string())?;
        let control = fixture
            .state
            .workspace_access().workspace_control_for_scope(workspace.id.as_str())
            .await
            .map_err(|error| error.to_string())?;
        let scope = crate::extension_commands::ExtensionRequestScope::new(
            control.workspace_id(),
            control.generation(),
            None,
            None,
        )
        .map_err(|error| error.to_string())?;
        let runtime = control.runtime().clone();
        let registry = runtime
            .primary_agent()
            .read_async(|agent| Box::pin(async move { Arc::clone(agent.hook_registry()) }))
            .await;
        {
            let mut hooks = registry.write().await;
            // workspace fork会装载用户级规则；只隔离本测试目标registry，
            // 不改进程环境或原fixture，也不滤掉回执来掩盖owner串流。
            hooks.clear_user_hooks();
            hooks.register(
                source_name,
                &control.project_root().display().to_string(),
                HooksDefinition {
                    rules: std::collections::HashMap::from([(
                        HookEvent::PreToolUse,
                        vec![HookRule {
                            matcher: matcher.to_string(),
                            hooks: vec![HookAction::Prompt {
                                prompt: format!("只用于dry-run投影的来源：{source_name} 中文🌊"),
                            }],
                        }],
                    )]),
                },
            );
        }
        Ok((scope, runtime))
    }

    fn hook_test_request(
        scope: &crate::extension_commands::ExtensionRequestScope,
        label: &str,
        matcher: &str,
    ) -> crate::extension_commands::ExtensionCommandRequest {
        use crate::extension_commands::{ExtensionCommand, ExtensionCommandRequest, HookCommand};
        ExtensionCommandRequest {
            request_id: format!("hook-test-request-{label}"),
            operation_id: format!("hook-test-operation-{label}"),
            scope: Some(scope.clone()),
            command: ExtensionCommand::Hooks(HookCommand::Test {
                event: "PreToolUse".to_string(),
                matcher: matcher.to_string(),
            }),
        }
    }

    fn checked_hook_test_matches(
        receipt: crate::extension_commands::ExtensionCommandReceipt,
        expected_scope: &crate::extension_commands::ExtensionRequestScope,
        label: &str,
        expected_matcher: &str,
    ) -> Result<Vec<crate::extension_commands::HookTestMatchProjection>, String> {
        use crate::extension_commands::{
            ExtensionCommandReceipt, ExtensionCommandStatus, HookCommandReceipt,
        };
        let ExtensionCommandReceipt::Hooks {
            meta,
            receipt:
                Some(HookCommandReceipt::Tested {
                    event,
                    matcher,
                    matches,
                }),
        } = receipt
        else {
            return Err(format!(
                "Hook Test did not return a typed Tested receipt: {receipt:?}"
            ));
        };
        assert_eq!(meta.status, ExtensionCommandStatus::Settled);
        assert_eq!(meta.request_id, format!("hook-test-request-{label}"));
        assert_eq!(meta.operation_id, format!("hook-test-operation-{label}"));
        assert_eq!(meta.authority_scope, expected_scope.workspace_id);
        assert_eq!(
            meta.workspace_generation,
            expected_scope.workspace_generation
        );
        assert_eq!(meta.sender_id, expected_scope.sender_id);
        assert_eq!(meta.sender_incarnation, expected_scope.sender_incarnation);
        assert!(meta.error.is_none());
        assert_eq!(event, "PreToolUse");
        assert_eq!(matcher, expected_matcher);
        assert_eq!(matches.omitted, 0);
        Ok(matches.items)
    }

    #[tokio::test]
    async fn scoped_hook_test_projects_matches_and_no_match_from_requested_workspace()
    -> Result<(), String> {
        use crate::extension_commands::ExtensionCommandDispatcher;
        let fixture = fanout_fixture(2).await?;
        let (scope_a, _runtime_a) =
            hook_test_target(&fixture, 0, "scoped-test-a", "read_file").await?;
        let (scope_b, _runtime_b) =
            hook_test_target(&fixture, 1, "scoped-test-b", "read_file|write_file").await?;
        let current = fixture
            .state
            .workspace_access().current_product_data()
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(current.workspace_id(), scope_b.workspace_id);
        drop(current);
        let dispatcher = ExtensionCommandDispatcher::new(fixture.state.clone());

        // 焦点在B；同名工具只准读取请求A的registry，不能改读当前焦点。
        let matched = dispatcher
            .dispatch_for_scope(
                scope_a.clone(),
                hook_test_request(&scope_a, "match-a", "read_file"),
                "hook-test-a".to_string(),
            )
            .await;
        let matches = checked_hook_test_matches(matched, &scope_a, "match-a", "read_file")?;
        assert_eq!(matches.len(), 1);
        let found = matches
            .first()
            .ok_or_else(|| "requested Hook match was absent".to_string())?;
        assert_eq!(found.source, "skill:scoped-test-a");
        assert_eq!(found.matcher, "read_file");
        assert_eq!(found.action, "prompt");

        // B有write_file匹配，A没有；空结果仍须来自A，不能fallback到B。
        let unmatched = dispatcher
            .dispatch_for_scope(
                scope_a.clone(),
                hook_test_request(&scope_a, "no-match-a", "write_file"),
                "hook-test-a".to_string(),
            )
            .await;
        assert!(
            checked_hook_test_matches(unmatched, &scope_a, "no-match-a", "write_file")?.is_empty()
        );
        let decoy_positive = dispatcher
            .dispatch_for_scope(
                scope_b.clone(),
                hook_test_request(&scope_b, "match-b", "write_file"),
                "hook-test-b".to_string(),
            )
            .await;
        let matches = checked_hook_test_matches(decoy_positive, &scope_b, "match-b", "write_file")?;
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches.first().map(|item| item.source.as_str()),
            Some("skill:scoped-test-b")
        );
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_hook_test_rejects_foreign_generation_and_unknown_workspace()
    -> Result<(), String> {
        use crate::extension_commands::{
            ExtensionCommandDispatcher, ExtensionCommandReceipt, ExtensionCommandStatus,
        };
        let fixture = fanout_fixture(2).await?;
        let (scope_a, _runtime_a) =
            hook_test_target(&fixture, 0, "scoped-test-a", "read_file").await?;
        let (scope_b, _runtime_b) =
            hook_test_target(&fixture, 1, "scoped-test-b", "read_file").await?;
        let dispatcher = ExtensionCommandDispatcher::new(fixture.state.clone());
        let mut foreign_generation = scope_a.clone();
        foreign_generation.workspace_generation = scope_b.workspace_generation.clone();
        let mut unknown_workspace = scope_a.clone();
        unknown_workspace.workspace_id = "hook-test-unregistered-workspace".to_string();
        for (label, scope) in [
            ("foreign-generation", foreign_generation),
            ("unknown-workspace", unknown_workspace),
        ] {
            let receipt = dispatcher
                .dispatch_for_scope(
                    scope.clone(),
                    hook_test_request(&scope, label, "read_file"),
                    "hook-test-rejected".to_string(),
                )
                .await;
            let ExtensionCommandReceipt::Hooks {
                meta,
                receipt: None,
            } = receipt
            else {
                return Err(format!(
                    "invalid scope did not return a failed Hook receipt: {receipt:?}"
                ));
            };
            assert_eq!(meta.status, ExtensionCommandStatus::Failed);
            assert_eq!(meta.request_id, format!("hook-test-request-{label}"));
            assert_eq!(meta.operation_id, format!("hook-test-operation-{label}"));
            assert_eq!(meta.authority_scope, scope.workspace_id);
            assert_eq!(meta.workspace_generation, scope.workspace_generation);
            assert!(meta.error.as_deref().is_some_and(|error| !error.is_empty()));
        }
        // 两个合法owner仍可读；错误scope不能被“没有配置任何hook”掩盖。
        for (label, scope, source) in [
            ("valid-a-after-reject", scope_a, "skill:scoped-test-a"),
            ("valid-b-after-reject", scope_b, "skill:scoped-test-b"),
        ] {
            let receipt = dispatcher
                .dispatch_for_scope(
                    scope.clone(),
                    hook_test_request(&scope, label, "read_file"),
                    "hook-test-positive".to_string(),
                )
                .await;
            let matches = checked_hook_test_matches(receipt, &scope, label, "read_file")?;
            assert_eq!(matches.len(), 1);
            assert_eq!(
                matches.first().map(|item| item.source.as_str()),
                Some(source)
            );
        }
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_hook_test_keeps_captured_runtime_after_focus_switch() -> Result<(), String> {
        use crate::extension_commands::ExtensionCommandDispatcher;
        let fixture = fanout_fixture(2).await?;
        let (scope_a, _runtime_a) =
            hook_test_target(&fixture, 0, "scoped-test-a", "read_file").await?;
        let (scope_b, runtime_b) =
            hook_test_target(&fixture, 1, "scoped-test-b", "read_file").await?;
        let next = fixture
            .workspaces
            .first()
            .cloned()
            .ok_or_else(|| "switch fixture was absent".to_string())?;
        fixture
            .state
            .workspace_service().switch_workspace(next)
            .await
            .map_err(|error| error.to_string())?;
        let current = fixture
            .state
            .workspace_access().current_product_data()
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(current.workspace_id(), scope_a.workspace_id);
        drop(current);

        // 使用同一dispatcher的captured入口；scope和runtime均在切换前捕获。
        let receipt = ExtensionCommandDispatcher::new(fixture.state.clone())
            .dispatch(
                hook_test_request(&scope_b, "captured-b", "read_file"),
                Some(runtime_b),
                "hook-test-captured".to_string(),
            )
            .await;
        let matches = checked_hook_test_matches(receipt, &scope_b, "captured-b", "read_file")?;
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches.first().map(|item| item.source.as_str()),
            Some("skill:scoped-test-b")
        );
        fixture.finish().await?;
        Ok(())
    }

    #[test]
    fn user_skill_source_is_exact_and_stable() {
        assert_eq!(
            user_skill_source("paper-reader"),
            "eko:user-skill:paper-reader"
        );
    }

    #[tokio::test]
    async fn curated_skill_artifact_and_lifecycle_commit_are_idempotent() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let echo_agent_dir = temp.path().join(".echo");
        let draft_path = echo_agent_dir.join("skills/_drafts/curated-fixture/SKILL.md");
        let draft_parent = draft_path
            .parent()
            .ok_or_else(|| "draft fixture has no parent".to_string())?;
        std::fs::create_dir_all(draft_parent).map_err(|error| error.to_string())?;
        std::fs::write(
            &draft_path,
            "---\nname: curated-fixture\ndescription: fixture\n---\nbody",
        )
        .map_err(|error| error.to_string())?;
        seed_curated_draft(&echo_agent_dir, "curated-fixture", &draft_path).await?;
        let curator = crate::evolution::workspace_curator(&echo_agent_dir);

        let committed =
            promote_curated_skill_artifact(echo_agent_dir.clone(), "curated-fixture").await?;
        assert!(!committed.idempotent);
        assert!(committed.active_path.is_file());
        let active = curator
            .load_state()
            .map_err(|error| error.to_string())?
            .skills
            .get("curated-fixture")
            .map(|metadata| metadata.lifecycle);
        assert_eq!(active, Some(echo_agent::evolution::SkillLifecycle::Active));

        let repeated = promote_curated_skill_artifact(echo_agent_dir, "curated-fixture").await?;
        assert!(repeated.idempotent);
        assert_eq!(repeated.active_path, committed.active_path);
        Ok(())
    }

    #[tokio::test]
    async fn caller_drop_does_not_cancel_curated_skill_promotion() -> Result<(), String> {
        let fixture = fanout_fixture(0).await?;
        let echo_agent_dir = fixture.temp.path().join("curated-workspace/.echo");
        let draft_path = echo_agent_dir.join("skills/_drafts/curated-drop/SKILL.md");
        let draft_parent = draft_path
            .parent()
            .ok_or_else(|| "draft fixture has no parent".to_string())?;
        std::fs::create_dir_all(draft_parent).map_err(|error| error.to_string())?;
        std::fs::write(
            &draft_path,
            "---\nname: curated-drop\ndescription: fixture\n---\nbody",
        )
        .map_err(|error| error.to_string())?;
        seed_curated_draft(&echo_agent_dir, "curated-drop", &draft_path).await?;
        let curator = crate::evolution::workspace_curator(&echo_agent_dir);
        let database = crate::state::sqlite::open_global_database_in(&echo_agent_dir)
            .map_err(|e| e.to_string())?;
        let scope = crate::state::business_schema::business_scope_id(&database);
        let store = Arc::new(
            echo_agent::memory::SqliteMemoryKv::new(database.clone(), scope.clone())
                .map_err(|e| e.to_string())?,
        ) as Arc<dyn echo_agent::memory::Store>;
        let evolution = Arc::new(
            crate::evolution::sqlite_ops::EvolutionStore::new(database, scope)
                .map_err(|e| e.to_string())?,
        );
        let integration = crate::evolution::ReviewIntegration::new(
            echo_agent::evolution::ReviewConfig::default(),
            echo_agent_dir,
            store,
        )
        .with_evolution_store(evolution);
        let generation = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        fixture.state.session.product_data_io.install_test_barrier(
            "promote curated skill artifact",
            entered_tx,
            release_rx,
        );
        let state = Arc::clone(&fixture.state);
        let service = Arc::clone(&state.extension_control);
        let caller = tokio::spawn(async move {
            service
                .publish_curated_skill(&state, None, generation, "curated-drop")
                .await
        });
        entered_rx
            .await
            .map_err(|_| "curated promotion never reached durable I/O".to_string())?;
        caller.abort();
        release_tx
            .send(())
            .map_err(|_| "curated promotion barrier owner was dropped".to_string())?;
        fixture.state.task_runtime_service().shutdown_command_cells().await?;
        fixture
            .state
            .extension_control
            .begin_shutdown(&fixture.state)?;
        fixture
            .state
            .extension_control
            .join_shutdown(&fixture.state)
            .await?;

        let active = curator
            .load_state()
            .map_err(|error| error.to_string())?
            .skills
            .get("curated-drop")
            .map(|metadata| metadata.lifecycle);
        assert_eq!(active, Some(echo_agent::evolution::SkillLifecycle::Active));
        let primary = fixture.state.connection.primary_agent();
        assert!(
            skill_source_present(&primary, "curated-drop", "eko:curated-skill:curated-drop").await
        );
        fixture.finish().await?;
        Ok(())
    }

    #[test]
    fn mcp_transport_preserves_protocol_shape() {
        let stdio = echo_agent::mcp::McpServerEntry {
            command: Some("npx".to_string()),
            ..Default::default()
        };
        assert_eq!(mcp_transport(&stdio), "stdio");
    }

    #[test]
    fn mcp_snapshot_preserves_gui_contract_fields() -> Result<(), String> {
        let snapshot = ExtensionMcpServer {
            name: "local".to_string(),
            status: "connected".to_string(),
            transport: "stdio".to_string(),
            tool_count: 1,
            tools: vec![ExtensionMcpTool {
                name: "read".to_string(),
                description: "Read a value".to_string(),
            }],
            connected_at: None,
            error: None,
            enabled: true,
        };
        let value = serde_json::to_value(snapshot).map_err(|error| error.to_string())?;
        assert_eq!(
            value.get("enabled").and_then(|value| value.as_bool()),
            Some(true)
        );
        assert_eq!(
            value
                .get("tools")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(1)
        );
        assert!(
            value
                .get("connected_at")
                .is_some_and(serde_json::Value::is_null)
        );
        Ok(())
    }

    #[tokio::test]
    async fn mcp_health_projection_rejects_same_id_workspace_aba() -> Result<(), String> {
        let fixture = fanout_fixture(1).await?;
        let workspace = fixture
            .workspaces
            .first()
            .cloned()
            .ok_or_else(|| "workspace fixture missing".to_string())?;
        let service = Arc::clone(&fixture.state.extension_control);
        service
            .upsert_mcp_server(
                &fixture.state,
                "aba-mcp".to_string(),
                echo_agent::mcp::McpServerEntry {
                    command: Some("unused-disabled-mcp".to_string()),
                    disabled: true,
                    ..Default::default()
                },
            )
            .await
            .map_err(|error| error.to_string())?;

        let old_runtime = fixture
            .state
            .workspace_access().current_control_runtime()
            .await
            .map_err(|error| error.to_string())?;
        let old_scope = mcp_health_scope_key(&old_runtime).map_err(|error| error.to_string())?;
        let retired_agent = Arc::downgrade(old_runtime.primary_agent().inner());
        let retired_pool = old_runtime.pool().map(|pool| Arc::downgrade(&pool));
        let old_review = old_runtime
            .review_integration()
            .ok_or_else(|| "old workspace ReviewIntegration is missing".to_string())?;
        let retired_review = Arc::downgrade(&old_review);
        let old_host = fixture
            .state
            .workspace
            .runtimes
            .get_or_open(workspace.clone())
            .await
            .map_err(|error| error.to_string())?;
        let retired_host = Arc::downgrade(&old_host);
        drop(old_host);
        let old_lease = old_review
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let old_manager = old_lease
            .layer_manager()
            .map_err(|error| error.to_string())?;
        let retired_memory = Arc::downgrade(&old_manager);
        drop(old_manager);
        drop(old_lease);
        drop(old_review);
        drop(old_runtime);

        fixture
            .state
            .workspace_service().delete_workspace_owned(&workspace.id)
            .await
            .map_err(|error|format!("delete workspace before ABA: {error}; retired owner counts: host={}, pool={}, agent={}, review={}, memory={}",retired_host.strong_count(),retired_pool.as_ref().map_or(0,std::sync::Weak::strong_count),retired_agent.strong_count(),retired_review.strong_count(),retired_memory.strong_count()))?;
        if let Some(old_manager) = retired_memory.upgrade() {
            let projection = if let Some(review) = retired_review.upgrade() {
                Some(review.settle_hot_memory_projection().await)
            } else {
                None
            };
            return Err(format!(
                "retired workspace memory manager is still retained (strong_count={}, host={}, pool={}, agent={}, review={}, primary_bound={:?}, pool_bound={:?})",
                Arc::strong_count(&old_manager),
                retired_host
                    .upgrade()
                    .map(|host| Arc::strong_count(&host))
                    .unwrap_or(0),
                retired_pool
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .map(|pool| Arc::strong_count(&pool))
                    .unwrap_or(0),
                retired_agent
                    .upgrade()
                    .map(|agent| Arc::strong_count(&agent))
                    .unwrap_or(0),
                retired_review
                    .upgrade()
                    .map(|review| Arc::strong_count(&review))
                    .unwrap_or(0),
                projection.as_ref().map(|receipt| receipt.primary_bound),
                projection.as_ref().map(|receipt| receipt.pool_bound),
            ));
        }
        let recreated = fixture
            .state
            .workspace
            .registry
            .create_at(&workspace.name, workspace.kind, workspace.root)
            .map_err(|error| error.to_string())?;
        fixture
            .state
            .workspace_service().switch_workspace(recreated)
            .await
            .map_err(|error| format!("switch to recreated workspace: {error}"))?;
        let new_runtime = fixture
            .state
            .workspace_access().current_control_runtime()
            .await
            .map_err(|error| error.to_string())?;
        let new_scope = mcp_health_scope_key(&new_runtime).map_err(|error| error.to_string())?;
        assert_ne!(old_scope, new_scope);

        fixture.state.plugins.mcp_health.write().await.insert(
            old_scope,
            HashMap::from([(
                "aba-mcp".to_string(),
                McpHealthStatus {
                    name: "aba-mcp".to_string(),
                    healthy: false,
                    last_check: Some(chrono::Utc::now()),
                    error: Some("stale-generation-health".to_string()),
                },
            )]),
        );
        let stale_projection = service
            .list_mcp_servers_scoped(&fixture.state, Some(&new_runtime))
            .await
            .map_err(|error| error.to_string())?;
        let stale_server = stale_projection
            .iter()
            .find(|server| server.name == "aba-mcp")
            .ok_or_else(|| "MCP projection missing after workspace recreation".to_string())?;
        assert_eq!(stale_server.error, None);

        fixture.state.plugins.mcp_health.write().await.insert(
            new_scope,
            HashMap::from([(
                "aba-mcp".to_string(),
                McpHealthStatus {
                    name: "aba-mcp".to_string(),
                    healthy: false,
                    last_check: Some(chrono::Utc::now()),
                    error: Some("new-generation-health".to_string()),
                },
            )]),
        );
        let current_projection = service
            .list_mcp_servers_scoped(&fixture.state, Some(&new_runtime))
            .await
            .map_err(|error| error.to_string())?;
        let current_server = current_projection
            .iter()
            .find(|server| server.name == "aba-mcp")
            .ok_or_else(|| "current MCP projection missing".to_string())?;
        assert_eq!(
            current_server.error.as_deref(),
            Some("new-generation-health")
        );
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn exact_skill_load_discards_disabled_siblings() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        for name in ["enabled", "disabled"] {
            let root = temp.path().join(name);
            std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
            std::fs::write(
                root.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {name} fixture\n---\n{name}"),
            )
            .map_err(|error| error.to_string())?;
        }
        let agent = crate::agent_handle::AgentHandle::new(
            ReactAgentBuilder::new()
                .llm_client(Arc::new(MockLlmClient::new()))
                .system_prompt("extension control test")
                .build()
                .map_err(|error| error.to_string())?,
        );
        let loaded = load_exact_user_skill(
            &agent,
            "enabled",
            temp.path().to_path_buf(),
            user_skill_source("enabled"),
        )
        .await
        .map_err(|error| error.to_string())?;
        assert_eq!(loaded, vec!["enabled".to_string()]);
        let (enabled, disabled) = agent
            .read(|agent| (agent.has_skill("enabled"), agent.has_skill("disabled")))
            .await;
        assert!(enabled);
        assert!(!disabled);
        Ok(())
    }

    #[tokio::test]
    async fn global_policy_reaches_three_loaded_workspaces_and_future_forks() -> Result<(), String>
    {
        let fixture = fanout_fixture(3).await?;
        let before = fixture
            .state
            .extensions().extension_runtime_targets()
            .await
            .map_err(|error| error.to_string())?;
        let mut existing_agents = Vec::new();
        for target in before.iter() {
            let lease = target
                .pool()
                .acquire(&format!("existing-{}", target.scope()))
                .await
                .map_err(|error| error.to_string())?;
            existing_agents.push((target.scope().to_string(), lease.agent()));
            drop(lease);
        }
        drop(before);
        fixture
            .state
            .extension_control
            .enable_skill(&fixture.state, "fanout-skill")
            .await
            .map_err(|error| error.to_string())?;
        let targets = fixture
            .state
            .extensions().extension_runtime_targets()
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(targets.iter().count(), 4);
        for target in targets.iter() {
            assert!(
                skill_source_present(
                    &target.primary_agent(),
                    "fanout-skill",
                    &user_skill_source("fanout-skill"),
                )
                .await,
                "target {} missed global skill policy",
                target.scope()
            );
        }
        for (scope, agent) in existing_agents {
            assert!(
                agent.read(|agent| agent.has_skill("fanout-skill")).await,
                "existing pooled Agent in {scope} missed the generation"
            );
        }
        drop(targets);
        let future = fixture
            .seed_pool
            .acquire("future-global-consumer")
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            future
                .agent()
                .read(|agent| agent.has_skill("fanout-skill"))
                .await
        );
        drop(future);

        let future_workspace = fixture
            .state
            .workspace
            .registry
            .create_at(
                "future-workspace",
                crate::workspace::WorkspaceKind::General,
                fixture.temp.path().join("future-workspace"),
            )
            .map_err(|error| error.to_string())?;
        fixture
            .state
            .workspace_service().switch_workspace(future_workspace)
            .await
            .map_err(|error| error.to_string())?;
        let future_control = fixture
            .state
            .extensions().current_extension_control()
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            future_control
                .runtime()
                .primary_agent()
                .read(|agent| agent.has_skill("fanout-skill"))
                .await
        );
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn malformed_policy_does_not_block_the_next_skill_mutation() -> Result<(), String> {
        let fixture = fanout_fixture(0).await?;
        let config_path = fixture.temp.path().join("enabled-skills.json");
        std::fs::write(&config_path, "{ malformed").map_err(|error| error.to_string())?;

        let receipt = fixture
            .state
            .extension_control
            .enable_skill(&fixture.state, "fanout-skill")
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(receipt.status, SkillSettlementStatus::Settled);
        let config = EnabledSkillsConfig::load(&config_path).map_err(|error| error.to_string())?;
        assert!(config.is_enabled("fanout-skill"));
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn refresh_is_not_idempotent_when_runtime_entries_are_reloaded() -> Result<(), String> {
        let fixture = fanout_fixture(0).await?;
        fixture
            .state
            .extension_control
            .enable_skill(&fixture.state, "fanout-skill")
            .await
            .map_err(|error| error.to_string())?;
        let receipt = fixture
            .state
            .extension_control
            .refresh_enabled_skills(&fixture.state)
            .await
            .map_err(|error| error.to_string())?;
        assert!(!receipt.idempotent);
        assert!(receipt.target_receipts.iter().any(|target| {
            target
                .changed_entries
                .iter()
                .any(|name| name == "fanout-skill")
        }));
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn list_projection_reads_loaded_state_from_agent_descriptors() -> Result<(), String> {
        let fixture = fanout_fixture(0).await?;
        fixture
            .state
            .extension_control
            .enable_skill(&fixture.state, "fanout-skill")
            .await
            .map_err(|error| error.to_string())?;
        let entries = fixture
            .state
            .extension_control
            .list_skills(&fixture.state)
            .await
            .map_err(|error| error.to_string())?;
        let projected = entries
            .iter()
            .find(|entry| entry.catalog.name == "fanout-skill")
            .ok_or_else(|| "fanout-skill was absent from Extension projection".to_string())?;
        assert!(projected.loaded);
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn skill_activation_targets_only_the_requested_conversation_agent() -> Result<(), String>
    {
        use crate::extension_commands::{
            ExtensionCommand, ExtensionCommandDispatcher, ExtensionCommandIdentity,
            ExtensionCommandReceipt, ExtensionCommandRequest, ExtensionCommandStatus,
            ExtensionRequestScope, SkillCommand,
        };

        let fixture = fanout_fixture(0).await?;
        fixture
            .state
            .extension_control
            .enable_skill(&fixture.state, "fanout-skill")
            .await
            .map_err(|error| error.to_string())?;
        let first = fixture
            .seed_pool
            .acquire("conversation-first")
            .await
            .map_err(|error| error.to_string())?;
        let first_agent = first.agent();
        drop(first);
        let second = fixture
            .seed_pool
            .acquire("conversation-second")
            .await
            .map_err(|error| error.to_string())?;
        let second_agent = second.agent();
        drop(second);

        let product_data = fixture
            .state
            .workspace_access().current_product_data()
            .await
            .map_err(|error| error.to_string())?;
        let scope = ExtensionRequestScope::new(
            product_data.workspace_id(),
            product_data.generation(),
            None,
            None,
        )
        .map_err(|error| error.to_string())?;
        let identity = ExtensionCommandIdentity::new("request-activate", "operation-activate")
            .map_err(|error| error.to_string())?;
        let receipt = ExtensionCommandDispatcher::new(fixture.state.clone())
            .dispatch_for_scope(
                scope.clone(),
                ExtensionCommandRequest {
                    request_id: identity.request_id,
                    operation_id: identity.operation_id,
                    scope: Some(scope),
                    command: ExtensionCommand::Skills(SkillCommand::Activate {
                        name: "fanout-skill".to_string(),
                    }),
                },
                "conversation-first".to_string(),
            )
            .await;
        match receipt {
            ExtensionCommandReceipt::Skills { meta, .. }
                if meta.status == ExtensionCommandStatus::Settled => {}
            other => return Err(format!("unexpected activation receipt: {other:?}")),
        }

        assert!(skill_projection_present(&first_agent, "fanout-skill").await);
        assert!(!skill_projection_present(&second_agent, "fanout-skill").await);
        assert!(
            !skill_projection_present(&fixture.state.connection.primary_agent(), "fanout-skill")
                .await
        );
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn plugin_package_install_enables_every_skill_atomically() -> Result<(), String> {
        let fixture = fanout_fixture(0).await?;
        let plugin = fixture.temp.path().join("plugin-package");
        std::fs::create_dir_all(&plugin).map_err(|error| error.to_string())?;
        std::fs::write(
            plugin.join("plugin.json"),
            format!(
                r#"{{"$schema":"{}","name":"fixture-plugin"}}"#,
                echo_agent::plugin::AGENT_PLUGIN_SCHEMA_V1
            ),
        )
        .map_err(|error| error.to_string())?;
        for name in ["alpha", "beta"] {
            let skill = plugin.join("skills").join(name);
            std::fs::create_dir_all(&skill).map_err(|error| error.to_string())?;
            std::fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {name} fixture\n---\n{name}"),
            )
            .map_err(|error| error.to_string())?;
        }

        let source = plugin
            .to_str()
            .ok_or_else(|| "plugin fixture path is not UTF-8".to_string())?;
        let receipt = fixture
            .state
            .extension_control
            .install_skill(&fixture.state, source)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            receipt.installed_names,
            vec!["alpha".to_string(), "beta".to_string()]
        );
        assert!(!receipt.settlement.idempotent);
        let config = EnabledSkillsConfig::load(&fixture.temp.path().join("enabled-skills.json"))
            .map_err(|error| error.to_string())?;
        assert!(config.is_enabled("alpha"));
        assert!(config.is_enabled("beta"));
        assert!(
            fixture
                .state
                .connection
                .primary_agent()
                .read(|agent| agent.has_skill("alpha") && agent.has_skill("beta"))
                .await
        );
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn mutation_permit_serializes_two_surface_commands() -> Result<(), String> {
        let service = Arc::new(ExtensionControlService::default());
        let first = service.mutation.lock().await;
        let contender = Arc::clone(&service);
        let second = tokio::spawn(async move {
            let _permit = contender.mutation.lock().await;
        });
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        drop(first);
        second.await.map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn caller_drop_does_not_cancel_plugin_authority_or_follower_reload() -> Result<(), String>
    {
        let fixture = fanout_fixture(1).await?;
        let service = Arc::clone(&fixture.state.extension_control);
        let control = fixture
            .state
            .extensions().current_extension_control()
            .await
            .map_err(|error| error.to_string())?;
        let authority = control.plugin_runtime();
        let targets = fixture
            .state
            .extensions().extension_runtime_targets()
            .await
            .map_err(|error| error.to_string())?;
        let follower = targets
            .iter()
            .map(|target| target.plugin_runtime())
            .find(|runtime| !Arc::ptr_eq(runtime, &authority))
            .ok_or_else(|| "plugin follower fixture missing".to_string())?;
        let authority_before = authority.generation_for_test().await;
        let follower_before = follower.generation_for_test().await;
        drop(targets);
        drop(control);

        let permit = service.mutation.lock().await;
        let caller_state = Arc::clone(&fixture.state);
        let caller_service = Arc::clone(&service);
        let caller =
            tokio::spawn(async move { caller_service.reload_plugins(&caller_state).await });
        let shutdown = begin_shutdown_after_extension_admission(&fixture.state).await?;
        caller.abort();
        drop(permit);
        shutdown
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("plugin settlement failed during shutdown: {error}"))?;

        assert!(authority.generation_for_test().await > authority_before);
        assert!(follower.generation_for_test().await > follower_before);
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn caller_drop_does_not_cancel_mcp_commit_and_reconcile_handoff() -> Result<(), String> {
        let fixture = fanout_fixture(1).await?;
        let service = Arc::clone(&fixture.state.extension_control);
        let permit = service.mutation.lock().await;
        let caller_state = Arc::clone(&fixture.state);
        let caller_service = Arc::clone(&service);
        let caller = tokio::spawn(async move {
            caller_service
                .upsert_mcp_server(
                    &caller_state,
                    "caller-drop-mcp".to_string(),
                    echo_agent::mcp::McpServerEntry {
                        command: Some("unused-disabled-mcp".to_string()),
                        disabled: true,
                        ..Default::default()
                    },
                )
                .await
        });
        let shutdown = begin_shutdown_after_extension_admission(&fixture.state).await?;
        caller.abort();
        drop(permit);
        shutdown
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("MCP settlement failed during shutdown: {error}"))?;

        let snapshot = fixture.state.plugins.mcp_config.snapshot().await;
        assert!(
            snapshot
                .mcp_servers
                .get("caller-drop-mcp")
                .is_some_and(|entry| entry.disabled)
        );
        let targets = fixture
            .state
            .extensions().extension_runtime_targets()
            .await
            .map_err(|error| error.to_string())?;
        for target in targets.iter() {
            let pool_snapshot = target
                .pool()
                .mcp_config_snapshot_for_test()
                .await
                .ok_or_else(|| format!("{} pool MCP snapshot missing", target.scope()))?;
            assert!(pool_snapshot.mcp_servers.contains_key("caller-drop-mcp"));
        }
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn caller_drop_does_not_cancel_hook_reload() -> Result<(), String> {
        let fixture = fanout_fixture(1).await?;
        let control = fixture
            .state
            .extensions().current_extension_control()
            .await
            .map_err(|error| error.to_string())?;
        let hook_dir = control.project_root().join(".echo");
        std::fs::create_dir_all(&hook_dir).map_err(|error| error.to_string())?;
        std::fs::write(
            hook_dir.join("hooks.yaml"),
            "SessionStart:\n  - matcher: \"caller-drop-hook\"\n    hooks:\n      - type: prompt\n        prompt: \"settled\"\n",
        )
        .map_err(|error| error.to_string())?;
        let agent = control.runtime().primary_agent();
        drop(control);

        let service = Arc::clone(&fixture.state.extension_control);
        let permit = service.mutation.lock().await;
        let caller_state = Arc::clone(&fixture.state);
        let caller_service = Arc::clone(&service);
        let caller = tokio::spawn(async move { caller_service.reload_hooks(&caller_state).await });
        let shutdown = begin_shutdown_after_extension_admission(&fixture.state).await?;
        caller.abort();
        drop(permit);
        shutdown
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("Hook settlement failed during shutdown: {error}"))?;

        let sources = agent
            .read_async(|agent| {
                Box::pin(async move { agent.hook_registry().read().await.list_sources() })
            })
            .await;
        assert!(
            sources
                .iter()
                .any(|(source, rules)| source == "user_config" && *rules > 0)
        );
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn plugin_reload_and_skill_enable_share_one_admission() -> Result<(), String> {
        let fixture = fanout_fixture(1).await?;
        let service = Arc::clone(&fixture.state.extension_control);
        let permit = service.mutation.lock().await;
        let reload_state = Arc::clone(&fixture.state);
        let reload_service = Arc::clone(&service);
        let reload =
            tokio::spawn(async move { reload_service.reload_plugins(&reload_state).await });
        let enable_state = Arc::clone(&fixture.state);
        let enable_service = Arc::clone(&service);
        let enable = tokio::spawn(async move {
            enable_service
                .enable_skill(&enable_state, "fanout-skill")
                .await
        });
        tokio::task::yield_now().await;
        assert!(!reload.is_finished());
        assert!(!enable.is_finished());
        drop(permit);
        reload
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        enable
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let targets = fixture
            .state
            .extensions().extension_runtime_targets()
            .await
            .map_err(|error| error.to_string())?;
        for target in targets.iter() {
            assert!(
                skill_source_present(
                    &target.primary_agent(),
                    "fanout-skill",
                    &user_skill_source("fanout-skill"),
                )
                .await
            );
        }
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn plugin_rebind_and_gui_cli_mutations_share_one_admission() -> Result<(), String> {
        let fixture = fanout_fixture(1).await?;
        let service = Arc::clone(&fixture.state.extension_control);
        let target = fixture
            .state
            .extensions().current_extension_control()
            .await
            .map_err(|error| error.to_string())?;
        let runtime = target.plugin_runtime();
        let root = target.project_root().to_path_buf();
        drop(target);
        let permit = service.mutation.lock().await;
        let watcher_service = Arc::clone(&service);
        let watcher =
            tokio::spawn(async move { watcher_service.rebind_plugin_runtime(runtime, root).await });
        let gui_state = Arc::clone(&fixture.state);
        let gui_service = Arc::clone(&service);
        let gui = tokio::spawn(async move { gui_service.reload_plugins(&gui_state).await });
        let cli_state = Arc::clone(&fixture.state);
        let cli_service = Arc::clone(&service);
        let cli =
            tokio::spawn(async move { cli_service.enable_skill(&cli_state, "fanout-skill").await });
        tokio::task::yield_now().await;
        assert!(!watcher.is_finished());
        assert!(!gui.is_finished());
        assert!(!cli.is_finished());
        drop(permit);
        watcher
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        gui.await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        cli.await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn plugin_snapshot_keeps_exact_focus_through_concurrent_switch() -> Result<(), String> {
        let fixture = fanout_fixture(2).await?;
        let expected = fixture
            .workspaces
            .get(1)
            .ok_or_else(|| "focused workspace fixture missing".to_string())?
            .id
            .to_string();
        let next = fixture
            .workspaces
            .first()
            .cloned()
            .ok_or_else(|| "switch target fixture missing".to_string())?;
        let (entered, release) = fixture
            .state
            .workspace.park_next_workspace_control_acquire_for_test()?;
        let read_state = Arc::clone(&fixture.state);
        let read = tokio::spawn(async move {
            read_state
                .extension_control
                .plugin_catalog(&read_state)
                .await
        });
        entered
            .await
            .map_err(|_| "plugin read did not enter control acquisition".to_string())?;
        let switch_state = Arc::clone(&fixture.state);
        let switch = tokio::spawn(async move { switch_state.workspace_service().switch_workspace(next).await });
        release
            .send(())
            .map_err(|_| "plugin read control release was dropped".to_string())?;
        let snapshot = read
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(snapshot.authority_scope, expected);
        switch
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn plugin_snapshot_settles_before_concurrent_host_eviction() -> Result<(), String> {
        let fixture = fanout_fixture(1).await?;
        let workspace_id = fixture
            .workspaces
            .first()
            .ok_or_else(|| "workspace fixture missing".to_string())?
            .id
            .clone();
        let expected = workspace_id.to_string();
        let (entered, release) = fixture
            .state
            .workspace.park_next_workspace_control_acquire_for_test()?;
        let read_state = Arc::clone(&fixture.state);
        let read = tokio::spawn(async move {
            read_state
                .extension_control
                .plugin_catalog(&read_state)
                .await
        });
        entered
            .await
            .map_err(|_| "plugin read did not enter control acquisition".to_string())?;
        let evict_state = Arc::clone(&fixture.state);
        let evict = tokio::spawn(async move {
            evict_state
                .workspace.evict_workspace_runtime_if_idle_for_test(&workspace_id)
                .await
        });
        tokio::task::yield_now().await;
        assert!(!evict.is_finished());
        release
            .send(())
            .map_err(|_| "plugin read control release was dropped".to_string())?;
        let snapshot = read
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert_eq!(snapshot.authority_scope, expected);
        let _eviction = evict.await.map_err(|error| error.to_string())?;
        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn plugin_install_receipt_carries_authority_and_entry_snapshot() -> Result<(), String> {
        let fixture = fanout_fixture(1).await?;
        let source = fixture.temp.path().join("receipt-plugin-source");
        crate::plugin_runtime::PluginRuntimeService::scaffold(&source, "receipt-plugin")
            .map_err(|error| error.to_string())?;
        let expected = fixture
            .workspaces
            .first()
            .ok_or_else(|| "workspace fixture missing".to_string())?
            .id
            .to_string();
        let receipt = fixture
            .state
            .extension_control
            .install_plugin(
                &fixture.state,
                &echo_agent::plugin::InstallSource::Local(source),
                echo_agent::plugin::PluginScope::Project,
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(receipt.authority_scope, expected);
        assert_eq!(receipt.plugin_id.as_deref(), Some("receipt-plugin"));
        assert_eq!(
            receipt
                .entry
                .as_ref()
                .map(|entry| entry.manifest.name.as_str()),
            Some("receipt-plugin")
        );
        assert_eq!(receipt.target_receipts.len(), 2);
        assert_eq!(
            receipt.status,
            PluginSettlementStatus::Settled,
            "plugin install settlement degraded: {:?}",
            receipt.target_receipts
        );
        for target in &receipt.target_receipts {
            assert!(!target.workspace_generation.is_empty());
            assert!(!target.previous_prepared_generation.is_empty());
            assert!(
                target
                    .candidate_prepared_generation
                    .as_deref()
                    .is_some_and(|generation| !generation.is_empty())
            );
            assert_eq!(target.status, PluginTargetSettlementStatus::Settled);
            assert!(target.diagnostics.is_empty());
        }
        fixture.finish().await?;
        Ok(())
    }
}
