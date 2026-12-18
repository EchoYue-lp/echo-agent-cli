//! Product-owned scheduled-task notification selection and bounded outcomes.
//!
//! A task keeps its schedule identity in the framework store while Echo owns
//! the IM destination. New bindings are keyed by the stable task id; legacy
//! definition-keyed entries remain readable through the compatibility lookup.

use serde::{Deserialize, Serialize};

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
