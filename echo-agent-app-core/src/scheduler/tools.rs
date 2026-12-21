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
pub(crate) use super::service::ScheduleService as SchedulerToolService;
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
        state.validate_scheduler_workspace_id(workspace)?;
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
mod tests {
    use super::schema::{interval_cron, one_off_cron, parse_notify, schedule_spec};
    use super::*;
    use std::sync::Mutex;

    use crate::chat_driver::{ChatDriverEvent, ChatSink};
    use crate::chat_resources::ChatResources;
    use crate::scheduler::{CronTaskStatus, set_task_workspace_metadata};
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
        controls: Arc<ScheduleControls>,
        fail_configure: std::sync::atomic::AtomicBool,
        wait_configure: std::sync::atomic::AtomicBool,
        configuring: tokio::sync::Notify,
        release: tokio::sync::Notify,
        cancel_on_describe: Mutex<Option<CancellationToken>>,
        enabled: bool,
        description: Mutex<Option<String>>,
        requests: Mutex<Vec<SchedulerNotificationRequest>>,
    }

    impl FakeNotifications {
        fn new(enabled: bool, description: Option<&str>) -> Arc<Self> {
            Arc::new(Self {
                controls: Arc::default(),
                fail_configure: Default::default(),
                wait_configure: Default::default(),
                configuring: Default::default(),
                release: Default::default(),
                cancel_on_describe: Mutex::default(),
                enabled,
                description: Mutex::new(description.map(str::to_owned)),
                requests: Mutex::new(Vec::new()),
            })
        }
    }

    impl SchedulerNotificationPort for FakeNotifications {
        fn controls(
            &self,
            _: &Arc<SchedulerRunner>,
            _: &str,
        ) -> Result<Arc<ScheduleControls>, String> {
            Ok(self.controls.clone())
        }
        fn revision(&self) -> Result<String, String> {
            Ok("verified-revision".into())
        }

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
                if self
                    .wait_configure
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    self.configuring.notify_one();
                    self.release.notified().await;
                }
                if self
                    .fail_configure
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err("injected notification failure".into());
                }
                Ok(SchedulerNotificationOutcome {
                    enabled: self.enabled,
                    channel: self.enabled.then(|| "weixin".to_string()),
                    description: self.enabled.then(|| "个人微信".to_string()),
                    configuration_revision: Some("verified-revision".to_string()),
                })
            })
        }

        fn describe<'a>(
            &'a self,
            _task_id: &'a str,
            _definition_id: &'a str,
        ) -> BoxFuture<'a, std::result::Result<Option<String>, String>> {
            Box::pin(async move {
                if let Some(cancel) = self
                    .cancel_on_describe
                    .lock()
                    .map_err(|_| "cancel lock")?
                    .take()
                {
                    cancel.cancel();
                }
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

    #[tokio::test]
    async fn legacy_compound_update_rejected_before_writing_either_owner() -> Result<()> {
        let (service, fake, runner) = service(true, Some("old-X")).await?;
        let ctx = resources();
        let task = CronTask::new("report", "0 9 * * *", "old-A");
        let id = task.id.clone();
        runner.add_task(task).await?;
        fake.fail_configure
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for paused in [false, true] {
            if paused {
                runner.set_status(&id, CronTaskStatus::Disabled).await?;
            }
            let original = service.task_by_id(&id).await?;
            for (field, value) in [
                ("prompt", json!("new-B")),
                ("cron_expr", json!("0 10 * * *")),
                ("name", json!("new report")),
                ("timezone", json!("UTC")),
            ] {
                for target in ["none", "weixin"] {
                    let params = ToolParameters::from([
                        ("id".into(), json!(id)),
                        (field.into(), value.clone()),
                        ("notify".into(), json!(target)),
                    ]);
                    let result = service.update(params, &ctx).await;
                    assert!(
                        result.is_err_and(|error| error.to_string().contains("non_atomic_update"))
                    );
                    assert_eq!(service.task_by_id(&id).await?, original);
                }
            }
        }
        assert!(
            fake.requests
                .lock()
                .map_err(|_| anyhow!("requests lock"))?
                .is_empty()
        );
        // 单独改绑确实命中故障注入。只能保留暂停和原正文，不能声称已成功。
        let params =
            ToolParameters::from([("id".into(), json!(id)), ("notify".into(), json!("weixin"))]);
        assert!(
            service
                .update(params, &ctx)
                .await
                .is_err_and(|e| e.to_string().contains("injected notification failure"))
        );
        assert_eq!(
            fake.requests
                .lock()
                .map_err(|_| anyhow!("requests lock"))?
                .len(),
            1
        );
        let after = service.task_by_id(&id).await?;
        assert_eq!(after.status, CronTaskStatus::Disabled);
        assert_eq!(after.prompt, "old-A");
        assert_eq!(
            fake.describe(&id, &after.definition_id)
                .await
                .map_err(anyhow::Error::msg)?
                .as_deref(),
            Some("old-X")
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_during_verification_does_not_commit_definition() -> Result<()> {
        let (service, fake, runner) = service(true, Some("old-X")).await?;
        let ctx = resources();
        let task = CronTask::new("report", "0 9 * * *", "old-A");
        let id = task.id.clone();
        runner.add_task(task).await?;
        let before = service.task_by_id(&id).await?;
        *fake
            .cancel_on_describe
            .lock()
            .map_err(|_| anyhow!("cancel lock"))? = Some(ctx.cancel.clone());
        let params =
            ToolParameters::from([("id".into(), json!(id)), ("prompt".into(), json!("new-B"))]);
        assert!(service.update(params, &ctx).await.is_err());
        assert!(ctx.cancel.is_cancelled());
        assert_eq!(service.task_by_id(&id).await?, before);
        assert!(
            service
                .delete(ToolParameters::from([("id".into(), json!(id))]), &ctx)
                .await
                .is_err()
        );
        assert_eq!(service.task_by_id(&id).await?, before);
        Ok(())
    }

    #[tokio::test]
    async fn monitor_with_colons_cannot_be_selected_by_name_or_id() -> Result<()> {
        let (service, fake, runner) = service(true, Some("old-X")).await?;
        let ctx = resources();
        let mut task = CronTask::new("report", "0 9 * * *", "plugin");
        task.id = "global:plugin-check:monitor".into();
        runner.add_task(task.clone()).await?;
        let original = runner.list_tasks().await;
        for (key, value) in [("id", task.id), ("task_name", task.name)] {
            let params = ToolParameters::from([
                (key.into(), json!(value)),
                ("notify".into(), json!("none")),
                ("paused".into(), json!(true)),
            ]);
            assert!(service.update(params.clone(), &ctx).await.is_err());
            assert!(service.pause(params.clone(), &ctx).await.is_err());
            assert!(service.delete(params.clone(), &ctx).await.is_err());
            assert!(service.run(params, &ctx).await.is_err());
        }
        assert_eq!(runner.list_tasks().await, original);
        assert!(
            fake.requests
                .lock()
                .map_err(|_| anyhow!("requests lock"))?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn binding_guards_stale_configuration_and_concurrent_resume() -> Result<()> {
        let (service, fake, runner) = service(true, Some("旧目标")).await?;
        let mut task = CronTask::new("report", "0 9 * * *", "A");
        task.status = CronTaskStatus::Disabled;
        let id = task.id.clone();
        runner.add_task(task).await?;
        let original = service.task_by_id(&id).await?;
        let mut request = SchedulerNotificationRequest {
            task_id: id.clone(),
            definition_id: original.definition_id.clone(),
            workspace_id: "global".into(),
            expected_revision: Some("stale".into()),
            target: SchedulerNotificationTarget::Channel("weixin".into()),
            source: None,
            wecom_target: None,
        };
        assert!(
            service
                .configure_notification(&original, request.clone())
                .await
                .is_err_and(|e| e.contains("configuration_conflict"))
        );
        assert_eq!(service.task_by_id(&id).await?, original);
        assert!(
            fake.requests
                .lock()
                .map_err(|_| anyhow!("requests lock"))?
                .is_empty()
        );

        let other = SchedulerToolService::new(runner, fake.clone());
        fake.wait_configure
            .store(true, std::sync::atomic::Ordering::SeqCst);
        request.expected_revision = Some("verified-revision".into());
        let before = original.clone();
        let operation =
            tokio::spawn(async move { other.configure_notification(&before, request).await });
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fake.configuring.notified(),
        )
        .await?;
        let paused = service.task_by_id(&id).await?;
        assert_eq!(paused.status, CronTaskStatus::Disabled);
        assert_eq!(paused.control_revision, original.control_revision + 1);
        assert!(
            service
                .set_enabled(&paused, true)
                .await
                .is_err_and(|e| e.contains("control_conflict"))
        );
        assert!(
            service
                .remove_definition(&paused)
                .await
                .is_err_and(|e| e.contains("control_conflict"))
        );
        fake.release.notify_one();
        let updated = operation.await?.map_err(anyhow::Error::msg)?;
        assert!(updated.enabled);
        assert_eq!(service.task_by_id(&id).await?, paused);
        assert!(
            service
                .set_enabled(&original, true)
                .await
                .is_err_and(|e| e.contains("definition_conflict"))
        );
        let enabled = service
            .set_enabled(&paused, true)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(enabled.status, CronTaskStatus::Enabled);
        assert_eq!(
            fake.requests
                .lock()
                .map_err(|_| anyhow!("requests lock"))?
                .len(),
            1
        );
        Ok(())
    }
}
