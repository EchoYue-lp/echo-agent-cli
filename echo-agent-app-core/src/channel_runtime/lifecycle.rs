//! 定时通知与同一渠道的控制操作互斥，不在发送期间占有全局 operation。
use super::*;
use crate::notifications::delivery::SendEvidence;
use crate::scheduler::notifications::{ChannelNotificationSource, SourceChannel, channel_identity};
use echo_agent::channels::{ChatType, OutboundMessage, OutboundSendObserver, OutboundSendOutcome};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

// ChannelManager 每种渠道只有一个 entry，重连会在该 entry 内置换 plugin。
// 写者在 operation 之前排队。排队时新通知不等待切换后的实例，保留原义务。
#[derive(Default)]
pub(super) struct NotificationGates {
    dingtalk: Arc<RwLock<()>>,
    feishu: Arc<RwLock<()>>,
    qq: Arc<RwLock<()>>,
    weixin: Arc<RwLock<()>>,
    wecom: Arc<RwLock<()>>,
}

impl NotificationGates {
    pub(super) fn for_channel(&self, channel: ManagedChannel) -> &Arc<RwLock<()>> {
        match channel {
            ManagedChannel::Dingtalk => &self.dingtalk,
            ManagedChannel::Feishu => &self.feishu,
            ManagedChannel::Qqbot => &self.qq,
            ManagedChannel::Weixin => &self.weixin,
            ManagedChannel::Wecom => &self.wecom,
        }
    }

    pub(super) async fn drain(&self) {
        for gate in [
            &self.dingtalk,
            &self.feishu,
            &self.qq,
            &self.weixin,
            &self.wecom,
        ] {
            drop(gate.write().await);
        }
    }
}

struct InstanceSendLease {
    handle: ChannelHandle,
    epoch: u64,
    ding: Option<DingTalkConfig>,
    permit: OwnedRwLockReadGuard<()>,
}

// 入队后，即使等待方消失，原发送队列仍通过 observer 持有本代许可。
#[derive(Debug)]
struct SendObservation {
    _permit: OwnedRwLockReadGuard<()>,
    accepting: Arc<AtomicBool>,
    outcome: std::sync::OnceLock<OutboundSendOutcome>,
}

#[async_trait::async_trait]
impl OutboundSendObserver for SendObservation {
    async fn started(&self) -> echo_agent::error::Result<bool> {
        // 原通知账本已持久化 effect_started，不能在这里创建第二份尝试。
        Ok(true)
    }
    async fn before_network(&self) -> echo_agent::error::Result<bool> {
        Ok(self.accepting.load(Ordering::Acquire))
    }
    async fn finished(&self, outcome: OutboundSendOutcome) -> echo_agent::error::Result<()> {
        let _ = self.outcome.set(outcome);
        Ok(())
    }
}

struct SourceReceipt {
    // 仅供旧 source_notification 调用方观察适配器返回值。
    adapter_ok: bool,
    evidence: SendEvidence,
}

/// 配置检查的产物：只携带已核对的渠道、期望账号代次与钉钉配置；不含租约。
struct CheckedSource {
    channel: ManagedChannel,
    expected: (String, String),
    ding: Option<DingTalkConfig>,
}

impl ChannelRuntime {
    // 仅由已落盘 Deferred 的原调用等待一次。写者退出只提供唤醒，
    // 新尝试仍需重新核验原账号、实例、权限和物理发送许可。
    pub(crate) async fn wait_for_notification_control(&self, channel: ManagedChannel) -> bool {
        if !self.accepting.load(Ordering::Acquire) {
            return false;
        }
        let _read = self.notification_gates.for_channel(channel).read().await;
        let Ok(Some(handle)) = self.handle(channel.id()) else {
            return false;
        };
        handle.management_snapshot().await.handler_attached
            && self.accepting.load(Ordering::Acquire)
    }

    pub(crate) fn notification_observer(
        &self,
        permit: OwnedRwLockReadGuard<()>,
    ) -> Arc<dyn OutboundSendObserver> {
        Arc::new(SendObservation {
            _permit: permit,
            accepting: self.accepting.clone(),
            outcome: std::sync::OnceLock::new(),
        })
    }

    pub(crate) fn try_notification_lease(
        &self,
        channel: ManagedChannel,
    ) -> Option<OwnedRwLockReadGuard<()>> {
        let permit = self
            .notification_gates
            .for_channel(channel)
            .clone()
            .try_read_owned()
            .ok()?;
        self.accepting.load(Ordering::Acquire).then_some(permit)
    }

    /// 1) 配置检查：只读配置快照、source 形状与配置账号代次。无租约、无实例、无发送。
    async fn check_source_configuration(
        &self,
        source: &ChannelNotificationSource,
    ) -> Result<CheckedSource, String> {
        let route = source.route()?;
        let channel = match route.channel {
            SourceChannel::Dingtalk => ManagedChannel::Dingtalk,
            SourceChannel::Feishu => ManagedChannel::Feishu,
            SourceChannel::Qqbot => ManagedChannel::Qqbot,
        };
        let expected = (
            source.account_id.clone(),
            source.credential_generation.clone(),
        );
        let state = self.state()?;
        let (config, _) = state.config.configuration_snapshot().await;
        if channel_identity(&config.channels, channel.id()).as_ref() != Some(&expected) {
            return Err("原会话授权已变更，请从原渠道重新绑定".into());
        }
        let ding = matches!(channel, ManagedChannel::Dingtalk).then(|| {
            let bot = config.channels.dingtalk;
            let options = DingTalkConfig::new(bot.client_id, bot.client_secret);
            #[cfg(test)]
            if let Some(addr) = self.dingtalk_fixture_address {
                return options.with_api_domain(format!("http://{addr}"));
            }
            options
        });
        Ok(CheckedSource {
            channel,
            expected,
            ding,
        })
    }

    /// 2) 账号验证：活动实例账号代次、handler 附着、mutation_epoch 与已取得的通知租约。
    async fn validate_source_account(
        &self,
        checked: CheckedSource,
        permit: OwnedRwLockReadGuard<()>,
    ) -> Result<InstanceSendLease, String> {
        let id = checked.channel.id();
        if self
            .notification_accounts
            .lock()
            .map_err(|_| "渠道实例不可用")?
            .get(id)
            != Some(&checked.expected)
        {
            return Err("原会话授权已变更，请从原渠道重新绑定".into());
        }
        let handle = self.handle(id)?.ok_or("原渠道未连接")?;
        let snapshot = handle.management_snapshot().await;
        if !snapshot.handler_attached {
            return Err("原渠道已停止".into());
        }
        Ok(InstanceSendLease {
            handle,
            epoch: snapshot.mutation_epoch,
            ding: checked.ding,
            permit,
        })
    }

    pub(crate) async fn validate_source(
        &self,
        source: &ChannelNotificationSource,
    ) -> Result<(), String> {
        let route = source.route()?;
        let channel = match route.channel {
            SourceChannel::Dingtalk => ManagedChannel::Dingtalk,
            SourceChannel::Feishu => ManagedChannel::Feishu,
            SourceChannel::Qqbot => ManagedChannel::Qqbot,
        };
        let Some(permit) = self.try_notification_lease(channel) else {
            return Err("渠道正在切换，请稍后重试".into());
        };
        let checked = self.check_source_configuration(source).await?;
        self.validate_source_account(checked, permit)
            .await
            .map(|_| ())
    }

    // None 仅表示在发送前被本渠道控制操作或关闭阻挡。入队后缺失的回执是 Unknown。
    async fn send_source(
        &self,
        source: &ChannelNotificationSource,
        text: &str,
    ) -> Result<Option<SourceReceipt>, String> {
        let route = source.route()?;
        let channel = match route.channel {
            SourceChannel::Dingtalk => ManagedChannel::Dingtalk,
            SourceChannel::Feishu => ManagedChannel::Feishu,
            SourceChannel::Qqbot => ManagedChannel::Qqbot,
        };
        // 顺序不能改：租约先于配置/账号检查，拿不到租约只表示 Busy（可 Deferred）。
        let Some(permit) = self.try_notification_lease(channel) else {
            return Ok(None);
        };
        let checked = self.check_source_configuration(source).await?;
        let lease = self.validate_source_account(checked, permit).await?;
        let current = lease.handle.management_snapshot().await;
        if !self.accepting.load(Ordering::Acquire)
            || !current.handler_attached
            || current.mutation_epoch != lease.epoch
        {
            return Ok(None);
        }
        let observer = Arc::new(SendObservation {
            _permit: lease.permit,
            accepting: self.accepting.clone(),
            outcome: std::sync::OnceLock::new(),
        });
        if let Some(options) = lease.ding {
            let receipt = options
                .notify_text_observed(&source.peer_id, source.group, text, Some(observer))
                .await;
            let evidence = SendEvidence::from_recorded(receipt);
            return Ok(Some(SourceReceipt {
                adapter_ok: evidence.outcome == OutboundSendOutcome::Accepted,
                evidence,
            }));
        }
        let kind = if source.group {
            ChatType::Group
        } else {
            ChatType::Direct
        };
        let mut message = OutboundMessage::new(lease.handle.id(), &source.peer_id, kind, text);
        message.send_observer = Some(observer);
        let receipt = lease.handle.send_observed(lease.epoch, message).await;
        let evidence = SendEvidence::from_recorded(receipt);
        Ok(Some(SourceReceipt {
            adapter_ok: evidence.outcome == OutboundSendOutcome::Accepted,
            evidence,
        }))
    }

    pub(crate) async fn deliver_source(
        &self,
        source: &ChannelNotificationSource,
        text: &str,
    ) -> Result<Option<SendEvidence>, String> {
        Ok(self
            .send_source(source, text)
            .await?
            .map(|receipt| receipt.evidence))
    }

    /// 保留已有适配器调用语义，定时通知结算只能消费 deliver_source 的原始证据。
    pub(crate) async fn source_notification(
        &self,
        source: &ChannelNotificationSource,
        text: Option<&str>,
    ) -> Result<bool, String> {
        match text {
            None => self.validate_source(source).await.map(|()| true),
            Some(text) => self
                .send_source(source, text)
                .await?
                .map(|receipt| receipt.adapter_ok)
                .ok_or_else(|| "渠道正在切换，请稍后重试".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::delivery::AttemptResult;
    use crate::tasks::task_runtime::weixin_delivery::{
        WeixinCompletionPayload, WeixinCronDelivery, WeixinDeliveryTarget,
    };
    use axum::{Json, Router, extract::State, routing::post};
    use echo_agent::delivery::DeliveryClaim;
    use std::time::Duration;
    use tokio::{net::TcpListener, time::timeout};
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct LocalApi {
        messages: Mutex<Vec<(String, Value)>>,
        received: CancellationToken,
        release: CancellationToken,
    }

    async fn ding_message(
        State(api): State<Arc<LocalApi>>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let peer = body
            .pointer("/userIds/0")
            .and_then(Value::as_str)
            .unwrap_or_default();
        api.messages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(("dingtalk".into(), body.clone()));
        match peer {
            "original" => {
                api.received.cancel();
                api.release.cancelled().await;
                Json(json!({"processQueryKey":"fixture"}))
            }
            "refused" => Json(json!({"invalidStaffIdList":["refused"]})),
            "queue" => Json(json!({"processQueryKey":"accepted"})),
            "unknown-first" => {
                let content = body["msgParam"]
                    .as_str()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
                if content.is_some_and(|value| value["content"] == "A2") {
                    Json(json!({"processQueryKey":"accepted"}))
                } else {
                    Json(json!({}))
                }
            }
            _ => Json(json!({})),
        }
    }

    async fn feishu_message(
        State(api): State<Arc<LocalApi>>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        api.messages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(("feishu".into(), body));
        Json(json!({"code":0,"data":{"message_id":"fixture-id"}}))
    }

    async fn listener_epoch(
        runtime: &ChannelRuntime,
        channel: ManagedChannel,
    ) -> anyhow::Result<u64> {
        let handle = runtime
            .handle(channel.id())
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("missing original handle"))?;
        let observation = handle.transport_status().await;
        let mut receiver = observation
            .receiver
            .ok_or_else(|| anyhow::anyhow!("missing transport watch"))?;
        loop {
            let snapshot = receiver.borrow_and_update().clone();
            if snapshot.phase == ChannelTransportPhase::Ready {
                anyhow::ensure!(
                    snapshot.evidence == Some(ChannelTransportEvidence::LocalWebhookListener)
                );
                anyhow::ensure!(
                    handle.management_snapshot().await.mutation_epoch == observation.mutation_epoch
                );
                return Ok(observation.mutation_epoch);
            }
            receiver.changed().await?;
        }
    }

    // 每个渠道均只监听回环。QQ 只重连回调监听器，绝不调用它的公网消息 API。
    async fn start_local(
        runtime: &ChannelRuntime,
        state: &AppState,
        channel: ManagedChannel,
    ) -> anyhow::Result<(String, u64)> {
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let mut patch = json!({
            "channel":channel.id(), "expected_revision":state.config.configuration_revision(),
            "enabled":true, "app_id":"12345", "secret":{"action":"set","value":"local-secret"},
            "mode":"webhook","webhook_bind":socket.local_addr()?.to_string(),"webhook_path":"/events"
        });
        if !matches!(channel, ManagedChannel::Qqbot) {
            patch["verification_token"] = json!({"action":"set","value":"local-token"});
            patch["encrypt_key"] =
                json!({"action":"set","value":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"});
        }
        runtime
            .save_configuration(serde_json::from_value(patch)?)
            .await
            .map_err(anyhow::Error::msg)?;
        let revision = state.config.configuration_revision();
        drop(socket);
        runtime
            .control(
                channel,
                revision.clone(),
                None,
                None,
                ChannelControlAction::Start,
            )
            .await
            .map_err(anyhow::Error::msg)?;
        Ok((revision, listener_epoch(runtime, channel).await?))
    }

    fn claim(
        source: &ChannelNotificationSource,
    ) -> anyhow::Result<DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>> {
        let route = source.route().map_err(anyhow::Error::msg)?;
        let peer = &source.peer_id;
        Ok(DeliveryClaim {
            route: WeixinDeliveryTarget {
                channel_conversation: route.conversation(&source.account_id, peer),
                source_im: Some(route),
                wecom: None,
                account_id: source.account_id.clone(),
                credential_generation: source.credential_generation.clone(),
                peer_id: peer.clone(),
                context_ref: String::new(),
                workspace_id: source.workspace_id.clone(),
                definition_id: "original-definition".into(),
            },
            payload: WeixinCompletionPayload {
                run_id: format!("run-{peer}"),
                occurrence_id: format!("occurrence-{peer}"),
                text: format!("notification-{peer}"),
            },
            message_id: format!("message-{peer}"),
            attempt_id: format!("attempt-{peer}"),
            attempt: 1,
            claimed_at: chrono::Utc::now(),
        })
    }

    async fn exercise(
        runtime: &Arc<ChannelRuntime>,
        state: &Arc<AppState>,
        api: &LocalApi,
    ) -> anyhow::Result<()> {
        let binding = crate::weixin_cron::WeixinCronBinding::default();
        binding.bind(state, runtime).map_err(anyhow::Error::msg)?;
        let (ding_revision, ding_epoch) =
            start_local(runtime, state, ManagedChannel::Dingtalk).await?;
        start_local(runtime, state, ManagedChannel::Feishu).await?;
        let (revision, qq_epoch) = start_local(runtime, state, ManagedChannel::Qqbot).await?;
        let (cfg, _) = state.config.configuration_snapshot().await;
        let source = |channel: &str, peer: &str| -> anyhow::Result<ChannelNotificationSource> {
            let (account_id, credential_generation) = channel_identity(&cfg.channels, channel)
                .ok_or_else(|| anyhow::anyhow!("missing fixture account"))?;
            Ok(ChannelNotificationSource {
                channel: channel.into(),
                account_id,
                credential_generation,
                peer_id: peer.into(),
                group: false,
                workspace_id: "global".into(),
            })
        };
        let ding = source("dingtalk", "original")?;
        let feishu = source("feishu", "ou_fixture")?;
        runtime
            .validate_source(&ding)
            .await
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            api.messages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
        let original = claim(&ding)?;
        let send = binding.send_attempt(&original);
        tokio::pin!(send);
        tokio::select! {
            _ = api.received.cancelled() => (),
            result = &mut send => anyhow::bail!("premature DingTalk result: {result:?}"),
        }
        // 同一账号重连必须排在已接纳调用之后。等待写许可时不再接纳该渠道的新请求。
        let replace = runtime.control(
            ManagedChannel::Dingtalk,
            revision.clone(),
            Some(ding_epoch.to_string()),
            Some(ding_revision),
            ChannelControlAction::Reconnect,
        );
        tokio::pin!(replace);
        anyhow::ensure!(futures::poll!(&mut replace).is_pending());
        let busy = claim(&source("dingtalk", "busy")?)?;
        anyhow::ensure!(matches!(
            binding.send_attempt(&busy).await,
            Ok(AttemptResult::Busy)
        ));
        let other_channels = async {
            let receipt = binding
                .send_attempt(&claim(&feishu)?)
                .await
                .map_err(anyhow::Error::msg)?;
            anyhow::ensure!(matches!(
                receipt,
                AttemptResult::Receipt(receipt)
                    if receipt.evidence.outcome == OutboundSendOutcome::Accepted
            ));
            runtime
                .control(
                    ManagedChannel::Qqbot,
                    revision.clone(),
                    Some(qq_epoch.to_string()),
                    Some(revision.clone()),
                    ChannelControlAction::Reconnect,
                )
                .await
                .map_err(anyhow::Error::msg)?;
            anyhow::ensure!(listener_epoch(runtime, ManagedChannel::Qqbot).await? > qq_epoch);
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            result = other_channels => result?,
            result = &mut send => anyhow::bail!("DingTalk completed before release: {result:?}"),
            _ = &mut replace => anyhow::bail!("replaced a live sender"),
        }
        api.release.cancel();
        anyhow::ensure!(matches!(
            send.await,
            Ok(AttemptResult::Receipt(receipt))
                if receipt.evidence.outcome == OutboundSendOutcome::Accepted
        ));
        replace.await.map_err(anyhow::Error::msg)?;
        anyhow::ensure!(listener_epoch(runtime, ManagedChannel::Dingtalk).await? > ding_epoch);
        for (peer, expected) in [
            ("refused", OutboundSendOutcome::Rejected),
            ("missing", OutboundSendOutcome::Unknown),
        ] {
            let actual = binding
                .send_attempt(&claim(&source("dingtalk", peer)?)?)
                .await
                .map_err(anyhow::Error::msg)?;
            anyhow::ensure!(matches!(actual, AttemptResult::Receipt(receipt)
                    if receipt.evidence.outcome == expected));
        }
        let rotate = json!({
            "channel":"dingtalk", "expected_revision":revision, "enabled":true,
            "app_id":"12345", "secret":{"action":"set","value":"rotated-local-secret"}
        });
        runtime
            .save_configuration(serde_json::from_value(rotate)?)
            .await
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            runtime
                .deliver_source(&ding, "must not send")
                .await
                .is_err()
        );
        let messages = api.messages.lock().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(messages.len() == 4);
        let mut observed = messages.iter();
        anyhow::ensure!(observed.next().is_some_and(|(id, body)| id == "dingtalk"
            && body["userIds"] == json!(["original"])
            && body["robotCode"] == "12345"));
        anyhow::ensure!(
            observed
                .next()
                .is_some_and(|(id, body)| id == "feishu" && body["receive_id"] == "ou_fixture")
        );
        anyhow::ensure!(
            observed
                .next()
                .is_some_and(|(_, body)| body["userIds"] == json!(["refused"]))
        );
        anyhow::ensure!(
            observed
                .next()
                .is_some_and(|(_, body)| body["userIds"] == json!(["missing"]))
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_stop_does_not_reauthorize_retained_handler() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let state = super::super::tests::state(root.path()).await?;
        let identity = {
            let mut config = state.config.app_config.write().await;
            config.channels.qq.enabled = true;
            config.channels.qq.app_id = "test-app".into();
            config.channels.qq.client_secret = "test-only".into();
            channel_identity(&config.channels, "qqbot")
                .ok_or_else(|| anyhow::anyhow!("missing fixture account"))?
        };
        let (plugin, control) = test_support::channel(false, true, false);
        let runtime = ChannelRuntime::with_original_test_plugin(Arc::downgrade(&state), plugin)
            .map_err(anyhow::Error::msg)?;
        let handle = runtime
            .handle("qqbot")
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("missing original handle"))?;
        handle.start(Arc::new(test_support::Handler)).await?;
        runtime
            .notification_accounts
            .lock()
            .map_err(|_| anyhow::anyhow!("account slot"))?
            .insert("qqbot".into(), identity.clone());
        let source = ChannelNotificationSource {
            channel: "qqbot".into(),
            account_id: identity.0,
            credential_generation: identity.1,
            peer_id: "fixture".into(),
            group: false,
            workspace_id: "global".into(),
        };
        // 探针 send 返回 Ok 但没有业务 ACK，严格通知不据此签成功。
        assert_eq!(
            runtime
                .deliver_source(&source, "before")
                .await
                .map_err(anyhow::Error::msg)?
                .map(|evidence| evidence.outcome),
            Some(OutboundSendOutcome::NotSent)
        );
        // 测试插件未实现 recorded send，框架保证 Unsupported 零发送。
        let epoch = handle.management_snapshot().await.mutation_epoch;
        let failed = runtime
            .control(
                ManagedChannel::Qqbot,
                state.config.configuration_revision(),
                Some(epoch.to_string()),
                None,
                ChannelControlAction::Stop,
            )
            .await;
        anyhow::ensure!(failed.is_err() && control.stops.load(Ordering::SeqCst) == 1);
        anyhow::ensure!(handle.management_snapshot().await.handler_attached);
        anyhow::ensure!(runtime.validate_source(&source).await.is_err());
        control.fail.store(false, Ordering::SeqCst);
        runtime
            .shutdown_and_wait()
            .await
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(handle.management_snapshot().await.shutdown_settled);
        Ok(())
    }

    #[derive(Clone, Copy)]
    enum LocalCase {
        IndependentChannels,
        Resume,
        LostWaiter,
        MissingReceipt,
        Rotate,
    }

    async fn exercise_busy_queue(
        runtime: &Arc<ChannelRuntime>,
        state: &Arc<AppState>,
        api: &LocalApi,
        scenario: LocalCase,
    ) -> anyhow::Result<()> {
        use crate::tasks::task_runtime::{
            TaskRunStatus, weixin_delivery::completed_notification_pair,
        };
        use echo_agent::delivery::{DeliveryOutcome, DeliveryPhase};

        let binding = crate::weixin_cron::WeixinCronBinding::default();
        binding.bind(state, runtime).map_err(anyhow::Error::msg)?;
        let (revision, epoch) = start_local(runtime, state, ManagedChannel::Dingtalk).await?;
        let (cfg, _) = state.config.configuration_snapshot().await;
        let (account_id, credential_generation) = channel_identity(&cfg.channels, "dingtalk")
            .ok_or_else(|| anyhow::anyhow!("missing original account"))?;
        let peer = if matches!(scenario, LocalCase::MissingReceipt) {
            "unknown-first"
        } else {
            "queue"
        };
        let target = claim(&ChannelNotificationSource {
            channel: "dingtalk".into(),
            account_id,
            credential_generation,
            peer_id: peer.into(),
            group: false,
            workspace_id: "test".into(),
        })?
        .route;
        let (store, [a1, a2]) = completed_notification_pair(&target)?;
        let events = |id: &str| store.list_events(id, 0).map(|entries| entries.len());
        let before = (events(&a1.run_id())?, events(&a2.run_id())?);

        // 原读者让控制写者排队，再走真实 Run 投递入口。只用接纳记录和写许可做屏障。
        let permit = runtime
            .try_notification_lease(ManagedChannel::Dingtalk)
            .ok_or_else(|| anyhow::anyhow!("original instance unavailable"))?;
        let switch = async {
            if matches!(scenario, LocalCase::Rotate) {
                let patch = json!({
                    "channel":"dingtalk","expected_revision":revision,"enabled":true,
                    "app_id":"12345","secret":{"action":"set","value":"replacement-secret"}
                });
                runtime
                    .save_configuration(serde_json::from_value(patch)?)
                    .await
                    .map_err(anyhow::Error::msg)?;
            } else {
                runtime
                    .control(
                        ManagedChannel::Dingtalk,
                        revision.clone(),
                        Some(epoch.to_string()),
                        Some(revision.clone()),
                        ChannelControlAction::Reconnect,
                    )
                    .await
                    .map_err(anyhow::Error::msg)?;
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::pin!(switch);
        tokio::select! {
            result = &mut switch => anyhow::bail!("control bypassed original sender: {result:?}"),
            _ = async {
                while runtime.try_notification_lease(ManagedChannel::Dingtalk).is_some() {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        let mut first = Box::pin(store.deliver_weixin_completion(&a1, &binding));
        let deferred = async {
            loop {
                if let Some(record) = store.weixin_notification_status(&a1.run_id())?
                    && record.phase == DeliveryPhase::Deferred
                {
                    return Ok::<_, anyhow::Error>(record);
                }
                tokio::task::yield_now().await;
            }
        };
        let parked = tokio::select! {
            result = deferred => result?,
            result = &mut first => anyhow::bail!("delivery lost its control wakeup: {result:?}"),
        };
        anyhow::ensure!(
            !parked.terminal && parked.effect_started_at.is_none() && parked.attempt == 1
        );
        anyhow::ensure!(
            api.messages
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
        if matches!(scenario, LocalCase::LostWaiter) {
            // A1 已确认未发，此处丢弃等待者。重连后只调用 A2，由原 inbox 先推进 A1。
            drop(first);
            drop(permit);
            switch.await?;
            store.deliver_weixin_completion(&a2, &binding).await?;
        } else {
            // 在 A1 排队时 A2 也接纳，且尚未取得任何发送尝试。
            let mut second = Box::pin(store.deliver_weixin_completion(&a2, &binding));
            tokio::select! {
                result = &mut second => anyhow::bail!("second notification bypassed head: {result:?}"),
                result = &mut first => anyhow::bail!("first notification settled before control: {result:?}"),
                result = async {
                    loop {
                        if let Some(record) = store.weixin_notification_status(&a2.run_id())? {
                            anyhow::ensure!(record.phase == DeliveryPhase::Persisted && record.attempt_id.is_none());
                            return Ok::<_, anyhow::Error>(());
                        }
                        tokio::task::yield_now().await;
                    }
                } => result?,
            }
            drop(permit);
            let (changed, one, two) = tokio::join!(switch, first, second);
            changed?;
            one?;
            two?;
        }
        let receipt = |id: &str| -> anyhow::Result<_> {
            store
                .weixin_notification_status(id)?
                .ok_or_else(|| anyhow::anyhow!("missing notification"))
        };
        let first = receipt(&a1.run_id())?;
        let second = receipt(&a2.run_id())?;
        anyhow::ensure!(first.terminal && second.terminal);
        anyhow::ensure!(
            first.message_id == parked.message_id && first.attempt_id != parked.attempt_id
        );
        anyhow::ensure!(first.attempt == 2 && second.attempt == 1);
        anyhow::ensure!(first.route == target && second.route == target);
        anyhow::ensure!(
            first.payload.run_id == a1.run_id() && second.payload.run_id == a2.run_id()
        );
        anyhow::ensure!(first.payload == parked.payload);
        anyhow::ensure!(before == (events(&a1.run_id())?, events(&a2.run_id())?));
        for id in [a1.run_id(), a2.run_id()] {
            anyhow::ensure!(
                store
                    .get_run(&id)?
                    .is_some_and(|r| r.status == TaskRunStatus::Completed)
            );
        }
        let messages = api.messages.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(scenario, LocalCase::Rotate) {
            anyhow::ensure!(messages.is_empty());
            anyhow::ensure!(
                first.outcome == Some(DeliveryOutcome::Failed)
                    && second.outcome == Some(DeliveryOutcome::Failed)
            );
        } else {
            let expected = if matches!(scenario, LocalCase::MissingReceipt) {
                DeliveryOutcome::OutcomeUnknown
            } else {
                DeliveryOutcome::Completed
            };
            anyhow::ensure!(
                first.outcome == Some(expected)
                    && second.outcome == Some(DeliveryOutcome::Completed)
            );
            anyhow::ensure!(messages.len() == 2);
            for ((channel, body), text) in messages.iter().zip(["A1", "A2"]) {
                anyhow::ensure!(channel == "dingtalk" && body["userIds"] == json!([peer]));
                let payload: Value = serde_json::from_str(
                    body["msgParam"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("missing message content"))?,
                )?;
                anyhow::ensure!(payload["content"] == text);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn blocked_dingtalk_does_not_block_feishu_or_other_reconnect() -> anyhow::Result<()> {
        run_local_case(LocalCase::IndependentChannels).await
    }

    #[tokio::test]
    async fn busy_queue_resumes_after_reconnect_without_restarting_runs() -> anyhow::Result<()> {
        run_local_case(LocalCase::Resume).await
    }

    #[tokio::test]
    async fn next_notification_drains_deferred_head_after_waiter_loss() -> anyhow::Result<()> {
        run_local_case(LocalCase::LostWaiter).await
    }

    #[tokio::test]
    async fn missing_ack_is_not_replayed_when_same_target_advances() -> anyhow::Result<()> {
        run_local_case(LocalCase::MissingReceipt).await
    }

    #[tokio::test]
    async fn busy_queue_never_retargets_rotated_credentials() -> anyhow::Result<()> {
        run_local_case(LocalCase::Rotate).await
    }

    async fn run_local_case(scenario: LocalCase) -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let state = super::super::tests::state(root.path()).await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut runtime = ChannelRuntime::new(&state);
        runtime.feishu_fixture_address = Some(listener.local_addr()?);
        runtime.dingtalk_fixture_address = Some(listener.local_addr()?);
        let runtime = Arc::new(runtime);
        let api = Arc::new(LocalApi::default());
        let router = Router::new()
            .route(
                "/v1.0/oauth2/accessToken",
                post(|| async { Json(json!({"accessToken":"local"})) }),
            )
            .route("/v1.0/robot/oToMessages/batchSend", post(ding_message))
            .route(
                "/auth/v3/tenant_access_token/internal",
                post(|| async {
                    Json(json!({"code":0,"tenant_access_token":"local","expire":7200}))
                }),
            )
            .route("/im/v1/messages", post(feishu_message))
            .with_state(api.clone());
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
        });
        let result = timeout(Duration::from_secs(30), async {
            match scenario {
                LocalCase::IndependentChannels => exercise(&runtime, &state, &api).await,
                _ => exercise_busy_queue(&runtime, &state, &api, scenario).await,
            }
        })
        .await;
        api.release.cancel();
        stop.cancel();
        let closed = timeout(Duration::from_secs(10), runtime.shutdown_and_wait()).await;
        server.await??;
        closed?.map_err(anyhow::Error::msg)?;
        result?
    }
}
