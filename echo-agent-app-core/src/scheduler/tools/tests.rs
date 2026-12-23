use super::schema::{interval_cron, one_off_cron, parse_notify, schedule_spec};
use super::*;
use std::sync::Mutex;

use crate::chat_driver::{ChatDriverEvent, ChatSink};
use crate::chat_resources::ChatResources;
use crate::scheduler::{CronTaskStatus, set_task_workspace_metadata};
use crate::workspace::WorkspaceExecutionScope;
use echo_agent::agent::CancellationToken;
use echo_agent::scheduler::{OccurrenceFireFn, SchedulerRunner};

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
    fn controls(&self, _: &Arc<SchedulerRunner>, _: &str) -> Result<Arc<ScheduleControls>, String> {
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

fn tool(service: &ScheduleService, operation: Operation) -> SchedulerTool {
    SchedulerTool {
        service: Arc::new(service.clone()),
        operation,
    }
}

async fn service(
    enabled: bool,
    description: Option<&str>,
) -> Result<(
    ScheduleService,
    Arc<FakeNotifications>,
    Arc<SchedulerRunner>,
)> {
    let fire: OccurrenceFireFn = Arc::new(|invocation| {
        Box::pin(async move { Ok(format!("executed {}", invocation.task.id)) })
    });
    let runner = Arc::new(
        SchedulerRunner::new_with_sqlite_definitions(
            crate::scheduler::open_business_schedule_store(
                &echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
                    echo_agent::sqlite::DatabaseKind::Workspace,
                    "schedule-tools",
                    Some("global"),
                )?,
            )?,
            CancellationToken::new(),
            fire,
            None,
        )
        .await?,
    );
    let fake = FakeNotifications::new(enabled, description);
    let notifications: Arc<dyn SchedulerNotificationPort> = fake.clone();
    Ok((
        ScheduleService::new(runner.clone(), notifications),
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
    ) -> BoxFuture<'_, echo_agent::error::Result<echo_agent::human_loop::HumanLoopResponse>> {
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
    let result = tool(&service, Operation::Create)
        .dispatch(daily(), &ctx)
        .await?;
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
        tool(&service, Operation::Create)
            .dispatch(params, &ctx)
            .await?;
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
        let result = tool(&service, Operation::Create)
            .dispatch(daily(), &ctx)
            .await?;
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
    ctx.notification_source = Some(crate::scheduler::notifications::ChannelNotificationSource {
        channel: "wecom".into(),
        account_id: "bot".into(),
        credential_generation: "old".into(),
        peer_id: "chat".into(),
        group: true,
        workspace_id: "global".into(),
    });
    tool(&service, Operation::Create)
        .dispatch(daily(), &ctx)
        .await?;
    assert!(
        fake.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
    let mut explicit = daily();
    explicit.insert("notify".into(), json!("source"));
    tool(&service, Operation::Create)
        .dispatch(explicit, &ctx)
        .await?;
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
    tool(&service, Operation::Create)
        .dispatch(invalid, &ctx)
        .await?;
    ctx.cancel.cancel();
    assert!(
        tool(&service, Operation::Create)
            .dispatch(daily(), &ctx)
            .await
            .is_err()
    );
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
async fn editing_schedule_preserves_binding_and_deferred_retarget_keeps_original() -> Result<()> {
    let (service, fake, _) = service(true, Some("微信")).await?;
    let (ctx, ui) = interactive(vec![answer("稍后手动设置")]);
    let mut params = daily();
    params.insert("notify".into(), json!("weixin"));
    let data = tool(&service, Operation::Create)
        .dispatch(params, &ctx)
        .await?
        .data
        .ok_or_else(|| anyhow!("missing task"))?;
    let id = data["task"]["id"].clone();
    tool(&service, Operation::Update)
        .dispatch(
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
    let result = tool(&service, Operation::Update)
        .dispatch(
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

    let created = tool(&service, Operation::Create)
        .dispatch(params, &resources)
        .await?;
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

    let listed = tool(&service, Operation::List)
        .dispatch(ToolParameters::new(), &resources)
        .await?;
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
    let paused = tool(&service, Operation::Pause)
        .dispatch(pause, &resources)
        .await?;
    assert_eq!(
        paused
            .data
            .ok_or_else(|| anyhow!("pause result missing data"))?["task"]["status"],
        "disabled"
    );

    let mut resume = ToolParameters::new();
    resume.insert("id".into(), json!(id));
    resume.insert("paused".into(), json!(false));
    let resumed = tool(&service, Operation::Pause)
        .dispatch(resume, &resources)
        .await?;
    assert_eq!(
        resumed
            .data
            .ok_or_else(|| anyhow!("resume result missing data"))?["task"]["status"],
        "enabled"
    );

    let mut update = ToolParameters::new();
    update.insert("id".into(), json!(id));
    update.insert("name".into(), json!("renamed"));
    let updated = tool(&service, Operation::Update)
        .dispatch(update, &resources)
        .await?;
    assert_eq!(
        updated
            .data
            .ok_or_else(|| anyhow!("update result missing data"))?["task"]["name"],
        "renamed"
    );

    let mut delete = ToolParameters::new();
    delete.insert("id".into(), json!(id));
    let deleted = tool(&service, Operation::Delete)
        .dispatch(delete, &resources)
        .await?;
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

    let created = tool(&service, Operation::Create)
        .dispatch(params, &resources)
        .await?;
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
    crate::scheduler::install_test_definition(&runner, other.clone()).await?;
    let result = tool(&service, Operation::List)
        .dispatch(ToolParameters::new(), &resources)
        .await?;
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
        assert!(
            tool(&service, Operation::Update)
                .dispatch(params.clone(), &resources)
                .await
                .is_err()
        );
        assert!(
            tool(&service, Operation::Pause)
                .dispatch(params.clone(), &resources)
                .await
                .is_err()
        );
        assert!(
            tool(&service, Operation::Run)
                .dispatch(params.clone(), &resources)
                .await
                .is_err()
        );
        assert!(
            tool(&service, Operation::Delete)
                .dispatch(params, &resources)
                .await
                .is_err()
        );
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
    crate::scheduler::install_test_definition(&runner, monitor.clone()).await?;

    let listed = tool(&service, Operation::List)
        .dispatch(ToolParameters::new(), &resources)
        .await?;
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
    assert!(
        tool(&service, Operation::Delete)
            .dispatch(delete, &resources)
            .await
            .is_err()
    );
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
    crate::scheduler::install_test_definition(&runner, task).await?;
    fake.fail_configure
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for paused in [false, true] {
        if paused {
            let current = service.task_by_id(&id).await?;
            service
                .set_enabled_checked(&current, false, &CancellationToken::new())
                .await
                .map_err(anyhow::Error::msg)?;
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
                let result = tool(&service, Operation::Update)
                    .dispatch(params, &ctx)
                    .await;
                assert!(result.is_err_and(|error| error.to_string().contains("non_atomic_update")));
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
        tool(&service, Operation::Update)
            .dispatch(params, &ctx)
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
    crate::scheduler::install_test_definition(&runner, task).await?;
    let before = service.task_by_id(&id).await?;
    *fake
        .cancel_on_describe
        .lock()
        .map_err(|_| anyhow!("cancel lock"))? = Some(ctx.cancel.clone());
    let params =
        ToolParameters::from([("id".into(), json!(id)), ("prompt".into(), json!("new-B"))]);
    assert!(
        tool(&service, Operation::Update)
            .dispatch(params, &ctx)
            .await
            .is_err()
    );
    assert!(ctx.cancel.is_cancelled());
    assert_eq!(service.task_by_id(&id).await?, before);
    assert!(
        tool(&service, Operation::Delete)
            .dispatch(ToolParameters::from([("id".into(), json!(id))]), &ctx)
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
    crate::scheduler::install_test_definition(&runner, task.clone()).await?;
    let original = runner.list_tasks().await;
    for (key, value) in [("id", task.id), ("task_name", task.name)] {
        let params = ToolParameters::from([
            (key.into(), json!(value)),
            ("notify".into(), json!("none")),
            ("paused".into(), json!(true)),
        ]);
        assert!(
            tool(&service, Operation::Update)
                .dispatch(params.clone(), &ctx)
                .await
                .is_err()
        );
        assert!(
            tool(&service, Operation::Pause)
                .dispatch(params.clone(), &ctx)
                .await
                .is_err()
        );
        assert!(
            tool(&service, Operation::Delete)
                .dispatch(params.clone(), &ctx)
                .await
                .is_err()
        );
        assert!(
            tool(&service, Operation::Run)
                .dispatch(params, &ctx)
                .await
                .is_err()
        );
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
    crate::scheduler::install_test_definition(&runner, task).await?;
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

    let other = ScheduleService::new(runner, fake.clone());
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
            .set_enabled_checked(&paused, true, &CancellationToken::new())
            .await
            .is_err_and(|e| e.contains("control_conflict"))
    );
    assert!(
        service
            .remove_checked(&paused, &CancellationToken::new())
            .await
            .is_err_and(|e| e.contains("control_conflict"))
    );
    fake.release.notify_one();
    let updated = operation.await?.map_err(anyhow::Error::msg)?;
    assert!(updated.enabled);
    assert_eq!(service.task_by_id(&id).await?, paused);
    assert!(
        service
            .set_enabled_checked(&original, true, &CancellationToken::new())
            .await
            .is_err_and(|e| e.contains("definition_conflict"))
    );
    let enabled = service
        .set_enabled_checked(&paused, true, &CancellationToken::new())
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

/// 框架独立文件后端仍可独立使用。产品操作缺少定义修订保护时不得改走旧写接口。
#[tokio::test]
async fn unsupported_definition_transactions_cannot_mutate_the_standalone_runner() -> Result<()> {
    use echo_agent::scheduler::{CronTaskEdit, CronTaskStore, SchedulerEditError};
    let root = tempfile::tempdir()?;
    let file = root.path().join("standalone.json");
    let cancel = CancellationToken::new();
    let runner = Arc::new(
        SchedulerRunner::new_with_occurrence_context(
            CronTaskStore::new().with_path(file.clone()),
            cancel.clone(),
            Arc::new(|_| Box::pin(async { Ok(String::new()) })),
        )
        .await?,
    );
    let original = CronTask::new("private schedule", "0 9 * * *", "old");
    let id = original.id.clone();
    runner.add_task(original).await?;
    let mut monitor = CronTask::new("plugin: old", "0 9 * * *", "old");
    monitor.id = "global:plugin-fixture-old".into();
    runner.add_task(monitor.clone()).await?;
    let tasks_before = runner.list_tasks().await;
    let bytes_before = std::fs::read(&file)?;
    let notifications = FakeNotifications::new(true, None);
    let service = ScheduleService::new(runner.clone(), notifications.clone());
    let current = service.task_by_id(&id).await?;
    assert_eq!(current.status, CronTaskStatus::Enabled);
    assert!(
        service
            .set_enabled_checked(&current, false, &cancel)
            .await
            .is_err_and(|e| e.contains("unsupported"))
    );
    assert!(
        service
            .remove_checked(&current, &cancel)
            .await
            .is_err_and(|e| e.contains("unsupported"))
    );
    let edit = CronTaskEdit {
        name: current.name.clone(),
        cron_expr: current.cron_expr.clone(),
        prompt: "new".into(),
        metadata: None,
        timezone: None,
    };
    // 先核实启用中的定义确实需要目的地，再抵达行级事务的能力检查。
    let missing = service.edit_definition(&current, edit.clone()).await;
    assert!(
        matches!(&missing, Err(SchedulerEditError::NotCommitted(e))
            if e.to_string().contains("请先配置并验证 IM 通知目的地")),
        "unexpected destination check: {missing:?}"
    );
    assert_eq!(runner.list_tasks().await, tasks_before);
    assert_eq!(std::fs::read(&file)?, bytes_before);
    *notifications
        .description
        .lock()
        .map_err(|_| anyhow!("description lock"))? = Some("verified destination".to_string());
    let unsupported = service.edit_definition(&current, edit).await;
    assert!(
        matches!(&unsupported, Err(SchedulerEditError::NotCommitted(e))
            if e.to_string().contains("unsupported")),
        "unexpected definition check: {unsupported:?}"
    );
    assert!(
        crate::scheduler::apply_plugin_monitor_retire(&runner, &monitor.id)
            .await
            .is_err_and(|e| e.contains("unsupported"))
    );
    monitor.id = "global:plugin-fixture-new".into();
    assert!(
        crate::scheduler::apply_plugin_monitor_create(&runner, monitor)
            .await
            .is_err_and(|e| e.contains("unsupported"))
    );
    assert_eq!(runner.list_tasks().await, tasks_before);
    assert_eq!(std::fs::read(&file)?, bytes_before);
    Ok(())
}
