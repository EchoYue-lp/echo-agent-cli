//! 企微和 QQ 机器人各持有独立扫码任务。每次授权只持有一个本机 ID，临时查询凭据随原任务释放。
use super::*;
use echo_agent::channels::wecom::bot_qr::{BotQrApi, LIFETIME, POLL_INTERVAL, Progress};
use futures::{FutureExt, future::BoxFuture, future::Shared};
use tokio::sync::watch;
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize)]
pub struct WecomQrStatus {
    challenge_id: Option<String>,
    phase: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    qr_svg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
    configuration_revision: String,
}

impl std::fmt::Debug for WecomQrStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WecomQrStatus")
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

type Join = Shared<BoxFuture<'static, Result<(), String>>>;
struct Scan {
    view: watch::Receiver<WecomQrStatus>,
    cancel: CancellationToken,
    join: Join,
}

#[derive(Default)]
pub(super) struct ScanOwner(Mutex<Option<Scan>>);

impl ScanOwner {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Scan>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(super) fn has_operation(&self) -> bool {
        self.slot().is_some()
    }
    pub(super) fn cancel(&self) {
        if let Some(scan) = self.slot().as_ref() {
            scan.cancel.cancel();
        }
    }
    // 所有替换、停止和关闭均在 operation 内等待同一个 JoinHandle。
    pub(super) async fn stop(&self) -> Result<(), String> {
        let join = self.slot().as_ref().map(|scan| {
            scan.cancel.cancel();
            scan.join.clone()
        });
        if let Some(join) = join {
            join.await?;
        }
        Ok(())
    }
    fn status(&self, id: Option<&str>, state: &AppState) -> Result<WecomQrStatus, String> {
        let slot = self.slot();
        let mut view = if let Some(scan) = slot.as_ref() {
            // 先检查发送端，再读最终值，避免读到 saving 后因刚刚完成而误报失败。
            let closed = scan.view.has_changed().is_err();
            let mut v = scan.view.borrow().clone();
            if closed
                && matches!(
                    v.phase,
                    "generating" | "waiting_scan" | "waiting_confirmation" | "saving"
                )
            {
                v.phase = "failed";
                v.error = Some("扫码任务意外结束，请重新载入配置");
                v.qr_svg = None;
            }
            v
        } else {
            WecomQrStatus {
                challenge_id: None,
                phase: "idle",
                qr_svg: None,
                error: None,
                configuration_revision: state.config.configuration_revision(),
            }
        };
        if id.is_some() && id != view.challenge_id.as_deref() {
            return Err("二维码已更新，请重新获取".into());
        }
        if !matches!(view.phase, "saving" | "idle")
            && state.config.configuration_revision() != view.configuration_revision
        {
            view.phase = "stale";
            view.qr_svg = None;
            view.error = Some("配置已变更，请重新载入");
        }
        Ok(view)
    }
}

fn publish(view: &watch::Sender<WecomQrStatus>, phase: &'static str, error: Option<&'static str>) {
    view.send_modify(|v| {
        v.phase = phase;
        v.error = error;
        if !matches!(phase, "waiting_scan" | "waiting_confirmation") {
            v.qr_svg = None;
        }
    });
}

enum Provider {
    Wecom(BotQrApi),
    Qq,
}
impl Provider {
    fn channel(&self) -> ManagedChannel {
        match self {
            Self::Wecom(_) => ManagedChannel::Wecom,
            Self::Qq => ManagedChannel::Qqbot,
        }
    }
    async fn scan(
        &self,
        view: &watch::Sender<WecomQrStatus>,
        interval: Duration,
    ) -> Result<Progress, String> {
        match self {
            Self::Wecom(api) => scan(api, view, interval).await,
            Self::Qq => {
                use echo_agent::channels::integration::qq_binding::{
                    Binding, Progress as QqProgress,
                };
                let binding = Binding::begin().await?;
                let svg = super::weixin_auth::qr_svg(&binding.qr_url())?;
                view.send_modify(|v| {
                    v.qr_svg = Some(svg);
                    v.phase = "waiting_scan";
                });
                loop {
                    tokio::time::sleep(interval).await;
                    match binding.poll().await? {
                        QqProgress::Waiting => (),
                        QqProgress::Expired => return Ok(Progress::Expired),
                        QqProgress::Bound(config) => {
                            return Ok(Progress::Authorized {
                                bot_id: config.app_id,
                                secret: config.client_secret,
                            });
                        }
                    }
                }
            }
        }
    }
}

impl ChannelRuntime {
    pub async fn qq_login_status(&self, id: Option<String>) -> Result<WecomQrStatus, String> {
        self.qq_qr.status(id.as_deref(), self.state()?.as_ref())
    }
    pub async fn cancel_qq_login(&self, id: String) -> Result<WecomQrStatus, String> {
        let _guard = self.operation.lock().await;
        self.qq_login_status(Some(id.clone())).await?;
        self.qq_qr.stop().await?;
        self.qq_login_status(Some(id)).await
    }
    pub async fn begin_qq_login(
        self: &Arc<Self>,
        revision: String,
    ) -> Result<WecomQrStatus, String> {
        self.begin_scan(
            revision,
            Provider::Qq,
            Duration::from_secs(300),
            Duration::from_secs(2),
        )
        .await
    }

    pub async fn wecom_login_status(&self, id: Option<String>) -> Result<WecomQrStatus, String> {
        self.wecom_qr.status(id.as_deref(), self.state()?.as_ref())
    }

    pub async fn cancel_wecom_login(&self, id: String) -> Result<WecomQrStatus, String> {
        let _guard = self.operation.lock().await;
        self.wecom_login_status(Some(id.clone())).await?;
        self.wecom_qr.stop().await?;
        self.wecom_login_status(Some(id)).await
    }

    pub async fn begin_wecom_login(
        self: &Arc<Self>,
        revision: String,
    ) -> Result<WecomQrStatus, String> {
        let api = BotQrApi::new().map_err(|_| "企业微信扫码服务初始化失败")?;
        self.begin_wecom_scan(revision, api, LIFETIME, POLL_INTERVAL)
            .await
    }

    async fn begin_wecom_scan(
        self: &Arc<Self>,
        revision: String,
        api: BotQrApi,
        lifetime: Duration,
        interval: Duration,
    ) -> Result<WecomQrStatus, String> {
        self.begin_scan(revision, Provider::Wecom(api), lifetime, interval)
            .await
    }
    async fn begin_scan(
        self: &Arc<Self>,
        revision: String,
        provider: Provider,
        lifetime: Duration,
        interval: Duration,
    ) -> Result<WecomQrStatus, String> {
        let channel = provider.channel();
        let scan_owner = if matches!(channel, ManagedChannel::Qqbot) {
            &self.qq_qr
        } else {
            &self.wecom_qr
        };
        let _guard = self.operation.lock().await;
        let state = self.state()?;
        if state.config.configuration_revision() != revision {
            return Err("配置已变更，请重新载入机器人配置".into());
        }
        if let Some(handle) = self.handle(channel.id())? {
            let snapshot = handle.management_snapshot().await;
            if snapshot.handler_attached || !snapshot.shutdown_settled {
                return Err("请先断开机器人，再扫码连接".into());
            }
        }
        scan_owner.stop().await?;
        let initial = WecomQrStatus {
            challenge_id: Some(uuid::Uuid::new_v4().to_string()),
            phase: "generating",
            qr_svg: None,
            error: None,
            configuration_revision: revision,
        };
        let (view, rx) = watch::channel(initial.clone());
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let owner = Arc::downgrade(self);
        let mut slot = scan_owner.slot();
        if !self.accepting.load(Ordering::Acquire) {
            return Err("渠道正在关闭".into());
        }
        let task = tokio::spawn(async move {
            let deadline = Instant::now() + lifetime;
            let result = tokio::select! {
                biased;
                _=token.cancelled()=>return publish(&view,"cancelled",None),
                _=tokio::time::sleep_until(deadline)=>return publish(&view,"expired",None),
                result=provider.scan(&view,interval)=>result,
            };
            match result {
                Ok(Progress::Authorized { bot_id, secret }) => {
                    let Some(runtime) = owner.upgrade() else {
                        return publish(&view, "cancelled", None);
                    };
                    // 与 stop 共用锁。等待锁时必须可取消，进入配置事务后则观察真实提交结果。
                    let _guard = tokio::select! {
                        biased;
                        _=token.cancelled()=>return publish(&view,"cancelled",None),
                        _=tokio::time::sleep_until(deadline)=>return publish(&view,"expired",None),
                        guard=runtime.operation.lock()=>guard,
                    };
                    if !runtime.accepting.load(Ordering::Acquire) || token.is_cancelled() {
                        return publish(&view, "cancelled", None);
                    }
                    runtime.finish_scan(channel, &view, bot_id, secret).await;
                }
                Ok(Progress::Expired) => publish(&view, "expired", None),
                Ok(Progress::Cancelled) => publish(&view, "cancelled", None),
                _ => publish(
                    &view,
                    "failed",
                    Some("无法完成机器人扫码，请检查网络或重新获取二维码"),
                ),
            }
        });
        let join = async move { task.await.map_err(|_| "机器人扫码任务异常退出".to_owned()) }
            .boxed()
            .shared();
        *slot = Some(Scan {
            view: rx,
            cancel,
            join,
        });
        Ok(initial)
    }

    async fn finish_scan(
        &self,
        channel: ManagedChannel,
        view: &watch::Sender<WecomQrStatus>,
        bot_id: String,
        secret: String,
    ) {
        let Ok(state) = self.state() else {
            return publish(view, "cancelled", None);
        };
        let revision = view.borrow().configuration_revision.clone();
        if state.config.configuration_revision() != revision {
            return publish(view, "stale", Some("配置已变更，请重新载入"));
        }
        let epoch = match self.handle(channel.id()) {
            Ok(Some(handle)) => {
                let snapshot = handle.management_snapshot().await;
                if snapshot.handler_attached || !snapshot.shutdown_settled {
                    return publish(view, "failed", Some("机器人连接已变更，请重新扫码"));
                }
                Some(snapshot.mutation_epoch.to_string())
            }
            Ok(None) => None,
            Err(_) => return publish(view, "failed", Some("无法读取机器人连接")),
        };
        let applied = self
            .configured_revisions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(channel.id())
            .cloned();
        publish(view, "saving", None);
        let saved = state
            .models()
            .update_channels_config_owned(revision, move |channels| {
                if matches!(channel, ManagedChannel::Qqbot) {
                    channels.qq.enabled = true;
                    channels.qq.app_id = bot_id;
                    channels.qq.client_secret = secret;
                    channels.qq.webhook.enabled = false;
                    return plugin_from_config(channel, channels).map(|_| ());
                }
                let bot = &mut channels.wecom;
                // 新用户默认开放单聊和群内 @。换绑保留已选范围，清除旧机器人的具体身份。
                bot.access = Some(bot.access_mode());
                if bot.bot_id != bot_id {
                    bot.users.clear();
                    bot.groups.clear();
                    bot.direct = false;
                }
                if bot.bot_id != bot_id || bot.secret != secret || bot.generation.is_empty() {
                    bot.generation = uuid::Uuid::new_v4().to_string();
                }
                bot.bot_id = bot_id;
                bot.secret = secret;
                bot.enabled = true;
                bot.protocol()
                    .validate()
                    .map_err(|_| "机器人凭据无效".to_string())
            })
            .await;
        let Ok(receipt) = saved else {
            return publish(view, "failed", Some("未确认凭据保存，请重新载入机器人配置"));
        };
        let revision = receipt.configuration_revision;
        view.send_modify(|v| v.configuration_revision = revision.clone());
        let started = self
            .control_locked(
                channel,
                revision,
                epoch,
                applied,
                ChannelControlAction::Start,
                true,
            )
            .await;
        publish(
            view,
            "authorized",
            started.err().map(|_| "凭据已保存，连接未启动，请手动连接"),
        );
    }
}

async fn scan(
    api: &BotQrApi,
    view: &watch::Sender<WecomQrStatus>,
    interval: Duration,
) -> Result<Progress, String> {
    let challenge = api.generate().await.map_err(|_| "无法生成二维码")?;
    let svg = super::weixin_auth::qr_svg(challenge.qr_content())?;
    view.send_modify(|v| {
        v.qr_svg = Some(svg);
        v.phase = "waiting_scan";
    });
    let mut retries = 0u8;
    loop {
        match api.query(&challenge).await {
            Ok(Progress::Scanned) => {
                retries = 0;
                publish(view, "waiting_confirmation", None);
            }
            Ok(Progress::Waiting) => retries = 0,
            Ok(result) => return Ok(result),
            Err(_) if retries < 2 => retries = retries.saturating_add(1),
            Err(_) => return Err("企业微信扫码查询失败".into()),
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::Query, routing::get};
    use echo_agent::channels::wecom::test_support::{Message, accept_async};
    use futures::{SinkExt, StreamExt};
    use tokio::time::timeout;

    struct Fixture {
        addr: std::net::SocketAddr,
        response: Arc<Mutex<Value>>,
        close: CancellationToken,
        server: tokio::task::JoinHandle<std::io::Result<()>>,
    }
    impl Fixture {
        async fn new(url: &'static str) -> anyhow::Result<Self> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let response = Arc::new(Mutex::new(json!({"status":"init"})));
            let current = response.clone();
            let router = Router::new()
                .route(
                    "/ai/qc/generate",
                    get(
                        move |Query(args): Query<HashMap<String, String>>| async move {
                            if args.get("source").map(String::as_str) != Some("wecom-cli")
                                || !args.contains_key("plat")
                            {
                                return Json(json!({}));
                            }
                            Json(json!({"data":{"scode":"local+code","auth_url":url}}))
                        },
                    ),
                )
                .route(
                    "/ai/qc/query_result",
                    get(move |Query(args): Query<HashMap<String, String>>| {
                        let current = current.clone();
                        async move {
                            if args.get("scode").map(String::as_str) != Some("local+code") {
                                return Json(json!({}));
                            }
                            let value = current.lock().unwrap_or_else(|e| e.into_inner()).clone();
                            Json(json!({"data":value}))
                        }
                    }),
                );
            let close = CancellationToken::new();
            let shutdown = close.clone();
            let server = tokio::spawn(async move {
                axum::serve(listener, router)
                    .with_graceful_shutdown(shutdown.cancelled_owned())
                    .await
            });
            Ok(Self {
                addr,
                response,
                close,
                server,
            })
        }
        fn respond(&self, value: Value) {
            *self.response.lock().unwrap_or_else(|e| e.into_inner()) = value;
        }
        async fn start(
            &self,
            runtime: &Arc<ChannelRuntime>,
            lifetime: Duration,
        ) -> anyhow::Result<String> {
            let rev = runtime
                .state()
                .map_err(anyhow::Error::msg)?
                .config
                .configuration_revision();
            let view = runtime
                .begin_wecom_scan(
                    rev,
                    BotQrApi::for_local_fixture(self.addr)?,
                    lifetime,
                    Duration::from_millis(15),
                )
                .await
                .map_err(anyhow::Error::msg)?;
            view.challenge_id
                .ok_or_else(|| anyhow::anyhow!("missing challenge"))
        }
        async fn stop(self) -> anyhow::Result<()> {
            self.close.cancel();
            self.server.await??;
            Ok(())
        }
    }
    const URL: &str =
        "https://work.weixin.qq.com/ai/qc/c?s=local%2Bcode&hide_more_btn=1&for_native=1";
    async fn phase(
        runtime: &ChannelRuntime,
        id: &str,
        expected: &str,
    ) -> anyhow::Result<WecomQrStatus> {
        timeout(Duration::from_secs(5), async {
            loop {
                let view = runtime
                    .wecom_login_status(Some(id.into()))
                    .await
                    .map_err(anyhow::Error::msg)?;
                if view.phase == expected {
                    return Ok(view);
                }
                anyhow::ensure!(
                    !matches!(view.phase, "failed" | "expired" | "cancelled" | "stale"),
                    "unexpected phase {view:?}"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scan_saves_secret_once_then_subscribes_without_granting_old_access()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let state = super::super::tests::state(root.path()).await?;
        state
            .models()
            .update_channels_config_owned(state.config.configuration_revision(), |cfg| {
                cfg.wecom.bot_id = "old".into();
                cfg.wecom.secret = "old-secret".into();
                cfg.wecom.generation = "old-generation".into();
                cfg.wecom.direct = true;
                cfg.wecom.users = vec!["old-user".into()];
                cfg.wecom.groups = vec!["old-group".into()];
                Ok(())
            })
            .await?;
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut runtime = ChannelRuntime::new(&state);
        runtime.wecom_fixture_address = Some(socket.local_addr()?);
        let runtime = Arc::new(runtime);
        let provider = Fixture::new(URL).await?;
        let id = provider.start(&runtime, LIFETIME).await?;
        let waiting = phase(&runtime, &id, "waiting_scan").await?;
        assert!(
            waiting
                .qr_svg
                .as_deref()
                .is_some_and(|s| s.starts_with("<svg"))
        );
        assert!(!format!("{waiting:?}").contains("svg"));
        assert!(!serde_json::to_string(&waiting)?.contains("local+code"));
        provider.respond(json!({"status":"scanned"}));
        phase(&runtime, &id, "waiting_confirmation").await?;
        provider.respond(json!({"status":"success","bot_info":{"botid":"new-bot","secret":"fixture-only-secret"}}));
        let authorized = phase(&runtime, &id, "authorized").await?;
        assert_eq!(authorized.error, None);
        assert!(authorized.qr_svg.is_none());
        let saved = crate::config::load_config_file(&root.path().join("eko.yaml"))
            .map_err(anyhow::Error::msg)?
            .channels
            .wecom;
        assert!(
            saved.enabled && saved.bot_id == "new-bot" && saved.secret == "fixture-only-secret"
        );
        assert!(saved.users.is_empty() && saved.groups.is_empty() && !saved.direct);
        assert_eq!(
            saved.access,
            Some(crate::config::WecomAccessMode::Allowlist)
        );
        assert_ne!(saved.generation, "old-generation");
        let view = runtime.configuration().await.map_err(anyhow::Error::msg)?;
        assert_eq!(view["revision"], authorized.configuration_revision);
        assert!(
            !format!("{view}{}", serde_json::to_string(&authorized)?)
                .contains("fixture-only-secret")
        );
        let handle = runtime
            .handle("wecom")
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("not registered"))?;
        assert_ne!(
            handle.management_snapshot().await.transport.phase,
            ChannelTransportPhase::Ready
        );
        let mut ws =
            accept_async(timeout(Duration::from_secs(5), socket.accept()).await??.0).await?;
        let msg = timeout(Duration::from_secs(5), ws.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing subscribe"))??;
        let frame: Value = serde_json::from_str(msg.to_text()?)?;
        assert!(
            frame["cmd"] == "aibot_subscribe"
                && frame["body"]["bot_id"] == "new-bot"
                && frame["body"]["secret"] == "fixture-only-secret"
        );
        ws.send(Message::Text(
            json!({"headers":frame["headers"],"errcode":0}).to_string(),
        ))
        .await?;
        let sender = runtime
            .current_wecom()
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("no sender"))?;
        assert!(sender.wait_connected().await);
        // 换绑保留名单模式，旧成员只能被发现，不能触发助手或取得通知资格。
        ws.send(Message::Text(
            json!({"cmd":"aibot_msg_callback","headers":{"req_id":"first-contact"},
                "body":{"msgtype":"text","chattype":"single","msgid":"first","aibotid":"new-bot",
                    "from":{"userid":"old-user"},"text":{"content":"hello"}}})
            .to_string(),
        ))
        .await?;
        timeout(Duration::from_secs(5), async {
            loop {
                let status = runtime.status().await.map_err(anyhow::Error::msg)?;
                if status["channels"].as_array().is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row["id"] == "wecom" && row["discovered"] == json!([["old-user", null]])
                    })
                }) {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert!(
            runtime
                .capture_wecom_notification(
                    &authorized.configuration_revision,
                    "old-user".into(),
                    false
                )
                .await
                .is_err()
        );
        assert!(provider.start(&runtime, LIFETIME).await.is_err());
        assert_eq!(
            runtime
                .cancel_wecom_login(id)
                .await
                .map_err(anyhow::Error::msg)?
                .phase,
            "authorized"
        );
        assert_eq!(
            state.config.configuration_revision(),
            authorized.configuration_revision
        );
        runtime
            .control(
                ManagedChannel::Wecom,
                authorized.configuration_revision.clone(),
                Some(
                    handle
                        .management_snapshot()
                        .await
                        .mutation_epoch
                        .to_string(),
                ),
                Some(authorized.configuration_revision.clone()),
                ChannelControlAction::Stop,
            )
            .await
            .map_err(anyhow::Error::msg)?;
        state
            .models()
            .update_channels_config_owned(authorized.configuration_revision, |cfg| {
                cfg.wecom.generation = "replacement".into();
                Ok(())
            })
            .await?;
        let status = runtime.status().await.map_err(anyhow::Error::msg)?;
        assert!(!status.to_string().contains("old-user"));
        runtime
            .shutdown_and_wait()
            .await
            .map_err(anyhow::Error::msg)?;
        provider.stop().await
    }

    #[tokio::test]
    async fn new_qr_pairing_enables_both_chat_types_without_manual_ids() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let state = super::super::tests::state(root.path()).await?;
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut runtime = ChannelRuntime::new(&state);
        runtime.wecom_fixture_address = Some(socket.local_addr()?);
        let runtime = Arc::new(runtime);
        let provider = Fixture::new(URL).await?;
        provider.respond(json!({"status":"success","bot_info":{"botid":"new","secret":"fixture"}}));
        let id = provider.start(&runtime, LIFETIME).await?;
        assert!(phase(&runtime, &id, "authorized").await?.error.is_none());
        let saved = crate::config::load_config_file(&root.path().join("eko.yaml"))
            .map_err(anyhow::Error::msg)?
            .channels
            .wecom;
        assert_eq!(saved.access, Some(crate::config::WecomAccessMode::All));
        assert!(
            saved
                .protocol()
                .allows(echo_agent::channels::ChatType::Direct, "member")
        );
        assert!(
            saved
                .protocol()
                .allows(echo_agent::channels::ChatType::Group, "room")
        );
        runtime
            .shutdown_and_wait()
            .await
            .map_err(anyhow::Error::msg)?;
        provider.stop().await
    }

    #[tokio::test]
    async fn refresh_cancel_expiry_bad_response_and_shutdown_cannot_authorize() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let state = super::super::tests::state(root.path()).await?;
        let revision = state.config.configuration_revision();
        let runtime = Arc::new(ChannelRuntime::new(&state));
        let bad = Fixture::new("https://example.invalid/ai/qc/c?s=local%2Bcode").await?;
        let id = bad.start(&runtime, LIFETIME).await?;
        assert!(phase(&runtime, &id, "failed").await?.qr_svg.is_none());
        bad.stop().await?;
        let provider = Fixture::new(URL).await?;
        let id = provider.start(&runtime, LIFETIME).await?;
        phase(&runtime, &id, "waiting_scan").await?;
        let fresh = provider.start(&runtime, LIFETIME).await?;
        assert_ne!(id, fresh);
        assert!(runtime.cancel_wecom_login(id).await.is_err());
        phase(&runtime, &fresh, "waiting_scan").await?;
        let cancelled = runtime
            .cancel_wecom_login(fresh)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(cancelled.phase, "cancelled");
        assert!(cancelled.qr_svg.is_none());
        let id = provider.start(&runtime, Duration::from_millis(60)).await?;
        phase(&runtime, &id, "expired").await?;
        provider.respond(json!({"status":"success","bot_info":{"botid":"invalid"}}));
        let id = provider.start(&runtime, LIFETIME).await?;
        phase(&runtime, &id, "failed").await?;
        provider.respond(json!({"status":"init"}));
        let id = provider.start(&runtime, LIFETIME).await?;
        phase(&runtime, &id, "waiting_scan").await?;
        assert_eq!(state.config.configuration_revision(), revision);
        state
            .models()
            .update_channels_config_owned(revision, |cfg| {
                cfg.qq.app_id = "other".into();
                Ok(())
            })
            .await?;
        provider
            .respond(json!({"status":"success","bot_info":{"botid":"old","secret":"late-secret"}}));
        let join = runtime
            .wecom_qr
            .slot()
            .as_ref()
            .map(|s| s.join.clone())
            .ok_or_else(|| anyhow::anyhow!("missing scan"))?;
        timeout(Duration::from_secs(5), join)
            .await?
            .map_err(anyhow::Error::msg)?;
        phase(&runtime, &id, "stale").await?;
        assert!(
            state
                .config
                .app_config
                .read()
                .await
                .channels
                .wecom
                .secret
                .is_empty()
        );
        provider.respond(json!({"status":"init"}));
        let id = provider.start(&runtime, LIFETIME).await?;
        phase(&runtime, &id, "waiting_scan").await?;
        runtime
            .shutdown_and_wait()
            .await
            .map_err(anyhow::Error::msg)?;
        phase(&runtime, &id, "cancelled").await?;
        assert!(provider.start(&runtime, LIFETIME).await.is_err());
        provider.stop().await
    }
}
