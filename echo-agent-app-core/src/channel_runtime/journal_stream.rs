//! IM 的实时通知只保存日志位置，网络发送不再拥有原始事件队列。
use super::ChannelRenderEvent;
use crate::chat_driver::{ChatDriverEvent, ChatSink};
use crate::chat_event_log::{ChannelEventOrigin, ChatEventEnvelope, ChatEventLog, channel_io};
use echo_agent::error::{ReactError, Result as AgentResult};
use futures::StreamExt;
use std::sync::Arc;

pub(super) struct ChannelJournalSink {
    #[cfg(test)]
    root: String,
    head: tokio::sync::watch::Sender<u64>,
    compact: bool,
    // 与原控制流共同持有 EOF；不因 receiver 关闭取消业务。
    _lifetime: tokio::sync::mpsc::Sender<ChannelRenderEvent>,
}

impl ChannelJournalSink {
    pub(super) async fn attach(
        tx: tokio::sync::mpsc::Sender<ChannelRenderEvent>,
        log: Arc<ChatEventLog>,
        workspace: &str,
        conversation: Option<&str>,
        root: &str,
        input_identity: Option<crate::conversation_input::ConversationInputIdentity>,
        source_epoch: Option<String>,
    ) -> Result<(Arc<dyn ChatSink>, crate::chat_event_log::ChannelEventOrigin), String> {
        let workspace = workspace.to_string();
        let conversation = conversation.map(ToString::to_string);
        let root = root.to_string();
        #[cfg(test)]
        let trace_root = root.clone();
        let (mut reader, origin, compact) = channel_io(move || {
            let reader = log.channel_reader(&workspace, conversation.as_deref(), &root)?;
            let origin = reader.origin()?;
            let compact = origin.uses_compact_im_output()?;
            if let Some(conversation) = conversation.as_deref() {
                log.record_channel_delivery_at(
                    &workspace,
                    conversation,
                    &root,
                    crate::channel_delivery::ChannelDeliveryFact::ProjectionStarted {
                        delivery_id: format!("echo-projection:{root}"),
                        source_after: reader.position(),
                        input_identity,
                        source_epoch,
                    },
                    Some(&origin),
                )?;
            } else if compact {
                return Err(crate::chat_event_log::ChatEventLogError::InvalidIdentity(
                    "compact IM output requires a conversation".into(),
                ));
            }
            Ok::<_, crate::chat_event_log::ChatEventLogError>((reader, origin, compact))
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
        let source_origin = origin.clone();
        let (head, mut changed) = tokio::sync::watch::channel(reader.position());
        let source = async_stream::try_stream! {
            yield ChannelRenderEvent::Origin(source_origin.clone());
            let mut compact_after = (reader.position(), u64::MAX);
            loop {
                let target = *changed.borrow_and_update();
                if compact {
                    let mut selected = compact_source(&source_origin, &mut compact_after, target);
                    while let Some(event) = selected.next().await {
                        yield event?;
                    }
                } else { while reader.position() < target {
                    let before = reader.position();
                    let (next, batch) = crate::chat_event_log::channel_io(move || {
                        let batch = reader.read_batch_through(target);
                        (reader, batch)
                    }).await.map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                    reader = next;
                    let batch = batch.map_err(|error| {
                        echo_agent::error::ReactError::Other(error.to_string())
                    })?;
                    if reader.position() <= before {
                        Err(echo_agent::error::ReactError::Other("IM journal read made no progress before its published head".into()))?;
                    }
                    for envelope in batch {
                        if render_event(&envelope.payload) {
                            #[cfg(test)]
                            if public_event(&envelope.payload) {
                                super::trace_channel_boundary("journal.source.read-public");
                            }
                            yield ChannelRenderEvent::JournalRead(Box::new(envelope));
                        }
                    }
                    tokio::task::yield_now().await;
                } }
                if changed.changed().await.is_err() { break; }
            }
        }
        .boxed();
        // 只在 driver 启动前注册一次 source；后继数量与此控制队列容量无关。
        let _ = tx.send(ChannelRenderEvent::Source(source)).await;
        Ok((
            Arc::new(Self {
                #[cfg(test)]
                root: trace_root,
                head,
                compact,
                _lifetime: tx,
            }),
            origin,
        ))
    }
}

fn compact_source<'a>(
    origin: &'a ChannelEventOrigin,
    after: &'a mut (u64, u64),
    through: u64,
) -> futures::stream::BoxStream<'a, AgentResult<ChannelRenderEvent>> {
    async_stream::try_stream! {
        while after.0 < through || (after.0 == through && after.1 != u64::MAX) {
            let capture = origin.clone();
            let cursor = *after;
            let output = channel_io(move || capture.read_compact_im_output(cursor, through))
                .await
                .map_err(ReactError::Other)?
                .map_err(|error| ReactError::Other(error.to_string()))?;
            let Some((next, output)) = output else {
                *after = (through, u64::MAX);
                break;
            };
            *after = next;
            yield ChannelRenderEvent::CompactOutput(next, output);
        }
    }
    .boxed()
}

pub(super) fn compact_terminal_source(
    origin: &ChannelEventOrigin,
    cursor: Option<(u64, u64)>,
) -> futures::stream::BoxStream<'_, AgentResult<ChannelRenderEvent>> {
    async_stream::try_stream! {
        let capture = origin.clone();
        let through = channel_io(move || capture.seal_compact_im_terminal())
            .await
            .map_err(ReactError::Other)?
            .map_err(|error| ReactError::Other(error.to_string()))?;
        let mut after = cursor.unwrap_or((origin.compact_im_after(), u64::MAX));
        let mut selected = compact_source(origin, &mut after, through);
        while let Some(event) = selected.next().await {
            yield event?;
        }
    }
    .boxed()
}

pub(super) fn recovered_source(
    log: Arc<ChatEventLog>,
    workspace: String,
    conversation: String,
    root: String,
    after: u64,
    outcome: Option<crate::chat_driver::TurnOutcome>,
    render_terminal_notice: bool,
) -> futures::stream::BoxStream<'static, echo_agent::error::Result<ChannelRenderEvent>> {
    async_stream::try_stream! {
        let capture = Arc::clone(&log);
        let scope = (workspace.clone(), conversation.clone(), root.clone());
        let compact = channel_io(move || {
            let origin = capture.channel_existing_origin(&scope.0, &scope.1, &scope.2)?;
            Ok::<_, crate::chat_event_log::ChatEventLogError>(
                origin.uses_compact_im_output()?.then_some(origin),
            )
        }).await.map_err(ReactError::Other)?.map_err(|error| ReactError::Other(error.to_string()))?;
        if let Some(origin) = compact {
            yield ChannelRenderEvent::Origin(origin.clone());
            let capture = origin.clone();
            let has_terminal_receipt = outcome.is_some();
            let through = channel_io(move || {
                if has_terminal_receipt { capture.seal_compact_im_terminal() } else { capture.compact_im_head() }
            }).await.map_err(ReactError::Other)?.map_err(|error| ReactError::Other(error.to_string()))?;
            let mut cursor = (after, u64::MAX);
            let mut selected = compact_source(&origin, &mut cursor, through);
            while let Some(event) = selected.next().await { yield event?; }
        } else {
        let mut reader = crate::chat_event_log::channel_io(move || log.channel_reader_after(&workspace, Some(&conversation), &root, after))
            .await.map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
        yield ChannelRenderEvent::Origin(reader.origin().map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?);
        loop {
            let before = reader.position();
            let (next, batch) = crate::chat_event_log::channel_io(move || { let batch = reader.read_batch(); (reader, batch) })
                .await.map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            reader = next;
            for event in batch.map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))? {
                if render_event(&event.payload) { yield ChannelRenderEvent::JournalRead(Box::new(event)); }
            }
            if reader.position() == before { break; }
        }
        }
        match outcome {
            Some(outcome) if render_terminal_notice => yield ChannelRenderEvent::Terminal(outcome),
            Some(outcome) => yield ChannelRenderEvent::TerminalWithoutNotice(outcome),
            None => yield ChannelRenderEvent::ObservationFailed(echo_agent::error::ReactError::Other(
                "Original IM projection has no confirmed physical terminal receipt".into())),
        }
    }.boxed()
}

pub(super) fn snapshot_source(
    origin: crate::chat_event_log::ChannelEventOrigin,
) -> futures::stream::BoxStream<'static, echo_agent::error::Result<ChannelRenderEvent>> {
    async_stream::try_stream! {
        let capture=origin.clone();
        let compact = channel_io(move || capture.uses_compact_im_output())
            .await.map_err(ReactError::Other)?.map_err(|error| ReactError::Other(error.to_string()))?;
        if compact {
            yield ChannelRenderEvent::Origin(origin.clone());
            let capture = origin.clone();
            let through = channel_io(move || capture.compact_im_head())
                .await.map_err(ReactError::Other)?.map_err(|error| ReactError::Other(error.to_string()))?;
            let mut after = (origin.compact_im_after(), u64::MAX);
            let mut selected = compact_source(&origin, &mut after, through);
            while let Some(event) = selected.next().await { yield event?; }
            return;
        }
        let capture=origin.clone();
        let mut reader=crate::chat_event_log::channel_io(move ||capture.snapshot_reader()).await.map_err(echo_agent::error::ReactError::Other)?.map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        yield ChannelRenderEvent::Origin(origin);
        loop {
            let before=reader.position();
            let (next,batch)=crate::chat_event_log::channel_io(move || {let batch=reader.read_batch();(reader,batch)}).await.map_err(echo_agent::error::ReactError::Other)?;
            reader=next;
            for event in batch.map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))? {
                if render_event(&event.payload) {yield ChannelRenderEvent::JournalRead(Box::new(event));}
            }
            if reader.position()==before {break;}
            tokio::task::yield_now().await;
        }
    }.boxed()
}

impl ChatSink for ChannelJournalSink {
    fn on_event(&self, _event: ChatDriverEvent) -> bool {
        // 生产入口由 JournaledChatSink 调用 on_journaled_event。
        true
    }
    fn on_journaled_event(&self, envelope: ChatEventEnvelope) -> bool {
        #[cfg(test)]
        if public_event(&envelope.payload) {
            super::trace_channel_boundary(if envelope.root_turn_id == self.root {
                "journal.accept-public.same-root"
            } else {
                "journal.accept-public.other-root"
            });
        }

        // Private reasoning/tool/usage facts are already durable. Only a
        // public qualification advances this projection's wakeup boundary.
        if public_event(&envelope.payload)
            || (self.compact
                && matches!(&envelope.payload, ChatDriverEvent::TurnStatus { status }
                if crate::chat_event_log::turn_status_is_terminal(status)))
        {
            self.head
                .send_modify(|head| *head = (*head).max(envelope.sequence));
        }
        true
    }
}

fn public_event(event: &ChatDriverEvent) -> bool {
    use echo_agent::agent::{AgentEvent, AssistantPhase};
    match event {
        ChatDriverEvent::Agent(envelope) => match &envelope.payload {
            AgentEvent::AssistantMessage { block } => matches!(
                block.phase,
                AssistantPhase::Commentary | AssistantPhase::PartialAnswer
            ),
            AgentEvent::FinalAnswer(_) | AgentEvent::Cancelled | AgentEvent::Error { .. } => true,
            _ => false,
        },
        // HITL 的原 provider 负责唯一提示与 response_target；journal 中的 GUI
        // observation 不能再投递一份缺少 /reply target 的提示。
        _ => false,
    }
}

fn render_event(event: &ChatDriverEvent) -> bool {
    use echo_agent::agent::{AgentEvent, AssistantPhase};
    public_event(event)
        || matches!(
            event,
            ChatDriverEvent::Agent(envelope)
                if matches!(&envelope.payload, AgentEvent::AssistantMessage { block }
                    if block.phase == AssistantPhase::Unknown)
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_event_log::{ChatEventRetention, ChatSurface, bind_surface_chat_sink};
    use echo_agent::agent::{
        AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
    };

    #[tokio::test]
    async fn slow_reader_preserves_more_than_4096_events_and_large_raw_payload()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            temp.path().join("events"),
            ChatEventRetention {
                max_replay_events: 8,
                ..Default::default()
            },
        )?);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let (inner, _origin) = ChannelJournalSink::attach(
            tx,
            log.clone(),
            "workspace",
            Some("conversation"),
            "root",
            None,
            None,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let Some(ChannelRenderEvent::Source(mut source)) = rx.recv().await else {
            return Err(anyhow::anyhow!("missing journal source"));
        };
        let tools = Arc::new(
            crate::tool_execution::ToolExecutionRepository::without_initialization(
                temp.path().join("tools"),
            ),
        );
        let sink = bind_surface_chat_sink(
            ChatSurface::Channel,
            inner,
            log.clone(),
            tools,
            "workspace",
            Some("conversation".into()),
            "root",
        );
        let identity =
            EventIdentity::new("stream", "root")?.with_conversation_id("conversation")?;
        for sequence in 1..=5000 {
            let event = AgentEvent::AssistantMessage {
                block: AssistantMessageBlock {
                    provider_source: None,
                    block_id: "reasoning".into(),
                    request_id: "request".into(),
                    sequence,
                    phase: AssistantPhase::Reasoning,
                    delta: if sequence == 1 {
                        "原始思考🙂".repeat(100_000)
                    } else {
                        "x".into()
                    },
                    complete: sequence == 5000,
                    provider: None,
                    reasoning: None,
                },
            };
            assert!(
                sink.on_event(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                    &identity, sequence, None, event
                )?)))
            );
        }
        assert!(
            sink.on_event(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                &identity,
                5001,
                None,
                AgentEvent::FinalAnswer("confirmed".into())
            )?)))
        );
        assert!(
            log.replay("workspace", Some("conversation"), "root", 0)?
                .truncated
        );
        drop(sink);
        assert!(matches!(
            source.next().await.transpose()?,
            Some(ChannelRenderEvent::Origin(_))
        ));
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), source.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing confirmed body"))??;
        let ChannelRenderEvent::JournalRead(event) = event else {
            return Err(anyhow::anyhow!("missing original envelope"));
        };
        assert_eq!(event.sequence, 5002);
        assert!(
            matches!(event.payload, ChatDriverEvent::Agent(agent) if matches!(&agent.payload, AgentEvent::FinalAnswer(text) if text == "confirmed"))
        );
        assert!(source.next().await.is_none());
        Ok(())
    }
}
