//! HITL only: ask the user for a channel and a verified recipient.
//!
//! 05b: this module no longer owns management rules. It reads the catalog via
//! the notification port and turns the answer into the typed `Destination`
//! passed to `ScheduleService`; validation of config revision, workspace and
//! destination identity stays in the service's configure path. Interaction
//! never holds a scheduler lock or a configuration lock.

use anyhow::Result;
use echo_agent::human_loop::{HumanLoopRequest, HumanLoopResponse, invocation_provider};

use super::super::CronTask;
use super::super::notifications::{ChannelNotificationSource, SchedulerNotificationTarget};
use super::super::service::{ScheduleCaller, ScheduleService};

const MANUAL: &str = "稍后手动设置";
const CURRENT: &str = "当前会话";
const CHANNELS: [(&str, &str); 4] = [
    ("钉钉", "dingtalk"),
    ("微信", "weixin"),
    ("企业微信", "wecom"),
    ("飞书", "feishu"),
];

pub(crate) struct Destination {
    pub target: SchedulerNotificationTarget,
    pub source: Option<ChannelNotificationSource>,
    pub revision: Option<String>,
}

async fn ask(
    caller: &ScheduleCaller,
    task: &CronTask,
    prompt: &str,
    options: Vec<String>,
) -> Result<String, String> {
    let provider = invocation_provider()
        .or_else(|| caller.human_loop.clone())
        .ok_or("当前无法询问，请在定时任务中手动设置通知")?;
    let name: String = task
        .name
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let request = HumanLoopRequest::selection(
        task.id.clone(),
        format!("「{name}」{prompt}"),
        options.clone(),
    );
    let response = tokio::select! {
        biased;
        _ = caller.cancel.cancelled() => return Err("任务操作已取消".into()),
        response = provider.request(request) => response,
    };
    match response {
        Ok(HumanLoopResponse::Selection {
            selection,
            instructions,
        }) if options.contains(&selection)
            && instructions.as_deref().is_none_or(|s| s.trim().is_empty()) =>
        {
            if selection == MANUAL {
                Err("已选择稍后手动设置通知".into())
            } else {
                Ok(selection)
            }
        }
        Ok(HumanLoopResponse::Timeout) => Err("等待选择超时，未确认通知目标".into()),
        Ok(HumanLoopResponse::Rejected { .. } | HumanLoopResponse::Deferred) => {
            Err("本次未选择通知目标".into())
        }
        _ => Err("没有收到有效的通知选择".into()),
    }
}

impl ScheduleService {
    pub(crate) async fn resolve_destination(
        &self,
        task: &CronTask,
        caller: &ScheduleCaller,
        peer: Option<&str>,
        group: Option<bool>,
        notify: Option<SchedulerNotificationTarget>,
    ) -> Result<Destination, String> {
        use SchedulerNotificationTarget::{Channel, None as Clear, Source};
        let original = caller.notification_source.as_ref();
        let peer = peer.map(str::to_owned);
        let target = match notify {
            Some(value) => value,
            None => {
                let mut options: Vec<_> = CHANNELS
                    .iter()
                    .map(|(label, _)| label.to_string())
                    .collect();
                if original.is_some() {
                    options.push(CURRENT.into())
                }
                options.push(MANUAL.into());
                let selected = ask(
                    caller,
                    task,
                    "执行完成后，希望通过哪个渠道接收结果？",
                    options,
                )
                .await?;
                if selected == CURRENT {
                    Source
                } else {
                    let (_, id) = CHANNELS
                        .iter()
                        .find(|(label, _)| *label == selected)
                        .ok_or("渠道选择已失效")?;
                    Channel((*id).into())
                }
            }
        };
        let direct = |target, source| {
            Ok(Destination {
                target,
                source,
                revision: None,
            })
        };
        let source_matches = |s: &ChannelNotificationSource| {
            s.workspace_id == caller.workspace_id
                && peer.as_deref().is_none_or(|p| p == s.peer_id)
                && group.is_none_or(|g| g == s.group)
        };
        match &target {
            Clear => return direct(target, None),
            Source => {
                let source = original
                    .filter(|s| source_matches(s))
                    .ok_or("没有可验证的当前 IM 会话，请手动选择接收会话")?;
                return direct(Source, Some(source.clone()));
            }
            Channel(channel) if channel == "weixin" => {
                if peer.is_some() || group == Some(true) {
                    return Err("个人微信仅支持扫码本人，无法指定其他接收人".into());
                }
                return direct(target, None);
            }
            Channel(_) => {}
        }
        let Channel(channel) = &target else {
            return Err("未知通知渠道".into());
        };
        let id = if channel == "qq" {
            "qqbot"
        } else {
            channel.as_str()
        };
        // IM 请求的选项会显示在原聊天。不可把其他会话的成员或群名单发布到此处。
        if let Some(source) = original {
            if source.channel != id || !source_matches(source) || source.peer_id.is_empty() {
                return Err("请在目标会话中设置，或在桌面端选择其他接收会话".into());
            }
            if source.group && peer.is_none() {
                ask(
                    caller,
                    task,
                    "确认发送到当前群聊吗？群成员都能看到结果。",
                    vec!["发送到当前群聊".into(), MANUAL.into()],
                )
                .await?;
            }
            return direct(Source, Some(source.clone()));
        }
        if id == "qqbot" {
            return Err("请在目标 QQ 会话中设置通知".into());
        }
        let workspace = caller.workspace_id.as_str();
        let catalog = self.notifications.recipients(workspace).await?;
        let mut candidates = catalog
            .entries
            .into_iter()
            .map(|(_, s)| s)
            .filter(|s| {
                s.channel == id
                    && source_matches(s)
                    && !s.peer_id.trim().is_empty()
                    && !s.peer_id.chars().any(char::is_control)
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Err(
                "未找到已验证的接收会话。请先与机器人对话，再在定时任务中选择接收人".into(),
            );
        }
        let chosen = if candidates.len() == 1
            && candidates
                .first()
                .is_some_and(|s| !s.group || peer.is_some())
        {
            candidates.pop().ok_or("接收会话不可用")?
        } else {
            let label = CHANNELS
                .iter()
                .find(|(_, key)| *key == id)
                .map(|(label, _)| *label)
                .ok_or("无法识别通知渠道")?;
            let mut pages = candidates.chunks(10).peekable();
            loop {
                let page = pages.next().ok_or("没有更多接收会话")?;
                let mut choices: Vec<_> = page
                    .iter()
                    .map(|s| format!("{} · {}", if s.group { "群聊" } else { "单聊" }, s.peer_id))
                    .collect();
                if pages.peek().is_some() {
                    choices.push("下一页".into())
                }
                choices.push(MANUAL.into());
                let selected = ask(
                    caller,
                    task,
                    &format!("请选择{label}接收会话。群聊结果对全群可见。"),
                    choices.clone(),
                )
                .await?;
                if selected == "下一页" {
                    continue;
                }
                let chosen = choices
                    .iter()
                    .position(|s| s == &selected)
                    .and_then(|i| page.get(i))
                    .ok_or("接收会话已失效")?;
                break chosen.clone();
            }
        };
        Ok(Destination {
            target,
            source: Some(chosen),
            revision: Some(catalog.revision),
        })
    }
}
