//! Tauri IPC commands for the TaskRuntime.
//!
//! Read-only query commands, mutations for creating/managing task runs,
//! ordinary invocation control, and scoped Goal/continuation lifecycle.

use crate::tauri::error::IpcError;
use crate::tauri::state::TauriState;

use echo_agent_app_core::api::state::ScopedChatRuntime;
use echo_agent_app_core::api::tasks::task_runtime::types::*;
use echo_agent_app_core::api::tasks::task_runtime::{TaskRuntimeOperation, TaskRuntimeStore};
use std::sync::Arc;

// ── Exact workspace runtime resolution ───────────────────────────────────

async fn task_runtime_for_workspace(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
) -> Result<(ScopedChatRuntime, Arc<TaskRuntimeStore>), IpcError> {
    if workspace_id.trim().is_empty() {
        return Err(IpcError::Validation(
            "workspace_id must not be empty".to_string(),
        ));
    }
    let runtime = state
        .workspace_access()
        .chat_runtime_for_scope(workspace_id)
        .await
        .map_err(internal)?;
    let store = runtime.task_runtime().ok_or_else(|| {
        IpcError::Internal(format!(
            "TaskRuntime store is not initialized for workspace '{workspace_id}'"
        ))
    })?;
    validate_store_workspace(&store, workspace_id)?;
    Ok((runtime, store))
}

// Capture the existing registered generation before borrowing its TaskRuntime.
// A late history request must not read a replacement under the same workspace id.
async fn task_runtime_for_generation(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    generation: Option<&str>,
) -> Result<(ScopedChatRuntime, Arc<TaskRuntimeStore>), IpcError> {
    let Some(generation) = generation else {
        return task_runtime_for_workspace(state, workspace_id).await;
    };
    let control = state
        .workspace_access()
        .workspace_control_for_generation(workspace_id, generation)
        .await
        .map_err(|error| {
            if error.is::<echo_agent_app_core::api::state::ScopedWorkspaceGenerationError>() {
                IpcError::Validation(error.to_string())
            } else {
                internal(error)
            }
        })?;
    let runtime = control.runtime().clone();
    let store = runtime.task_runtime().ok_or_else(|| {
        IpcError::Internal("TaskRuntime is not initialized for this workspace".into())
    })?;
    validate_store_workspace(&store, workspace_id)?;
    Ok((runtime, store))
}

async fn task_runtime_for_generation_run(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: &str,
    run_id: &str,
    generation: Option<&str>,
) -> Result<(ScopedChatRuntime, Arc<TaskRuntimeStore>, TaskRun), IpcError> {
    let (runtime, store) = task_runtime_for_generation(state, workspace_id, generation).await?;
    let run = require_scoped_run(&store, workspace_id, run_id).await?;
    Ok((runtime, store, run))
}

fn validate_store_workspace(store: &TaskRuntimeStore, workspace_id: &str) -> Result<(), IpcError> {
    let active_workspace_id = store.active_workspace_id();
    if active_workspace_id != workspace_id {
        return Err(IpcError::Internal(format!(
            "TaskRuntime scope mismatch: requested workspace '{workspace_id}', store owns '{active_workspace_id}'"
        )));
    }
    Ok(())
}

fn validate_run_workspace(run: &TaskRun, workspace_id: &str) -> Result<(), IpcError> {
    if run.workspace_id != workspace_id {
        return Err(IpcError::Validation(format!(
            "TaskRun '{}' belongs to workspace '{}', not requested workspace '{}'",
            run.run_id, run.workspace_id, workspace_id
        )));
    }
    Ok(())
}

async fn task_runtime_io<T, F>(
    store: &Arc<TaskRuntimeStore>,
    operation: &'static str,
    function: F,
) -> Result<T, IpcError>
where
    T: Send + 'static,
    F: FnOnce(
            Arc<TaskRuntimeStore>,
        ) -> Result<T, echo_agent_app_core::api::tasks::task_runtime::StoreError>
        + Send
        + 'static,
{
    TaskRuntimeOperation::new(store.clone())
        .run_store(operation, function)
        .await
        .map_err(internal)
}

async fn get_scoped_run(
    store: &Arc<TaskRuntimeStore>,
    workspace_id: &str,
    run_id: &str,
) -> Result<Option<TaskRun>, IpcError> {
    let run_id = run_id.to_string();
    let run = task_runtime_io(store, "load scoped TaskRun", move |store| {
        store.get_run(&run_id)
    })
    .await?;
    if let Some(run) = run.as_ref() {
        validate_run_workspace(run, workspace_id)?;
    }
    Ok(run)
}

async fn require_scoped_run(
    store: &Arc<TaskRuntimeStore>,
    workspace_id: &str,
    run_id: &str,
) -> Result<TaskRun, IpcError> {
    get_scoped_run(store, workspace_id, run_id)
        .await?
        .ok_or_else(|| {
            IpcError::NotFound(format!(
                "TaskRun '{run_id}' was not found in workspace '{workspace_id}'"
            ))
        })
}

// Read paths consume only the already scoped SQL owner; UI inspection does
// not need a foreground ToolExecutionScope and never creates a run.
fn read_work_todos(
    store: Arc<TaskRuntimeStore>,
    run_id: &str,
    after_id: Option<&str>,
    limit: u32,
) -> Result<
    echo_agent_app_core::api::tasks::task_runtime::WorkTodoPage,
    echo_agent_app_core::api::tasks::task_runtime::StoreError,
> {
    use echo_agent_app_core::api::tasks::task_runtime::{StoreError, WorkArrangementStore};
    let database = store.sqlite_database().ok_or_else(|| {
        StoreError::InvalidPlan("original work-list SQL owner is unavailable".into())
    })?;
    WorkArrangementStore::bind(store, run_id, database.product_data_generation())
        .and_then(|reader| reader.list(after_id, limit))
        .map_err(|error| StoreError::InvalidPlan(error.to_string()))
}

fn read_agent_invocations(
    store: Arc<TaskRuntimeStore>,
    run_id: &str,
    session_id: Option<&str>,
    after_id: Option<&str>,
    limit: u32,
) -> Result<
    echo_agent_app_core::api::tasks::task_runtime::AgentInvocationPage,
    echo_agent_app_core::api::tasks::task_runtime::StoreError,
> {
    let mut page = store.agent_invocation_page(run_id, after_id, limit)?;
    if let Some(session_id) = session_id {
        page.items
            .retain(|call| call.invocation.session_id == session_id);
    }
    Ok(page)
}

#[tauri::command]
pub async fn list_work_todos(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    run_id: String,
    after_id: Option<String>,
    limit: Option<u32>,
) -> Result<echo_agent_app_core::api::tasks::task_runtime::WorkTodoPage, IpcError> {
    let (_runtime, store, _) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        Some(&workspace_generation),
    )
    .await?;
    task_runtime_io(
        &store,
        "read current ordinary work-list page",
        move |store| read_work_todos(store, &run_id, after_id.as_deref(), limit.unwrap_or(100)),
    )
    .await
}

#[tauri::command]
pub async fn list_agent_invocations(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    run_id: String,
    session_id: Option<String>,
    after_id: Option<String>,
    limit: Option<u32>,
) -> Result<echo_agent_app_core::api::tasks::task_runtime::AgentInvocationPage, IpcError> {
    let (_runtime, store, _) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        Some(&workspace_generation),
    )
    .await?;
    task_runtime_io(
        &store,
        "read current ordinary invocation page",
        move |store| {
            read_agent_invocations(
                store,
                &run_id,
                session_id.as_deref(),
                after_id.as_deref(),
                limit.unwrap_or(100),
            )
        },
    )
    .await
}

fn validate_invocation_control_scope(
    workspace: &str,
    store: &TaskRuntimeStore,
    target: &echo_agent_app_core::api::agent_control::OrdinaryInvocationTarget,
) -> Result<(), IpcError> {
    let database = store.sqlite_database().ok_or_else(|| {
        IpcError::Validation("original invocation SQL owner is unavailable".into())
    })?;
    if target.workspace_id != workspace
        || target.scope_generation != database.product_data_generation()
    {
        return Err(IpcError::Validation(
            "invocation target belongs to another original workspace/database generation".into(),
        ));
    }
    Ok(())
}

#[tauri::command]
pub async fn send_agent_invocation_message(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    target: echo_agent_app_core::api::agent_control::OrdinaryInvocationTarget,
    text: String,
    command_id: String,
) -> Result<echo_agent_app_core::api::agent_control::AgentControlReceipt, IpcError> {
    use echo_agent_app_core::api::agent_control::{
        AgentControlService, AgentMessageDelivery, AgentMessageRequest, AgentTarget,
    };
    let (runtime, store, source) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &target.parent_run_id,
        Some(&workspace_generation),
    )
    .await?;
    validate_invocation_control_scope(&workspace_id, &store, &target)?;
    let pool = runtime.pool().ok_or_else(|| {
        IpcError::Validation("original invocation source pool is unavailable".into())
    })?;
    let executor = pool
        .existing_invocation_executor(&source.conversation_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            IpcError::Validation(
                "original invocation source Agent is unavailable; no replacement was created"
                    .into(),
            )
        })?;
    let service = AgentControlService::for_invocations(
        &runtime,
        &executor,
        state.app_state.agent_router.clone(),
        state.app_state.workspace.registry.clone(),
    )
    .map_err(internal)?;
    service
        .message(AgentMessageRequest {
            target: AgentTarget::AgentInvocation { target },
            text,
            command_id: Some(command_id),
            message_id: None,
            correlation_id: None,
            delivery: AgentMessageDelivery::Live,
            from: None,
        })
        .await
        .map_err(internal)
}

#[tauri::command]
pub async fn cancel_agent_invocation(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    target: echo_agent_app_core::api::agent_control::OrdinaryInvocationTarget,
    command_id: String,
    reason: Option<String>,
) -> Result<echo_agent_app_core::api::agent_control::AgentControlReceipt, IpcError> {
    use echo_agent_app_core::api::agent_control::{
        AgentControlService, AgentInterruptRequest, AgentTarget,
    };
    let (runtime, store, source) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &target.parent_run_id,
        Some(&workspace_generation),
    )
    .await?;
    validate_invocation_control_scope(&workspace_id, &store, &target)?;
    let pool = runtime.pool().ok_or_else(|| {
        IpcError::Validation("original invocation source pool is unavailable".into())
    })?;
    let executor = pool
        .existing_invocation_executor(&source.conversation_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            IpcError::Validation(
                "original invocation source Agent is unavailable; no replacement was created"
                    .into(),
            )
        })?;
    let service = AgentControlService::for_invocations(
        &runtime,
        &executor,
        state.app_state.agent_router.clone(),
        state.app_state.workspace.registry.clone(),
    )
    .map_err(internal)?;
    service
        .interrupt(AgentInterruptRequest {
            target: AgentTarget::AgentInvocation { target },
            command_id,
            reason: reason
                .unwrap_or_else(|| "user requested cancellation of this invocation".into()),
        })
        .await
        .map_err(internal)
}

#[tauri::command]
pub async fn inspect_agent_invocation(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    target: echo_agent_app_core::api::agent_control::OrdinaryInvocationTarget,
) -> Result<echo_agent_app_core::api::agent_control::AgentInspectResponse, IpcError> {
    use echo_agent_app_core::api::agent_control::{AgentControlService, AgentTarget};
    let (runtime, store, _) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &target.parent_run_id,
        Some(&workspace_generation),
    )
    .await?;
    validate_invocation_control_scope(&workspace_id, &store, &target)?;
    let service = AgentControlService::for_invocation_reads(
        &runtime,
        state.app_state.agent_router.clone(),
        state.app_state.workspace.registry.clone(),
    )
    .map_err(internal)?;
    service
        .inspect(AgentTarget::AgentInvocation { target })
        .await
        .map_err(internal)
}

// ── Commands ─────────────────────────────────────────────────────────────

/// Fetch a single run by id.
#[tauri::command]
pub async fn get_task_run(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    run_id: String,
    workspace_generation: Option<String>,
) -> Result<Option<TaskRun>, IpcError> {
    let (_runtime, store) = task_runtime_for_generation(
        &state.app_state,
        &workspace_id,
        workspace_generation.as_deref(),
    )
    .await?;
    get_scoped_run(&store, &workspace_id, &run_id).await
}

/// Event-folded long-horizon control state for the existing TaskRun.
#[tauri::command]
pub async fn get_task_continuation(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    run_id: String,
    workspace_generation: Option<String>,
) -> Result<Option<RunContinuationState>, IpcError> {
    let (_runtime, store, _run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        workspace_generation.as_deref(),
    )
    .await?;
    task_runtime_io(&store, "load TaskRun continuation", move |store| {
        store
            .get_run_state(&run_id)
            .map(|snapshot| snapshot.and_then(|state| state.continuation))
    })
    .await
}

/// Update finite-turn budgets for an existing long-horizon TaskRun. Restart
/// auto-resume remains disabled until a surface can reconstruct its HITL owner;
/// changing a budget never bypasses an existing pause.
#[tauri::command]
pub async fn configure_task_continuation(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    run_id: String,
    token_budget: Option<u64>,
    time_budget_seconds: Option<u64>,
) -> Result<RunContinuationState, IpcError> {
    let (_runtime, store, _run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        Some(&workspace_generation),
    )
    .await?;
    task_runtime_io(&store, "configure TaskRun continuation", move |store| {
        store.update_run_continuation_budgets(&run_id, token_budget, time_budget_seconds)
    })
    .await
}

/// Update the authoritative Goal only from an explicit GUI action. The store
/// enforces paused/quiescent state and optimistic Goal revision matching.
#[tauri::command]
pub async fn update_task_run_goal(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    run_id: String,
    expected_goal_revision: u64,
    new_goal: String,
    reason: String,
) -> Result<TaskRun, IpcError> {
    let (_runtime, store, _run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        Some(&workspace_generation),
    )
    .await?;
    task_runtime_io(&store, "update TaskRun goal", move |store| {
        store.update_run_goal(
            &run_id,
            expected_goal_revision,
            &new_goal,
            &reason,
            RunGoalActorSource::Gui,
        )
    })
    .await
}

/// Background command cells owned by the run, including bounded terminal facts.
#[tauri::command]
pub async fn list_task_background_cells(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    run_id: String,
    workspace_generation: Option<String>,
) -> Result<Vec<BackgroundCellState>, IpcError> {
    let (_runtime, store, _run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        workspace_generation.as_deref(),
    )
    .await?;
    task_runtime_io(&store, "list TaskRun background cells", move |store| {
        store.list_background_cells(&run_id)
    })
    .await
}

/// Latest run for a conversation — binds a chat thread to its runtime run.
#[tauri::command]
pub async fn latest_task_run_for_conversation(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    conversation_id: String,
    workspace_generation: Option<String>,
) -> Result<Option<TaskRun>, IpcError> {
    let (_runtime, store) = task_runtime_for_generation(
        &state.app_state,
        &workspace_id,
        workspace_generation.as_deref(),
    )
    .await?;
    let lookup_conversation_id = conversation_id.clone();
    let run = task_runtime_io(&store, "load latest conversation TaskRun", move |store| {
        store.latest_task_ui_run_for_conversation(&lookup_conversation_id)
    })
    .await?;
    if let Some(run) = run.as_ref() {
        validate_run_workspace(run, &workspace_id)?;
        if run.conversation_id != conversation_id {
            return Err(IpcError::Internal(format!(
                "TaskRuntime conversation mismatch: requested '{conversation_id}', resolved '{}'",
                run.conversation_id
            )));
        }
    }
    Ok(run)
}

/// Finite ordinary-run inventory. This is a live read, not a snapshot session.
#[tauri::command]
pub async fn list_task_runs(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    statuses: Option<Vec<TaskRunStatus>>,
    limit: usize,
    continuation: Option<String>,
) -> Result<TaskRunPage, IpcError> {
    let (_runtime, store) =
        task_runtime_for_generation(&state.app_state, &workspace_id, Some(&workspace_generation))
            .await?;
    task_runtime_io(&store, "list finite TaskRuns", move |store| {
        store.query_task_runs_page(
            &workspace_generation,
            &statuses.unwrap_or_default(),
            limit,
            continuation.as_deref(),
        )
    })
    .await
}

#[derive(Debug, serde::Serialize)]
pub struct ScopedTaskEventPage {
    #[serde(flatten)]
    pub page: TaskEventPage,
    pub tool_database_id: String,
    pub tool_product_data_generation: String,
}

/// One bounded journal page; an unread suffix remains explicit to the GUI.
#[tauri::command]
pub async fn list_task_events(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    run_id: String,
    since_seq: Option<String>,
    limit: Option<usize>,
    workspace_generation: Option<String>,
) -> Result<ScopedTaskEventPage, IpcError> {
    let since = since_seq
        .as_deref()
        .unwrap_or("0")
        .parse::<i64>()
        .map_err(|error| IpcError::Validation(format!("invalid event sequence: {error}")))?;
    let (runtime, store, _run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        workspace_generation.as_deref(),
    )
    .await?;
    let tool_database_id = runtime
        .tool_executions()
        .database_id()
        .map_err(internal)?
        .to_owned();
    let tool_product_data_generation = runtime
        .sqlite_database()
        .map_err(internal)?
        .product_data_generation()
        .to_owned();
    let page = task_runtime_io(&store, "read finite TaskRun event page", move |store| {
        store.query_task_event_page(&run_id, since, limit.unwrap_or(256))
    })
    .await?;
    Ok(ScopedTaskEventPage {
        page,
        tool_database_id,
        tool_product_data_generation,
    })
}

/// Artifacts produced by a run (files, reports, charts, traces).
#[tauri::command]
pub async fn list_task_artifacts(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    run_id: String,
    workspace_generation: Option<String>,
) -> Result<Vec<Artifact>, IpcError> {
    let (_runtime, store, _run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        workspace_generation.as_deref(),
    )
    .await?;
    task_runtime_io(&store, "list TaskRun artifacts", move |store| {
        store.list_artifacts(&run_id)
    })
    .await
}

/// Recovery barriers created when a mutating subagent/tool was interrupted
/// between its durable start and terminal boundaries.
#[tauri::command]
pub async fn list_recovery_blockers(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    run_id: String,
    workspace_generation: Option<String>,
) -> Result<Vec<RecoveryBlocker>, IpcError> {
    let (_runtime, store, _run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        workspace_generation.as_deref(),
    )
    .await?;
    task_runtime_io(&store, "list TaskRun recovery blockers", move |store| {
        store.list_recovery_blockers(&run_id)
    })
    .await
}

/// 用户已核对原执行效果后仅解除该来源的恢复屏障。接口不接受自动重放
/// 或模型决策参数；恢复、工具调用和目标结算仍由各自原owner独立处理。
#[tauri::command]
pub async fn resolve_recovery_execution(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    run_id: String,
    execution_id: Option<String>,
    call_id: Option<String>,
    reason: String,
) -> Result<(), IpcError> {
    resolve_recovery_execution_in_state(
        &state.app_state,
        workspace_id,
        workspace_generation,
        run_id,
        execution_id,
        call_id,
        reason,
    )
    .await
}

async fn resolve_recovery_execution_in_state(
    state: &echo_agent_app_core::api::AppState,
    workspace_id: String,
    workspace_generation: String,
    run_id: String,
    execution_id: Option<String>,
    call_id: Option<String>,
    reason: String,
) -> Result<(), IpcError> {
    if workspace_id.trim().is_empty() || workspace_generation.trim().is_empty() {
        return Err(IpcError::Validation(
            "original workspace identity and generation are required".into(),
        ));
    }
    if reason.trim().is_empty() {
        return Err(IpcError::Validation("请填写已检查原执行效果的说明".into()));
    }
    let (runtime, store, _) =
        task_runtime_for_generation_run(state, &workspace_id, &run_id, Some(&workspace_generation))
            .await?;
    let generation = store.lease_foreground_generation().map_err(internal)?;
    task_runtime_io(
        &store,
        "release user-inspected original execution barrier",
        move |store| {
            // 两份原receipt随真正blocking工作保活；调用者停止观察也不会使
            // workspace relink/删除或TaskRuntime代际越过尚未结算的原操作。
            let _runtime = runtime;
            let _generation = generation;
            store.resolve_recovery_execution(
                &run_id,
                execution_id.as_deref(),
                call_id.as_deref(),
                RecoveryDecision::Skip,
                &reason,
            )
        },
    )
    .await
}

// ── Error mapping ────────────────────────────────────────────────────────

fn internal<E: std::fmt::Display>(e: E) -> IpcError {
    IpcError::Internal(e.to_string())
}

#[cfg(test)]
async fn settle_gui_resume_error(
    lease: echo_agent_app_core::api::foreground_turn::ForegroundTurnLease,
    error: echo_agent_app_core::api::chat_driver::ChatTurnError,
) -> Result<(), echo_agent_app_core::api::foreground_turn::ForegroundTurnError> {
    if error.is_observation() {
        // Preparation and execution waits share the original foreground owner;
        // neither an unresolved fence nor an observer result is a terminal.
        lease.retain_observation(error);
        return Ok(());
    }
    lease
        .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Failed(
            echo_agent::error::AgentFailure::message("run_resume", error.to_string()),
        ))
        .await
        .map(|_| ())
}

/// Resume an in-process paused run, or queue a new Agent message after a process interruption.
#[tauri::command]
pub async fn resume_task_run(
    state: tauri::State<'_, TauriState>,
    app: tauri::AppHandle,
    workspace_id: String,
    workspace_generation: String,
    run_id: String,
) -> Result<serde_json::Value, IpcError> {
    let (runtime, store, run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        Some(&workspace_generation),
    )
    .await?;
    if run.status == TaskRunStatus::Interrupted {
        let address = echo_agent_app_core::api::agent_router::AgentAddress::new(
            echo_agent_app_core::api::workspace::WorkspaceId::from_raw(workspace_id.clone()),
            run.conversation_id.clone(),
        );
        let text = format!(
            "先读取本会话已保存的消息、Todo和真实结果，再继续之前的工作：{}。上次运行已中断；效果不明的写操作先检查，不自动重发。",
            run.goal
        );
        let mut message = echo_agent_app_core::api::agent_router::AgentMessage::agent_text(
            None,
            address,
            text.clone(),
        );
        message.message_id =
            echo_agent_app_core::api::agent_control::interrupted_run_resume_message_id(
                &workspace_id,
                &run.conversation_id,
                &run_id,
                &text,
            );
        let delivery = state
            .app_state
            .agent_delivery()
            .send_agent_message_owned(message)
            .await
            .map_err(internal)?;
        return Ok(serde_json::json!({
            "kind": "followup_queued",
            "previous_run_id": run_id,
            "delivery": delivery,
        }));
    }
    let state_run_id = run_id.clone();
    let run_state = task_runtime_io(&store, "load TaskRun resume state", move |store| {
        store.get_run_state(&state_run_id)
    })
    .await?;
    let receipt = resume_continuation_run(&state, app, runtime, store, run_id, run_state).await?;
    serde_json::to_value(receipt).map_err(internal)
}

async fn resume_continuation_run(
    state: &tauri::State<'_, TauriState>,
    app: tauri::AppHandle,
    runtime: ScopedChatRuntime,
    store: Arc<TaskRuntimeStore>,
    run_id: String,
    run_state: Option<RunStateSnapshot>,
) -> Result<TaskRunResumeReceipt, IpcError> {
    let snapshot =
        run_state.ok_or_else(|| IpcError::Validation("TaskRun not found".to_string()))?;
    if snapshot.run.status != TaskRunStatus::Paused {
        return Err(IpcError::Validation(format!(
            "long-horizon run {run_id} is {}; resume requires paused",
            snapshot.run.status.as_str()
        )));
    }
    if let Some(continuation) = snapshot.continuation.as_ref() {
        if continuation
            .token_budget
            .is_some_and(|budget| continuation.tokens_used >= budget)
        {
            return Err(IpcError::Validation(
                "the TaskRun token budget is exhausted; increase or remove the budget before resume"
                    .to_string(),
            ));
        }
        if continuation
            .time_budget_seconds
            .is_some_and(|budget| continuation.time_used_seconds >= budget)
        {
            return Err(IpcError::Validation(
                "the TaskRun time budget is exhausted; increase or remove the budget before resume"
                    .to_string(),
            ));
        }
    }
    let blocker_run_id = run_id.clone();
    let blockers = task_runtime_io(&store, "load TaskRun resume blockers", move |store| {
        store.list_recovery_blockers(&blocker_run_id)
    })
    .await?;
    if !blockers.is_empty() {
        return Err(IpcError::Validation(format!(
            "run {run_id} has unresolved recovery blockers"
        )));
    }

    // Pause is durable before the cancelled finite turn necessarily releases
    // its exact driver. Do not mutate Paused -> Running until that old claim
    // has closed, otherwise an immediate resume can lose to its own old turn.
    store.wait_for_run_driver_idle(&run_id).await;
    let settled_run_id = run_id.clone();
    let snapshot = task_runtime_io(&store, "reload settled TaskRun resume", move |store| {
        store.get_run_state(&settled_run_id)
    })
    .await?
    .ok_or_else(|| IpcError::Validation("TaskRun not found after driver settlement".to_string()))?;
    validate_run_workspace(&snapshot.run, runtime.execution_scope().workspace_id())?;
    if snapshot.run.status != TaskRunStatus::Paused {
        return Err(IpcError::Validation(format!(
            "long-horizon run {run_id} became {}; resume requires paused",
            snapshot.run.status.as_str()
        )));
    }
    if snapshot
        .continuation
        .as_ref()
        .is_some_and(|continuation| continuation.active_turn.is_some())
    {
        return Err(IpcError::Validation(format!(
            "long-horizon run {run_id} still has an active RunTurn after driver settlement"
        )));
    }

    let turn_id = uuid::Uuid::new_v4().to_string();
    let conversation_id = snapshot.run.conversation_id.clone();
    let expected_resume =
        echo_agent_app_core::api::tasks::task_runtime::TaskRunResumeIdentity::capture(&snapshot);
    let lease = runtime
        .begin_turn(
            &state.app_state.session.foreground_turns,
            echo_agent_app_core::api::foreground_turn::ForegroundTurnSurface::Gui,
            &conversation_id,
            turn_id.clone(),
        )
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let pool_execution = match runtime.agent_for(&conversation_id).await {
        Ok(execution) => execution,
        Err(error) => {
            lease
                .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Failed(
                    echo_agent::error::AgentFailure::message("agent_pool", error.to_string()),
                ))
                .await
                .map_err(internal)?;
            return Err(IpcError::Validation(error.to_string()));
        }
    };
    let sink = match crate::tauri::commands::chat::tauri_scoped_chat_sink(
        app.clone(),
        &runtime,
        turn_id.clone(),
        Some(conversation_id.clone()),
        // Optional display bounds do not change the original resume admission.
        echo_agent_app_core::api::chat_preview::ChatPreviewScope::capture(
            &runtime,
            conversation_id.clone(),
        )
        .ok(),
        &lease,
    ) {
        Ok(sink) => sink,
        Err(error) => {
            lease
                .settle_after_observers(echo_agent_app_core::api::chat_driver::TurnOutcome::Failed(
                    echo_agent::error::AgentFailure::message(
                        "tool_projection_owner",
                        error.to_string(),
                    ),
                ))
                .await
                .map_err(internal)?;
            return Err(IpcError::Validation(error.to_string()));
        }
    };
    let _ = sink.on_event(
        echo_agent_app_core::api::chat_driver::ChatDriverEvent::TurnStatus {
            status: "running".to_string(),
        },
    );
    let turn = echo_agent_app_core::api::prepared_turn::PreparedUserTurn::runtime_instruction(
        format!(
            "Resume the existing TaskRun {run_id} toward its unchanged Goal. Reload the authoritative runtime projection and continue the next useful work."
        ),
    );
    let hitl_scope = echo_agent_app_core::api::hitl::HitlRequestScope {
        workspace_id: Some(runtime.execution_scope().workspace_id().to_string()),
        host_generation: Some(runtime.workspace_io_receipt().host_generation().to_string()),
        conversation_id: Some(conversation_id.clone()),
        root_turn_id: Some(turn_id.clone()),
        turn_id: Some(turn_id.clone()),
        run_id: Some(run_id.clone()),
        ..Default::default()
    };
    let hitl_provider: Arc<dyn echo_agent::human_loop::HumanLoopProvider> = Arc::new(
        crate::tauri::commands::chat::TauriHumanLoopHandler::new(
            sink.clone(),
            turn_id.clone(),
            hitl_scope.clone(),
        )
        .with_scope_resolver(crate::tauri::commands::chat::gui_hitl_scope_resolver(
            &state.app_state,
            hitl_scope,
        )),
    );
    let hitl_provider = crate::tauri::commands::chat::invocation_routed_gui_provider(
        &app,
        &state.app_state,
        &runtime,
        hitl_provider,
    );
    let resources = Arc::new(echo_agent_app_core::api::chat_resources::ChatResources {
        execution_scope: runtime.execution_scope().clone(),
        workspace_io_receipt: Some(runtime.workspace_io_receipt()),
        pool: runtime.pool(),
        store: Some(store.clone()),
        sink: sink.clone(),
        webhook_emitter: Some(state.app_state.webhook.emitter.clone()),
        conv_id: Some(conversation_id.clone()),
        root_message_id: turn_id.clone(),
        attachments: snapshot.run.attachments,
        cancel: lease.cancellation_token(),
        review_integration: runtime.review_integration(),
        memory_generation: None,
        human_loop_provider: Some(hitl_provider),
        notification_source: None,
    });
    let binding = RunTurnBinding::resume_expected_with_visibility(
        expected_resume,
        turn_id.clone(),
        TurnVisibility::Internal,
    );
    let agent = pool_execution.agent();
    let spawned_run_id = run_id.clone();
    let status_store = store;
    tokio::spawn(async move {
        lease.retain_execution(pool_execution);
        let outcome = echo_agent_app_core::api::foreground_turn::drive_foreground_chat_turn(
            lease, &agent, &turn, resources, binding,
        )
        .await;
        if let Err(error) = outcome.as_ref() {
            tracing::warn!(%error, run_id = %spawned_run_id, "long-horizon GUI resume failed");
        }
        if outcome
            .as_ref()
            .err()
            .is_some_and(|error| error.is_observation())
        {
            return;
        }
        let terminal_run_id = spawned_run_id.clone();
        let terminal_status = TaskRuntimeOperation::new(status_store)
            .run_store("load resumed TaskRun terminal", move |store| {
                store.get_run(&terminal_run_id)
            })
            .await
            .ok()
            .flatten()
            .map(|run| run.status.as_str().to_string())
            .unwrap_or_else(|| {
                outcome
                    .as_ref()
                    .map(|terminal| terminal.status().to_string())
                    .unwrap_or_else(|_| "failed".to_string())
            });
        let _ = sink.on_event(
            echo_agent_app_core::api::chat_driver::ChatDriverEvent::TurnStatus {
                status: terminal_status,
            },
        );
    });

    Ok(TaskRunResumeReceipt {
        kind: TaskRunResumeKind::ContinuationResumed,
        run_id,
        turn_id: Some(turn_id),
    })
}

/// Cancel an executing run. Cancels every in-flight subagent via the run's
/// CancellationToken and lets the executor wind down (the run ends Cancelled).
#[tauri::command]
pub async fn cancel_task_run(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    run_id: String,
) -> Result<TaskRunControlReceipt, IpcError> {
    let (_runtime, store, run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        Some(&workspace_generation),
    )
    .await?;
    let message_key = Some(run.root_message_id);
    let cancel_run_id = run_id.clone();
    let cancelled = task_runtime_io(&store, "cancel TaskRun", move |store| {
        store.request_cancel(&cancel_run_id)
    })
    .await?;
    if cancelled {
        super::chat::cancel_pending_hitl(
            &workspace_id,
            &run.conversation_id,
            message_key.as_deref(),
            "task run cancelled",
        )
        .await;
        store.wait_for_run_driver_idle(&run_id).await;
    }
    Ok(TaskRunControlReceipt {
        success: cancelled,
        run_id,
    })
}

/// Pause a running TaskRun through the same cancellation token that owns its
/// executor. Unlike cancellation, completed work remains resumable.
#[tauri::command]
pub async fn pause_task_run(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    run_id: String,
) -> Result<TaskRunControlReceipt, IpcError> {
    let (_runtime, store, run) = task_runtime_for_generation_run(
        &state.app_state,
        &workspace_id,
        &run_id,
        Some(&workspace_generation),
    )
    .await?;
    let message_key = Some(run.root_message_id);
    let pause_run_id = run_id.clone();
    let paused = task_runtime_io(&store, "pause TaskRun", move |store| {
        store.request_pause(&pause_run_id)
    })
    .await?;
    if paused {
        super::chat::cancel_pending_hitl(
            &workspace_id,
            &run.conversation_id,
            message_key.as_deref(),
            "task run paused",
        )
        .await;
    }
    Ok(TaskRunControlReceipt {
        success: paused,
        run_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identified_sql_store(
        workspace_id: &str,
    ) -> anyhow::Result<(echo_agent::sqlite::SqliteDatabase, Arc<TaskRuntimeStore>)> {
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "gui-task-runtime-fixture",
            Some(workspace_id),
        )?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            workspace_id,
        )?);
        Ok((database, store))
    }

    #[tokio::test]
    async fn gui_resume_pending_owner_rejection_keeps_foreground_nonterminal() -> anyhow::Result<()>
    {
        use echo_agent_app_core::api::chat_driver::ChatTurnError;
        use echo_agent_app_core::api::foreground_turn::{
            ForegroundTurnControl, ForegroundTurnSurface,
        };
        use echo_agent_app_core::api::tasks::task_runtime::TaskRunResumeIdentity;

        let (database, store) = identified_sql_store("test")?;
        store.create_run(
            "gui-owner",
            "test",
            "gui-conversation",
            "message",
            DomainProfile::General,
            "preserve original owner",
            "conversation_turn",
            AttendedMode::Attended,
        )?;
        store.transition_run("gui-owner", TaskRunStatus::Running)?;
        store.transition_run("gui-owner", TaskRunStatus::Paused)?;
        drop(store);
        // Seed the current row of a previously accepted physical owner. This
        // fixture reopens the SQL authority; it never appends to a retired file
        // journal and never fabricates a physical completion receipt.
        database.transaction_blocking(None, |transaction| {
            use echo_agent::sqlite::rusqlite::params;
            let content_id: String = transaction.query_row(
                "SELECT payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind='fold_residual' AND record_id='current'",
                ["gui-owner"], |row| row.get(0),
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            let (_, bytes) = echo_agent::sqlite::get_content(transaction, &content_id)?
                .ok_or_else(|| echo_agent::error::ReactError::Other("current run residual is missing".into()))?;
            let mut residual: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            let intent = serde_json::json!({
                "run_id":"gui-owner", "owner_id":"original-owner",
                "execution_id":"original-execution", "workspace_id":"test",
                "process_epoch":uuid::Uuid::new_v4().to_string(), "physical_terminal_observed":false,
            });
            let map = residual.get_mut("value").and_then(serde_json::Value::as_object_mut)
                .ok_or_else(|| echo_agent::error::ReactError::Other("current residual value is not an object".into()))?;
            map.insert("physical_owner_intents".into(), serde_json::json!({"original-owner":intent}));
            let content_id = echo_agent::sqlite::put_json(transaction, echo_agent::sqlite::CODEC_JSON, &residual)?;
            transaction.execute(
                "UPDATE echo_product_task_record SET payload_content_id=?1, status='pending' WHERE run_id=?2 AND record_kind='fold_residual' AND record_id='current'",
                params![content_id, "gui-owner"],
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "test",
        )?);
        let snapshot = store
            .get_run_state("gui-owner")?
            .ok_or_else(|| anyhow::anyhow!("original run absent"))?;
        let expected = TaskRunResumeIdentity::capture(&snapshot);
        let before = serde_json::to_value(store.get_run_state("gui-owner")?)?;
        let before_events = serde_json::to_value(store.list_events("gui-owner", 0)?)?;
        let control = ForegroundTurnControl::default();
        let lease = control.begin_scoped(
            "test",
            ForegroundTurnSurface::Gui,
            "gui-conversation",
            "resume-turn",
        )?;
        let error = store
            .resume_task_run_expected(&expected)
            .err()
            .ok_or_else(|| anyhow::anyhow!("unresolved owner unexpectedly admitted"))?;
        assert!(
            matches!(&error, echo_agent_app_core::api::tasks::task_runtime::StoreError::RecoveryBlocked { run_id, .. } if run_id == "gui-owner")
        );
        let error = ChatTurnError::from(error);
        assert!(
            matches!(&error, ChatTurnError::Observation {run_id, execution_id:None} if run_id == "gui-owner")
        );
        settle_gui_resume_error(lease, error).await?;
        assert_eq!(
            serde_json::to_value(store.get_run_state("gui-owner")?)?,
            before
        );
        assert_eq!(
            serde_json::to_value(store.list_events("gui-owner", 0)?)?,
            before_events
        );
        assert!(!store.is_run_active("gui-owner"));
        assert!(
            control
                .snapshot_scoped("test", ForegroundTurnSurface::Gui, "gui-conversation")
                .is_some(),
            "GUI launch rejection projected original pending ownership as a Failed terminal"
        );
        assert_eq!(
            store
                .get_run("gui-owner")?
                .ok_or_else(|| anyhow::anyhow!("original run disappeared"))?
                .status,
            TaskRunStatus::Paused
        );
        Ok(())
    }

    #[tokio::test]
    async fn gui_resume_ordinary_error_keeps_failed_settlement() -> anyhow::Result<()> {
        use echo_agent_app_core::api::chat_driver::{ChatTurnError, TurnOutcome};
        use echo_agent_app_core::api::foreground_turn::{
            ForegroundTurnControl, ForegroundTurnSurface,
        };
        let control = ForegroundTurnControl::default();
        let lease = control.begin_scoped(
            "test",
            ForegroundTurnSurface::Gui,
            "ordinary",
            "ordinary-resume",
        )?;
        let waiter = control.settlement_waiter_scoped(
            "test",
            ForegroundTurnSurface::Gui,
            "ordinary",
            "ordinary-resume",
        )?;
        settle_gui_resume_error(
            lease,
            ChatTurnError::Error("ordinary preparation failure".into()),
        )
        .await?;
        let result = waiter.wait().await?;
        assert!(
            matches!(result.outcome, TurnOutcome::Failed(failure) if failure.message == "ordinary preparation failure")
        );
        assert!(
            control
                .snapshot_scoped("test", ForegroundTurnSurface::Gui, "ordinary")
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn task_runtime_scope_validation_fails_closed() -> Result<(), String> {
        let (_database, store) =
            identified_sql_store("workspace-a").map_err(|error| error.to_string())?;
        validate_store_workspace(&store, "workspace-a").map_err(|error| error.to_string())?;

        let store_error = validate_store_workspace(&store, "workspace-b")
            .err()
            .ok_or_else(|| "cross-workspace store validation unexpectedly succeeded".to_string())?;
        if !matches!(store_error, IpcError::Internal(_)) {
            return Err(format!(
                "cross-workspace store validation returned the wrong error: {store_error}"
            ));
        }

        store
            .create_run(
                "scope-run",
                "workspace-a",
                "scope-conversation",
                "scope-root",
                DomainProfile::General,
                "scope validation",
                "conversation_turn",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        let run = get_scoped_run(&store, "workspace-a", "scope-run")
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "workspace A run is missing".to_string())?;
        assert_eq!(run.workspace_id, "workspace-a");

        let run_error = get_scoped_run(&store, "workspace-b", "scope-run")
            .await
            .err()
            .ok_or_else(|| "cross-workspace run validation unexpectedly succeeded".to_string())?;
        if !matches!(run_error, IpcError::Validation(_)) {
            return Err(format!(
                "cross-workspace run validation returned the wrong error: {run_error}"
            ));
        }
        Ok(())
    }
    #[tokio::test]
    async fn ordinary_readers_keep_bound_current_pages_without_a_foreground_tool_scope()
    -> anyhow::Result<()> {
        use echo_agent_app_core::api::tasks::task_runtime::agent_invocation_store::{
            AgentInvocationInput, AgentInvocationOutcome, AgentInvocationStatus,
            AgentInvocationStore, AgentSessionInput,
        };
        use echo_agent_app_core::api::tasks::task_runtime::work_arrangement::{
            WorkArrangementStore, WorkTodoInput, WorkTodoStatus,
        };
        let (database, store) = identified_sql_store("workspace-a")?;
        store.create_run(
            "ordinary-read-run",
            "workspace-a",
            "source-conversation",
            "source-root",
            DomainProfile::General,
            "ordinary inspection",
            "conversation_turn",
            AttendedMode::Attended,
        )?;
        let todos = WorkArrangementStore::bind(
            store.clone(),
            "ordinary-read-run",
            database.product_data_generation(),
        )?;
        for id in ["a", "b", "c"] {
            todos.update(
                WorkTodoInput {
                    todo_id: id.into(),
                    content: format!("工作项{id}🙂"),
                    status: WorkTodoStatus::Pending,
                },
                0,
            )?;
        }
        let page = read_work_todos(store.clone(), "ordinary-read-run", None, 2)?;
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.next_after_id.as_deref(), Some("b"));
        let tail = read_work_todos(
            store.clone(),
            "ordinary-read-run",
            page.next_after_id.as_deref(),
            2,
        )?;
        assert_eq!(tail.items.len(), 1);
        assert!(tail.next_after_id.is_none());
        assert_eq!(
            serde_json::to_value(&page)?
                .pointer("/items/0/revision")
                .and_then(serde_json::Value::as_str),
            Some("1")
        );
        assert!(read_work_todos(store.clone(), "ordinary-read-run", None, 0).is_err());
        let calls = AgentInvocationStore::bind(
            store.clone(),
            "ordinary-read-run",
            database.product_data_generation(),
        )?;
        calls.register_session(AgentSessionInput {
            session_id: "ordinary-session".into(),
            agent_id: "ordinary-session".into(),
            agent_role: "explorer".into(),
            conversation_id: "ordinary-session".into(),
        })?;
        let mut input = AgentInvocationInput {
            execution_id: "first-execution".into(),
            session_id: "ordinary-session".into(),
            parent_run_id: "ordinary-read-run".into(),
            parent_execution_id: Some("source-execution".into()),
            turn_id: "first-turn".into(),
            status: AgentInvocationStatus::Accepted,
            outcome: None,
            result: None,
        };
        let accepted = calls.record_call(input.clone(), 0)?;
        input.status = AgentInvocationStatus::Running;
        let running = calls.record_call(input.clone(), accepted.revision)?;
        input.status = AgentInvocationStatus::Settled;
        input.outcome = Some(AgentInvocationOutcome::Failed);
        calls.record_call(input, running.revision)?;
        let invocation_page = read_agent_invocations(
            store.clone(),
            "ordinary-read-run",
            Some("ordinary-session"),
            None,
            1,
        )?;
        assert_eq!(invocation_page.items.len(), 1);
        let actual = invocation_page
            .items
            .first()
            .ok_or_else(|| anyhow::anyhow!("original invocation was omitted"))?;
        assert_eq!(
            actual.invocation.outcome,
            Some(AgentInvocationOutcome::Failed)
        );
        assert_eq!(actual.invocation.status, AgentInvocationStatus::Settled);
        let target = echo_agent_app_core::api::agent_control::OrdinaryInvocationTarget {
            workspace_id: "workspace-a".into(),
            parent_run_id: "ordinary-read-run".into(),
            session_id: "ordinary-session".into(),
            execution_id: "first-execution".into(),
            scope_generation: database.product_data_generation().into(),
        };
        validate_invocation_control_scope("workspace-a", &store, &target)?;
        assert!(validate_invocation_control_scope("workspace-b", &store, &target).is_err());
        let mut stale = target;
        stale.scope_generation = "another-database-generation".into();
        assert!(validate_invocation_control_scope("workspace-a", &store, &stale).is_err());
        assert_eq!(
            calls.call("first-execution")?.map(|call| call.revision),
            running.revision.checked_add(1)
        );
        store
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "task_runtime_recovery_tests.rs"]
mod task_runtime_recovery_tests;
