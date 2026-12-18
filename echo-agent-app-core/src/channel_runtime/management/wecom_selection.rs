//! 在已通过企微账号、成员权限和入站排重的会话中确认接收位置。
//! 口令只产生桌面端候选，既不授权新成员，也不修改任务。
use super::*;
use std::time::{Duration, Instant};
const WINDOW: Duration = Duration::from_secs(300);
const PREFIX: &str = "绑定通知 ";

struct Selection {
    id: String,
    phrase: String,
    workspace: String,
    revision: String,
    account: (String, String),
    group: bool,
    started: Instant,
    peer: Option<String>,
}

#[derive(Default)]
pub(super) struct Selections(Mutex<Vec<Selection>>);

impl Selections {
    fn active(&self) -> Result<std::sync::MutexGuard<'_, Vec<Selection>>, String> {
        let mut entries = self.0.lock().map_err(|_| "企微会话选择不可用")?;
        entries.retain(|entry| entry.started.elapsed() < WINDOW);
        Ok(entries)
    }

    fn begin(
        &self,
        workspace: String,
        revision: String,
        account: (String, String),
        group: bool,
    ) -> Result<Value, String> {
        let mut entries = self.active()?;
        entries.retain(|entry| entry.workspace != workspace || entry.account != account);
        if entries.len() >= 32 {
            return Err("等待确认的会话过多，请稍后再试".into());
        }
        let phrase = format!("{PREFIX}{:06}", uuid::Uuid::new_v4().as_u128() % 1_000_000);
        if entries.iter().any(|s| s.phrase == phrase) {
            return Err("请重新获取口令".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        let view = json!({"id":id,"phrase":phrase,"phase":"waiting"});
        entries.push(Selection {
            id,
            phrase,
            workspace,
            revision,
            account,
            group,
            started: Instant::now(),
            peer: None,
        });
        Ok(view)
    }

    fn resolve(
        &self,
        account: &(String, String),
        message: &echo_agent::channels::InboundMessage,
    ) -> Option<bool> {
        if message.channel_id != "wecom" {
            return None;
        }
        let text = message.text.trim();
        let digits = text.strip_prefix(PREFIX)?;
        if digits.len() != 6 || !digits.bytes().all(|v| v.is_ascii_digit()) {
            return None;
        }
        let group = message.chat_type == echo_agent::channels::ChatType::Group;
        let peer = crate::scheduler::notifications::original_peer(message, &account.0)?;
        let Ok(mut entries) = self.active() else {
            return Some(false);
        };
        let matched = entries.iter_mut().find(|s| {
            s.phrase == text && s.group == group && s.peer.is_none() && s.account == *account
        });
        if let Some(s) = matched {
            s.peer = Some(peer);
            return Some(true);
        }
        Some(false)
    }
}
impl destinations::Contacts {
    pub(in crate::channel_runtime) fn wecom_command(
        &self,
        account: Option<&(String, String)>,
        message: &echo_agent::channels::InboundMessage,
    ) -> Option<&'static str> {
        let ok = self.selections.resolve(account?, message)?;
        Some(if ok {
            "已识别当前会话。请回到 Echo 点击保存，确认后才会发送任务通知。"
        } else {
            "口令已失效或会话类型不匹配，请在 Echo 重新选择。"
        })
    }
}

impl ChannelRuntime {
    pub async fn wecom_notification_selection(
        &self,
        workspace: String,
        revision: String,
        group: bool,
        action: String,
        id: Option<String>,
    ) -> Result<Value, String> {
        let selections = &self.contacts.selections;
        if action == "cancel" {
            selections
                .active()?
                .retain(|s| Some(&s.id) != id.as_ref() || s.workspace != workspace);
            return Ok(json!({"phase":"cancelled"}));
        }
        let state = self.state()?;
        let (cfg, current) = state.config.configuration_snapshot().await;
        let bot = &cfg.channels.wecom;
        if current != revision
            || !bot.enabled
            || !self
                .current_wecom()?
                .is_some_and(|s| s.matches(&bot.bot_id, &bot.generation))
        {
            return Err("企业微信连接已变更，请重新选择".into());
        }
        let account = (bot.bot_id.clone(), bot.generation.clone());
        if action == "begin" && id.is_none() {
            self.handle("wecom")?
                .ok_or("请先连接企业微信")?
                .health_check()
                .await
                .map_err(|_| "请先连接企业微信")?;
            return selections.begin(workspace, revision, account, group);
        }
        if action != "status" || id.is_none() {
            return Err("无效的会话选择操作".into());
        }
        let peer = {
            let entries = selections.active()?;
            let Some(entry) = entries.iter().find(|s| {
                Some(&s.id) == id.as_ref()
                    && s.revision == revision
                    && s.group == group
                    && s.account == account
                    && s.workspace == workspace
            }) else {
                return Ok(json!({"phase":"expired"}));
            };
            entry.peer.clone()
        };
        if let Some(peer) = peer {
            let checked = self
                .capture_wecom_notification_for_workspace(&revision, peer, group, &workspace)
                .await?;
            return Ok(json!({"phase":"confirmed","peer":checked.peer,"group":checked.group}));
        }
        Ok(json!({"phase":"waiting"}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::channels::{ChatType, InboundMessage, wecom};
    #[test]
    fn selection_is_one_time_scoped_and_never_converts_group_to_direct() -> anyhow::Result<()> {
        let links = Selections::default();
        let account = ("bot".to_string(), "generation".to_string());
        let request = links
            .begin("global".into(), "v1".into(), account.clone(), true)
            .map_err(anyhow::Error::msg)?;
        let text = request["phrase"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing phrase"))?;
        let message = |kind, peer| {
            InboundMessage::new(
                "wecom",
                "u",
                wecom::target("bot", kind, peer),
                kind,
                text,
                "m",
            )
        };
        assert_eq!(
            links.resolve(&account, &message(ChatType::Direct, "u")),
            Some(false)
        );
        assert_eq!(
            links.resolve(
                &("bot".into(), "other".into()),
                &message(ChatType::Group, "g")
            ),
            Some(false)
        );
        assert_eq!(
            links.resolve(&account, &message(ChatType::Group, "g")),
            Some(true)
        );
        assert_eq!(
            links.resolve(&account, &message(ChatType::Group, "other")),
            Some(false)
        );
        assert_eq!(
            links
                .active()
                .map_err(anyhow::Error::msg)?
                .first()
                .and_then(|s| s.peer.as_deref()),
            Some("g")
        );
        let second = links
            .begin("global".into(), "v1".into(), account.clone(), false)
            .map_err(anyhow::Error::msg)?;
        let mut msg = message(ChatType::Direct, "u");
        msg.text = second["phrase"].as_str().unwrap_or_default().to_owned();
        if let Some(s) = links.active().map_err(anyhow::Error::msg)?.first_mut() {
            s.started = Instant::now()
                .checked_sub(WINDOW)
                .ok_or_else(|| anyhow::anyhow!("clock"))?;
        }
        assert_eq!(links.resolve(&account, &msg), Some(false));
        Ok(())
    }
}
