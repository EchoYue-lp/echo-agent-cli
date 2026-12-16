//! Real ReadFileTool and captured production callbacks -> canonical ToolResult.
use super::{
    ordinary_tool_test_support::CapturedToolCall, project_environment_tests::EnvironmentFixture, *,
};
use crate::tool_execution::{ToolExecutionOwner, ToolExecutionRepository, ToolExecutionStatus};
use crate::tool_execution_projection::ToolExecutionProjector;
use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity, ToolInvocation};
use echo_agent::tools::files::files::ReadFileTool;
use echo_agent::tools::{ToolEffect, ToolParameters, ToolResult};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::{Arc, atomic::Ordering};

const RUN: &str = "ordinary-read-run";
const CONVERSATION: &str = "ordinary-read-conversation";
const MESSAGE: &str = "ordinary-read-message";
const TURN: &str = "ordinary-read-turn";
const EXECUTION: &str = "ordinary-read-execution";
const CALL: &str = "ordinary-read-call";
const PATH: &str = "preexisting-report.txt";

struct Fixture {
    environment: EnvironmentFixture,
    store: Arc<TaskRuntimeStore>,
    repository: Arc<ToolExecutionRepository>,
    projector: ToolExecutionProjector,
    identity: EventIdentity,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let environment = EnvironmentFixture::new().map_err(anyhow::Error::msg)?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace(
            &environment.data_root,
            "global",
        )?);
        store.bind_project_environment(
            "global",
            crate::workspace::ProjectLocation::Ssh {
                host: "original-read.invalid".into(),
                user: None,
                port: None,
                path: environment.visible_root.to_string_lossy().into_owned(),
            },
            4,
            environment.files.clone(),
            environment.executor.clone(),
        )?;
        store.create_run(
            RUN,
            "global",
            CONVERSATION,
            MESSAGE,
            DomainProfile::General,
            "read the original file",
            "read_tool_fixture",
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
        let repository = Arc::new(ToolExecutionRepository::from_database(database)?);
        let projector = ToolExecutionProjector::new(repository.clone(), Some(store.clone()));
        Ok(Self {
            environment,
            store,
            repository,
            projector,
            identity,
        })
    }

    fn parameters() -> ToolParameters {
        ToolParameters::from([
            ("path".into(), json!(PATH)),
            ("offset".into(), json!(2)),
            ("limit".into(), json!(1)),
        ])
    }

    async fn read(&self, parameters: ToolParameters) -> anyhow::Result<ToolResult> {
        let invocation = ToolInvocation {
            requested_name: "read_file".into(),
            name: "read_file".into(),
            requested_args: serde_json::to_value(&parameters)?,
            args: serde_json::to_value(&parameters)?,
            rewrites: Vec::new(),
        };
        let data_root = self
            .environment
            .data_root
            .parent()
            .ok_or_else(|| anyhow::anyhow!("original data root missing"))?;
        let captured = CapturedToolCall::capture(
            self.store.clone(),
            &self.identity,
            data_root,
            &self.environment.visible_root,
            CALL,
            invocation,
            None,
        )?;
        let tool = ReadFileTool::with_base_dir(self.environment.visible_root.clone())
            .with_file_system(self.environment.files.clone());
        Ok(captured.execute(&tool, parameters).await?)
    }

    fn saved(
        &self,
        result: &ToolResult,
    ) -> anyhow::Result<crate::tool_execution::ToolExecutionDetailManifest> {
        let summary = self
            .repository
            .checked_summary_for(
                "global",
                &ToolExecutionOwner::Chat {
                    message_id: MESSAGE.into(),
                },
                CALL,
            )?
            .ok_or_else(|| {
                anyhow::anyhow!("production callback did not save the original read result")
            })?;
        let updates = self.projector.project_agent_envelope(
            "global",
            &EventEnvelope::new(
                &self.identity,
                2,
                None,
                AgentEvent::ToolResult {
                    call_id: CALL.into(),
                    name: "read_file".into(),
                    result: result.clone(),
                },
            )?,
        )?;
        anyhow::ensure!(
            updates
                .iter()
                .any(|update| update.summary.detail_ref == summary.detail_ref)
        );
        Ok(self
            .repository
            .detail_manifest("global", &summary.detail_ref)?)
    }
}

#[tokio::test]
async fn actual_partial_read_keeps_full_file_sha_and_canonical_read_only_result()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let original = "first line\nsecond visible line\nthird hidden line\nfourth hidden line\n";
    let decoy = "local decoy first\nlocal decoy second\n";
    std::fs::write(fixture.environment.target_root.join(PATH), original)?;
    std::fs::write(fixture.environment.visible_root.join(PATH), decoy)?;
    let result = fixture.read(Fixture::parameters()).await?;
    assert!(result.success, "actual read failed: {result:?}");
    assert!(result.truncated);
    assert!(result.output.contains("second visible line"));
    assert!(!result.output.contains("third hidden line"));
    assert!(!result.output.contains("local decoy"));
    let expected_hash = hex::encode(Sha256::digest(original.as_bytes()));
    assert_eq!(result.metadata.get("content_hash"), Some(&expected_hash));
    assert_ne!(
        expected_hash,
        hex::encode(Sha256::digest(result.output.as_bytes()))
    );
    assert_eq!(result.effects.len(), 1);
    assert!(matches!(&result.effects[0], ToolEffect::FileRead { path } if path.ends_with(PATH)));
    let saved = fixture.saved(&result)?;
    assert_eq!(saved.status, ToolExecutionStatus::Succeeded);
    let saved = saved
        .result
        .ok_or_else(|| anyhow::anyhow!("canonical original read result missing"))?;
    assert_eq!(
        serde_json::to_value(&saved)?,
        serde_json::to_value(&result)?
    );
    assert_eq!(
        std::fs::read(fixture.environment.target_root.join(PATH))?,
        original.as_bytes()
    );
    assert_eq!(
        std::fs::read(fixture.environment.visible_root.join(PATH))?,
        decoy.as_bytes()
    );

    // Later physical changes do not rewrite the already returned canonical result.
    std::fs::write(
        fixture.environment.target_root.join(PATH),
        "later target bytes",
    )?;
    let summary = fixture
        .repository
        .checked_summary_for(
            "global",
            &ToolExecutionOwner::Chat {
                message_id: MESSAGE.into(),
            },
            CALL,
        )?
        .ok_or_else(|| anyhow::anyhow!("original summary missing"))?;
    let current = fixture
        .repository
        .detail_manifest("global", &summary.detail_ref)?;
    assert_eq!(
        serde_json::to_value(current.result)?,
        serde_json::to_value(Some(saved))?
    );
    let foreign = Fixture::new()?;
    assert!(
        foreign
            .repository
            .detail_manifest("global", &summary.detail_ref)
            .is_err()
    );

    // Display/cache metadata cannot replace the execution owner's actual result.
    let mut changed = result;
    changed
        .metadata
        .insert("framework_result_source".into(), "read_cache".into());
    assert!(
        fixture
            .projector
            .project_agent_envelope(
                "global",
                &EventEnvelope::new(
                    &fixture.identity,
                    3,
                    None,
                    AgentEvent::ToolResult {
                        call_id: CALL.into(),
                        name: "read_file".into(),
                        result: changed
                    }
                )?
            )
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn read_failures_keep_the_original_error_and_canonical_failed_result() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let mut absent = Fixture::parameters();
    absent.insert("path".into(), json!("missing.txt"));
    let result = fixture.read(absent).await?;
    assert!(!result.success);
    assert_eq!(
        result.failure.as_ref().map(|failure| failure.category),
        Some(echo_agent::tools::ToolFailureCategory::InvalidArguments)
    );
    assert!(
        result
            .error
            .as_deref()
            .is_some_and(|error| error.contains("missing.txt"))
    );
    let saved = fixture.saved(&result)?;
    assert_eq!(saved.status, ToolExecutionStatus::Failed);
    assert_eq!(
        serde_json::to_value(saved.result)?,
        serde_json::to_value(Some(result))?
    );
    Ok(())
}

#[tokio::test]
async fn provider_errors_do_not_fall_back_to_a_local_decoy_or_fabricate_a_result()
-> anyhow::Result<()> {
    for failure in ["metadata", "read"] {
        let fixture = Fixture::new()?;
        std::fs::write(
            fixture.environment.target_root.join(PATH),
            "target first\ntarget second\n",
        )?;
        std::fs::write(
            fixture.environment.visible_root.join(PATH),
            "local first\nlocal second\n",
        )?;
        if failure == "metadata" {
            fixture
                .environment
                .fail_metadata
                .store(true, Ordering::Release);
        } else {
            fixture
                .environment
                .reject_whole_reads
                .store(true, Ordering::Release);
        }
        let error = fixture.read(Fixture::parameters()).await.unwrap_err();
        assert!(error.to_string().contains(if failure == "metadata" {
            "fixture target metadata is unavailable"
        } else {
            "whole-file read is forbidden by this fixture"
        }));
        assert_eq!(
            std::fs::read_to_string(fixture.environment.visible_root.join(PATH))?,
            "local first\nlocal second\n"
        );
        let summary = fixture.repository.checked_summary_for(
            "global",
            &ToolExecutionOwner::Chat {
                message_id: MESSAGE.into(),
            },
            CALL,
        )?;
        if let Some(summary) = summary {
            let saved = fixture
                .repository
                .detail_manifest("global", &summary.detail_ref)?;
            assert!(
                saved.result.is_none(),
                "provider Err is not a produced canonical ToolResult"
            );
        }
    }
    Ok(())
}
