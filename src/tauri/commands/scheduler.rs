//! Tauri IPC commands for scheduled tasks (cron).
//!
//! All commands operate on the framework's `SchedulerRunner` directly —
//! there is no separate `store()` accessor; the runner wraps the store
//! and exposes high-level management methods.

use crate::tauri::error::IpcError;
use crate::tauri::state::TauriState;
use echo_agent_app_core::api::scheduler::{CronTask, CronTaskStatus};

fn task_views(tasks: &[CronTask]) -> Result<serde_json::Value, IpcError> {
    let now = chrono::Utc::now();
    let views = tasks
        .iter()
        .map(|task| echo_agent_app_core::api::scheduler::management::task_view(task, now))
        .collect::<Vec<_>>();
    serde_json::to_value(views).map_err(|e| IpcError::Internal(e.to_string()))
}

/// Helper: borrow the scheduler runner from Tauri state, returning an IPC
/// error if the scheduler was never initialized.
fn get_runner(
    state: &TauriState,
) -> Result<&std::sync::Arc<echo_agent_app_core::api::scheduler::SchedulerRunner>, IpcError> {
    state
        .app_state
        .scheduler
        .runner
        .as_ref()
        .ok_or_else(|| IpcError::Internal("Scheduler not initialized".to_string()))
}

#[tauri::command]
pub async fn list_scheduler_tasks(
    state: tauri::State<'_, TauriState>,
) -> Result<serde_json::Value, IpcError> {
    let runner = get_runner(&state)?;
    let tasks = runner.list_tasks().await;
    let mut views = task_views(&tasks)?;
    if !tasks.iter().any(|t| t.last_run_at.is_some()) {
        return Ok(views);
    }
    // 限制在同一原始快照的最后 128 次触发。没有明确匹配的运行时不复用旧回执。
    let runner = runner.clone();
    let io = &state.app_state.session.product_data_io;
    let Ok(Some(recent)) = io
        .run("recent notification occurrences", move || {
            use echo_agent::scheduler::{SchedulerHistoryEvent, SchedulerOccurrenceRef};
            let first = runner.read_occurrence_history(None, Some(1)).ok()?;
            let page = if let Some(mut cursor) = first.next_cursor {
                cursor.after_sequence = cursor.snapshot_end_sequence.saturating_sub(128);
                runner
                    .read_occurrence_history(Some(cursor), Some(128))
                    .ok()?
            } else {
                first
            };
            let mut latest = std::collections::BTreeMap::new();
            for row in page.events {
                if let SchedulerHistoryEvent::Persisted { envelope, .. } = row.event {
                    let task = &envelope.payload.task;
                    if let Ok(scope) = echo_agent_app_core::api::scheduler::task_workspace_id(task)
                    {
                        latest.insert(
                            task.id.clone(),
                            (
                                scope,
                                SchedulerOccurrenceRef {
                                    task_id: task.id.clone(),
                                    definition_id: task.definition_id.clone(),
                                    occurrence_id: envelope.message_id.clone(),
                                    scheduled_at: envelope.payload.scheduled_at,
                                    trigger: envelope.payload.trigger,
                                },
                            ),
                        );
                    }
                }
            }
            Some(latest)
        })
        .await
    else {
        return Ok(views);
    };
    let mut stores = std::collections::BTreeMap::new();
    for task in &tasks {
        let Some((workspace, occurrence)) = recent.get(&task.id) else {
            continue;
        };
        if task.last_run_at.is_some()
            && task.definition_id == occurrence.definition_id
            && echo_agent_app_core::api::scheduler::task_workspace_id(task)
                .as_ref()
                .ok()
                == Some(workspace)
            && !stores.contains_key(workspace)
            && let Ok(runtime) = state.app_state.chat_runtime_for_scope(workspace).await
        {
            stores.insert(workspace.clone(), runtime.task_runtime());
        }
    }
    let Ok(lookups) = io
        .run("recent notification run identities", move || {
            recent
                .into_iter()
                .filter_map(|(id, (workspace, occurrence))| {
                    let store = stores.get(&workspace)?.as_deref()?;
                    let lookup =
                        echo_agent_app_core::api::scheduler::management::occurrence_run_view(
                            Some(store),
                            &occurrence,
                        );
                    let run = lookup.get("run")?.as_object()?;
                    Some((
                        (id, occurrence.definition_id, workspace),
                        serde_json::Value::Object(run.clone()),
                    ))
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        })
        .await
    else {
        return Ok(views);
    };
    if let Some(rows) = views.as_array_mut() {
        for (task, row) in tasks.iter().zip(rows.iter_mut()) {
            if let Ok(scope) = echo_agent_app_core::api::scheduler::task_workspace_id(task)
                && task.last_run_at.is_some()
                && let Some(run) =
                    lookups.get(&(task.id.clone(), task.definition_id.clone(), scope))
            {
                row["recent_notification_run"] = run.clone();
            }
        }
    }
    Ok(views)
}

#[tauri::command]
pub async fn add_scheduler_task(
    state: tauri::State<'_, TauriState>,
    name: String,
    cron_expr: String,
    prompt: String,
    timezone: Option<String>,
    workspace_id: Option<String>,
    notification_choice: Option<echo_agent_app_core::api::channel_runtime::NotificationChoice>,
) -> Result<serde_json::Value, IpcError> {
    let runner = get_runner(&state)?.clone();
    let workspace_id = workspace_id.unwrap_or_else(|| "global".to_string());
    state
        .app_state
        .validate_scheduler_workspace_id(&workspace_id)
        .map_err(IpcError::Validation)?;
    let mut task = CronTask::new(&name, &cron_expr, &prompt);
    if let Some(timezone) = timezone {
        task.timezone = timezone;
    }
    if !task.validate_cron() {
        return Err(IpcError::Validation("无效的 Cron 表达式".to_string()));
    }
    if !task.validate_timezone() {
        return Err(IpcError::Validation(format!(
            "无效的时区：{}",
            task.timezone
        )));
    }
    if task.next_run_after(&chrono::Utc::now()).is_none() {
        return Err(IpcError::Validation("该计划没有下一次执行时间".to_string()));
    }
    echo_agent_app_core::api::scheduler::set_task_workspace_metadata(&mut task, &workspace_id)
        .map_err(IpcError::Validation)?;
    task.status = CronTaskStatus::Disabled;
    let task_id = task.id.clone();
    runner
        .add_task(task)
        .await
        .map_err(|e| IpcError::Internal(e.to_string()))?;
    let stored = runner
        .list_tasks()
        .await
        .into_iter()
        .find(|task| task.id == task_id)
        .ok_or_else(|| IpcError::Internal("newly created scheduler task is missing".to_string()))?;
    let selection = if let Some(choice) = notification_choice {
        state
            .channel_runtime
            .selected_notification(
                stored.id.clone(),
                stored.definition_id.clone(),
                workspace_id,
                choice,
            )
            .await
    } else {
        Err("任务已保存，当前未启用。请在定时任务中设置通知渠道和接收人，再启用任务。".to_string())
    };
    let notification = match selection {
        Ok(request) => {
            state
                .app_state
                .configure_scheduler_notification(request)
                .await
        }
        Err(error) => Err(error),
    };
    let mut notification_value = None;
    let mut notification_error = None;
    match notification {
        Ok(outcome) if outcome.enabled => {
            match runner.set_status(&task_id, CronTaskStatus::Enabled).await {
                Ok(true) => notification_value = Some(outcome),
                Ok(false) => {
                    notification_value = Some(outcome);
                    notification_error =
                        Some("scheduled task disappeared before it could be enabled".to_string());
                }
                Err(error) => {
                    notification_value = Some(outcome);
                    notification_error =
                        Some(format!("scheduled task could not be enabled: {error}"));
                }
            }
        }
        Ok(outcome) => {
            notification_value = Some(outcome);
            notification_error = Some("未配置可用的 IM 通知目的地；任务保持未启用".to_string());
        }
        Err(error) => notification_error = Some(error),
    }
    let task = runner
        .list_tasks()
        .await
        .into_iter()
        .find(|task| task.id == task_id)
        .ok_or_else(|| IpcError::Internal("newly created scheduler task is missing".to_string()))?;
    Ok(serde_json::json!({
        "success": true,
        "task": echo_agent_app_core::api::scheduler::management::task_view(
            &task,
            chrono::Utc::now(),
        ),
        "notification": notification_value,
        "notification_error": notification_error,
    }))
}

#[tauri::command]
pub async fn preview_scheduler_task(
    cron_expr: String,
    timezone: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let preview = echo_agent_app_core::api::scheduler::management::preview_schedule(
        &cron_expr,
        timezone.as_deref(),
        chrono::Utc::now(),
    );
    serde_json::to_value(preview).map_err(|error| IpcError::Internal(error.to_string()))
}

#[tauri::command]
pub async fn remove_scheduler_task(
    state: tauri::State<'_, TauriState>,
    id: String,
) -> Result<serde_json::Value, IpcError> {
    let runner = get_runner(&state)?;
    match runner
        .remove_task(&id)
        .await
        .map_err(|e| IpcError::Internal(e.to_string()))?
    {
        true => Ok(serde_json::json!({"success": true})),
        false => Err(IpcError::NotFound(format!("Task '{}' not found", id))),
    }
}

#[tauri::command]
pub async fn set_scheduler_task_status(
    state: tauri::State<'_, TauriState>,
    id: String,
    status: String,
) -> Result<serde_json::Value, IpcError> {
    let runner = get_runner(&state)?;
    let s = match status.as_str() {
        "enabled" => CronTaskStatus::Enabled,
        "disabled" => CronTaskStatus::Disabled,
        _ => return Err(IpcError::Validation(format!("Invalid status: {}", status))),
    };
    if s == CronTaskStatus::Enabled {
        let task = runner
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == id)
            .ok_or_else(|| IpcError::NotFound(format!("Task '{}' not found", id)))?;
        if task.next_run().is_none() {
            return Err(IpcError::Validation(
                "该计划已到期，请先更新执行时间".into(),
            ));
        }
        if !echo_agent_app_core::api::scheduler::is_plugin_monitor_task(&task) {
            match state
                .app_state
                .describe_scheduler_notification(&task.id, &task.definition_id)
                .await
            {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(IpcError::Validation(
                        "请先配置并验证 IM 通知目的地，再启用该定时任务".to_string(),
                    ));
                }
                Err(error) => {
                    return Err(IpcError::Validation(format!(
                        "无法确认 IM 通知目的地：{error}"
                    )));
                }
            }
        }
    }
    match runner
        .set_status(&id, s)
        .await
        .map_err(|e| IpcError::Internal(e.to_string()))?
    {
        true => Ok(serde_json::json!({"success": true})),
        false => Err(IpcError::NotFound(format!("Task '{}' not found", id))),
    }
}

#[tauri::command]
pub async fn run_scheduler_task(
    state: tauri::State<'_, TauriState>,
    id: String,
) -> Result<serde_json::Value, IpcError> {
    let runner = get_runner(&state)?.clone();
    let task = runner
        .list_tasks()
        .await
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| IpcError::NotFound("任务不存在".into()))?;
    let scope = echo_agent_app_core::api::scheduler::task_workspace_id(&task)
        .map_err(IpcError::Validation)?;
    if !echo_agent_app_core::api::scheduler::is_plugin_monitor_task(&task)
        && state
            .app_state
            .describe_scheduler_notification(&task.id, &task.definition_id)
            .await
            .map_err(IpcError::Validation)?
            .is_none()
    {
        return Err(IpcError::Validation("请先配置 IM 通知目的地".into()));
    }
    let flow = state
        .app_state
        .session
        .product_data_io
        .begin_owned_flow("manual scheduler occurrence")
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let result = flow
        .run_async("execute original manual occurrence", async move {
            runner.run_once_with_receipt(&id).await
        })
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let occurrence = match &result {
        Ok(receipt) => Some(receipt.occurrence.clone()),
        Err(error) => error.occurrence.as_deref().cloned(),
    };
    let store = state
        .app_state
        .chat_runtime_for_scope(&scope)
        .await
        .ok()
        .and_then(|runtime| runtime.task_runtime());
    let response = flow
        .run("project original manual receipt", move || {
            let mut value =
                echo_agent_app_core::api::scheduler::management::manual_receipt_view(result);
            let run = occurrence.as_ref().map(|occurrence| {
                echo_agent_app_core::api::scheduler::management::occurrence_run_view(
                    store.as_deref(),
                    occurrence,
                )
            });
            if let Some(object) = value.as_object_mut() {
                object.insert("run_lookup".to_string(), serde_json::json!(run));
            }
            value
        })
        .await;
    flow.settle(response.as_ref().err().map(ToString::to_string));
    response.map_err(|error| IpcError::Internal(error.to_string()))
}

#[tauri::command]
pub async fn edit_scheduler_task(
    state: tauri::State<'_, TauriState>,
    expected: CronTask,
    edit: echo_agent::scheduler::CronTaskEdit,
) -> Result<serde_json::Value, IpcError> {
    let runner = get_runner(&state)?;
    if edit.metadata.is_some() {
        return Err(IpcError::Validation(
            "不允许修改任务工作区或内部元数据".into(),
        ));
    }
    if !echo_agent_app_core::api::scheduler::is_plugin_monitor_task(&expected)
        && expected.status == CronTaskStatus::Enabled
        && state
            .app_state
            .describe_scheduler_notification(&expected.id, &expected.definition_id)
            .await
            .map_err(IpcError::Validation)?
            .is_none()
    {
        return Err(IpcError::Validation("请先暂停任务或重新配置通知".into()));
    }
    Ok(match runner.edit_task(expected, edit).await {
        Ok(task) => serde_json::json!({
            "success": true,
            "task": echo_agent_app_core::api::scheduler::management::task_view(
                &task,
                chrono::Utc::now(),
            ),
        }),
        Err(error) => echo_agent_app_core::api::scheduler::management::edit_error_view(error),
    })
}

#[tauri::command]
pub async fn read_scheduler_history(
    state: tauri::State<'_, TauriState>,
    cursor: Option<String>,
    limit: Option<usize>,
) -> Result<serde_json::Value, IpcError> {
    let runner = get_runner(&state)?.clone();

    let cursor = match cursor
        .map(|cursor| {
            serde_json::from_str::<echo_agent::scheduler::SchedulerHistoryCursor>(&cursor)
        })
        .transpose()
    {
        Ok(cursor) => cursor,
        Err(_) => {
            return Ok(
                echo_agent_app_core::api::scheduler::management::history_error_view(
                    echo_agent::scheduler::SchedulerHistoryReadError::InvalidCursor,
                ),
            );
        }
    };
    use echo_agent_app_core::api::scheduler::{management, task_workspace_id};
    let io = &state.app_state.session.product_data_io;
    let result = io
        .run("read original scheduler history", move || {
            runner.read_occurrence_history(cursor, limit)
        })
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let page = match result {
        Ok(page) => page,
        Err(error) => return Ok(management::history_error_view(error)),
    };
    // 同一页可能包含多个工作区。只按该次触发的原定义读取，工作区丢失时保留不可用状态。
    let mut stores = std::collections::BTreeMap::new();
    for record in &page.events {
        if let echo_agent::scheduler::SchedulerHistoryEvent::Persisted { envelope, .. } =
            &record.event
            && let Ok(scope) = task_workspace_id(&envelope.payload.task)
            && !stores.contains_key(&scope)
        {
            let store = state
                .app_state
                .chat_runtime_for_scope(&scope)
                .await
                .ok()
                .and_then(|runtime| runtime.task_runtime());
            stores.insert(scope, store);
        }
    }
    io.run("project original scheduler history", move || {
        let mut runs = std::collections::BTreeMap::new();
        for record in &page.events {
            if let echo_agent::scheduler::SchedulerHistoryEvent::Persisted { envelope, .. } =
                &record.event
            {
                let task = &envelope.payload.task;
                let store = task_workspace_id(task)
                    .ok()
                    .and_then(|key| stores.get(&key))
                    .and_then(Option::as_deref);
                let occurrence = echo_agent::scheduler::SchedulerOccurrenceRef {
                    task_id: task.id.clone(),
                    definition_id: task.definition_id.clone(),
                    occurrence_id: envelope.message_id.clone(),
                    scheduled_at: envelope.payload.scheduled_at,
                    trigger: envelope.payload.trigger,
                };
                runs.insert(
                    envelope.message_id.clone(),
                    management::occurrence_run_view(store, &occurrence),
                );
            }
        }
        management::history_page_view(page, runs)
    })
    .await
    .map_err(|error| IpcError::Internal(error.to_string()))
}
