//! 本机授权名单和通知目标归 Echo 所有，协议与实际发送由原连接负责。
use super::*;
use crate::config::{WecomAccessMode, WecomChannelConfig, WecomDestination};
use echo_agent::channels::{
    ChatType,
    wecom::{WecomAccess, WecomChannel, WecomConfig, WecomSender},
};

impl WecomChannelConfig {
    pub(crate) fn protocol(&self) -> WecomConfig {
        WecomConfig {
            bot_id: self.bot_id.clone(),
            secret: self.secret.clone(),
            generation: self.generation.clone(),
            access: match self.access_mode() {
                WecomAccessMode::All => WecomAccess::All,
                WecomAccessMode::DirectOnly => WecomAccess::DirectOnly,
                WecomAccessMode::Allowlist => WecomAccess::Allowlist,
            },
            users: self.users.clone(),
            groups: self.groups.clone(),
            direct: self.direct,
        }
    }
}
impl ChannelRuntime {
    pub(super) fn construct_wecom(
        &self,
        config: &WecomChannelConfig,
    ) -> Result<Box<dyn ChannelPlugin>, String> {
        let state = self.state()?;
        let runtime = state.workspace_access().global_chat_runtime();
        let database = runtime.business_database();
        let scope = format!(
            "{}:wecom-protocol",
            crate::state::business_schema::business_scope_id(&database)
        );
        let store = echo_agent::memory::SqliteMemoryKv::new(database, scope)
            .map_err(|_| "企业微信协议存储不可用".to_owned())?;
        let channel =
            WecomChannel::new(config.protocol(), Arc::new(store)).map_err(|e| e.to_string())?;
        #[cfg(test)]
        let channel = if let Some(address) = self.wecom_fixture_address {
            channel
                .for_local_fixture(address)
                .map_err(|e| e.to_string())?
        } else {
            channel
        };
        *self
            .wecom_sender
            .lock()
            .map_err(|_| "企业微信连接不可用".to_owned())? = Some(channel.sender());
        Ok(Box::new(channel))
    }
    pub(crate) fn current_wecom(&self) -> Result<Option<WecomSender>, String> {
        self.wecom_sender
            .lock()
            .map(|s| s.clone())
            .map_err(|_| "企业微信连接不可用".into())
    }
    pub async fn capture_wecom_notification(
        &self,
        revision: &str,
        peer: String,
        group: bool,
    ) -> Result<WecomDestination, String> {
        let workspace_id = self
            .state()?
            .workspace_access()
            .global_chat_runtime()
            .execution_scope()
            .workspace_id()
            .to_owned();
        self.capture_wecom_notification_for_workspace(revision, peer, group, &workspace_id)
            .await
    }

    /// Capture a verified WeCom target for the task's explicit workspace.
    pub async fn capture_wecom_notification_for_workspace(
        &self,
        revision: &str,
        peer: String,
        group: bool,
        workspace_id: &str,
    ) -> Result<WecomDestination, String> {
        if workspace_id.is_empty() || workspace_id.trim() != workspace_id {
            return Err("notification workspace is invalid".to_string());
        }
        let _operation = self.operation.lock().await;
        let state = self.state()?;
        let (config, current) = state.config.configuration_snapshot().await;
        let bot = &config.channels.wecom;
        if !bot.enabled || current != revision {
            return Err("请刷新企业微信配置".into());
        }
        let sender = self
            .current_wecom()?
            .filter(|s| s.matches(&bot.bot_id, &bot.generation))
            .ok_or("请先连接原企业微信机器人")?;
        self.handle("wecom")?
            .ok_or("企业微信未连接")?
            .health_check()
            .await
            .map_err(|_| "企业微信尚未订阅")?;
        let kind = if group {
            ChatType::Group
        } else {
            ChatType::Direct
        };
        if !bot.protocol().allows(kind, &peer)
            || !sender
                .interacted(kind, &peer)
                .await
                .map_err(|_| "无法检查会话")?
        {
            return Err("目标未授权或未与机器人交互，请先发送一条文字消息".into());
        }
        Ok(WecomDestination {
            bot_id: bot.bot_id.clone(),
            generation: bot.generation.clone(),
            peer,
            group,
            workspace_id: workspace_id.to_string(),
        })
    }
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wecom_managed_socket_drives_original_agent_and_notifier() -> anyhow::Result<()> {
    exercise_wecom(false, false).await
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wecom_first_direct_and_group_messages_after_default_pairing() -> anyhow::Result<()> {
    exercise_wecom(true, false).await?;
    exercise_wecom(true, true).await
}

#[cfg(test)]
async fn exercise_wecom(open: bool, group: bool) -> anyhow::Result<()> {
    use crate::tasks::task_runtime::weixin_delivery::WeixinCronDelivery;
    use echo_agent::channels::wecom::test_support::{Message, accept_async};
    use futures::{SinkExt, StreamExt};
    use tokio::time::{Duration, timeout};
    let temp = tempfile::tempdir()?;
    let llm = Arc::new(echo_agent::testing::MockLlmClient::new().with_responses([
        r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#,
        "Echo 企微真实通道测试答复",
    ]));
    let (mut lifecycle, state) =
        super::weixin_auth::a2_consumer_tests::application(temp.path(), llm.clone()).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut channels = ChannelRuntime::new(&state);
    channels.wecom_fixture_address = Some(listener.local_addr()?);
    let channels = Arc::new(channels);
    lifecycle.bind_channel_runtime(channels.clone());
    let binding = state.scheduler.weixin_notifications.clone();
    binding
        .bind(&state, &channels)
        .map_err(anyhow::Error::msg)?;
    let revision = state.config.configuration_snapshot().await.1;
    if open {
        // 已扫码客户端的原始持久配置，没有 access 字段和手填名单。
        state.models().update_channels_config_owned(revision, |config| {
            config.wecom = serde_json::from_value(json!({"enabled":true,"bot_id":"bot","generation":"paired","secret":"local-only","users":[],"groups":[],"direct":false}))
                .map_err(|e| e.to_string())?;
            Ok(())
        }).await?;
    } else {
        let patch = json!({"channel":"wecom","expected_revision":revision,"enabled":true,"app_id":"bot","secret":{"action":"set","value":"local-only"},"users":["u"],"groups":[],"direct":true});
        channels
            .save_configuration(serde_json::from_value(patch)?)
            .await
            .map_err(anyhow::Error::msg)?;
    }
    let view = channels.configuration().await.map_err(anyhow::Error::msg)?;
    assert_eq!(
        view["wecom"]["access"],
        if open { "all" } else { "allowlist" }
    );
    let peer = if group { "g" } else { "u" };
    let revision = state.config.configuration_snapshot().await.1;
    // 不同模拟宿主不能共用同一平台消息身份。每个场景内的重复回调仍使用同一 msgid。
    let message_id = match (open, group) {
        (true, true) => "first-open-group",
        (true, false) => "first-open-direct",
        _ => "message-1",
    };
    let observed = timeout(Duration::from_secs(30), async {
        channels
            .control(
                ManagedChannel::Wecom,
                revision.clone(),
                None,
                None,
                ChannelControlAction::Start,
            )
            .await
            .map_err(anyhow::Error::msg)?;
        let mut ws = accept_async(listener.accept().await?.0).await?;
        let subscription: Value = serde_json::from_str(
            ws.next()
                .await
                .ok_or_else(|| anyhow::anyhow!("missing subscription"))??
                .to_text()?,
        )?;
        anyhow::ensure!(subscription["cmd"] == "aibot_subscribe");
        ws.send(Message::Text(
            json!({"headers":subscription["headers"],"errcode":0}).to_string(),
        ))
        .await?;
        anyhow::ensure!(
            channels
                .capture_wecom_notification(&revision, peer.into(), group)
                .await
                .is_err()
        );
        let users: &[&str] = if open {
            &["u", "u"]
        } else {
            &["denied", "u", "u"]
        };
        for user in users {
            let mut msg = json!({
                "cmd": "aibot_msg_callback", "headers": {"req_id":"original"},
                "body": {
                    "msgtype": "text", "chattype": "single", "msgid": message_id,
                    "aibotid": "bot", "from": {"userid":user}, "text":{"content":"请用中文打招呼"}
                }
            });
            if group {
                msg["body"]["chattype"] = json!("group");
                msg["body"]["chatid"] = json!("g");
                msg["body"]["text"]["content"] = json!("@Echo 请用中文打招呼");
            }
            ws.send(Message::Text(msg.to_string())).await?;
        }
        loop {
            let frame: Value = serde_json::from_str(
                ws.next()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("missing reply"))??
                    .to_text()?,
            )?;
            anyhow::ensure!(frame["headers"]["req_id"] == "original");
            ws.send(Message::Text(
                json!({"headers":frame["headers"],"errcode":0}).to_string(),
            ))
            .await?;
            if frame["body"]["stream"]["finish"] == true {
                anyhow::ensure!(
                    frame["body"]["stream"]["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("Echo 企微真实通道测试答复")),
                    "unexpected local reply {frame}"
                );
                break;
            }
        }
        anyhow::ensure!(llm.call_count() == 2, "duplicate invocation");
        let choices=channels.notification_options("global").await.map_err(anyhow::Error::msg)?;
        anyhow::ensure!(choices["connections"]["wecom"]=="connected");
        let verified=choices["wecom"].as_array().ok_or_else(||anyhow::anyhow!("missing sessions"))?;
        anyhow::ensure!(verified.len()==1 && verified.first().is_some_and(|v|v["peer"]==peer&&v["group"]==group));
        let selection=channels.wecom_notification_selection("global".into(),revision.clone(),group,"begin".into(),None).await.map_err(anyhow::Error::msg)?;
        let phrase=selection["phrase"].as_str().ok_or_else(||anyhow::anyhow!("no phrase"))?;
        let challenge=selection["id"].as_str().ok_or_else(||anyhow::anyhow!("no id"))?.to_string();
        let mut linking=json!({"cmd":"aibot_msg_callback","headers":{"req_id":"pair"},
          "body":{"msgtype":"text","chattype":"single","msgid":format!("link-{message_id}"),"aibotid":"bot","from":{"userid":"u"},"text":{"content":phrase}}});
        if group{
            linking["body"]["chattype"]=json!("group");
            linking["body"]["chatid"]=json!(peer);
            linking["body"]["text"]["content"]=json!(format!("@Echo {phrase}"));
        }
        ws.send(Message::Text(linking.to_string())).await?;
        loop {
            let frame:Value=serde_json::from_str(ws.next().await.ok_or_else(||anyhow::anyhow!("missing pairing response"))??.to_text()?)?;
            anyhow::ensure!(frame["headers"]["req_id"]=="pair");
            ws.send(Message::Text(json!({"headers":frame["headers"],"errcode":0}).to_string())).await?;
            if frame["body"]["stream"]["finish"]==true{
                anyhow::ensure!(frame["body"]["stream"]["content"].as_str().is_some_and(|text|text.contains("已识别当前会话")));
                break;
            }
        }
        let matched=channels.wecom_notification_selection("global".into(),revision.clone(),group,"status".into(),Some(challenge.clone())).await.map_err(anyhow::Error::msg)?;
        anyhow::ensure!(matched["phase"]=="confirmed"&&matched["peer"]==peer&&matched["group"]==group);
        anyhow::ensure!(llm.call_count()==2&&state.config.configuration_revision()==revision);
        channels.wecom_notification_selection("global".into(),revision.clone(),group,"cancel".into(),Some(challenge.clone())).await.map_err(anyhow::Error::msg)?;
        let gone=channels.wecom_notification_selection("global".into(),revision.clone(),group,"status".into(),Some(challenge)).await.map_err(anyhow::Error::msg)?;
        anyhow::ensure!(gone["phase"]=="expired");
        let dest = channels
            .capture_wecom_notification(&revision, peer.into(), group)
            .await
            .map_err(anyhow::Error::msg)?;
        state
            .models().update_channels_config_owned(revision, move |config| {
                config.wecom.background = Some(dest);
                Ok(())
            })
            .await?;
        let frozen = binding
            .freeze_background("run", "global")
            .await
            .ok_or_else(|| anyhow::anyhow!("background route unavailable"))?;
        let result = binding.send(&frozen, "key", "通知内容");
        let server = async {
            let frame: Value = serde_json::from_str(
                ws.next()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("missing push"))??
                    .to_text()?,
            )?;
            anyhow::ensure!(
                frame["cmd"] == "aibot_send_msg"
                    && frame["body"]["chatid"] == peer
                    && frame["body"]["chat_type"] == (if group { 2 } else { 1 })
                    && frame["body"]["markdown"]["content"] == "通知内容"
            );
            ws.send(Message::Text(
                json!({"headers":frame["headers"],"errcode":0}).to_string(),
            ))
            .await?;
            Ok::<_, anyhow::Error>(())
        };
        let (receipt, sent) = tokio::join!(result, server);
        sent?;
        anyhow::ensure!(matches!(
            receipt,
            Ok(echo_agent::channels::weixin::WeixinSendOutcome::Accepted { .. })
        ));
        Ok::<_, anyhow::Error>(())
    })
    .await;
    let settled = lifecycle
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    observed??;
    anyhow::ensure!(settled.is_clean(), "{settled:?}");
    Ok(())
}

#[cfg(test)]
#[test]
fn wecom_explicit_limits_survive_persistence_and_empty_lists() -> anyhow::Result<()> {
    let mut bot = WecomChannelConfig::default();
    assert_eq!(bot.access_mode(), WecomAccessMode::All);
    bot.access = Some(WecomAccessMode::DirectOnly);
    assert!(bot.protocol().allows(ChatType::Direct, "u"));
    assert!(!bot.protocol().allows(ChatType::Group, "g"));
    bot.access = Some(WecomAccessMode::Allowlist);
    let bot: WecomChannelConfig = serde_yaml::from_str(&serde_yaml::to_string(&bot)?)?;
    assert!(!bot.protocol().allows(ChatType::Direct, "u"));
    assert!(!bot.protocol().allows(ChatType::Group, "g"));
    for old in [
        json!({"users":["u"]}),
        json!({"direct":true}),
        json!({"groups":["g"]}),
    ] {
        let old: WecomChannelConfig = serde_json::from_value(old)?;
        assert_eq!(old.access_mode(), WecomAccessMode::Allowlist);
    }
    assert!(serde_json::from_value::<WecomChannelConfig>(json!({"access":"invalid"})).is_err());
    Ok(())
}
