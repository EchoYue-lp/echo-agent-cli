//! Model-facing scheduled-task tools.
//!
//! These tools are an adapter over the original framework scheduler runner,
//! the product notification owner and the current ChatResources. They never
//! own a second scheduler, delivery queue or TaskRun.

mod selection;
use super::notifications::NotificationRecipients;
use std::sync::{Arc, Weak};

use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, Datelike, Local, NaiveDateTime, Timelike, Utc};
use echo_agent::scheduler::SchedulerEditError;
use echo_agent::tools::{Tool, ToolContext, ToolParameters, ToolResult};
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::management::{self, SchedulerTaskView, TaskTimezone, parse_timezone};
use super::notifications::{
    SchedulerNotificationOutcome, SchedulerNotificationRequest, SchedulerNotificationTarget,
};
use super::{
    CronTask, CronTaskStatus, SchedulerRunner, is_plugin_monitor_task, set_task_workspace_metadata,
};
use crate::chat_resources::{ChatResources, current_chat_resources};
use crate::scheduler::task_workspace_id;
use crate::state::AppState;

/// Names included in Echo's first-turn scheduler tool surface.
pub(crate) const SCHEDULE_TOOL_NAMES: &[&str] = &[
    "schedule_create",
    "schedule_list",
    "schedule_update",
    "schedule_pause",
    "schedule_delete",
    "schedule_run",
];

/// Product-owned notification binding operations used by the tools.
///
/// The production implementation is a weak AppState bridge; tests can provide
/// an explicit in-memory implementation without constructing Channels.
pub(crate) trait SchedulerNotificationPort: Send + Sync {
    fn recipients<'a>(
        &'a self,
        workspace: &'a str,
    ) -> BoxFuture<'a, Result<NotificationRecipients, String>>;
    fn configure<'a>(
        &'a self,
        request: SchedulerNotificationRequest,
    ) -> BoxFuture<'a, std::result::Result<SchedulerNotificationOutcome, String>>;

    fn describe<'a>(
        &'a self,
        task_id: &'a str,
        definition_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<Option<String>, String>>;
}

impl SchedulerNotificationPort for Weak<AppState> {
    fn recipients<'a>(
        &'a self,
        workspace: &'a str,
    ) -> BoxFuture<'a, Result<NotificationRecipients, String>> {
        Box::pin(async move {
            #[cfg(feature = "channels")]
            {
                self.upgrade()
                    .ok_or("应用不可用")?
                    .scheduler
                    .weixin_notifications
                    .notification_recipients(workspace)
                    .await
            }
            #[cfg(not(feature = "channels"))]
            {
                let _ = workspace;
                Err("未启用 IM 渠道".into())
            }
        })
    }
    fn configure<'a>(
        &'a self,
        request: SchedulerNotificationRequest,
    ) -> BoxFuture<'a, std::result::Result<SchedulerNotificationOutcome, String>> {
        Box::pin(async move {
            let state = self
                .upgrade()
                .ok_or_else(|| "application owner is unavailable".to_string())?;
            state.configure_scheduler_notification(request).await
        })
    }

    fn describe<'a>(
        &'a self,
        task_id: &'a str,
        definition_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<Option<String>, String>> {
        Box::pin(async move {
            let state = self
                .upgrade()
                .ok_or_else(|| "application owner is unavailable".to_string())?;
            state
                .describe_scheduler_notification(task_id, definition_id)
                .await
        })
    }
}

pub(crate) struct SchedulerToolService {
    runner: Arc<SchedulerRunner>,
    notifications: Arc<dyn SchedulerNotificationPort>,
}

impl SchedulerToolService {
    pub(crate) fn new(
        runner: Arc<SchedulerRunner>,
        notifications: Arc<dyn SchedulerNotificationPort>,
    ) -> Self {
        Self {
            runner,
            notifications,
        }
    }

    async fn task_by_id(&self, id: &str) -> Result<CronTask> {
        self.runner
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == id)
            .ok_or_else(|| anyhow!("scheduled task '{id}' no longer exists"))
    }

    async fn find_task(
        &self,
        params: &ToolParameters,
        resources: &ChatResources,
    ) -> Result<CronTask> {
        let id = optional_text(params, "id");
        let name = optional_text(params, "task_name");
        let tasks = self
            .runner
            .list_tasks()
            .await
            .into_iter()
            .filter(|task| {
                !is_plugin_monitor_task(task)
                    && task_workspace_id(task).as_deref()
                        == Ok(resources.execution_scope.workspace_id())
            })
            .collect::<Vec<_>>();
        if let Some(id) = id {
            return tasks
                .into_iter()
                .find(|task| task.id == id)
                .ok_or_else(|| anyhow!("scheduled task '{id}' no longer exists"));
        }
        if let Some(name) = name {
            let matches = tasks
                .into_iter()
                .filter(|task| task.name == name)
                .collect::<Vec<_>>();
            if matches.len() == 1 {
                return matches
                    .into_iter()
                    .next()
                    .ok_or_else(|| anyhow!("scheduled task '{name}' is unavailable"));
            }
            if matches.is_empty() {
                bail!("no scheduled task is named '{name}'");
            }
            let ids = matches
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!("multiple scheduled tasks are named '{name}' ({ids}); use the task id");
        }
        bail!("task id or task_name is required")
    }

    async fn notification_request(
        &self,
        task: &CronTask,
        resources: &ChatResources,
        destination: selection::Destination,
    ) -> Result<SchedulerNotificationRequest> {
        if task.definition_id.trim().is_empty() {
            bail!("scheduled task has no current definition identity");
        }
        let workspace_id = resources.execution_scope.workspace_id().to_owned();
        let current = task_workspace_id(task).map_err(anyhow::Error::msg)?;
        if current != workspace_id {
            bail!(
                "scheduled task belongs to workspace '{current}', not the current workspace '{workspace_id}'"
            );
        }
        Ok(SchedulerNotificationRequest {
            task_id: task.id.clone(),
            definition_id: task.definition_id.clone(),
            workspace_id,
            expected_revision: destination.revision,
            target: destination.target,
            source: destination.source,
            wecom_target: None,
        })
    }

    async fn create(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> Result<ToolResult> {
        let name = required_text(&params, "name")?;
        let prompt = required_text(&params, "prompt")?;
        let ScheduleSpec::Replace {
            cron_expr,
            timezone,
            kind,
        } = schedule_spec(&params, None)?
        else {
            bail!("provide exactly one of cron_expr, at, or every_minutes");
        };
        let target = parse_notify(&params)?;
        let mut task = CronTask::new(&name, &cron_expr, &prompt);
        task.timezone = timezone.clone();
        task.status = CronTaskStatus::Disabled;
        validate_schedule(&cron_expr, &timezone)?;
        let workspace_id = resources.execution_scope.workspace_id().to_owned();
        set_task_workspace_metadata(&mut task, &workspace_id).map_err(anyhow::Error::msg)?;
        set_schedule_kind(&mut task, kind)?;
        let selection = Box::pin(self.resolve_destination(&task, resources, &params, target)).await;
        if resources.cancel.is_cancelled() {
            bail!("任务操作已取消")
        }
        let task_id = task.id.clone();
        self.runner
            .add_task(task)
            .await
            .map_err(|error| anyhow!("create scheduled task: {error}"))?;
        let stored = self.task_by_id(&task_id).await?;
        let destination = match selection {
            Ok(d) if d.target != SchedulerNotificationTarget::None => d,
            other => {
                let reason = other
                    .err()
                    .unwrap_or_else(|| "已选择稍后手动设置通知".into());
                return Ok(tool_task_result(
                    &stored,
                    None,
                    Some(reason),
                    "任务已保存，尚未启用。请在设置 → 定时任务中选择通知渠道和接收人，再启用任务。不要重建任务或自行选择接收人。",
                ));
            }
        };
        let request = match self
            .notification_request(&stored, resources, destination)
            .await
        {
            Ok(request) => request,
            Err(error) => {
                return Ok(tool_task_result(
                    &self.task_by_id(&task_id).await?,
                    None,
                    Some(error.to_string()),
                    "任务已创建但保持未启用：无法解析通知目的地。",
                ));
            }
        };
        let notification = self.notifications.configure(request).await;
        let (notification_value, notification_error) = match notification {
            Ok(outcome) => {
                if outcome.enabled {
                    match self
                        .runner
                        .set_status(&task_id, CronTaskStatus::Enabled)
                        .await
                    {
                        Ok(true) => (Some(outcome), None),
                        Ok(false) => (
                            Some(outcome),
                            Some("scheduled task disappeared before enabling".to_string()),
                        ),
                        Err(error) => (
                            Some(outcome),
                            Some(format!("scheduled task could not be enabled: {error}")),
                        ),
                    }
                } else {
                    (
                        Some(outcome),
                        Some("未配置可用的 IM 通知目的地；任务保持未启用".to_string()),
                    )
                }
            }
            Err(error) => (None, Some(error)),
        };
        let current = self.task_by_id(&task_id).await?;
        let message = if notification_error.is_none() {
            "任务已创建并启用，已绑定 IM 通知。"
        } else {
            "任务已创建但保持未启用；请根据 notification_error 提示用户配置 IM 通知。"
        };
        Ok(tool_task_result(
            &current,
            notification_value,
            notification_error,
            message,
        ))
    }

    async fn list(&self, resources: &ChatResources) -> Result<ToolResult> {
        let tasks = self
            .runner
            .list_tasks()
            .await
            .into_iter()
            .filter(|task| {
                !is_plugin_monitor_task(task)
                    && task_workspace_id(task).as_deref()
                        == Ok(resources.execution_scope.workspace_id())
            })
            .collect::<Vec<_>>();
        let now = Utc::now();
        let mut items = Vec::with_capacity(tasks.len());
        for task in &tasks {
            let description = match self
                .notifications
                .describe(&task.id, &task.definition_id)
                .await
            {
                Ok(description) => description,
                Err(error) => {
                    tracing::warn!(%error, task_id = %task.id, "scheduled task notification lookup failed");
                    None
                }
            };
            let view = management::task_view(task, now);
            items.push(task_brief(&view, description));
        }
        let value = json!({
            "now_local": Local::now().to_rfc3339(),
            "workspace_id": resources.execution_scope.workspace_id(),
            "tasks": items,
            "note": "应用退出、关机或休眠期间错过的触发不会补执行；任务只在 Echo 运行时执行。",
        });
        Ok(ToolResult::success_json(value))
    }

    async fn update(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> Result<ToolResult> {
        let task = self.find_task(&params, resources).await?;
        let new_name = optional_text(&params, "name");
        let new_prompt = optional_text(&params, "prompt");
        let timezone = optional_text(&params, "timezone");
        let spec = schedule_spec(&params, Some(&task))?;
        let notify = parse_notify(&params)?;
        let schedule_changed = spec.is_replace();
        let timezone_changed = timezone.is_some();
        if new_name.is_none()
            && new_prompt.is_none()
            && !schedule_changed
            && !timezone_changed
            && notify.is_none()
        {
            bail!("schedule_update needs at least one field to change");
        }
        if notify.is_none()
            && (params.contains_key("notify_recipient") || params.contains_key("notify_group"))
        {
            bail!("修改接收人时请明确指定通知渠道")
        }
        let selected = if let Some(target) = notify {
            match Box::pin(self.resolve_destination(&task, resources, &params, Some(target))).await
            {
                Ok(destination) => Some(destination),
                Err(error) => {
                    return Ok(tool_task_result(
                        &task,
                        None,
                        Some(error),
                        "接收人未确认，原计划和通知保持不变。",
                    ));
                }
            }
        } else {
            None
        };
        if resources.cancel.is_cancelled() {
            bail!("任务操作已取消")
        }
        let mut updated = task.clone();
        let mut definition_changed = false;
        if new_name.is_some() || new_prompt.is_some() || schedule_changed || timezone_changed {
            if task.status == CronTaskStatus::Enabled
                && self
                    .notifications
                    .describe(&task.id, &task.definition_id)
                    .await
                    .map_err(anyhow::Error::msg)?
                    .is_none()
            {
                bail!("请先暂停任务或重新配置 IM 通知");
            }
            let next_name = new_name.unwrap_or_else(|| task.name.clone());
            let next_prompt = new_prompt.unwrap_or_else(|| task.prompt.clone());
            let next_cron = match &spec {
                ScheduleSpec::Replace { cron_expr, .. } => cron_expr.clone(),
                ScheduleSpec::Keep => task.cron_expr.clone(),
            };
            let next_timezone = match &spec {
                ScheduleSpec::Replace { timezone, .. } => timezone.clone(),
                ScheduleSpec::Keep => timezone.clone().unwrap_or_else(|| task.timezone.clone()),
            };
            validate_schedule(&next_cron, &next_timezone)?;
            let metadata = if schedule_changed {
                let mut metadata = task
                    .metadata
                    .clone()
                    .map(|value| match value {
                        Value::Object(map) => Ok(map),
                        _ => Err(anyhow!("scheduled task metadata must be a JSON object")),
                    })
                    .transpose()?
                    .unwrap_or_else(Map::new);
                metadata.insert(
                    "schedule_kind".to_string(),
                    Value::String(match &spec {
                        ScheduleSpec::Replace { kind, .. } => (*kind).to_string(),
                        ScheduleSpec::Keep => "cron".to_string(),
                    }),
                );
                Some(Value::Object(metadata))
            } else {
                None
            };
            let edit = echo_agent::scheduler::CronTaskEdit {
                name: next_name,
                cron_expr: next_cron,
                prompt: next_prompt,
                timezone: Some(next_timezone),
                metadata,
            };
            updated = self
                .runner
                .edit_task(task.clone(), edit)
                .await
                .map_err(edit_error)?;
            definition_changed = true;
        }
        let mut notification_value = None;
        let mut notification_error = None;
        if let Some(destination) = selected {
            match self
                .notification_request(&updated, resources, destination)
                .await
            {
                Ok(request) => match self.notifications.configure(request).await {
                    Ok(outcome) => notification_value = Some(outcome),
                    Err(error) => notification_error = Some(error),
                },
                Err(error) => notification_error = Some(error.to_string()),
            }
        }
        let current = self.task_by_id(&updated.id).await?;
        let message = if notification_error.is_some() {
            if definition_changed {
                "定时计划已更新，但通知目的地未确认；请根据 notification_error 提示用户。"
            } else {
                "通知目的地更新未确认，请读取现有配置。"
            }
        } else if definition_changed || notification_value.is_some() {
            "定时任务已更新。"
        } else {
            "定时任务未发生变化。"
        };
        Ok(tool_task_result(
            &current,
            notification_value,
            notification_error,
            message,
        ))
    }

    async fn pause(&self, params: ToolParameters, resources: &ChatResources) -> Result<ToolResult> {
        let task = self.find_task(&params, resources).await?;
        let paused = params
            .get("paused")
            .and_then(Value::as_bool)
            .ok_or_else(|| anyhow!("paused is required (true to pause, false to resume)"))?;
        if !paused && task.next_run().is_none() {
            bail!("该计划已到期，请先更新执行时间");
        }
        let status = if paused {
            CronTaskStatus::Disabled
        } else {
            match self
                .notifications
                .describe(&task.id, &task.definition_id)
                .await
            {
                Ok(Some(_)) => CronTaskStatus::Enabled,
                Ok(None) => bail!(
                    "scheduled task has no verified IM notification destination; configure notification before enabling"
                ),
                Err(error) => bail!("cannot verify IM notification destination: {error}"),
            }
        };
        let changed = self
            .runner
            .set_status(&task.id, status)
            .await
            .map_err(|error| anyhow!("update scheduled task status: {error}"))?;
        if !changed {
            bail!("scheduled task '{}' no longer exists", task.id);
        }
        let current = self.task_by_id(&task.id).await?;
        Ok(tool_task_result(
            &current,
            None,
            None,
            if paused {
                "定时任务已暂停。"
            } else {
                "定时任务已恢复。"
            },
        ))
    }

    async fn delete(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> Result<ToolResult> {
        let task = self.find_task(&params, resources).await?;
        let removed = self
            .runner
            .remove_task(&task.id)
            .await
            .map_err(|error| anyhow!("delete scheduled task: {error}"))?;
        if !removed {
            bail!("scheduled task '{}' no longer exists", task.id);
        }
        Ok(ToolResult::success_json(json!({
            "deleted": true,
            "task_id": task.id,
            "message": "定时任务已删除。",
        })))
    }

    async fn run(&self, params: ToolParameters, resources: &ChatResources) -> Result<ToolResult> {
        let task = self.find_task(&params, resources).await?;
        if self
            .notifications
            .describe(&task.id, &task.definition_id)
            .await
            .map_err(anyhow::Error::msg)?
            .is_none()
        {
            bail!("请先配置 IM 通知目的地");
        }
        let result = self.runner.run_once_with_receipt(&task.id).await;
        let view = management::manual_receipt_view(result);
        Ok(ToolResult::success_json(json!({
            "task_id": task.id,
            "receipt": view,
        })))
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Create,
    List,
    Update,
    Pause,
    Delete,
    Run,
}

pub(crate) struct SchedulerTool {
    service: Arc<SchedulerToolService>,
    operation: Operation,
}

pub(crate) fn scheduler_tools(service: Arc<SchedulerToolService>) -> Vec<Box<dyn Tool>> {
    [
        Operation::Create,
        Operation::List,
        Operation::Update,
        Operation::Pause,
        Operation::Delete,
        Operation::Run,
    ]
    .into_iter()
    .map(|operation| {
        Box::new(SchedulerTool {
            service: service.clone(),
            operation,
        }) as Box<dyn Tool>
    })
    .collect()
}

impl SchedulerTool {
    fn tool_name(&self) -> &'static str {
        match self.operation {
            Operation::Create => "schedule_create",
            Operation::List => "schedule_list",
            Operation::Update => "schedule_update",
            Operation::Pause => "schedule_pause",
            Operation::Delete => "schedule_delete",
            Operation::Run => "schedule_run",
        }
    }

    fn tool_description(&self) -> &'static str {
        match self.operation {
            Operation::Create => {
                "Create a persistent scheduled task in the current workspace. Provide exactly one of cron_expr (standard 5-field cron: minute hour day month weekday; 0/7=Sunday, 1=Monday, evaluated in the task timezone), at (ISO-8601 one-off local time or RFC3339), or every_minutes (whole minutes/hours intervals). Omit notify unless the user selected a channel. This tool asks the user for missing choices and offers manual setup. Use source only for explicit requests to send here and none for manual setup. Never infer a recipient or retry creation after a pending setup. A task is enabled only after a verified IM destination is bound; otherwise it stays disabled. Echo must be running; missed triggers are not replayed. For relative dates such as 'tomorrow', first call schedule_list to read now_local and compute an ISO time."
            }
            Operation::List => {
                "List scheduled tasks with backend-calculated next execution times in each task's timezone, current local time (now_local), workspace and notification binding. Use this before creating or updating relative times when you do not know the current date or time."
            }
            Operation::Update => {
                "Update a scheduled task by id (or exact task_name). Change name, prompt, schedule (cron_expr/at/every_minutes), timezone and/or the IM notification destination (notify). The schedule is validated by the backend and applied to future occurrences only. Omit notify to preserve the binding. Use notify=none only to explicitly pause and clear it. A disabled task is not automatically enabled."
            }
            Operation::Pause => {
                "Pause or resume a scheduled task by id (or exact task_name). Set paused=true to pause and paused=false to resume. Resuming requires a verified IM notification destination; without one the task stays disabled."
            }
            Operation::Delete => {
                "Delete a scheduled task by id (or exact task_name). The original run history remains available; future occurrences stop."
            }
            Operation::Run => {
                "Execute a scheduled task immediately by id (or exact task_name). This returns the original manual-run receipt; execution success, TaskRun outcome and IM delivery are separate facts."
            }
        }
    }

    fn tool_parameters(&self) -> Value {
        match self.operation {
            Operation::Create => json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Task name"},
                    "prompt": {"type": "string", "description": "Instruction executed when the schedule fires"},
                    "cron_expr": {"type": "string", "description": "Standard 5-field cron expression (minute hour day month weekday). Weekday 0/7=Sunday, 1=Monday. Mutually exclusive with at/every_minutes."},
                    "at": {"type": "string", "description": "One-off ISO-8601 local date-time (YYYY-MM-DDTHH:MM[:SS]) in timezone, or RFC3339 with offset. Mutually exclusive with cron_expr/every_minutes."},
                    "every_minutes": {"type": "integer", "minimum": 1, "description": "Interval in minutes. Supported values must divide 60 minutes or be 2/3/4/6/8/12/24 hours; otherwise use cron_expr."},
                    "timezone": {"type": "string", "description": "Task timezone: local (default), UTC, or a fixed offset such as +08:00. IANA names are not supported."},
                    "notify_recipient":{"type":"string","description":"Only an exact recipient ID explicitly given by the user for this channel. Omit to let the user pick a verified conversation."},
                    "notify_group":{"type":"boolean","description":"True for an explicitly requested group, false for direct."},
                    "notify": {"type": "string", "enum": ["source", "weixin", "wecom", "dingtalk", "feishu", "qq", "none"], "description": "Omit to ask. source means this IM conversation, none saves a paused task for manual setup."}
                },
                "required": ["name", "prompt"]
            }),
            Operation::List => json!({"type": "object", "properties": {}}),
            Operation::Update => json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Task id"},
                    "task_name": {"type": "string", "description": "Exact task name when id is unknown"},
                    "name": {"type": "string", "description": "New task name"},
                    "prompt": {"type": "string", "description": "New prompt"},
                    "cron_expr": {"type": "string", "description": "New standard 5-field cron expression"},
                    "at": {"type": "string", "description": "New one-off ISO-8601 time"},
                    "every_minutes": {"type": "integer", "minimum": 1, "description": "New interval in minutes"},
                    "timezone": {"type": "string", "description": "New task timezone: local, UTC or ±HH:MM"},
                    "notify_recipient":{"type":"string","description":"Only an exact recipient ID explicitly given by the user for this channel. Omit to let the user pick a verified conversation."},
                    "notify_group":{"type":"boolean","description":"True for an explicitly requested group, false for direct."},
                    "notify": {"type": "string", "enum": ["source", "weixin", "wecom", "dingtalk", "feishu", "qq", "none"], "description": "New IM destination; none clears the binding"}
                }
            }),
            Operation::Pause => json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "task_name": {"type": "string"},
                    "paused": {"type": "boolean", "description": "true to pause, false to resume"}
                },
                "required": ["paused"]
            }),
            Operation::Delete | Operation::Run => json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "task_name": {"type": "string"}
                }
            }),
        }
    }

    async fn dispatch(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> Result<ToolResult> {
        match self.operation {
            Operation::Create => self.service.create(params, resources).await,
            Operation::List => self.service.list(resources).await,
            Operation::Update => self.service.update(params, resources).await,
            Operation::Pause => self.service.pause(params, resources).await,
            Operation::Delete => self.service.delete(params, resources).await,
            Operation::Run => self.service.run(params, resources).await,
        }
    }
}

impl Tool for SchedulerTool {
    fn name(&self) -> &str {
        self.tool_name()
    }

    fn description(&self) -> &str {
        self.tool_description()
    }

    fn parameters(&self) -> Value {
        self.tool_parameters()
    }

    fn execute_with_context<'a>(
        &'a self,
        params: ToolParameters,
        ctx: &'a ToolContext,
    ) -> BoxFuture<'a, echo_agent::error::Result<ToolResult>> {
        let future = Box::pin(async move {
            let Some(resources) = current_chat_resources() else {
                return Ok(ToolResult::error(
                    "schedule tools require the original conversation resources",
                ));
            };
            match self.dispatch(params, &resources).await {
                Ok(result) => Ok(result),
                Err(error) => Ok(ToolResult::error(error.to_string())),
            }
        });
        match ctx.tool_execution_scope.as_ref() {
            Some(scope) => scope.scope(ctx, future),
            None => Box::pin(async {
                Ok(ToolResult::error(
                    "schedule tools require their original invocation",
                ))
            }),
        }
    }
}

fn optional_text(params: &ToolParameters, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn required_text(params: &ToolParameters, key: &str) -> Result<String> {
    optional_text(params, key).ok_or_else(|| anyhow!("{key} is required"))
}

fn parse_notify(params: &ToolParameters) -> Result<Option<SchedulerNotificationTarget>> {
    let Some(value) = params.get("notify") else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .ok_or_else(|| anyhow!("notify requires a channel name"))?;
    let value = value.trim().to_ascii_lowercase();
    let target = match value.as_str() {
        "" | "default" => return Ok(None),
        "source" => SchedulerNotificationTarget::Source,
        "none" | "off" | "disabled" => SchedulerNotificationTarget::None,
        "weixin" | "wechat" => SchedulerNotificationTarget::Channel("weixin".into()),
        "wecom" | "wecom_bot" => SchedulerNotificationTarget::Channel("wecom".into()),
        "dingtalk" => SchedulerNotificationTarget::Channel("dingtalk".into()),
        "feishu" => SchedulerNotificationTarget::Channel("feishu".into()),
        "qq" | "qqbot" => SchedulerNotificationTarget::Channel("qq".into()),
        other => bail!("unknown notify channel '{other}'"),
    };
    Ok(Some(target))
}

enum ScheduleSpec {
    Keep,
    Replace {
        cron_expr: String,
        timezone: String,
        kind: &'static str,
    },
}

impl ScheduleSpec {
    fn is_replace(&self) -> bool {
        matches!(self, Self::Replace { .. })
    }
}

fn schedule_spec(params: &ToolParameters, current: Option<&CronTask>) -> Result<ScheduleSpec> {
    let cron = optional_text(params, "cron_expr");
    let at = optional_text(params, "at");
    let every = params
        .get("every_minutes")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_i64()
                .ok_or_else(|| anyhow!("every_minutes must be an integer"))
        })
        .transpose()?;
    let provided =
        usize::from(cron.is_some()) + usize::from(at.is_some()) + usize::from(every.is_some());
    if provided == 0 {
        if current.is_some() {
            return Ok(ScheduleSpec::Keep);
        }
        bail!("provide exactly one of cron_expr, at, or every_minutes");
    }
    if provided > 1 {
        bail!("cron_expr, at, and every_minutes are mutually exclusive");
    }
    let timezone = optional_text(params, "timezone")
        .or_else(|| current.map(|task| task.timezone.clone()))
        .unwrap_or_else(|| "local".to_string());
    let (cron_expr, kind) = if let Some(cron_expr) = cron {
        (cron_expr, "cron")
    } else if let Some(at) = at {
        (one_off_cron(&at, &timezone)?, "once")
    } else {
        let minutes = every.ok_or_else(|| anyhow!("every_minutes is required"))?;
        (interval_cron(minutes)?, "interval")
    };
    Ok(ScheduleSpec::Replace {
        cron_expr,
        timezone,
        kind,
    })
}

fn validate_schedule(cron_expr: &str, timezone: &str) -> Result<()> {
    let mut task = CronTask::new("", cron_expr, "");
    task.timezone = timezone.to_string();
    if !task.validate_cron() {
        bail!("invalid cron expression");
    }
    if !task.validate_timezone() {
        bail!("invalid task timezone '{timezone}'");
    }
    if task.next_run_after(&Utc::now()).is_none() {
        bail!("the schedule has no future execution time");
    }
    Ok(())
}

fn schedule_kind_map(task: &CronTask) -> Option<String> {
    task.metadata
        .as_ref()
        .and_then(|metadata| metadata.get("schedule_kind"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn set_schedule_kind(task: &mut CronTask, kind: &str) -> Result<()> {
    let mut metadata = match task.metadata.take() {
        None => Map::new(),
        Some(Value::Object(metadata)) => metadata,
        Some(_) => bail!("scheduled task metadata must be a JSON object"),
    };
    metadata.insert("schedule_kind".to_string(), Value::String(kind.to_string()));
    task.metadata = Some(Value::Object(metadata));
    Ok(())
}

fn one_off_cron(at: &str, timezone: &str) -> Result<String> {
    let zone = parse_timezone(timezone).ok_or_else(|| anyhow!("invalid timezone '{timezone}'"))?;
    let naive = if let Ok(parsed) = DateTime::parse_from_rfc3339(at.trim()) {
        let utc = parsed.with_timezone(&Utc);
        match zone {
            TaskTimezone::Local => utc.with_timezone(&Local).naive_local(),
            TaskTimezone::Utc => utc.naive_utc(),
            TaskTimezone::Fixed(offset) => utc.with_timezone(&offset).naive_local(),
        }
    } else {
        [
            "%Y-%m-%dT%H:%M:%S",
            "%Y-%m-%dT%H:%M",
            "%Y-%m-%d %H:%M:%S",
            "%Y-%m-%d %H:%M",
        ]
        .into_iter()
        .find_map(|format| NaiveDateTime::parse_from_str(at.trim(), format).ok())
        .ok_or_else(|| anyhow!("at must be ISO-8601 local time or RFC3339"))?
    };
    let year = u32::try_from(naive.year()).map_err(|_| anyhow!("invalid year"))?;
    Ok(format!(
        "{} {} {} {} {} * {}",
        naive.second(),
        naive.minute(),
        naive.hour(),
        naive.day(),
        naive.month(),
        year
    ))
}

fn interval_cron(minutes: i64) -> Result<String> {
    if minutes <= 0 {
        bail!("every_minutes must be positive");
    }
    let minutes = u64::try_from(minutes).map_err(|_| anyhow!("every_minutes is too large"))?;
    if minutes <= 60 && 60 % minutes == 0 {
        return Ok(match minutes {
            1 => "* * * * *".to_string(),
            60 => "0 * * * *".to_string(),
            value => format!("*/{value} * * * *"),
        });
    }
    if minutes % 60 == 0 {
        let hours = minutes / 60;
        if hours <= 24 && 24 % hours == 0 {
            return Ok(match hours {
                1 => "0 * * * *".to_string(),
                24 => "0 0 * * *".to_string(),
                value => format!("0 */{value} * * *"),
            });
        }
    }
    bail!(
        "every_minutes must divide 60 minutes or be 2/3/4/6/8/12/24 hours; use cron_expr for other intervals"
    )
}

fn edit_error(error: SchedulerEditError) -> anyhow::Error {
    match error {
        SchedulerEditError::InvalidCron => anyhow!("invalid cron expression"),
        SchedulerEditError::NotFound => anyhow!("scheduled task no longer exists"),
        SchedulerEditError::DefinitionConflict => {
            anyhow!("scheduled task changed; call schedule_list and retry")
        }
        other => anyhow!("update scheduled task: {other}"),
    }
}

fn tool_task_result(
    task: &CronTask,
    notification: Option<SchedulerNotificationOutcome>,
    notification_error: Option<String>,
    message: &str,
) -> ToolResult {
    let view = management::task_view(task, Utc::now());
    let notification = notification.map(|outcome| {
        json!({
            "enabled": outcome.enabled,
            "channel": outcome.channel,
            "description": outcome.description,
        })
    });
    let notification_description = notification
        .as_ref()
        .and_then(|value| value.get("description"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let task = task_brief(&view, notification_description);
    let mut value = json!({
        "task": task,
        "notification": notification,
        "message": message,
    });
    if let Some(error) = notification_error {
        value["notification_error"] = json!(error);
    }
    ToolResult::success_json(value)
}

fn task_brief(view: &SchedulerTaskView, notification: Option<String>) -> Value {
    let prompt: String = view.task.prompt.chars().take(500).collect();
    let last_result: Option<String> = view
        .task
        .last_result
        .as_deref()
        .map(|value| value.chars().take(500).collect());
    json!({
        "id": view.task.id,
        "name": view.task.name,
        "status": view.task.status,
        "cron_expr": view.task.cron_expr,
        "schedule_kind": schedule_kind_map(&view.task),
        "timezone": view.task.timezone,
        "timezone_label": view.timezone_label,
        "next_run": view.next_run,
        "next_run_local": view.next_run_local,
        "workspace_id": view.workspace_id,
        "notification": notification,
        "prompt_preview": prompt,
        "last_run_at": view.task.last_run_at,
        "last_result_preview": last_result,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::chat_driver::{ChatDriverEvent, ChatSink};
    use crate::chat_resources::ChatResources;
    use crate::workspace::WorkspaceExecutionScope;
    use echo_agent::agent::CancellationToken;
    use echo_agent::scheduler::{CronTaskStore, OccurrenceFireFn, SchedulerRunner};

    struct NoopSink;

    impl ChatSink for NoopSink {
        fn on_event(&self, _event: ChatDriverEvent) -> bool {
            true
        }
    }

    fn resources() -> ChatResources {
        ChatResources {
            execution_scope: WorkspaceExecutionScope::global(std::env::temp_dir()),
            workspace_io_receipt: None,
            pool: None,
            store: None,
            sink: Arc::new(NoopSink),
            webhook_emitter: None,
            conv_id: Some("schedule-tool-test".to_string()),
            root_message_id: "root".to_string(),
            attachments: Vec::new(),
            cancel: CancellationToken::new(),
            review_integration: None,
            memory_generation: None,
            human_loop_provider: None,
            notification_source: None,
        }
    }

    struct FakeNotifications {
        enabled: bool,
        description: Mutex<Option<String>>,
        requests: Mutex<Vec<SchedulerNotificationRequest>>,
    }

    impl FakeNotifications {
        fn new(enabled: bool, description: Option<&str>) -> Arc<Self> {
            Arc::new(Self {
                enabled,
                description: Mutex::new(description.map(str::to_owned)),
                requests: Mutex::new(Vec::new()),
            })
        }
    }

    impl SchedulerNotificationPort for FakeNotifications {
        fn recipients<'a>(
            &'a self,
            workspace: &'a str,
        ) -> BoxFuture<'a, Result<NotificationRecipients, String>> {
            Box::pin(async move {
                Ok(NotificationRecipients {
                    revision: "verified-revision".into(),
                    entries: [
                        ("wecom", "member", false),
                        ("wecom", "team", true),
                        ("feishu", "ou_person", false),
                        ("dingtalk", "staff", false),
                    ]
                    .into_iter()
                    .map(|(channel, peer, group)| {
                        (
                            String::new(),
                            crate::scheduler::notifications::ChannelNotificationSource {
                                channel: channel.into(),
                                account_id: "bot".into(),
                                credential_generation: "version".into(),
                                peer_id: peer.into(),
                                group,
                                workspace_id: workspace.into(),
                            },
                        )
                    })
                    .collect(),
                })
            })
        }
        fn configure<'a>(
            &'a self,
            request: SchedulerNotificationRequest,
        ) -> BoxFuture<'a, std::result::Result<SchedulerNotificationOutcome, String>> {
            Box::pin(async move {
                self.requests
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(request);
                Ok(SchedulerNotificationOutcome {
                    enabled: self.enabled,
                    channel: self.enabled.then(|| "weixin".to_string()),
                    description: self.enabled.then(|| "个人微信".to_string()),
                    configuration_revision: Some("test-revision".to_string()),
                })
            })
        }

        fn describe<'a>(
            &'a self,
            _task_id: &'a str,
            _definition_id: &'a str,
        ) -> BoxFuture<'a, std::result::Result<Option<String>, String>> {
            Box::pin(async move {
                Ok(self
                    .description
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone())
            })
        }
    }

    async fn service(
        enabled: bool,
        description: Option<&str>,
    ) -> Result<(
        SchedulerToolService,
        Arc<FakeNotifications>,
        Arc<SchedulerRunner>,
    )> {
        let fire: OccurrenceFireFn = Arc::new(|invocation| {
            Box::pin(async move { Ok(format!("executed {}", invocation.task.id)) })
        });
        let runner = Arc::new(
            SchedulerRunner::new_with_occurrence_context(
                CronTaskStore::from_store(Arc::new(echo_agent::memory::InMemoryStore::new())),
                CancellationToken::new(),
                fire,
            )
            .await?,
        );
        let fake = FakeNotifications::new(enabled, description);
        let notifications: Arc<dyn SchedulerNotificationPort> = fake.clone();
        Ok((
            SchedulerToolService::new(runner.clone(), notifications),
            fake,
            runner,
        ))
    }

    #[test]
    fn one_off_and_interval_cron_use_standard_inputs() -> Result<()> {
        assert_eq!(
            one_off_cron("2099-01-02T03:04:05", "UTC")?,
            "5 4 3 2 1 * 2099"
        );
        assert_eq!(
            one_off_cron("2099-01-02T03:04:05+08:00", "UTC")?,
            "5 4 19 1 1 * 2099"
        );
        assert_eq!(
            one_off_cron("2099-01-02T03:04:05Z", "+08:00")?,
            "5 4 11 2 1 * 2099"
        );
        assert_eq!(interval_cron(30)?, "*/30 * * * *");
        assert_eq!(interval_cron(120)?, "0 */2 * * *");
        assert!(interval_cron(90).is_err());
        Ok(())
    }

    #[test]
    fn notify_choices_and_xor_schedule_are_validated() -> Result<()> {
        assert!(parse_notify(&ToolParameters::new())?.is_none());
        assert_eq!(
            parse_notify(&ToolParameters::from([("notify".into(), json!("weixin"))]))?,
            Some(SchedulerNotificationTarget::Channel("weixin".into()))
        );
        assert!(
            parse_notify(&ToolParameters::from([(
                "notify".into(),
                json!("unsupported")
            )]))
            .is_err()
        );
        let mut both = ToolParameters::new();
        both.insert("cron_expr".into(), json!("0 9 * * *"));
        both.insert("at".into(), json!("2099-01-02T03:04:05"));
        assert!(schedule_spec(&both, None).is_err());
        Ok(())
    }

    #[derive(Default)]
    struct Choices {
        requests: Mutex<Vec<echo_agent::human_loop::HumanLoopRequest>>,
        answers: Mutex<std::collections::VecDeque<echo_agent::human_loop::HumanLoopResponse>>,
    }
    impl echo_agent::human_loop::HumanLoopProvider for Choices {
        fn request(
            &self,
            req: echo_agent::human_loop::HumanLoopRequest,
        ) -> BoxFuture<'_, echo_agent::error::Result<echo_agent::human_loop::HumanLoopResponse>>
        {
            Box::pin(async move {
                self.requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(req);
                Ok(self
                    .answers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front()
                    .unwrap_or(echo_agent::human_loop::HumanLoopResponse::Deferred))
            })
        }
    }
    fn answer(label: &str) -> echo_agent::human_loop::HumanLoopResponse {
        echo_agent::human_loop::HumanLoopResponse::Selection {
            selection: label.into(),
            instructions: None,
        }
    }
    fn interactive(
        answers: Vec<echo_agent::human_loop::HumanLoopResponse>,
    ) -> (ChatResources, Arc<Choices>) {
        let choices = Arc::new(Choices {
            requests: Mutex::default(),
            answers: Mutex::new(answers.into()),
        });
        let mut ctx = resources();
        ctx.human_loop_provider = Some(choices.clone());
        (ctx, choices)
    }
    fn daily() -> ToolParameters {
        ToolParameters::from([
            ("name".into(), json!("每日早报")),
            ("cron_expr".into(), json!("0 9 * * *")),
            ("prompt".into(), json!("汇总新闻")),
        ])
    }

    #[tokio::test]
    async fn missing_channel_asks_then_binds_exact_wecom_group_once() -> Result<()> {
        let (service, fake, runner) = service(true, None).await?;
        let (ctx, ui) = interactive(vec![answer("企业微信"), answer("群聊 · team")]);
        let result = service.create(daily(), &ctx).await?;
        assert_eq!(runner.list_tasks().await.len(), 1);
        assert_eq!(
            result.data.as_ref().and_then(|d| d.pointer("/task/status")),
            Some(&json!("enabled"))
        );
        let requests = ui.requests.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests
                .first()
                .and_then(|r| r.options.as_deref())
                .map(|list| list.iter().map(String::as_str).collect::<Vec<_>>()),
            Some(vec!["钉钉", "微信", "企业微信", "飞书", "稍后手动设置"])
        );
        assert!(requests.last().is_some_and(|r| r.prompt.contains("群聊")));
        let calls = fake.requests.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(calls.len(), 1);
        let request = calls.first().ok_or_else(|| anyhow!("missing binding"))?;
        assert_eq!(
            request.expected_revision.as_deref(),
            Some("verified-revision")
        );
        assert!(
            request
                .source
                .as_ref()
                .is_some_and(|s| s.channel == "wecom" && s.group && s.peer_id == "team")
        );
        Ok(())
    }
    #[tokio::test]
    async fn explicit_channel_skips_channel_prompt_and_named_peer_skips_both() -> Result<()> {
        for with_id in [false, true] {
            let (service, fake, _) = service(true, None).await?;
            let (ctx, ui) = interactive(vec![answer("单聊 · member")]);
            let mut params = daily();
            params.insert("notify".into(), json!("wecom"));
            if with_id {
                params.insert("notify_recipient".into(), json!("member"));
            }
            service.create(params, &ctx).await?;
            let questions = ui.requests.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(questions.len(), if with_id { 0 } else { 1 });
            if !with_id {
                assert!(
                    questions
                        .first()
                        .is_some_and(|q| q.prompt.contains("企业微信接收会话"))
                );
            }
            assert!(
                fake.requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .first()
                    .and_then(|r| r.source.as_ref())
                    .is_some_and(|s| s.peer_id == "member" && !s.group)
            );
        }
        Ok(())
    }
    #[tokio::test]
    async fn manual_or_inconclusive_choices_never_use_a_default_or_enable() -> Result<()> {
        use echo_agent::human_loop::HumanLoopResponse;
        for replies in [
            vec![answer("稍后手动设置")],
            vec![answer("企业微信"), answer("稍后手动设置")],
            vec![HumanLoopResponse::Timeout],
            vec![HumanLoopResponse::Deferred],
            vec![HumanLoopResponse::Rejected { reason: None }],
            vec![answer("伪造目标")],
            vec![HumanLoopResponse::Approved],
        ] {
            let (service, fake, runner) = service(true, Some("已有后台通知")).await?;
            let (ctx, _) = interactive(replies);
            let result = service.create(daily(), &ctx).await?;
            assert_eq!(
                result.data.as_ref().and_then(|d| d.pointer("/task/status")),
                Some(&json!("disabled"))
            );
            assert!(
                fake.requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty()
            );
            assert_eq!(runner.list_tasks().await.len(), 1);
        }
        Ok(())
    }
    #[tokio::test]
    async fn implicit_im_does_not_auto_send_but_explicit_source_keeps_identity() -> Result<()> {
        let (service, fake, _) = service(true, None).await?;
        let (mut ctx, ui) = interactive(vec![answer("稍后手动设置")]);
        ctx.notification_source =
            Some(crate::scheduler::notifications::ChannelNotificationSource {
                channel: "wecom".into(),
                account_id: "bot".into(),
                credential_generation: "old".into(),
                peer_id: "chat".into(),
                group: true,
                workspace_id: "global".into(),
            });
        service.create(daily(), &ctx).await?;
        assert!(
            fake.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
        let mut explicit = daily();
        explicit.insert("notify".into(), json!("source"));
        service.create(explicit, &ctx).await?;
        assert_eq!(
            ui.requests.lock().unwrap_or_else(|e| e.into_inner()).len(),
            1
        );
        assert_eq!(
            fake.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .first()
                .and_then(|s| s.source.clone()),
            ctx.notification_source
        );
        Ok(())
    }
    #[tokio::test]
    async fn missing_verified_peer_and_cancelled_turn_do_not_bind() -> Result<()> {
        let (service, fake, runner) = service(true, None).await?;
        let ctx = resources();
        let mut invalid = daily();
        invalid.insert("notify".into(), json!("wecom"));
        invalid.insert("notify_recipient".into(), json!("not-discovered"));
        service.create(invalid, &ctx).await?;
        ctx.cancel.cancel();
        assert!(service.create(daily(), &ctx).await.is_err());
        assert_eq!(runner.list_tasks().await.len(), 1);
        assert!(
            fake.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
        Ok(())
    }
    #[tokio::test]
    async fn editing_schedule_preserves_binding_and_deferred_retarget_keeps_original() -> Result<()>
    {
        let (service, fake, _) = service(true, Some("微信")).await?;
        let (ctx, ui) = interactive(vec![answer("稍后手动设置")]);
        let mut params = daily();
        params.insert("notify".into(), json!("weixin"));
        let data = service
            .create(params, &ctx)
            .await?
            .data
            .ok_or_else(|| anyhow!("missing task"))?;
        let id = data["task"]["id"].clone();
        service
            .update(
                ToolParameters::from([
                    ("id".into(), id.clone()),
                    ("cron_expr".into(), json!("0 10 * * *")),
                ]),
                &ctx,
            )
            .await?;
        assert!(
            ui.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
        let result = service
            .update(
                ToolParameters::from([("id".into(), id), ("notify".into(), json!("wecom"))]),
                &ctx,
            )
            .await?;
        assert_eq!(
            result.data.as_ref().and_then(|d| d.pointer("/task/status")),
            Some(&json!("enabled"))
        );
        assert_eq!(
            ui.requests.lock().unwrap_or_else(|e| e.into_inner()).len(),
            1
        );
        assert_eq!(
            fake.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn create_binds_notification_before_enabling_and_tools_manage_real_tasks() -> Result<()> {
        let (service, fake, _) = service(true, Some("个人微信")).await?;
        let resources = resources();
        let mut params = ToolParameters::new();
        params.insert("name".into(), json!("daily"));
        params.insert("prompt".into(), json!("summarize"));
        params.insert("cron_expr".into(), json!("0 9 * * 1"));
        params.insert("timezone".into(), json!("UTC"));
        params.insert("notify".into(), json!("weixin"));

        let created = service.create(params, &resources).await?;
        assert!(created.success);
        let data = created
            .data
            .ok_or_else(|| anyhow!("create result missing data"))?;
        let id = data["task"]["id"]
            .as_str()
            .ok_or_else(|| anyhow!("create result missing id"))?
            .to_string();
        assert_eq!(data["task"]["status"], "enabled");
        assert_eq!(data["task"]["timezone"], "UTC");
        assert_eq!(data["task"]["workspace_id"], "global");
        assert_eq!(data["task"]["notification"], "个人微信");
        assert!(data.get("notification_error").is_none());

        let request = {
            let requests = fake
                .requests
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            requests
                .first()
                .cloned()
                .ok_or_else(|| anyhow!("missing notification request"))?
        };
        assert_eq!(request.task_id, id);
        assert_eq!(request.workspace_id, "global");
        assert_eq!(
            request.target,
            SchedulerNotificationTarget::Channel("weixin".into())
        );

        let listed = service.list(&resources).await?;
        let list_data = listed
            .data
            .ok_or_else(|| anyhow!("list result missing data"))?;
        assert!(list_data["now_local"].as_str().is_some());
        assert!(
            list_data["tasks"]
                .as_array()
                .is_some_and(|tasks| tasks.iter().any(|task| task["id"] == id))
        );

        let mut pause = ToolParameters::new();
        pause.insert("id".into(), json!(id));
        pause.insert("paused".into(), json!(true));
        let paused = service.pause(pause, &resources).await?;
        assert_eq!(
            paused
                .data
                .ok_or_else(|| anyhow!("pause result missing data"))?["task"]["status"],
            "disabled"
        );

        let mut resume = ToolParameters::new();
        resume.insert("id".into(), json!(id));
        resume.insert("paused".into(), json!(false));
        let resumed = service.pause(resume, &resources).await?;
        assert_eq!(
            resumed
                .data
                .ok_or_else(|| anyhow!("resume result missing data"))?["task"]["status"],
            "enabled"
        );

        let mut update = ToolParameters::new();
        update.insert("id".into(), json!(id));
        update.insert("name".into(), json!("renamed"));
        let updated = service.update(update, &resources).await?;
        assert_eq!(
            updated
                .data
                .ok_or_else(|| anyhow!("update result missing data"))?["task"]["name"],
            "renamed"
        );

        let mut delete = ToolParameters::new();
        delete.insert("id".into(), json!(id));
        let deleted = service.delete(delete, &resources).await?;
        assert_eq!(
            deleted
                .data
                .ok_or_else(|| anyhow!("delete result missing data"))?["deleted"],
            true
        );
        Ok(())
    }

    #[tokio::test]
    async fn create_without_notification_leaves_task_disabled() -> Result<()> {
        let (service, _, _) = service(false, None).await?;
        let resources = resources();
        let mut params = ToolParameters::new();
        params.insert("name".into(), json!("daily"));
        params.insert("prompt".into(), json!("summarize"));
        params.insert("cron_expr".into(), json!("0 9 * * 1"));
        params.insert("timezone".into(), json!("UTC"));

        let created = service.create(params, &resources).await?;
        let data = created
            .data
            .ok_or_else(|| anyhow!("create result missing data"))?;
        assert_eq!(data["task"]["status"], "disabled");
        assert!(data["notification_error"].as_str().is_some());
        Ok(())
    }

    #[tokio::test]
    async fn tools_do_not_list_or_mutate_another_workspace() -> Result<()> {
        let (service, _, runner) = service(true, Some("企业微信")).await?;
        let resources = resources();
        let mut other = CronTask::new("daily", "0 9 * * *", "private");
        set_task_workspace_metadata(&mut other, "other").map_err(anyhow::Error::msg)?;
        runner.add_task(other.clone()).await?;
        let result = service.list(&resources).await?;
        assert_eq!(
            result.data.as_ref().and_then(|data| data.get("tasks")),
            Some(&json!([]))
        );
        for field in ["id", "task_name"] {
            let key = if field == "id" {
                &other.id
            } else {
                &other.name
            };
            let params = ToolParameters::from([
                (field.into(), json!(key)),
                ("name".into(), json!("mutated")),
                ("paused".into(), json!(true)),
            ]);
            assert!(service.update(params.clone(), &resources).await.is_err());
            assert!(service.pause(params.clone(), &resources).await.is_err());
            assert!(service.run(params.clone(), &resources).await.is_err());
            assert!(service.delete(params, &resources).await.is_err());
        }
        let original = service.task_by_id(&other.id).await?;
        assert_eq!(original.status, CronTaskStatus::Enabled);
        assert_eq!(original.name, other.name);
        assert!(original.last_run_at.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn plugin_monitor_tasks_are_hidden_from_model_schedule_tools() -> Result<()> {
        let (service, _, runner) = service(true, Some("个人微信")).await?;
        let resources = resources();
        let mut monitor = CronTask::new("plugin: daily", "0 9 * * *", "plugin work");
        monitor.id = "global:plugin-demo-daily".to_string();
        runner.add_task(monitor.clone()).await?;

        let listed = service.list(&resources).await?;
        let data = listed
            .data
            .ok_or_else(|| anyhow!("list result missing data"))?;
        assert!(
            !data["tasks"]
                .as_array()
                .is_some_and(|tasks| tasks.iter().any(|task| task["id"] == monitor.id))
        );

        let mut delete = ToolParameters::new();
        delete.insert("id".into(), json!(monitor.id));
        assert!(service.delete(delete, &resources).await.is_err());
        assert!(
            runner
                .list_tasks()
                .await
                .iter()
                .any(|task| task.id == monitor.id)
        );
        Ok(())
    }
}
