use crate::tauri::error::IpcError;
use crate::tauri::state::TauriState;
use echo_agent_app_core::api::tool_execution::{
    DEFAULT_DETAIL_PAGE_BYTES, ToolExecutionDetailPage, ToolExecutionDisplayManifest,
    ToolExecutionError, ToolExecutionMetadataPart, ToolExecutionSummary,
};

#[cfg(test)]
#[path = "tool_executions_history_tests.rs"]
mod history_tests;

/// 页内已经核对来源的调用坐标；不能用 call_id 跨 owner 查找。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolExecutionLookup {
    pub owner: echo_agent_app_core::api::tool_execution::ToolExecutionOwner,
    pub call_id: String,
}

#[derive(Debug, serde::Serialize)]
pub struct PageToolSummaries {
    pub summaries: Vec<ToolExecutionSummary>,
    pub pending_detail_count: usize,
}

pub(super) fn summaries_for_page(
    repository: &echo_agent_app_core::api::tool_execution::ToolExecutionRepository,
    workspace_id: &str,
    conversation_id: &str,
    lookups: &[ToolExecutionLookup],
) -> Result<PageToolSummaries, IpcError> {
    let mut summaries = Vec::new();
    let mut pending_detail_count = 0_usize;
    let mut seen = std::collections::HashSet::new();
    for lookup in lookups {
        if lookup.call_id.trim().is_empty() {
            return Err(IpcError::Validation("工具调用身份不能为空".into()));
        }
        let key =
            serde_json::to_string(lookup).map_err(|error| IpcError::Internal(error.to_string()))?;
        if !seen.insert(key) {
            continue;
        }
        match repository
            .checked_summary_for(workspace_id, &lookup.owner, &lookup.call_id)
            .map_err(|error| IpcError::Internal(error.to_string()))?
        {
            Some(summary) => {
                if summary.workspace_id != workspace_id
                    || summary.conversation_id.as_deref() != Some(conversation_id)
                {
                    return Err(IpcError::Validation("工具摘要不属于所选会话".into()));
                }
                summaries.push(summary);
            }
            None => pending_detail_count = pending_detail_count.saturating_add(1),
        }
    }
    Ok(PageToolSummaries {
        summaries,
        pending_detail_count,
    })
}

fn ensure_response_budget(value: &impl serde::Serialize) -> Result<(), IpcError> {
    if serde_json::to_vec(value)
        .map_err(|error| IpcError::Internal(error.to_string()))?
        .len()
        > 512 * 1024
    {
        return Err(IpcError::Validation("工具详情响应超过512KiB预算".into()));
    }
    Ok(())
}

fn ipc_error(error: ToolExecutionError) -> IpcError {
    match error {
        ToolExecutionError::NotFound(value) => IpcError::NotFound(value),
        other => IpcError::Internal(other.to_string()),
    }
}

async fn tool_read_scope(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    workspace_generation: &str,
    database_id: &str,
) -> Result<echo_agent_app_core::api::state::ScopedWorkspaceControl, IpcError> {
    let control = state
        .workspace_access()
        .workspace_control_for_generation(workspace_id, workspace_generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    if control
        .runtime()
        .tool_executions()
        .database_id()
        .map_err(ipc_error)?
        != database_id
    {
        return Err(IpcError::Validation("工具引用不属于原物理数据库".into()));
    }
    Ok(control)
}

#[tauri::command]
pub async fn get_tool_execution_detail(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    database_id: String,
    conversation_id: String,
    detail_ref: String,
) -> Result<ToolExecutionDisplayManifest, IpcError> {
    let control = tool_read_scope(
        &state.app_state,
        &workspace_id,
        &workspace_generation,
        &database_id,
    )
    .await?;
    let display = tokio::task::spawn_blocking(move || {
        let repository = control.runtime().tool_executions();
        repository
            .validate_detail_binding(&workspace_id, &conversation_id, &database_id, &detail_ref)
            .map_err(ipc_error)?;
        repository
            .display_manifest(&workspace_id, &detail_ref)
            .map_err(ipc_error)
    })
    .await
    .map_err(|error| IpcError::Internal(error.to_string()))??;
    ensure_response_budget(&display)?;
    Ok(display)
}

/// Full canonical material is an explicit operation; normal display remains bounded.
#[tauri::command]
pub async fn get_tool_execution_canonical_detail(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    database_id: String,
    conversation_id: String,
    detail_ref: String,
) -> Result<String, IpcError> {
    let control = tool_read_scope(
        &state.app_state,
        &workspace_id,
        &workspace_generation,
        &database_id,
    )
    .await?;
    tokio::task::spawn_blocking(move || {
        let repository = control.runtime().tool_executions();
        repository
            .validate_detail_binding(&workspace_id, &conversation_id, &database_id, &detail_ref)
            .map_err(ipc_error)?;
        let canonical = repository
            .detail_manifest(&workspace_id, &detail_ref)
            .map_err(ipc_error)?;
        serde_json::to_string(&canonical).map_err(|error| IpcError::Internal(error.to_string()))
    })
    .await
    .map_err(|error| IpcError::Internal(error.to_string()))?
}

#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "preserve the existing Tauri IPC fields"
)]
pub async fn read_tool_execution_metadata(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    database_id: String,
    conversation_id: String,
    detail_ref: String,
    part: ToolExecutionMetadataPart,
    cursor: Option<String>,
    limit: Option<usize>,
) -> Result<ToolExecutionDetailPage, IpcError> {
    let control = tool_read_scope(
        &state.app_state,
        &workspace_id,
        &workspace_generation,
        &database_id,
    )
    .await?;
    let page = tokio::task::spawn_blocking(move || {
        let repository = control.runtime().tool_executions();
        repository
            .validate_detail_binding(&workspace_id, &conversation_id, &database_id, &detail_ref)
            .map_err(ipc_error)?;
        repository
            .read_metadata(
                &workspace_id,
                &detail_ref,
                part,
                cursor.as_deref(),
                limit.unwrap_or(DEFAULT_DETAIL_PAGE_BYTES),
            )
            .map_err(ipc_error)
    })
    .await
    .map_err(|error| IpcError::Internal(error.to_string()))??;
    ensure_response_budget(&page)?;
    Ok(page)
}

#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "preserve the existing Tauri IPC fields"
)]
pub async fn read_tool_execution_output(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    database_id: String,
    conversation_id: String,
    detail_ref: String,
    cursor: Option<String>,
    limit: Option<usize>,
) -> Result<ToolExecutionDetailPage, IpcError> {
    let control = tool_read_scope(
        &state.app_state,
        &workspace_id,
        &workspace_generation,
        &database_id,
    )
    .await?;
    let page = tokio::task::spawn_blocking(move || {
        let repository = control.runtime().tool_executions();
        let artifact_resolver = control
            .runtime()
            .verified_application_file_resolver()
            .map_err(IpcError::Internal)?;
        repository
            .validate_detail_binding(&workspace_id, &conversation_id, &database_id, &detail_ref)
            .map_err(ipc_error)?;
        repository
            .read_output_with_resolver(
                &workspace_id,
                &detail_ref,
                cursor.as_deref(),
                limit.unwrap_or(DEFAULT_DETAIL_PAGE_BYTES),
                artifact_resolver.as_deref(),
            )
            .map_err(ipc_error)
    })
    .await
    .map_err(|error| IpcError::Internal(error.to_string()))??;
    ensure_response_budget(&page)?;
    Ok(page)
}

#[tauri::command]
pub async fn list_tool_executions(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    database_id: String,
    conversation_id: String,
    lookups: Vec<ToolExecutionLookup>,
) -> Result<PageToolSummaries, IpcError> {
    if serde_json::to_vec(&lookups)
        .map_err(|error| IpcError::Validation(error.to_string()))?
        .len()
        > 512 * 1024
    {
        return Err(IpcError::Validation("工具摘要请求超过页预算".into()));
    }
    let control = tool_read_scope(
        &state.app_state,
        &workspace_id,
        &workspace_generation,
        &database_id,
    )
    .await?;
    let page = tokio::task::spawn_blocking(move || {
        summaries_for_page(
            &control.runtime().tool_executions(),
            &workspace_id,
            &conversation_id,
            &lookups,
        )
    })
    .await
    .map_err(|error| IpcError::Internal(error.to_string()))??;
    ensure_response_budget(&page)?;
    Ok(page)
}
