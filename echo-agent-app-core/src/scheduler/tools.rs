//! Model-facing scheduled-task tools — 05b thin adapter.
//!
//! Tools only convert `ToolParameters` into typed input (`tools/schema.rs`),
//! run the human-in-the-loop choice (`tools/selection.rs`) and call
//! `ScheduleService`. Management rules (same-name resolution, timezone/interval
//! normalization, binding and cancel rules) live in `service.rs`.

pub(super) mod schema;
pub(super) mod selection;

use std::sync::{Arc, Weak};

use anyhow::Result;
#[cfg(test)]
use anyhow::anyhow;
use echo_agent::tools::{Tool, ToolContext, ToolParameters, ToolResult};
use futures::future::BoxFuture;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use self::schema::Operation;
#[cfg(test)]
use super::notifications::SchedulerNotificationTarget;
use super::notifications::{
    BindingSummary, NotificationRecipients, SchedulerNotificationOutcome,
    SchedulerNotificationRequest,
};
use super::service::ScheduleService;
use super::service::{ScheduleCaller, ScheduleControls};
use super::{CronTask, SchedulerRunner};
use crate::chat_resources::{ChatResources, current_chat_resources};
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
    fn controls(
        &self,
        runner: &Arc<SchedulerRunner>,
        workspace: &str,
    ) -> Result<Arc<ScheduleControls>, String>;
    fn revision(&self) -> Result<String, String>;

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

    /// 05b: batch binding summaries for `schedule_list` (one config snapshot,
    /// no per-task runner lookup). Test doubles fall back to per-task describe.
    fn binding_summaries<'a>(
        &'a self,
        tasks: &'a [CronTask],
    ) -> BoxFuture<'a, Vec<BindingSummary>> {
        Box::pin(async move {
            let mut summaries = Vec::with_capacity(tasks.len());
            for task in tasks {
                let result = self.describe(&task.id, &task.definition_id).await;
                summaries.push(BindingSummary::from_result(result));
            }
            summaries
        })
    }
}

impl SchedulerNotificationPort for Weak<AppState> {
    fn controls(
        &self,
        runner: &Arc<SchedulerRunner>,
        workspace: &str,
    ) -> Result<Arc<ScheduleControls>, String> {
        let state = self.upgrade().ok_or("应用不可用")?;
        if state.scheduler.cancel_token.is_cancelled()
            || !state
                .scheduler
                .runner
                .as_ref()
                .is_some_and(|original| Arc::ptr_eq(original, runner))
        {
            return Err("owner_unavailable: 原调度器不可用".into());
        }
        state
            .workspace_access()
            .validate_scheduler_workspace_id(workspace)?;
        Ok(state.scheduler.cron_runtime.controls.clone())
    }

    fn revision(&self) -> Result<String, String> {
        Ok(self
            .upgrade()
            .ok_or("应用不可用")?
            .config
            .configuration_revision())
    }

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
            // 已持有原任务的写入槽。AppState 的兼容入口会再次申请，不能重入。
            #[cfg(feature = "channels")]
            {
                state
                    .scheduler
                    .weixin_notifications
                    .configure_task_notification(&request)
                    .await
            }
            #[cfg(not(feature = "channels"))]
            {
                let _ = (state, request);
                Err("IM channels are not enabled in this build".into())
            }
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
                .scheduler
                .describe_scheduler_notification(task_id, definition_id)
                .await
        })
    }
    fn binding_summaries<'a>(
        &'a self,
        tasks: &'a [CronTask],
    ) -> BoxFuture<'a, Vec<BindingSummary>> {
        Box::pin(async move {
            let Some(state) = self.upgrade() else {
                return tasks
                    .iter()
                    .map(|_| BindingSummary::invalid("application owner is unavailable", None))
                    .collect();
            };
            let (config, _revision) = state.config.configuration_snapshot().await;
            crate::scheduler::notifications::summarize_bindings(&config.channels, tasks)
        })
    }
}

pub(crate) struct SchedulerTool {
    service: Arc<ScheduleService>,
    operation: Operation,
}

pub(crate) fn scheduler_tools(service: Arc<ScheduleService>) -> Vec<Box<dyn Tool>> {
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
                "Schedule work here. Ask for missing IM target. source requires send-here intent; none saves disabled. Verified binding enables. No retry on unknown. Echo must run; no missed-trigger replay. Read now_local for relative dates."
            }
            Operation::List => {
                "List schedules, next times, IM bindings and now_local for relative-date calculations."
            }
            Operation::Update => {
                "Edit by id/name. No notify keeps binding. Combined changes need confirmation, pause, clear, edit, rebind and explicit resume."
            }
            Operation::Pause => {
                "Pause=true, resume=false by id/exact task_name. Resume requires verified IM binding."
            }
            Operation::Delete => {
                "Retire by id/exact task_name. Stop future triggers, keep history."
            }
            Operation::Run => {
                "Run now by id/exact task_name. Original receipt separates execution, Run outcome and IM delivery."
            }
        }
    }

    fn tool_parameters(&self) -> Value {
        schema::tool_parameters(self.operation)
    }

    async fn dispatch(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> Result<ToolResult> {
        let caller = ScheduleCaller::from_chat_resources(resources);
        match self.operation {
            Operation::Create => {
                let input = schema::parse_create(&params)?;
                self.service.create_schedule(input, &caller).await
            }
            Operation::List => self.service.list_schedules(&caller).await,
            Operation::Update => {
                let input = schema::parse_update(&params)?;
                self.service.update_schedule(input, &caller).await
            }
            Operation::Pause => {
                let input = schema::parse_pause(&params)?;
                self.service.set_paused(input, &caller).await
            }
            Operation::Delete => {
                let input = schema::parse_selector_input(&params)?;
                self.service.delete_schedule(input, &caller).await
            }
            Operation::Run => {
                let input = schema::parse_selector_input(&params)?;
                self.service.run_schedule(input, &caller).await
            }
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

#[cfg(test)]
mod tests;
