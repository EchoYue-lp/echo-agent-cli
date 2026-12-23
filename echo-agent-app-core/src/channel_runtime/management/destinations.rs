//! 只缓存从入站会话核实的接收地址，选择时仍按原账号和当前权限校验。
use super::*;
use crate::scheduler::notifications::{
    ChannelNotificationSource, SchedulerNotificationRequest, SchedulerNotificationTarget,
    WecomTargetSelection, channel_identity,
};
use echo_agent::memory::{SqliteMemoryKv, Store, store::StoreCompareAndPutOutcome};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

const MAX_CONTACTS: usize = 512;
const NAMESPACE: &[&str] = &["scheduled-recipients-v1"];
const READ_ERROR: &str = "尚未读取到已验证的接收会话";
type Entries = VecDeque<Recipient>;

#[derive(Serialize, Deserialize)]
struct Recipient {
    key: String,
    channel: String,
    account_fingerprint: String,
    peer: String,
    group: bool,
}
fn fingerprint(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.len().to_string().as_bytes());
        hash.update(b":");
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

#[derive(Default)]
pub(in crate::channel_runtime) struct Contacts {
    store: tokio::sync::OnceCell<SqliteMemoryKv>,
    pub(super) selections: super::wecom_selection::Selections,
}

impl Contacts {
    async fn store(&self, state: &AppState) -> Result<&SqliteMemoryKv, String> {
        self.store
            .get_or_try_init(|| async {
                let database = state
                    .workspace_access()
                    .global_chat_runtime()
                    .business_database();
                let scope = format!(
                    "{}:scheduled-recipients",
                    crate::state::business_schema::business_scope_id(&database)
                );
                state
                    .session
                    .product_data_io
                    .run("open scheduled recipients", move || {
                        SqliteMemoryKv::new(database, scope)
                    })
                    .await
                    .map_err(|_| READ_ERROR.to_owned())?
                    .map_err(|_| READ_ERROR.to_owned())
            })
            .await
    }

    async fn read(store: &SqliteMemoryKv, key: &str) -> Result<(Option<Value>, Entries), String> {
        let raw = store
            .get(NAMESPACE, key)
            .await
            .map_err(|_| READ_ERROR)?
            .map(|entry| entry.value);
        let entries = raw
            .clone()
            .map(serde_json::from_value::<Entries>)
            .transpose()
            .map_err(|_| READ_ERROR)?
            .unwrap_or_default();
        if entries.len() > MAX_CONTACTS {
            return Err(READ_ERROR.into());
        }
        Ok((raw, entries))
    }

    pub(in crate::channel_runtime) async fn remember(
        &self,
        state: &AppState,
        generation: &str,
        source: &ChannelNotificationSource,
    ) -> Result<(), String> {
        // 企微已有按机器人和凭据代次保存的协议交互记录，不写第二份。
        if !matches!(source.channel.as_str(), "dingtalk" | "feishu")
            || source.route().is_err()
            || source.peer_id.len() > 1024
            || source.account_id.is_empty()
            || source.credential_generation.is_empty()
            || generation.is_empty()
        {
            return Ok(());
        }
        let store = self.store(state).await?;
        let key = fingerprint(&[&source.workspace_id, generation]);
        let account = fingerprint(&[
            &source.channel,
            &source.account_id,
            &source.credential_generation,
        ]);
        // 用户库有多个异步接收者。只在比较后写入失败时重读，未知写入结果不重放。
        for _ in 0..8 {
            let (raw, mut entries) = Self::read(store, &key).await?;
            let position = entries.iter().position(|r| {
                r.channel == source.channel
                    && r.account_fingerprint == account
                    && r.peer == source.peer_id
                    && r.group == source.group
            });
            if position == Some(0) {
                return Ok(());
            }
            let item = position
                .and_then(|i| entries.remove(i))
                .unwrap_or_else(|| Recipient {
                    key: uuid::Uuid::new_v4().to_string(),
                    channel: source.channel.clone(),
                    account_fingerprint: account.clone(),
                    peer: source.peer_id.clone(),
                    group: source.group,
                });
            entries.push_front(item);
            entries.truncate(MAX_CONTACTS);
            let updated = serde_json::to_value(entries).map_err(|_| READ_ERROR)?;
            if store
                .compare_and_put(NAMESPACE, &key, raw, updated)
                .await
                .map_err(|_| READ_ERROR)?
                == StoreCompareAndPutOutcome::Applied
            {
                return Ok(());
            }
        }
        Err("接收会话目录正在更新".into())
    }

    async fn available(
        &self,
        state: &AppState,
        workspace: &str,
        generation: &str,
        cfg: &crate::config::ChannelsConfig,
    ) -> Result<Vec<(String, ChannelNotificationSource)>, String> {
        let store = self.store(state).await?;
        let (_, entries) = Self::read(store, &fingerprint(&[workspace, generation])).await?;
        let mut allowed = HashMap::new();
        for channel in ["feishu", "dingtalk"] {
            if let Some((id, secret_generation)) = channel_identity(cfg, channel) {
                let digest = fingerprint(&[channel, &id, &secret_generation]);
                allowed.insert(channel, (id, secret_generation, digest));
            }
        }
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                let (account, secret_generation, digest) = allowed.get(entry.channel.as_str())?;
                if digest != &entry.account_fingerprint
                    || entry.key.is_empty()
                    || entry.peer.trim().is_empty()
                    || entry.peer.chars().any(char::is_control)
                {
                    return None;
                }
                let source = ChannelNotificationSource {
                    channel: entry.channel,
                    account_id: account.clone(),
                    credential_generation: secret_generation.clone(),
                    workspace_id: workspace.into(),
                    peer_id: entry.peer,
                    group: entry.group,
                };
                if source.route().is_err() {
                    return None;
                }
                Some((entry.key, source))
            })
            .collect())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationChoice {
    channel: String,
    revision: String,
    contact: Option<String>,
    peer: Option<String>,
    #[serde(default)]
    group: bool,
}
impl ChannelRuntime {
    pub(crate) async fn notification_recipients(
        &self,
        workspace: &str,
    ) -> Result<crate::scheduler::notifications::NotificationRecipients, String> {
        let state = self.state()?;
        let (cfg, revision) = state.config.configuration_snapshot().await;
        let scope = state
            .workspace_access()
            .chat_runtime_for_scope(workspace)
            .await
            .map_err(|_| "无法确认接收会话所属工作区")?;
        let mut entries = self
            .contacts
            .available(
                &state,
                workspace,
                scope.workspace_generation(),
                &cfg.channels,
            )
            .await?;
        let bot = &cfg.channels.wecom;
        if let Some(sender) = self
            .current_wecom()?
            .filter(|s| bot.enabled && s.matches(&bot.bot_id, &bot.generation))
        {
            let protocol = bot.protocol();
            for (kind, peer, at) in sender
                .verified_conversations()
                .await
                .map_err(|_| "未能读取企业微信交互记录")?
            {
                if !protocol.allows(kind, &peer) {
                    continue;
                }
                entries.push((
                    at.to_string(),
                    ChannelNotificationSource {
                        channel: "wecom".into(),
                        account_id: bot.bot_id.clone(),
                        credential_generation: bot.generation.clone(),
                        peer_id: peer,
                        group: kind == echo_agent::channels::ChatType::Group,
                        workspace_id: workspace.to_owned(),
                    },
                ));
            }
        }
        Ok(crate::scheduler::notifications::NotificationRecipients { revision, entries })
    }
    async fn notification_connection(
        &self,
        id: &str,
        cfg: &crate::config::ChannelsConfig,
    ) -> Result<&'static str, String> {
        use ChannelTransportEvidence as Evidence;
        let Some(handle) = self.handle(id)? else {
            return Ok("disconnected");
        };
        let snapshot = handle.management_snapshot().await;
        if !snapshot.handler_attached {
            return Ok("disconnected");
        }
        let current = match id {
            "weixin" => {
                cfg.weixin.enabled
                    && cfg.weixin.account.as_ref().is_some_and(|account| {
                        self.weixin_delivery_handle(&account.account_id, &account.generation)
                            .is_ok()
                    })
            }
            "wecom" => {
                cfg.wecom.enabled
                    && self.current_wecom()?.is_some_and(|sender| {
                        sender.matches(&cfg.wecom.bot_id, &cfg.wecom.generation)
                    })
            }
            _ => channel_identity(cfg, id).is_some_and(|identity| {
                self.notification_accounts
                    .lock()
                    .is_ok_and(|accounts| accounts.get(id) == Some(&identity))
            }),
        };
        if !current {
            return Ok("disconnected");
        }
        match snapshot.transport.phase {
            ChannelTransportPhase::Connecting => Ok("connecting"),
            ChannelTransportPhase::Ready => match (id, snapshot.transport.evidence) {
                ("weixin", Some(Evidence::WeixinAuthenticatedPoll))
                | ("wecom", Some(Evidence::WecomSubscribed))
                | ("dingtalk", Some(Evidence::DingTalkStreamConnected))
                | ("feishu", Some(Evidence::FeishuWebSocketHandshake)) => Ok("connected"),
                ("dingtalk" | "feishu", Some(Evidence::LocalWebhookListener)) => Ok("listening"),
                _ => Ok("unknown"),
            },
            ChannelTransportPhase::Unknown => Ok("unknown"),
            _ => Ok("disconnected"),
        }
    }

    pub async fn notification_options(&self, workspace: &str) -> Result<Value, String> {
        let options = self.notification_recipients(workspace).await?;
        let mut contacts = Vec::new();
        let mut wecom = Vec::new();
        for (key, s) in options.entries {
            if s.channel == "wecom" {
                wecom.push(
                    json!({"peer":s.peer_id,"group":s.group,"last_seen":key.parse::<u64>().ok()}),
                );
            } else {
                contacts
                    .push(json!({"key":key,"channel":s.channel,"peer":s.peer_id,"group":s.group}));
            }
        }
        let state = self.state()?;
        let (cfg, revision) = state.config.configuration_snapshot().await;
        let mut connections = serde_json::Map::new();
        for id in ["weixin", "wecom", "dingtalk", "feishu"] {
            connections.insert(
                id.to_string(),
                json!(self.notification_connection(id, &cfg.channels).await?),
            );
        }
        if revision != options.revision || state.config.configuration_revision() != revision {
            return Err("通知配置正在更新".into());
        }
        Ok(json!({"revision":revision,"contacts":contacts,"wecom":wecom,"connections":connections}))
    }
    pub async fn selected_notification(
        &self,
        task_id: String,
        definition_id: String,
        workspace_id: String,
        choice: NotificationChoice,
    ) -> Result<SchedulerNotificationRequest, String> {
        let state = self.state()?;
        let (cfg, revision) = state.config.configuration_snapshot().await;
        if revision != choice.revision {
            return Err("通知配置已变更，请重新载入".into());
        }
        if !matches!(
            self.notification_connection(&choice.channel, &cfg.channels)
                .await?,
            "connected" | "listening"
        ) {
            return Err("目标渠道尚未就绪，请连接后再保存".into());
        }
        let mut source = None;
        let mut wecom_target = None;
        match choice.channel.as_str() {
            "weixin" => {}
            "wecom" => {
                let peer = choice
                    .peer
                    .filter(|v| !v.trim().is_empty())
                    .ok_or("请选择企业微信接收会话")?;
                wecom_target = Some(WecomTargetSelection {
                    group: choice.group,
                    peer,
                });
            }
            "dingtalk" | "feishu" => {
                let key = choice.contact.ok_or("请选择接收会话")?;
                let scope = state
                    .workspace_access()
                    .chat_runtime_for_scope(&workspace_id)
                    .await
                    .map_err(|_| "原任务工作区不可用")?;
                let matched = self
                    .contacts
                    .available(
                        &state,
                        &workspace_id,
                        scope.workspace_generation(),
                        &cfg.channels,
                    )
                    .await?
                    .into_iter()
                    .find(|(id, s)| id == &key && s.channel == choice.channel)
                    .ok_or("原接收会话已失效，请重新选择")?;
                source = Some(matched.1);
            }
            _ => return Err("无法识别通知渠道".into()),
        }
        Ok(SchedulerNotificationRequest {
            task_id,
            definition_id,
            workspace_id,
            expected_revision: Some(revision),
            target: SchedulerNotificationTarget::Channel(choice.channel),
            source,
            wecom_target,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn observed_contacts_never_cross_workspace_or_account() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let state = super::super::tests::state(root.path()).await?;
        let mut cfg = crate::config::ChannelsConfig::default();
        cfg.dingtalk.enabled = true;
        cfg.dingtalk.client_id = "bot".into();
        cfg.dingtalk.client_secret = "first".into();
        let contacts = Contacts::default();
        let (account_id, credential_generation) = channel_identity(&cfg, "dingtalk")
            .ok_or_else(|| anyhow::anyhow!("no fixture identity"))?;
        let source = ChannelNotificationSource {
            account_id,
            credential_generation,
            channel: "dingtalk".into(),
            peer_id: "member".into(),
            group: false,
            workspace_id: "a".into(),
        };
        contacts
            .remember(&state, "epoch-a", &source)
            .await
            .map_err(anyhow::Error::msg)?;
        contacts
            .remember(&state, "epoch-a", &source)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(
            contacts
                .available(&state, "a", "epoch-a", &cfg)
                .await
                .map_err(anyhow::Error::msg)?
                .len(),
            1
        );
        assert!(
            contacts
                .available(&state, "b", "epoch-a", &cfg)
                .await
                .map_err(anyhow::Error::msg)?
                .is_empty()
        );
        assert!(
            contacts
                .available(&state, "a", "other", &cfg)
                .await
                .map_err(anyhow::Error::msg)?
                .is_empty()
        );
        cfg.dingtalk.client_secret = "replacement".into();
        assert!(
            contacts
                .available(&state, "a", "epoch-a", &cfg)
                .await
                .map_err(anyhow::Error::msg)?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_directory_reopens_without_chat_content_and_keeps_distinct_peers()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut cfg = crate::config::ChannelsConfig::default();
        cfg.dingtalk.enabled = true;
        cfg.dingtalk.client_id = "robot".into();
        cfg.dingtalk.client_secret = "secret-not-persisted".into();
        cfg.feishu.enabled = true;
        cfg.feishu.app_id = "app".into();
        cfg.feishu.app_secret = "other-secret".into();
        cfg.wecom.enabled = true;
        cfg.wecom.bot_id = "bot".into();
        cfg.wecom.generation = "wecom-version".into();
        let first_key = {
            let state = super::super::tests::state(root.path()).await?;
            let contacts = Contacts::default();
            for (channel, group) in [
                ("dingtalk", false),
                ("dingtalk", true),
                ("feishu", false),
                ("feishu", true),
            ] {
                let (account_id, credential_generation) = channel_identity(&cfg, channel)
                    .ok_or_else(|| anyhow::anyhow!("missing identity"))?;
                let source = ChannelNotificationSource {
                    account_id,
                    credential_generation,
                    channel: channel.into(),
                    peer_id: "test-peer".into(),
                    group,
                    workspace_id: "global".into(),
                };
                contacts
                    .remember(&state, "global", &source)
                    .await
                    .map_err(anyhow::Error::msg)?;
            }
            let entries = contacts
                .available(&state, "global", "global", &cfg)
                .await
                .map_err(anyhow::Error::msg)?;
            assert_eq!(entries.len(), 4);
            let (raw, _) = Contacts::read(
                contacts.store(&state).await.map_err(anyhow::Error::msg)?,
                &fingerprint(&["global", "global"]),
            )
            .await
            .map_err(anyhow::Error::msg)?;
            let text = raw
                .ok_or_else(|| anyhow::anyhow!("no persisted contacts"))?
                .to_string();
            for secret in [
                "secret-not-persisted",
                "other-secret",
                "wecom-version",
                "credential_generation",
                "context_token",
                "sessionWebhook",
            ] {
                assert!(!text.contains(secret));
            }
            entries
                .first()
                .map(|row| row.0.clone())
                .ok_or_else(|| anyhow::anyhow!("missing key"))?
        };
        let reopened = super::super::tests::state(root.path()).await?;
        let directory = Contacts::default();
        let entries = directory
            .available(&reopened, "global", "global", &cfg)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(entries.len(), 4);
        assert_eq!(entries.first().map(|row| &row.0), Some(&first_key));
        cfg.dingtalk.client_id = "different".into();
        cfg.wecom.generation = "new".into();
        let remaining = directory
            .available(&reopened, "global", "global", &cfg)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(remaining.len(), 2);
        assert!(
            remaining
                .first()
                .is_some_and(|(_, s)| s.channel == "feishu")
        );
        Ok(())
    }
    #[tokio::test]
    async fn concurrent_arrivals_are_not_lost_and_stopped_channels_cannot_bind()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let state = super::super::tests::state(root.path()).await?;
        let runtime = ChannelRuntime::new(&state);
        let mut cfg = crate::config::ChannelsConfig::default();
        cfg.feishu.enabled = true;
        cfg.feishu.app_id = "app".into();
        cfg.feishu.app_secret = "secret".into();
        let (account_id, credential_generation) =
            channel_identity(&cfg, "feishu").ok_or_else(|| anyhow::anyhow!("missing identity"))?;
        let a = ChannelNotificationSource {
            account_id,
            credential_generation,
            channel: "feishu".into(),
            peer_id: "first".into(),
            group: false,
            workspace_id: "global".into(),
        };
        let b = ChannelNotificationSource {
            peer_id: "second".into(),
            ..a.clone()
        };
        let (one, two) = tokio::join!(
            runtime.contacts.remember(&state, "global", &a),
            runtime.contacts.remember(&state, "global", &b)
        );
        one.map_err(anyhow::Error::msg)?;
        two.map_err(anyhow::Error::msg)?;
        assert_eq!(
            runtime
                .contacts
                .available(&state, "global", "global", &cfg)
                .await
                .map_err(anyhow::Error::msg)?
                .len(),
            2
        );
        let options = runtime
            .notification_options("global")
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(options["connections"]["feishu"], "disconnected");
        let choice = serde_json::from_value(
            json!({"channel":"feishu","revision":options["revision"],"contact":"fake"}),
        )?;
        assert!(
            runtime
                .selected_notification("t".into(), "d".into(), "global".into(), choice)
                .await
                .is_err()
        );
        Ok(())
    }
}
