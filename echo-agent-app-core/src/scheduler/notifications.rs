//! Product-owned scheduled-task notification selection and bounded outcomes.
//!
//! A task keeps its schedule identity in the framework store while Echo owns
//! the IM destination. New bindings are keyed by the stable task id; legacy
//! definition-keyed entries remain readable through the compatibility lookup.

use serde::{Deserialize, Serialize};

use super::CronTask;

/// Exact channel conversation that admitted the current turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelNotificationSource {
    pub channel: String,
    pub account_id: String,
    pub credential_generation: String,
    pub peer_id: String,
    pub group: bool,
    pub workspace_id: String,
}

/// Destination choice made by the user, Agent tool or UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchedulerNotificationTarget {
    /// 用户明确要求发回原会话时才使用，缺少来源时拒绝绑定。
    Source,
    /// Explicit channel: `dingtalk`, `weixin`, `wecom`, `feishu` or `qq`.
    Channel(String),
    /// Clear the binding without enabling the task.
    None,
}

/// 由运行时核对过账号和工作区的候选项。临时标识只用于本机界面选择。
pub(crate) struct NotificationRecipients {
    pub revision: String,
    pub entries: Vec<(String, ChannelNotificationSource)>,
}

/// Explicit verified WeCom destination supplied by the channel picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WecomTargetSelection {
    pub peer: String,
    pub group: bool,
}

/// One bounded notification-binding operation.
#[derive(Clone, Debug)]
pub struct SchedulerNotificationRequest {
    pub task_id: String,
    pub definition_id: String,
    pub workspace_id: String,
    /// Exact configuration revision observed by the UI; `None` accepts the
    /// current revision for an Agent tool call.
    pub expected_revision: Option<String>,
    pub target: SchedulerNotificationTarget,
    pub source: Option<ChannelNotificationSource>,
    pub wecom_target: Option<WecomTargetSelection>,
}

/// Actual binding applied by the configuration owner.
#[derive(Clone, Debug, Serialize)]
pub struct SchedulerNotificationOutcome {
    pub enabled: bool,
    pub channel: Option<String>,
    pub description: Option<String>,
    /// Latest published channel configuration revision, when the owner
    /// returned one.
    pub configuration_revision: Option<String>,
}

impl SchedulerNotificationOutcome {
    #[cfg(feature = "channels")]
    pub(crate) fn disabled(revision: Option<String>) -> Self {
        Self {
            enabled: false,
            channel: None,
            description: None,
            configuration_revision: revision,
        }
    }
}

/// 05b: one task's notification binding summary for list/tool views.
///
/// Format 11 keeps bindings in the YAML channel configuration; there is no
/// persistent binding revision. `state` is a view-level label only:
/// `bound` | `unbound` | `legacy_reselect` | `invalid` | `unknown`.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct BindingSummary {
    pub state: String,
    pub description: Option<String>,
    pub problem: Option<String>,
}

impl BindingSummary {
    pub fn bound(description: impl Into<String>) -> Self {
        Self {
            state: "bound".to_string(),
            description: Some(description.into()),
            problem: None,
        }
    }

    pub fn unbound() -> Self {
        Self {
            state: "unbound".to_string(),
            description: None,
            problem: None,
        }
    }

    pub fn legacy_reselect() -> Self {
        Self {
            state: "legacy_reselect".to_string(),
            description: None,
            problem: Some("该任务按旧定义绑定通知，请重新选择通知目标".to_string()),
        }
    }

    pub fn invalid(problem: impl Into<String>, description: Option<String>) -> Self {
        Self {
            state: "invalid".to_string(),
            description,
            problem: Some(problem.into()),
        }
    }

    pub fn from_result(result: Result<Option<String>, String>) -> Self {
        match result {
            Ok(Some(description)) => Self::bound(description),
            Ok(None) => Self::unbound(),
            Err(problem) => Self::invalid(problem, None),
        }
    }

    pub fn as_json(&self) -> serde_json::Value {
        serde_json::json!({
            "state": self.state,
            "description": self.description,
            "problem": self.problem,
        })
    }
}

fn legacy_definition_binding(config: &crate::config::ChannelsConfig, task: &CronTask) -> bool {
    if task.definition_id.trim().is_empty() {
        return false;
    }
    (config
        .weixin
        .notifications
        .contains_key(&task.definition_id)
        && !config.weixin.notifications.contains_key(&task.id))
        || (config.wecom.notifications.contains_key(&task.definition_id)
            && !config.wecom.notifications.contains_key(&task.id))
}

fn source_description(channel: &str) -> &'static str {
    match channel {
        "dingtalk" => "钉钉会话",
        "feishu" => "飞书原会话",
        _ => "QQ 原会话",
    }
}

/// 05b: batch binding summaries from one configuration snapshot.
///
/// Read-only best-effort validation of the YAML binding entries. It mirrors the
/// cheap checks in `weixin_cron::describe_task_notification` but never calls
/// back into the runner (the old per-task `describe` did `list_tasks` per task,
/// which made `schedule_list` N+1).
pub(crate) fn summarize_bindings(
    config: &crate::config::ChannelsConfig,
    tasks: &[CronTask],
) -> Vec<BindingSummary> {
    tasks
        .iter()
        .map(|task| summarize_binding(config, task))
        .collect()
}

pub(crate) fn summarize_binding(
    config: &crate::config::ChannelsConfig,
    task: &CronTask,
) -> BindingSummary {
    if legacy_definition_binding(config, task) {
        return BindingSummary::legacy_reselect();
    }
    let workspace = super::task_workspace_id(task).unwrap_or_default();
    if let Some(source) = config.scheduled_im.get(&task.id) {
        let description = source_description(&source.channel);
        let workspace_ok = source.workspace_id == workspace;
        #[cfg(feature = "channels")]
        let valid = source.route().is_ok()
            && channel_identity(config, &source.channel).is_some_and(|(account, generation)| {
                source.account_id == account && source.credential_generation == generation
            });
        #[cfg(not(feature = "channels"))]
        let valid = false;
        if workspace_ok && valid {
            return BindingSummary::bound(description);
        }
        return BindingSummary::invalid(
            "原会话通知目标已失效，请重新选择",
            Some(description.to_string()),
        );
    }
    if let Some(dest) = config.weixin.notifications.get(&task.id) {
        let description = "个人微信";
        let account = config.weixin.account.as_ref();
        let valid = config.weixin.enabled
            && account.is_some_and(|account| {
                account.account_id == dest.account_id
                    && account.generation == dest.credential_generation
                    && dest.workspace_id == workspace
                    && dest.peer_id == account.user_id
            });
        if valid {
            return BindingSummary::bound(description);
        }
        return BindingSummary::invalid("原微信授权已失效", Some(description.to_string()));
    }
    if let Some(dest) = config.wecom.notifications.get(&task.id) {
        let description = "企业微信";
        let bot = &config.wecom;
        let valid = bot.enabled
            && bot.bot_id == dest.bot_id
            && bot.generation == dest.generation
            && dest.workspace_id == workspace;
        if valid {
            return BindingSummary::bound(description);
        }
        return BindingSummary::invalid("原企微授权已失效", Some(description.to_string()));
    }
    BindingSummary::unbound()
}

/// 仅支持由这些渠道的原始入站会话建立通知。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceChannel {
    Dingtalk,
    Feishu,
    Qqbot,
}

impl SourceChannel {
    pub fn id(self) -> &'static str {
        match self {
            Self::Dingtalk => "dingtalk",
            Self::Feishu => "feishu",
            Self::Qqbot => "qqbot",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRoute {
    pub channel: SourceChannel,
    pub group: bool,
}

impl SourceRoute {
    pub fn conversation(&self, account: &str, peer: &str) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.channel.id(),
            self.group,
            account.len(),
            account,
            peer
        )
    }
}

#[cfg(feature = "channels")]
impl ChannelNotificationSource {
    pub(crate) fn route(&self) -> Result<SourceRoute, String> {
        let channel = match self.channel.as_str() {
            "dingtalk" => SourceChannel::Dingtalk,
            "feishu" => SourceChannel::Feishu,
            "qqbot" => SourceChannel::Qqbot,
            _ => return Err("无法识别原会话渠道".into()),
        };
        if self.peer_id.trim().is_empty()
            || self.peer_id != self.peer_id.trim()
            || self.peer_id.chars().any(char::is_control)
            || (self.channel != "dingtalk" && self.peer_id.contains(['/', '?', '#']))
        {
            return Err("原会话没有可用的投递地址".into());
        }
        Ok(SourceRoute {
            channel,
            group: self.group,
        })
    }
}

/// 标识原渠道实例配置。凭据仅在内存中用于比对，通知与账本不存储原文。
#[cfg(feature = "channels")]
pub(crate) fn channel_identity(
    config: &crate::config::ChannelsConfig,
    id: &str,
) -> Option<(String, String)> {
    use sha2::{Digest, Sha256};
    let (app, secret) = match id {
        "dingtalk" if config.dingtalk.enabled => {
            (&config.dingtalk.client_id, &config.dingtalk.client_secret)
        }
        "feishu" if config.feishu.enabled => (&config.feishu.app_id, &config.feishu.app_secret),
        "qqbot" if config.qq.enabled => (&config.qq.app_id, &config.qq.client_secret),
        "wecom" if config.wecom.enabled => {
            return Some((config.wecom.bot_id.clone(), config.wecom.generation.clone()));
        }
        _ => return None,
    };
    if app.trim().is_empty() || secret.is_empty() {
        return None;
    }
    Some((
        app.clone(),
        format!("{:x}", Sha256::digest(secret.as_bytes())),
    ))
}

/// Validate the transport identity before converting it into a proactive destination.
/// A missing peer keeps the source descriptor present so no GUI fallback is possible.
#[cfg(feature = "channels")]
pub(crate) fn original_peer(
    msg: &echo_agent::channels::InboundMessage,
    account: &str,
) -> Option<String> {
    use echo_agent::channels::{ChatType, wecom};
    let direct = msg.chat_type == ChatType::Direct;
    match msg.channel_id.as_str() {
        "wecom" => {
            let (_, _, _, peer): (String, String, String, String) =
                serde_json::from_str(&msg.chat_id).ok()?;
            if wecom::target(account, msg.chat_type, &peer) != msg.chat_id
                || (direct && peer != msg.sender_id)
            {
                return None;
            }
            Some(peer)
        }
        "dingtalk" if direct => msg.sender_id.strip_prefix("staff:").map(str::to_owned),
        "feishu" if direct => msg.sender_id.strip_prefix("open_id:").map(str::to_owned),
        "qqbot" if direct => Some(msg.sender_id.clone()),
        _ => Some(msg.chat_id.clone()),
    }
}

#[cfg(all(test, feature = "channels"))]
mod tests {
    use super::*;
    use echo_agent::channels::{ChatType, InboundMessage, wecom};
    #[test]
    fn notifications_use_the_transport_peer_for_direct_and_group_addresses() {
        for (kind, peer) in [(ChatType::Direct, "member"), (ChatType::Group, "group")] {
            let msg = InboundMessage::new(
                "wecom",
                "member",
                wecom::target("bot", kind, peer),
                kind,
                "text",
                "message",
            );
            assert_eq!(original_peer(&msg, "bot").as_deref(), Some(peer));
            assert!(original_peer(&msg, "different").is_none());
        }
        let direct =
            |id, sender| InboundMessage::new(id, sender, "chat", ChatType::Direct, "text", "m");
        assert_eq!(
            original_peer(&direct("dingtalk", "staff:employee"), "bot").as_deref(),
            Some("employee")
        );
        assert!(original_peer(&direct("dingtalk", "sender:opaque"), "bot").is_none());
        assert_eq!(
            original_peer(&direct("feishu", "open_id:ou_demo"), "app").as_deref(),
            Some("ou_demo")
        );
        assert!(original_peer(&direct("feishu", "user_id:customer"), "app").is_none());
        assert_eq!(
            original_peer(&direct("qqbot", "member"), "app").as_deref(),
            Some("member")
        );
    }
}
