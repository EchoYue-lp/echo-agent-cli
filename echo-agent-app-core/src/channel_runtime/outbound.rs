//! Bounded text-channel delivery and presentation policy.

pub(super) const CHANNEL_CONTROL_QUEUE_CAPACITY: usize = 16;
#[cfg(test)]
pub(super) const TEST_EVENT_CAPTURE_CAPACITY: usize = 64;
pub(super) use crate::chat_event_log::{
    CHANNEL_OVERSIZE_MESSAGE as CHANNEL_LONG_MESSAGE_NOTICE, CHANNEL_PUBLIC_MESSAGE_BYTES,
};

// 仅隔离 envelope 形状测试的捕获器；生产使用 ChannelJournalSink。
#[cfg(test)]
pub(super) struct ChannelSurfaceSink(tokio::sync::mpsc::Sender<super::ChannelRenderEvent>);
#[cfg(test)]
impl ChannelSurfaceSink {
    pub(super) fn new(
        tx: tokio::sync::mpsc::Sender<super::ChannelRenderEvent>,
        _cancel: echo_agent::agent::CancellationToken,
    ) -> Self {
        Self(tx)
    }
}
#[cfg(test)]
impl crate::chat_driver::ChatSink for ChannelSurfaceSink {
    fn on_event(&self, event: crate::chat_driver::ChatDriverEvent) -> bool {
        self.0
            .try_send(super::ChannelRenderEvent::Driver(event))
            .is_ok()
    }
    fn on_journaled_event(&self, event: crate::chat_event_log::ChatEventEnvelope) -> bool {
        self.0
            .try_send(super::ChannelRenderEvent::Journaled(Box::new(event)))
            .is_ok()
    }
}

#[cfg(test)]
pub(super) const TEST_OUTPUT_MESSAGE_COUNT: usize = 256;
const CHANNEL_OUTBOUND_TERMINAL_CHARS: usize = 320;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChannelOutboundKind {
    Ordinary,
    Buffered,
    Terminal,
    ConfirmedAnswer,
}

pub(super) struct ChannelOutboundDraft {
    kind: ChannelOutboundKind,
    text: String,
    continuation: bool,
    observer: Option<std::sync::Arc<dyn echo_agent::channels::OutboundSendObserver>>,
    message_key: Option<String>,
}

impl ChannelOutboundDraft {
    pub(super) fn with_key(mut self, key: String) -> Self {
        self.message_key = Some(key);
        self
    }
    pub(super) fn hitl(
        text: String,
        observer: std::sync::Arc<dyn echo_agent::channels::OutboundSendObserver>,
    ) -> Self {
        Self {
            kind: ChannelOutboundKind::Ordinary,
            text,
            continuation: false,
            observer: Some(observer),
            message_key: None,
        }
    }
    pub(super) fn ordinary(text: impl Into<String>) -> Self {
        Self {
            kind: ChannelOutboundKind::Ordinary,
            text: text.into(),
            continuation: false,
            observer: None,
            message_key: None,
        }
    }

    pub(super) fn stream(text: impl Into<String>) -> Self {
        Self {
            kind: ChannelOutboundKind::Ordinary,
            text: text.into(),
            continuation: true,
            observer: None,
            message_key: None,
        }
    }

    pub(super) fn confirmed_answer(text: impl Into<String>) -> Self {
        Self {
            kind: ChannelOutboundKind::ConfirmedAnswer,
            text: text.into(),
            continuation: false,
            observer: None,
            message_key: None,
        }
    }

    pub(super) fn terminal(text: impl Into<String>) -> Self {
        Self {
            kind: ChannelOutboundKind::Terminal,
            text: text.into(),
            continuation: false,
            observer: None,
            message_key: None,
        }
    }
}

pub(super) fn channel_transport_chunk_bytes(channel_id: &str) -> usize {
    match channel_id.to_ascii_lowercase().as_str() {
        "qq" | "qqbot" => 1_800,
        "feishu" | "lark" => 4_000,
        "dingtalk" => 4_000,
        "wecom" => 16_384,
        _ => 2_000,
    }
}

pub(super) fn channel_safe_text(value: &str, max_chars: usize) -> String {
    let policy = echo_agent::utils::retention::ContentRetentionPolicy {
        max_string_chars: max_chars,
        // Message size is bounded as a whole; public JSON arrays retain all items.
        max_array_items: usize::MAX,
    };
    if let Ok(mut structured) = serde_json::from_str::<serde_json::Value>(value) {
        policy.sanitize_json(&mut structured);
        if let Ok(serialized) = serde_json::to_string(&structured) {
            return policy.sanitize_text(&serialized);
        }
    }
    policy.sanitize_text(value)
}

pub(super) fn channel_outbound_chunks(
    channel_id: &str,
    draft: &ChannelOutboundDraft,
) -> Vec<String> {
    if draft.kind != ChannelOutboundKind::Terminal
        && draft.text.len() > CHANNEL_PUBLIC_MESSAGE_BYTES
    {
        return vec![CHANNEL_LONG_MESSAGE_NOTICE.into()];
    }
    let max_chars = match draft.kind {
        ChannelOutboundKind::Ordinary => CHANNEL_REDACTION_PENDING_BYTES,
        ChannelOutboundKind::Buffered | ChannelOutboundKind::ConfirmedAnswer => {
            CHANNEL_REDACTION_PENDING_BYTES
        }
        ChannelOutboundKind::Terminal => CHANNEL_OUTBOUND_TERMINAL_CHARS,
    };
    echo_agent::utils::utf8::split_utf8_chunks(
        channel_safe_text(&draft.text, max_chars),
        channel_transport_chunk_bytes(channel_id),
    )
}

const CHANNEL_REDACTION_PENDING_BYTES: usize = CHANNEL_PUBLIC_MESSAGE_BYTES;

#[derive(Default)]
/// Holds dynamic continuation text until a semantic boundary permits one
/// canonical retention pass. This deliberately trades live sentence delivery
/// for provable cross-draft redaction. Overflow discards the entire buffered
/// projection and emits only a fixed notice; durable journals/artifacts remain
/// authoritative. Restoring live delivery requires a framework-owned streaming
/// redactor, not transport-local pattern prefixes.
pub(super) struct ChannelStreamingSanitizer {
    pending: String,
    omitted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChannelBufferOutcome {
    Buffered,
    Omitted,
}

impl ChannelStreamingSanitizer {
    pub(super) fn push(&mut self, text: &str) -> ChannelBufferOutcome {
        if self.omitted {
            return ChannelBufferOutcome::Omitted;
        }
        if text.len() > CHANNEL_REDACTION_PENDING_BYTES.saturating_sub(self.pending.len()) {
            self.pending.clear();
            self.omitted = true;
            return ChannelBufferOutcome::Omitted;
        }
        self.pending.push_str(text);
        ChannelBufferOutcome::Buffered
    }

    pub(super) fn finish(&mut self) -> Option<String> {
        if self.omitted {
            self.omitted = false;
            self.pending.clear();
            return Some(
                "[channel] streamed content omitted after reaching the retention limit."
                    .to_string(),
            );
        }
        if self.pending.is_empty() {
            return None;
        }
        Some(channel_safe_text(
            &std::mem::take(&mut self.pending),
            CHANNEL_REDACTION_PENDING_BYTES,
        ))
    }
}

#[derive(Clone, Copy)]
pub(super) struct ChannelRatePolicy {
    pub(super) burst: usize,
    pub(super) sustained_interval: std::time::Duration,
}

pub(super) fn channel_rate_policy(channel_id: &str) -> ChannelRatePolicy {
    match channel_id.to_ascii_lowercase().as_str() {
        "feishu" | "lark" => ChannelRatePolicy {
            burst: 8,
            sustained_interval: std::time::Duration::from_millis(125),
        },
        "qq" | "qqbot" => ChannelRatePolicy {
            burst: 4,
            sustained_interval: std::time::Duration::from_millis(250),
        },
        _ => ChannelRatePolicy {
            burst: 4,
            sustained_interval: std::time::Duration::from_millis(250),
        },
    }
}

pub(super) async fn await_channel_rate(
    remaining_burst: &mut usize,
    next_sustained: &mut tokio::time::Instant,
    policy: ChannelRatePolicy,
    service_cancel: Option<&echo_agent::agent::CancellationToken>,
) {
    // 服务停止后原 deferred sender 不再发送；继续 drain 原投影，但不为丢弃的输出等待发送节流。
    if service_cancel.is_some_and(echo_agent::agent::CancellationToken::is_cancelled) {
        return;
    }
    let now = tokio::time::Instant::now();
    if let Some(deadline) = channel_rate_deadline(remaining_burst, next_sustained, now, policy)
        && now < deadline
    {
        if let Some(cancel) = service_cancel {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = tokio::time::sleep_until(deadline) => {},
            }
        } else {
            tokio::time::sleep_until(deadline).await;
        }
    }
}

pub(super) fn channel_rate_deadline(
    remaining_burst: &mut usize,
    next_sustained: &mut tokio::time::Instant,
    now: tokio::time::Instant,
    policy: ChannelRatePolicy,
) -> Option<tokio::time::Instant> {
    if *remaining_burst > 0 {
        *remaining_burst = remaining_burst.saturating_sub(1);
        return None;
    }
    let deadline = now.max(*next_sustained);
    *next_sustained = deadline + policy.sustained_interval;
    Some(deadline)
}

pub(super) fn channel_outbound_transport<'a>(
    drafts: futures::stream::BoxStream<'a, echo_agent::error::Result<ChannelOutboundDraft>>,
    channel_id: String,
    to: String,
    chat_type: echo_agent::channels::ChatType,
    service_cancel: Option<echo_agent::agent::CancellationToken>,
) -> futures::stream::BoxStream<'a, echo_agent::error::Result<echo_agent::channels::OutboundMessage>>
{
    // 此流只准备持久消息；实际 sender 在网络 admission 前按真实渠道限流。
    let rate_policy = ChannelRatePolicy {
        burst: usize::MAX,
        sustained_interval: std::time::Duration::from_secs(1),
    };
    channel_outbound_transport_with_rate(
        drafts,
        channel_id,
        to,
        chat_type,
        rate_policy,
        service_cancel,
        false,
    )
}

#[cfg(test)]
pub(super) fn channel_outbound_transport_unpaced<'a>(
    drafts: futures::stream::BoxStream<'a, echo_agent::error::Result<ChannelOutboundDraft>>,
    channel_id: String,
    to: String,
    chat_type: echo_agent::channels::ChatType,
) -> futures::stream::BoxStream<'a, echo_agent::error::Result<echo_agent::channels::OutboundMessage>>
{
    channel_outbound_transport_with_rate(
        drafts,
        channel_id,
        to,
        chat_type,
        ChannelRatePolicy {
            burst: usize::MAX,
            sustained_interval: std::time::Duration::from_secs(1),
        },
        None,
        false,
    )
}

fn channel_outbound_transport_with_rate<'a>(
    mut drafts: futures::stream::BoxStream<'a, echo_agent::error::Result<ChannelOutboundDraft>>,
    channel_id: String,
    to: String,
    chat_type: echo_agent::channels::ChatType,
    rate_policy: ChannelRatePolicy,
    service_cancel: Option<echo_agent::agent::CancellationToken>,
    limit_terminal_messages: bool,
) -> futures::stream::BoxStream<'a, echo_agent::error::Result<echo_agent::channels::OutboundMessage>>
{
    use futures::StreamExt;
    async_stream::try_stream! {
        let mut sanitizer = ChannelStreamingSanitizer::default();
        let mut remaining_burst = rate_policy.burst;
        let mut next_sustained = tokio::time::Instant::now() + rate_policy.sustained_interval;
        let mut ordinary_count = 0;
        loop {
            let draft = drafts.next().await.transpose()?;
            if let Some(draft) = &draft
                && draft.continuation
            {
                let _ = sanitizer.push(&draft.text);
                continue;
            }
            let mut ready = Vec::new();
            if let Some(text) = sanitizer.finish() {
                ready.push(ChannelOutboundDraft { kind: ChannelOutboundKind::Buffered, text, continuation: false, observer: None, message_key: None });
            }
            let source_closed = draft.is_none();
            if let Some(draft) = draft
                && !draft.text.is_empty()
            {
                ready.push(draft);
            }
            for item in ready {
                for (part, chunk) in channel_outbound_chunks(&channel_id, &item).into_iter().enumerate() {
                    if chunk.is_empty() { continue; }
                    if limit_terminal_messages && item.kind != ChannelOutboundKind::Terminal {
                        // Keep one slot for an exit or detach notice after actual channel splitting.
                        if ordinary_count == CHANNEL_TERMINAL_MAX_MESSAGES - 1 {
                            yield echo_agent::channels::OutboundMessage::new(
                                &channel_id, &to, chat_type,
                                "Terminal channel forwarding detached after reaching its message budget; use /terminal status or attach to continue.",
                            );
                            return;
                        }
                        ordinary_count += 1;
                    }
                    await_channel_rate(&mut remaining_burst, &mut next_sustained, rate_policy, service_cancel.as_ref()).await;
                    let mut message = echo_agent::channels::OutboundMessage::new(&channel_id, &to, chat_type, chunk);
                    message.send_observer = item.message_key.as_ref().map(|key| super::delivery::message_identity(format!("{key}:part:{part}"), item.observer.clone())).or_else(|| item.observer.clone());
                    yield message;
                }
            }
            if source_closed {
                break;
            }
        }
    }.boxed()
}

#[derive(Clone, Copy, Default)]
enum ChannelAnsiState {
    #[default]
    Text,
    Escape,
    Csi,
    Osc,
    OscEscape,
}

#[derive(Default)]
struct ChannelAnsiStripper {
    state: ChannelAnsiState,
}

impl ChannelAnsiStripper {
    fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(bytes.len());
        for byte in bytes {
            self.state = match self.state {
                ChannelAnsiState::Text if *byte == 0x1b => ChannelAnsiState::Escape,
                ChannelAnsiState::Text => {
                    output.push(*byte);
                    ChannelAnsiState::Text
                }
                ChannelAnsiState::Escape if *byte == b'[' => ChannelAnsiState::Csi,
                ChannelAnsiState::Escape if *byte == b']' => ChannelAnsiState::Osc,
                ChannelAnsiState::Escape => ChannelAnsiState::Text,
                ChannelAnsiState::Csi if (0x40..=0x7e).contains(byte) => ChannelAnsiState::Text,
                ChannelAnsiState::Csi => ChannelAnsiState::Csi,
                ChannelAnsiState::Osc if *byte == 0x07 => ChannelAnsiState::Text,
                ChannelAnsiState::Osc if *byte == 0x1b => ChannelAnsiState::OscEscape,
                ChannelAnsiState::Osc => ChannelAnsiState::Osc,
                ChannelAnsiState::OscEscape if *byte == b'\\' => ChannelAnsiState::Text,
                ChannelAnsiState::OscEscape if *byte == 0x1b => ChannelAnsiState::OscEscape,
                ChannelAnsiState::OscEscape => ChannelAnsiState::Osc,
            };
        }
        output
    }
}

const CHANNEL_TERMINAL_MAX_EVENTS: usize = 512;
const CHANNEL_TERMINAL_MAX_MESSAGES: usize = 256;
const CHANNEL_TERMINAL_MAX_BYTES: usize = 512 * 1024;
const CHANNEL_TERMINAL_MAX_SECONDS: u64 = 10 * 60;

pub(super) fn channel_terminal_stream(
    message: &echo_agent::channels::InboundMessage,
    initial: String,
    mut events: tokio::sync::broadcast::Receiver<crate::terminal::TerminalEvent>,
    terminal_id: String,
) -> futures::stream::BoxStream<
    'static,
    echo_agent::error::Result<echo_agent::channels::OutboundMessage>,
> {
    use futures::StreamExt;

    let channel_id = message.channel_id.clone();
    let draft_channel_id = channel_id.clone();
    let reply_target = message.reply_target().to_string();
    let chat_type = message.chat_type;
    let drafts = async_stream::stream! {
        let mut accepted_events = 1_usize;
        let mut accepted_bytes = initial.len();
        let mut decoder = echo_agent::utils::utf8::IncrementalUtf8Decoder::new(
            channel_transport_chunk_bytes(&draft_channel_id),
        );
        let mut ansi = ChannelAnsiStripper::default();
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_secs(CHANNEL_TERMINAL_MAX_SECONDS);
        if accepted_bytes > CHANNEL_TERMINAL_MAX_BYTES {
            yield Ok(ChannelOutboundDraft::terminal(format!(
                "Terminal '{terminal_id}' channel forwarding detached because its initial response exceeded the byte budget; use /terminal status or attach to continue."
            )));
            return;
        }
        yield Ok(ChannelOutboundDraft::ordinary(initial));
        loop {
            let received = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    if let Some(text) = decoder.finish() {
                        yield Ok(ChannelOutboundDraft::stream(text));
                    }
                    yield Ok(ChannelOutboundDraft::terminal(format!(
                        "Terminal '{terminal_id}' channel forwarding detached after {CHANNEL_TERMINAL_MAX_SECONDS} seconds; use /terminal status or attach to continue."
                    )));
                    break;
                }
                received = events.recv() => received,
            };
            match received {
                Ok(crate::terminal::TerminalEvent::Output { id, bytes })
                    if id == terminal_id =>
                {
                    accepted_events = accepted_events.saturating_add(1);
                    // PTY chunk boundaries are scheduler-dependent, so an
                    // events-per-second limit can detach a tiny fast command
                    // before its exit receipt. Total events, bytes, and wall
                    // time remain bounded independently of chunking.
                    if accepted_events > CHANNEL_TERMINAL_MAX_EVENTS
                        || bytes.len()
                            > CHANNEL_TERMINAL_MAX_BYTES.saturating_sub(accepted_bytes)
                    {
                        if let Some(text) = decoder.finish() {
                            yield Ok(ChannelOutboundDraft::stream(text));
                        }
                        yield Ok(ChannelOutboundDraft::terminal(format!(
                            "Terminal '{terminal_id}' channel forwarding detached after reaching its output budget; use /terminal status or attach to continue."
                        )));
                        break;
                    }
                    accepted_bytes = accepted_bytes.saturating_add(bytes.len());
                    let visible = ansi.push(&bytes);
                    for text in decoder.push(&visible) {
                        yield Ok(ChannelOutboundDraft::stream(text));
                    }
                }
                Ok(crate::terminal::TerminalEvent::Exited { id, reason, exit_code, signal })
                    if id == terminal_id =>
                {
                    if let Some(text) = decoder.finish() {
                        yield Ok(ChannelOutboundDraft::stream(text));
                    }
                    yield Ok(ChannelOutboundDraft::terminal(
                        format!("Terminal '{terminal_id}' exited: {reason:?}, code {exit_code}, signal {signal:?}; remote side effects are not proven stopped"),
                    ));
                    break;
                }
                Ok(crate::terminal::TerminalEvent::Issue { id, message }) if id == terminal_id => {
                    accepted_events = accepted_events.saturating_add(1);
                    if accepted_events > CHANNEL_TERMINAL_MAX_EVENTS || message.len() > CHANNEL_TERMINAL_MAX_BYTES.saturating_sub(accepted_bytes) {
                        yield Ok(ChannelOutboundDraft::terminal(format!("Terminal '{terminal_id}' forwarding detached at its budget; original session retained.")));
                        break;
                    }
                    accepted_bytes = accepted_bytes.saturating_add(message.len());
                    yield Ok(ChannelOutboundDraft::ordinary(format!("Terminal '{terminal_id}' remains owned: {message}")));
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    if let Some(text) = decoder.finish() {
                        yield Ok(ChannelOutboundDraft::stream(text));
                    }
                    yield Ok(ChannelOutboundDraft::terminal(
                        format!(
                            "Terminal '{terminal_id}' channel forwarding detached after lagging by {skipped} event(s); use /terminal status or attach to continue."
                        ),
                    ));
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    if let Some(text) = decoder.finish() {
                        yield Ok(ChannelOutboundDraft::stream(text));
                    }
                    break;
                }
            }
        }
    }
    .boxed();
    channel_outbound_transport_with_rate(
        drafts,
        channel_id,
        reply_target,
        chat_type,
        ChannelRatePolicy {
            burst: usize::MAX,
            sustained_interval: std::time::Duration::from_secs(1),
        },
        None,
        true,
    )
}

#[cfg(test)]
#[tokio::test]
async fn terminal_stream_reserves_detach_notice_after_message_splitting() -> anyhow::Result<()> {
    use crate::terminal::{TerminalEvent, TerminalExitReason};
    use echo_agent::channels::{ChatType, InboundMessage};
    use futures::StreamExt;

    let terminal_id = "message-budget";
    let (sender, receiver) = tokio::sync::broadcast::channel(256);
    for _ in 0..120 {
        sender.send(TerminalEvent::Output {
            id: terminal_id.into(),
            bytes: vec![b'x'; 4096],
        })?;
    }
    sender.send(TerminalEvent::Exited {
        id: terminal_id.into(),
        reason: TerminalExitReason::ProcessExited,
        exit_code: 0,
        signal: None,
    })?;
    let message = InboundMessage::new(
        "qq",
        "user",
        "conversation",
        ChatType::Direct,
        "/terminal create message-budget",
        "message-1",
    );
    let messages =
        channel_terminal_stream(&message, "created".into(), receiver, terminal_id.into())
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(messages.len(), TEST_OUTPUT_MESSAGE_COUNT);
    assert_eq!(messages[0].text, "created");
    assert!(messages.iter().all(|message| message.text.len() <= 1800));
    assert!(messages.last().is_some_and(|message| {
        message
            .text
            .contains("detached after reaching its message budget")
    }));
    Ok(())
}

#[cfg(test)]
mod service_stop_rate_tests {
    use super::*;
    use futures::StreamExt;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn original_drafts(
        done: Arc<AtomicBool>,
    ) -> futures::stream::BoxStream<'static, echo_agent::error::Result<ChannelOutboundDraft>> {
        async_stream::stream! {
            for ordinal in 0..12 {
                yield Ok(ChannelOutboundDraft::ordinary(format!("原始投影🧭{ordinal}")));
            }
            done.store(true, Ordering::Release);
        }
        .boxed()
    }

    #[tokio::test]
    async fn stopped_service_drains_original_source_without_rate_wait()
    -> echo_agent::error::Result<()> {
        let stop = echo_agent::agent::CancellationToken::new();
        stop.cancel();
        let done = Arc::new(AtomicBool::new(false));
        let stream = channel_outbound_transport_with_rate(
            original_drafts(done.clone()),
            "weixin".into(),
            "peer".into(),
            echo_agent::channels::ChatType::Direct,
            ChannelRatePolicy {
                burst: 0,
                sustained_interval: std::time::Duration::from_secs(60),
            },
            Some(stop),
            false,
        );
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.collect::<Vec<_>>(),
        )
        .await
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(output.len(), 12);
        assert!(output.iter().all(Result::is_ok));
        assert!(
            done.load(Ordering::Acquire),
            "only real source EOF proves the finite projection drained"
        );
        Ok(())
    }

    #[tokio::test]
    async fn live_service_keeps_rate_wait_until_same_service_is_stopped()
    -> echo_agent::error::Result<()> {
        let stop = echo_agent::agent::CancellationToken::new();
        let done = Arc::new(AtomicBool::new(false));
        let mut stream = channel_outbound_transport_with_rate(
            original_drafts(done.clone()),
            "weixin".into(),
            "peer".into(),
            echo_agent::channels::ChatType::Direct,
            ChannelRatePolicy {
                burst: 0,
                sustained_interval: std::time::Duration::from_secs(60),
            },
            Some(stop.clone()),
            false,
        );
        {
            let first = stream.next();
            tokio::pin!(first);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(20), &mut first)
                    .await
                    .is_err(),
                "live delivery must retain its original pacing"
            );
            assert!(!done.load(Ordering::Acquire));
            stop.cancel();
            let output = tokio::time::timeout(std::time::Duration::from_secs(5), &mut first)
                .await
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            assert!(matches!(output, Some(Ok(_))));
        }
        let remaining = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.collect::<Vec<_>>(),
        )
        .await
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(remaining.len(), 11);
        assert!(remaining.iter().all(Result::is_ok));
        assert!(done.load(Ordering::Acquire));
        Ok(())
    }
}
