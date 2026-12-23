//! 在隔离的应用配置与原 SQLite 调度表上制造接纳、暂停、改绑交错。
//! 仅调用冻结与校验，不连接账号、不执行模型或发送消息。

use super::binding::{BindingAdmissionHost, freeze_from_host_snapshot};
use super::notifications::{
    ChannelNotificationSource, SchedulerNotificationRequest, SchedulerNotificationTarget,
};
use super::*;
use crate::channel_runtime::ChannelRuntime;
use crate::state::AppState;
use echo_agent::agent::{CancellationToken, ReactAgentBuilder};
use echo_agent::scheduler::{
    CronTaskEdit, ExpectedDefinition, OccurrenceFireFn, ScheduleOccurrenceDraft, ScheduleStore,
    SchedulerInvocation, SchedulerTrigger,
};
use std::sync::Arc;

fn source(peer: &str) -> ChannelNotificationSource {
    ChannelNotificationSource {
        channel: "dingtalk".into(),
        account_id: "fixture-bot".into(),
        credential_generation: "gen-1".into(),
        peer_id: peer.into(),
        group: false,
        workspace_id: "global".into(),
    }
}

fn application(root: &std::path::Path) -> anyhow::Result<AppState> {
    let conversations = crate::infra::create_conversation_store_in(root)?;
    let runtime = crate::infra::create_runtime_state_store_in(root)?;
    let agent = crate::agent_handle::AgentHandle::new(
        ReactAgentBuilder::new()
            .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
            .conversation_store(conversations.clone())
            .state_store(runtime.clone())
            .build()?,
    );
    Ok(AppState::from_shared(
        agent,
        None,
        Arc::new(crate::hitl::HitlDispatcher::new()),
        Some(conversations),
        Some(runtime),
        Default::default(),
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            root.join("mcp.json"),
            Default::default(),
        )),
        crate::product_data_io::ProductDataIoService::new(),
    )?
    .with_config_path(root.join("eko.yaml")))
}

async fn install(
    mut state: AppState,
    task: CronTask,
    store: Arc<SqliteScheduleStore>,
    fire: OccurrenceFireFn,
) -> anyhow::Result<(Arc<AppState>, Arc<ChannelRuntime>, CronTask)> {
    let runner = Arc::new(
        SchedulerRunner::new_with_sqlite_definitions(
            (*store).clone(),
            state.scheduler.cancel_token.clone(),
            fire,
            Some(Arc::new(BindingAdmissionHost::new(
                state.scheduler.cron_runtime.clone(),
            ))),
        )
        .await?,
    );
    state
        .config
        .app_config
        .write()
        .await
        .channels
        .scheduled_im
        .insert(task.id.clone(), source("X"));
    install_test_definition(&runner, task).await?;
    let original = runner
        .list_tasks()
        .await
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no task"))?;
    state.scheduler.runner = Some(runner);
    let state = Arc::new(state);
    state
        .scheduler
        .cron_runtime
        .bind(&state)
        .map_err(anyhow::Error::msg)?;
    let channels = Arc::new(ChannelRuntime::new(&state));
    state
        .scheduler
        .weixin_notifications
        .bind(&state, &channels)
        .map_err(anyhow::Error::msg)?;
    Ok((state, channels, original))
}

fn protected_store(state: &AppState) -> anyhow::Result<Arc<SqliteScheduleStore>> {
    let db = state
        .workspace_access()
        .global_chat_runtime()
        .business_database();
    Ok(Arc::new(
        open_business_schedule_store(&db)?
            .with_authoritative_definitions()
            .with_admission_host(Arc::new(BindingAdmissionHost::new(
                state.scheduler.cron_runtime.clone(),
            ))),
    ))
}

fn clear(state: &AppState, task: &CronTask) -> SchedulerNotificationRequest {
    SchedulerNotificationRequest {
        task_id: task.id.clone(),
        definition_id: task.definition_id.clone(),
        workspace_id: "global".into(),
        expected_revision: Some(state.config.configuration_revision()),
        target: SchedulerNotificationTarget::None,
        source: None,
        wecom_target: None,
    }
}

#[tokio::test]
async fn admitted_manual_before_first_run_blocks_clear_and_rebind() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let state = application(root.path())?;
    let store = protected_store(&state)?;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let fire: OccurrenceFireFn = {
        let (entered, release) = (entered.clone(), release.clone());
        let sender = state.scheduler.weixin_notifications.clone();
        let binding = state.scheduler.cron_runtime.clone();
        Arc::new(move |invocation| {
            let (entered, release) = (entered.clone(), release.clone());
            let (sender, binding) = (sender.clone(), binding.clone());
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                let target =
                    freeze_from_host_snapshot(&binding, sender.as_ref(), &invocation, "global")
                        .await
                        .map_err(echo_agent::error::ReactError::Other)?
                        .ok_or_else(|| echo_agent::error::ReactError::Other("no target".into()))?;
                Ok(format!("{}:{}", invocation.task.prompt, target.peer_id))
            })
        })
    };
    let mut task = CronTask::new("report", "0 9 * * *", "A");
    set_task_workspace_metadata(&mut task, "global").map_err(anyhow::Error::msg)?;
    let (state, _channels, original) = install(state, task, store.clone(), fire).await?;
    let service = ScheduleService::for_app(&state).map_err(anyhow::Error::msg)?;
    let runner = service.runner.clone();
    let id = original.id.clone();
    let execution = tokio::spawn(async move { runner.run_once_with_receipt(&id).await });
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified()).await?;
    let mut replace = clear(&state, &original);
    replace.target = SchedulerNotificationTarget::Source;
    replace.source = Some(source("Y"));
    assert!(
        service
            .configure_notification(&original, replace.clone())
            .await
            .is_err_and(|e| e.contains("pause_required"))
    );
    assert!(
        service
            .configure_notification(&original, clear(&state, &original))
            .await
            .is_err_and(|e| e.contains("occurrence_pending"))
    );
    let paused = service.task_by_id(&original.id).await?;
    assert_eq!(paused.status, CronTaskStatus::Disabled);
    assert_eq!(paused.definition_id, original.definition_id);
    assert_eq!(paused.control_revision, original.control_revision + 1);
    assert!(
        service
            .configure_notification(&paused, replace)
            .await
            .is_err_and(|e| e.contains("occurrence_pending"))
    );
    assert_eq!(service.task_by_id(&original.id).await?, paused);
    assert!(
        service
            .set_enabled_checked(&original, true, &CancellationToken::new())
            .await
            .is_err()
    );
    assert!(
        service
            .edit_definition(
                &original,
                CronTaskEdit {
                    name: original.name.clone(),
                    cron_expr: original.cron_expr.clone(),
                    prompt: "B".into(),
                    metadata: None,
                    timezone: None,
                }
            )
            .await
            .is_err()
    );
    assert_eq!(
        state
            .config
            .app_config
            .read()
            .await
            .channels
            .scheduled_im
            .get(&original.id),
        Some(&source("X"))
    );
    release.notify_one();
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(10), execution).await???;
    assert_eq!(receipt.result, "A:X");
    assert_eq!(store.history_snapshot()?, 1);
    assert!(store.unsettled_occurrences(1)?.is_empty());
    assert_eq!(service.task_by_id(&original.id).await?.prompt, "A");
    Ok(())
}

#[tokio::test]
async fn old_slot_without_run_never_uses_later_target_or_reopened_owner() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let state = application(root.path())?;
    let store = protected_store(&state)?;
    let task = CronTask::new("report", "0 9 * * *", "A");
    let (state, _channels, task) = install(
        state,
        task,
        store.clone(),
        Arc::new(|_| Box::pin(async { Ok(String::new()) })),
    )
    .await?;
    let at = chrono::Utc::now();
    let draft = ScheduleOccurrenceDraft {
        schedule_id: task.id.clone(),
        generation: task.definition_id.clone(),
        occurrence_id: None,
        scheduled_at: at,
        payload: serde_json::json!({"task":task, "control_revision":task.control_revision, "scheduled_at":at, "trigger":"scheduled"}),
    };
    let admitted = store.admit_occurrence(&draft)?;
    assert!(admitted.was_enqueued());
    let mut admitted_payload = admitted.occurrence().payload.clone();
    let snapshot = admitted_payload
        .as_object_mut()
        .and_then(|obj| obj.remove(echo_agent::scheduler::HOST_SNAPSHOT_FIELD))
        .ok_or_else(|| anyhow::anyhow!("missing durable host snapshot"))?;
    assert_eq!(admitted_payload, draft.payload);
    let mut invocation = SchedulerInvocation::new(
        draft.canonical_occurrence_id(),
        task.clone(),
        at,
        SchedulerTrigger::Scheduled,
    );
    let sender = state.scheduler.weixin_notifications.as_ref();
    let missing = invocation.clone();
    invocation.host_snapshot = Some(snapshot);
    let binding = &state.scheduler.cron_runtime;
    let original = freeze_from_host_snapshot(binding, sender, &invocation, "global")
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(original.map(|v| v.peer_id).as_deref(), Some("X"));
    let mut changed = invocation.clone();
    changed.task.prompt = "B".into();
    assert!(
        freeze_from_host_snapshot(binding, sender, &changed, "global")
            .await
            .is_err_and(|e| e.contains("binding_unconfirmed"))
    );
    let reopened = protected_store(&state)?;
    let read_back = reopened.admit_occurrence(&draft)?;
    assert!(!read_back.was_enqueued());
    assert_eq!(
        read_back.occurrence().payload,
        admitted.occurrence().payload
    );
    assert!(
        freeze_from_host_snapshot(binding, sender, &missing, "global")
            .await
            .is_err_and(|e| e.contains("binding_unconfirmed"))
    );
    // 模拟旧调用方在首次创建 Run 前强行换绑。即使定义号不变也不得采用 Y。
    state
        .config
        .app_config
        .write()
        .await
        .channels
        .scheduled_im
        .insert(task.id.clone(), source("Y"));
    assert!(!store.admit_occurrence(&draft)?.was_enqueued());
    assert!(
        freeze_from_host_snapshot(binding, sender, &invocation, "global")
            .await
            .is_err_and(|e| e.contains("binding_unconfirmed"))
    );
    assert_eq!(store.history_snapshot()?, 1);
    Ok(())
}

#[tokio::test]
async fn query_commit_reports_facts_at_the_original_identity() -> anyhow::Result<()> {
    use super::service::CommitQuery;

    let root = tempfile::tempdir()?;
    let state = application(root.path())?;
    let store = protected_store(&state)?;
    let mut task = CronTask::new("report", "0 9 * * *", "A");
    set_task_workspace_metadata(&mut task, "global").map_err(anyhow::Error::msg)?;
    let fire: OccurrenceFireFn = Arc::new(|_| Box::pin(async { Ok(String::new()) }));
    let (state, _channels, original) = install(state, task, store, fire).await?;
    let service = ScheduleService::for_app(&state).map_err(anyhow::Error::msg)?;

    assert!(matches!(
        service.query_commit(&original).await,
        CommitQuery::AtExpected(_)
    ));
    // After an applied change the original identity has moved; a query is
    // read-only and reports the fresh snapshot instead of retrying the write.
    let paused = service
        .set_enabled_checked(&original, false, &CancellationToken::new())
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(matches!(
        service.query_commit(&original).await,
        CommitQuery::Moved(snapshot) if snapshot.task.control_revision == paused.control_revision
    ));
    assert!(matches!(
        service.query_commit(&paused).await,
        CommitQuery::AtExpected(_)
    ));
    let mut missing = original.clone();
    missing.id = "this-task-never-existed".to_string();
    assert!(matches!(
        service.query_commit(&missing).await,
        CommitQuery::Missing
    ));
    let mut foreign = original.clone();
    set_task_workspace_metadata(&mut foreign, "another").map_err(anyhow::Error::msg)?;
    assert!(matches!(
        service.query_commit(&foreign).await,
        CommitQuery::Unavailable(_)
    ));
    for (task, label) in [
        (&original, "原任务版本已变化"),
        (&paused, "当前仍为原版本"),
        (&missing, "未找到原任务"),
        (&foreign, "暂时无法核实原任务"),
    ] {
        let error = echo_agent::scheduler::SchedulerEditError::CommitOutcomeUnknown(
            echo_agent::error::ReactError::Other("lost receipt".into()),
        );
        let projected = service.resolve_edit_error(task, error).await.to_string();
        assert!(
            projected.starts_with("commit_outcome_unknown:") && projected.contains(label),
            "{projected}"
        );
    }
    assert_eq!(
        service.task_by_id(&original.id).await?.control_revision,
        paused.control_revision
    );
    Ok(())
}

#[tokio::test]
async fn plugin_monitor_writes_use_the_definition_change_api() -> anyhow::Result<()> {
    use echo_agent::agent::CancellationToken;

    let fire: OccurrenceFireFn = Arc::new(|_| Box::pin(async { Ok(String::new()) }));
    let runner = Arc::new(
        SchedulerRunner::new_with_sqlite_definitions(
            open_business_schedule_store(
                &echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
                    echo_agent::sqlite::DatabaseKind::Workspace,
                    "plugin-contract",
                    Some("global"),
                )?,
            )?,
            CancellationToken::new(),
            fire,
            None,
        )
        .await?,
    );
    let mut monitor = CronTask::new("plugin: daily", "0 9 * * *", "plugin work");
    monitor.id = "global:plugin-demo-daily".to_string();
    crate::scheduler::apply_plugin_monitor_create(&runner, monitor.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert!(
        runner
            .list_tasks()
            .await
            .iter()
            .any(|task| task.id == monitor.id)
    );
    assert!(
        crate::scheduler::apply_plugin_monitor_retire(&runner, &monitor.id)
            .await
            .map_err(anyhow::Error::msg)?
    );
    assert!(
        runner
            .list_tasks()
            .await
            .iter()
            .all(|task| task.id != monitor.id)
    );
    assert!(
        !crate::scheduler::apply_plugin_monitor_retire(&runner, &monitor.id)
            .await
            .map_err(anyhow::Error::msg)?
    );
    Ok(())
}

fn test_caller(workspace_id: &str) -> super::ScheduleCaller {
    super::ScheduleCaller {
        workspace_id: workspace_id.to_string(),
        cancel: CancellationToken::new(),
        notification_source: None,
        human_loop: None,
    }
}

#[tokio::test]
async fn update_schedule_with_stale_expected_writes_nothing() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let state = application(root.path())?;
    let store = protected_store(&state)?;
    let mut task = CronTask::new("report", "0 9 * * *", "A");
    set_task_workspace_metadata(&mut task, "global").map_err(anyhow::Error::msg)?;
    let fire: OccurrenceFireFn = Arc::new(|_| Box::pin(async { Ok(String::new()) }));
    let (state, _channels, original) = install(state, task, store, fire).await?;
    let service = ScheduleService::for_app(&state).map_err(anyhow::Error::msg)?;
    let caller = test_caller("global");
    let mut stale = ExpectedDefinition::from_task(&original);
    stale.control_revision += 1;

    let update = super::UpdateInput {
        selector: super::TaskSelector::Id(original.id.clone()),
        name: Some("renamed".into()),
        prompt: None,
        spec: None,
        timezone: None,
        notify: None,
        notify_recipient: None,
        notify_group: None,
        expected: Some(stale.clone()),
    };
    let error = service
        .update_schedule(update, &caller)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("stale update was accepted"))?;
    assert!(error.to_string().contains("definition_conflict"), "{error}");
    assert_eq!(service.task_by_id(&original.id).await?, original);

    let pause = super::PauseInput {
        selector: super::TaskSelector::Id(original.id.clone()),
        paused: true,
        expected: Some(stale.clone()),
    };
    let error = service
        .set_paused(pause, &caller)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("stale pause was accepted"))?;
    assert!(error.to_string().contains("definition_conflict"), "{error}");
    assert_eq!(service.task_by_id(&original.id).await?, original);

    let delete = super::SelectorInput {
        selector: super::TaskSelector::Id(original.id.clone()),
        expected: Some(stale.clone()),
    };
    let error = service
        .delete_schedule(delete, &caller)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("stale delete was accepted"))?;
    assert!(error.to_string().contains("definition_conflict"), "{error}");
    assert_eq!(service.task_by_id(&original.id).await?, original);

    let run = super::SelectorInput {
        selector: super::TaskSelector::Id(original.id.clone()),
        expected: Some(stale),
    };
    let error = service
        .run_schedule(run, &caller)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("stale run was accepted"))?;
    assert!(error.to_string().contains("definition_conflict"), "{error}");
    assert_eq!(service.task_by_id(&original.id).await?, original);

    // A matching expected version still writes (pause succeeds).
    let fresh = ExpectedDefinition::from_task(&original);
    let paused = service
        .set_paused(
            super::PauseInput {
                selector: super::TaskSelector::Id(original.id.clone()),
                paused: true,
                expected: Some(fresh),
            },
            &caller,
        )
        .await
        .map_err(|error| anyhow::anyhow!("fresh pause failed: {error}"))?;
    assert!(paused.data.is_some());
    assert_eq!(
        service.task_by_id(&original.id).await?.status,
        CronTaskStatus::Disabled
    );
    Ok(())
}

#[tokio::test]
async fn list_task_snapshots_is_one_batch_across_workspaces_without_plugins() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let state = application(root.path())?;
    let store = protected_store(&state)?;
    let mut task = CronTask::new("report", "0 9 * * *", "A");
    set_task_workspace_metadata(&mut task, "global").map_err(anyhow::Error::msg)?;
    let fire: OccurrenceFireFn = Arc::new(|_| Box::pin(async { Ok(String::new()) }));
    let (state, _channels, original) = install(state, task, store, fire).await?;
    let runner = state
        .scheduler
        .runner
        .clone()
        .ok_or_else(|| anyhow::anyhow!("scheduler runner missing"))?;
    let mut other = CronTask::new("other workspace", "0 9 * * *", "B");
    set_task_workspace_metadata(&mut other, "project-a").map_err(anyhow::Error::msg)?;
    install_test_definition(&runner, other.clone()).await?;
    let mut monitor = CronTask::new("plugin monitor", "0 9 * * *", "plugin work");
    monitor.id = "global:plugin-demo-daily".to_string();
    install_test_definition(&runner, monitor.clone()).await?;

    {
        let mut config = state.config.app_config.write().await;
        let channels = &mut config.channels;
        channels.dingtalk.enabled = true;
        channels.dingtalk.client_id = "fixture-bot".into();
        channels.dingtalk.client_secret = "test-secret".into();
        let (_, generation) = super::notifications::channel_identity(channels, "dingtalk")
            .ok_or_else(|| anyhow::anyhow!("missing fixture identity"))?;
        channels
            .scheduled_im
            .get_mut(&original.id)
            .ok_or_else(|| anyhow::anyhow!("missing source"))?
            .credential_generation = generation;
    }
    let service = ScheduleService::for_app(&state).map_err(anyhow::Error::msg)?;
    let snapshots = service.list_task_snapshots().await;
    assert_eq!(snapshots.len(), 2);
    assert!(snapshots.iter().any(|s| s.task.id == original.id));
    assert!(snapshots.iter().any(|s| s.task.id == other.id));
    assert!(snapshots.iter().all(|s| s.task.id != monitor.id));
    // `install` seeds `channels.scheduled_im[original.id] = source("X")`; the
    // second task has no binding. The batch summary must stay aligned with its
    // task: bound (dingtalk source) for the original, unbound for the other.
    let original_snapshot = snapshots
        .iter()
        .find(|snapshot| snapshot.task.id == original.id)
        .ok_or_else(|| anyhow::anyhow!("original task snapshot missing"))?;
    let other_snapshot = snapshots
        .iter()
        .find(|snapshot| snapshot.task.id == other.id)
        .ok_or_else(|| anyhow::anyhow!("other task snapshot missing"))?;
    assert_eq!(original_snapshot.binding.state, "bound");
    assert_eq!(
        original_snapshot.binding.description.as_deref(),
        Some("钉钉会话")
    );
    assert_eq!(other_snapshot.binding.state, "unbound");
    for (enabled, secret, peer) in [
        (false, "test-secret", "X"),
        (true, "rotated", "X"),
        (true, "test-secret", " X"),
    ] {
        {
            let mut config = state.config.app_config.write().await;
            let channels = &mut config.channels;
            channels.dingtalk.enabled = enabled;
            channels.dingtalk.client_secret = secret.into();
            channels
                .scheduled_im
                .get_mut(&original.id)
                .ok_or_else(|| anyhow::anyhow!("missing source"))?
                .peer_id = peer.into();
        }
        let rows = service.list_task_snapshots().await;
        let row = rows
            .iter()
            .find(|row| row.task.id == original.id)
            .ok_or_else(|| anyhow::anyhow!("missing snapshot"))?;
        assert_eq!(row.binding.state, "invalid");
    }
    Ok(())
}

#[tokio::test]
async fn expired_once_task_name_edit_does_not_renormalize_schedule() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let state = application(root.path())?;
    let store = protected_store(&state)?;
    let mut task = CronTask::new("expired once", "0 0 9 1 1 * 2020", "A");
    task.status = CronTaskStatus::Disabled;
    set_task_workspace_metadata(&mut task, "global").map_err(anyhow::Error::msg)?;
    let fire: OccurrenceFireFn = Arc::new(|_| Box::pin(async { Ok(String::new()) }));
    let (state, _channels, original) = install(state, task, store, fire).await?;
    let service = ScheduleService::for_app(&state).map_err(anyhow::Error::msg)?;
    let caller = test_caller("global");
    let input = super::UpdateInput {
        selector: super::TaskSelector::Id(original.id.clone()),
        name: Some("renamed".into()),
        prompt: None,
        spec: None,
        timezone: None,
        notify: None,
        notify_recipient: None,
        notify_group: None,
        expected: Some(ExpectedDefinition::from_task(&original)),
    };
    service
        .update_schedule(input, &caller)
        .await
        .map_err(|error| anyhow::anyhow!("expired name-only edit failed: {error}"))?;
    let updated = service.task_by_id(&original.id).await?;
    assert_eq!(updated.name, "renamed");
    assert_eq!(updated.cron_expr, original.cron_expr);
    assert_eq!(updated.timezone, original.timezone);
    assert_eq!(updated.status, CronTaskStatus::Disabled);
    Ok(())
}

#[tokio::test]
async fn same_named_tasks_keep_exact_workspace_through_edit_and_reload() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let mut app = application(root.path())?;
    app.workspace.registry = Arc::new(
        crate::workspace::registry::WorkspaceRegistry::with_base_dir(root.path().join("registry"))?,
    );
    let register = |name: &str| -> anyhow::Result<String> {
        let path = root.path().join(name);
        std::fs::create_dir_all(&path)?;
        Ok(app
            .workspace
            .registry
            .create_at(name, crate::workspace::WorkspaceKind::General, path)?
            .id
            .as_str()
            .to_owned())
    };
    let first = register("project-a")?;
    let second = register("project-b")?;
    assert_ne!(first, second);
    let store = protected_store(&app)?;
    let scoped = |scope: &str| -> anyhow::Result<CronTask> {
        let mut task = CronTask::new("same name", "0 9 * * *", scope);
        task.status = CronTaskStatus::Disabled;
        set_task_workspace_metadata(&mut task, scope).map_err(anyhow::Error::msg)?;
        Ok(task)
    };
    let fire: OccurrenceFireFn = Arc::new(|_| Box::pin(async { Ok(String::new()) }));
    let (state, _channels, global) = install(app, scoped("global")?, store, fire).await?;
    let service = ScheduleService::for_app(&state).map_err(anyhow::Error::msg)?;
    let a = scoped(&first)?;
    let b = scoped(&second)?;
    for task in [&a, &b] {
        install_test_definition(&service.runner, task.clone()).await?;
    }
    let edit = |selector| super::UpdateInput {
        selector,
        name: None,
        prompt: Some("A only".into()),
        spec: None,
        timezone: None,
        notify: None,
        notify_recipient: None,
        notify_group: None,
        expected: None,
    };
    let caller = test_caller(&first);
    assert!(
        service
            .update_schedule(edit(super::TaskSelector::Id(b.id.clone())), &caller)
            .await
            .is_err()
    );
    service
        .update_schedule(edit(super::TaskSelector::Name("same name".into())), &caller)
        .await?;
    service.runner.reload().await?;
    assert_eq!(service.task_by_id(&a.id).await?.prompt, "A only");
    assert_eq!(service.task_by_id(&b.id).await?.prompt, second);
    assert_eq!(service.task_by_id(&global.id).await?.prompt, "global");
    install_test_definition(&service.runner, scoped(&first)?).await?;
    assert!(
        service
            .update_schedule(edit(super::TaskSelector::Name("same name".into())), &caller)
            .await
            .is_err()
    );
    Ok(())
}
