// Consumer scenarios share the real Scanner/Session/pump/Ready and sender.
// The constructor argument is only a test dependency binding: the original
// Framework owner supplies its loopback client, never a fake Ready or sender.
use super::*;
use crate::channel_runtime::{AppChannelMessageHandler, ChannelSessionCoordinator, input_pump};
use crate::conversation_input::{ConversationInputIdentity, ConversationInputProjection};
use echo_agent::channels::{
    ChannelHandle, ChannelManager, ChannelTransportEvidence, ChannelTransportPhase, SessionConfig,
    SessionHandler,
};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

mod sqlite_performance_space {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/sqlite_performance_space.rs"
    ));
}

type LocalChannel = fn(WeixinConfig, SocketAddr) -> echo_agent::error::Result<WeixinChannel>;
const BUSINESS_REPLY: &str = "已恢复🙂";
const LONG_REPLY_PREFIX: &str = "ORIGINAL_LONG_REPLY:";

const REPLY_OBSERVATION_TARGET: &str =
    "echo_agent_app_core::channel_runtime::weixin_reply_observation";

#[derive(Default, Clone)]
struct ReplyReceiptFields {
    values: std::collections::BTreeMap<String, String>,
    overflow: bool,
    explicit_root: bool,
}

impl ReplyReceiptFields {
    fn record(&mut self, field: &tracing::field::Field, value: &str) {
        if self.values.len() >= 8 || value.chars().count() > 256 {
            self.overflow = true;
            return;
        }
        self.values
            .insert(field.name().to_string(), value.to_string());
    }
}

impl tracing::field::Visit for ReplyReceiptFields {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.record(field, &value.to_string());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.record(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        // This target contains only a fixed message, SHA256, ordinal and enum label.
        self.record(field, &format!("{value:?}"));
    }
}

#[derive(Clone, Default)]
struct ReplyReceiptCapture {
    events: Arc<std::sync::Mutex<Vec<ReplyReceiptFields>>>,
    failed: Arc<std::sync::atomic::AtomicBool>,
}

impl ReplyReceiptCapture {
    fn snapshot(&self) -> anyhow::Result<Vec<ReplyReceiptFields>> {
        anyhow::ensure!(
            !self.failed.load(Ordering::SeqCst),
            "reply receipt capture overflowed"
        );
        let events = self
            .events
            .lock()
            .map_err(|_| anyhow::anyhow!("reply capture unavailable"))?;
        anyhow::ensure!(
            events.iter().all(|event| !event.overflow),
            "reply fields exceeded retained bounds"
        );
        Ok(events.clone())
    }

    fn verify(&self, client_ids: &[(&str, u64)]) -> anyhow::Result<()> {
        let events = self.snapshot()?;
        anyhow::ensure!(
            events.len() == client_ids.len(),
            "actual accepted observation count mismatch"
        );
        for (event, (client_id, ordinal)) in events.iter().zip(client_ids) {
            anyhow::ensure!(
                event.explicit_root,
                "receipt observation inherited a caller span"
            );
            let keys: Vec<_> = event.values.keys().map(String::as_str).collect();
            anyhow::ensure!(
                keys == [
                    "local_client_id_sha256",
                    "message",
                    "outcome",
                    "reply_ordinal"
                ],
                "accepted observation leaked an extra field or lost correlation"
            );
            anyhow::ensure!(
                event.values.get("local_client_id_sha256")
                    == Some(&format!(
                        "{:x}",
                        <sha2::Sha256 as sha2::Digest>::digest(client_id.as_bytes())
                    )),
                "accepted observation did not retain the original receipt identity"
            );
            anyhow::ensure!(
                event.values.get("outcome").map(String::as_str) == Some("accepted"),
                "receipt was reclassified"
            );
            anyhow::ensure!(
                event.values.get("message").map(String::as_str)
                    == Some("Weixin original reply received its platform acknowledgement"),
                "accepted observation included non-canonical text"
            );
            anyhow::ensure!(
                event.values.get("reply_ordinal") == Some(&ordinal.to_string()),
                "receipt ordinal changed"
            );
        }
        Ok(())
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ReplyReceiptCapture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != REPLY_OBSERVATION_TARGET {
            return;
        }
        let mut fields = ReplyReceiptFields {
            explicit_root: event.is_root(),
            ..ReplyReceiptFields::default()
        };
        event.record(&mut fields);
        match self.events.lock() {
            Ok(mut events) if events.len() < 8 => events.push(fields),
            _ => self.failed.store(true, Ordering::SeqCst),
        }
    }
}

const PRESSURE_JOINT_STAGES: [&str; 5] = [
    "sqlite_joint.preflight",
    "sqlite_joint.current",
    "sqlite_joint.cas",
    "sqlite_joint.projection",
    "sqlite_joint.ack",
];
const PRESSURE_STAGE_CAPACITY: usize = 65_536;

#[derive(Default)]
struct PressurePersistenceFields {
    stage: Option<&'static str>,
    deadline_ms: Option<u128>,
    elapsed_us: Option<u128>,
    remaining_ms: Option<u128>,
    malformed: bool,
}

impl PressurePersistenceFields {
    fn number(&mut self, field: &tracing::field::Field, value: u128) {
        match field.name() {
            "deadline_ms" => self.deadline_ms = Some(value),
            "elapsed_us" => self.elapsed_us = Some(value),
            "remaining_ms" => self.remaining_ms = Some(value),
            _ => {}
        }
    }
}

impl tracing::field::Visit for PressurePersistenceFields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "stage" {
            self.stage = PRESSURE_JOINT_STAGES
                .iter()
                .copied()
                .find(|stage| *stage == value);
        }
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.number(field, u128::from(value));
    }

    fn record_u128(&mut self, field: &tracing::field::Field, value: u128) {
        self.number(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "stage" => self.record_str(field, format!("{value:?}").trim_matches('"')),
            "deadline_ms" | "elapsed_us" | "remaining_ms" => {
                match format!("{value:?}").parse::<u128>() {
                    Ok(value) => self.number(field, value),
                    Err(_) => self.malformed = true,
                }
            }
            // In particular, never format an arbitrary message/body field.
            _ => {}
        }
    }
}

#[derive(Clone, Serialize)]
struct PressurePersistenceEvent {
    stage: &'static str,
    boundary: &'static str,
    observed_us: String,
    deadline_ms: Option<String>,
    elapsed_us: Option<String>,
    remaining_ms: Option<String>,
}

#[derive(Default)]
struct PressurePersistenceTotals {
    entered: u64,
    left: u64,
    attempt_total_us: u128,
    attempt_max_us: u128,
}

#[derive(Default)]
struct PressurePersistenceState {
    events: std::collections::VecDeque<PressurePersistenceEvent>,
    totals: std::collections::BTreeMap<&'static str, PressurePersistenceTotals>,
    received: u64,
    overwritten: u64,
    malformed: u64,
    recovered_lock: bool,
}

#[derive(Clone)]
struct PressurePersistenceCapture {
    started: std::time::Instant,
    state: Arc<std::sync::Mutex<PressurePersistenceState>>,
}

impl PressurePersistenceCapture {
    fn new(started: std::time::Instant) -> Self {
        Self {
            started,
            state: Arc::default(),
        }
    }

    fn snapshot(&self) -> Value {
        let state = self.state.lock().unwrap_or_else(|error| {
            let mut state = error.into_inner();
            state.recovered_lock = true;
            state
        });
        let totals = state
            .totals
            .iter()
            .map(|(stage, total)| {
                (
                    *stage,
                    json!({"entered":total.entered,"left":total.left,
                    "attempt_total_us":total.attempt_total_us.to_string(),
                    "attempt_max_us":total.attempt_max_us.to_string()}),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let tail = state.events.iter().rev().take(32).rev().collect::<Vec<_>>();
        json!({"target":"echo_agent::state","received":state.received,
            "ring_capacity":PRESSURE_STAGE_CAPACITY,"ring_retained":state.events.len(),
            "overwritten":state.overwritten,"malformed":state.malformed,
            "recovered_lock":state.recovered_lock,"totals":totals,"tail":tail,
            "stage_exit_is_commit_proof":false})
    }

    fn phase(&self, phase: &'static str, counters: Value) {
        eprintln!(
            "PRESSURE_PHASE:{}",
            json!({"phase":phase,"elapsed_us":self.started.elapsed().as_micros().to_string(),
                "counters":counters,"persistence":self.snapshot()})
        );
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for PressurePersistenceCapture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != "echo_agent::state" {
            return;
        }
        let mut fields = PressurePersistenceFields::default();
        event.record(&mut fields);
        let Some(stage) = fields.stage else {
            return;
        };
        let mut state = self.state.lock().unwrap_or_else(|error| {
            let mut state = error.into_inner();
            state.recovered_lock = true;
            state
        });
        state.received = state.received.saturating_add(1);
        state.malformed = state.malformed.saturating_add(u64::from(fields.malformed));
        let total = state.totals.entry(stage).or_default();
        if let Some(elapsed) = fields.elapsed_us {
            total.left = total.left.saturating_add(1);
            total.attempt_total_us = total.attempt_total_us.saturating_add(elapsed);
            total.attempt_max_us = total.attempt_max_us.max(elapsed);
        } else {
            total.entered = total.entered.saturating_add(1);
        }
        if state.events.len() == PRESSURE_STAGE_CAPACITY {
            state.events.pop_front();
            state.overwritten = state.overwritten.saturating_add(1);
        }
        state.events.push_back(PressurePersistenceEvent {
            stage,
            boundary: if fields.elapsed_us.is_some() {
                "left_attempt"
            } else {
                "entered"
            },
            observed_us: self.started.elapsed().as_micros().to_string(),
            deadline_ms: fields.deadline_ms.map(|value| value.to_string()),
            elapsed_us: fields.elapsed_us.map(|value| value.to_string()),
            remaining_ms: fields.remaining_ms.map(|value| value.to_string()),
        });
    }
}

#[test]
fn persistence_stage_capture_keeps_only_joint_numeric_metadata() {
    use tracing_subscriber::layer::SubscriberExt;
    let capture = PressurePersistenceCapture::new(std::time::Instant::now());
    tracing::subscriber::with_default(tracing_subscriber::registry().with(capture.clone()), || {
        tracing::debug!(target:"echo_agent::state",stage="sqlite_joint.preflight",
                deadline_ms=123_u64,"persistence stage entered");
        tracing::debug!(target:"echo_agent::state",stage="sqlite_joint.preflight",
                elapsed_us=u128::MAX,remaining_ms=0_u128,body="private-body-negative-control",
                "persistence stage left");
        tracing::debug!(target:"echo_agent::state",stage="unrelated.private-stage",
                elapsed_us=1_u64,"unrelated event");
        tracing::debug!(target:"unrelated::target",stage="sqlite_joint.preflight",
                elapsed_us=1_u64,"unrelated target");
    });
    let snapshot = capture.snapshot();
    assert_eq!(snapshot["received"], json!(2));
    assert_eq!(snapshot["malformed"], json!(0));
    assert_eq!(snapshot["overwritten"], json!(0));
    assert_eq!(
        snapshot["totals"]["sqlite_joint.preflight"]["entered"],
        json!(1)
    );
    assert_eq!(
        snapshot["totals"]["sqlite_joint.preflight"]["left"],
        json!(1)
    );
    assert_eq!(
        snapshot["totals"]["sqlite_joint.preflight"]["attempt_total_us"],
        json!(u128::MAX.to_string())
    );
    assert_eq!(snapshot["stage_exit_is_commit_proof"], json!(false));
    let encoded = snapshot.to_string();
    assert!(!encoded.contains("private-body-negative-control"));
    assert!(!encoded.contains("unrelated"));
}

// 仅延迟本机provider的HTTP回执；不持有或释放App/Framework执行owner。
struct HeldSend {
    request: tokio::sync::watch::Sender<Option<Value>>,
    release: tokio::sync::Notify,
}

#[derive(Clone, Default)]
struct Observed {
    polls: usize,
    send_requests: usize,
    protocol_errors: usize,
    // Only requests accepted by the provider with ret:0 are recorded here.
    sends: Vec<serde_json::Value>,
    last_cursor: String,
}

impl Observed {
    // 生命周期通知另有真实 HTTP 发送记录；业务结果只按预置正文计数。
    // 配合子进程的 Completed、单 attempt 和分类/回答计数，不能把错误回复当成功。
    fn business_reply_count(&self) -> usize {
        self.sends
            .iter()
            .filter(|request| {
                request
                    .pointer("/msg/item_list/0/text_item/text")
                    .and_then(serde_json::Value::as_str)
                    == Some(BUSINESS_REPLY)
            })
            .count()
    }
}

#[derive(Clone)]
struct Provider {
    account: WeixinAccountConfig,
    // The first boot supplies a real inbound message. Recovery boots supply
    // empty authenticated polls: only original durable discovery may execute.
    input: Option<(String, String)>,
    pages: Option<Arc<Pages>>,
    held_send: Option<Arc<HeldSend>>,
    observed: tokio::sync::watch::Sender<Observed>,
}

struct Pages {
    admitted_pages: std::sync::atomic::AtomicUsize,
    messages: Vec<(String, String)>,
    peer_overrides: std::collections::HashMap<String, String>,
    text_overrides: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

struct LocalProvider {
    address: SocketAddr,
    observed: tokio::sync::watch::Receiver<Observed>,
    stop: CancellationToken,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl LocalProvider {
    async fn start(
        account: WeixinAccountConfig,
        input: Option<(String, String)>,
    ) -> anyhow::Result<Self> {
        Self::start_with_pages(account, input, None).await
    }

    async fn start_with_pages(
        account: WeixinAccountConfig,
        input: Option<(String, String)>,
        pages: Option<Arc<Pages>>,
    ) -> anyhow::Result<Self> {
        Self::start_with_send_gate(account, input, pages, None).await
    }

    async fn start_with_send_gate(
        account: WeixinAccountConfig,
        input: Option<(String, String)>,
        pages: Option<Arc<Pages>>,
        held_send: Option<Arc<HeldSend>>,
    ) -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let (observed, received) = tokio::sync::watch::channel(Observed::default());
        let router = axum::Router::new()
            .route("/ilink/bot/getupdates", axum::routing::post(poll))
            .route("/ilink/bot/sendmessage", axum::routing::post(send))
            .with_state(Provider {
                account,
                input,
                pages,
                held_send,
                observed,
            });
        let stop = CancellationToken::new();
        let closing = stop.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(closing.cancelled_owned())
                .await
        });
        Ok(Self {
            address,
            observed: received,
            stop,
            server,
        })
    }

    async fn close(self) -> anyhow::Result<Observed> {
        self.stop.cancel();
        self.server.await??;
        Ok(self.observed.borrow().clone())
    }
}

async fn poll(
    axum::extract::State(state): axum::extract::State<Provider>,
    headers: axum::http::HeaderMap,
    axum::Json(request): axum::Json<serde_json::Value>,
) -> axum::Json<serde_json::Value> {
    state
        .observed
        .send_modify(|seen| seen.polls = seen.polls.saturating_add(1));
    if !authenticated(&headers, &state.account)
        || request
            .get("get_updates_buf")
            .and_then(serde_json::Value::as_str)
            .is_none()
        || !protocol_base(&request)
    {
        state
            .observed
            .send_modify(|seen| seen.protocol_errors = seen.protocol_errors.saturating_add(1));
        return axum::Json(serde_json::json!({"ret": 403}));
    }
    let cursor = request
        .get("get_updates_buf")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    state
        .observed
        .send_modify(|seen| seen.last_cursor = cursor.to_string());
    let mut next_cursor = "original-persisted-page".to_string();
    let selected = if let Some(pages) = state.pages.as_ref() {
        let index = if cursor.is_empty() {
            Some(0)
        } else {
            cursor
                .strip_prefix("fixture-page-")
                .and_then(|value| value.parse::<usize>().ok())
        };
        let Some(index) = index else {
            state
                .observed
                .send_modify(|seen| seen.protocol_errors = seen.protocol_errors.saturating_add(1));
            return axum::Json(serde_json::json!({"ret": 403}));
        };
        next_cursor = cursor.to_string();
        if index < pages.admitted_pages.load(Ordering::SeqCst)
            && let Some(message) = pages.messages.get(index)
        {
            next_cursor = format!("fixture-page-{}", index.saturating_add(1));
            Some(message)
        } else {
            None
        }
    } else {
        state.input.as_ref().filter(|_| cursor.is_empty())
    };
    let messages = match selected {
        Some((provider_id, text)) => vec![serde_json::json!({
            "message_id": provider_id, "message_type": 1,
            "from_user_id": state.pages.as_ref().and_then(|pages|pages.peer_overrides.get(provider_id)).unwrap_or(&state.account.user_id),
            "item_list": [{"type": 1, "text_item": {"text": state.pages.as_ref().and_then(|pages|pages.text_overrides.lock().ok().and_then(|texts|texts.get(provider_id).cloned())).unwrap_or_else(||text.clone())}}],
        })],
        _ => Vec::new(),
    };
    // Bound repeated empty fixture polls without modifying the real adapter.
    tokio::time::sleep(Duration::from_millis(10)).await;
    axum::Json(serde_json::json!({"ret": 0, "msgs": messages, "get_updates_buf": next_cursor}))
}

async fn send(
    axum::extract::State(state): axum::extract::State<Provider>,
    headers: axum::http::HeaderMap,
    axum::Json(request): axum::Json<serde_json::Value>,
) -> axum::Json<serde_json::Value> {
    state
        .observed
        .send_modify(|seen| seen.send_requests = seen.send_requests.saturating_add(1));
    let valid_body = protocol_base(&request)
        && request
            .pointer("/msg/from_user_id")
            .and_then(serde_json::Value::as_str)
            == Some("")
        && request
            .pointer("/msg/to_user_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|peer| {
                peer == state.account.user_id
                    || state.pages.as_ref().is_some_and(|pages| {
                        pages.peer_overrides.values().any(|allowed| allowed == peer)
                    })
            })
        && request
            .pointer("/msg/client_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| !id.is_empty())
        && request
            .pointer("/msg/message_type")
            .and_then(serde_json::Value::as_u64)
            == Some(2)
        && request
            .pointer("/msg/message_state")
            .and_then(serde_json::Value::as_u64)
            == Some(2)
        && request.pointer("/msg/context_token").is_none()
        && request
            .pointer("/msg/item_list")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| {
                items.len() == 1
                    && items.first().is_some_and(|item| {
                        item.get("type").and_then(serde_json::Value::as_u64) == Some(1)
                            && item
                                .pointer("/text_item/text")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|text| !text.is_empty())
                    })
            });
    if !authenticated(&headers, &state.account) || !valid_body {
        state
            .observed
            .send_modify(|seen| seen.protocol_errors = seen.protocol_errors.saturating_add(1));
        return axum::Json(serde_json::json!({"ret": 403}));
    }
    if let Some(gate) = state.held_send.as_ref()
        && request
            .pointer("/msg/item_list/0/text_item/text")
            .and_then(Value::as_str)
            .is_some_and(|text| text.starts_with(LONG_REPLY_PREFIX))
    {
        let first = gate.request.send_if_modified(|captured| {
            if captured.is_none() {
                *captured = Some(request.clone());
                true
            } else {
                false
            }
        });
        if first {
            // send_requests仅证明收到；回执开放前不能放进Accepted观察。
            gate.release.notified().await;
        }
    }
    state.observed.send_modify(|seen| {
        if seen.sends.len() < 16 {
            seen.sends.push(request);
        }
    });
    // This response is parsed by the original Framework sender. The App must
    // finish that real HTTP future; putting a message in a queue is insufficient.
    axum::Json(serde_json::json!({"ret": 0}))
}

fn authenticated(headers: &axum::http::HeaderMap, account: &WeixinAccountConfig) -> bool {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == format!("Bearer {}", account.bot_token))
}

fn protocol_base(request: &serde_json::Value) -> bool {
    request
        .pointer("/base_info/channel_version")
        .and_then(serde_json::Value::as_str)
        == Some("2.4.10")
        && request
            .pointer("/base_info/bot_agent")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|agent| !agent.is_empty())
}

fn application_database(root: &Path) -> anyhow::Result<echo_agent::sqlite::SqliteDatabase> {
    crate::state::sqlite::open_global_database_in(root.join("product-data"))
}

// 与旧冷重开用例共用应用原 owner；只替换模型依赖和临时产品数据根。
pub(in crate::channel_runtime::management) async fn application(
    root: &Path,
    llm: Arc<dyn echo_agent::llm::LlmClient>,
) -> anyhow::Result<(crate::runtime::ApplicationLifecycleOwner, Arc<AppState>)> {
    let database = application_database(root)?;
    // The global Host's artifact scope is beside its actual SQLite database.
    // TaskRuntime materializes required original input in this same state root;
    // primary/pool file tools must read it through their normal artifact API.
    let artifacts = database
        .path()
        .parent()
        .ok_or_else(|| anyhow::anyhow!("original application database has no state root"))?
        .join("artifacts");
    std::fs::create_dir_all(&artifacts)?;
    let conversation_store = crate::state::sqlite::conversation_store(database.clone())?;
    let runtime_state = crate::state::sqlite::runtime_state_store(database.clone())?;
    let primary = echo_agent::agent::AgentHandle::new(
        echo_agent::agent::ReactAgentBuilder::new()
            .model("local-a2-consumer")
            .conversation_store(conversation_store.clone())
            .state_store(runtime_state.clone())
            .enable_tools()
            .enable_human_in_loop()
            .tool_output_artifacts(echo_agent::tools::artifact::ToolOutputArtifactConfig::new(
                artifacts,
                "conversation_or_30d",
            ))
            .llm_client(llm.clone())
            .build()?,
    );
    // 与new_for_test已经声明的模型配置相同；真实渠道保存不能把
    // 夹具 pool 的模型覆盖为空，正常渠道使用受控模型 transport。
    let mut app_config = crate::config::EkoConfig::default();
    app_config.model.default_model_id = Some("test:test-model".to_string());
    app_config.model_providers.insert(
        "test".to_string(),
        crate::config::ModelProviderConfig {
            base_url: Some("http://127.0.0.1:11434/v1/chat/completions".to_string()),
            ..Default::default()
        },
    );
    app_config
        .configured_models
        .push(crate::config::ConfiguredModel {
            id: "test:test-model".to_string(),
            provider: "test".to_string(),
            model: "test-model".to_string(),
            ..Default::default()
        });
    let mut state = AppState::from_shared(
        primary.clone(),
        None,
        Arc::new(crate::hitl::HitlDispatcher::new()),
        Some(conversation_store.clone()),
        Some(runtime_state),
        app_config,
        Arc::new(crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            root.join("mcp.json"),
            Default::default(),
        )),
        crate::product_data_io::ProductDataIoService::new(),
    )?;
    // 真实启动流程会先绑定应用所有者，再准入即时创建的 TaskRun driver。
    // 冷启动子进程也保留同一所有权，并使用本场景自己的持久化任务根。
    let task_runtime = Arc::new(
        crate::tasks::task_runtime::TaskRuntimeStore::open_for_workspace_sqlite(
            database.clone(),
            "global",
        )?,
    );
    state.tasks.runtime = Some(task_runtime.clone());
    state.storage.chat_events = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
        database.clone(),
    )?);
    state.storage.tool_executions =
        Arc::new(crate::tool_execution::ToolExecutionRepository::from_database(database)?);
    state.workspace.registry = Arc::new(
        crate::workspace::registry::WorkspaceRegistry::with_base_dir(
            root.join("workspace-registry"),
        )?,
    );
    state.workspace.global_execution_root = root.join("product-data");
    std::fs::create_dir_all(&state.workspace.global_execution_root)?;
    // The process seed contributes the original command/product owners; each
    // workspace fork still receives its own captured SQLite and project target.
    let command_cells = crate::tasks::task_runtime::command_cells::CommandCellRuntimeService::new(
        Arc::new(echo_agent::sandbox::SandboxManager::local_sandbox()),
        state.storage.chat_events.clone(),
        state.session.product_data_io.clone(),
    )
    .map_err(anyhow::Error::msg)?;
    state = state.with_command_cell_runtime(command_cells.clone())?;
    let pool = Arc::new(
        crate::agent_pool::AgentPool::new_for_test(primary.clone(), None, None, 4, false)
            .await
            .with_workspace_fork_services_for_test(
                command_cells.clone(),
                state.session.product_data_io.clone(),
            )?,
    );
    pool.set_llm_client_override_for_test(llm.clone()).await;
    pool.apply_conversation_store(conversation_store).await;
    pool.update_mcp_config_snapshot(state.plugins.mcp_config.snapshot().await)
        .await;
    state.set_pool(pool.clone());
    let state = Arc::new(state.with_config_path(root.join("eko.yaml")));
    let mut lifecycle = crate::runtime::ApplicationLifecycleOwner::new(CancellationToken::new());
    lifecycle.bind_app_state(state.clone());
    lifecycle.bind_primary_agent(primary);
    lifecycle.bind_pool(pool);
    lifecycle.bind_task_runtime(task_runtime);
    lifecycle.bind_command_cell_runtime(command_cells);
    lifecycle.bind_product_data_io(state.session.product_data_io.clone());
    Ok((lifecycle, state))
}

struct Boot {
    lifecycle: crate::runtime::ApplicationLifecycleOwner,
    state: Arc<AppState>,
    coordinator: Arc<ChannelSessionCoordinator>,
    handle: ChannelHandle,
    handler: Arc<dyn MessageHandler>,
    llm: Arc<echo_agent::testing::MockLlmClient>,
    held: Arc<std::sync::Mutex<Vec<input_pump::ChannelInputPumpOwner<ConversationInputIdentity>>>>,
}

impl Boot {
    async fn start(
        root: &Path,
        account: &WeixinAccountConfig,
        address: SocketAddr,
        hold_before_claim: bool,
        local_channel: LocalChannel,
    ) -> anyhow::Result<Self> {
        // 保留 IntentRouter 与业务回答的独立计数，以及仅发送一次的断言。
        let llm = Arc::new(echo_agent::testing::MockLlmClient::new().with_responses([
            r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#,
            BUSINESS_REPLY,
        ]));
        let (lifecycle, state) = application(root, llm.clone()).await?;
        let runtime = state.workspace_access().current_control_runtime().await?;
        let store = weixin_protocol_store(application_database(root)?, &account.account_id)
            .map_err(anyhow::Error::msg)?;
        let plugin = local_channel(
            WeixinConfig {
                credentials: credentials(account),
                store,
            },
            address,
        )?;
        let delivery = plugin
            .delivery_handle()
            .ok_or_else(|| anyhow::anyhow!("original sender unavailable"))?;
        let coordinator = Arc::new(ChannelSessionCoordinator::new());
        let held = Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory_state = state.clone();
        let factory_owner = coordinator.clone();
        let end_owner = coordinator.clone();
        let factory_held = held.clone();
        let binding = account.clone();
        let recovery_runtime = runtime.clone();
        let sessions = SessionHandler::new(
            SessionConfig::default().with_reset_commands(Vec::new()),
            move |instance: &echo_agent::channels::ChannelSessionInstance| {
                let mut handler = AppChannelMessageHandler::new(
                    factory_state.clone(),
                    Arc::new(crate::webhook::WebhookEmitter::new()),
                    factory_state.session.foreground_turns.clone(),
                    instance.clone(),
                    factory_owner.clone(),
                )
                .with_bound_control_runtime(runtime.clone())
                .with_weixin_delivery(delivery.clone())
                .with_weixin_credential_identity(&binding.account_id, &binding.generation);
                if hold_before_claim {
                    // Hold the ORIGINAL pump election, as the existing 40-input
                    // fixture does. Admission still uses real poll/context/submit.
                    match handler.input_pump.kick() {
                        Ok(input_pump::ChannelInputPumpKick::Started(owner)) => {
                            factory_held
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .push(owner);
                        }
                        Ok(input_pump::ChannelInputPumpKick::Notified) => {
                            handler.initialization_error =
                                Some("test did not acquire the original pump election".into());
                        }
                        Err(error) => {
                            handler.initialization_error = Some(error.to_string());
                        }
                    }
                }
                Box::new(handler) as Box<dyn MessageHandler>
            },
        )
        .with_durable_ingress()
        .with_on_session_end(move |info| end_owner.record_session_end(info));
        let handler: Arc<dyn MessageHandler> = Arc::new(
            ScannerHandler::new(Arc::new(sessions), account.clone())
                .with_coordinator(coordinator.clone()),
        );
        let mut manager = ChannelManager::new();
        manager.register(Box::new(plugin))?;
        let handle = manager
            .get_owned("weixin")
            .ok_or_else(|| anyhow::anyhow!("original registered channel missing"))?;
        handle.start(handler.clone()).await?;
        // 冷恢复仍竞跑两个原初始化任务；共享同一 SessionHandler、SQL 当前状态和 pump election。
        for _ in 0..if hold_before_claim { 1 } else { 2 } {
            coordinator
                .start_channel_recovery_initialization(
                    state.clone(),
                    recovery_runtime.clone(),
                    handler.clone(),
                    handle.clone(),
                    account.account_id.clone(),
                    account.generation.clone(),
                )
                .map_err(anyhow::Error::msg)?;
        }
        let observation = handle.transport_status().await;
        let mut status = observation
            .receiver
            .ok_or_else(|| anyhow::anyhow!("original Ready watch unavailable"))?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let ready = {
                    let value = status.borrow_and_update();
                    value.phase == ChannelTransportPhase::Ready
                        && value.evidence == Some(ChannelTransportEvidence::WeixinAuthenticatedPoll)
                };
                if ready {
                    return Ok::<_, anyhow::Error>(());
                }
                status.changed().await?;
            }
        })
        .await??;
        Ok(Self {
            lifecycle,
            state,
            coordinator,
            handle,
            handler,
            llm,
            held,
        })
    }

    async fn wait_persisted(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<ConversationInputProjection> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (inputs, _) = self
                    .state
                    .storage
                    .chat_events
                    .channel_input_bindings()
                    .await?;
                if let Some(input) = inputs.into_iter().find(|input| {
                    input
                        .payload
                        .channel_binding
                        .as_ref()
                        .is_some_and(|binding| binding.provider_message_id == provider_id)
                }) {
                    return Ok::<_, anyhow::Error>(input);
                }
                tokio::task::yield_now().await;
            }
        })
        .await?
    }

    async fn close(self) -> anyhow::Result<Vec<String>> {
        self.coordinator
            .begin_input_pump_shutdown()
            .map_err(anyhow::Error::msg)?;
        self.held
            .lock()
            .map_err(|_| anyhow::anyhow!("original held pump unavailable"))?
            .clear();
        self.handle.stop().await?;
        let receipt = self
            .coordinator
            .observe_input_pump_settlement()
            .await
            .map_err(anyhow::Error::msg)?;
        self.state.session.foreground_turns.shutdown().await?;
        let stopped = self.handle.management_snapshot().await;
        anyhow::ensure!(
            stopped.shutdown_settled && stopped.active_invocations == 0,
            "original physical channel owner not settled"
        );
        drop(self.handler);
        let lifecycle = self
            .lifecycle
            .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
            .await
            .wait_final()
            .await;
        anyhow::ensure!(
            lifecycle.is_clean(),
            "原应用所有者未完整结算：{lifecycle:?}"
        );
        Ok(receipt.failures)
    }
}

/// 原分段尾部故障的 SQL 等价：子进程退出时保留一个真实未提交事务，
/// 重开必须只看到原已提交输入和 attempt，不从测试事件重放恢复。
fn leave_uncommitted_sql_write(root: &Path) -> anyhow::Result<()> {
    let database = application_database(root)?;
    let connection = echo_agent::sqlite::rusqlite::Connection::open(database.path())?;
    connection.execute_batch("PRAGMA foreign_keys=ON; BEGIN IMMEDIATE;")?;
    let uncommitted = echo_agent::sqlite::put_json(
        &connection,
        echo_agent::sqlite::CODEC_JSON,
        &serde_json::json!({"uncommitted_invalid_current_input":true}),
    )?;
    let changed=connection.execute("UPDATE echo_product_chat_control SET payload_content_id=?1 WHERE control_kind='queued_input'",[uncommitted])?;
    anyhow::ensure!(
        changed > 0,
        "uncommitted SQL fixture did not touch the original input row"
    );
    // 故意不析构：进程下一步真实exit，SQLite据未提交事务恢复。
    std::mem::forget(connection);
    Ok(())
}

type CurrentInputFingerprint = (String, String, String, Vec<u8>, String);

fn current_input_fingerprint(root: &Path) -> anyhow::Result<Vec<CurrentInputFingerprint>> {
    let database = application_database(root)?;
    database.read_blocking(None,|connection|{
        let mut statement=connection.prepare("SELECT workspace_id,conversation_id,control_id,revision,payload_content_id FROM echo_product_chat_control WHERE control_kind='queued_input' ORDER BY workspace_id,conversation_id,control_id").map_err(|e|ReactError::Other(e.to_string()))?;
        let rows=statement.query_map([],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?))).map_err(|e|ReactError::Other(e.to_string()))?;
        rows.collect::<std::result::Result<Vec<_>,_>>().map_err(|e|ReactError::Other(e.to_string()))
    }).map_err(anyhow::Error::new)
}

fn corrupt_input_authority(
    root: &Path,
    identity: &ConversationInputIdentity,
) -> anyhow::Result<String> {
    let database = application_database(root)?;
    database.transaction_blocking(None,|transaction|{
        let invalid=serde_json::json!({"invalid_current_input":true});
        let content=echo_agent::sqlite::put_json(transaction,echo_agent::sqlite::CODEC_JSON,&invalid)?;
        let changed=transaction.execute("UPDATE echo_product_chat_control SET payload_content_id=?1 WHERE workspace_id=?2 AND conversation_id=?3 AND control_id=?4 AND control_kind='queued_input'",echo_agent::sqlite::rusqlite::params![content,identity.address.workspace_id,identity.address.conversation_id,identity.input_id]).map_err(|e|ReactError::Other(e.to_string()))?;
        if changed!=1{return Err(ReactError::Other("independent original bad SQL input row missing".into()));}
        Ok(content)
    }).map_err(anyhow::Error::new)
}

fn input_authority_reference(
    root: &Path,
    identity: &ConversationInputIdentity,
) -> anyhow::Result<String> {
    application_database(root)?.read_blocking(None,|connection|connection.query_row("SELECT payload_content_id FROM echo_product_chat_control WHERE workspace_id=?1 AND conversation_id=?2 AND control_id=?3 AND control_kind='queued_input'",echo_agent::sqlite::rusqlite::params![identity.address.workspace_id,identity.address.conversation_id,identity.input_id],|row|row.get(0)).map_err(|e|ReactError::Other(e.to_string()))).map_err(anyhow::Error::new)
}

fn account(name: &str) -> WeixinAccountConfig {
    WeixinAccountConfig {
        account_id: format!("account-{name}"),
        bot_token: format!("local-fixture-only-{name}"),
        base_url: "https://example.invalid".into(),
        user_id: format!("scanner-{name}"),
        generation: format!("persisted-generation-{name}"),
    }
}

// Child stdout is a test observation, never a product proof file or journal.
// The parent retains exact child bytes in its normal test output as base64.
fn emit(value: serde_json::Value) -> anyhow::Result<()> {
    use std::io::Write;
    println!("\nA2_CONSUMER_RECEIPT:{}", serde_json::to_string(&value)?);
    std::io::stdout().flush()?;
    Ok(())
}

// Failure-only evidence from the original model, provider and durable event
// owner. It neither supplies a reply nor changes the original test outcome.
async fn original_pipeline_failure_diagnostic(
    state: &AppState,
    llm: &echo_agent::testing::MockLlmClient,
    provider: &LocalProvider,
) -> anyhow::Result<Value> {
    let (inputs, complete) = state.storage.chat_events.channel_input_bindings().await?;
    let mut observations = Vec::new();
    for input in inputs.iter().take(4) {
        let Some(root) = input.receipt.turn_id.as_deref() else {
            continue;
        };
        let replay = state.storage.chat_events.replay(
            &input.receipt.identity.address.workspace_id,
            Some(&input.receipt.identity.address.conversation_id),
            root,
            0,
        )?;
        let errors:Vec<_>=replay.events.iter().filter(|event|event.root_turn_id==root).filter_map(|event| {
            let crate::chat_driver::ChatDriverEvent::Agent(agent)=&event.payload else{return None;};
            let echo_agent::agent::AgentEvent::Error{failure,..}=&agent.payload else{return None;};
            Some(serde_json::json!({"code":failure.code,"message":failure.message.chars().take(512).collect::<String>()}))
        }).take(4).collect();
        observations.push(serde_json::json!({"receipt":input.receipt,"original_errors":errors,"replay_truncated":replay.truncated}));
    }
    let artifact_root = state
        .connection
        .primary_agent()
        .read(|agent| agent.tool_output_artifacts().map(|config| config.root_dir))
        .await;
    let actual = provider.observed.borrow();
    Ok(
        serde_json::json!({"model_calls":llm.call_count(),"tool_counts":llm.all_tool_counts(),
        "inventory_complete":complete,"inputs":observations,"primary_artifact_root":artifact_root,
        "inner_provider":{"polls":actual.polls,"send_requests":actual.send_requests,"accepted":actual.sends.len(),
            "business_replies":actual.business_reply_count(),"protocol_errors":actual.protocol_errors}}),
    )
}

async fn child_entry(local_channel: LocalChannel) -> anyhow::Result<()> {
    let root = PathBuf::from(std::env::var("EKO_WEIXIN_A2_ROOT")?);
    let phase = std::env::var("EKO_WEIXIN_A2_PHASE")?;
    selected_child_scenario(root, phase, local_channel).await
}

// Construct the selected original scenario before polling it. Keeping this
// synchronous boundary out of line prevents mutually exclusive fixture states
// and their construction temporaries from inflating the dispatcher's poll stack.
#[inline(never)]
fn selected_child_scenario(
    root: PathBuf,
    phase: String,
    local_channel: LocalChannel,
) -> futures::future::LocalBoxFuture<'static, anyhow::Result<()>> {
    match phase.as_str() {
        "managed-reconnect" => Box::pin(managed_reconnect_case()),
        "managed-long-stop" => Box::pin(managed_long_stop_case()),
        "queued-peer-shutdown" => Box::pin(queued_peer_no_effect_case(false)),
        "queued-peer-stop" => Box::pin(queued_peer_no_effect_case(true)),
        "real-hitl-im" => Box::pin(real_hitl_priority_case(false)),
        "real-hitl-gui" => Box::pin(real_hitl_priority_case(true)),
        "public-delivery-pressure" => Box::pin(public_delivery_pressure_case()),
        "functional-5000-produce" => Box::pin(five_thousand_correctness_case(root, true)),
        "functional-5000-reopen" => Box::pin(five_thousand_correctness_case(root, false)),
        _ => Box::pin(common_child_scenario(root, phase, local_channel)),
    }
}

async fn common_child_scenario(
    root: PathBuf,
    phase: String,
    local_channel: LocalChannel,
) -> anyhow::Result<()> {
    if phase == "repair-and-crash" {
        let log = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
            application_database(&root)?,
        )?);
        let (inputs, complete) = log.channel_input_bindings().await?;
        anyhow::ensure!(
            complete && inputs.len() == 1,
            "repair boot did not retain the complete original input"
        );
        let input = inputs
            .first()
            .ok_or_else(|| anyhow::anyhow!("original input missing"))?;
        log.prove_unclaimed_channel_input(input.receipt.identity.clone())
            .await?;
        leave_uncommitted_sql_write(&root)?;
        emit(serde_json::json!({"phase":phase,"model_calls":0,"uncommitted_sql_write":true}))?;
        // 在原状态读取和第二次真实退出之间不新增恢复事件或 runtime；
        // 未提交 SQL 修改由 SQLite 在新进程重开时回滚。
        std::process::exit(0);
    }
    let name = std::env::var("EKO_WEIXIN_A2_ACCOUNT")?;
    let config = account(&name);
    let address: SocketAddr = std::env::var("EKO_WEIXIN_A2_PROVIDER")?.parse()?;
    let preparing = matches!(phase.as_str(), "persist-and-crash" | "claim-and-crash");
    let boot = Boot::start(&root, &config, address, preparing, local_channel).await?;
    let provider_id = format!("provider-{name}");
    if preparing {
        let input = boot.wait_persisted(&provider_id).await?;
        anyhow::ensure!(
            boot.llm.call_count() == 0,
            "model ran before the held original claim"
        );
        let identity = input.receipt.identity.clone();
        if phase == "claim-and-crash" {
            let claimed = boot
                .state
                .storage
                .chat_events
                .start_selected_conversation_input_checked(
                    identity.clone(),
                    input.receipt.queue_revision,
                    "confirmed-original-attempt".into(),
                    true,
                    None,
                )
                .await?;
            anyhow::ensure!(
                claimed.receipt.attempt == Some(1),
                "original SyncData claim did not confirm"
            );
        } else {
            boot.state
                .storage
                .chat_events
                .prove_unclaimed_channel_input(identity.clone())
                .await?;
        }
        if phase == "claim-and-crash" {
            leave_uncommitted_sql_write(&root)?;
        }
        emit(serde_json::json!({"phase":phase,"identity":identity,"model_calls":0}))?;
        // Intentional process termination before destructors: this covers lost
        // RAM route/old fence, not merely dropping a local candidate variable.
        std::process::exit(0);
    }
    let expected: usize = std::env::var("EKO_WEIXIN_A2_EXPECT_CALLS")?.parse()?;
    let pending = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let busy = boot
                .coordinator
                .has_pending_service_work()
                .map_err(anyhow::Error::msg)?;
            if !busy {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    if pending.is_err()
        && let Ok((inputs, complete)) = boot
            .state
            .storage
            .chat_events
            .channel_input_bindings()
            .await
    {
        let runs = boot.state.tasks.runtime.as_ref().map(|store| {
                inputs.iter().filter_map(|input| input.receipt.turn_id.as_deref()).map(|turn_id| {
                    let run_id = crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(turn_id);
                    serde_json::json!({
                        "run_id": run_id,
                        "status": store.get_run(&run_id).map(|run| run.map(|run| run.status.as_str().to_string())).map_err(|error| error.to_string()),
                        "driver_active": store.is_run_active(&run_id),
                        "continuation": crate::tasks::task_runtime::continuation::runtime_state_for_test(store, &run_id),
                    })
                }).collect::<Vec<_>>()
            });
        eprintln!(
            "A2_PENDING_DIAGNOSTIC:{}",
            serde_json::json!({
                "inventory_complete": complete,
                "inputs": inputs.iter().map(|input| &input.receipt).collect::<Vec<_>>(),
                "runs": runs,
                "model_calls": boot.llm.call_count(),
            })
        );
    }
    pending??;
    let calls = boot.llm.call_count();
    let requests = boot.llm.all_calls();
    let tool_counts = boot.llm.all_tool_counts();
    let formats = boot.llm.all_response_formats();
    anyhow::ensure!(
        requests.len() == calls && tool_counts.len() == calls && formats.len() == calls,
        "模型请求及工具计数记录不完整"
    );
    let mut routing_calls = 0_usize;
    let mut answer_calls = 0_usize;
    let mut critique_calls = 0_usize;
    let mut unknown_calls = 0_usize;
    let mut request_classes = Vec::new();
    for ((messages, tools), format) in requests.iter().zip(&tool_counts).zip(&formats) {
        let routing = *tools == 0
            && format.is_none()
            && messages.len() == 1
            && messages.first().is_some_and(|message| {
                message.role == echo_agent::llm::types::Role::User
                    && message.text_content().is_some_and(|text| {
                        text.starts_with("You are an intent classifier for an AI agent system.")
                    })
            });
        let answer = *tools > 0
            && format.is_none()
            && messages.iter().any(|message| {
                message.role == echo_agent::llm::types::Role::User
                    && message.text_content().as_deref() == Some("original durable input")
            });
        let critique = *tools == 0
            && matches!(format,
            Some(echo_agent::llm::ResponseFormat::JsonSchema { json_schema }) if json_schema.name == "critique_output");
        let class = match (routing, answer, critique) {
            (true, false, false) => {
                routing_calls = routing_calls.saturating_add(1);
                "routing"
            }
            (false, true, false) => {
                answer_calls = answer_calls.saturating_add(1);
                "answer"
            }
            (false, false, true) => {
                critique_calls = critique_calls.saturating_add(1);
                "critique"
            }
            _ => {
                unknown_calls = unknown_calls.saturating_add(1);
                "unknown"
            }
        };
        request_classes.push(class);
    }
    let exact_pipeline = routing_calls == expected
        && answer_calls == expected
        && critique_calls == 0
        && unknown_calls == 0
        && calls == expected.saturating_mul(2);
    let (inputs, complete) = boot
        .state
        .storage
        .chat_events
        .channel_input_bindings()
        .await?;
    if !exact_pipeline {
        // 仅记录本 fixture 的身份、类型化结果和少量调用特征；不采集系统提示词、
        // provider 凭据或 context token，以区分路由、压缩与实际回答调用。
        eprintln!(
            "A2_RECOVERY_DIAGNOSTIC:{}",
            serde_json::to_string(&serde_json::json!({
                "phase": phase,
                "model_calls": calls,
                "routing_calls": routing_calls,
                "answer_calls": answer_calls,
                "critique_calls": critique_calls,
                "unknown_calls": unknown_calls,
                "request_classes": request_classes,
                "inventory_complete": complete,
                "inputs": inputs.iter().map(|input| &input.receipt).collect::<Vec<_>>(),
                "request_tool_counts": boot.llm.all_tool_counts(),
                "request_formats": boot.llm.all_response_formats(),
                "request_messages": boot.llm.all_calls().iter().map(|messages| serde_json::json!({
                    "roles": messages.iter().map(|message| message.role.as_str()).collect::<Vec<_>>(),
                    "last_user_preview": messages.iter().rev()
                        .find(|message| message.role == echo_agent::llm::types::Role::User)
                        .and_then(|message| message.content.as_text())
                        .map(|text| text.chars().take(180).collect::<String>()),
                })).collect::<Vec<_>>(),
            }))?,
        );
    }
    anyhow::ensure!(
        exact_pipeline,
        "冷恢复总模型调用 {calls}，分类 {routing_calls}，回答 {answer_calls}，验证 {critique_calls}，未知 {unknown_calls}；分类和回答各应为 {expected}，自动验证与未知请求应为 0"
    );
    let current = inputs
        .iter()
        .find(|input| {
            input
                .payload
                .channel_binding
                .as_ref()
                .is_some_and(|binding| {
                    binding.account_id == config.account_id
                        && binding.provider_message_id == provider_id
                })
        })
        .ok_or_else(|| anyhow::anyhow!("original input disappeared after cold recovery"))?;
    if expected == 1 || phase == "recover-completed" {
        anyhow::ensure!(
            current.receipt.phase == crate::conversation_input::ConversationInputPhase::TurnSettled
                && current.receipt.drained
                && current.receipt.attempt == Some(1)
                && current.receipt.outcome
                    == Some(crate::conversation_input::ConversationInputOutcome::Completed),
            "original completed input was not preserved: {:?}",
            current.receipt
        );
    }
    if phase == "recover-claimed" {
        anyhow::ensure!(
            current.receipt.attempt == Some(1)
                && current.receipt.phase
                    == crate::conversation_input::ConversationInputPhase::RecoveryRequired,
            "original confirmed claim disappeared or was mistaken for completion: {:?}",
            current.receipt
        );
    }
    if expected == 0 {
        for input in &inputs {
            if input
                .payload
                .channel_binding
                .as_ref()
                .is_some_and(|binding| binding.account_id == config.account_id)
            {
                anyhow::ensure!(
                    boot.state
                        .storage
                        .chat_events
                        .prove_unclaimed_channel_input(input.receipt.identity.clone())
                        .await
                        .is_err(),
                    "completed or previously claimed input became never-started after restart"
                );
            }
        }
    }
    let failures = boot.close().await?;
    if phase == "recover-isolated" {
        anyhow::ensure!(
            !complete
                && failures.len() == 2
                && failures.iter().all(|failure| failure
                    == "original channel stream discovery isolated uncertain history"),
            "isolation did not preserve its exact original error or hid extra failures: {failures:?}"
        );
    } else {
        anyhow::ensure!(
            complete && failures.is_empty(),
            "unexpected original task group failure: {failures:?}"
        );
    }
    emit(
        serde_json::json!({"phase":phase,"model_calls":calls,"routing_calls":routing_calls,"answer_calls":answer_calls,"critique_calls":critique_calls,"unknown_calls":unknown_calls,"request_classes":request_classes,"inventory_complete":complete,"original_group_failures":failures}),
    )?;
    Ok(())
}

async fn child(
    root: &Path,
    name: &str,
    phase: &str,
    expected_calls: usize,
    child_test_name: &str,
) -> anyhow::Result<(serde_json::Value, Observed)> {
    use base64::Engine;
    let preparing = matches!(phase, "persist-and-crash" | "claim-and-crash");
    let provider = LocalProvider::start(
        account(name),
        preparing.then(|| {
            (
                format!("provider-{name}"),
                "original durable input".to_string(),
            )
        }),
    )
    .await?;
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args([
            "--exact",
            child_test_name,
            "--nocapture",
            "--test-threads=1",
        ])
        .env("EKO_DATA_DIR", root.join("child-user-data"))
        .env("EKO_WEIXIN_A2_ROOT", root)
        .env("EKO_WEIXIN_A2_PHASE", phase)
        .env("EKO_WEIXIN_A2_ACCOUNT", name)
        .env("EKO_WEIXIN_A2_PROVIDER", provider.address.to_string())
        .env("EKO_WEIXIN_A2_EXPECT_CALLS", expected_calls.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut process = command.spawn()?;
    let pid = process.id();
    let stdout = process
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("original child stdout missing"))?;
    let stderr = process
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("original child stderr missing"))?;
    let read = |stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut bytes = Vec::new();
            stream.take(4 * 1024 * 1024).read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        })
    };
    let stdout_reader = read(Box::new(stdout));
    let stderr_reader = read(Box::new(stderr));
    let (status, timed_out, kill_error) =
        match tokio::time::timeout(Duration::from_secs(20), process.wait()).await {
            Ok(status) => (status, false, None),
            Err(_) => {
                let kill_error = process.start_kill().err().map(|error| error.to_string());
                // A fixture timeout is not proof that the process disappeared.
                // Wait on the same Child and join both original pipe readers.
                (process.wait().await, true, kill_error)
            }
        };
    // Join both readers and the server before propagating any wait/read error.
    let stdout = stdout_reader.await;
    let stderr = stderr_reader.await;
    let observed = provider.close().await;
    let status = status?;
    let stdout = stdout??;
    let stderr = stderr??;
    let observed = observed?;
    println!(
        "A2_CHILD_ORIGINAL:{}",
        serde_json::to_string(&serde_json::json!({
            "pid":pid,"phase":phase,"exit":status.code(),"timed_out":timed_out,"kill_error":kill_error,
            "stdout_base64":base64::engine::general_purpose::STANDARD.encode(&stdout),
            "stderr_base64":base64::engine::general_purpose::STANDARD.encode(&stderr),
        "real_http_polls":observed.polls,"real_http_send_requests":observed.send_requests,
        "real_http_accepted_sends":observed.sends.len(),"protocol_errors":observed.protocol_errors,
        "real_http_business_replies":observed.business_reply_count(),
        "accepted_message_texts":observed.sends.iter().filter_map(|request|
            request.pointer("/msg/item_list").and_then(serde_json::Value::as_array)
        ).flatten().filter_map(|item| item.pointer("/text_item/text").and_then(serde_json::Value::as_str)).collect::<Vec<_>>(),
        }))?
    );
    anyhow::ensure!(
        stdout.len() < 4 * 1024 * 1024 && stderr.len() < 4 * 1024 * 1024,
        "child output reached the retained raw limit"
    );
    anyhow::ensure!(
        !timed_out && status.success(),
        "original child {phase} failed: {}",
        String::from_utf8_lossy(&stderr)
    );
    anyhow::ensure!(
        observed.protocol_errors == 0 && observed.send_requests == observed.sends.len(),
        "provider rejected an authentication/body mismatch or a send was not accepted"
    );
    let text = std::str::from_utf8(&stdout)?;
    let receipt = text
        .lines()
        .find_map(|line| line.strip_prefix("A2_CONSUMER_RECEIPT:"))
        .ok_or_else(|| anyhow::anyhow!("original child did not return its own observation"))?;
    Ok((serde_json::from_str(receipt)?, observed))
}

async fn clean_cold_case(child_test_name: &str) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (_, seed) = child(root.path(), "A", "persist-and-crash", 0, child_test_name).await?;
    anyhow::ensure!(
        seed.polls > 0 && seed.sends.is_empty(),
        "first original host ran an effect"
    );
    let (_, recovered) = child(root.path(), "A", "recover", 1, child_test_name).await?;
    anyhow::ensure!(
        recovered.polls > 0 && recovered.business_reply_count() == 1,
        "real original sender did not reply once"
    );
    anyhow::ensure!(
        recovered
            .sends
            .first()
            .and_then(|request| request.pointer("/msg/to_user_id"))
            .and_then(serde_json::Value::as_str)
            == Some("scanner-A"),
        "recovery changed the original recipient"
    );
    let (_, again) = child(root.path(), "A", "recover-completed", 0, child_test_name).await?;
    anyhow::ensure!(
        again.sends.is_empty(),
        "completed input resent on the next cold process"
    );
    Ok(())
}

async fn repaired_twice_case(child_test_name: &str) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    child(root.path(), "A", "persist-and-crash", 0, child_test_name).await?;
    let confirmed_prefix = current_input_fingerprint(root.path())?;
    anyhow::ensure!(
        confirmed_prefix.len() == 1,
        "unexpected original SQL input layout"
    );
    child(root.path(), "A", "repair-and-crash", 0, child_test_name).await?;
    anyhow::ensure!(
        current_input_fingerprint(root.path())? == confirmed_prefix,
        "rollback changed the original committed input/claim rows"
    );
    let (_, recovered) = child(root.path(), "A", "recover", 1, child_test_name).await?;
    anyhow::ensure!(
        recovered.business_reply_count() == 1,
        "post-repair second crash prevented legitimate recovery"
    );
    let (_, again) = child(root.path(), "A", "recover-completed", 0, child_test_name).await?;
    anyhow::ensure!(
        again.sends.is_empty(),
        "post-repair recovery resent after completion"
    );
    Ok(())
}

async fn claimed_tail_case(child_test_name: &str) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    child(root.path(), "A", "claim-and-crash", 0, child_test_name).await?;
    anyhow::ensure!(
        current_input_fingerprint(root.path())?.len() == 1,
        "unexpected claimed SQL input layout"
    );
    let (_, recovered) = child(root.path(), "A", "recover-claimed", 0, child_test_name).await?;
    anyhow::ensure!(
        recovered.sends.is_empty(),
        "confirmed claim was rerun or resent after a torn suffix"
    );
    Ok(())
}

async fn corrupt_isolation_case(child_test_name: &str) -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    child(root.path(), "A", "persist-and-crash", 0, child_test_name).await?;
    let good_prefix = current_input_fingerprint(root.path())?;
    let (bad_seed, _) = child(root.path(), "B", "persist-and-crash", 0, child_test_name).await?;
    let bad_identity: ConversationInputIdentity = serde_json::from_value(
        bad_seed
            .get("identity")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("original bad input identity missing"))?,
    )?;
    let corrupt = corrupt_input_authority(root.path(), &bad_identity)?;
    anyhow::ensure!(
        current_input_fingerprint(root.path())?.len() == good_prefix.len() + 1,
        "independent original SQL input row missing"
    );
    let (receipt, recovered) =
        child(root.path(), "A", "recover-isolated", 1, child_test_name).await?;
    anyhow::ensure!(
        receipt.get("inventory_complete") == Some(&serde_json::Value::Bool(false)),
        "bad stream became an absence proof"
    );
    anyhow::ensure!(
        recovered.business_reply_count() == 1,
        "independent safe stream failed real recovery"
    );
    anyhow::ensure!(
        recovered
            .sends
            .first()
            .and_then(|request| request.pointer("/msg/to_user_id"))
            .and_then(serde_json::Value::as_str)
            == Some("scanner-A"),
        "bad stream affected original reply ownership"
    );
    anyhow::ensure!(
        input_authority_reference(root.path(), &bad_identity)? == corrupt,
        "corrupt SQL authority was silently rewritten"
    );
    let log = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
        application_database(root.path())?,
    )?);
    let rejected = log
        .prove_unclaimed_channel_input(bad_identity)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("bad stream received a never-started proof"))?;
    println!(
        "A2_ORIGINAL_CORRUPTION_ERROR:{}",
        serde_json::to_string(&rejected.to_string())?
    );
    Ok(())
}

const CHILD_TEST: &str =
    "channel_runtime::management::weixin_auth::a2_consumer_tests::consumer_process_entry";

async fn control_original(
    channels: &ChannelRuntime,
    state: &AppState,
    action: ChannelControlAction,
) -> anyhow::Result<()> {
    let revision = state.config.configuration_snapshot().await.1;
    let epoch = match channels.handle("weixin").map_err(anyhow::Error::msg)? {
        Some(handle) => Some(
            handle
                .management_snapshot()
                .await
                .mutation_epoch
                .to_string(),
        ),
        None => None,
    };
    let applied = channels
        .configured_revisions
        .lock()
        .map_err(|_| anyhow::anyhow!("original applied revision unavailable"))?
        .get("weixin")
        .cloned();
    channels
        .control(ManagedChannel::Weixin, revision, epoch, applied, action)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

async fn original_channel_idle(coordinator: &ChannelSessionCoordinator) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if !coordinator
                .has_pending_service_work()
                .map_err(anyhow::Error::msg)?
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await?
}

async fn input_projection(
    state: &AppState,
    provider_id: &str,
) -> anyhow::Result<ConversationInputProjection> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (scoped, complete) = crate::channel_runtime::channel_input_inventory(
                state,
                &state.workspace_access().global_chat_runtime(),
                false,
            )
            .await
            .map_err(anyhow::Error::msg)?;
            let mut inputs = scoped.into_iter().map(|(_, input)| input);
            anyhow::ensure!(complete, "original journal inventory incomplete");
            if let Some(input) = inputs.find(|input| {
                input
                    .payload
                    .channel_binding
                    .as_ref()
                    .is_some_and(|binding| binding.provider_message_id == provider_id)
            }) {
                return Ok::<_, anyhow::Error>(input);
            }
            tokio::task::yield_now().await;
        }
    })
    .await?
}

async fn prepared_client_ids(
    state: &AppState,
    input: &ConversationInputProjection,
) -> anyhow::Result<std::collections::HashSet<String>> {
    use sha2::Digest;
    let root = input
        .receipt
        .turn_id
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("original input root missing"))?;
    let runtime = state
        .workspace_access().chat_runtime_for_scope(&input.receipt.identity.address.workspace_id)
        .await?;
    let mut reader = runtime.chat_events().channel_reader_after(
        &input.receipt.identity.address.workspace_id,
        Some(&input.receipt.identity.address.conversation_id),
        root,
        0,
    )?;
    let mut ids = std::collections::HashSet::new();
    loop {
        let before = reader.position();
        for envelope in reader.read_batch()? {
            if let crate::chat_driver::ChatDriverEvent::ChannelDelivery(fact) = envelope.payload
                && let crate::channel_delivery::ChannelDeliveryFact::Prepared {
                    delivery_id, ..
                } = fact.as_ref()
            {
                ids.insert(format!(
                    "echo:{}",
                    hex::encode(sha2::Sha256::digest(delivery_id.as_bytes()))
                ));
            }
        }
        if reader.position() == before {
            break;
        }
    }
    Ok(ids)
}

async fn completed_network_input(
    state: &AppState,
    provider: &LocalProvider,
    provider_id: &str,
    expected_sends: usize,
) -> anyhow::Result<ConversationInputProjection> {
    use crate::conversation_input::{ConversationInputOutcome, ConversationInputPhase};
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let input = input_projection(state, provider_id).await?;
            if input.receipt.phase == ConversationInputPhase::TurnSettled
                && input.receipt.outcome == Some(ConversationInputOutcome::Completed)
                && input.receipt.drained
                && provider.observed.borrow().business_reply_count() == expected_sends
            {
                let runtime = state
                    .workspace_access().chat_runtime_for_scope(&input.receipt.identity.address.workspace_id)
                    .await?;
                let tasks = runtime
                    .task_runtime()
                    .ok_or_else(|| anyhow::anyhow!("original scoped task runtime missing"))?;
                let target = input.task_target.as_ref().ok_or_else(|| {
                    anyhow::anyhow!("completed input lacks original TaskRun target")
                })?;
                let run = tasks
                    .get_run(&target.run_id)?
                    .ok_or_else(|| anyhow::anyhow!("original TaskRun missing"))?;
                if run.status == crate::tasks::task_runtime::types::TaskRunStatus::Completed
                    && !tasks.is_run_active(&target.run_id)
                {
                    return Ok::<_, anyhow::Error>(input);
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await?
}

// Only the original observation is split: every phase borrows the same fixture
// owners and returns its original facts. Separate boxed constructors keep one
// phase's native poll temporaries out of every later phase's call stack.
#[derive(Clone, Copy)]
struct ManagedReconnectFixtureView<'a> {
    temporary: &'a tempfile::TempDir,
    account: &'a WeixinAccountConfig,
    pages: &'a Arc<Pages>,
    provider: &'a LocalProvider,
    llm: &'a Arc<echo_agent::testing::MockLlmClient>,
    state: &'a Arc<AppState>,
    channels: &'a Arc<ChannelRuntime>,
}

struct ManagedReconnectOriginalFacts<'a> {
    first: ConversationInputProjection,
    second: ConversationInputProjection,
    coordinator: Arc<ChannelSessionCoordinator>,
    service: crate::conversation_input::ConversationInputService,
    address: crate::conversation_input::ConversationInputAddress,
    saved: crate::conversation_input::ConversationInputReceipt,
    tasks: &'a Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
    run_id: String,
    original_run: Value,
    before: crate::chat_event_log::ChatEventReplay,
}

struct ManagedReconnectWorkspaceFacts {
    independent: ConversationInputProjection,
    // Preserve the original observation handles until the complete observation
    // returns, after the same explicit b_runtime/b_tasks drops in phase two.
    _b_service: crate::conversation_input::ConversationInputService,
    _b_log: Arc<crate::chat_event_log::ChatEventLog>,
    _handle: ChannelHandle,
    _transport_observation:
        tokio::sync::watch::Receiver<echo_agent::channels::ChannelTransportSnapshot>,
}

#[inline(never)]
fn observe_managed_reconnect_original<'fixture, 'poll>(
    fixture: ManagedReconnectFixtureView<'fixture>,
    observation_step: &'poll mut &'static str,
) -> futures::future::LocalBoxFuture<'poll, anyhow::Result<ManagedReconnectOriginalFacts<'fixture>>>
where
    'fixture: 'poll,
{
    Box::pin(async move {
        use crate::conversation_input::{
            ChannelExecutionIntent, ChannelInputBinding, ConversationInputOutcome,
            ConversationInputSource, FrozenChannelContext, stable_scoped_input_id,
        };
        let ManagedReconnectFixtureView {
            state,
            channels,
            provider,
            pages,
            account,
            ..
        } = fixture;
        let revision = state.config.configuration_snapshot().await.1;
        let saved_account = (*account).clone();
        state
            .models().update_channels_config_owned(revision, move |config| {
                config.weixin.enabled = true;
                config.weixin.account = Some(saved_account);
                Ok(())
            })
            .await?;
        *observation_step = "start";
        control_original(channels, state, ChannelControlAction::Start).await?;
        *observation_step = "first-input";
        let first = completed_network_input(state, provider, "managed-first", 1).await?;
        let coordinator = channels
            .coordinators
            .lock()
            .map_err(|_| anyhow::anyhow!("original coordinator registry unavailable"))?
            .get("weixin")
            .and_then(|owners| owners.last())
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("original coordinator missing"))?;
        let original_incarnation = coordinator
            .find_session_wake("weixin", &first.receipt.identity.address.conversation_id)
            .and_then(|(_, wake)| {
                wake.wiring
                    .session_instance
                    .as_ref()
                    .map(echo_agent::channels::ChannelSessionInstance::incarnation_id)
            })
            .ok_or_else(|| anyhow::anyhow!("original incarnation missing"))?;
        *observation_step = "stop-after-first";
        control_original(channels, state, ChannelControlAction::Stop).await?;
        anyhow::ensure!(
            coordinator
                .find_session_wake("weixin", &first.receipt.identity.address.conversation_id)
                .is_none(),
            "Stop did not run the production session-end callback"
        );
        // 同一 manager/coordinator，原 cursor 继续读到首条重复投递和第二条新消息。
        pages.admitted_pages.store(3, Ordering::SeqCst);
        control_original(channels, state, ChannelControlAction::Reconnect).await?;
        *observation_step = "second-input";
        let second = completed_network_input(state, provider, "managed-second", 2).await?;
        let same_coordinator = channels
            .coordinators
            .lock()
            .map_err(|_| anyhow::anyhow!("original coordinator registry unavailable"))?
            .get("weixin")
            .and_then(|owners| owners.last())
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("reconnected coordinator missing"))?;
        anyhow::ensure!(
            Arc::ptr_eq(&coordinator, &same_coordinator),
            "reconnect replaced original coordinator"
        );
        let reopened_incarnation = coordinator
            .find_session_wake("weixin", &second.receipt.identity.address.conversation_id)
            .and_then(|(_, wake)| {
                wake.wiring
                    .session_instance
                    .as_ref()
                    .map(echo_agent::channels::ChannelSessionInstance::incarnation_id)
            })
            .ok_or_else(|| anyhow::anyhow!("reconnected incarnation missing"))?;
        anyhow::ensure!(
            original_incarnation != reopened_incarnation,
            "old incarnation reused after Stop"
        );
        control_original(channels, state, ChannelControlAction::Reconnect).await?;
        original_channel_idle(&coordinator).await?;
        *observation_step = "seed-original-unknown";
        let service = state.storage.conversation_inputs();
        let address = second.receipt.identity.address.clone();
        let source = serde_json::to_string(&(
            "weixin",
            &account.account_id,
            &account.generation,
            &account.user_id,
            "managed-abandoned",
        ))?;
        let saved = service
            .submit_channel(
                address.clone(),
                stable_scoped_input_id(&address, ConversationInputSource::Channel, &source)?,
                "historical unknown input".into(),
                Vec::new(),
                None,
                ChannelInputBinding {
                    version: 1,
                    channel_id: "weixin".into(),
                    account_id: account.account_id.clone(),
                    credential_generation: account.generation.clone(),
                    peer_id: account.user_id.clone(),
                    provider_message_id: "managed-abandoned".into(),
                    workspace_generation: "global".into(),
                    context: FrozenChannelContext::Absent,
                    execution: ChannelExecutionIntent::Chat,
                },
            )
            .await?;
        let claimed = service
            .dispatch_selected(
                saved.identity.clone(),
                saved.queue_revision,
                "historical-managed-turn".into(),
            )
            .await?;
        let attempt = claimed
            .active_attempt
            .ok_or_else(|| anyhow::anyhow!("historical attempt missing"))?;
        let tasks = state
            .tasks
            .runtime
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("original task runtime missing"))?;
        let run_id = crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(
            "historical-managed-turn",
        );
        tasks.create_run(
            &run_id,
            &address.workspace_id,
            &address.conversation_id,
            "historical-managed-turn",
            crate::tasks::task_runtime::types::DomainProfile::General,
            "historical unknown input",
            "",
            crate::tasks::task_runtime::types::AttendedMode::Attended,
        )?;
        tasks.transition_run(
            &run_id,
            crate::tasks::task_runtime::types::TaskRunStatus::Running,
        )?;
        tasks.transition_run(
            &run_id,
            crate::tasks::task_runtime::types::TaskRunStatus::Failed,
        )?;
        service
            .bind_task_target(attempt.clone(), run_id.clone())
            .await?;
        let original_run = serde_json::to_value(tasks.get_run(&run_id)?)?;
        service.mailbox_accepted(attempt.clone()).await?;
        let failed = service
            .turn_settled(attempt.clone(), ConversationInputOutcome::Failed, false)
            .await?;
        // 复用重启路径的identity-only uncertainty，不能把已settled attempt再写成运行中恢复。
        state
            .storage
            .chat_events
            .mark_channel_input_uncertain_checked(
                saved.identity.clone(),
                Some(failed.queue_revision),
                "historical side effect UNKNOWN".into(),
            )
            .await?;
        let before = state.storage.chat_events.replay(
            &address.workspace_id,
            Some(&address.conversation_id),
            &saved.identity.input_id,
            0,
        )?;
        Ok(ManagedReconnectOriginalFacts {
            first,
            second,
            coordinator,
            service,
            address,
            saved,
            tasks,
            run_id,
            original_run,
            before,
        })
    })
}

#[inline(never)]
fn observe_managed_reconnect_workspace<'a>(
    fixture: ManagedReconnectFixtureView<'a>,
    original: &'a ManagedReconnectOriginalFacts<'_>,
    observation_step: &'a mut &'static str,
) -> futures::future::LocalBoxFuture<'a, anyhow::Result<ManagedReconnectWorkspaceFacts>> {
    Box::pin(async move {
        use crate::conversation_input::{
            ChannelExecutionIntent, ChannelInputBinding, ConversationInputOutcome,
            ConversationInputPhase, ConversationInputSource, FrozenChannelContext,
            stable_scoped_input_id,
        };
        let ManagedReconnectFixtureView {
            temporary,
            account,
            pages,
            provider,
            llm,
            state,
            channels,
        } = fixture;
        let ManagedReconnectOriginalFacts {
            coordinator,
            service,
            address,
            saved,
            before,
            ..
        } = original;
        // A保持UNKNOWN；同peer的B由同一原pump按其已保存身份独立推进。
        let workspace_b = state.workspace.registry.create_at(
            "fixture-b",
            crate::workspace::WorkspaceKind::General,
            temporary.path().join("workspace-b"),
        )?;
        let b_runtime = state
            .workspace_access().chat_runtime_for_scope(workspace_b.id.as_str())
            .await?;
        let b_service = b_runtime.conversation_inputs();
        let b_log = b_runtime.chat_events();
        let mut address_b = address.clone();
        address_b.workspace_id = workspace_b.id.to_string();
        let b_source = serde_json::to_string(&(
            "weixin",
            &account.account_id,
            &account.generation,
            &account.user_id,
            "managed-workspace-b",
        ))?;
        let saved_b = b_service
            .submit_channel(
                address_b.clone(),
                stable_scoped_input_id(&address_b, ConversationInputSource::Channel, &b_source)?,
                "original durable input".into(),
                Vec::new(),
                None,
                ChannelInputBinding {
                    version: 1,
                    channel_id: "weixin".into(),
                    account_id: account.account_id.clone(),
                    credential_generation: account.generation.clone(),
                    peer_id: account.user_id.clone(),
                    provider_message_id: "managed-workspace-b".into(),
                    workspace_generation: workspace_b.opaque_product_data_generation(),
                    context: FrozenChannelContext::Absent,
                    execution: ChannelExecutionIntent::Chat,
                },
            )
            .await?;
        // 原poll处理该消息的Absent关联，再以准确已保存binding唤醒原pump，不能手造sender凭据。
        let original_b_before = b_log
            .observed_channel_input(saved_b.identity.clone())
            .await?;
        let b_head_before = b_log
            .replay(
                &address_b.workspace_id,
                Some(&address_b.conversation_id),
                &saved_b.identity.input_id,
                0,
            )?
            .latest_cursor;
        let manifest_b = crate::workspace::layout::WorkspaceLayout::manifest(&workspace_b.root);
        let backup_b = manifest_b.with_extension("duplicate-provider-unavailable");
        std::fs::rename(&manifest_b, &backup_b)?;
        let handle = channels
            .handle("weixin")
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("original transport missing"))?;
        let mut transport_observation = handle
            .transport_status()
            .await
            .receiver
            .ok_or_else(|| anyhow::anyhow!("original transport observation missing"))?;
        pages.admitted_pages.store(4, Ordering::SeqCst);
        let refused = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if transport_observation
                    .borrow_and_update()
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains("message admission failed"))
                {
                    break Ok::<_, anyhow::Error>(());
                }
                transport_observation.changed().await?;
            }
        })
        .await;
        // This is the same real poll/session admission while B's manifest is
        // unavailable. No second global DATA or effect may be manufactured.
        let global_duplicate_id =
            stable_scoped_input_id(address, ConversationInputSource::Channel, &b_source)?;
        let global_duplicate = state
            .workspace_access().global_chat_runtime()
            .chat_events()
            .channel_input_by_id(address, &global_duplicate_id)
            .await?;
        let original_b_after = b_log
            .observed_channel_input(saved_b.identity.clone())
            .await?;
        let b_head_after = b_log
            .replay(
                &address_b.workspace_id,
                Some(&address_b.conversation_id),
                &saved_b.identity.input_id,
                0,
            )?
            .latest_cursor;
        std::fs::rename(&backup_b, &manifest_b)?;
        refused??;
        anyhow::ensure!(
            global_duplicate.is_none()
                && llm.call_count() == 4
                && provider.observed.borrow().business_reply_count() == 2,
            "missing B manifest made duplicate provider DATA execute in global scope"
        );
        anyhow::ensure!(
            serde_json::to_value(original_b_before)? == serde_json::to_value(original_b_after)?
                && b_head_before == b_head_after,
            "unavailable original B admission rewrote original current input or head"
        );
        *observation_step = "workspace-b-input";
        let independent =
            completed_network_input(state, provider, "managed-workspace-b", 3).await?;
        original_channel_idle(coordinator).await?;
        anyhow::ensure!(
            independent.receipt.identity == saved_b.identity,
            "B execution changed its original DATA"
        );
        let b_tasks = b_runtime
            .task_runtime()
            .ok_or_else(|| anyhow::anyhow!("original B task runtime missing"))?;
        let b_target = independent
            .task_target
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("B target missing"))?;
        let b_run = b_tasks
            .get_run(&b_target.run_id)?
            .ok_or_else(|| anyhow::anyhow!("B run missing"))?;
        anyhow::ensure!(
            b_run.workspace_id == workspace_b.id.as_str(),
            "B driver ran in default A workspace"
        );
        let after_b = state.storage.chat_events.replay(
            &address.workspace_id,
            Some(&address.conversation_id),
            &saved.identity.input_id,
            0,
        )?;
        anyhow::ensure!(
            serde_json::to_value(&after_b.events)? == serde_json::to_value(&before.events)?,
            "B progression rewrote A UNKNOWN history"
        );
        let blocked_a = service.list(address).await?;
        anyhow::ensure!(
            blocked_a
                .items
                .iter()
                .any(|input| input.receipt.identity == saved.identity
                    && input.receipt.phase == ConversationInputPhase::RecoveryRequired),
            "B progression cleared A blocker"
        );
        // 同一默认A的真实transport/pump已按B保存的binding执行过B；
        // 其合法历史UNKNOWN也必须按原B身份处置，不以默认A或GUI焦点替换B。
        *observation_step = "historical-workspace-b-abandon";
        let historical_b_provider = "managed-historical-workspace-b";
        let historical_b_source = serde_json::to_string(&(
            "weixin",
            &account.account_id,
            &account.generation,
            &account.user_id,
            historical_b_provider,
        ))?;
        let historical_b = b_service
            .submit_channel(
                address_b.clone(),
                stable_scoped_input_id(
                    &address_b,
                    ConversationInputSource::Channel,
                    &historical_b_source,
                )?,
                "historical B effect UNKNOWN".into(),
                Vec::new(),
                None,
                ChannelInputBinding {
                    version: 1,
                    channel_id: "weixin".into(),
                    account_id: account.account_id.clone(),
                    credential_generation: account.generation.clone(),
                    peer_id: account.user_id.clone(),
                    provider_message_id: historical_b_provider.into(),
                    workspace_generation: workspace_b.opaque_product_data_generation(),
                    context: FrozenChannelContext::Absent,
                    execution: ChannelExecutionIntent::Chat,
                },
            )
            .await?;
        let historical_b_turn = "historical-managed-workspace-b-turn";
        let started_b = b_service
            .dispatch_selected(
                historical_b.identity.clone(),
                historical_b.queue_revision,
                historical_b_turn.into(),
            )
            .await?;
        let b_attempt = started_b
            .active_attempt
            .ok_or_else(|| anyhow::anyhow!("B original attempt missing"))?;
        let historical_b_run =
            crate::tasks::task_runtime::task_tools::formal_run_id_for_turn(historical_b_turn);
        b_tasks.create_run(
            &historical_b_run,
            &address_b.workspace_id,
            &address_b.conversation_id,
            historical_b_turn,
            crate::tasks::task_runtime::types::DomainProfile::General,
            "historical B effect UNKNOWN",
            "",
            crate::tasks::task_runtime::types::AttendedMode::Attended,
        )?;
        b_tasks.transition_run(
            &historical_b_run,
            crate::tasks::task_runtime::types::TaskRunStatus::Running,
        )?;
        b_tasks.transition_run(
            &historical_b_run,
            crate::tasks::task_runtime::types::TaskRunStatus::Failed,
        )?;
        b_service
            .bind_task_target(b_attempt.clone(), historical_b_run.clone())
            .await?;
        b_service.mailbox_accepted(b_attempt.clone()).await?;
        let failed_b = b_service
            .turn_settled(b_attempt, ConversationInputOutcome::Failed, false)
            .await?;
        b_log
            .mark_channel_input_uncertain_checked(
                historical_b.identity.clone(),
                Some(failed_b.queue_revision),
                "B original side effect UNKNOWN".into(),
            )
            .await?;
        let b_original_run = serde_json::to_value(b_tasks.get_run(&historical_b_run)?)?;
        let b_active = state.session.foreground_turns.begin_scoped(
            &address_b.workspace_id,
            crate::foreground_turn::ForegroundTurnSurface::Gui,
            &address_b.conversation_id,
            historical_b_turn,
        )?;
        let b_revision = b_service.list(&address_b).await?.queue_revision;
        let active_b_refused = channels
            .abandon_recovery_input(historical_b.identity.clone(), b_revision)
            .await;
        b_active
            .settle_after_observers(crate::chat_driver::TurnOutcome::Cancelled)
            .await?;
        // 两个无可用原scope的历史输入仍必须保留，不产生claim或取消。
        let mut invalid_scope_results = Vec::new();
        let missing_workspace = state.workspace.registry.create_at(
            "missing-original-workspace",
            crate::workspace::WorkspaceKind::General,
            temporary.path().join("missing-workspace"),
        )?;
        let missing_runtime = state
            .workspace_access().chat_runtime_for_scope(missing_workspace.id.as_str())
            .await?;
        for (original_runtime, generation, provider_id, hide_manifest) in [
            (
                &b_runtime,
                "stale-B-generation".to_string(),
                "managed-stale-workspace-b",
                false,
            ),
            (
                &missing_runtime,
                missing_workspace.opaque_product_data_generation(),
                "managed-missing-workspace",
                true,
            ),
        ] {
            let invalid_service = original_runtime.conversation_inputs();
            let invalid_log = original_runtime.chat_events();
            let invalid_address = crate::conversation_input::ConversationInputAddress {
                workspace_id: original_runtime.execution_scope().workspace_id().into(),
                conversation_id: address.conversation_id.clone(),
            };
            let invalid_source = serde_json::to_string(&(
                "weixin",
                &account.account_id,
                &account.generation,
                &account.user_id,
                provider_id,
            ))?;
            let invalid = invalid_service
                .submit_channel(
                    invalid_address.clone(),
                    stable_scoped_input_id(
                        &invalid_address,
                        ConversationInputSource::Channel,
                        &invalid_source,
                    )?,
                    "historical unavailable workspace".into(),
                    Vec::new(),
                    None,
                    ChannelInputBinding {
                        version: 1,
                        channel_id: "weixin".into(),
                        account_id: account.account_id.clone(),
                        credential_generation: account.generation.clone(),
                        peer_id: account.user_id.clone(),
                        provider_message_id: provider_id.into(),
                        workspace_generation: generation,
                        context: FrozenChannelContext::Absent,
                        execution: ChannelExecutionIntent::Chat,
                    },
                )
                .await?;
            invalid_log
                .mark_channel_input_uncertain_checked(
                    invalid.identity.clone(),
                    Some(invalid.queue_revision),
                    "original workspace unavailable".into(),
                )
                .await?;
            let before_invalid = invalid_service.list(&invalid_address).await?;
            let manifest =
                crate::workspace::layout::WorkspaceLayout::manifest(&missing_workspace.root);
            let backup = manifest.with_extension("temporarily-unavailable");
            if hide_manifest {
                std::fs::rename(&manifest, &backup)?;
            }
            invalid_scope_results.push(
                channels
                    .abandon_recovery_input(invalid.identity.clone(), before_invalid.queue_revision)
                    .await,
            );
            if hide_manifest {
                std::fs::rename(&backup, &manifest)?;
            }
            let after_invalid = invalid_service.list(&invalid_address).await?;
            anyhow::ensure!(
                after_invalid.queue_revision == before_invalid.queue_revision
                    && after_invalid
                        .items
                        .iter()
                        .any(|input| input.receipt.identity == invalid.identity
                            && input.receipt.phase == ConversationInputPhase::RecoveryRequired
                            && input.receipt.attempt.is_none()),
                "invalid original workspace action mutated or claimed the historical input"
            );
        }
        drop(missing_runtime);
        let b_before_cancel = b_log.replay(
            &address_b.workspace_id,
            Some(&address_b.conversation_id),
            &historical_b.identity.input_id,
            0,
        )?;
        let a_before_b_cancel = state.storage.chat_events.replay(
            &address.workspace_id,
            Some(&address.conversation_id),
            &saved.identity.input_id,
            0,
        )?;
        let current_b_revision = b_service.list(&address_b).await?.queue_revision;
        let b_cancelled_value = channels
            .abandon_recovery_input(historical_b.identity.clone(), current_b_revision)
            .await
            .map_err(|error| {
                anyhow::anyhow!("original historical workspace-B abandonment: {error}")
            })?;
        let b_cancelled: crate::conversation_input::ConversationInputReceipt =
            serde_json::from_value(
                b_cancelled_value
                    .get("receipt")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("original B cancel receipt missing"))?,
            )?;
        anyhow::ensure!(
            b_cancelled.identity == historical_b.identity
                && b_cancelled.phase == ConversationInputPhase::Cancelled
                && b_cancelled.attempt == Some(1)
                && !b_cancelled.drained
                && b_cancelled.reason.as_deref() == Some("B original side effect UNKNOWN"),
            "B original identity/outcome was rewritten"
        );
        anyhow::ensure!(
            matches!(active_b_refused, Err(error) if error.contains("active foreground turn")),
            "B active foreground owner was not protected by its own original scope"
        );
        for refused in invalid_scope_results {
            anyhow::ensure!(
                matches!(refused, Err(error) if error.contains("原工作空间代次已变化")),
                "missing/stale original workspace did not retain its exact generation refusal"
            );
        }
        let b_after_cancel = b_log.replay(
            &address_b.workspace_id,
            Some(&address_b.conversation_id),
            &historical_b.identity.input_id,
            0,
        )?;
        anyhow::ensure!(
            b_after_cancel.events.len() == b_before_cancel.events.len().saturating_add(1),
            "B explicit cancel appended facts beyond its one Cancelled"
        );
        for (old, new) in b_before_cancel.events.iter().zip(&b_after_cancel.events) {
            anyhow::ensure!(
                serde_json::to_value(old)? == serde_json::to_value(new)?,
                "B original raw prefix changed"
            );
        }
        anyhow::ensure!(
            serde_json::to_value(b_tasks.get_run(&historical_b_run)?)? == b_original_run,
            "B explicit cancel rewrote original Failed TaskRun"
        );
        let a_after_b_cancel = state.storage.chat_events.replay(
            &address.workspace_id,
            Some(&address.conversation_id),
            &saved.identity.input_id,
            0,
        )?;
        anyhow::ensure!(
            serde_json::to_value(a_before_b_cancel.events)?
                == serde_json::to_value(a_after_b_cancel.events)?,
            "B explicit cancel changed A UNKNOWN stream"
        );
        anyhow::ensure!(
            channels
                .weixin_workspace
                .lock()
                .map_err(|_| anyhow::anyhow!("original default workspace unavailable"))?
                .as_deref()
                == Some("global"),
            "explicit B cancel retargeted transport default A"
        );
        drop(b_run);
        drop(b_tasks);
        drop(b_runtime);
        Ok(ManagedReconnectWorkspaceFacts {
            independent,
            _b_service: b_service,
            _b_log: b_log,
            _handle: handle,
            _transport_observation: transport_observation,
        })
    })
}

#[inline(never)]
fn observe_managed_reconnect_final<'fixture, 'poll>(
    fixture: ManagedReconnectFixtureView<'fixture>,
    original: ManagedReconnectOriginalFacts<'fixture>,
    workspace: ManagedReconnectWorkspaceFacts,
    observation_step: &'poll mut &'static str,
) -> futures::future::LocalBoxFuture<'poll, anyhow::Result<()>>
where
    'fixture: 'poll,
{
    Box::pin(async move {
        use crate::conversation_input::{
            ConversationInputFact, ConversationInputOutcome, ConversationInputPhase,
        };
        let ManagedReconnectFixtureView {
            state,
            channels,
            pages,
            provider,
            llm,
            ..
        } = fixture;
        let ManagedReconnectOriginalFacts {
            first,
            second,
            coordinator: _coordinator,
            service,
            address,
            saved,
            tasks,
            run_id,
            original_run,
            before,
        } = original;
        let ManagedReconnectWorkspaceFacts {
            independent,
            _b_service,
            _b_log,
            _handle,
            _transport_observation,
        } = workspace;
        pages.admitted_pages.store(5, Ordering::SeqCst);
        *observation_step = "third-persisted";
        let pending = input_projection(state, "managed-third").await?;
        anyhow::ensure!(
            pending.receipt.attempt.is_none(),
            "new message claimed through original unknown blocker"
        );
        let frontier = service.list(&address).await?;
        anyhow::ensure!(
            frontier
                .items
                .iter()
                .any(|input| input.receipt.identity == saved.identity
                    && input.receipt.phase == ConversationInputPhase::RecoveryRequired),
            "original recovery blocker disappeared"
        );
        anyhow::ensure!(
            llm.call_count() == 6 && provider.observed.borrow().business_reply_count() == 3,
            "UNKNOWN blocker caused a model call or automatic reply"
        );
        *observation_step = "abandon-original";
        channels
            .abandon_recovery_input(saved.identity.clone(), frontier.queue_revision)
            .await
            .map_err(anyhow::Error::msg)?;
        *observation_step = "third-completed";
        let third = completed_network_input(state, provider, "managed-third", 4).await?;
        pages.admitted_pages.store(6, Ordering::SeqCst);
        *observation_step = "duplicate-cursor";
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut observed = provider.observed.clone();
            loop {
                if observed.borrow_and_update().last_cursor == "fixture-page-6" {
                    break;
                }
                observed.changed().await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        control_original(channels, state, ChannelControlAction::Stop).await?;
        *observation_step = "final-facts";
        let (scoped, complete) = crate::channel_runtime::channel_input_inventory(
            state,
            &state.workspace_access().global_chat_runtime(),
            false,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let inputs = scoped
            .into_iter()
            .map(|(_, input)| input)
            .collect::<Vec<_>>();
        anyhow::ensure!(
            complete && inputs.len() == 8,
            "duplicate provider delivery created another DATA identity"
        );
        let abandoned = inputs
            .iter()
            .find(|input| input.receipt.identity == saved.identity)
            .ok_or_else(|| anyhow::anyhow!("original abandoned input missing"))?;
        anyhow::ensure!(
            abandoned.receipt.phase == ConversationInputPhase::Cancelled
                && abandoned.receipt.attempt == Some(1)
                && !abandoned.receipt.drained
                && abandoned.receipt.outcome == Some(ConversationInputOutcome::Cancelled)
                && abandoned.receipt.reason.as_deref() == Some("historical side effect UNKNOWN"),
            "explicit abandonment rewrote original Failed/UNKNOWN facts"
        );
        anyhow::ensure!(
            serde_json::to_value(tasks.get_run(&run_id)?)? == original_run,
            "explicit abandonment changed the original Failed TaskRun"
        );
        let after = state.storage.chat_events.replay(
            &address.workspace_id,
            Some(&address.conversation_id),
            &saved.identity.input_id,
            0,
        )?;
        // replay返回整个conversation流；每个输入的事实必须按完整identity选择。
        let original_fact = |event: &&crate::chat_event_log::ChatEventEnvelope| {
            matches!(&event.payload,
            crate::chat_driver::ChatDriverEvent::InputLifecycle(fact) if fact.identity() == &saved.identity)
        };
        let before_original = before.events.iter().filter(original_fact).count();
        let after_original: Vec<_> = after.events.iter().filter(original_fact).collect();
        anyhow::ensure!(
            after_original.len() == before_original.saturating_add(1),
            "abandonment added facts beyond the one Cancelled for the original identity"
        );
        for (original, current) in before.events.iter().zip(&after.events) {
            anyhow::ensure!(
                serde_json::to_value(original)? == serde_json::to_value(current)?,
                "original raw history changed"
            );
        }
        anyhow::ensure!(after_original.last().is_some_and(|event| matches!(&event.payload,
            crate::chat_driver::ChatDriverEvent::InputLifecycle(fact)
            if matches!(fact.as_ref(), ConversationInputFact::Cancelled { identity, .. } if identity == &saved.identity))),
            "original final fact is not exact Cancelled");
        let (original_cancellations, original_claims, original_drains) =
            after_original.iter().fold(
                (0_usize, 0_usize, 0_usize),
                |(cancelled, claimed, drained), event| match &event.payload {
                    crate::chat_driver::ChatDriverEvent::InputLifecycle(fact) => {
                        match fact.as_ref() {
                            ConversationInputFact::Cancelled { .. } => {
                                (cancelled.saturating_add(1), claimed, drained)
                            }
                            ConversationInputFact::AttemptStarted { .. } => {
                                (cancelled, claimed.saturating_add(1), drained)
                            }
                            ConversationInputFact::Drained { .. } => {
                                (cancelled, claimed, drained.saturating_add(1))
                            }
                            _ => (cancelled, claimed, drained),
                        }
                    }
                    _ => (cancelled, claimed, drained),
                },
            );
        anyhow::ensure!(
            (original_cancellations, original_claims, original_drains) == (1, 1, 0),
            "original UNKNOWN input gained another cancellation/claim/drain"
        );
        for expected in [&first, &second, &independent, &third] {
            let runtime = state
                .workspace_access().chat_runtime_for_scope(&expected.receipt.identity.address.workspace_id)
                .await?;
            let replay = runtime.chat_events().replay(
                &expected.receipt.identity.address.workspace_id,
                Some(&expected.receipt.identity.address.conversation_id),
                &expected.receipt.identity.input_id,
                0,
            )?;
            let (persisted, claimed) =
                replay
                    .events
                    .iter()
                    .fold(
                        (0_usize, 0_usize),
                        |(persisted, claimed), event| match &event.payload {
                            crate::chat_driver::ChatDriverEvent::InputLifecycle(fact)
                                if fact.identity() == &expected.receipt.identity =>
                            {
                                match fact.as_ref() {
                                    ConversationInputFact::Persisted { .. } => {
                                        (persisted.saturating_add(1), claimed)
                                    }
                                    ConversationInputFact::AttemptStarted { .. } => {
                                        (persisted, claimed.saturating_add(1))
                                    }
                                    _ => (persisted, claimed),
                                }
                            }
                            _ => (persisted, claimed),
                        },
                    );
            anyhow::ensure!(
                persisted == 1 && claimed == 1 && expected.receipt.attempt == Some(1),
                "network input did not retain its single DATA and claim"
            );
            let client_ids = prepared_client_ids(state, expected).await?;
            anyhow::ensure!(
                client_ids.len() == 1,
                "fixture business answer did not have exactly one original prepared message"
            );
            let accepted_replies = provider
                .observed
                .borrow()
                .sends
                .iter()
                .filter(|request| {
                    request
                        .pointer("/msg/client_id")
                        .and_then(Value::as_str)
                        .is_some_and(|client_id| client_ids.contains(client_id))
                        && request
                            .pointer("/msg/item_list/0/text_item/text")
                            .and_then(Value::as_str)
                            == Some(BUSINESS_REPLY)
                })
                .count();
            anyhow::ensure!(
                accepted_replies == 1,
                "original provider did not accept exactly one reply for this durable input"
            );
        }
        anyhow::ensure!(
            llm.call_count() == 8,
            "reconnect or duplicate replay called the model again"
        );
        Ok(())
    })
}

async fn managed_reconnect_case() -> anyhow::Result<()> {
    let temporary = tempfile::tempdir()?;
    let suffix = temporary
        .path()
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or_else(|| anyhow::anyhow!("fixture root has no name"))?;
    let account = account(suffix);
    let pages = Arc::new(Pages {
        admitted_pages: std::sync::atomic::AtomicUsize::new(1),
        peer_overrides: Default::default(),
        text_overrides: Default::default(),
        messages: vec![
            ("managed-first".into(), "original durable input".into()),
            ("managed-first".into(), "original durable input".into()),
            ("managed-second".into(), "original durable input".into()),
            (
                "managed-workspace-b".into(),
                "original durable input".into(),
            ),
            ("managed-third".into(), "original durable input".into()),
            (
                "managed-abandoned".into(),
                "historical unknown input".into(),
            ),
        ],
    });
    let provider =
        LocalProvider::start_with_pages(account.clone(), None, Some(pages.clone())).await?;
    let responses = (0..4).flat_map(|_| {
        [
            r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#,
            BUSINESS_REPLY,
        ]
    });
    let llm = Arc::new(echo_agent::testing::MockLlmClient::new().with_responses(responses));
    let (mut lifecycle, state) = application(temporary.path(), llm.clone()).await?;
    let mut runtime = ChannelRuntime::from_state(Arc::downgrade(&state));
    runtime.weixin_fixture_address = Some(provider.address);
    let channels = Arc::new(runtime);
    lifecycle.bind_channel_runtime(channels.clone());
    let mut observation_step = "configure";
    let fixture = ManagedReconnectFixtureView {
        temporary: &temporary,
        account: &account,
        pages: &pages,
        provider: &provider,
        llm: &llm,
        state: &state,
        channels: &channels,
    };
    let observed = async {
        let original = observe_managed_reconnect_original(fixture, &mut observation_step).await?;
        let workspace =
            observe_managed_reconnect_workspace(fixture, &original, &mut observation_step).await?;
        observe_managed_reconnect_final(fixture, original, workspace, &mut observation_step).await
    }
    .await;
    if observed.is_err() {
        // 只观察本夹具的实际请求/事实，不输出prompt、凭据或原用户数据；先观察再原清理。
        let calls = llm.all_calls();
        let tools = llm.all_tool_counts();
        let formats = llm.all_response_formats();
        let request_types: Vec<_> = calls.iter().enumerate().take(32).map(|(index, messages)| {
            let tool_count = tools.get(index).copied();
            let format = formats.get(index).and_then(Option::as_ref);
            if matches!(format, Some(echo_agent::llm::ResponseFormat::JsonSchema {json_schema}) if json_schema.name == "critique_output") {
                "critic"
            } else if tool_count == Some(0) && format.is_none() && messages.first().is_some_and(|message| {
                message.role == echo_agent::llm::types::Role::User && message.text_content().is_some_and(|text|
                    text.starts_with("You are an intent classifier for an AI agent system."))
            }) {
                "routing"
            } else if tool_count.is_some_and(|count| count > 0) && format.is_none() {
                "answer"
            } else { "other" }
        }).collect();
        let input_snapshot = match state.storage.chat_events.channel_input_bindings().await {
            Ok((inputs, complete)) => serde_json::json!({
                "inventory_complete": complete, "input_count": inputs.len(),
                "inputs": inputs.iter().take(8).map(|input| {
                    let receipt = &input.receipt;
                    let run = if receipt.identity.address.workspace_id == "global" {
                        match (state.tasks.runtime.as_ref(), input.task_target.as_ref()) {
                            (Some(store), Some(target)) => match store.get_run(&target.run_id) {
                                Ok(Some(run)) => serde_json::json!({"status":run.status,"active":store.is_run_active(&target.run_id)}),
                                Ok(None) => serde_json::json!({"state":"missing"}),
                                Err(_) => serde_json::json!({"state":"read_error"}),
                            },
                            _ => serde_json::json!({"state":"unbound"}),
                        }
                    } else { serde_json::json!({"state":"not_observed_in_global_store"}) };
                    serde_json::json!({"identity":receipt.identity,"phase":receipt.phase,"outcome":receipt.outcome,
                        "attempt":receipt.attempt,"drained":receipt.drained,"run":run,
                        "reason_preview":receipt.reason.as_deref().map(|reason| reason.chars().take(160).collect::<String>())})
                }).collect::<Vec<_>>()
            }),
            Err(_) => serde_json::json!({"inspection":"unavailable"}),
        };
        let actual_provider = provider.observed.borrow().clone();
        let accepted: Vec<_> = actual_provider.sends.iter().take(16).map(|request| {
            let text = request.pointer("/msg/item_list/0/text_item/text").and_then(Value::as_str).unwrap_or_default();
            let class = if text == BUSINESS_REPLY { "business" } else if serde_json::from_str::<Value>(text).ok().is_some_and(|v| v.get("intent").is_some()) {
                "routing_json"
            } else if serde_json::from_str::<Value>(text).ok().is_some_and(|v| v.get("score").is_some()) { "critic_json" } else { "other" };
            serde_json::json!({"class":class,"chars":text.chars().count(),"client_id":request.pointer("/msg/client_id").and_then(Value::as_str)
                .map(|value|value.chars().take(96).collect::<String>())})
        }).collect();
        eprintln!(
            "A2_MANAGED_DIAGNOSTIC:{}",
            serde_json::json!({
                "observation_step":observation_step,"model_calls":llm.call_count(),"request_types":request_types,
                "tool_counts":tools.into_iter().take(32).collect::<Vec<_>>(),"inputs":input_snapshot,
                "inner_provider":{"polls":actual_provider.polls,"send_requests":actual_provider.send_requests,
                    "accepted":actual_provider.sends.len(),"business_replies":actual_provider.business_reply_count(),
                    "protocol_errors":actual_provider.protocol_errors,"cursor":actual_provider.last_cursor,"accepted_classes":accepted}
            })
        );
    }
    // 包括断言失败也走原生命周期清理，避免 HTTP 或消息泵泄漏到下一用例。
    let settled = lifecycle
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    let provider_result = provider.close().await;
    observed?;
    anyhow::ensure!(
        settled.is_clean(),
        "original application owner not settled: {settled:?}"
    );
    let provider_result = provider_result?;
    anyhow::ensure!(
        provider_result.protocol_errors == 0
            && provider_result.send_requests == provider_result.sends.len()
            && provider_result.business_reply_count() == 4,
        "original provider did not accept exactly four business replies"
    );
    emit(serde_json::json!({
        "phase": "managed-reconnect",
        "model_calls": llm.call_count(),
        "real_http_business_replies": provider_result.business_reply_count(),
        "real_http_send_requests": provider_result.send_requests,
        "protocol_errors": provider_result.protocol_errors,
    }))?;
    Ok(())
}

#[tokio::test]
async fn cold_missing_workspace_manifest_never_reaccepts_saved_provider_input_into_global()
-> anyhow::Result<()> {
    use crate::conversation_input::{
        ChannelExecutionIntent, ChannelInputBinding, ConversationInputSource, FrozenChannelContext,
        stable_scoped_input_id,
    };
    let temporary = tempfile::tempdir()?;
    let config = account("cold-missing-manifest");
    let target = echo_agent::channels::weixin::encode_target(&config.account_id, &config.user_id)?;
    let conversation = AppChannelMessageHandler::conversation_id("weixin", &target, &target);
    let provider_id = "cold-original-provider";
    let provider_identity = serde_json::to_string(&(
        "weixin",
        &config.account_id,
        &config.generation,
        &config.user_id,
        provider_id,
    ))?;
    let (first_owner, first_state) = application(
        temporary.path(),
        Arc::new(echo_agent::testing::MockLlmClient::new()),
    )
    .await?;
    let workspace = first_state.workspace.registry.create_at(
        "cold-original-b",
        crate::workspace::WorkspaceKind::General,
        temporary.path().join("workspace-b"),
    )?;
    let original_runtime = first_state
        .workspace_access().chat_runtime_for_scope(workspace.id.as_str())
        .await?;
    let database = original_runtime
        .sqlite_database()
        .map_err(anyhow::Error::msg)?;
    let database_path = database.path().to_path_buf();
    let address = crate::conversation_input::ConversationInputAddress {
        workspace_id: workspace.id.to_string(),
        conversation_id: conversation.clone(),
    };
    let saved = original_runtime
        .conversation_inputs()
        .submit_channel(
            address.clone(),
            stable_scoped_input_id(
                &address,
                ConversationInputSource::Channel,
                &provider_identity,
            )?,
            "original durable input".into(),
            Vec::new(),
            None,
            ChannelInputBinding {
                version: 1,
                channel_id: "weixin".into(),
                account_id: config.account_id.clone(),
                credential_generation: config.generation.clone(),
                peer_id: config.user_id.clone(),
                provider_message_id: provider_id.into(),
                workspace_generation: workspace.opaque_product_data_generation(),
                context: FrozenChannelContext::Absent,
                execution: ChannelExecutionIntent::Chat,
            },
        )
        .await?;
    let original_log = original_runtime.chat_events();
    let input_before = serde_json::to_value(
        original_log
            .observed_channel_input(saved.identity.clone())
            .await?,
    )?;
    let raw_before = serde_json::to_value(original_log.replay(
        &address.workspace_id,
        Some(&conversation),
        provider_id,
        0,
    )?)?;
    drop(original_log);
    drop(database);
    drop(original_runtime);
    let first_receipt = first_owner
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    anyhow::ensure!(
        first_receipt.is_clean(),
        "original B persistence host did not close: {first_receipt:?}"
    );
    drop(first_state);
    drop(first_receipt);
    let llm = Arc::new(echo_agent::testing::MockLlmClient::new());
    let (mut lifecycle, state) = application(temporary.path(), llm.clone()).await?;
    assert!(
        state
            .workspace
            .runtimes
            .loaded_host(&workspace.id)
            .await
            .is_none(),
        "this negative control must have no loaded B host after restart"
    );
    let original_database = echo_agent::sqlite::SqliteDatabase::open_existing_application_workspace(
        &database_path,
        workspace
            .created_at
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        workspace.id.as_str(),
        &crate::state::transcript::TRANSCRIPT_FORMAT,
    )?
    .ok_or_else(|| anyhow::anyhow!("original current SQLite database vanished"))?;
    let original_log = Arc::new(crate::chat_event_log::ChatEventLog::from_database(
        original_database,
    )?);
    let manifest = crate::workspace::layout::WorkspaceLayout::manifest(&workspace.root);
    let backup = manifest.with_extension("cold-unavailable");
    std::fs::rename(&manifest, &backup)?;
    let provider = LocalProvider::start(
        config.clone(),
        Some((provider_id.into(), "original durable input".into())),
    )
    .await?;
    let mut runtime = ChannelRuntime::from_state(Arc::downgrade(&state));
    runtime.weixin_fixture_address = Some(provider.address);
    let channels = Arc::new(runtime);
    lifecycle.bind_channel_runtime(channels.clone());
    let observed = async {
        let revision = state.config.configuration_snapshot().await.1;
        let account = config.clone();
        state
            .models().update_channels_config_owned(revision, move |settings| {
                settings.weixin.enabled = true;
                settings.weixin.account = Some(account);
                Ok(())
            })
            .await?;
        control_original(&channels, &state, ChannelControlAction::Start).await?;
        let handle = channels
            .handle("weixin")
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("original cold transport missing"))?;
        let mut status = handle
            .transport_status()
            .await
            .receiver
            .ok_or_else(|| anyhow::anyhow!("original cold transport status unavailable"))?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if status
                    .borrow_and_update()
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains("message admission failed"))
                {
                    break;
                }
                status.changed().await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let global = state.workspace_access().global_chat_runtime();
        let global_address = crate::conversation_input::ConversationInputAddress {
            workspace_id: "global".into(),
            conversation_id: conversation.clone(),
        };
        let global_id = stable_scoped_input_id(
            &global_address,
            ConversationInputSource::Channel,
            &provider_identity,
        )?;
        assert!(
            global
                .chat_events()
                .channel_input_by_id(&global_address, &global_id)
                .await?
                .is_none()
        );
        assert_eq!(
            llm.call_count(),
            0,
            "missing cold manifest cannot authorize a new model attempt"
        );
        assert_eq!(
            provider.observed.borrow().send_requests,
            0,
            "missing cold source cannot authorize an external reply"
        );
        assert!(
            state
                .workspace
                .runtimes
                .loaded_host(&workspace.id)
                .await
                .is_none(),
            "provider dedup must not open a replacement B execution"
        );
        assert_eq!(
            serde_json::to_value(
                original_log
                    .observed_channel_input(saved.identity.clone())
                    .await?
            )?,
            input_before
        );
        assert_eq!(
            serde_json::to_value(original_log.replay(
                &address.workspace_id,
                Some(&conversation),
                provider_id,
                0
            )?)?,
            raw_before,
            "the original B raw input/current identity and head must stay unchanged"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    std::fs::rename(&backup, &manifest)?;
    drop(original_log);
    let receipt = lifecycle
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    let actual = provider.close().await?;
    observed?;
    anyhow::ensure!(
        receipt.primary_error.is_none()
            && receipt.failures.iter().all(|failure| failure
                .error
                .contains("original channel stream discovery isolated uncertain history")),
        "cold missing manifest cleanup produced an unrelated physical failure: {receipt:?}"
    );
    anyhow::ensure!(
        actual.polls > 0 && actual.sends.is_empty() && actual.protocol_errors == 0,
        "the original poll did not provide the no-effect negative control"
    );
    Ok(())
}

#[tokio::test]
async fn explicit_b_task_controls_use_original_scope_and_reject_cross_database_ambiguity()
-> anyhow::Result<()> {
    struct LazyEntry;
    #[async_trait::async_trait]
    impl MessageHandler for LazyEntry {
        async fn handle(
            &self,
            msg: echo_agent::channels::InboundMessage,
        ) -> echo_agent::error::Result<echo_agent::channels::OutboundMessage> {
            Ok(echo_agent::channels::OutboundMessage::new(
                &msg.channel_id,
                msg.reply_target(),
                msg.chat_type,
                "fixture",
            ))
        }
        async fn reply(
            &self,
            _msg: echo_agent::channels::OutboundMessage,
        ) -> echo_agent::error::Result<()> {
            Ok(())
        }
    }
    let temporary = tempfile::tempdir()?;
    let llm = Arc::new(echo_agent::testing::MockLlmClient::new());
    let (lifecycle, state) = application(temporary.path(), llm.clone()).await?;
    let workspace = state.workspace.registry.create_at(
        "task-control-b",
        crate::workspace::WorkspaceKind::General,
        temporary.path().join("workspace-b"),
    )?;
    let b_runtime = state.workspace_access().chat_runtime_for_scope(workspace.id.as_str()).await?;
    let b_tasks = b_runtime
        .task_runtime()
        .ok_or_else(|| anyhow::anyhow!("B task owner missing"))?;
    let target = echo_agent::channels::weixin::encode_target("account", "peer")?;
    let conv = AppChannelMessageHandler::conversation_id("weixin", &target, &target);
    let run_id = "explicit-task-b";
    b_tasks.create_run(
        run_id,
        workspace.id.as_str(),
        &conv,
        "b-root",
        crate::tasks::task_runtime::DomainProfile::General,
        "unchanged original B Goal",
        "",
        crate::tasks::task_runtime::AttendedMode::Attended,
    )?;
    b_tasks.transition_run(run_id, crate::tasks::task_runtime::TaskRunStatus::Running)?;
    let captured = Arc::new(std::sync::Mutex::new(None));
    let stored = captured.clone();
    let factory_state = state.clone();
    let sessions = SessionHandler::new(
        SessionConfig::default(),
        move |instance: &echo_agent::channels::ChannelSessionInstance| {
            *stored.lock().unwrap_or_else(|error| error.into_inner()) =
                Some(AppChannelMessageHandler::new(
                    factory_state.clone(),
                    Arc::new(crate::webhook::WebhookEmitter::new()),
                    factory_state.session.foreground_turns.clone(),
                    instance.clone(),
                    Arc::new(ChannelSessionCoordinator::new()),
                ));
            Box::new(LazyEntry) as Box<dyn MessageHandler>
        },
    );
    sessions
        .handle(echo_agent::channels::InboundMessage::new(
            "weixin",
            &target,
            &target,
            echo_agent::channels::ChatType::Direct,
            "fixture",
            "fixture",
        ))
        .await?;
    let handler = captured
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
        .ok_or_else(|| anyhow::anyhow!("actual channel entry missing"))?;
    for command in [
        format!("/task-status {run_id}"),
        format!("/task-pause {run_id}"),
    ] {
        let result = handler
            .task_run_command_response(&command, &conv, None)
            .await;
        assert!(
            matches!(result,Some(crate::channel_runtime::ChannelTaskRunControl::Reply(ref text))if text.contains(run_id)),
            "actual parsed B control did not reach its owner"
        );
    }
    assert_eq!(
        b_tasks
            .get_run(run_id)?
            .ok_or_else(|| anyhow::anyhow!("B run vanished"))?
            .status,
        crate::tasks::task_runtime::TaskRunStatus::Paused
    );
    let resume = handler
        .task_run_command_response(&format!("/task-resume {run_id}"), &conv, None)
        .await;
    let Some(crate::channel_runtime::ChannelTaskRunControl::Resume {
        expected, runtime, ..
    }) = resume
    else {
        anyhow::bail!("original B resume was not qualified by the actual command consumer");
    };
    assert_eq!(expected.workspace_id, workspace.id.as_str());
    assert_eq!(
        runtime.execution_scope().workspace_id(),
        workspace.id.as_str()
    );
    assert_eq!(
        runtime.tool_executions().database_id()?,
        b_runtime.tool_executions().database_id()?
    );
    let global = state.workspace_access().global_chat_runtime();
    let global_tasks = global
        .task_runtime()
        .ok_or_else(|| anyhow::anyhow!("global task owner missing"))?;
    assert!(global_tasks.get_run(run_id)?.is_none());
    global_tasks.create_run(
        run_id,
        "global",
        &conv,
        "global-root",
        crate::tasks::task_runtime::DomainProfile::General,
        "independent global Goal",
        "",
        crate::tasks::task_runtime::AttendedMode::Attended,
    )?;
    let before_b = serde_json::to_value(b_tasks.get_run_state(run_id)?)?;
    let before_global = serde_json::to_value(global_tasks.get_run_state(run_id)?)?;
    let ambiguous = handler
        .task_run_command_response(&format!("/task-cancel {run_id}"), &conv, None)
        .await;
    assert!(
        matches!(ambiguous,Some(crate::channel_runtime::ChannelTaskRunControl::Reply(ref text))if text.contains("ambiguous"))
    );
    assert_eq!(
        serde_json::to_value(b_tasks.get_run_state(run_id)?)?,
        before_b
    );
    assert_eq!(
        serde_json::to_value(global_tasks.get_run_state(run_id)?)?,
        before_global
    );
    assert_eq!(
        llm.call_count(),
        0,
        "status/pause/resume qualification must not silently launch a model"
    );
    drop(runtime);
    drop(handler);
    sessions.close().await?;
    drop(sessions);
    drop(global_tasks);
    drop(global);
    drop(b_tasks);
    drop(b_runtime);
    let receipt = lifecycle
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    anyhow::ensure!(
        receipt.is_clean(),
        "original task control lifecycle failed: {receipt:?}"
    );
    Ok(())
}

#[tokio::test]
async fn original_manager_reconnect_and_exact_abandon_drive_network_inputs_once()
-> anyhow::Result<()> {
    // 复用已有子进程入口，在OnceLock首次读取前绑定绝对EKO_DATA_DIR，
    // 真实construct_plugin仍使用原protocol Store路径，不触碰父进程或用户数据。
    let temporary = tempfile::tempdir()?;
    let (receipt, parent_provider) = child(
        temporary.path(),
        "managed",
        "managed-reconnect",
        12,
        CHILD_TEST,
    )
    .await?;
    anyhow::ensure!(
        receipt.get("model_calls").and_then(Value::as_u64) == Some(8)
            && receipt
                .get("real_http_business_replies")
                .and_then(Value::as_u64)
                == Some(4)
            && receipt.get("protocol_errors").and_then(Value::as_u64) == Some(0),
        "original isolated control-path child did not verify the four accepted replies"
    );
    anyhow::ensure!(
        parent_provider.send_requests == 0,
        "managed child used the unrelated parent provider instead of its explicit endpoint"
    );
    Ok(())
}

async fn managed_long_stop_case() -> anyhow::Result<()> {
    use crate::conversation_input::{ConversationInputFact, FrozenChannelContext};
    use echo_agent::channels::{ChannelError, ChatType, OutboundMessage, ReactError};
    use tracing_subscriber::layer::SubscriberExt;
    let accepted_observations = ReplyReceiptCapture::default();
    // This phase runs only in the existing isolated single-test child process.
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(accepted_observations.clone()),
    )?;
    let temporary = tempfile::tempdir()?;
    let account = account("managed-long-stop");
    let pages = Arc::new(Pages {
        admitted_pages: std::sync::atomic::AtomicUsize::new(1),
        peer_overrides: Default::default(),
        text_overrides: Default::default(),
        messages: vec![
            ("managed-long-first".into(), "original long reply".into()),
            ("managed-long-next".into(), "new incarnation reply".into()),
        ],
    });
    let (request, mut captured) = tokio::sync::watch::channel(None);
    let gate = Arc::new(HeldSend {
        request,
        release: tokio::sync::Notify::new(),
    });
    let provider = LocalProvider::start_with_send_gate(
        account.clone(),
        None,
        Some(pages.clone()),
        Some(gate.clone()),
    )
    .await?;
    let long_reply = format!("{LONG_REPLY_PREFIX}{}", "原会话长输出🙂".repeat(350));
    let chunks = crate::channel_runtime::channel_outbound_chunks(
        "weixin",
        &crate::channel_runtime::ChannelOutboundDraft::ordinary(long_reply.clone()),
    );
    anyhow::ensure!(
        chunks.len() >= 3,
        "fixture answer did not cross original UTF-8 chunk boundaries"
    );
    let routing = r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#;
    let llm = Arc::new(echo_agent::testing::MockLlmClient::new().with_responses([
        routing.to_string(),
        long_reply,
        routing.to_string(),
        BUSINESS_REPLY.to_string(),
    ]));
    let (mut lifecycle, state) = application(temporary.path(), llm.clone()).await?;
    let mut runtime = ChannelRuntime::from_state(Arc::downgrade(&state));
    runtime.weixin_fixture_address = Some(provider.address);
    let channels = Arc::new(runtime);
    lifecycle.bind_channel_runtime(channels.clone());
    let mut stop_owner = None;
    let mut observation_step = "configure";
    let observed = async {
        let revision = state.config.configuration_snapshot().await.1;
        let saved_account = account.clone();
        state.models().update_channels_config_owned(revision, move |config| {
            config.weixin.enabled = true;
            config.weixin.account = Some(saved_account);
            Ok(())
        }).await?;
        control_original(&channels, &state, ChannelControlAction::Start).await?;
        observation_step = "original-long-http";
        let held_request = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(request) = captured.borrow().clone() {
                    return Ok::<_, anyhow::Error>(request);
                }
                captured.changed().await?;
            }
        }).await??;
        let first = input_projection(&state, "managed-long-first").await?;
        let coordinator = channels.coordinators.lock()
            .map_err(|_| anyhow::anyhow!("original coordinator registry unavailable"))?
            .get("weixin").and_then(|owners| owners.last()).cloned()
            .ok_or_else(|| anyhow::anyhow!("original coordinator missing"))?;
        let (_, old_wake) = coordinator.find_session_wake("weixin", &first.receipt.identity.address.conversation_id)
            .ok_or_else(|| anyhow::anyhow!("original wake missing"))?;
        let old_instance = old_wake.wiring.session_instance.clone()
            .ok_or_else(|| anyhow::anyhow!("original incarnation missing"))?;
        let old_incarnation = old_instance.incarnation_id();
        let target = echo_agent::channels::weixin::encode_target(&account.account_id, &account.user_id)?;
        // 只保存真实旧instance的模板；它不持有delivery permit，不能替代物理结算。
        let late_template = old_instance.bind_outbound(
            OutboundMessage::new("weixin", &target, ChatType::Direct, "ORIGINAL_LATE_FENCE")
                .with_reply_to("managed-long-first"),
        );
        let old_ids=tokio::time::timeout(Duration::from_secs(2),async {
            loop {let ids=prepared_client_ids(&state,&first).await?;if ids.len()==chunks.len() {return Ok::<_,anyhow::Error>(ids);}tokio::task::yield_now().await;}
        }).await??;
        anyhow::ensure!(held_request.pointer("/msg/client_id").and_then(Value::as_str)
            .is_some_and(|value| old_ids.contains(value)), "held HTTP lost original input client identity");
        anyhow::ensure!(held_request.pointer("/msg/item_list/0/text_item/text").and_then(Value::as_str)
            == chunks.first().map(String::as_str), "held request was not the original first long chunk");
        anyhow::ensure!(provider.observed.borrow().sends.iter().all(|request|
            request.pointer("/msg/item_list/0/text_item/text").and_then(Value::as_str)
                != chunks.first().map(String::as_str)), "unanswered HTTP was already called Accepted");
        observation_step = "accepted-before-http-receipt";
        anyhow::ensure!(accepted_observations.snapshot()?.is_empty(), "queued/unanswered send was falsely recorded Accepted");
        observation_step = "stop-held-http";
        let stopping_channels = channels.clone();
        let stopping_state = state.clone();
        stop_owner = Some(tokio::spawn(async move {
            control_original(&stopping_channels, &stopping_state, ChannelControlAction::Stop).await
        }));
        // 原transport取消已发生，真实effectful HTTP仍等待原provider回执。
        tokio::time::timeout(Duration::from_secs(2), async {
            while !old_wake.wiring.service_cancel.is_cancelled() {
                tokio::task::yield_now().await;
            }
        }).await?;
        anyhow::ensure!(stop_owner.as_ref().is_some_and(|task| !task.is_finished()),
            "public Stop returned before its original HTTP sender physically settled");
        anyhow::ensure!(coordinator.find_session_wake("weixin", &first.receipt.identity.address.conversation_id)
            .and_then(|(_, wake)| wake.wiring.session_instance.as_ref()
                .map(echo_agent::channels::ChannelSessionInstance::incarnation_id)) == Some(old_incarnation.clone()),
            "old incarnation disappeared while its real send was unconfirmed");
        // 开放的是同一HTTP请求的真实ret0；原send/Stop继续负责结算，不伪造撤回或Unknown。
        observation_step = "release-original-http";
        gate.release.notify_one();
        stop_owner.take().ok_or_else(|| anyhow::anyhow!("original Stop owner missing"))?.await??;
        anyhow::ensure!(coordinator.find_session_wake("weixin", &first.receipt.identity.address.conversation_id).is_none(),
            "physical Stop omitted the original successful session-end callback");
        original_channel_idle(&coordinator).await?;
        let handle = channels.handle("weixin").map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("original channel handle missing"))?;
        anyhow::ensure!(handle.management_snapshot().await.shutdown_settled, "Stop lacked original physical settlement");
        observation_step = "accepted-after-original-http";
        let old_client_id = held_request.pointer("/msg/client_id").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("original accepted client identity missing"))?;
        accepted_observations.verify(&[(old_client_id,1)])?;
        let before_reconnect = provider.observed.borrow().clone();
        let old_count = before_reconnect.sends.iter().filter(|request|
            request.pointer("/msg/client_id").and_then(Value::as_str).is_some_and(|id| old_ids.contains(id))).count();
        anyhow::ensure!(old_count == 1 && before_reconnect.sends.iter().filter(|request|
            request.pointer("/msg/item_list/0/text_item/text").and_then(Value::as_str)
                == chunks.first().map(String::as_str)).count() == 1,
            "original provider ret0 was not retained exactly once for the held chunk");
        anyhow::ensure!(before_reconnect.sends.iter().all(|request| {
            let text = request.pointer("/msg/item_list/0/text_item/text").and_then(Value::as_str);
            chunks.iter().skip(1).all(|chunk| text != Some(chunk.as_str()))
        }), "Stop allowed remaining old long chunks after cancellation");
        observation_step = "reconnect";
        pages.admitted_pages.store(2, Ordering::SeqCst);
        control_original(&channels, &state, ChannelControlAction::Reconnect).await?;
        observation_step = "new-input";
        let second = completed_network_input(&state, &provider, "managed-long-next", 1).await?;
        original_channel_idle(&coordinator).await?;
        let current = channels.coordinators.lock()
            .map_err(|_| anyhow::anyhow!("current coordinator registry unavailable"))?
            .get("weixin").and_then(|owners| owners.last()).cloned()
            .ok_or_else(|| anyhow::anyhow!("current coordinator missing"))?;
        anyhow::ensure!(Arc::ptr_eq(&coordinator, &current), "reconnect replaced original coordinator");
        let (_, new_wake) = coordinator.find_session_wake("weixin", &second.receipt.identity.address.conversation_id)
            .ok_or_else(|| anyhow::anyhow!("new wake missing"))?;
        anyhow::ensure!(new_wake.wiring.session_instance.as_ref()
            .is_some_and(|instance| instance.incarnation_id() != old_incarnation), "reconnect reused old incarnation");
        for input in [&first, &second] {
            let binding = input.payload.channel_binding.as_ref().ok_or_else(|| anyhow::anyhow!("original binding missing"))?;
            anyhow::ensure!(binding.account_id == account.account_id && binding.credential_generation == account.generation
                && binding.workspace_generation == "global" && binding.context == FrozenChannelContext::Absent,
                "reply crossed original credential/workspace/context identity");
            let replay = state.storage.chat_events.replay(&input.receipt.identity.address.workspace_id,
                Some(&input.receipt.identity.address.conversation_id), &input.receipt.identity.input_id, 0)?;
            let (data, claims) = replay.events.iter().fold((0_usize, 0_usize), |(data, claims), event| {
                match &event.payload {
                    crate::chat_driver::ChatDriverEvent::InputLifecycle(fact) if fact.identity() == &input.receipt.identity => match fact.as_ref() {
                        ConversationInputFact::Persisted { .. } => (data.saturating_add(1), claims),
                        ConversationInputFact::AttemptStarted { .. } => (data, claims.saturating_add(1)),
                        _ => (data, claims),
                    },
                    _ => (data, claims),
                }
            });
            anyhow::ensure!((data, claims) == (1, 1), "Stop/reconnect duplicated original DATA/claim");
        }
        let after = provider.observed.borrow().clone();
        anyhow::ensure!(after.sends.iter().filter(|request| request.pointer("/msg/client_id").and_then(Value::as_str)
            .is_some_and(|id| old_ids.contains(id))).count() == old_count,
            "old incarnation output entered the reopened session");
        let new_ids=prepared_client_ids(&state,&second).await?;
        anyhow::ensure!(new_ids.len()==1 && old_ids.is_disjoint(&new_ids),"new input borrowed old prepared identity");
        anyhow::ensure!(after.sends.iter().filter(|request|
            request.pointer("/msg/client_id").and_then(Value::as_str).is_some_and(|id| new_ids.contains(id))
            && request.pointer("/msg/item_list/0/text_item/text").and_then(Value::as_str) == Some(BUSINESS_REPLY)).count() == 1,
            "new input lacked its own exactly-once original reply identity");
        observation_step = "accepted-after-new-http";
        let new_client_id = after.sends.iter().find(|request| request.pointer("/msg/client_id").and_then(Value::as_str).is_some_and(|id| new_ids.contains(id)))
            .and_then(|request| request.pointer("/msg/client_id")).and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("new accepted client identity missing"))?;
        accepted_observations.verify(&[(old_client_id,1),(new_client_id,1)])?;
        observation_step = "late-old-fence";
        let new_delivery = channels.weixin_delivery.lock()
            .map_err(|_| anyhow::anyhow!("current delivery slot unavailable"))?
            .as_ref().map(|(_, delivery)| delivery.clone())
            .ok_or_else(|| anyhow::anyhow!("new real delivery handle missing"))?;
        let sends_before_stale = provider.observed.borrow().send_requests;
        let rejected = new_delivery.send_with_context(late_template, None, "late-original-fence").await;
        anyhow::ensure!(matches!(rejected, Err(ReactError::Channel(ref error))
            if matches!(error.as_ref(), ChannelError::StaleDelivery { incarnation_id } if incarnation_id == &old_incarnation)),
            "new accepting delivery did not reject the real old template with typed StaleDelivery");
        anyhow::ensure!(provider.observed.borrow().send_requests == sends_before_stale,
            "late original fence reached HTTP");
        accepted_observations.verify(&[(old_client_id,1),(new_client_id,1)])?;
        anyhow::ensure!(llm.call_count() == 4, "Stop/reconnect ran another model attempt");
        observation_step = "final-stop";
        control_original(&channels, &state, ChannelControlAction::Stop).await?;
        Ok::<_, anyhow::Error>(())
    }.await;
    if observed.is_err() {
        let seen = provider.observed.borrow().clone();
        eprintln!(
            "A2_LONG_SEND_DIAGNOSTIC:{}",
            serde_json::json!({
                "step":observation_step,"model_calls":llm.call_count(),"chunks_planned":chunks.len(),
                "send_requests":seen.send_requests,"accepted":seen.sends.len(),
                "protocol_errors":seen.protocol_errors,"held_request_seen":captured.borrow().is_some(),
                "original_stop_task_finished":stop_owner.as_ref().map(tokio::task::JoinHandle::is_finished),
            })
        );
    }
    // 任何失败也先开放同一provider回执并join原Stop，再沿原lifecycle清理。
    gate.release.notify_one();
    let pending_stop = match stop_owner.take() {
        Some(owner) => Some(owner.await),
        None => None,
    };
    let settled = lifecycle
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    let actual_provider = provider.close().await;
    if let Some(joined) = pending_stop {
        joined??;
    }
    observed?;
    anyhow::ensure!(
        settled.is_clean(),
        "long-send original application owner not settled: {settled:?}"
    );
    let actual_provider = actual_provider?;
    anyhow::ensure!(
        actual_provider.protocol_errors == 0
            && actual_provider.send_requests == 2
            && actual_provider.sends.len() == 2
            && actual_provider.business_reply_count() == 1,
        "long-send provider results not confirmed"
    );
    emit(
        serde_json::json!({"phase":"managed-long-stop","model_calls":llm.call_count(),
        "long_chunks_planned":chunks.len(),"real_http_business_replies":actual_provider.business_reply_count(),
        "real_http_send_requests":actual_provider.send_requests,"protocol_errors":actual_provider.protocol_errors,
        "original_stop_physically_joined":true,"late_old_fence_reached_http":false,
        "accepted_receipt_observations":accepted_observations.snapshot()?.len(),
        "accepted_receipt_fields_redacted":true}),
    )?;
    Ok(())
}

#[tokio::test]
async fn original_manager_stop_during_long_reply_reconnects_without_old_incarnation_output()
-> anyhow::Result<()> {
    let temporary = tempfile::tempdir()?;
    let (receipt, parent_provider) = child(
        temporary.path(),
        "managed-long",
        "managed-long-stop",
        6,
        CHILD_TEST,
    )
    .await?;
    anyhow::ensure!(
        receipt.get("model_calls").and_then(Value::as_u64) == Some(4)
            && receipt
                .get("long_chunks_planned")
                .and_then(Value::as_u64)
                .is_some_and(|count| count >= 3)
            && receipt
                .get("real_http_business_replies")
                .and_then(Value::as_u64)
                == Some(1)
            && receipt.get("protocol_errors").and_then(Value::as_u64) == Some(0)
            && receipt
                .get("real_http_send_requests")
                .and_then(Value::as_u64)
                == Some(2)
            && receipt
                .get("original_stop_physically_joined")
                .and_then(Value::as_bool)
                == Some(true)
            && receipt
                .get("late_old_fence_reached_http")
                .and_then(Value::as_bool)
                == Some(false)
            && receipt
                .get("accepted_receipt_observations")
                .and_then(Value::as_u64)
                == Some(2)
            && receipt
                .get("accepted_receipt_fields_redacted")
                .and_then(Value::as_bool)
                == Some(true),
        "long-send original child lacked required owner/HTTP/fence evidence"
    );
    anyhow::ensure!(
        parent_provider.send_requests == 0,
        "long-send child used unrelated parent provider"
    );
    Ok(())
}

#[tokio::test]
async fn consumer_process_entry() -> anyhow::Result<()> {
    if std::env::var_os("EKO_WEIXIN_A2_PHASE").is_none() {
        return Ok(());
    }
    child_entry(WeixinChannel::for_local_fixture).await
}

struct HttpGatedModel {
    inner: Arc<echo_agent::testing::MockLlmClient>,
    held: tokio::sync::watch::Receiver<Option<Value>>,
    cancel: CancellationToken,
    stream_calls: std::sync::atomic::AtomicUsize,
    reasoning_yielded: Arc<std::sync::atomic::AtomicUsize>,
    first_reasoning_ns: Arc<std::sync::atomic::AtomicU64>,
    last_reasoning_ns: Arc<std::sync::atomic::AtomicU64>,
    started: std::time::Instant,
}
impl echo_agent::llm::LlmClient for HttpGatedModel {
    fn chat(
        &self,
        request: echo_agent::llm::ChatRequest,
    ) -> futures::future::BoxFuture<'_, echo_agent::error::Result<echo_agent::llm::ChatResponse>>
    {
        self.inner.chat(request)
    }
    fn chat_stream(
        &self,
        request: echo_agent::llm::ChatRequest,
    ) -> futures::future::BoxFuture<
        '_,
        echo_agent::error::Result<
            futures::stream::BoxStream<
                'static,
                echo_agent::error::Result<echo_agent::llm::ChatChunk>,
            >,
        >,
    > {
        Box::pin(async move {
            use futures::StreamExt;
            let gate_required = self.stream_calls.fetch_add(1, Ordering::SeqCst) == 1;
            let mut source = self.inner.chat_stream(request).await?;
            let mut held = self.held.clone();
            let cancel = self.cancel.clone();
            let yielded = self.reasoning_yielded.clone();
            let first = self.first_reasoning_ns.clone();
            let last = self.last_reasoning_ns.clone();
            let started = self.started;
            Ok(async_stream::try_stream! {
                // 后继模型事件必须发生在真实 HTTP 已进入 provider、尚未返回 ret0 时。
                while gate_required && held.borrow_and_update().is_none() {
                    let changed=tokio::select! {
                        _=cancel.cancelled()=>Err(echo_agent::error::ReactError::Other("controlled model gate canceled during fixture cleanup".into())),
                        result=held.changed()=>result.map_err(|error|echo_agent::error::ReactError::Other(error.to_string())),
                    };
                    changed?;
                }
                while let Some(chunk) = source.next().await {
                    let chunk=chunk?;
                    let count=chunk.delta.assistant_blocks.iter().flatten()
                        .filter(|block|block.phase==echo_agent::agent::AssistantPhase::Reasoning).count();
                    if count!=0 {
                        let nanos=u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                        let _=first.compare_exchange(0,nanos,Ordering::SeqCst,Ordering::SeqCst);last.store(nanos,Ordering::SeqCst);yielded.fetch_add(count,Ordering::SeqCst);
                    }
                    yield chunk;
                }
            }.boxed())
        })
    }
    fn model_name(&self) -> &str {
        "http-gated-original-model"
    }
}

async fn public_delivery_pressure_case() -> anyhow::Result<()> {
    use crate::conversation_input::{ConversationInputOutcome, ConversationInputPhase};
    use echo_agent::agent::{AssistantMessageBlock, AssistantPhase};
    use echo_agent::llm::types::DeltaMessage;
    use echo_agent::testing::{MockLlmClient, StreamChunk};
    use sha2::Digest as _;
    use tracing_subscriber::{Layer as _, layer::SubscriberExt};
    let case_started = std::time::Instant::now();
    let temporary = tempfile::tempdir()?;
    let account = account("public-pressure");
    let pages = Arc::new(Pages {
        admitted_pages: std::sync::atomic::AtomicUsize::new(1),
        peer_overrides: Default::default(),
        text_overrides: Default::default(),
        messages: vec![
            ("pressure-first".into(), "first original request".into()),
            ("pressure-next".into(), "next original request".into()),
        ],
    });
    let (request, captured) = tokio::sync::watch::channel(None);
    let gate = Arc::new(HeldSend {
        request,
        release: tokio::sync::Notify::new(),
    });
    let provider = LocalProvider::start_with_send_gate(
        account.clone(),
        None,
        Some(pages.clone()),
        Some(gate.clone()),
    )
    .await?;
    let block = |phase, text: String, sequence, complete| AssistantMessageBlock {
        provider_source: None,
        block_id: if phase == AssistantPhase::Reasoning {
            "original-reasoning".into()
        } else {
            format!("original-{sequence}")
        },
        request_id: if phase == AssistantPhase::Commentary {
            "progress-request".into()
        } else {
            "pressure-final-request".into()
        },
        sequence,
        phase,
        delta: text,
        complete,
        provider: None,
        reasoning: None,
    };
    let mut progress = vec![StreamChunk::Delta(Box::new(DeltaMessage {
        assistant_blocks: Some(vec![block(
            AssistantPhase::Commentary,
            format!("{LONG_REPLY_PREFIX}公开进度。"),
            1,
            true,
        )]),
        ..Default::default()
    }))];
    progress.push(StreamChunk::Terminal {
        finish_reason: Some("continue".into()),
        usage: None,
    });
    let mut chunks = Vec::new();
    for sequence in 2..=5001 {
        chunks.push(StreamChunk::Delta(Box::new(DeltaMessage {
            assistant_blocks: Some(vec![block(
                AssistantPhase::Reasoning,
                "private".into(),
                sequence,
                sequence == 5001,
            )]),
            ..Default::default()
        })));
    }
    let source_file = temporary.path().join("product-data/pressure-source.txt");
    let tool = serde_json::from_value(
        serde_json::json!({"index":0,"id":"pressure-original-read","type":"function","function":{"name":"read_file","arguments":serde_json::json!({"path":source_file}).to_string()}}),
    )?;
    chunks.push(StreamChunk::Delta(Box::new(DeltaMessage {
        tool_calls: Some(vec![tool]),
        ..Default::default()
    })));
    chunks.push(StreamChunk::Terminal {
        finish_reason: Some("tool_calls".into()),
        usage: None,
    });
    let routing = r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#;
    let mock = Arc::new(
        MockLlmClient::new()
            .with_response(routing)
            .with_stream_script(progress)
            .then_tool_call(
                "discover-pressure-read",
                "tool_search",
                r#"{"query":"read_file"}"#,
            )
            .with_stream_script(chunks)
            .with_response("first confirmed answer")
            .with_responses([routing, BUSINESS_REPLY]),
    );
    let model_gate_cancel = CancellationToken::new();
    let reasoning_yielded = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let first_reasoning_ns = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let last_reasoning_ns = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let started = std::time::Instant::now();
    let persistence = PressurePersistenceCapture::new(started);
    // This is the original isolated child, before application construction.
    // Enable the real stage producer rather than relying on a RUST_LOG value.
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(persistence.clone().with_filter(
            tracing_subscriber::filter::filter_fn(|metadata| {
                metadata.target() == "echo_agent::state"
            }),
        )),
    )?;
    let client: Arc<dyn echo_agent::llm::LlmClient> = Arc::new(HttpGatedModel {
        inner: mock.clone(),
        held: captured.clone(),
        cancel: model_gate_cancel.clone(),
        stream_calls: std::sync::atomic::AtomicUsize::new(0),
        reasoning_yielded: reasoning_yielded.clone(),
        first_reasoning_ns: first_reasoning_ns.clone(),
        last_reasoning_ns: last_reasoning_ns.clone(),
        started,
    });
    let (mut lifecycle, state) = application(temporary.path(), client).await?;
    let pressure_runtime = state.workspace_access().global_chat_runtime();
    let pressure_log = pressure_runtime.chat_events();
    #[cfg(feature = "test-utils")]
    let stream_writes = pressure_log
        .observe_stream_writes()
        .map_err(anyhow::Error::msg)?;
    let input_polls = std::sync::atomic::AtomicUsize::new(0);
    std::fs::write(&source_file, "PRESSURE_REAL_FILE")?;
    let mut runtime = ChannelRuntime::from_state(Arc::downgrade(&state));
    runtime.weixin_fixture_address = Some(provider.address);
    let channels = Arc::new(runtime);
    lifecycle.bind_channel_runtime(channels.clone());
    let preparation_us = case_started.elapsed().as_micros().to_string();
    // Sample settlement without continuously competing with the SQLite writer.
    // The provider still holds the original HTTP response through both turns and readback.
    let settlement_sample_interval = Duration::from_millis(10);
    let observed = async {
        let revision = state.config.configuration_snapshot().await.1;
        state.models().update_channels_config_owned(revision, move |config| { config.weixin.enabled = true; config.weixin.account = Some(account); Ok(()) }).await?;
        persistence.phase("start-enter",json!({}));
        control_original(&channels, &state, ChannelControlAction::Start).await?;
        persistence.phase("start-return",json!({}));
        persistence.phase("first-settle-enter",json!({}));
        let original_first=input_projection(&state,"pressure-first").await?;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let first=state.storage.chat_events.observed_channel_input(original_first.receipt.identity.clone()).await?;
                input_polls.fetch_add(1,Ordering::SeqCst);
                if first.receipt.phase == ConversationInputPhase::TurnSettled {
                    anyhow::ensure!(first.receipt.outcome == Some(ConversationInputOutcome::Completed), "original first execution failed: {:?}", first.receipt);
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(settlement_sample_interval).await;
            }
        }).await??;
        #[cfg(feature = "test-utils")]
        persistence.phase("first-settled",json!({"chat_writes":stream_writes.snapshot(),
            "producer_reasoning":reasoning_yielded.load(Ordering::SeqCst),
            "input_polls":input_polls.load(Ordering::SeqCst)}));
        #[cfg(not(feature = "test-utils"))]
        persistence.phase("first-settled",json!({"chat_write_observer":"not_enabled"}));
        anyhow::ensure!(captured.borrow().is_some(), "no real HTTP request entered provider");
        anyhow::ensure!(provider.observed.borrow().sends.is_empty(), "held HTTP was called accepted");
        persistence.phase("next-settle-enter",json!({}));
        pages.admitted_pages.store(2, Ordering::SeqCst);
        let original_next=input_projection(&state,"pressure-next").await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let next=state.storage.chat_events.observed_channel_input(original_next.receipt.identity.clone()).await?;
                input_polls.fetch_add(1,Ordering::SeqCst);
                if next.receipt.phase == ConversationInputPhase::TurnSettled {
                    anyhow::ensure!(next.receipt.outcome == Some(ConversationInputOutcome::Completed), "next execution failed");
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(settlement_sample_interval).await;
            }
        }).await??;
        persistence.phase("next-settled",json!({"model_calls":mock.call_count(),
            "producer_reasoning":reasoning_yielded.load(Ordering::SeqCst),
            "input_polls":input_polls.load(Ordering::SeqCst)}));
        anyhow::ensure!(mock.call_count() == 7, "network backlog blocked the next original model execution");
        persistence.phase("reader-enter",json!({}));
        let first = input_projection(&state, "pressure-first").await?;
        let root = first.receipt.turn_id.as_deref().ok_or_else(|| anyhow::anyhow!("missing original root"))?;
        let mut reader = pressure_runtime.chat_events().channel_reader_after(&first.receipt.identity.address.workspace_id, Some(&first.receipt.identity.address.conversation_id), root, 0)?;
        let mut reasoning = 0_usize;
        let mut tool_results=0_usize;
        let mut read_batches=0_usize;
        loop {
            let before = reader.position();
            for event in reader.read_batch()? {
                if let crate::chat_driver::ChatDriverEvent::Agent(agent)=&event.payload {
                    if let echo_agent::agent::AgentEvent::AssistantMessage {block} = &agent.payload
                        && block.phase == AssistantPhase::Reasoning {
                        anyhow::ensure!(block == &complete_reasoning_block(), "private block changed");
                        reasoning=reasoning.saturating_add(1);
                    }
                    if matches!(&agent.payload,echo_agent::agent::AgentEvent::ToolResult {call_id,name,result} if call_id=="pressure-original-read" && name=="read_file" && result.success && result.output.contains("PRESSURE_REAL_FILE")) {tool_results=tool_results.saturating_add(1);}
                }
            }
            read_batches=read_batches.saturating_add(1);
            if reader.position() == before { break; }
        }
        persistence.phase("reader-return",json!({"read_batches":read_batches,
            "through":reader.position().to_string(),"reasoning":reasoning,"tool_results":tool_results}));
        anyhow::ensure!(reasoning == 1, "expected one complete private block: {reasoning}");
        anyhow::ensure!(reasoning_yielded.load(Ordering::SeqCst) == 5000, "original producer stream incomplete");
        anyhow::ensure!(tool_results==1,"held HTTP prevented the real original tool result or duplicated it: {tool_results}");
        gate.release.notify_one();
        persistence.phase("gate-release",json!({}));
        persistence.phase("http-wait-enter",json!({}));
        let second = completed_network_input(&state, &provider, "pressure-next", 1).await?;
        let http_counts={let seen=provider.observed.borrow();
            (seen.send_requests,seen.sends.len(),seen.business_reply_count())};
        persistence.phase("http-complete",json!({"send_requests":http_counts.0,
            "accepted":http_counts.1,"business_replies":http_counts.2}));
        anyhow::ensure!(second.receipt.drained, "next original input was not drained");
        let texts: Vec<_> = provider.observed.borrow().sends.iter().filter_map(|request| request.pointer("/msg/item_list/0/text_item/text").and_then(Value::as_str).map(ToString::to_string)).collect();
        anyhow::ensure!(texts.iter().all(|text| !text.contains("private") && !text.contains("consumer closed") && !text.contains("PRESSURE_REAL_FILE") && !text.contains("[tool:")), "internal events reached IM");
        persistence.phase("stop-enter",json!({}));
        control_original(&channels, &state, ChannelControlAction::Stop).await?;
        persistence.phase("stop-return",json!({}));
        Ok::<_, anyhow::Error>((reasoning,tool_results))
    }.await;
    persistence.phase(
        "observed-return",
        json!({"result":if observed.is_ok(){"ok"}else{"error"}}),
    );
    // Immediate snapshot performs no SQL, flush or source hydration. It is
    // taken at the original outcome boundary before diagnostic work/cleanup.
    #[cfg(feature = "test-utils")]
    eprintln!(
        "PRESSURE_STREAM_WRITES:{}",
        serde_json::to_string(
            &serde_json::json!({"outcome":if observed.is_ok(){"success"}else{"failure"},"elapsed_ms":started.elapsed().as_millis(),
        "input_polls":input_polls.load(Ordering::SeqCst),"producer_reasoning":reasoning_yielded.load(Ordering::SeqCst),
        "first_reasoning_ns":first_reasoning_ns.load(Ordering::SeqCst),"last_reasoning_ns":last_reasoning_ns.load(Ordering::SeqCst),"writes":stream_writes.snapshot()})
        )?
    );
    if let Err(error) = &observed {
        eprintln!(
            "PRESSURE_ORIGINAL_FAILURE:{error:?}; model_calls={}",
            mock.call_count()
        );
        let (inputs, complete) = state.storage.chat_events.channel_input_bindings().await?;
        for input in inputs {
            let snapshot_head=pressure_runtime.business_database().read_blocking(None,|connection| {
                let position:Vec<u8>=connection.query_row("SELECT position FROM echo_product_chat_change WHERE workspace_id=?1 AND conversation_id=?2 ORDER BY position DESC LIMIT 1",
                    echo_agent::sqlite::rusqlite::params![input.receipt.identity.address.workspace_id,input.receipt.identity.address.conversation_id],|row|row.get(0))
                    .map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                echo_agent::sqlite::decode_sequence(&position)
            })?;
            let mut full = pressure_log.channel_reader_after(
                &input.receipt.identity.address.workspace_id,
                Some(&input.receipt.identity.address.conversation_id),
                input
                    .receipt
                    .turn_id
                    .as_deref()
                    .unwrap_or(&input.receipt.identity.input_id),
                0,
            )?;
            let mut full_count = 0usize;
            let mut full_reasoning = 0usize;
            let mut source_hash = sha2::Sha256::new();
            let mut batches = 0usize;
            loop {
                let before = full.position();
                for event in full.read_batch_through(snapshot_head)? {
                    full_count += 1;
                    if matches!(&event.payload,crate::chat_driver::ChatDriverEvent::Agent(agent) if matches!(&agent.payload,echo_agent::agent::AgentEvent::AssistantMessage{block}if block.phase==AssistantPhase::Reasoning))
                    {
                        full_reasoning += 1;
                    }
                    source_hash.update(echo_agent::utils::canonical_json::canonical_json_bytes(
                        &event,
                    )?);
                }
                batches += 1;
                if full.position() == before || full.position() >= snapshot_head {
                    break;
                }
            }
            let current = pressure_log
                .observed_channel_input(input.receipt.identity.clone())
                .await?;
            let tasks = pressure_runtime.task_runtime();
            let run=input.task_target.as_ref().zip(tasks.as_ref())
                .map(|(target,tasks)|serde_json::json!({"run_id":target.run_id,"active":tasks.is_run_active(&target.run_id),"status":tasks.get_run(&target.run_id).map(|run|run.map(|run|run.status.as_str().to_string())).map_err(|error|error.to_string())}));
            eprintln!(
                "PRESSURE_RETAINED_SOURCE:{}",
                serde_json::to_string(
                    &serde_json::json!({"read_batches":batches,"events":full_count,"reasoning":full_reasoning,
                "snapshot_head":snapshot_head,"through":full.position(),"canonical_source_sha256":hex::encode(source_hash.finalize()),"current_receipt":current.receipt,"task":run})
                )?
            );
            let replay = state.storage.chat_events.replay(
                &input.receipt.identity.address.workspace_id,
                Some(&input.receipt.identity.address.conversation_id),
                input
                    .receipt
                    .turn_id
                    .as_deref()
                    .unwrap_or(&input.receipt.identity.input_id),
                0,
            )?;
            let mut classes = std::collections::BTreeMap::<String, usize>::new();
            for event in replay.events {
                let class = match event.payload {
                    crate::chat_driver::ChatDriverEvent::Agent(agent) => match agent.payload {
                        echo_agent::agent::AgentEvent::AssistantMessage { block } => format!(
                            "agent:{:?}:own={}",
                            block.phase,
                            Some(event.root_turn_id.as_str()) == input.receipt.turn_id.as_deref()
                        ),
                        echo_agent::agent::AgentEvent::Error {
                            source, message, ..
                        } => {
                            eprintln!(
                                "PRESSURE_ORIGINAL_RUNTIME_ERROR:{source}:{}",
                                message.chars().take(500).collect::<String>()
                            );
                            "agent:error".into()
                        }
                        echo_agent::agent::AgentEvent::ToolResult { name, result, .. }
                            if !result.success =>
                        {
                            eprintln!(
                                "PRESSURE_ORIGINAL_TOOL_ERROR:{name}:{}",
                                result
                                    .error
                                    .as_deref()
                                    .unwrap_or(&result.output)
                                    .chars()
                                    .take(500)
                                    .collect::<String>()
                            );
                            "agent:tool-failure".into()
                        }
                        echo_agent::agent::AgentEvent::FinalAnswer(_) => "agent:confirmed".into(),
                        _ => "agent:other".into(),
                    },
                    crate::chat_driver::ChatDriverEvent::Execution(_) => "execution".into(),
                    crate::chat_driver::ChatDriverEvent::ChannelDelivery(fact) => {
                        format!("delivery:{:?}", std::mem::discriminant(fact.as_ref()))
                    }
                    _ => "other".into(),
                };
                *classes.entry(class).or_default() += 1;
            }
            eprintln!(
                "PRESSURE_ORIGINAL_INPUT:complete={complete}; phase={:?}; outcome={:?}; reason={:?}; classes={classes:?}",
                input.receipt.phase, input.receipt.outcome, input.receipt.reason
            );
        }
    }
    // The channel already stopped. Sample the captured owner before application
    // shutdown can remove its WAL/SHM and the temporary directory is dropped.
    let space = observed.is_ok().then(|| {
        let database = pressure_runtime.business_database();
        sqlite_performance_space::measure(
            &database,
            temporary.path(),
            &pressure_runtime.uploads_dir(),
            &pressure_runtime.artifact_config().root_dir,
            Some(&source_file),
            None,
        )
    });
    model_gate_cancel.cancel();
    gate.release.notify_one();
    let settled = lifecycle
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    let actual = provider.close().await;
    let (reasoning, tool_results) = observed?;
    let actual = actual?;
    anyhow::ensure!(
        settled.is_clean(),
        "original lifecycle did not settle: {:?}",
        settled
    );
    let space =
        space.ok_or_else(|| anyhow::anyhow!("missing successful pressure space sample"))??;
    eprintln!(
        "PRESSURE_SPACE:{}",
        json!({"observation_point":"after_channel_stop_before_application_shutdown","space":space})
    );
    eprintln!(
        "PRESSURE_TOTAL:{}",
        json!({"preparation_us":preparation_us,"child_case_total_us":case_started.elapsed().as_micros().to_string()})
    );
    emit(
        serde_json::json!({"phase":"public-delivery-pressure", "model_calls":mock.call_count(), "original_reasoning_events":reasoning_yielded.load(Ordering::SeqCst), "saved_reasoning_blocks":reasoning, "actual_tool_results":tool_results, "real_http_send_requests":actual.send_requests}),
    )?;
    Ok(())
}

// Functional completeness has its own process watchdog. The mixed held-HTTP
// scenario above and its original 15/10/20-second budgets remain independent.
const CORRECTNESS_CHILD_WATCHDOG_SECONDS: u64 = 120;
const CORRECTNESS_FIRST: &str = "functional-5000-first";
const CORRECTNESS_NEXT: &str = "functional-5000-next";

fn correctness_reasoning_block(sequence: u64) -> echo_agent::agent::AssistantMessageBlock {
    echo_agent::agent::AssistantMessageBlock {
        provider_source: None,
        block_id: "original-reasoning".into(),
        request_id: "pressure-final-request".into(),
        sequence,
        phase: echo_agent::agent::AssistantPhase::Reasoning,
        delta: "private".into(),
        complete: sequence == 5001,
        provider: None,
        reasoning: None,
    }
}

fn complete_reasoning_block() -> echo_agent::agent::AssistantMessageBlock {
    echo_agent::agent::AssistantMessageBlock {
        complete: true,
        delta: "private".repeat(5000),
        ..correctness_reasoning_block(2)
    }
}

// Hash the original chunks at the model boundary before the Agent merges them.
// The cold reader independently checks the full saved block and source digest.
struct ObservedReasoning {
    model: Arc<echo_agent::testing::MockLlmClient>,
    observed: Arc<std::sync::Mutex<(u64, sha2::Sha256)>>,
}
impl echo_agent::llm::LlmClient for ObservedReasoning {
    fn chat(
        &self,
        request: echo_agent::llm::ChatRequest,
    ) -> futures::future::BoxFuture<'_, echo_agent::error::Result<echo_agent::llm::ChatResponse>>
    {
        self.model.chat(request)
    }
    fn chat_stream(
        &self,
        request: echo_agent::llm::ChatRequest,
    ) -> futures::future::BoxFuture<
        '_,
        echo_agent::error::Result<
            futures::stream::BoxStream<
                'static,
                echo_agent::error::Result<echo_agent::llm::ChatChunk>,
            >,
        >,
    > {
        use futures::StreamExt as _;
        use sha2::Digest as _;
        Box::pin(async move {
            let observed = self.observed.clone();
            Ok(self
                .model
                .chat_stream(request)
                .await?
                .map(move |chunk| {
                    let chunk = chunk?;
                    for block in chunk
                        .delta
                        .assistant_blocks
                        .iter()
                        .flatten()
                        .filter(|block| block.phase == echo_agent::agent::AssistantPhase::Reasoning)
                    {
                        let mut state = observed.lock().unwrap_or_else(|err| err.into_inner());
                        state.0 += 1;
                        assert_eq!(block, &correctness_reasoning_block(state.0 + 1));
                        state
                            .1
                            .update(echo_agent::utils::canonical_json::canonical_json_bytes(
                                block,
                            )?);
                    }
                    Ok(chunk)
                })
                .boxed())
        })
    }
    fn model_name(&self) -> &str {
        self.model.model_name()
    }
}

fn correctness_model(
    source_file: &Path,
) -> anyhow::Result<Arc<echo_agent::testing::MockLlmClient>> {
    use echo_agent::agent::{AssistantMessageBlock, AssistantPhase};
    use echo_agent::llm::types::DeltaMessage;
    use echo_agent::testing::{MockLlmClient, StreamChunk};
    let progress = vec![
        StreamChunk::Delta(Box::new(DeltaMessage {
            assistant_blocks: Some(vec![AssistantMessageBlock {
                provider_source: None,
                block_id: "original-1".into(),
                request_id: "progress-request".into(),
                sequence: 1,
                phase: AssistantPhase::Commentary,
                delta: format!("{LONG_REPLY_PREFIX}公开进度。"),
                complete: true,
                provider: None,
                reasoning: None,
            }]),
            ..Default::default()
        })),
        StreamChunk::Terminal {
            finish_reason: Some("continue".into()),
            usage: None,
        },
    ];
    let mut chunks = (2..=5001)
        .map(|sequence| {
            StreamChunk::Delta(Box::new(DeltaMessage {
                assistant_blocks: Some(vec![correctness_reasoning_block(sequence)]),
                ..Default::default()
            }))
        })
        .collect::<Vec<_>>();
    chunks.push(StreamChunk::Delta(Box::new(DeltaMessage {
        tool_calls: Some(vec![serde_json::from_value(json!({"index":0,
            "id":"pressure-original-read","type":"function","function":{
                "name":"read_file","arguments":json!({"path":source_file}).to_string()}}))?]),
        ..Default::default()
    })));
    chunks.push(StreamChunk::Terminal {
        finish_reason: Some("tool_calls".into()),
        usage: None,
    });
    let routing = r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#;
    Ok(Arc::new(
        MockLlmClient::new()
            .with_response(routing)
            .with_stream_script(progress)
            .then_tool_call(
                "discover-pressure-read",
                "tool_search",
                r#"{"query":"read_file"}"#,
            )
            .with_stream_script(chunks)
            .with_response("first confirmed answer")
            .with_responses([routing, BUSINESS_REPLY]),
    ))
}

// Same original terminal predicate, without borrowing a timed performance
// helper. The dedicated parent watchdog bounds this whole correctness child.
async fn correctness_completed_input(
    state: &AppState,
    provider: &LocalProvider,
    account: &WeixinAccountConfig,
    provider_id: &str,
    reply: &str,
) -> anyhow::Result<ConversationInputProjection> {
    use crate::conversation_input::{ConversationInputOutcome, ConversationInputPhase};
    let target =
        echo_agent::channels::weixin::encode_target(&account.account_id, &account.user_id)?;
    let conversation = AppChannelMessageHandler::conversation_id("weixin", &target, &target);
    let address = crate::conversation_input::ConversationInputAddress {
        workspace_id: "global".into(),
        conversation_id: conversation,
    };
    let external = serde_json::to_string(&(
        "weixin",
        &account.account_id,
        &account.generation,
        &account.user_id,
        provider_id,
    ))?;
    let id = crate::conversation_input::stable_scoped_input_id(
        &address,
        crate::conversation_input::ConversationInputSource::Channel,
        &external,
    )?;
    let runtime = state.workspace_access().global_chat_runtime();
    let log = runtime.chat_events();
    let tasks = runtime
        .task_runtime()
        .ok_or_else(|| anyhow::anyhow!("original Task owner absent"))?;
    loop {
        if let Some(input) = log.channel_input_by_id(&address, &id).await?
            && input.receipt.phase == ConversationInputPhase::TurnSettled
        {
            anyhow::ensure!(
                input.receipt.outcome == Some(ConversationInputOutcome::Completed),
                "original functional execution failed: {:?}",
                input.receipt
            );
            let target = input
                .task_target
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("original Task target absent"))?;
            let run = tasks
                .get_run(&target.run_id)?
                .ok_or_else(|| anyhow::anyhow!("original Task run absent"))?;
            let replies = provider
                .observed
                .borrow()
                .sends
                .iter()
                .filter(|request| {
                    request
                        .pointer("/msg/item_list/0/text_item/text")
                        .and_then(Value::as_str)
                        == Some(reply)
                })
                .count();
            if input.receipt.drained
                && run.status == crate::tasks::task_runtime::TaskRunStatus::Completed
                && !tasks.is_run_active(&target.run_id)
                && replies == 1
            {
                return Ok(input);
            }
        }
        tokio::task::yield_now().await;
    }
}

async fn correctness_durable_witness(
    runtime: &crate::state::ScopedChatRuntime,
    source_file: &Path,
    through: Option<u64>,
) -> anyhow::Result<Value> {
    use crate::conversation_input::{
        ConversationInputFact, ConversationInputOutcome, ConversationInputPhase,
    };
    use echo_agent::agent::{AgentEvent, AssistantPhase};
    use sha2::Digest as _;
    let log = runtime.chat_events();
    let database = runtime.business_database();
    let (inputs, complete) = log.channel_input_bindings().await?;
    anyhow::ensure!(
        complete && inputs.len() == 2,
        "expected exactly two original functional inputs"
    );
    let mut inputs = inputs;
    inputs.sort_by_key(|input| {
        input
            .payload
            .channel_binding
            .as_ref()
            .map(|binding| binding.provider_message_id.clone())
            .unwrap_or_default()
    });
    let head =
        database
            .read_blocking(None, |connection| {
                let value: Option<Vec<u8>> = connection.query_row(
            "SELECT MAX(position) FROM echo_product_chat_change WHERE workspace_id='global'",
            [], |row| row.get(0),
        ).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
                value
                    .as_deref()
                    .map(echo_agent::sqlite::decode_sequence)
                    .transpose()
            })?
            .ok_or_else(|| anyhow::anyhow!("original source head absent"))?;
    let through = through.unwrap_or(head);
    anyhow::ensure!(
        head == through,
        "completed cold restart appended new original source facts"
    );
    let tools = runtime.tool_executions();
    anyhow::ensure!(
        tools.database_id()? == database.database_id(),
        "Tool rows crossed physical SQL owner"
    );
    anyhow::ensure!(
        log.sqlite_database()?.database_id() == database.database_id(),
        "Chat rows crossed SQL owner"
    );
    let all_tools = tools.checked_summaries_for_conversation(
        "global",
        &inputs[0].receipt.identity.address.conversation_id,
    )?;
    let tool_rows_sha256 = hex::encode(sha2::Sha256::digest(
        echo_agent::utils::canonical_json::canonical_json_bytes(&all_tools)?,
    ));
    let tasks = runtime
        .task_runtime()
        .ok_or_else(|| anyhow::anyhow!("Task owner absent"))?;
    let mut roots = Vec::new();
    let expected_reasoning = hex::encode(sha2::Sha256::digest(
        echo_agent::utils::canonical_json::canonical_json_bytes(&complete_reasoning_block())?,
    ));
    for input in &inputs {
        let binding = input
            .payload
            .channel_binding
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("original input binding absent"))?;
        anyhow::ensure!(
            [CORRECTNESS_FIRST, CORRECTNESS_NEXT].contains(&binding.provider_message_id.as_str()),
            "unexpected original input namespace"
        );
        anyhow::ensure!(
            input.receipt.phase == ConversationInputPhase::TurnSettled
                && input.receipt.outcome == Some(ConversationInputOutcome::Completed)
                && input.receipt.drained
                && input.receipt.attempt == Some(1),
            "original input did not settle once"
        );
        let target = input
            .task_target
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Task target absent"))?;
        let run = tasks
            .get_run(&target.run_id)?
            .ok_or_else(|| anyhow::anyhow!("original run absent"))?;
        anyhow::ensure!(
            run.status == crate::tasks::task_runtime::TaskRunStatus::Completed
                && !tasks.is_run_active(&target.run_id)
                && run.workspace_id == "global"
                && run.conversation_id == input.receipt.identity.address.conversation_id,
            "original Task has not physically settled in its input scope"
        );
        let root = input
            .receipt
            .turn_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("root absent"))?;
        let mut reader = log.channel_reader_after(
            "global",
            Some(&input.receipt.identity.address.conversation_id),
            root,
            0,
        )?;
        let mut source_hash = sha2::Sha256::new();
        let mut reasoning_hash = sha2::Sha256::new();
        let (
            mut persisted,
            mut claims,
            mut settlements,
            mut reasoning,
            mut tool_calls,
            mut tool_results,
        ) = (0, 0, 0, 0_u64, 0, 0);
        let mut tool_owner = None;
        loop {
            let before = reader.position();
            for event in reader.read_batch_through(through)? {
                anyhow::ensure!(
                    event.workspace_id == "global"
                        && event.conversation_id.as_deref()
                            == Some(input.receipt.identity.address.conversation_id.as_str())
                        && event.root_turn_id == root,
                    "source reader crossed original root/scope"
                );
                source_hash.update(echo_agent::utils::canonical_json::canonical_json_bytes(
                    &event,
                )?);
                if let crate::chat_driver::ChatDriverEvent::Agent(agent) = &event.payload {
                    match &agent.payload {
                        AgentEvent::AssistantMessage { block }
                            if block.phase == AssistantPhase::Reasoning =>
                        {
                            reasoning += 1;
                            anyhow::ensure!(
                                binding.provider_message_id == CORRECTNESS_FIRST
                                    && serde_json::to_value(block)?
                                        == serde_json::to_value(complete_reasoning_block())?,
                                "original reasoning sequence/value/None/complete fields changed"
                            );
                            reasoning_hash.update(
                                echo_agent::utils::canonical_json::canonical_json_bytes(block)?,
                            );
                        }
                        AgentEvent::ToolCall {
                            call_id,
                            invocation,
                        } if call_id == "pressure-original-read" => {
                            tool_calls += 1;
                            anyhow::ensure!(
                                invocation.name == "read_file"
                                    && invocation.args.get("path") == Some(&json!(source_file)),
                                "actual original read_file invocation changed"
                            );
                            tool_owner = Some(crate::tool_execution::ToolExecutionOwner::Chat {
                                message_id: event.message_id.clone(),
                            });
                        }
                        AgentEvent::ToolResult {
                            call_id,
                            name,
                            result,
                        } if call_id == "pressure-original-read" => {
                            tool_results += 1;
                            anyhow::ensure!(
                                name == "read_file"
                                    && result.success
                                    && result.output.contains("PRESSURE_REAL_FILE"),
                                "original file tool did not read the real fixture file"
                            );
                        }
                        AgentEvent::Error { .. } => {
                            anyhow::bail!("original functional Agent emitted a runtime failure")
                        }
                        _ => {}
                    }
                }
            }
            if reader.position() == before {
                break;
            }
        }
        // Input lifecycle facts have their own original input-id root, while
        // Agent events use the actual turn root. Read both bounded prefixes.
        let mut input_reader = log.channel_reader_after(
            "global",
            Some(&input.receipt.identity.address.conversation_id),
            &input.receipt.identity.input_id,
            0,
        )?;
        let mut input_hash = sha2::Sha256::new();
        loop {
            let before = input_reader.position();
            for event in input_reader.read_batch_through(through)? {
                input_hash.update(echo_agent::utils::canonical_json::canonical_json_bytes(
                    &event,
                )?);
                if let crate::chat_driver::ChatDriverEvent::InputLifecycle(fact) = &event.payload
                    && fact.identity() == &input.receipt.identity
                {
                    match fact.as_ref() {
                        ConversationInputFact::Persisted { .. } => persisted += 1,
                        ConversationInputFact::AttemptStarted { .. } => claims += 1,
                        ConversationInputFact::TurnSettled { .. } => settlements += 1,
                        _ => {}
                    }
                }
            }
            if input_reader.position() == before {
                break;
            }
        }
        anyhow::ensure!(
            reader.position() == through && (persisted, claims, settlements) == (1, 1, 1),
            "full source omitted or repeated an original DATA/claim/settlement"
        );
        let tool = if binding.provider_message_id == CORRECTNESS_FIRST {
            anyhow::ensure!(
                reasoning == 1 && tool_calls == 1 && tool_results == 1,
                "complete reasoning block or original tool events incomplete or duplicated: {reasoning}/{tool_calls}/{tool_results}"
            );
            anyhow::ensure!(
                hex::encode(reasoning_hash.finalize()) == expected_reasoning,
                "original reasoning canonical payload SHA changed"
            );
            let owner =
                tool_owner.ok_or_else(|| anyhow::anyhow!("original tool source owner absent"))?;
            let summaries = tools.checked_summaries_for_conversation(
                "global",
                &input.receipt.identity.address.conversation_id,
            )?;
            anyhow::ensure!(
                summaries
                    .iter()
                    .filter(|summary| summary.call_id == "pressure-original-read")
                    .count()
                    == 1,
                "SQL authority duplicated the real file invocation"
            );
            let summary = tools
                .checked_summary_for("global", &owner, "pressure-original-read")?
                .ok_or_else(|| anyhow::anyhow!("original checked Tool SQL row absent"))?;
            anyhow::ensure!(
                summary.status == crate::tool_execution::ToolExecutionStatus::Succeeded
                    && summary.database_id == database.database_id(),
                "Tool result did not settle in original SQL owner"
            );
            let detail = tools.detail_manifest("global", &summary.detail_ref)?;
            anyhow::ensure!(
                detail.invocation.name == "read_file"
                    && detail.result.as_ref().is_some_and(
                        |result| result.success && result.output.contains("PRESSURE_REAL_FILE")
                    ),
                "canonical Tool SQL body lost the original file result"
            );
            json!({"summary":summary,"canonical_sha256":hex::encode(sha2::Sha256::digest(
                echo_agent::utils::canonical_json::canonical_json_bytes(&detail)?))})
        } else {
            anyhow::ensure!(
                (reasoning, tool_calls, tool_results) == (0, 0, 0),
                "next execution repeated the original file work"
            );
            Value::Null
        };
        roots.push(json!({"provider":binding.provider_message_id,"input":input,
            "task_status":run.status,"source_prefix_sha256":hex::encode(source_hash.finalize()),
            "input_prefix_sha256":hex::encode(input_hash.finalize()),
            "reasoning_events":reasoning,"file_tool_calls":tool_calls,"file_tool_results":tool_results,"tool":tool}));
    }
    Ok(
        json!({"database_id":database.database_id(),"through":through.to_string(),"roots":roots,
        "tool_rows":all_tools.len(),"tool_rows_sha256":tool_rows_sha256}),
    )
}

fn correctness_verify_network(seen: &Observed, produce: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        seen.protocol_errors == 0,
        "functional original HTTP protocol mismatch"
    );
    if produce {
        let safe = [
            format!("{LONG_REPLY_PREFIX}公开进度。"),
            "first confirmed answer".into(),
            BUSINESS_REPLY.into(),
        ];
        anyhow::ensure!(
            seen.send_requests == 3 && seen.sends.len() == 3 && seen.business_reply_count() == 1,
            "normal original HTTP did not accept exactly the three public messages"
        );
        let mut clients = std::collections::HashSet::new();
        for request in &seen.sends {
            let text = request
                .pointer("/msg/item_list/0/text_item/text")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("original HTTP text absent"))?;
            anyhow::ensure!(
                safe.iter().any(|value| value == text)
                    && !text.contains("private")
                    && !text.contains("PRESSURE_REAL_FILE")
                    && !text.contains("[tool:"),
                "internal source leaked to IM"
            );
            let client = request
                .pointer("/msg/client_id")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("original HTTP client identity absent"))?;
            anyhow::ensure!(
                clients.insert(client),
                "original client identity sent more than once"
            );
        }
    } else {
        anyhow::ensure!(
            seen.polls > 0 && seen.send_requests == 0 && seen.sends.is_empty(),
            "completed cold Ready replayed an external send"
        );
    }
    Ok(())
}

async fn five_thousand_correctness_case(root: PathBuf, produce: bool) -> anyhow::Result<()> {
    let source_file = root.join("product-data/pressure-source.txt");
    let account = account("functional-5000");
    let pages = Arc::new(Pages {
        admitted_pages: std::sync::atomic::AtomicUsize::new(1),
        peer_overrides: Default::default(),
        text_overrides: Default::default(),
        messages: vec![
            (CORRECTNESS_FIRST.into(), "first original request".into()),
            (CORRECTNESS_FIRST.into(), "first original request".into()),
            (CORRECTNESS_NEXT.into(), "next original request".into()),
        ],
    });
    let provider =
        LocalProvider::start_with_pages(account.clone(), None, produce.then(|| pages.clone()))
            .await?;
    let model = if produce {
        correctness_model(&source_file)?
    } else {
        Arc::new(echo_agent::testing::MockLlmClient::new())
    };
    use sha2::Digest as _;
    let observed_blocks = Arc::new(std::sync::Mutex::new((0, sha2::Sha256::new())));
    let (mut lifecycle, state) = application(
        &root,
        Arc::new(ObservedReasoning {
            model: model.clone(),
            observed: observed_blocks.clone(),
        }),
    )
    .await?;
    if produce {
        std::fs::write(&source_file, "PRESSURE_REAL_FILE")?;
    }
    let mut runtime = ChannelRuntime::from_state(Arc::downgrade(&state));
    runtime.weixin_fixture_address = Some(provider.address);
    let channels = Arc::new(runtime);
    lifecycle.bind_channel_runtime(channels.clone());
    let observed = async {
        let revision = state.config.configuration_snapshot().await.1;
        let saved = account.clone();
        state
            .models().update_channels_config_owned(revision, move |config| {
                config.weixin.enabled = true;
                config.weixin.account = Some(saved);
                Ok(())
            })
            .await?;
        control_original(&channels, &state, ChannelControlAction::Start).await?;
        let handle = channels
            .handle("weixin")
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("original channel absent"))?;
        let mut ready = handle
            .transport_status()
            .await
            .receiver
            .ok_or_else(|| anyhow::anyhow!("original authenticated poll watch absent"))?;
        loop {
            let valid = {
                let value = ready.borrow_and_update();
                value.phase == ChannelTransportPhase::Ready
                    && value.evidence == Some(ChannelTransportEvidence::WeixinAuthenticatedPoll)
            };
            if valid {
                break;
            }
            ready.changed().await?;
        }
        if produce {
            correctness_completed_input(
                &state,
                &provider,
                &account,
                CORRECTNESS_FIRST,
                "first confirmed answer",
            )
            .await?;
            pages.admitted_pages.store(3, Ordering::SeqCst);
            correctness_completed_input(
                &state,
                &provider,
                &account,
                CORRECTNESS_NEXT,
                BUSINESS_REPLY,
            )
            .await?;
        }
        if produce {
            let mut expected_reasoning = sha2::Sha256::new();
            for sequence in 2..=5001 {
                expected_reasoning.update(echo_agent::utils::canonical_json::canonical_json_bytes(
                    &correctness_reasoning_block(sequence),
                )?);
            }
            let expected_reasoning = hex::encode(expected_reasoning.finalize());
            let raw = observed_blocks
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            anyhow::ensure!(
                raw.0 == 5000 && hex::encode(raw.1.clone().finalize()) == expected_reasoning,
                "original reasoning stream length or SHA changed"
            );
        }
        let coordinator = channels
            .coordinators
            .lock()
            .map_err(|_| anyhow::anyhow!("original coordinator lock"))?
            .get("weixin")
            .and_then(|owners| owners.last())
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("original coordinator absent"))?;
        while coordinator
            .has_pending_service_work()
            .map_err(anyhow::Error::msg)?
        {
            tokio::task::yield_now().await;
        }
        anyhow::ensure!(
            model.call_count() == if produce { 7 } else { 0 },
            "functional producer or cold recovery model count changed"
        );
        let through = std::env::var("EKO_A2_CORRECTNESS_THROUGH")
            .ok()
            .map(|value| value.parse::<u64>())
            .transpose()?;
        let witness =
            correctness_durable_witness(&state.workspace_access().global_chat_runtime(), &source_file, through)
                .await?;
        let seen = provider.observed.borrow().clone();
        correctness_verify_network(&seen, produce)?;
        control_original(&channels, &state, ChannelControlAction::Stop).await?;
        Ok::<_, anyhow::Error>(witness)
    }
    .await;
    let settled = lifecycle
        .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    let network = provider.close().await;
    let witness = observed?;
    anyhow::ensure!(
        settled.is_clean(),
        "functional original lifecycle unsettled: {settled:?}"
    );
    let network = network?;
    correctness_verify_network(&network, produce)?;
    emit(
        json!({"phase":if produce{"functional-5000-produce"}else{"functional-5000-reopen"},
        "qualification":"functional_correctness_only","performance_qualified":false,
        "held_http_mixed_qualified":false,"model_calls":model.call_count(),
        "real_http_send_requests":network.send_requests,"durable_witness":witness}),
    )?;
    Ok(())
}

async fn correctness_child(
    root: &Path,
    produce: bool,
    index: usize,
    through: Option<&str>,
) -> anyhow::Result<Value> {
    use sha2::Digest as _;
    use std::io::Write as _;
    let phase = if produce {
        "functional-5000-produce"
    } else {
        "functional-5000-reopen"
    };
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args(["--exact", CHILD_TEST, "--nocapture", "--test-threads=1"])
        .env("EKO_DATA_DIR", root.join("child-user-data"))
        .env("EKO_WEIXIN_A2_ROOT", root)
        .env("EKO_WEIXIN_A2_PHASE", phase)
        .env_remove("EKO_A2_CORRECTNESS_THROUGH")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(through) = through {
        command.env("EKO_A2_CORRECTNESS_THROUGH", through);
    }
    let mut child = command.spawn()?;
    let pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("functional child stdout absent"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("functional child stderr absent"))?;
    let read = |stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut bytes = Vec::new();
            stream.take(4 * 1024 * 1024).read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        })
    };
    let out = read(Box::new(stdout));
    let err = read(Box::new(stderr));
    let (status, timed_out, kill_error) = match tokio::time::timeout(
        Duration::from_secs(CORRECTNESS_CHILD_WATCHDOG_SECONDS),
        child.wait(),
    )
    .await
    {
        Ok(status) => (status, false, None),
        Err(_) => {
            let error = child.start_kill().err().map(|error| error.to_string());
            (child.wait().await, true, error)
        }
    };
    let out = out.await;
    let err = err.await;
    let stdout = out??;
    let stderr = err??;
    let status = status?;
    for (suffix, bytes) in [("stdout", &stdout), ("stderr", &stderr)] {
        let path = root.join(format!("correctness-child-{index}.{suffix}.raw"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(bytes)?;
    }
    let receipt = json!({"class":"functional_correctness_only","phase":phase,"pid":pid,"exit":status.code(),
        "timed_out":timed_out,"kill_error":kill_error,"watchdog_seconds":CORRECTNESS_CHILD_WATCHDOG_SECONDS,
        "stdout_bytes":stdout.len(),"stdout_sha256":hex::encode(sha2::Sha256::digest(&stdout)),
        "stderr_bytes":stderr.len(),"stderr_sha256":hex::encode(sha2::Sha256::digest(&stderr))});
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(format!("correctness-child-{index}.receipt.json")))?;
    file.write_all(serde_json::to_string_pretty(&receipt)?.as_bytes())?;
    eprintln!("A2_CORRECTNESS_CHILD:{receipt}");
    anyhow::ensure!(
        !timed_out && status.success(),
        "functional child {phase} failed; retained root={} stderr={}",
        root.display(),
        String::from_utf8_lossy(&stderr)
    );
    anyhow::ensure!(
        stdout.len() < 4 * 1024 * 1024 && stderr.len() < 4 * 1024 * 1024,
        "functional child evidence cap reached"
    );
    let value = std::str::from_utf8(&stdout)?
        .lines()
        .find_map(|line| line.strip_prefix("A2_CONSUMER_RECEIPT:"))
        .ok_or_else(|| anyhow::anyhow!("functional child produced no original receipt"))?;
    Ok(serde_json::from_str(value)?)
}

#[tokio::test]
async fn five_thousand_native_events_survive_completed_cold_restarts_once() -> anyhow::Result<()> {
    use sha2::Digest as _;
    // Keep this synthetic fixture and exact child raw/receipts after success
    // and failure; the coordinator archives them with the actual source/binary.
    let root = tempfile::Builder::new()
        .prefix("echo-a2-5000-correctness-")
        .tempdir()?
        .keep();
    eprintln!("A2_CORRECTNESS_ROOT:{}", root.display());
    let produced = correctness_child(&root, true, 0, None).await?;
    anyhow::ensure!(
        produced["model_calls"] == json!(7),
        "functional first boot model count changed"
    );
    let witness = produced
        .get("durable_witness")
        .ok_or_else(|| anyhow::anyhow!("functional source witness absent"))?;
    let through = witness
        .get("through")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("frozen source bound absent"))?;
    for index in 1..=2 {
        let cold = correctness_child(&root, false, index, Some(through)).await?;
        anyhow::ensure!(
            cold["model_calls"] == json!(0) && cold["real_http_send_requests"] == json!(0),
            "completed cold recovery repeated work"
        );
        anyhow::ensure!(
            cold.get("durable_witness") == Some(witness),
            "cold current/Tool ref/source prefix SHA changed"
        );
    }
    eprintln!(
        "A2_CORRECTNESS_QUALIFICATION:{}",
        json!({"class":"functional_correctness_only",
        "reasoning_events":5000,"cold_processes":2,"original_model_calls":7,"performance_qualified":false,
        "original_mixed_budgets_qualified":false,"source_sha256":hex::encode(sha2::Sha256::digest(
            include_bytes!("weixin_a2_consumer_tests.rs")))})
    );
    Ok(())
}

#[tokio::test]
async fn real_http_backlog_keeps_5000_events_and_next_execution_alive() -> anyhow::Result<()> {
    let temporary = tempfile::tempdir()?;
    let (receipt, parent_provider) = child(
        temporary.path(),
        "public-pressure",
        "public-delivery-pressure",
        9,
        CHILD_TEST,
    )
    .await?;
    anyhow::ensure!(
        receipt
            .get("original_reasoning_events")
            .and_then(Value::as_u64)
            .is_some_and(|count| count >= 5000),
        "missing pressure proof"
    );
    anyhow::ensure!(
        parent_provider.send_requests == 0,
        "isolated pressure case used unrelated parent provider"
    );
    anyhow::ensure!(
        receipt.get("actual_tool_results").and_then(Value::as_u64) == Some(1),
        "missing original tool-result proof"
    );
    Ok(())
}

#[tokio::test]
async fn p1_clean_cold_ready_drives_and_sends_once_then_restart_is_quiet() -> anyhow::Result<()> {
    clean_cold_case(CHILD_TEST).await
}

// 保留历史 selector 便于逐项对照；当前故障为未提交 SQL 修改后进程退出。
#[tokio::test]
async fn p2_original_tail_repair_then_second_crash_recovers_once() -> anyhow::Result<()> {
    repaired_twice_case(CHILD_TEST).await
}

// 原“尾帧”场景现验证 SQL 回滚不丢失已确认 attempt，绝不重放外部效果。
#[tokio::test]
async fn n1_confirmed_attempt_survives_torn_tail_without_new_effect() -> anyhow::Result<()> {
    claimed_tail_case(CHILD_TEST).await
}

#[tokio::test]
async fn n2_complete_corruption_isolated_while_independent_input_recovers() -> anyhow::Result<()> {
    corrupt_isolation_case(CHILD_TEST).await
}

async fn queued_peer_no_effect_case(explicit_stop: bool) -> anyhow::Result<()> {
    use crate::channel_delivery::ChannelDeliveryFact as Fact;
    use crate::conversation_input::{ConversationInputOutcome, ConversationInputPhase};
    let temporary = tempfile::tempdir()?;
    let account = account(if explicit_stop {
        "queued-stop"
    } else {
        "queued-shutdown"
    });
    let pages = Arc::new(Pages {
        admitted_pages: std::sync::atomic::AtomicUsize::new(0),
        peer_overrides: Default::default(),
        text_overrides: Default::default(),
        messages: vec![
            (
                "queued-second".into(),
                "original input behind background notification".into(),
            ),
            ("queued-next".into(), "new input after Stop".into()),
        ],
    });
    let (request, mut captured) = tokio::sync::watch::channel(None);
    let gate = Arc::new(HeldSend {
        request,
        release: tokio::sync::Notify::new(),
    });
    let provider = LocalProvider::start_with_send_gate(
        account.clone(),
        None,
        Some(pages.clone()),
        Some(gate.clone()),
    )
    .await?;
    let routing = r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#;
    let llm = Arc::new(echo_agent::testing::MockLlmClient::new().with_responses([
        routing,
        BUSINESS_REPLY,
        routing,
        BUSINESS_REPLY,
    ]));
    let (initial, state) = application(temporary.path(), llm.clone()).await?;
    let mut lifecycle = Some(initial);
    let mut runtime = ChannelRuntime::from_state(Arc::downgrade(&state));
    runtime.weixin_fixture_address = Some(provider.address);
    let channels = Arc::new(runtime);
    if let Some(owner) = lifecycle.as_mut() {
        owner.bind_channel_runtime(channels.clone());
    }
    let mut notification_task = None;
    let mut stop_task = None;
    let mut restarted_owner = None;
    let observed=async {
        let revision=state.config.configuration_snapshot().await.1;let config_account=account.clone();state.models().update_channels_config_owned(revision,move|config|{config.weixin.enabled=true;config.weixin.account=Some(config_account);Ok(())}).await?;
        control_original(&channels,&state,ChannelControlAction::Start).await?;
        let delivery=channels.weixin_delivery_handle(&account.account_id,&account.generation).map_err(anyhow::Error::msg)?;
        let target=echo_agent::channels::weixin::encode_target(&account.account_id,&account.user_id)?;
        notification_task=Some(tokio::spawn(async move {delivery.send_with_context(echo_agent::channels::OutboundMessage::new("weixin",target,echo_agent::channels::ChatType::Direct,format!("{LONG_REPLY_PREFIX}original held background notification")),None,"original-held-notification").await}));
        tokio::time::timeout(Duration::from_secs(10),async {while captured.borrow().is_none(){captured.changed().await?;}Ok::<_,anyhow::Error>(())}).await??;
        pages.admitted_pages.store(1,Ordering::SeqCst);
        let initial=input_projection(&state,"queued-second").await?;
        let second=tokio::time::timeout(Duration::from_secs(10),async {loop {
            let input=state.storage.chat_events.observed_channel_input(initial.receipt.identity.clone()).await?;
            if input.receipt.phase==ConversationInputPhase::TurnSettled && input.receipt.outcome==Some(ConversationInputOutcome::Completed) {
                let root=input.receipt.turn_id.as_deref().ok_or_else(||anyhow::anyhow!("settled root missing"))?;
                let replay=state.storage.chat_events.replay(&input.receipt.identity.address.workspace_id,Some(&input.receipt.identity.address.conversation_id),root,0)?;
                if replay.events.iter().any(|event|event.root_turn_id==root && matches!(&event.payload,crate::chat_driver::ChatDriverEvent::ChannelDelivery(fact) if matches!(fact.as_ref(),Fact::Started {..}))) {break Ok::<_,anyhow::Error>(input);}
            }tokio::task::yield_now().await;
        }}).await??;
        let ids=prepared_client_ids(&state,&second).await?;anyhow::ensure!(ids.len()==1 && llm.call_count()==2 && provider.observed.borrow().send_requests==1 && provider.observed.borrow().sends.is_empty(),"queued input did not finish independently before its actual network admission");
        let coordinator=channels.coordinators.lock().map_err(|_|anyhow::anyhow!("coordinator unavailable"))?.get("weixin").and_then(|owners|owners.last()).cloned().ok_or_else(||anyhow::anyhow!("original coordinator missing"))?;
        let (_,wake)=coordinator.find_session_wake("weixin",&second.receipt.identity.address.conversation_id).ok_or_else(||anyhow::anyhow!("original wake missing"))?;let cancel=wake.wiring.service_cancel.clone();
        if explicit_stop {let stopping=channels.clone();let stop_state=state.clone();stop_task=Some(tokio::spawn(async move {control_original(&stopping,&stop_state,ChannelControlAction::Stop).await?;Ok::<_,anyhow::Error>(())}));}
        else {let owner=lifecycle.take().ok_or_else(||anyhow::anyhow!("original lifecycle missing"))?;stop_task=Some(tokio::spawn(async move {let receipt=owner.settle(crate::runtime::ApplicationLifecycleReason::Shutdown,None).await.wait_final().await;anyhow::ensure!(receipt.is_clean(),"shutdown failed: {receipt:?}");Ok::<_,anyhow::Error>(())}));}
        tokio::time::timeout(Duration::from_secs(2),cancel.cancelled()).await?;anyhow::ensure!(stop_task.as_ref().is_some_and(|task|!task.is_finished()),"shutdown abandoned the original held HTTP");
        gate.release.notify_one();stop_task.take().ok_or_else(||anyhow::anyhow!("original shutdown missing"))?.await??;
        let root=second.receipt.turn_id.as_deref().ok_or_else(||anyhow::anyhow!("root missing"))?;let replay=state.storage.chat_events.replay(&second.receipt.identity.address.workspace_id,Some(&second.receipt.identity.address.conversation_id),root,0)?;
        let facts:Vec<_>=replay.events.iter().filter(|event|event.root_turn_id==root).filter_map(|event|match &event.payload {crate::chat_driver::ChatDriverEvent::ChannelDelivery(fact)=>Some(fact.as_ref()),_=>None}).collect();
        anyhow::ensure!(facts.iter().any(|fact|matches!(fact,Fact::DeferredBeforeSend {..})) && !facts.iter().any(|fact|matches!(fact,Fact::Accepted {..}|Fact::Unknown {..})),"known unattempted send was lost or declared attempted");
        anyhow::ensure!(provider.observed.borrow().sends.iter().all(|request|request.pointer("/msg/client_id").and_then(Value::as_str).is_none_or(|id|!ids.contains(id))),"queued body reached HTTP before restart");
        if explicit_stop {
            anyhow::ensure!(facts.iter().any(|fact|matches!(fact,Fact::Suppressed {..})),"explicit Stop did not withdraw queued body");
            pages.admitted_pages.store(2,Ordering::SeqCst);control_original(&channels,&state,ChannelControlAction::Reconnect).await?;
            let next=completed_network_input(&state,&provider,"queued-next",1).await?;anyhow::ensure!(ids.is_disjoint(&prepared_client_ids(&state,&next).await?) && llm.call_count()==4,"Stop replayed old business/output identity");
            anyhow::ensure!(provider.observed.borrow().sends.iter().all(|request|request.pointer("/msg/client_id").and_then(Value::as_str).is_none_or(|id|!ids.contains(id))),"withdrawn body returned after reconnect");
        } else {
            anyhow::ensure!(!facts.iter().any(|fact|matches!(fact,Fact::Suppressed {..}|Fact::SuppressedBeforeSend {..})),"App shutdown withdrew queued body");
            let (mut owner,reopened)=application(temporary.path(),llm.clone()).await?;let mut runtime=ChannelRuntime::from_state(Arc::downgrade(&reopened));runtime.weixin_fixture_address=Some(provider.address);let restarted=Arc::new(runtime);owner.bind_channel_runtime(restarted.clone());restarted_owner=Some(owner);
            let revision=reopened.config.configuration_snapshot().await.1;reopened.models().update_channels_config_owned(revision,move|config|{config.weixin.enabled=true;config.weixin.account=Some(account);Ok(())}).await?;control_original(&restarted,&reopened,ChannelControlAction::Start).await?;
            tokio::time::timeout(Duration::from_secs(10),async {loop {if provider.observed.borrow().sends.iter().filter(|request|request.pointer("/msg/client_id").and_then(Value::as_str).is_some_and(|id|ids.contains(id))).count()==1 {break;}tokio::task::yield_now().await;}}).await?;
            anyhow::ensure!(llm.call_count()==2,"output recovery reran original business");let restored=input_projection(&reopened,"queued-second").await?;anyhow::ensure!(restored.receipt.outcome==Some(ConversationInputOutcome::Completed) && restored.receipt.attempt==Some(1),"recovery changed original business receipt");
        }
        Ok::<_,anyhow::Error>(())
    }.await;
    if let Err(error) = &observed {
        eprintln!("QUEUED_ORIGINAL_FAILURE:{error:?}");
        eprintln!(
            "A2_PIPELINE_DIAGNOSTIC:{}",
            serde_json::to_string(
                &original_pipeline_failure_diagnostic(&state, llm.as_ref(), &provider)
                    .await
                    .map_err(|error| error.to_string())
            )?
        );
    }
    gate.release.notify_one();
    if let Some(task) = stop_task.take() {
        task.await??;
    }
    let notification = if let Some(task) = notification_task.take() {
        Some(task.await?)
    } else {
        None
    };
    if let Some(owner) = lifecycle.take() {
        let receipt = owner
            .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
            .await
            .wait_final()
            .await;
        anyhow::ensure!(receipt.is_clean(), "original cleanup failed: {receipt:?}");
    }
    if let Some(owner) = restarted_owner.take() {
        let receipt = owner
            .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
            .await
            .wait_final()
            .await;
        anyhow::ensure!(receipt.is_clean(), "restart cleanup failed: {receipt:?}");
    }
    let actual_result = provider.close().await;
    observed?;
    let actual = actual_result?;
    anyhow::ensure!(
        matches!(
            notification,
            Some(Ok(
                echo_agent::channels::weixin::WeixinSendOutcome::Accepted { .. }
            ))
        ),
        "original in-flight notification did not retain actual acknowledgement"
    );
    anyhow::ensure!(
        actual.protocol_errors == 0 && actual.send_requests == actual.sends.len(),
        "unconfirmed/rejected fixture request"
    );
    emit(
        serde_json::json!({"phase":if explicit_stop {"queued-peer-stop"} else {"queued-peer-shutdown"},"model_calls":llm.call_count(),"real_http_send_requests":actual.send_requests,"accepted":actual.sends.len(),"protocol_errors":actual.protocol_errors}),
    )?;
    Ok(())
}

#[tokio::test]
async fn real_queued_peer_no_effect_survives_app_shutdown_without_business_replay()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let (receipt, parent) = child(
        temp.path(),
        "queued-shutdown",
        "queued-peer-shutdown",
        3,
        CHILD_TEST,
    )
    .await?;
    anyhow::ensure!(
        receipt.get("model_calls").and_then(Value::as_u64) == Some(2) && parent.send_requests == 0,
        "invalid isolated shutdown proof"
    );
    Ok(())
}
#[tokio::test]
async fn real_queued_peer_no_effect_is_withdrawn_only_by_explicit_stop() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let (receipt, parent) = child(
        temp.path(),
        "queued-stop",
        "queued-peer-stop",
        6,
        CHILD_TEST,
    )
    .await?;
    anyhow::ensure!(
        receipt.get("model_calls").and_then(Value::as_u64) == Some(4) && parent.send_requests == 0,
        "invalid isolated Stop proof"
    );
    Ok(())
}

struct ControlledGuiAnswer {
    admitted: tokio::sync::watch::Sender<Option<crate::hitl::HitlRequestIdentity>>,
    release: tokio::sync::Notify,
}
impl crate::hitl::PairedHumanLoopProvider for ControlledGuiAnswer {
    fn request_paired(
        &self,
        request: crate::hitl::PairedHumanLoopRequest,
    ) -> futures::future::BoxFuture<
        '_,
        echo_agent::error::Result<echo_agent::human_loop::HumanLoopResponse>,
    > {
        Box::pin(async move {
            request.validate()?;
            self.admitted.send_replace(Some(request.identity));
            self.release.notified().await;
            Ok(echo_agent::human_loop::HumanLoopResponse::Text(
                "CONTROLLED_GUI_WINNER".into(),
            ))
        })
    }
}
fn real_hitl_priority_case(
    gui_wins: bool,
) -> futures::future::LocalBoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        use crate::channel_delivery::ChannelDeliveryFact as Fact;
        use crate::conversation_input::{ConversationInputOutcome, ConversationInputPhase};
        let temp = tempfile::tempdir()?;
        let account = account(if gui_wins {
            "real-hitl-gui"
        } else {
            "real-hitl-im"
        });
        let pages = Arc::new(Pages {
            admitted_pages: std::sync::atomic::AtomicUsize::new(1),
            peer_overrides: Default::default(),
            text_overrides: Default::default(),
            messages: vec![
                ("hitl-first".into(), "original long answer".into()),
                ("hitl-second".into(), "ask original user".into()),
                (
                    "hitl-answer".into(),
                    "not admitted until actual prompt".into(),
                ),
            ],
        });
        let (request, mut captured) = tokio::sync::watch::channel(None);
        let gate = Arc::new(HeldSend {
            request,
            release: tokio::sync::Notify::new(),
        });
        let provider = LocalProvider::start_with_send_gate(
            account.clone(),
            None,
            Some(pages.clone()),
            Some(gate.clone()),
        )
        .await?;
        let routing = r#"{"intent":"FALLBACK","skill":null,"confidence":1.0}"#;
        let llm = Arc::new(
            echo_agent::testing::MockLlmClient::new()
                .with_responses([
                    routing.to_string(),
                    format!(
                        "{LONG_REPLY_PREFIX}{}",
                        "original queued progress🙂".repeat(350)
                    ),
                    routing.to_string(),
                ])
                .then_tool_call(
                    "discover-human-input",
                    "tool_search",
                    r#"{"query":"human_in_loop"}"#,
                )
                .then_tool_call(
                    "actual-human-request",
                    "human_in_loop",
                    r#"{"reasoning":"ORIGINAL_HITL_REQUEST","approval_type":"LLM"}"#,
                )
                .with_response(BUSINESS_REPLY),
        );
        let (mut lifecycle, state) = application(temp.path(), llm.clone()).await?;
        let mut runtime = ChannelRuntime::from_state(Arc::downgrade(&state));
        runtime.weixin_fixture_address = Some(provider.address);
        let channels = Arc::new(runtime);
        lifecycle.bind_channel_runtime(channels.clone());
        let (admitted, mut gui_seen) = tokio::sync::watch::channel(None);
        let gui = Arc::new(ControlledGuiAnswer {
            admitted,
            release: tokio::sync::Notify::new(),
        });
        if gui_wins {
            let provider = gui.clone();
            channels.install_gui_hitl_factory(Arc::new(move |_, _, _| {
                Ok(provider.clone() as Arc<dyn crate::hitl::PairedHumanLoopProvider>)
            }));
        }
        let operation: futures::future::LocalBoxFuture<'_, anyhow::Result<(usize, String)>> =
            Box::pin(async {
                let revision = state.config.configuration_snapshot().await.1;
                state
                    .models().update_channels_config_owned(revision, move |config| {
                        config.weixin.enabled = true;
                        config.weixin.account = Some(account);
                        Ok(())
                    })
                    .await?;
                control_original(&channels, &state, ChannelControlAction::Start).await?;
                tokio::time::timeout(Duration::from_secs(10), async {
                    while captured.borrow().is_none() {
                        captured.changed().await?;
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .await??;
                let first = completed_network_input(&state, &provider, "hitl-first", 0).await?;
                let first_root = first
                    .receipt
                    .turn_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("first root missing"))?;
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if matches!(
                            state.storage.chat_events.next_channel_delivery(
                                &first.receipt.identity.address.workspace_id,
                                &first.receipt.identity.address.conversation_id,
                                first_root
                            )?,
                            Some(Fact::Prepared { is_hitl: false, .. })
                        ) {
                            break Ok::<_, anyhow::Error>(());
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await??;
                pages.admitted_pages.store(2, Ordering::SeqCst);
                let (second, question_id) = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let input = input_projection(&state, "hitl-second").await?;
                        let Some(root) = input.receipt.turn_id.as_deref() else {
                            tokio::task::yield_now().await;
                            continue;
                        };
                        let replay = state.storage.chat_events.replay(
                            &input.receipt.identity.address.workspace_id,
                            Some(&input.receipt.identity.address.conversation_id),
                            root,
                            0,
                        )?;
                        anyhow::ensure!(
                            !replay.truncated,
                            "small HITL fixture unexpectedly truncated"
                        );
                        let question = replay
                            .events
                            .iter()
                            .filter(|event| event.root_turn_id == root)
                            .find_map(|event| match &event.payload {
                                crate::chat_driver::ChatDriverEvent::ChannelDelivery(fact) => {
                                    match fact.as_ref() {
                                        Fact::Prepared {
                                            delivery_id,
                                            is_hitl: true,
                                            ..
                                        } => Some(delivery_id.clone()),
                                        _ => None,
                                    }
                                }
                                _ => None,
                            });
                        if let Some(question) = question {
                            break Ok::<_, anyhow::Error>((input, question));
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await??;
                anyhow::ensure!(
                    second.receipt.phase != ConversationInputPhase::TurnSettled
                        && provider.observed.borrow().sends.is_empty(),
                    "HITL business or network completed without a response"
                );
                let root = second
                    .receipt
                    .turn_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("second root missing"))?;
                let request_log = state.storage.chat_events.replay(
                    &second.receipt.identity.address.workspace_id,
                    Some(&second.receipt.identity.address.conversation_id),
                    root,
                    0,
                )?;
                let request_identity = request_log
                    .events
                    .iter()
                    .find_map(|event| match &event.payload {
                        crate::chat_driver::ChatDriverEvent::InputRequest {
                            identity: Some(identity),
                            ..
                        } if identity.scope.root_turn_id.as_deref() == Some(root) => {
                            Some(identity.clone())
                        }
                        _ => None,
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("original scoped Input request was not journaled")
                    })?;
                anyhow::ensure!(
                    request_identity.scope.workspace_id.as_deref()
                        == Some(second.receipt.identity.address.workspace_id.as_str())
                        && request_identity.scope.conversation_id.as_deref()
                            == Some(second.receipt.identity.address.conversation_id.as_str()),
                    "request borrowed another input scope"
                );
                let question_client = format!(
                    "echo:{}",
                    hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                        question_id.as_bytes()
                    ))
                );
                if gui_wins {
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while gui_seen.borrow().is_none() {
                            gui_seen.changed().await?;
                        }
                        Ok::<_, anyhow::Error>(())
                    })
                    .await??;
                    anyhow::ensure!(
                        gui_seen.borrow().as_ref() == Some(&request_identity),
                        "GUI provider observed a different original request"
                    );
                    gui.release.notify_one();
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let input = input_projection(&state, "hitl-second").await?;
                            if input.receipt.phase == ConversationInputPhase::TurnSettled
                                && input.receipt.outcome
                                    == Some(ConversationInputOutcome::Completed)
                            {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                        Ok::<_, anyhow::Error>(())
                    })
                    .await??;
                    anyhow::ensure!(
                        provider.observed.borrow().sends.is_empty(),
                        "GUI answer manufactured an HTTP acknowledgement"
                    );
                }
                gate.release.notify_one();
                if !gui_wins {
                    let text = tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            let sent = provider.observed.borrow().sends.clone();
                            if sent.len() > 1 {
                                let message = &sent[1];
                                anyhow::ensure!(
                                    message.pointer("/msg/client_id").and_then(Value::as_str)
                                        == Some(question_client.as_str()),
                                    "ordinary queued body overtook the actual HITL"
                                );
                                break Ok::<_, anyhow::Error>(
                                    message
                                        .pointer("/msg/item_list/0/text_item/text")
                                        .and_then(Value::as_str)
                                        .ok_or_else(|| anyhow::anyhow!("HITL text missing"))?
                                        .to_string(),
                                );
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await??;
                    let target = text
                        .split_whitespace()
                        .skip_while(|word| *word != "/reply")
                        .nth(1)
                        .ok_or_else(|| anyhow::anyhow!("actual response target missing"))?;
                    anyhow::ensure!(
                        target == request_identity.response_target,
                        "network prompt borrowed a different request target"
                    );
                    pages
                        .text_overrides
                        .lock()
                        .map_err(|_| anyhow::anyhow!("fixture response page unavailable"))?
                        .insert(
                            "hitl-answer".into(),
                            format!("/reply {target} CONTROLLED_IM_WINNER"),
                        );
                    pages.admitted_pages.store(3, Ordering::SeqCst);
                }
                let completed =
                    completed_network_input(&state, &provider, "hitl-second", 1).await?;
                anyhow::ensure!(
                    completed.receipt.attempt == Some(1) && llm.call_count() == 6,
                    "HITL response replayed business or changed original attempt"
                );
                let actual_count = provider
                    .observed
                    .borrow()
                    .sends
                    .iter()
                    .filter(|request| {
                        request.pointer("/msg/client_id").and_then(Value::as_str)
                            == Some(question_client.as_str())
                    })
                    .count();
                anyhow::ensure!(
                    actual_count == usize::from(!gui_wins),
                    "obsolete/duplicate HITL was sent"
                );
                let root = completed
                    .receipt
                    .turn_id
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("root missing"))?;
                let replay = state.storage.chat_events.replay(
                    &completed.receipt.identity.address.workspace_id,
                    Some(&completed.receipt.identity.address.conversation_id),
                    root,
                    0,
                )?;
                anyhow::ensure!(replay.events.iter().any(|event|matches!(&event.payload,crate::chat_driver::ChatDriverEvent::Agent(agent) if matches!(&agent.payload,echo_agent::agent::AgentEvent::ToolResult {call_id,name,result} if call_id=="actual-human-request" && name=="human_in_loop" && result.success && result.output.contains(if gui_wins {"CONTROLLED_GUI_WINNER"} else {"CONTROLLED_IM_WINNER"})))),"original tool did not settle the actual selected human answer");
                if gui_wins {
                    anyhow::ensure!(replay.events.iter().any(|event|matches!(&event.payload,crate::chat_driver::ChatDriverEvent::ChannelDelivery(fact) if matches!(fact.as_ref(),Fact::Suppressed {delivery_id}|Fact::SuppressedBeforeSend {delivery_id} if delivery_id==&question_id))),"GUI winner did not suppress old IM prompt");
                }
                Ok::<_, anyhow::Error>((actual_count, question_client))
            });
        let observed = operation.await;
        gate.release.notify_one();
        gui.release.notify_one();
        if let Err(error) = &observed {
            eprintln!(
                "HITL_ORIGINAL_FAILURE:{error:?}; model_calls={}",
                llm.call_count()
            );
            eprintln!(
                "A2_PIPELINE_DIAGNOSTIC:{}",
                serde_json::to_string(
                    &original_pipeline_failure_diagnostic(&state, llm.as_ref(), &provider)
                        .await
                        .map_err(|error| error.to_string())
                )?
            );
            let (inputs, _) = state.storage.chat_events.channel_input_bindings().await?;
            for input in inputs {
                let Some(root) = input.receipt.turn_id.as_deref() else {
                    continue;
                };
                let replay = state.storage.chat_events.replay(
                    &input.receipt.identity.address.workspace_id,
                    Some(&input.receipt.identity.address.conversation_id),
                    root,
                    0,
                )?;
                for event in replay.events {
                    if let crate::chat_driver::ChatDriverEvent::Agent(agent) = event.payload
                        && let echo_agent::agent::AgentEvent::ToolResult { name, result, .. } =
                            agent.payload
                    {
                        eprintln!(
                            "HITL_ORIGINAL_TOOL:{name}; success={}; output={}",
                            result.success,
                            result.output.chars().take(300).collect::<String>()
                        );
                    }
                }
            }
        }
        let receipt = lifecycle
            .settle(crate::runtime::ApplicationLifecycleReason::Shutdown, None)
            .await
            .wait_final()
            .await;
        let actual_result = provider.close().await;
        let (hitl_count, question_client) = observed?;
        let actual = actual_result?;
        let final_hitl_count = actual
            .sends
            .iter()
            .filter(|request| {
                request.pointer("/msg/client_id").and_then(Value::as_str)
                    == Some(question_client.as_str())
            })
            .count();
        anyhow::ensure!(
            final_hitl_count == hitl_count
                && actual.protocol_errors == 0
                && actual.send_requests == actual.sends.len(),
            "cleanup introduced a duplicate/refused/unconfirmed network send"
        );
        anyhow::ensure!(
            receipt.is_clean(),
            "original HITL lifecycle failed: {receipt:?}"
        );
        emit(
            serde_json::json!({"phase":if gui_wins {"real-hitl-gui"} else {"real-hitl-im"},"model_calls":llm.call_count(),"hitl_http_accepted":hitl_count,"real_http_send_requests":actual.send_requests,"protocol_errors":actual.protocol_errors}),
        )?;
        Ok(())
    })
}

#[tokio::test]
async fn real_tool_hitl_is_next_after_held_http_before_queued_body() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let (receipt, parent) =
        child(temp.path(), "real-hitl-im", "real-hitl-im", 7, CHILD_TEST).await?;
    anyhow::ensure!(
        parent.send_requests == 0
            && receipt.get("hitl_http_accepted").and_then(Value::as_u64) == Some(1),
        "invalid IM HITL proof"
    );
    Ok(())
}
#[tokio::test]
async fn controlled_gui_winner_withdraws_actual_tool_hitl_before_http() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let (receipt, parent) =
        child(temp.path(), "real-hitl-gui", "real-hitl-gui", 7, CHILD_TEST).await?;
    anyhow::ensure!(
        parent.send_requests == 0
            && receipt.get("hitl_http_accepted").and_then(Value::as_u64) == Some(0),
        "invalid controlled GUI HITL proof"
    );
    Ok(())
}
