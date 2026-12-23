//! 桌面任务变更与 Agent 共用 ScheduleService。手动执行改走服务，历史沿用原 Runner。

use chrono::{DateTime, Utc};
use echo_agent::scheduler::{
    CronTaskEdit, ExpectedDefinition, SchedulerOccurrenceRef, definition_generation,
};
use echo_agent_app_core::api::scheduler::notifications::{
    SchedulerNotificationOutcome, SchedulerNotificationTarget,
};
use echo_agent_app_core::api::scheduler::{
    CreateInput, CronTask, PauseInput, ScheduleCaller, ScheduleService, ScheduleSpec,
    SelectorInput, TaskSelector, TaskSnapshot, UpdateInput, is_plugin_monitor_task, management,
    task_workspace_id,
};
use serde_json::{Value, json};

use crate::tauri::error::IpcError;
use crate::tauri::state::TauriState;

/// 05d：GUI 观察到的原任务版本。`control_revision` 是规范无符号十进制串（u64），
/// 不接受 JSON number（>2^53 会舍入）。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulerTaskVersion {
    pub task_id: String,
    pub definition_id: String,
    pub control_revision: String,
}

/// 05d：新编辑输入。与 Agent 的 UpdateInput 同形，但不含 notify/selector，
/// 也没有 metadata 入口（`deny_unknown_fields` 拒绝多余键）。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulerEditInput {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub cron_expr: Option<String>,
    pub at: Option<String>,
    pub every_minutes: Option<u64>,
    pub timezone: Option<String>,
}

fn parse_control_revision(text: &str) -> Result<u64, String> {
    if text.is_empty()
        || text.len() > 20
        || !text.bytes().all(|byte| byte.is_ascii_digit())
        || (text.len() > 1 && text.starts_with('0'))
    {
        return Err(
            "invalid_control_revision: control_revision must be a canonical unsigned decimal string"
                .into(),
        );
    }
    text.parse::<u64>()
        .map_err(|_| "invalid_control_revision: control_revision must fit in u64".to_string())
}

fn expected_definition(version: &SchedulerTaskVersion) -> Result<ExpectedDefinition, String> {
    let control_revision = parse_control_revision(&version.control_revision)?;
    if version.task_id.trim().is_empty() || version.definition_id.trim().is_empty() {
        return Err("invalid_expected_version: task and definition identity are required".into());
    }
    Ok(ExpectedDefinition {
        id: version.task_id.clone(),
        generation: version.definition_id.clone(),
        control_revision,
    })
}

/// channels 绑定路由用：版本缺失 → refresh_required；与当前 task 不等 → conflict。
pub(super) fn require_expected_version(
    task: &CronTask,
    version: Option<&SchedulerTaskVersion>,
) -> Result<ExpectedDefinition, String> {
    let Some(version) = version else {
        return Err("refresh_required: 任务版本缺失，请刷新后重试".into());
    };
    let expected = expected_definition(version)?;
    if expected.id != task.id || ExpectedDefinition::from_task(task) != expected {
        return Err("definition_conflict: 任务或控制修订已变更，请重新读取".into());
    }
    Ok(expected)
}

fn optional_schedule_spec_from_wire(
    cron_expr: Option<String>,
    at: Option<String>,
    every_minutes: Option<u64>,
) -> Result<Option<ScheduleSpec>, String> {
    let provided = usize::from(cron_expr.is_some())
        + usize::from(at.is_some())
        + usize::from(every_minutes.is_some());
    if provided > 1 {
        return Err("cron_expr, at, and every_minutes are mutually exclusive".into());
    }
    if let Some(cron_expr) = cron_expr {
        return Ok(Some(ScheduleSpec::Cron(cron_expr.trim().to_string())));
    }
    if let Some(at) = at {
        return Ok(Some(ScheduleSpec::At(at.trim().to_string())));
    }
    if let Some(minutes) = every_minutes {
        if minutes == 0 {
            return Err("every_minutes must be positive".into());
        }
        return Ok(Some(ScheduleSpec::EveryMinutes(minutes)));
    }
    Ok(None)
}

fn schedule_spec_from_wire(
    cron_expr: Option<String>,
    at: Option<String>,
    every_minutes: Option<u64>,
) -> Result<ScheduleSpec, String> {
    optional_schedule_spec_from_wire(cron_expr, at, every_minutes)?
        .ok_or_else(|| "provide exactly one of cron_expr, at, or every_minutes".to_string())
}

fn schedule_input(spec: &ScheduleSpec) -> echo_agent::scheduler::ScheduleInput<'_> {
    match spec {
        ScheduleSpec::Cron(value) => echo_agent::scheduler::ScheduleInput::Cron(value.as_str()),
        ScheduleSpec::At(value) => echo_agent::scheduler::ScheduleInput::At(value.as_str()),
        ScheduleSpec::EveryMinutes(minutes) => {
            echo_agent::scheduler::ScheduleInput::EveryMinutes(*minutes)
        }
    }
}

fn schedule_kind(task: &CronTask) -> Option<&str> {
    task.metadata
        .as_ref()
        .and_then(|metadata| metadata.get("schedule_kind"))
        .and_then(Value::as_str)
}

fn task_version_json(task: &CronTask) -> Value {
    json!({
        "task_id": task.id,
        "definition_id": definition_generation(task),
        "control_revision": task.control_revision.to_string(),
    })
}

/// 05d：列表行 = 05b 的 task_view（含 expired）+ 一次批量绑定摘要 + kind + 精确版本。
fn task_row(snapshot: &TaskSnapshot, now: DateTime<Utc>) -> Result<Value, IpcError> {
    let mut row = serde_json::to_value(management::task_view(&snapshot.task, now))
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let Some(object) = row.as_object_mut() else {
        return Err(IpcError::Internal(
            "scheduler task view must be a JSON object".into(),
        ));
    };
    object.insert("binding".to_string(), snapshot.binding.as_json());
    object.insert(
        "schedule_kind".to_string(),
        json!(schedule_kind(&snapshot.task)),
    );
    object.insert("version".to_string(), task_version_json(&snapshot.task));
    Ok(row)
}

/// 稳定分类：Tauri 返回 resolved 失败 receipt 时用它写 `cause`。
fn failure_receipt(error: &str) -> Value {
    let cause = if error.starts_with("definition_conflict:") {
        "definition_conflict"
    } else if error.starts_with("not_found:") {
        "not_found"
    } else if error.starts_with("cancelled:") {
        "cancelled"
    } else if error.starts_with("commit_outcome_unknown:") {
        "commit_outcome_unknown"
    } else if error.starts_with("configuration_conflict:") {
        "configuration_conflict"
    } else if error.starts_with("non_atomic_update:") {
        "non_atomic_update"
    } else if error.starts_with("pause_required:") {
        "pause_required"
    } else if error.starts_with("occurrence_pending:") {
        "occurrence_pending"
    } else if error.starts_with("control_conflict:") {
        "control_conflict"
    } else if error.starts_with("not_manageable:") {
        "not_manageable"
    } else if error.starts_with("refresh_required:") {
        "refresh_required"
    } else if error.starts_with("invalid_expected_version:") {
        "invalid_expected_version"
    } else if error.starts_with("invalid_control_revision:") {
        "invalid_control_revision"
    } else if error.contains("该计划已到期") {
        "expired"
    } else if error.contains("请先配置并验证 IM 通知目的地") {
        "binding_required"
    } else if error.contains("invalid cron") {
        "invalid_cron"
    } else {
        "rejected"
    };
    json!({
        "success": false,
        "cause": cause,
        "error": error,
        "task": Value::Null,
        "outcome_unknown": cause == "commit_outcome_unknown",
    })
}

struct VersionedTask {
    expected: ExpectedDefinition,
    workspace: String,
}

/// 05d：解析 caller 的精确版本，读原任务并预核（服务内还会用 `current(expected)`
/// 再核一次）。失败返回带 `refresh_required:` / `definition_conflict:` 前缀的
/// IpcError，调用方用 `failure_receipt` 转成 resolved 回执。
async fn versioned_task(
    state: &TauriState,
    id: &str,
    version: Option<&SchedulerTaskVersion>,
) -> Result<VersionedTask, IpcError> {
    let Some(version) = version else {
        return Err(IpcError::Validation(
            "refresh_required: 任务版本缺失，请刷新后重试".into(),
        ));
    };
    if version.task_id != id {
        return Err(IpcError::Validation(
            "invalid_expected_version: 任务身份与版本不一致，请重新读取".into(),
        ));
    }
    let expected = expected_definition(version).map_err(IpcError::Validation)?;
    let service = service(state)?;
    let snapshot = service
        .read_snapshot(id)
        .await
        .map_err(IpcError::Validation)?
        .ok_or_else(|| IpcError::Validation("not_found: 任务不存在或调度器不可用".into()))?;
    if ExpectedDefinition::from_task(&snapshot.task) != expected {
        return Err(IpcError::Validation(
            "definition_conflict: 任务或控制修订已变更，请重新读取".into(),
        ));
    }
    let workspace = task_workspace_id(&snapshot.task).map_err(IpcError::Validation)?;
    state
        .app_state
        .workspace_access()
        .validate_scheduler_workspace_id(&workspace)
        .map_err(IpcError::Validation)?;
    Ok(VersionedTask {
        expected,
        workspace,
    })
}

fn gui_caller(state: &TauriState, workspace_id: String) -> ScheduleCaller {
    ScheduleCaller {
        workspace_id,
        cancel: state.bridge_supervisor.cancellation_token(),
        notification_source: None,
        human_loop: None,
    }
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

fn service(state: &TauriState) -> Result<ScheduleService, IpcError> {
    ScheduleService::for_app(&state.app_state).map_err(IpcError::Validation)
}

// 旧命令只有 task_id。开始时捕获一次，异步选人后仍用这份定义和控制修订。
// 05d：channels.rs 的通知绑定仍走它；版本由 require_expected_version 再核。
pub(super) async fn managed_task(state: &TauriState, id: &str) -> Result<CronTask, IpcError> {
    let task = get_runner(state)?
        .list_tasks()
        .await
        .into_iter()
        .find(|task| task.id == id && !is_plugin_monitor_task(task))
        .ok_or_else(|| IpcError::NotFound("任务不存在或不属于普通定时任务".into()))?;
    let workspace = task_workspace_id(&task).map_err(IpcError::Validation)?;
    state
        .app_state
        .workspace_access()
        .validate_scheduler_workspace_id(&workspace)
        .map_err(IpcError::Validation)?;
    Ok(task)
}

// ── 05d：最近一次通知只能关联「当前定义版本」的 occurrence ─────────────────────

#[derive(Clone)]
struct RecentNotification {
    workspace: String,
    occurrence: SchedulerOccurrenceRef,
}

/// 当前任务 definition 与 occurrence 原版本一致、且工作区相同，才可作为最近投递。
fn occurrence_is_current(
    task: &CronTask,
    occurrence: &SchedulerOccurrenceRef,
    workspace: &str,
) -> bool {
    task.last_run_at.is_some()
        && task_workspace_id(task).as_deref() == Ok(workspace)
        && definition_generation(task) == occurrence.definition_id
}

async fn recent_notifications(
    state: &TauriState,
    tasks: &[CronTask],
) -> Option<std::collections::BTreeMap<String, RecentNotification>> {
    use echo_agent::scheduler::SchedulerHistoryEvent;
    let runner = get_runner(state).ok()?.clone();
    let io = &state.app_state.session.product_data_io;
    let Ok(Some(mut latest)) = io
        .run("recent notification occurrences", move || {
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
                    if let Ok(workspace) = task_workspace_id(task) {
                        latest.insert(
                            task.id.clone(),
                            RecentNotification {
                                workspace,
                                occurrence: SchedulerOccurrenceRef {
                                    task_id: task.id.clone(),
                                    definition_id: definition_generation(task),
                                    occurrence_id: envelope.message_id.clone(),
                                    scheduled_at: envelope.payload.scheduled_at,
                                    trigger: envelope.payload.trigger,
                                },
                            },
                        );
                    }
                }
            }
            Some(latest)
        })
        .await
    else {
        return None;
    };
    latest.retain(|task_id, entry| {
        tasks.iter().any(|task| {
            task.id.as_str() == task_id.as_str()
                && occurrence_is_current(task, &entry.occurrence, &entry.workspace)
        })
    });
    Some(latest)
}

async fn attach_recent_notifications(
    state: &TauriState,
    tasks: &[CronTask],
    rows: &mut [Value],
    recent: &std::collections::BTreeMap<String, RecentNotification>,
) {
    let mut stores = std::collections::BTreeMap::new();
    for entry in recent.values() {
        if stores.contains_key(&entry.workspace) {
            continue;
        }
        let store = state
            .app_state
            .workspace_access()
            .chat_runtime_for_scope(&entry.workspace)
            .await
            .ok()
            .and_then(|runtime| runtime.task_runtime());
        stores.insert(entry.workspace.clone(), store);
    }
    let io = &state.app_state.session.product_data_io;
    let entries = recent
        .iter()
        .map(|(task_id, entry)| (task_id.clone(), entry.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let Ok(lookups) = io
        .run("recent notification run identities", move || {
            entries
                .iter()
                .filter_map(|(task_id, entry)| {
                    let store = stores.get(&entry.workspace)?.as_deref()?;
                    let lookup = management::occurrence_run_view(Some(store), &entry.occurrence);
                    let run = lookup.get("run")?.as_object()?;
                    Some((
                        (
                            task_id.clone(),
                            entry.occurrence.definition_id.clone(),
                            entry.workspace.clone(),
                        ),
                        Value::Object(run.clone()),
                    ))
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        })
        .await
    else {
        return;
    };
    for (task, row) in tasks.iter().zip(rows.iter_mut()) {
        let Some(entry) = recent.get(&task.id) else {
            continue;
        };
        if !occurrence_is_current(task, &entry.occurrence, &entry.workspace) {
            continue;
        }
        if let Some(run) = lookups.get(&(
            task.id.clone(),
            entry.occurrence.definition_id.clone(),
            entry.workspace.clone(),
        )) {
            row["recent_notification_run"] = run.clone();
            if let Ok(occurrence) = serde_json::to_value(&entry.occurrence) {
                row["recent_notification_occurrence"] = occurrence;
            }
        }
    }
}

#[tauri::command]
pub async fn list_scheduler_tasks(state: tauri::State<'_, TauriState>) -> Result<Value, IpcError> {
    let service = service(&state)?;
    let snapshots = service.list_task_snapshots().await;
    let now = Utc::now();
    let mut rows = snapshots
        .iter()
        .map(|snapshot| task_row(snapshot, now))
        .collect::<Result<Vec<_>, IpcError>>()?;
    let tasks = snapshots
        .into_iter()
        .map(|snapshot| snapshot.task)
        .collect::<Vec<_>>();
    if tasks.iter().any(|task| task.last_run_at.is_some())
        && let Some(recent) = recent_notifications(&state, &tasks).await
    {
        attach_recent_notifications(&state, &tasks, &mut rows, &recent).await;
    }
    Ok(Value::Array(rows))
}

// GUI 创建参数就是原 IPC 的参数面；从旧 cronExpr 扩展 at/every_minutes 后超过 7 个。
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn add_scheduler_task(
    state: tauri::State<'_, TauriState>,
    name: String,
    cron_expr: Option<String>,
    prompt: String,
    timezone: Option<String>,
    workspace_id: Option<String>,
    notification_choice: Option<echo_agent_app_core::api::channel_runtime::NotificationChoice>,
    at: Option<String>,
    every_minutes: Option<u64>,
) -> Result<Value, IpcError> {
    let workspace_id = workspace_id.unwrap_or_else(|| "global".to_string());
    state
        .app_state
        .workspace_access()
        .validate_scheduler_workspace_id(&workspace_id)
        .map_err(IpcError::Validation)?;
    let spec =
        schedule_spec_from_wire(cron_expr, at, every_minutes).map_err(IpcError::Validation)?;
    let service = service(&state)?;
    let caller = gui_caller(&state, workspace_id.clone());
    let input = CreateInput {
        name,
        prompt,
        spec,
        timezone,
        notify: Some(SchedulerNotificationTarget::None),
        notify_recipient: None,
        notify_group: None,
    };
    let created = service
        .create_schedule(input, &caller)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let task_id = created
        .data
        .as_ref()
        .and_then(|data| data.get("task"))
        .and_then(|task| task.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| IpcError::Internal("任务已创建但回执缺少任务标识，请刷新后核对".into()))?;
    let mut snapshot = match service.read_snapshot(&task_id).await {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            return Err(IpcError::Internal(format!(
                "已提交任务 {task_id}，无法确认原定义，请重新读取，勿重复创建"
            )));
        }
        Err(error) => return Err(IpcError::Internal(error)),
    };
    let mut notification_value: Option<SchedulerNotificationOutcome> = None;
    let mut notification_error = if notification_choice.is_some() {
        None
    } else {
        Some("任务已保存，当前未启用。请在定时任务中设置通知渠道和接收人，再启用任务。".to_string())
    };
    if let Some(choice) = notification_choice {
        let selected = state
            .channel_runtime
            .selected_notification(
                snapshot.task.id.clone(),
                snapshot.task.definition_id.clone(),
                workspace_id.clone(),
                choice,
            )
            .await;
        match selected {
            Ok(request) => match service.configure_created(&snapshot.task, request).await {
                Ok(outcome) => {
                    if outcome.enabled {
                        notification_value = Some(outcome);
                    } else {
                        notification_error =
                            Some("未配置可用的 IM 通知目的地，任务保持暂停".to_string());
                        notification_value = Some(outcome);
                    }
                }
                Err(error) => notification_error = Some(error),
            },
            Err(error) => notification_error = Some(error),
        }
        if let Ok(Some(refreshed)) = service.read_snapshot(&task_id).await {
            snapshot = refreshed;
        }
    }
    let row = task_row(&snapshot, Utc::now())?;
    Ok(json!({
        "success": true,
        "task": row,
        "notification": notification_value,
        "notification_error": notification_error,
    }))
}

#[tauri::command]
pub async fn preview_scheduler_task(
    cron_expr: Option<String>,
    timezone: Option<String>,
    at: Option<String>,
    every_minutes: Option<u64>,
) -> Result<Value, IpcError> {
    let spec =
        schedule_spec_from_wire(cron_expr, at, every_minutes).map_err(IpcError::Validation)?;
    let timezone = timezone.unwrap_or_else(|| "local".to_string());
    let preview = management::preview_input(schedule_input(&spec), &timezone, Utc::now());
    serde_json::to_value(preview).map_err(|error| IpcError::Internal(error.to_string()))
}

#[tauri::command]
pub async fn remove_scheduler_task(
    state: tauri::State<'_, TauriState>,
    id: String,
    expected_version: Option<SchedulerTaskVersion>,
) -> Result<Value, IpcError> {
    let guard = match versioned_task(&state, &id, expected_version.as_ref()).await {
        Ok(guard) => guard,
        Err(error) => return Ok(failure_receipt(&error.to_string())),
    };
    let service = service(&state)?;
    let caller = gui_caller(&state, guard.workspace.clone());
    match service
        .delete_schedule(
            SelectorInput {
                selector: TaskSelector::Id(id),
                expected: Some(guard.expected),
            },
            &caller,
        )
        .await
    {
        Ok(_) => Ok(json!({"success": true})),
        Err(error) => Ok(failure_receipt(&error.to_string())),
    }
}

#[tauri::command]
pub async fn set_scheduler_task_status(
    state: tauri::State<'_, TauriState>,
    id: String,
    status: String,
    expected_version: Option<SchedulerTaskVersion>,
) -> Result<Value, IpcError> {
    let enabled = match status.as_str() {
        "enabled" => true,
        "disabled" => false,
        _ => return Err(IpcError::Validation(format!("Invalid status: {status}"))),
    };
    let guard = match versioned_task(&state, &id, expected_version.as_ref()).await {
        Ok(guard) => guard,
        Err(error) => return Ok(failure_receipt(&error.to_string())),
    };
    let service = service(&state)?;
    let caller = gui_caller(&state, guard.workspace.clone());
    let input = PauseInput {
        selector: TaskSelector::Id(id.clone()),
        paused: !enabled,
        expected: Some(guard.expected),
    };
    match service.set_paused(input, &caller).await {
        Ok(_) => {
            let snapshot = match service.read_snapshot(&id).await {
                Ok(Some(snapshot)) => snapshot,
                Ok(None) => return Ok(json!({"success": true, "task": null})),
                Err(error) => return Err(IpcError::Internal(error)),
            };
            let row = task_row(&snapshot, Utc::now())?;
            Ok(json!({"success": true, "task": row}))
        }
        Err(error) => Ok(failure_receipt(&error.to_string())),
    }
}

#[tauri::command]
pub async fn run_scheduler_task(
    state: tauri::State<'_, TauriState>,
    id: String,
    expected_version: Option<SchedulerTaskVersion>,
) -> Result<Value, IpcError> {
    let guard = match versioned_task(&state, &id, expected_version.as_ref()).await {
        Ok(guard) => guard,
        Err(error) => return Ok(failure_receipt(&error.to_string())),
    };
    let service = service(&state)?;
    let caller = gui_caller(&state, guard.workspace.clone());
    let flow = state
        .app_state
        .session
        .product_data_io
        .begin_owned_flow("manual scheduler occurrence")
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    let expected_for_run = guard.expected.clone();
    let result = flow
        .run_async("execute original manual occurrence", async move {
            service
                .run_schedule(
                    SelectorInput {
                        selector: TaskSelector::Id(id),
                        expected: Some(expected_for_run),
                    },
                    &caller,
                )
                .await
        })
        .await
        .map_err(|error| IpcError::Internal(error.to_string()))?;
    match result {
        Ok(tool) => {
            let mut receipt = tool
                .data
                .as_ref()
                .and_then(|data| data.get("receipt"))
                .cloned()
                .unwrap_or(Value::Null);
            if let Some(object) = receipt.as_object_mut() {
                let occurrence = object
                    .get("occurrence")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<SchedulerOccurrenceRef>(value).ok());
                let store = state
                    .app_state
                    .workspace_access()
                    .chat_runtime_for_scope(&guard.workspace)
                    .await
                    .ok()
                    .and_then(|runtime| runtime.task_runtime());
                if let Some(occurrence) = occurrence.as_ref() {
                    object.insert(
                        "run_lookup".to_string(),
                        management::occurrence_run_view(store.as_deref(), occurrence),
                    );
                }
            }
            Ok(receipt)
        }
        Err(error) => Ok(failure_receipt(&error.to_string())),
    }
}

#[tauri::command]
pub async fn edit_scheduler_task(
    state: tauri::State<'_, TauriState>,
    expected: Option<CronTask>,
    edit: Option<CronTaskEdit>,
    expected_version: Option<SchedulerTaskVersion>,
    update: Option<SchedulerEditInput>,
) -> Result<Value, IpcError> {
    let legacy = expected.is_some() || edit.is_some();
    let exact = expected_version.is_some() || update.is_some();
    if legacy && exact {
        return Err(IpcError::Validation(
            "edit_scheduler_task accepts either expected_version+update or expected+edit".into(),
        ));
    }
    if exact {
        let (Some(expected_version), Some(update)) = (expected_version, update) else {
            return Err(IpcError::Validation(
                "edit_scheduler_task requires both expected_version and update".into(),
            ));
        };
        return edit_exact(&state, &expected_version, update).await;
    }
    if legacy {
        let (Some(expected), Some(edit)) = (expected, edit) else {
            return Err(IpcError::Validation(
                "edit_scheduler_task requires both expected and edit".into(),
            ));
        };
        return edit_legacy(&state, &expected, edit).await;
    }
    Err(IpcError::Validation(
        "edit_scheduler_task requires expected_version and update".into(),
    ))
}

async fn edit_exact(
    state: &TauriState,
    version: &SchedulerTaskVersion,
    update: SchedulerEditInput,
) -> Result<Value, IpcError> {
    let guard = match versioned_task(state, &version.task_id, Some(version)).await {
        Ok(guard) => guard,
        Err(error) => return Ok(failure_receipt(&error.to_string())),
    };
    let spec =
        match optional_schedule_spec_from_wire(update.cron_expr, update.at, update.every_minutes) {
            Ok(spec) => spec,
            Err(error) => return Ok(failure_receipt(&format!("rejected: {error}"))),
        };
    let service = service(state)?;
    let caller = gui_caller(state, guard.workspace.clone());
    let input = UpdateInput {
        selector: TaskSelector::Id(version.task_id.clone()),
        name: update.name,
        prompt: update.prompt,
        spec,
        timezone: update.timezone,
        notify: None,
        notify_recipient: None,
        notify_group: None,
        expected: Some(guard.expected),
    };
    match service.update_schedule(input, &caller).await {
        Ok(_) => match service.read_snapshot(&version.task_id).await {
            Ok(Some(snapshot)) => {
                let row = task_row(&snapshot, Utc::now())?;
                Ok(json!({"success": true, "task": row}))
            }
            Ok(None) => Ok(json!({"success": true, "task": null})),
            Err(error) => Err(IpcError::Internal(error)),
        },
        Err(error) => Ok(failure_receipt(&error.to_string())),
    }
}

async fn edit_legacy(
    state: &TauriState,
    expected: &CronTask,
    edit: CronTaskEdit,
) -> Result<Value, IpcError> {
    if edit.metadata.is_some() {
        return Err(IpcError::Validation(
            "不允许修改任务工作区或内部元数据".into(),
        ));
    }
    let service = service(state)?;
    match service.edit_definition(expected, edit).await {
        Ok(task) => match service.read_snapshot(&task.id).await {
            Ok(Some(snapshot)) => {
                let row = task_row(&snapshot, Utc::now())?;
                Ok(json!({"success": true, "task": row}))
            }
            Ok(None) => Ok(json!({"success": true, "task": null})),
            Err(error) => Err(IpcError::Internal(error)),
        },
        Err(error) => Ok(management::edit_error_view(error)),
    }
}

#[tauri::command]
pub async fn read_scheduler_history(
    state: tauri::State<'_, TauriState>,
    cursor: Option<String>,
    limit: Option<usize>,
) -> Result<Value, IpcError> {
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
                .workspace_access()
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

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::scheduler::SchedulerTrigger;
    use echo_agent_app_core::api::scheduler::CronTaskStatus;
    use echo_agent_app_core::api::scheduler::notifications::BindingSummary;

    fn sample_task(id: &str) -> CronTask {
        let mut task = CronTask::new("任务", "0 9 * * *", "prompt");
        task.id = id.to_string();
        task.definition_id = "definition-1".to_string();
        task.control_revision = 7;
        task.status = CronTaskStatus::Disabled;
        task.metadata = Some(json!({
            "workspace_id": "project-a",
            "schedule_kind": "interval",
        }));
        task
    }

    fn occurrence(definition_id: &str) -> SchedulerOccurrenceRef {
        SchedulerOccurrenceRef {
            task_id: "task-a".into(),
            definition_id: definition_id.into(),
            occurrence_id: "occurrence-1".into(),
            scheduled_at: DateTime::parse_from_rfc3339("2026-12-19T00:00:00Z")
                .map(|value| value.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            trigger: SchedulerTrigger::Scheduled,
        }
    }

    #[test]
    fn exact_control_revision_accepts_only_canonical_u64_strings() {
        assert_eq!(parse_control_revision("0").ok(), Some(0));
        assert_eq!(
            parse_control_revision("9007199254740993").ok(),
            Some(9_007_199_254_740_993)
        );
        assert_eq!(
            parse_control_revision("18446744073709551615").ok(),
            Some(u64::MAX)
        );
        for invalid in [
            "",
            "00",
            "01",
            "+1",
            "-1",
            "1.0",
            "1e2",
            " 1",
            "1 ",
            "18446744073709551616",
            "1844674407370955161a",
        ] {
            assert!(
                parse_control_revision(invalid).is_err(),
                "accepted invalid revision {invalid:?}"
            );
        }
    }

    #[test]
    fn task_row_carries_exact_version_batch_binding_expiry_and_kind() -> anyhow::Result<()> {
        let mut task = sample_task("task-a");
        task.control_revision = u64::MAX;
        let snapshot = TaskSnapshot {
            task,
            binding: BindingSummary::bound("个人微信"),
        };
        let row = task_row(&snapshot, Utc::now())?;
        assert_eq!(row["version"]["task_id"], json!("task-a"));
        assert_eq!(row["version"]["definition_id"], json!("definition-1"));
        assert_eq!(
            row["version"]["control_revision"],
            json!("18446744073709551615")
        );
        assert_eq!(row["schedule_kind"], json!("interval"));
        assert_eq!(row["binding"]["state"], json!("bound"));
        assert_eq!(row["binding"]["description"], json!("个人微信"));
        assert_eq!(row["expired"], json!(false));
        assert_eq!(row["workspace_id"], json!("project-a"));

        let unbound = TaskSnapshot {
            task: sample_task("task-b"),
            binding: BindingSummary::unbound(),
        };
        let unbound_row = task_row(&unbound, Utc::now())?;
        assert_eq!(unbound_row["binding"]["state"], json!("unbound"));
        // 没有 schedule_kind metadata 的旧任务保留 null，不猜 kind。
        let mut legacy = sample_task("task-c");
        legacy.metadata = Some(json!({"workspace_id": "project-a"}));
        let legacy_row = task_row(
            &TaskSnapshot {
                task: legacy,
                binding: BindingSummary::unbound(),
            },
            Utc::now(),
        )?;
        assert_eq!(legacy_row["schedule_kind"], Value::Null);
        Ok(())
    }

    #[test]
    fn edit_input_maps_typed_specs_and_rejects_metadata() {
        let at = optional_schedule_spec_from_wire(None, Some("2099-01-12T15:30".into()), None)
            .unwrap_or(None);
        assert!(matches!(at, Some(ScheduleSpec::At(ref value)) if value == "2099-01-12T15:30"));
        let interval = optional_schedule_spec_from_wire(None, None, Some(30)).unwrap_or(None);
        assert!(matches!(interval, Some(ScheduleSpec::EveryMinutes(30))));
        assert_eq!(
            optional_schedule_spec_from_wire(None, None, None).unwrap_or(None),
            None
        );
        assert!(
            optional_schedule_spec_from_wire(
                Some("0 9 * * *".into()),
                Some("2099-01-12T15:30".into()),
                None
            )
            .is_err()
        );
        assert!(schedule_spec_from_wire(None, None, None).is_err());
        assert!(
            serde_json::from_value::<SchedulerEditInput>(json!({
                "name": "新名称",
                "metadata": {"workspace_id": "other"},
            }))
            .is_err()
        );
        let parsed: SchedulerEditInput = serde_json::from_value(json!({
            "timezone": "+08:00",
            "at": "2099-01-12T15:30",
        }))
        .unwrap_or(SchedulerEditInput {
            name: None,
            prompt: None,
            cron_expr: None,
            at: None,
            every_minutes: None,
            timezone: None,
        });
        assert_eq!(parsed.timezone.as_deref(), Some("+08:00"));
        assert_eq!(parsed.cron_expr, None);
    }

    #[test]
    fn missing_expected_version_requires_refresh_and_stale_versions_conflict() {
        let task = sample_task("task-a");
        let version = SchedulerTaskVersion {
            task_id: task.id.clone(),
            definition_id: "definition-1".into(),
            control_revision: "7".into(),
        };
        assert!(require_expected_version(&task, Some(&version)).is_ok());
        let absent = require_expected_version(&task, None).unwrap_err();
        assert!(absent.starts_with("refresh_required:"), "{absent}");
        let stale = SchedulerTaskVersion {
            control_revision: "6".into(),
            ..version.clone()
        };
        assert!(
            require_expected_version(&task, Some(&stale))
                .unwrap_err()
                .starts_with("definition_conflict:")
        );
        let wrong_task = SchedulerTaskVersion {
            task_id: "task-b".into(),
            ..version
        };
        assert!(
            require_expected_version(&task, Some(&wrong_task))
                .unwrap_err()
                .starts_with("definition_conflict:")
        );
    }

    #[test]
    fn failure_receipt_maps_stable_causes() {
        assert_eq!(
            failure_receipt("definition_conflict: x")["cause"],
            json!("definition_conflict")
        );
        let unknown = failure_receipt("commit_outcome_unknown: x");
        assert_eq!(unknown["cause"], json!("commit_outcome_unknown"));
        assert_eq!(unknown["outcome_unknown"], json!(true));
        assert_eq!(
            failure_receipt("该计划已到期，请先更新执行时间")["cause"],
            json!("expired")
        );
        assert_eq!(
            failure_receipt("refresh_required: 任务版本缺失")["cause"],
            json!("refresh_required")
        );
        assert_eq!(
            failure_receipt("请先配置并验证 IM 通知目的地")["cause"],
            json!("binding_required")
        );
    }

    #[test]
    fn recent_notification_requires_the_current_definition_version() {
        let mut task = sample_task("task-a");
        task.last_run_at = Some("2026-12-19T00:00:00Z".into());
        let stale = occurrence("definition-old");
        assert!(!occurrence_is_current(&task, &stale, "project-a"));
        let current = occurrence("definition-1");
        assert!(occurrence_is_current(&task, &current, "project-a"));
        assert!(!occurrence_is_current(&task, &current, "other-workspace"));
        let mut never_run = task.clone();
        never_run.last_run_at = None;
        assert!(!occurrence_is_current(&never_run, &current, "project-a"));
    }

    #[test]
    fn list_rows_keep_original_workspace_and_revision_without_plugin_monitors() -> anyhow::Result<()>
    {
        let mut task = CronTask::new("任务", "0 9 * * *", "test");
        task.control_revision = 17;
        task.status = CronTaskStatus::Disabled;
        task.definition_id = "definition-17".into();
        echo_agent_app_core::api::scheduler::set_task_workspace_metadata(&mut task, "project-a")
            .map_err(anyhow::Error::msg)?;
        let snapshot = TaskSnapshot {
            task,
            binding: BindingSummary::unbound(),
        };
        let row = task_row(&snapshot, Utc::now())?;
        assert_eq!(row["workspace_id"], json!("project-a"));
        assert_eq!(row["control_revision"], json!(17));
        assert_eq!(row["version"]["control_revision"], json!("17"));
        assert_eq!(row["status"], json!("disabled"));
        assert_eq!(row["version"]["definition_id"], json!("definition-17"));
        Ok(())
    }
}
