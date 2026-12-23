use super::*;
use echo_agent::agent::ToolInvocation;
use echo_agent_app_core::api::tool_execution::{ToolExecutionOwner, ToolExecutionRepository};

fn start(
    repository: &ToolExecutionRepository,
    conversation: &str,
    owner: ToolExecutionOwner,
    call: &str,
) -> anyhow::Result<()> {
    repository.project_start(
        "workspace",
        owner,
        Some(conversation),
        Some("run"),
        call,
        &ToolInvocation {
            requested_name: "shell".into(),
            requested_args: serde_json::json!({"command":"echo 你好🙂"}),
            name: "shell".into(),
            args: serde_json::json!({"command":"echo 你好🙂"}),
            rewrites: Vec::new(),
        },
    )?;
    Ok(())
}

#[test]
fn page_summary_reads_only_selected_owner_and_deduplicates() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(root.path())?;
    let owner = ToolExecutionOwner::Chat {
        message_id: "turn".into(),
    };
    start(&repository, "conversation", owner.clone(), "selected")?;
    start(&repository, "conversation", owner.clone(), "other-page")?;
    let selected = ToolExecutionLookup {
        owner,
        call_id: "selected".into(),
    };
    let page = summaries_for_page(
        &repository,
        "workspace",
        "conversation",
        &[selected.clone(), selected],
    )?;
    assert_eq!(page.summaries.len(), 1);
    assert_eq!(
        page.summaries
            .first()
            .map(|summary| summary.call_id.as_str()),
        Some("selected")
    );
    assert_eq!(page.pending_detail_count, 0);
    Ok(())
}

#[test]
fn page_summary_reports_missing_detail_and_rejects_cross_conversation() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(root.path())?;
    let owner = ToolExecutionOwner::Chat {
        message_id: "turn".into(),
    };
    let lookup = ToolExecutionLookup {
        owner: owner.clone(),
        call_id: "call".into(),
    };
    let pending = summaries_for_page(
        &repository,
        "workspace",
        "conversation",
        std::slice::from_ref(&lookup),
    )?;
    assert!(pending.summaries.is_empty());
    assert_eq!(pending.pending_detail_count, 1);
    start(&repository, "other-conversation", owner, "call")?;
    assert!(summaries_for_page(&repository, "workspace", "conversation", &[lookup]).is_err());
    Ok(())
}

#[test]
fn page_summary_propagates_corrupt_authority_instead_of_reporting_missing_detail()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
        root.path().join("state.sqlite"),
        "tool-history-test",
        "workspace",
    )?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = ToolExecutionOwner::Chat {
        message_id: "original-turn".into(),
    };
    start(&repository, "conversation", owner.clone(), "original-call")?;
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute(
                "UPDATE echo_agent_content_blob SET payload=x'7b7d',byte_length=2
            WHERE content_id=(SELECT payload_content_id FROM echo_product_tool_execution LIMIT 1)",
                [],
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        Ok(())
    })?;
    let result = summaries_for_page(
        &repository,
        "workspace",
        "conversation",
        &[ToolExecutionLookup {
            owner,
            call_id: "original-call".into(),
        }],
    );
    assert!(
        matches!(result, Err(IpcError::Internal(_))),
        "corrupt tool authority looked like a missing detail: {result:?}"
    );
    Ok(())
}

#[test]
fn page_summary_keeps_subagent_and_chat_call_namespaces_separate() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(root.path())?;
    let chat = ToolExecutionOwner::Chat {
        message_id: "same-id".into(),
    };
    let subagent = ToolExecutionOwner::Subagent {
        subagent_run_id: "same-id".into(),
    };
    start(&repository, "conversation", chat, "same-call")?;
    start(&repository, "conversation", subagent.clone(), "same-call")?;
    let page = summaries_for_page(
        &repository,
        "workspace",
        "conversation",
        &[ToolExecutionLookup {
            owner: subagent.clone(),
            call_id: "same-call".into(),
        }],
    )?;
    assert_eq!(page.summaries.len(), 1);
    assert_eq!(
        page.summaries.first().map(|summary| &summary.owner),
        Some(&subagent)
    );
    Ok(())
}
