//! Real WriteFileTool -> original ToolExecutionRepository -> canonical write result.
use super::{
    ordinary_tool_test_support::CapturedToolCall, project_environment_tests::EnvironmentFixture, *,
};
use crate::tool_execution::{ToolExecutionOwner, ToolExecutionRepository, ToolExecutionStatus};
use crate::tool_execution_projection::ToolExecutionProjector;
use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity, ToolInvocation};
use echo_agent::tools::files::files::WriteFileTool;
use echo_agent::tools::{ToolEffect, ToolParameters};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Arc;

const RUN: &str = "ordinary-write-run";
const CONVERSATION: &str = "ordinary-write-conversation";
const MESSAGE: &str = "ordinary-write-message";
const TURN: &str = "ordinary-write-turn";
const CALL: &str = "ordinary-write-call";
const PATH: &str = "target-report.txt";

#[tokio::test]
async fn write_file_uses_captured_external_namespace_and_persists_actual_result_sha()
-> anyhow::Result<()> {
    let environment = EnvironmentFixture::new().map_err(anyhow::Error::msg)?;
    let store = Arc::new(TaskRuntimeStore::open_for_workspace(
        &environment.data_root,
        "global",
    )?);
    store.bind_project_environment(
        "global",
        crate::workspace::ProjectLocation::Ssh {
            host: "original-write-target.invalid".into(),
            user: None,
            port: None,
            path: environment.visible_root.to_string_lossy().into_owned(),
        },
        7,
        environment.files.clone(),
        environment.executor.clone(),
    )?;
    store.create_run(
        RUN,
        &store.active_workspace_id(),
        CONVERSATION,
        MESSAGE,
        DomainProfile::General,
        "write the selected target file",
        "write_tool_fixture",
        AttendedMode::Attended,
    )?;
    store.configure_run_continuation(RUN, true, false, None, None)?;
    store.transition_run(RUN, TaskRunStatus::Running)?;
    anyhow::ensure!(matches!(
        store.claim_run_turn(RUN, TURN, RunTurnOrigin::User, TurnVisibility::Visible)?,
        store::RunTurnClaimOutcome::Started(_)
    ));
    let database = store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("original TaskRuntime database missing"))?;
    let repository = Arc::new(ToolExecutionRepository::from_database(database)?);
    let projector = ToolExecutionProjector::new(repository.clone(), Some(store.clone()));
    let identity =
        EventIdentity::for_chat(Some(CONVERSATION.into()), TURN, MESSAGE, Some(RUN.into()))?
            .with_execution_id("ordinary-write-execution")?;
    store.bind_native_primary_source(RUN, &identity)?;
    let content = "original remote bytes 中文🧭";
    let decoy = "local same-name decoy";
    std::fs::write(environment.target_root.join(PATH), "old target")?;
    std::fs::write(environment.visible_root.join(PATH), decoy)?;
    let parameters = ToolParameters::from([
        ("path".into(), json!(PATH)),
        ("content".into(), json!(content)),
    ]);
    let invocation = ToolInvocation {
        requested_name: "write_file".into(),
        requested_args: serde_json::to_value(&parameters)?,
        name: "write_file".into(),
        args: serde_json::to_value(&parameters)?,
        rewrites: Vec::new(),
    };
    let owner = ToolExecutionOwner::Chat {
        message_id: MESSAGE.into(),
    };
    let environment_binding = store
        .project_environment()
        .ok_or_else(|| anyhow::anyhow!("original project binding missing"))?;
    let data_root = environment
        .data_root
        .parent()
        .ok_or_else(|| anyhow::anyhow!("original data root missing"))?;
    let captured = CapturedToolCall::capture(
        store.clone(),
        &identity,
        data_root,
        &environment.visible_root,
        CALL,
        invocation,
        None,
    )?;
    let tool = WriteFileTool::with_base_dir(environment.visible_root.clone())
        .with_file_system(environment.files.clone());
    let result = captured.execute(&tool, parameters).await?;
    assert!(result.success, "original WriteFileTool failed: {result:?}");
    let expected_hash = hex::encode(Sha256::digest(content.as_bytes()));
    assert_eq!(result.metadata.get("content_hash"), Some(&expected_hash));
    let edit_paths = result
        .effects
        .iter()
        .filter_map(|effect| match effect {
            ToolEffect::FileEdit { path } => Some(path.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(edit_paths.len(), 1);
    assert!(edit_paths[0].ends_with(PATH));
    assert_eq!(
        std::fs::read(environment.target_root.join(PATH))?,
        content.as_bytes()
    );
    assert_eq!(
        std::fs::read(environment.visible_root.join(PATH))?,
        decoy.as_bytes(),
        "same-path local fixture must not receive the external write"
    );

    let result_event = EventEnvelope::new(
        &identity,
        2,
        None,
        AgentEvent::ToolResult {
            call_id: CALL.into(),
            name: "write_file".into(),
            result: result.clone(),
        },
    )?;
    let _ =
        projector.project_agent_envelope(store.active_workspace_id().as_str(), &result_event)?;
    let detail_ref = repository
        .checked_summary_for(store.active_workspace_id().as_str(), &owner, CALL)?
        .ok_or_else(|| anyhow::anyhow!("canonical write summary missing"))?
        .detail_ref;
    let manifest = repository.detail_manifest(store.active_workspace_id().as_str(), &detail_ref)?;
    assert_eq!(manifest.status, ToolExecutionStatus::Succeeded);
    let saved = manifest
        .result
        .ok_or_else(|| anyhow::anyhow!("canonical ToolResult missing"))?;
    assert_eq!(saved.metadata.get("content_hash"), Some(&expected_hash));
    assert_eq!(saved.effects, result.effects);
    assert_eq!(
        environment_binding.binding.revision, 7,
        "the exact selected external host revision stayed pinned"
    );
    Ok(())
}
