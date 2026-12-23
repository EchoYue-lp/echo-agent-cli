//! Actual ShellTool/cell service with the production captured tool callbacks.
use super::agent_invocation_store::{
    AgentInvocationInput, AgentInvocationOutcome, AgentInvocationResultInput,
    AgentInvocationStatus, AgentSessionInput,
};
use super::{ordinary_tool_test_support::CapturedToolCall, *};
use crate::tool_execution::{ToolExecutionOwner, ToolExecutionRepository, ToolExecutionStatus};
use crate::tool_execution_projection::ToolExecutionProjector;
use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity, ToolInvocation};
use echo_agent::tools::cell::CommandCellRegistry;
use echo_agent::tools::shell::ShellTool;
use echo_agent::tools::{ExternalRunContext, Tool, ToolParameters, ToolResult};
use serde_json::json;
use std::{sync::Arc, time::Duration};

const RUN: &str = "ordinary-command-run";
const TURN: &str = "original-command-turn";
const EXECUTION: &str = "original-command-execution";
const CALL: &str = "original-command-call";
const CONVERSATION: &str = "command-conversation";
const MESSAGE: &str = "command-message";

struct Fixture {
    root: tempfile::TempDir,
    store: Arc<TaskRuntimeStore>,
    service: Arc<command_cells::CommandCellRuntimeService>,
    registry: Arc<dyn CommandCellRegistry>,
    sandbox: Arc<echo_agent::sandbox::LocalSandbox>,
    identity: EventIdentity,
    repository: Arc<ToolExecutionRepository>,
    projector: ToolExecutionProjector,
    _lifecycle: Arc<crate::runtime::ApplicationLifecycleRetention>,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace(
            path.join("tasks"),
            "global",
        )?);
        let lifecycle = store.test_resource_scope();
        let sandbox = Arc::new(echo_agent::sandbox::LocalSandbox::new(
            echo_agent::sandbox::LocalConfig {
                enable_os_sandbox: false,
                ..Default::default()
            },
        ));
        store.bind_project_environment(
            "global",
            crate::workspace::ProjectLocation::Local { path: path.clone() },
            1,
            Arc::new(echo_agent::tools::files::LocalFileSystem),
            sandbox.clone(),
        )?;
        store.create_run(
            RUN,
            "global",
            CONVERSATION,
            MESSAGE,
            DomainProfile::General,
            "execute original command",
            "command_fixture",
            AttendedMode::Attended,
        )?;
        store.configure_run_continuation(RUN, true, false, None, None)?;
        store.transition_run(RUN, TaskRunStatus::Running)?;
        anyhow::ensure!(matches!(
            store.claim_run_turn(RUN, TURN, RunTurnOrigin::User, TurnVisibility::Visible)?,
            store::RunTurnClaimOutcome::Started(_)
        ));
        let identity =
            EventIdentity::for_chat(Some(CONVERSATION.into()), TURN, MESSAGE, Some(RUN.into()))?
                .with_execution_id(EXECUTION)?;
        store.bind_native_primary_source(RUN, &identity)?;
        let database = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("original SQL owner missing"))?;
        let chat = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
            database.clone(),
        )?);
        let io = crate::product_data_io::ProductDataIoService::new();
        io.bind_lifecycle_retention(&lifecycle);
        let service = command_cells::CommandCellRuntimeService::new(sandbox.clone(), chat, io)
            .map_err(anyhow::Error::msg)?;
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::global(&path),
            Some(store.clone()),
        );
        let repository = Arc::new(ToolExecutionRepository::from_database(database)?);
        let projector = ToolExecutionProjector::new(repository.clone(), Some(store.clone()));
        Ok(Self {
            root,
            store,
            service,
            registry,
            sandbox,
            identity,
            repository,
            projector,
            _lifecycle: lifecycle,
        })
    }

    fn shell(&self) -> ShellTool {
        ShellTool::new_permissive()
            .with_sandbox(self.sandbox.clone())
            .with_cell_launcher(self.registry.clone())
    }

    fn capture(
        &self,
        identity: &EventIdentity,
        call: &str,
        parameters: &ToolParameters,
        child: Option<&ExternalRunContext>,
    ) -> anyhow::Result<CapturedToolCall> {
        let invocation = ToolInvocation {
            requested_name: "shell".into(),
            name: "shell".into(),
            requested_args: serde_json::to_value(parameters)?,
            args: serde_json::to_value(parameters)?,
            rewrites: Vec::new(),
        };
        let root = self.root.path().canonicalize()?;
        CapturedToolCall::capture(
            self.store.clone(),
            identity,
            &root,
            &root,
            call,
            invocation,
            child,
        )
    }

    fn saved(
        &self,
        identity: &EventIdentity,
        owner: &ToolExecutionOwner,
        call: &str,
        result: &ToolResult,
    ) -> anyhow::Result<crate::tool_execution::ToolExecutionDetailManifest> {
        let summary = self
            .repository
            .checked_summary_for("global", owner, call)?
            .ok_or_else(|| anyhow::anyhow!("production callback did not save actual ToolResult"))?;
        let updates = match owner {
            ToolExecutionOwner::Chat { .. } => self.projector.project_agent_envelope(
                "global",
                &EventEnvelope::new(
                    identity,
                    2,
                    None,
                    AgentEvent::ToolResult {
                        call_id: call.into(),
                        name: "shell".into(),
                        result: result.clone(),
                    },
                )?,
            )?,
            ToolExecutionOwner::Subagent { subagent_run_id } => {
                self.projector.project_subagent_completed(
                    "global",
                    subagent_run_id,
                    call,
                    "shell",
                    result,
                    "coder",
                )?
            }
        };
        anyhow::ensure!(
            updates
                .iter()
                .any(|update| update.summary.detail_ref == summary.detail_ref)
        );
        Ok(self
            .repository
            .detail_manifest("global", &summary.detail_ref)?)
    }

    async fn terminal(&self, cell: &str) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let delta = self.registry.wait(cell, 0, 1000).await?;
                if delta.snapshot.phase.is_terminal()
                    && self
                        .store
                        .list_background_cells(RUN)?
                        .iter()
                        .any(|value| value.cell_id == cell && value.finished_at.is_some())
                {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        Ok(())
    }
}

fn cell_id(result: &ToolResult) -> anyhow::Result<String> {
    Ok(result
        .data
        .as_ref()
        .and_then(|value| value.get("cell_id"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("actual accepted cell identity missing"))?
        .into())
}

#[tokio::test]
async fn real_background_queued_result_and_terminal_cell_keep_one_original_effect()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let parameters = ToolParameters::from([
        (
            "command".into(),
            json!(
                "printf x >> effect-once; while [ ! -f release-check ]; do sleep 0.01; done; printf checked"
            ),
        ),
        ("background".into(), json!(true)),
    ]);
    let captured = fixture.capture(&fixture.identity, CALL, &parameters, None)?;
    let result = captured
        .execute(&fixture.shell(), parameters.clone())
        .await?;
    assert!(result.success, "actual launch failed: {result:?}");
    let cell = cell_id(&result)?;
    let saved = fixture.saved(
        &fixture.identity,
        &ToolExecutionOwner::Chat {
            message_id: MESSAGE.into(),
        },
        CALL,
        &result,
    )?;
    assert_eq!(saved.status, ToolExecutionStatus::Succeeded);
    assert_eq!(
        serde_json::to_value(saved.result)?,
        serde_json::to_value(Some(&result))?
    );
    // A second physical admission cannot overwrite this call's terminal receipt.
    assert!(
        captured
            .scope
            .before_effect(
                &captured.context,
                captured
                    .context
                    .canonical_invocation
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("invocation missing"))?
            )
            .await
            .is_err()
    );
    // Registry retries reuse the same real process, rather than launching another.
    let duplicate = fixture
        .shell()
        .execute_with_context(parameters, &captured.context)
        .await?;
    assert_eq!(cell_id(&duplicate)?, cell);
    std::fs::write(fixture.root.path().join("release-check"), b"release")?;
    fixture.terminal(&cell).await?;
    let terminal = fixture.store.list_background_cells(RUN)?;
    assert_eq!(terminal.len(), 1);
    assert_eq!(terminal[0].phase, BackgroundCellPhase::Succeeded);
    assert_eq!(terminal[0].exit_code, Some(0));
    assert_eq!(
        std::fs::read(fixture.root.path().join("effect-once"))?,
        b"x"
    );
    assert!(
        fixture.store.direct_run_result(RUN)?.is_none(),
        "cell outcome is not a main Agent result"
    );
    fixture
        .service
        .shutdown()
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn real_background_nonzero_and_timeout_keep_original_failure_not_pass() -> anyhow::Result<()>
{
    for (command, timeout, cause) in [
        ("exit 7", 10, BackgroundCellTerminalCause::Exited),
        ("sleep 30", 1, BackgroundCellTerminalCause::TimedOut),
    ] {
        let fixture = Fixture::new()?;
        let parameters = ToolParameters::from([
            ("command".into(), json!(command)),
            ("background".into(), json!(true)),
            ("timeout".into(), json!(timeout)),
        ]);
        let captured = fixture.capture(&fixture.identity, CALL, &parameters, None)?;
        let result = captured
            .execute(&fixture.shell().with_timeout(timeout), parameters)
            .await?;
        let cell = cell_id(&result)?;
        assert!(
            result.success,
            "the actual receipt accepted a background launch"
        );
        let saved = fixture.saved(
            &fixture.identity,
            &ToolExecutionOwner::Chat {
                message_id: MESSAGE.into(),
            },
            CALL,
            &result,
        )?;
        assert_eq!(saved.status, ToolExecutionStatus::Succeeded);
        fixture.terminal(&cell).await?;
        let cells = fixture.store.list_background_cells(RUN)?;
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].phase, BackgroundCellPhase::Failed);
        assert_eq!(cells[0].terminal_cause, Some(cause));
        if timeout == 10 {
            assert_eq!(cells[0].exit_code, Some(7));
        }
        assert!(fixture.store.direct_run_result(RUN)?.is_none());
        fixture
            .service
            .shutdown()
            .await
            .map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

#[tokio::test]
async fn actual_child_background_requires_admitted_original_coordinates_before_effects()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let generation = fixture
        .store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("SQL owner missing"))?
        .product_data_generation()
        .to_owned();
    let calls = AgentInvocationStore::bind(fixture.store.clone(), RUN, &generation)?;
    calls.register_session(AgentSessionInput {
        session_id: "child-session".into(),
        agent_id: "child-agent".into(),
        agent_role: "coder".into(),
        conversation_id: "real-child-conversation".into(),
    })?;
    let input = AgentInvocationInput {
        execution_id: "real-child-execution".into(),
        session_id: "child-session".into(),
        parent_run_id: RUN.into(),
        parent_execution_id: Some(EXECUTION.into()),
        turn_id: "real-child-turn".into(),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    };
    let accepted = calls.record_call(input.clone(), 0)?;
    let running = calls.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Running,
            ..input.clone()
        },
        accepted.revision,
    )?;
    let identity = EventIdentity::for_chat(
        Some("real-child-conversation".into()),
        "real-child-turn",
        "real-child-message",
        Some(RUN.into()),
    )?
    .with_execution_id("real-child-execution")?;
    assert_eq!(running.invocation.agent_role, "coder");
    let child = ExternalRunContext {
        agent_session_id: Some("child-session".into()),
        parent_conversation_id: Some(CONVERSATION.into()),
        parent_turn_id: Some(TURN.into()),
        parent_message_id: Some(MESSAGE.into()),
        // 与生产 dispatch 一样显式携带原准入角色和调用坐标，不从当前焦点补取。
        subagent_lineage: Some(echo_agent::tools::SubagentLineage {
            agent_name: Some(running.invocation.agent_role.clone()),
            execution_id: Some(input.execution_id.clone()),
            run_id: Some(input.parent_run_id.clone()),
            parent_execution_id: input.parent_execution_id.clone(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let parameters = ToolParameters::from([
        ("command".into(), json!("printf child >> child-effect-once")),
        ("background".into(), json!(true)),
    ]);
    let captured = fixture.capture(&identity, "real-child-tool-call", &parameters, Some(&child))?;
    for (turn, execution, conversation) in [
        (
            "wrong-turn",
            "real-child-execution",
            "real-child-conversation",
        ),
        (
            "real-child-turn",
            "missing-child",
            "real-child-conversation",
        ),
        (
            "real-child-turn",
            "real-child-execution",
            "wrong-conversation",
        ),
    ] {
        let mut bad = captured.context.clone();
        bad.turn_id = Some(turn.into());
        bad.execution_id = Some(execution.into());
        bad.conversation_id = Some(conversation.into());
        assert!(
            captured
                .scope
                .before_effect(
                    &bad,
                    bad.canonical_invocation
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("invocation missing"))?
                )
                .await
                .is_err()
        );
        assert!(!fixture.root.path().join("child-effect-once").exists());
        assert!(fixture.store.list_background_cells(RUN)?.is_empty());
    }
    let result = captured.execute(&fixture.shell(), parameters).await?;
    assert!(result.success, "actual child launch failed: {result:?}");
    let cell = cell_id(&result)?;
    let saved = fixture.saved(
        &identity,
        &ToolExecutionOwner::Subagent {
            subagent_run_id: "real-child-execution".into(),
        },
        "real-child-tool-call",
        &result,
    )?;
    assert_eq!(saved.status, ToolExecutionStatus::Succeeded);
    fixture.terminal(&cell).await?;
    assert_eq!(
        std::fs::read(fixture.root.path().join("child-effect-once"))?,
        b"child"
    );
    let cells = fixture.store.list_background_cells(RUN)?;
    assert_eq!(cells.len(), 1);
    assert_eq!(cells[0].turn_id.as_deref(), Some("real-child-turn"));
    assert_eq!(
        cells[0].execution_id.as_deref(),
        Some("real-child-execution")
    );
    assert_eq!(cells[0].call_id.as_deref(), Some("real-child-tool-call"));
    let settled = calls.record_call(
        AgentInvocationInput {
            status: AgentInvocationStatus::Settled,
            outcome: Some(AgentInvocationOutcome::Completed),
            result: Some(AgentInvocationResultInput {
                source_execution_id: "real-child-execution".into(),
                source_event_id: None,
                value: serde_json::to_value(&result)?,
            }),
            ..input
        },
        running.revision,
    )?;
    assert_eq!(
        settled.invocation.outcome,
        Some(AgentInvocationOutcome::Completed)
    );
    fixture
        .service
        .shutdown()
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn foreground_shell_failure_is_persisted_as_the_original_tool_result() -> anyhow::Result<()> {
    for (command, timeout, expected) in [
        ("sh -c 'exit 7'", 10, ToolExecutionStatus::Failed),
        ("sleep 2", 1, ToolExecutionStatus::TimedOut),
    ] {
        let fixture = Fixture::new()?;
        let parameters = ToolParameters::from([
            ("command".into(), json!(command)),
            ("timeout".into(), json!(timeout)),
        ]);
        let captured = fixture.capture(&fixture.identity, CALL, &parameters, None)?;
        let result = captured
            .execute(&fixture.shell().with_timeout(timeout), parameters)
            .await?;
        assert!(!result.success);
        if timeout == 10 {
            assert!(matches!(
                &result.kind,
                echo_agent::tools::ToolResultKind::CommandOutput { exit_code: Some(7) }
            ));
        } else {
            assert_eq!(
                result.failure.as_ref().map(|failure| failure.category),
                Some(echo_agent::tools::ToolFailureCategory::Timeout)
            );
        }
        let saved = fixture.saved(
            &fixture.identity,
            &ToolExecutionOwner::Chat {
                message_id: MESSAGE.into(),
            },
            CALL,
            &result,
        )?;
        assert_eq!(ToolExecutionStatus::result_status(&result), expected);
        assert_eq!(
            result.failure.as_ref().map(|failure| failure.side_effect),
            Some(echo_agent::tools::ToolSideEffect::Possible)
        );
        assert_eq!(saved.status, ToolExecutionStatus::Unknown);
        assert_eq!(
            serde_json::to_value(saved.result)?,
            serde_json::to_value(Some(result))?
        );
        fixture
            .service
            .shutdown()
            .await
            .map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

#[tokio::test]
async fn foreground_shell_success_persists_exact_output_without_creating_a_cell()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let parameters =
        ToolParameters::from([("command".into(), json!("printf actual-command-result"))]);
    let captured = fixture.capture(&fixture.identity, CALL, &parameters, None)?;
    let result = captured.execute(&fixture.shell(), parameters).await?;
    assert!(result.success);
    assert!(matches!(
        &result.kind,
        echo_agent::tools::ToolResultKind::CommandOutput { exit_code: Some(0) }
    ));
    assert!(result.output.contains("actual-command-result"));
    let saved = fixture.saved(
        &fixture.identity,
        &ToolExecutionOwner::Chat {
            message_id: MESSAGE.into(),
        },
        CALL,
        &result,
    )?;
    assert_eq!(saved.status, ToolExecutionStatus::Succeeded);
    assert_eq!(
        serde_json::to_value(saved.result)?,
        serde_json::to_value(Some(result))?
    );
    assert!(fixture.store.list_background_cells(RUN)?.is_empty());
    fixture
        .service
        .shutdown()
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}
