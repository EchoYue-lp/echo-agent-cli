//! EKO-only composition adapter from the original scheduler to ChannelRuntime.
//! It owns neither occurrences nor a second delivery queue/journal.

use std::sync::{Arc, OnceLock, Weak};

use echo_agent::agent::CancellationToken;
use echo_agent::channels::weixin::{WeixinContextRef, WeixinSendOutcome, encode_target};
use echo_agent::channels::{ChatType, OutboundMessage};
use echo_agent::scheduler::SchedulerInvocation;
use futures::future::BoxFuture;

use crate::channel_runtime::ChannelRuntime;
use crate::config::{WecomDestination, WeixinChannelConfig};
use crate::scheduler::notifications::{ChannelNotificationSource, SourceChannel};
use crate::scheduler::notifications::{
    SchedulerNotificationOutcome, SchedulerNotificationRequest, SchedulerNotificationTarget,
};
use crate::state::AppState;

fn freeze_source(
    source: &ChannelNotificationSource,
    definition: &str,
    workspace: &str,
) -> Result<WeixinDeliveryTarget, String> {
    let route = source.route()?;
    if source.workspace_id != workspace
        || source.account_id.trim().is_empty()
        || source.credential_generation.trim().is_empty()
    {
        return Err("原会话已失效或工作区不匹配".into());
    }
    Ok(WeixinDeliveryTarget {
        channel_conversation: route.conversation(&source.account_id, &source.peer_id),
        source_im: Some(route),
        wecom: None,
        account_id: source.account_id.clone(),
        credential_generation: source.credential_generation.clone(),
        peer_id: source.peer_id.clone(),
        context_ref: String::new(),
        workspace_id: workspace.into(),
        definition_id: definition.into(),
    })
}

use crate::tasks::task_runtime::weixin_delivery::WecomRoute;
use crate::tasks::task_runtime::weixin_delivery::{WeixinCronDelivery, WeixinDeliveryTarget};
use echo_agent::channels::wecom::{SendResult, target as wecom_target};

struct OriginalOwners {
    state: Weak<AppState>,
    channels: Weak<ChannelRuntime>,
}

/// Scheduler construction precedes Arc<AppState>/ChannelRuntime publication.
/// This one binding closes that composition gap without retaining either root.
/// An early callback waits inside its original scheduler-owned future; it
/// cannot freeze None or fail an ordinary occurrence merely because bootstrap
/// has not published its owners yet. Original scheduler cancellation also ends
/// this wait, including rollback before a ChannelRuntime exists.
#[derive(Default)]
pub(crate) struct WeixinCronBinding {
    owners: OnceLock<OriginalOwners>,
    ready: tokio::sync::Notify,
    shutdown: CancellationToken,
}

impl WeixinCronBinding {
    pub(crate) fn new(shutdown: CancellationToken) -> Self {
        Self {
            shutdown,
            ..Self::default()
        }
    }

    pub(crate) fn is_bound(&self) -> bool {
        self.owners.get().is_some()
    }

    pub(crate) fn bind(
        &self,
        state: &Arc<AppState>,
        channels: &Arc<ChannelRuntime>,
    ) -> Result<(), String> {
        let owners = OriginalOwners {
            state: Arc::downgrade(state),
            channels: Arc::downgrade(channels),
        };
        if let Some(existing) = self.owners.get() {
            return if existing.state.ptr_eq(&owners.state)
                && existing.channels.ptr_eq(&owners.channels)
            {
                Ok(())
            } else {
                Err("Weixin cron composition is already bound to another application".to_owned())
            };
        }
        self.owners
            .set(owners)
            .map_err(|_| "Weixin cron composition was already published".to_owned())?;
        self.ready.notify_waiters();
        Ok(())
    }

    async fn original_owners(&self) -> Result<(Arc<AppState>, Arc<ChannelRuntime>), String> {
        loop {
            // Register before inspecting OnceLock so publication between the
            // inspection and await cannot be missed by notify_waiters.
            let ready = self.ready.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.shutdown.is_cancelled() {
                return Err("Weixin cron scheduler is shutting down".to_owned());
            }
            if let Some(owners) = self.owners.get() {
                let state = owners
                    .state
                    .upgrade()
                    .ok_or_else(|| "Weixin cron application owner is unavailable".to_owned())?;
                let channels = owners
                    .channels
                    .upgrade()
                    .ok_or_else(|| "Weixin cron channel owner is unavailable".to_owned())?;
                return Ok((state, channels));
            }
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {
                    return Err("Weixin cron scheduler is shutting down".to_owned());
                }
                _ = ready => {}
            }
        }
    }
}

fn freeze_wecom(
    destination: &WecomDestination,
    definition: &str,
    background: bool,
) -> WeixinDeliveryTarget {
    let kind = if destination.group {
        ChatType::Group
    } else {
        ChatType::Direct
    };
    WeixinDeliveryTarget {
        source_im: None,
        wecom: Some(WecomRoute {
            group: destination.group,
            background_run: background.then(|| definition.to_owned()),
        }),
        account_id: destination.bot_id.clone(),
        credential_generation: destination.generation.clone(),
        peer_id: destination.peer.clone(),
        context_ref: String::new(),
        workspace_id: destination.workspace_id.clone(),
        channel_conversation: wecom_target(&destination.bot_id, kind, &destination.peer),
        definition_id: definition.to_owned(),
    }
}

impl WeixinCronBinding {
    pub(crate) async fn freeze_background(
        &self,
        run_id: &str,
        workspace_id: &str,
    ) -> Option<WeixinDeliveryTarget> {
        let state = self.owners.get()?.state.upgrade()?;
        let config = state.config.app_config.read().await;
        let dest = config.channels.wecom.background.as_ref()?;
        (dest.workspace_id == workspace_id).then(|| freeze_wecom(dest, run_id, true))
    }
}

fn wecom_text(text: &str) -> String {
    let body = serde_json::from_str::<serde_json::Value>(text).ok();
    let content = body
        .as_ref()
        .and_then(|value| value.pointer("/direct_result/full_output"))
        .and_then(|v| v.as_str())
        .unwrap_or(text);
    let safe = echo_agent::utils::retention::ContentRetentionPolicy {
        max_string_chars: 20480,
        ..Default::default()
    }
    .sanitize_text(content);
    if safe.len() > 20480 || content.len() > 20480 {
        "任务已完成。结果超过企微消息上限，请在 Echo 查看完整记录。".to_owned()
    } else {
        safe
    }
}

impl WeixinCronDelivery for WeixinCronBinding {
    fn freeze_target<'a>(
        &'a self,
        invocation: &'a SchedulerInvocation,
        workspace_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<WeixinDeliveryTarget>, String>> {
        Box::pin(async move {
            let (state, _channels) = self.original_owners().await?;
            let config = state.config.app_config.read().await;
            let task_id = &invocation.task.id;
            let definition = &invocation.task.definition_id;
            if let Some(dest) = config.channels.scheduled_im.get(task_id) {
                if notification_entry(&config.channels.weixin.notifications, task_id, definition)
                    .is_some()
                    || notification_entry(&config.channels.wecom.notifications, task_id, definition)
                        .is_some()
                {
                    return Err("存在相互冲突的定时通知目的地".into());
                }
                return freeze_source(dest, definition, workspace_id).map(Some);
            }
            if let Some(dest) =
                notification_entry(&config.channels.wecom.notifications, task_id, definition)
            {
                if dest.workspace_id != workspace_id
                    || notification_entry(
                        &config.channels.weixin.notifications,
                        task_id,
                        definition,
                    )
                    .is_some()
                {
                    return Err("企微通知目标与任务工作区或原通知设置冲突".into());
                }
                return Ok(Some(freeze_wecom(dest, definition, false)));
            }
            let route =
                freeze_configured_target(&config.channels.weixin, invocation, workspace_id)?;
            if route.is_none()
                && !crate::scheduler::is_plugin_monitor_task(&invocation.task)
                && invocation
                    .task
                    .metadata
                    .as_ref()
                    .and_then(|value| value.get(crate::scheduler::TASK_WORKSPACE_METADATA_KEY))
                    .is_some()
            {
                return Err("定时任务缺少已绑定的 IM 目的地，请重新配置".into());
            }
            Ok(route)
        })
    }

    fn send<'a>(
        &'a self,
        target: &'a WeixinDeliveryTarget,
        message_id: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<WeixinSendOutcome, String>> {
        Box::pin(async move {
            let (state, channels) = self.original_owners().await?;
            if let Some(route) = &target.source_im {
                let source = ChannelNotificationSource {
                    channel: route.channel.id().into(),
                    account_id: target.account_id.clone(),
                    credential_generation: target.credential_generation.clone(),
                    peer_id: target.peer_id.clone(),
                    group: route.group,
                    workspace_id: target.workspace_id.clone(),
                };
                if &freeze_source(&source, &target.definition_id, &target.workspace_id)? != target {
                    return Err("冻结的 IM 会话不匹配".into());
                }
                let limit = match route.channel {
                    SourceChannel::Dingtalk => 4000,
                    SourceChannel::Feishu => 4000,
                    SourceChannel::Qqbot => 1800,
                };
                let parsed = serde_json::from_str::<serde_json::Value>(text).ok();
                let text = parsed
                    .as_ref()
                    .and_then(|v| v.pointer("/direct_result/full_output"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(text);
                let content = if text.chars().count() > limit {
                    "任务结果超过消息长度限制，请在 Echo 查看完整记录。"
                } else {
                    text
                };
                use echo_agent::channels::integration::channels::dingtalk::NotificationReceipt;
                let receipt = channels.deliver_source(&source, Some(content)).await?;
                if receipt == NotificationReceipt::Rejected {
                    return Ok(WeixinSendOutcome::NotSent {
                        client_id: message_id.into(),
                        reason: Some("钉钉拒绝通知，请检查机器人权限和接收会话".into()),
                    });
                }
                return Ok(if receipt == NotificationReceipt::Accepted {
                    WeixinSendOutcome::Accepted {
                        client_id: message_id.into(),
                        message_id: None,
                    }
                } else {
                    WeixinSendOutcome::Unknown {
                        client_id: message_id.into(),
                        reason: "未取得原渠道的成功回执，请核实消息，勿自动重发".into(),
                    }
                });
            }
            if let Some(route) = &target.wecom {
                let kind = if route.group {
                    ChatType::Group
                } else {
                    ChatType::Direct
                };
                let config = state.config.app_config.read().await;
                let bot = &config.channels.wecom;
                if !bot.enabled
                    || bot.bot_id != target.account_id
                    || bot.generation != target.credential_generation
                    || !bot.protocol().allows(kind, &target.peer_id)
                    || target.channel_conversation
                        != wecom_target(&bot.bot_id, kind, &target.peer_id)
                {
                    return Err("原企业微信账号或会话已失效".into());
                }
                let sender = channels
                    .current_wecom()?
                    .filter(|s| s.matches(&bot.bot_id, &bot.generation))
                    .ok_or("原企业微信连接不可用")?;
                drop(config);
                if !sender.wait_connected().await {
                    return Err("企业微信连接尚未就绪".into());
                }
                let result = sender
                    .push(kind, &target.peer_id, &wecom_text(text))
                    .await
                    .map_err(|_| "无法检查企业微信原会话")?;
                return Ok(match result {
                    SendResult::Accepted => WeixinSendOutcome::Accepted {
                        client_id: message_id.into(),
                        message_id: None,
                    },
                    SendResult::Rejected(code) => WeixinSendOutcome::Rejected { code },
                    SendResult::Unknown => WeixinSendOutcome::Unknown {
                        client_id: message_id.into(),
                        reason: "企业微信回执未确认，禁止重复发送".into(),
                    },
                    SendResult::NotSent => WeixinSendOutcome::NotSent {
                        client_id: message_id.into(),
                        reason: Some("企业微信未接纳投递".into()),
                    },
                });
            }
            let context = frozen_context(target)?;
            let config = state.config.app_config.read().await;
            validate_committed_account(&config.channels.weixin, target)?;
            let handle = channels
                .weixin_delivery_handle(&target.account_id, &target.credential_generation)?;
            // Keep this original config read guard until the producer's receipt:
            // a concurrent account commit cannot publish another generation
            // between the validation and the original network send effect.
            // The provider producer does not acquire AppState/config locks.
            let outcome = handle
                .send(
                    OutboundMessage::new(
                        "weixin",
                        target.channel_conversation.clone(),
                        ChatType::Direct,
                        text,
                    ),
                    &context,
                    message_id,
                )
                .await
                // The concrete producer returns Err only before HTTP admission;
                // any effectful receipt loss is its typed Unknown outcome.
                .map_err(|error| format!("Weixin local delivery was not admitted: {error}"));
            drop(config);
            outcome
        })
    }
}

impl WeixinCronBinding {
    pub(crate) async fn notification_recipients(
        &self,
        workspace: &str,
    ) -> Result<crate::scheduler::notifications::NotificationRecipients, String> {
        let (_, channels) = self.original_owners().await?;
        channels.notification_recipients(workspace).await
    }

    /// Apply a user-selected IM destination to one stable task identity.
    ///
    /// New entries use the task id as key; the old definition-keyed entries
    /// are still removed when the same task is reconfigured.
    pub(crate) async fn configure_task_notification(
        &self,
        request: &SchedulerNotificationRequest,
    ) -> Result<SchedulerNotificationOutcome, String> {
        if request.task_id.trim().is_empty()
            || request.task_id.trim() != request.task_id
            || request.definition_id.trim().is_empty()
        {
            return Err("scheduled notification requires stable task/definition identity".into());
        }
        if request.workspace_id.is_empty() || request.workspace_id.trim() != request.workspace_id {
            return Err("scheduled notification workspace is invalid".into());
        }
        let (state, channels) = self.original_owners().await?;
        let (config, revision) = state.config.configuration_snapshot().await;
        if let Some(expected) = request.expected_revision.as_ref()
            && expected != &revision
        {
            return Err("Channel configuration changed; reload before saving".into());
        }
        if let Some(source) = request.source.as_ref()
            && source.workspace_id != request.workspace_id
        {
            return Err("channel source belongs to another workspace".into());
        }
        let runner = state.scheduler.runner.as_ref().ok_or("调度器不可用")?;
        let task = runner
            .list_tasks()
            .await
            .into_iter()
            .find(|t| {
                t.id == request.task_id
                    && t.definition_id == request.definition_id
                    && !crate::scheduler::is_plugin_monitor_task(t)
            })
            .ok_or("定时任务已变更，请刷新")?;
        if crate::scheduler::task_workspace_id(&task)? != request.workspace_id {
            return Err("通知不属于原工作区".into());
        }
        if request.target == SchedulerNotificationTarget::None {
            // 先停止后续触发，再解除绑定。已接纳的运行继续使用自己的快照。
            if task.status == crate::scheduler::CronTaskStatus::Enabled
                && !runner
                    .set_status(&task.id, crate::scheduler::CronTaskStatus::Disabled)
                    .await
                    .map_err(|e| e.to_string())?
            {
                return Err("任务已删除".into());
            }
            let task_id = request.task_id.clone();
            let definition_id = request.definition_id.clone();
            let receipt = state
                .update_channels_config_owned(revision, move |channels| {
                    remove_task_notification_entries(channels, &task_id, &definition_id);
                    Ok(())
                })
                .await
                .map_err(|_| "unable to clear the notification binding".to_string())?;
            return Ok(SchedulerNotificationOutcome::disabled(Some(
                receipt.configuration_revision,
            )));
        }
        let channel = match &request.target {
            SchedulerNotificationTarget::Source => request
                .source
                .as_ref()
                .map(|s| s.channel.to_ascii_lowercase()),
            SchedulerNotificationTarget::Channel(name) => normalize_notification_channel(name),
            SchedulerNotificationTarget::None => {
                return Err("scheduled notification target was already cleared".into());
            }
        }
        .ok_or_else(|| "请在定时任务中选择已验证的接收会话".to_string())?;
        match channel.as_str() {
            "weixin" => {
                if !config.channels.weixin.enabled {
                    return Err("个人微信尚未启用".into());
                }
                let destination = channels
                    .capture_weixin_notification_for_workspace(
                        &request.definition_id,
                        &revision,
                        &request.workspace_id,
                    )
                    .await?;
                if request.target == SchedulerNotificationTarget::Source
                    && let Some(source) = request.source.as_ref()
                    && (source.account_id != destination.account_id
                        || source.credential_generation != destination.credential_generation
                        || source.group
                        || (source.peer_id != destination.peer_id
                            && source.peer_id != destination.channel_conversation))
                {
                    return Err(
                        "the original personal Weixin authorization is no longer current".into(),
                    );
                }
                let task_id = request.task_id.clone();
                let definition_id = request.definition_id.clone();
                let receipt = state
                    .update_channels_config_owned(revision, move |channels| {
                        if !channels.weixin.account.as_ref().is_some_and(|account| {
                            account.account_id == destination.account_id
                                && account.generation == destination.credential_generation
                        }) {
                            return Err(
                                "Weixin authorization changed; select the destination again"
                                    .to_string(),
                            );
                        }
                        remove_task_notification_entries(channels, &task_id, &definition_id);
                        channels
                            .weixin
                            .notifications
                            .insert(task_id.clone(), destination);
                        Ok(())
                    })
                    .await
                    .map_err(|_| {
                        "unable to save notification; reload the original configuration".to_string()
                    })?;
                Ok(SchedulerNotificationOutcome {
                    enabled: true,
                    channel: Some("weixin".into()),
                    description: Some("个人微信".into()),
                    configuration_revision: Some(receipt.configuration_revision),
                })
            }
            "wecom" => {
                let destination = if let Some(target) = request.wecom_target.as_ref() {
                    channels
                        .capture_wecom_notification_for_workspace(
                            &revision,
                            target.peer.clone(),
                            target.group,
                            &request.workspace_id,
                        )
                        .await?
                } else if let Some(source) = request
                    .source
                    .as_ref()
                    .filter(|source| source.channel.eq_ignore_ascii_case("wecom"))
                {
                    channels
                        .capture_wecom_notification_for_workspace(
                            &revision,
                            source.peer_id.clone(),
                            source.group,
                            &request.workspace_id,
                        )
                        .await?
                } else {
                    return Err("未指定企业微信接收会话，请在定时任务中选择。".into());
                };
                if let Some(source) = request
                    .source
                    .as_ref()
                    .filter(|source| source.channel.eq_ignore_ascii_case("wecom"))
                    && (source.account_id != destination.bot_id
                        || source.credential_generation != destination.generation)
                {
                    return Err("the original WeCom authorization is no longer current".into());
                }
                let task_id = request.task_id.clone();
                let definition_id = request.definition_id.clone();
                let receipt = state
                    .update_channels_config_owned(revision, move |channels| {
                        remove_task_notification_entries(channels, &task_id, &definition_id);
                        channels
                            .wecom
                            .notifications
                            .insert(task_id.clone(), destination);
                        Ok(())
                    })
                    .await
                    .map_err(|_| {
                        "unable to save notification; reload the original configuration".to_string()
                    })?;
                Ok(SchedulerNotificationOutcome {
                    enabled: true,
                    channel: Some("wecom".into()),
                    description: Some("企业微信".into()),
                    configuration_revision: Some(receipt.configuration_revision),
                })
            }
            "dingtalk" | "feishu" | "qq" | "qqbot" => {
                let id = match channel.as_str() {
                    "dingtalk" => "dingtalk",
                    "feishu" => "feishu",
                    _ => "qqbot",
                };
                let source = request
                    .source
                    .as_ref()
                    .filter(|s| s.channel == id)
                    .ok_or("请从目标钉钉、飞书或 QQ 会话中创建或修改任务，或在桌面端选择已有会话")?
                    .clone();
                channels.source_notification(&source, None).await?;
                let task_id = request.task_id.clone();
                let definition_id = request.definition_id.clone();
                let receipt = state
                    .update_channels_config_owned(revision, move |channels| {
                        remove_task_notification_entries(channels, &task_id, &definition_id);
                        channels.scheduled_im.insert(task_id, source);
                        Ok(())
                    })
                    .await
                    .map_err(|_| "无法保存通知目的地，请重新读取配置")?;
                Ok(SchedulerNotificationOutcome {
                    enabled: true,
                    channel: Some(id.into()),
                    description: Some(
                        if id == "dingtalk" {
                            "钉钉会话"
                        } else if id == "feishu" {
                            "飞书原会话"
                        } else {
                            "QQ 原会话"
                        }
                        .into(),
                    ),
                    configuration_revision: Some(receipt.configuration_revision),
                })
            }
            other => Err(format!("unsupported notification channel '{other}'")),
        }
    }

    /// Describe the currently bound notification channel for a task.
    pub(crate) async fn describe_task_notification(
        &self,
        task_id: &str,
        definition_id: &str,
    ) -> Result<Option<String>, String> {
        let (state, channels) = self.original_owners().await?;
        let (config, _) = state.config.configuration_snapshot().await;
        let task = state
            .scheduler
            .runner
            .as_ref()
            .ok_or("调度器未启动")?
            .list_tasks()
            .await
            .into_iter()
            .find(|t| t.id == task_id && t.definition_id == definition_id)
            .ok_or("任务已变更")?;
        let workspace = crate::scheduler::task_workspace_id(&task)?;
        if config
            .channels
            .weixin
            .notifications
            .contains_key(definition_id)
            && !config.channels.weixin.notifications.contains_key(task_id)
            || config
                .channels
                .wecom
                .notifications
                .contains_key(definition_id)
                && !config.channels.wecom.notifications.contains_key(task_id)
        {
            return Err("该任务按旧定义绑定通知，请在编辑或启用前重新选择通知目标".into());
        }
        if let Some(source) = config.channels.scheduled_im.get(task_id) {
            freeze_source(source, definition_id, &workspace)?;
            channels.source_notification(source, None).await?;
            return Ok(Some(
                if source.channel == "dingtalk" {
                    "钉钉会话"
                } else if source.channel == "feishu" {
                    "飞书原会话"
                } else {
                    "QQ 原会话"
                }
                .into(),
            ));
        }
        if let Some(dest) = notification_entry(
            &config.channels.weixin.notifications,
            task_id,
            definition_id,
        ) {
            let account = config
                .channels
                .weixin
                .account
                .as_ref()
                .ok_or("原微信账号不可用")?;
            if !config.channels.weixin.enabled
                || account.account_id != dest.account_id
                || account.generation != dest.credential_generation
                || dest.workspace_id != workspace
                || dest.peer_id != account.user_id
            {
                return Err("原微信授权已失效".into());
            }
            return Ok(Some("个人微信".into()));
        }
        if let Some(dest) =
            notification_entry(&config.channels.wecom.notifications, task_id, definition_id)
        {
            let bot = &config.channels.wecom;
            if !bot.enabled
                || bot.bot_id != dest.bot_id
                || bot.generation != dest.generation
                || dest.workspace_id != workspace
                || !bot.protocol().allows(
                    if dest.group {
                        ChatType::Group
                    } else {
                        ChatType::Direct
                    },
                    &dest.peer,
                )
            {
                return Err("原企微授权已失效".into());
            }
            return Ok(Some("企业微信".into()));
        }
        Ok(None)
    }
}

fn normalize_notification_channel(name: &str) -> Option<String> {
    let normalized = name.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "weixin" | "wechat" => Some("weixin".into()),
        "wecom" | "wecom_bot" => Some("wecom".into()),
        "dingtalk" => Some("dingtalk".into()),
        "feishu" => Some("feishu".into()),
        "qq" | "qqbot" => Some("qq".into()),
        _ => None,
    }
}

fn remove_task_notification_entries(
    channels: &mut crate::config::ChannelsConfig,
    task_id: &str,
    definition_id: &str,
) {
    channels.scheduled_im.remove(task_id);
    for key in [task_id, definition_id] {
        channels.weixin.notifications.remove(key);
        channels.wecom.notifications.remove(key);
    }
}

fn notification_entry<'a, T>(
    map: &'a std::collections::HashMap<String, T>,
    task_id: &str,
    definition_id: &str,
) -> Option<&'a T> {
    map.get(task_id).or_else(|| map.get(definition_id))
}

fn freeze_configured_target(
    config: &WeixinChannelConfig,
    invocation: &SchedulerInvocation,
    workspace_id: &str,
) -> Result<Option<WeixinDeliveryTarget>, String> {
    // New bindings are keyed by the stable task id. Definition-keyed entries
    // from older tasks remain a read-only compatibility lookup; no current
    // task, GUI workspace or account is inferred as a fallback.
    let task_id = &invocation.task.id;
    let definition_id = &invocation.task.definition_id;
    let Some(notification) = notification_entry(&config.notifications, task_id, definition_id)
    else {
        return Ok(None);
    };
    if task_id.trim().is_empty()
        || definition_id.trim().is_empty()
        || notification.workspace_id != workspace_id
        || workspace_id.trim().is_empty()
    {
        return Err("Weixin notification does not match the occurrence task/workspace".to_owned());
    }
    let target = WeixinDeliveryTarget {
        source_im: None,
        wecom: None,
        account_id: notification.account_id.clone(),
        credential_generation: notification.credential_generation.clone(),
        peer_id: notification.peer_id.clone(),
        context_ref: notification.context_ref.clone(),
        workspace_id: notification.workspace_id.clone(),
        channel_conversation: notification.channel_conversation.clone(),
        definition_id: definition_id.clone(),
    };
    frozen_context(&target)?;
    // Being disconnected/disabled or replacing credentials cannot convert a
    // configured obligation into None or block the Agent task. The run freezes
    // the selected route; delivery reports its independent validation failure.
    Ok(Some(target))
}

fn validate_committed_account(
    config: &WeixinChannelConfig,
    target: &WeixinDeliveryTarget,
) -> Result<(), String> {
    if !config.enabled {
        return Err("Weixin notifications are disabled".to_owned());
    }
    let account = config
        .account
        .as_ref()
        .ok_or_else(|| "Weixin notification account is no longer configured".to_owned())?;
    if account.account_id != target.account_id
        || account.generation != target.credential_generation
        || target.account_id.trim().is_empty()
        || target.credential_generation.trim().is_empty()
    {
        return Err("Weixin notification belongs to another account authorization".to_owned());
    }
    Ok(())
}

fn frozen_context(target: &WeixinDeliveryTarget) -> Result<WeixinContextRef, String> {
    let context: WeixinContextRef = serde_json::from_str(&target.context_ref)
        .map_err(|_| "Weixin notification context reference is invalid".to_owned())?;
    if context.account_id != target.account_id
        || context.generation != target.credential_generation
        || context.peer != target.peer_id
        || context.reference.trim().is_empty()
    {
        return Err("Weixin notification context belongs to another destination".to_owned());
    }
    let canonical = encode_target(&target.account_id, &target.peer_id)
        .map_err(|_| "Weixin notification destination is invalid".to_owned())?;
    if target.channel_conversation != canonical {
        return Err("Weixin notification conversation belongs to another destination".to_owned());
    }
    Ok(context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{WeixinAccountConfig, WeixinNotificationConfig};
    use echo_agent::scheduler::{CronTask, SchedulerTrigger};

    fn configured() -> Result<(WeixinChannelConfig, SchedulerInvocation), Box<dyn std::error::Error>>
    {
        let mut task = CronTask::new("result", "* * * * *", "produce durable result");
        // SchedulerInvocation carries the store-issued captured definition;
        // CronTask::new intentionally has no persisted definition identity.
        task.definition_id = "captured-definition".to_owned();
        let context = WeixinContextRef {
            account_id: "account".to_owned(),
            generation: "authorization-1".to_owned(),
            peer: "peer".to_owned(),
            reference: "opaque-reference".to_owned(),
        };
        let notification = WeixinNotificationConfig {
            definition_id: task.definition_id.clone(),
            account_id: context.account_id.clone(),
            credential_generation: context.generation.clone(),
            peer_id: context.peer.clone(),
            context_ref: serde_json::to_string(&context)?,
            workspace_id: "occurrence-workspace".to_owned(),
            channel_conversation: encode_target(&context.account_id, &context.peer)?,
        };
        let mut config = WeixinChannelConfig {
            enabled: true,
            account: Some(WeixinAccountConfig {
                account_id: context.account_id,
                bot_token: "unused-offline-token".to_owned(),
                base_url: "https://ilinkai.weixin.qq.com".to_owned(),
                user_id: "peer".to_owned(),
                generation: context.generation,
            }),
            ..Default::default()
        };
        config
            .notifications
            .insert(task.definition_id.clone(), notification);
        Ok((
            config,
            SchedulerInvocation::new(
                "occurrence",
                task,
                chrono::Utc::now(),
                SchedulerTrigger::Manual,
            ),
        ))
    }

    #[tokio::test]
    async fn unpublished_composition_waits_until_original_scheduler_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_, invocation) = configured()?;
        let shutdown = CancellationToken::new();
        let binding = WeixinCronBinding::new(shutdown.clone());
        let freeze = binding.freeze_target(&invocation, "occurrence-workspace");
        tokio::pin!(freeze);
        tokio::select! {
            biased;
            _ = &mut freeze => return Err("unpublished callback settled before binding or shutdown".into()),
            _ = tokio::task::yield_now() => {}
        }
        shutdown.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), freeze).await?;
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn composition_publication_wakes_the_original_callback()
    -> Result<(), Box<dyn std::error::Error>> {
        let binding = WeixinCronBinding::default();
        let wait = binding.original_owners();
        tokio::pin!(wait);
        tokio::select! {
            biased;
            _ = &mut wait => return Err("unpublished owner wait settled".into()),
            _ = tokio::task::yield_now() => {}
        }
        binding
            .owners
            .set(OriginalOwners {
                state: Weak::new(),
                channels: Weak::new(),
            })
            .map_err(|_| "fixture already published")?;
        binding.ready.notify_waiters();
        // Dead original roots must fail after publication, never hang or be
        // replaced by a fresh/global/current application root.
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), wait).await?;
        assert!(result.is_err_and(|error| error.contains("application owner is unavailable")));
        Ok(())
    }

    #[test]
    fn original_im_target_preserves_account_group_and_workspace() -> anyhow::Result<()> {
        use echo_agent::delivery::DeliveryRoute;
        for id in ["qqbot", "feishu"] {
            let source = ChannelNotificationSource {
                channel: id.into(),
                account_id: "bot".into(),
                credential_generation: "generation".into(),
                peer_id: "peer".into(),
                group: true,
                workspace_id: "original".into(),
            };
            let frozen =
                freeze_source(&source, "definition", "original").map_err(anyhow::Error::msg)?;
            frozen.validate()?;
            assert_eq!(frozen.channel(), id);
            assert!(freeze_source(&source, "definition", "other").is_err());
            let mut altered: WeixinDeliveryTarget =
                serde_json::from_slice(&serde_json::to_vec(&frozen)?)?;
            assert_eq!(frozen, altered);
            altered.peer_id = "changed".into();
            assert!(altered.validate().is_err());
            let mut invalid = source.clone();
            invalid.peer_id.clear();
            assert!(freeze_source(&invalid, "definition", "original").is_err());
        }
        Ok(())
    }

    #[test]
    fn stable_task_identity_survives_definition_edit_and_selects_the_target()
    -> Result<(), Box<dyn std::error::Error>> {
        let (mut config, mut invocation) = configured()?;
        assert!(freeze_configured_target(&config, &invocation, "another-workspace").is_err());
        let target = freeze_configured_target(&config, &invocation, "occurrence-workspace")?
            .ok_or("target absent")?;
        assert_eq!(target.workspace_id, "occurrence-workspace");
        let notification = config
            .notifications
            .remove(&invocation.task.definition_id)
            .ok_or("setting absent")?;
        config
            .notifications
            .insert(invocation.task.id.clone(), notification);
        invocation.task.definition_id = "edited-definition".to_owned();
        let moved = freeze_configured_target(&config, &invocation, "occurrence-workspace")?
            .ok_or("task-keyed target absent")?;
        assert_eq!(moved.definition_id, "edited-definition");
        assert_eq!(moved.workspace_id, "occurrence-workspace");
        Ok(())
    }

    #[test]
    fn later_account_or_context_cannot_retarget_the_frozen_destination()
    -> Result<(), Box<dyn std::error::Error>> {
        let (mut config, invocation) = configured()?;
        let target = freeze_configured_target(&config, &invocation, "occurrence-workspace")?
            .ok_or("target absent")?;
        let account = config.account.as_mut().ok_or("account absent")?;
        account.generation = "authorization-2".to_owned();
        assert!(validate_committed_account(&config, &target).is_err());
        let later_target = freeze_configured_target(&config, &invocation, "occurrence-workspace")?
            .ok_or("later obligation absent")?;
        assert_eq!(later_target, target);
        assert_eq!(target.credential_generation, "authorization-1");
        assert_eq!(frozen_context(&target)?.reference, "opaque-reference");
        let mut wrong_context = target.clone();
        let mut context = frozen_context(&target)?;
        context.peer = "another-peer".to_owned();
        wrong_context.context_ref = serde_json::to_string(&context)?;
        assert!(frozen_context(&wrong_context).is_err());
        let mut wrong_conversation = target;
        wrong_conversation.channel_conversation = encode_target("account", "another-peer")?;
        assert!(frozen_context(&wrong_conversation).is_err());
        Ok(())
    }

    #[test]
    fn disabled_delivery_remains_a_frozen_obligation() -> Result<(), Box<dyn std::error::Error>> {
        let (mut config, invocation) = configured()?;
        config.enabled = false;
        let target = freeze_configured_target(&config, &invocation, "occurrence-workspace")?
            .ok_or("target absent")?;
        assert!(validate_committed_account(&config, &target).is_err());
        assert!(frozen_context(&target).is_ok());
        Ok(())
    }
}
