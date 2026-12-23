//! 原生消息消费与真实journal重开；测试不发送任何外部渠道消息。
use super::{ChannelRenderEvent, ChannelSurfaceSink, aggregate_by_sentence};
use crate::chat_driver::{ChatDriverEvent, ChatSink, TurnOutcome};
use echo_agent::agent::{
    AgentEvent, AssistantMessageBlock, AssistantPhase, CancellationToken, EventEnvelope,
    EventIdentity,
};
use echo_agent::channels::ChatType;
use futures::{FutureExt, StreamExt, TryStreamExt};

fn agent_event(sequence: u64, payload: AgentEvent) -> echo_agent::error::Result<ChatDriverEvent> {
    let identity = EventIdentity::new("native-im-stream", "native-im-turn")?
        .with_conversation_id("native-conversation")?;
    Ok(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
        &identity, sequence, None, payload,
    )?)))
}

fn block(phase: AssistantPhase, text: &str, sequence: u64, complete: bool) -> AgentEvent {
    AgentEvent::AssistantMessage {
        block: AssistantMessageBlock {
            provider_source: None,
            block_id: format!("block-{sequence}"),
            request_id: "request-original".into(),
            sequence,
            phase,
            delta: text.into(),
            complete,
            provider: Some("native-test".into()),
            reasoning: None,
        },
    }
}

fn render(event: ChatDriverEvent) -> echo_agent::error::Result<ChannelRenderEvent> {
    Ok(ChannelRenderEvent::Driver(event))
}

async fn texts(
    events: Vec<echo_agent::error::Result<ChannelRenderEvent>>,
) -> anyhow::Result<Vec<String>> {
    let output = aggregate_by_sentence(
        futures::stream::iter(events).boxed(),
        "qqbot".into(),
        "local-test".into(),
        ChatType::Direct,
    )
    .await;
    Ok(output.map_ok(|message| message.text).try_collect().await?)
}

#[test]
fn native_sink_keeps_reasoning_signature_and_original_envelope_order() -> anyhow::Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(super::TEST_EVENT_CAPTURE_CAPACITY);
    let sink = ChannelSurfaceSink::new(tx, CancellationToken::new());
    let mut reasoning = block(AssistantPhase::Reasoning, "", 1, false);
    if let AgentEvent::AssistantMessage { block } = &mut reasoning {
        block.reasoning = Some(echo_agent::llm::types::ReasoningBlock::Signed {
            thinking: "原生思考🙂".into(),
            signature: "signature-original".into(),
        });
    }
    let events = [
        agent_event(1, reasoning)?,
        agent_event(2, block(AssistantPhase::Commentary, "公开汇报。", 2, true))?,
    ];
    for event in &events {
        assert!(sink.on_event(event.clone()));
    }
    assert!(sink.on_event(agent_event(4, AgentEvent::FinalAnswer("确认回答".into()))?));
    for expected in events {
        let ChannelRenderEvent::Driver(actual) = rx.try_recv()? else {
            return Err(anyhow::anyhow!("原生事件失去原envelope"));
        };
        assert_eq!(
            serde_json::to_value(actual)?,
            serde_json::to_value(expected)?
        );
    }
    let ChannelRenderEvent::Driver(ChatDriverEvent::Agent(final_event)) = rx.try_recv()? else {
        return Err(anyhow::anyhow!("原确认回答未按顺序交付"));
    };
    assert!(matches!(final_event.payload, AgentEvent::FinalAnswer(_)));
    assert!(rx.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn native_public_blocks_preserve_order_and_hide_internal_tools() -> anyhow::Result<()> {
    let before = agent_event(
        1,
        block(AssistantPhase::Commentary, "先核对原文件。", 1, true),
    )?;
    let after = agent_event(
        3,
        block(AssistantPhase::PartialAnswer, "已找到具体问题。", 3, true),
    )?;
    let final_answer = agent_event(6, AgentEvent::FinalAnswer("最终确认回答🙂".into()))?;
    let events = vec![
        render(before.clone()),
        render(before),
        render(agent_event(
            2,
            AgentEvent::ToolCall {
                call_id: "call-original".into(),
                invocation: echo_agent::agent::ToolInvocation {
                    requested_name: "read_file".into(),
                    requested_args: serde_json::json!({"path":"src/main.rs"}),
                    name: "read_file".into(),
                    args: serde_json::json!({"path":"src/main.rs"}),
                    rewrites: Vec::new(),
                },
            },
        )?),
        render(after),
        render(agent_event(
            4,
            block(AssistantPhase::FinalAnswer, "未校验候选，不能发送", 4, true),
        )?),
        render(final_answer.clone()),
        render(final_answer),
        Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)),
    ];
    let output = texts(events).await?;
    assert_eq!(
        output,
        vec!["先核对原文件。", "已找到具体问题。", "最终确认回答🙂"]
    );
    assert!(!output.concat().contains("call-original"));
    assert!(!output.concat().contains("未校验候选"));
    Ok(())
}

#[tokio::test]
async fn native_unknown_text_is_released_only_when_same_block_is_classified_commentary()
-> anyhow::Result<()> {
    let initial = block(AssistantPhase::Unknown, "明确工具前汇报。", 1, false);
    let mut classified = block(AssistantPhase::Commentary, "", 2, true);
    if let AgentEvent::AssistantMessage { block } = &mut classified {
        block.block_id = "block-1".into();
    }
    let output = texts(vec![
        render(agent_event(1, initial)?),
        render(agent_event(2, classified)?),
        Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)),
    ])
    .await?;
    assert_eq!(output, vec!["明确工具前汇报。"]);
    Ok(())
}

#[tokio::test]
async fn recovered_journal_qualifies_the_same_block_before_rendering_its_prefix()
-> anyhow::Result<()> {
    use crate::chat_event_log::ChatEventLog;

    for (phase, expected) in [
        (AssistantPhase::Commentary, "未归类前缀🙂可公开正文"),
        (AssistantPhase::PartialAnswer, "可公开正文"),
    ] {
        let temp = tempfile::tempdir()?;
        let log = std::sync::Arc::new(ChatEventLog::open(temp.path(), Default::default())?);
        for (sequence, mut payload) in [
            (1, block(AssistantPhase::Unknown, "未归类前缀🙂", 0, false)),
            (2, block(phase, "可公开正文", 1, false)),
            (3, block(phase, "", 1, true)),
        ] {
            if let AgentEvent::AssistantMessage { block } = &mut payload {
                block.block_id = "stable-body".into();
            }
            log.append(
                "native-workspace",
                Some("native-conversation"),
                "native-im-turn",
                agent_event(sequence, payload)?,
            )?;
        }
        let source = super::journal_stream::recovered_source(
            log,
            "native-workspace".into(),
            "native-conversation".into(),
            "native-im-turn".into(),
            0,
            Some(TurnOutcome::Completed),
            false,
        );
        let rendered = aggregate_by_sentence(
            source,
            "qqbot".into(),
            "local-test".into(),
            ChatType::Direct,
        )
        .await
        .map_ok(|message| message.text)
        .try_collect::<Vec<_>>()
        .await?;
        assert_eq!(rendered, vec![expected]);
    }
    Ok(())
}

#[tokio::test]
async fn compact_im_recovers_public_output_and_retires_it_after_projection() -> anyhow::Result<()> {
    use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase};
    use crate::chat_event_log::ChatEventLog;
    use crate::state::transcript::TranscriptStore;
    use std::sync::Arc;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("state.sqlite");
    let workspace = "native-workspace";
    let conversation = "native-conversation";
    let turn = "native-im-turn";
    let projection = format!("echo-projection:{turn}");
    let store = TranscriptStore::open(&path, "product", workspace)?;
    crate::state::sqlite::ensure_workspace_schema(store.database())?;
    let log = ChatEventLog::from_database(store.database().clone())?;
    log.record_channel_delivery(
        workspace,
        conversation,
        turn,
        Fact::ProjectionStarted {
            delivery_id: projection.clone(),
            source_after: 0,
            input_identity: None,
            source_epoch: None,
        },
    )?;
    store.create_conversation(conversation, 1)?;
    for (sequence, phase, body) in [
        (1, AssistantPhase::Unknown, "前缀"),
        (2, AssistantPhase::Commentary, "已公开"),
        (3, AssistantPhase::Unknown, "私有尾部"),
    ] {
        let mut payload = block(phase, body, sequence, false);
        if let AgentEvent::AssistantMessage { block } = &mut payload {
            block.block_id = "stage".into();
        }
        log.append(
            workspace,
            Some(conversation),
            turn,
            agent_event(sequence, payload)?,
        )?;
    }
    log.append(
        workspace,
        Some(conversation),
        turn,
        agent_event(4, AgentEvent::Cancelled)?,
    )?;
    log.record_channel_delivery(
        workspace,
        conversation,
        turn,
        Fact::Prepared {
            delivery_id: "in-flight".into(),
            text: "发送结果待确认".into(),
            destination: "peer".into(),
            is_hitl: false,
        },
    )?;
    log.record_channel_delivery(
        workspace,
        conversation,
        turn,
        Fact::Started {
            delivery_id: "in-flight".into(),
        },
    )?;
    drop(log);
    drop(store);

    let store = TranscriptStore::open(&path, "product", workspace)?;
    let log = Arc::new(ChatEventLog::from_existing_database(
        store.database().clone(),
    )?);
    log.recover_channel_delivery_attempts(workspace, conversation, turn)?;
    assert_eq!(
        log.channel_delivery_phase(workspace, conversation, turn, "in-flight")?,
        Some(ChannelDeliveryPhase::Unknown)
    );
    assert!(
        log.next_channel_delivery(workspace, conversation, turn)?
            .is_none()
    );
    let after = log
        .channel_projection_after(workspace, conversation, turn)?
        .ok_or_else(|| anyhow::anyhow!("missing original projection position"))?;
    let source = super::journal_stream::recovered_source(
        log.clone(),
        workspace.into(),
        conversation.into(),
        turn.into(),
        after,
        Some(TurnOutcome::Cancelled),
        true,
    );
    let output = aggregate_by_sentence(
        source,
        "qqbot".into(),
        "local-test".into(),
        ChatType::Direct,
    )
    .await
    .map_ok(|message| message.text)
    .try_collect::<Vec<_>>()
    .await?;
    assert_eq!(output, ["前缀已公开", "本次处理已取消。"]);

    log.record_channel_delivery(
        workspace,
        conversation,
        turn,
        Fact::ProjectionSettled {
            delivery_id: projection,
        },
    )?;
    assert_eq!(
        log.channel_projection_after(workspace, conversation, turn)?,
        None
    );
    log.append(
        workspace,
        Some(conversation),
        turn,
        agent_event(5, AgentEvent::FinalAnswer("迟到的正文".into()))?,
    )?;
    let remaining = store.database().read_blocking(None, |connection| {
        connection
            .query_row("SELECT count(*) FROM echo_product_im_output", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    assert_eq!(remaining, 0);
    Ok(())
}

#[test]
fn compact_im_settlement_before_transcript_creation_retires_only_its_marker() -> anyhow::Result<()>
{
    use crate::channel_delivery::ChannelDeliveryFact as Fact;
    use crate::chat_event_log::ChatEventLog;
    use crate::state::transcript::TranscriptStore;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("state.sqlite");
    let workspace = "native-workspace";
    let conversation = "native-conversation";
    let store = TranscriptStore::open(&path, "product", workspace)?;
    crate::state::sqlite::ensure_workspace_schema(store.database())?;
    let log = ChatEventLog::from_database(store.database().clone())?;
    for turn in ["failed-before-transcript", "another-pending-turn"] {
        log.record_channel_delivery(
            workspace,
            conversation,
            turn,
            Fact::ProjectionStarted {
                delivery_id: format!("echo-projection:{turn}"),
                source_after: 0,
                input_identity: None,
                source_epoch: None,
            },
        )?;
    }
    log.record_channel_delivery(
        workspace,
        conversation,
        "failed-before-transcript",
        Fact::ProjectionSettled {
            delivery_id: "echo-projection:failed-before-transcript".into(),
        },
    )?;
    drop(log);
    drop(store);

    let store = TranscriptStore::open(&path, "product", workspace)?;
    let log = ChatEventLog::from_existing_database(store.database().clone())?;
    assert_eq!(
        log.channel_projection_after(workspace, conversation, "failed-before-transcript")?,
        None
    );
    assert_eq!(
        log.channel_projection_after(workspace, conversation, "another-pending-turn")?,
        Some(0)
    );
    let remaining = || {
        store.database().read_blocking(None, |connection| {
            let (count, root): (i64, String) = connection
                .query_row(
                    "SELECT count(*), min(root_turn_id) FROM echo_product_im_output",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok((count, root))
        })
    };
    assert_eq!(remaining()?, (1, "another-pending-turn".to_string()));
    log.record_channel_delivery(
        workspace,
        "other-conversation",
        "other-root",
        Fact::ProjectionStarted {
            delivery_id: "echo-projection:other-root".into(),
            source_after: 0,
            input_identity: None,
            source_epoch: None,
        },
    )?;
    log.remove_conversation(workspace, conversation)?;
    assert_eq!(remaining()?, (1, "other-root".to_string()));
    log.remove_workspace(workspace)?;
    let count = store.database().read_blocking(None, |connection| {
        connection
            .query_row("SELECT count(*) FROM echo_product_im_output", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    assert_eq!(count, 0);
    Ok(())
}

#[tokio::test]
async fn native_candidate_and_confirmed_answer_never_close_the_original_foreground()
-> anyhow::Result<()> {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.send(render(agent_event(
        1,
        block(AssistantPhase::FinalAnswer, "候选", 1, true),
    )?))
    .await
    .map_err(|_| anyhow::anyhow!("native test channel closed"))?;
    let events = futures::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|event| (event, rx))
    })
    .boxed();
    let mut output = aggregate_by_sentence(
        events,
        "qqbot".into(),
        "local-test".into(),
        ChatType::Direct,
    )
    .await;
    assert!(
        output.next().now_or_never().is_none(),
        "块complete不能制造已确认回答或关闭原foreground"
    );
    tx.send(render(agent_event(
        2,
        AgentEvent::FinalAnswer("原执行已确认回答".into()),
    )?))
    .await
    .map_err(|_| anyhow::anyhow!("native test channel closed"))?;
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), output.next())
            .await
            .map_err(|_| anyhow::anyhow!("OLD channel renderer swallowed the runtime-confirmed answer before the original foreground Terminal was sent"))?
            .transpose()?
            .map(|message| message.text)
            .as_deref(),
        Some("原执行已确认回答")
    );
    assert!(
        output.next().now_or_never().is_none(),
        "确认回答不关闭foreground"
    );
    tx.send(Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)))
        .await
        .map_err(|_| anyhow::anyhow!("native test channel closed"))?;
    // Sender remains live: only the actual Terminal may close this renderer.
    let after_terminal = tokio::time::timeout(std::time::Duration::from_secs(1), output.next())
        .await
        .map_err(|_| {
            anyhow::anyhow!("original foreground Terminal did not close the channel renderer")
        })?;
    assert!(after_terminal.is_none());
    Ok(())
}

#[tokio::test]
async fn native_candidate_or_unknown_never_publishes_without_confirmed_final() -> anyhow::Result<()>
{
    for phase in [
        AssistantPhase::FinalAnswer,
        AssistantPhase::Unknown,
        AssistantPhase::Reasoning,
    ] {
        let output = texts(vec![
            render(agent_event(1, block(phase, "未确认内容", 1, true))?),
            Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)),
        ])
        .await?;
        assert!(output.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn native_failed_cancelled_or_receipt_eof_never_releases_unconfirmed_candidate()
-> anyhow::Result<()> {
    for terminal in [
        Some(TurnOutcome::Cancelled),
        Some(TurnOutcome::Failed(
            echo_agent::error::AgentFailure::message("test-failed", "原结算失败"),
        )),
        None,
    ] {
        let mut events = vec![render(agent_event(
            1,
            block(AssistantPhase::FinalAnswer, "不得发送的候选正文", 1, true),
        )?)];
        if let Some(outcome) = terminal {
            events.push(Ok(ChannelRenderEvent::Terminal(outcome)));
        }
        let output = texts(events).await?;
        assert!(!output.concat().contains("不得发送的候选正文"));
    }
    Ok(())
}

#[tokio::test]
async fn native_real_journal_reopen_preserves_signature_block_coordinates_and_replay_order()
-> anyhow::Result<()> {
    use crate::chat_event_log::{ChatEventLog, ChatEventRetention};
    let temporary = tempfile::tempdir()?;
    let native_reasoning = [
        echo_agent::llm::types::ReasoningBlock::Signed {
            thinking: "signed-original".into(),
            signature: "signature-original".into(),
        },
        echo_agent::llm::types::ReasoningBlock::Redacted {
            data: "redacted-original".into(),
        },
        echo_agent::llm::types::ReasoningBlock::Opaque {
            provider: "responses".into(),
            id: "opaque-item-original".into(),
            data: "encrypted-original".into(),
            summary: vec!["provider-summary-original".into()],
        },
    ];
    let mut original = Vec::new();
    for (index, reasoning) in native_reasoning.into_iter().enumerate() {
        let sequence = u64::try_from(index)?.saturating_add(1);
        let mut payload = block(AssistantPhase::Reasoning, "", sequence, true);
        if let AgentEvent::AssistantMessage { block } = &mut payload {
            block.reasoning = Some(reasoning);
        }
        original.push(agent_event(sequence, payload)?);
    }
    original.push(agent_event(
        4,
        block(AssistantPhase::Commentary, "reopened progress", 4, true),
    )?);
    original.push(agent_event(
        5,
        AgentEvent::FinalAnswer("reopened confirmed answer".into()),
    )?);
    let hashes;
    {
        let log = ChatEventLog::open(temporary.path(), ChatEventRetention::default())?;
        hashes = original
            .iter()
            .map(|event| {
                log.append(
                    "native-workspace",
                    Some("native-conversation"),
                    "native-im-turn",
                    event.clone(),
                )
                .map(|event| event.content_hash)
            })
            .collect::<Result<Vec<_>, _>>()?;
    }
    let reopened = ChatEventLog::open(temporary.path(), ChatEventRetention::default())?;
    let replay = reopened.replay(
        "native-workspace",
        Some("native-conversation"),
        "native-im-turn",
        0,
    )?;
    assert_eq!(replay.events.len(), original.len());
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let sink = ChannelSurfaceSink::new(tx, CancellationToken::new());
    for ((actual, expected), hash) in replay.events.iter().zip(&original).zip(hashes) {
        assert_eq!(actual.content_hash, hash);
        assert_eq!(
            serde_json::to_value(&actual.payload)?,
            serde_json::to_value(expected)?
        );
        assert!(sink.on_journaled_event(actual.clone()));
        let ChannelRenderEvent::Journaled(delivered) = rx.try_recv()? else {
            return Err(anyhow::anyhow!("重开事件失去journal坐标"));
        };
        assert_eq!(
            serde_json::to_value(&delivered)?,
            serde_json::to_value(actual)?
        );
    }
    let origin = reopened
        .channel_reader_after(
            "native-workspace",
            Some("native-conversation"),
            "native-im-turn",
            0,
        )?
        .origin()?;
    let mut events = vec![Ok(ChannelRenderEvent::Origin(origin))];
    for event in replay.events {
        events.push(Ok(ChannelRenderEvent::Journaled(Box::new(event.clone()))));
        events.push(Ok(ChannelRenderEvent::Journaled(Box::new(event))));
    }
    events.push(Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)));
    assert_eq!(
        texts(events).await?,
        vec!["reopened progress", "reopened confirmed answer"]
    );
    Ok(())
}

#[test]
fn native_more_than_512_deltas_preserve_coordinates_with_a_drained_reader() -> anyhow::Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(super::TEST_EVENT_CAPTURE_CAPACITY);
    let cancel = CancellationToken::new();
    let sink = ChannelSurfaceSink::new(tx, cancel.clone());
    for sequence in 1..=513 {
        let mut delta = block(AssistantPhase::Commentary, "x", sequence, false);
        if let AgentEvent::AssistantMessage { block } = &mut delta {
            block.block_id = "stable-block".into();
        }
        let event = agent_event(sequence, delta)?;
        assert!(sink.on_event(event.clone()));
        let ChannelRenderEvent::Driver(delivered) = rx.try_recv()? else {
            return Err(anyhow::anyhow!("native delta identity lost"));
        };
        assert_eq!(
            serde_json::to_value(delivered)?,
            serde_json::to_value(event)?
        );
    }
    assert!(!cancel.is_cancelled());
    assert!(sink.on_event(agent_event(
        514,
        AgentEvent::FinalAnswer("confirmed".into())
    )?));
    assert!(
        matches!(rx.try_recv()?, ChannelRenderEvent::Driver(ChatDriverEvent::Agent(envelope)) if matches!(&envelope.payload, AgentEvent::FinalAnswer(_)))
    );
    Ok(())
}

fn scoped_event(
    stream: &str,
    turn: &str,
    sequence: u64,
    payload: AgentEvent,
) -> echo_agent::error::Result<ChatDriverEvent> {
    Ok(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
        &EventIdentity::new(stream, turn)?,
        sequence,
        None,
        payload,
    )?)))
}

#[tokio::test]
async fn native_confirmed_execution_a_stays_before_execution_b_progress_and_cancel()
-> anyhow::Result<()> {
    let output = texts(vec![
        render(scoped_event(
            "stream-a",
            "turn-a",
            1,
            block(AssistantPhase::FinalAnswer, "candidate-a", 1, true),
        )?),
        render(scoped_event(
            "stream-a",
            "turn-a",
            2,
            AgentEvent::FinalAnswer("confirmed-a".into()),
        )?),
        render(scoped_event(
            "stream-b",
            "turn-b",
            1,
            block(AssistantPhase::Commentary, "progress-b", 1, true),
        )?),
        render(scoped_event(
            "stream-b",
            "turn-b",
            2,
            block(AssistantPhase::FinalAnswer, "candidate-b", 2, true),
        )?),
        Ok(ChannelRenderEvent::Prompt(
            "/reply original-target answer".into(),
        )),
        Ok(ChannelRenderEvent::Terminal(TurnOutcome::Cancelled)),
    ])
    .await?;
    assert_eq!(output.first().map(String::as_str), Some("confirmed-a"));
    assert_eq!(output.get(1).map(String::as_str), Some("progress-b"));
    assert_eq!(
        output.get(2).map(String::as_str),
        Some("/reply original-target answer")
    );
    assert!(
        output
            .last()
            .is_some_and(|value| value == "本次处理已取消。")
    );
    assert!(!output.concat().contains("candidate"));
    Ok(())
}

#[tokio::test]
async fn native_confirmed_answer_and_cancellation_both_survive_exhausted_ordinary_output()
-> anyhow::Result<()> {
    // 只构造旧版已有的render事件，最终沿原aggregate/transport生成OutboundMessage。
    // 原展示总条数不再吞掉后继确认回答或取消通知。
    let mut events = (0..256)
        .map(|index| Ok(ChannelRenderEvent::Prompt(format!("message-{index}"))))
        .collect::<Vec<_>>();
    events.push(render(agent_event(
        1,
        block(
            AssistantPhase::FinalAnswer,
            "unconfirmed-candidate",
            1,
            true,
        ),
    )?));
    events.push(render(agent_event(
        2,
        AgentEvent::FinalAnswer("original confirmed answer".into()),
    )?));
    events.push(Ok(ChannelRenderEvent::Terminal(TurnOutcome::Cancelled)));
    let output = aggregate_by_sentence(
        futures::stream::iter(events).boxed(),
        "feishu".into(),
        "local-test".into(),
        ChatType::Direct,
    )
    .await
    .map_ok(|message| message.text)
    .try_collect::<Vec<_>>()
    .await?;
    assert_eq!(output.len(), 258);
    assert_eq!(
        output
            .iter()
            .filter(|value| value.contains("original confirmed answer"))
            .count(),
        1
    );
    assert_eq!(output.last().map(String::as_str), Some("本次处理已取消。"));
    assert!(!output.concat().contains("unconfirmed-candidate"));
    Ok(())
}

#[tokio::test]
async fn native_unknown_buffer_is_bounded_and_never_crosses_execution_identity()
-> anyhow::Result<()> {
    let mut classification = block(AssistantPhase::Commentary, "", 2, true);
    if let AgentEvent::AssistantMessage { block } = &mut classification {
        block.block_id = "block-1".into();
    }
    let output = texts(vec![
        render(scoped_event(
            "stream-a",
            "turn-a",
            1,
            block(AssistantPhase::Unknown, "private-a", 1, false),
        )?),
        render(scoped_event("stream-b", "turn-b", 1, classification)?),
        Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)),
    ])
    .await?;
    assert!(output.is_empty());
    let result = texts(vec![render(agent_event(
        1,
        block(
            AssistantPhase::Unknown,
            // 原生产private事件预算为512KiB；构造其精确越界，不扩大可见性。
            &"x".repeat((512_usize * 1024).saturating_add(1)),
            1,
            false,
        ),
    )?)])
    .await;
    assert!(
        result?.is_empty(),
        "unknown content has no public qualification or budget cancellation"
    );
    Ok(())
}

#[tokio::test]
async fn native_incremental_same_block_is_joined_without_losing_or_repeating_deltas()
-> anyhow::Result<()> {
    let mut events = Vec::new();
    for (index, (text, complete)) in [("先", false), ("核对。", false), ("", true)]
        .into_iter()
        .enumerate()
    {
        let sequence = u64::try_from(index)?.saturating_add(1);
        let mut delta = block(AssistantPhase::Commentary, text, sequence, complete);
        if let AgentEvent::AssistantMessage { block } = &mut delta {
            block.block_id = "stable-block".into();
        }
        let event = agent_event(sequence, delta)?;
        events.push(render(event.clone()));
        events.push(render(event));
    }
    events.push(Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)));
    assert_eq!(texts(events).await?, vec!["先核对。"]);
    Ok(())
}

#[tokio::test]
async fn public_messages_accept_zero_first_sequence_and_keep_distinct_boundaries()
-> anyhow::Result<()> {
    for phase in [AssistantPhase::Commentary, AssistantPhase::PartialAnswer] {
        let first = block(phase, "首片完整正文🙂", 0, true);
        let mut second = block(phase, "下一条正文", 0, true);
        if let AgentEvent::AssistantMessage { block } = &mut second {
            block.block_id = "second-original-message".into();
        }
        let output = texts(vec![
            render(agent_event(1, first)?),
            render(agent_event(2, second)?),
            Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)),
        ])
        .await?;
        assert_eq!(output, vec!["首片完整正文🙂", "下一条正文"]);
    }
    Ok(())
}

fn execution_event(
    stream: &str,
    turn: &str,
    execution: &str,
    sequence: u64,
    payload: AgentEvent,
) -> echo_agent::error::Result<ChatDriverEvent> {
    let identity = EventIdentity::new(stream, turn)?.with_execution_id(execution)?;
    Ok(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
        &identity, sequence, None, payload,
    )?)))
}

#[tokio::test]
async fn native_unknown_scope_keeps_same_stream_different_turn_or_execution_isolated()
-> anyhow::Result<()> {
    for same_turn in [false, true] {
        let mut classification = block(AssistantPhase::Commentary, "", 2, true);
        if let AgentEvent::AssistantMessage { block } = &mut classification {
            block.block_id = "block-1".into();
        }
        let output = texts(vec![
            render(execution_event(
                "shared-stream",
                "turn-a",
                "execution-a",
                1,
                block(AssistantPhase::Unknown, "must-stay-in-a", 1, false),
            )?),
            render(execution_event(
                "shared-stream",
                if same_turn { "turn-a" } else { "turn-b" },
                "execution-b",
                2,
                classification,
            )?),
            Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)),
        ])
        .await?;
        assert!(output.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn native_finished_execution_releases_unknown_budget_before_continuation()
-> anyhow::Result<()> {
    for failure in [false, true] {
        let mut events = Vec::new();
        for index in 0..5 {
            let execution = format!("execution-{index}");
            let first_sequence = u64::try_from(index)?.saturating_mul(2).saturating_add(1);
            events.push(render(execution_event(
                "same-stream",
                "same-turn",
                &execution,
                first_sequence,
                block(AssistantPhase::Unknown, &"x".repeat(128 * 1024), 1, false),
            )?));
            let terminal = if failure {
                AgentEvent::error_message("test", "execution failed before confirmation")
            } else {
                AgentEvent::FinalAnswer(format!("confirmed-{index}"))
            };
            events.push(render(execution_event(
                "same-stream",
                "same-turn",
                &execution,
                first_sequence.saturating_add(1),
                terminal,
            )?));
        }
        events.push(Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)));
        let output = texts(events).await?;
        if failure {
            assert!(output.is_empty());
        } else {
            assert_eq!(
                output,
                (0..5)
                    .map(|index| format!("confirmed-{index}"))
                    .collect::<Vec<_>>()
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn native_empty_confirmation_does_not_consume_the_original_execution_slot()
-> anyhow::Result<()> {
    let output = texts(vec![
        render(agent_event(
            1,
            block(AssistantPhase::FinalAnswer, "candidate", 1, true),
        )?),
        render(agent_event(2, AgentEvent::FinalAnswer(String::new()))?),
        render(agent_event(
            3,
            AgentEvent::FinalAnswer("confirmed-original".into()),
        )?),
        Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)),
    ])
    .await?;
    assert_eq!(output, vec!["confirmed-original"]);
    Ok(())
}

#[tokio::test]
async fn native_multiple_confirmed_answers_survive_large_prior_output() -> anyhow::Result<()> {
    let mut events = (0..256)
        .map(|index| Ok(ChannelRenderEvent::Prompt(format!("message-{index}"))))
        .collect::<Vec<_>>();
    events.push(render(scoped_event(
        "quota-stream-a",
        "quota-turn-a",
        1,
        block(AssistantPhase::FinalAnswer, "candidate-a", 1, true),
    )?));
    events.push(render(scoped_event(
        "quota-stream-a",
        "quota-turn-a",
        2,
        AgentEvent::FinalAnswer("confirmed-first".into()),
    )?));
    events.push(render(scoped_event(
        "quota-stream-b",
        "quota-turn-b",
        1,
        AgentEvent::FinalAnswer("confirmed-second".into()),
    )?));
    events.push(Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)));
    let mut output = aggregate_by_sentence(
        futures::stream::iter(events).boxed(),
        "feishu".into(),
        "local-test".into(),
        ChatType::Direct,
    )
    .await;
    let mut messages = Vec::new();
    let mut failed = false;
    while let Some(item) = output.next().await {
        match item {
            Ok(message) => messages.push(message.text),
            Err(error) => {
                failed = error.to_string().contains("reserve exhausted");
                break;
            }
        }
    }
    assert!(!failed);
    assert_eq!(
        messages
            .iter()
            .filter(|text| text.contains("confirmed-first"))
            .count(),
        1
    );
    assert_eq!(
        messages
            .iter()
            .filter(|text| text.contains("confirmed-second"))
            .count(),
        1
    );
    assert_eq!(messages.len(), 258);
    Ok(())
}

#[tokio::test]
async fn native_execution_status_is_trace_only_and_never_confirms_an_answer_or_closes_foreground()
-> anyhow::Result<()> {
    let status = agent_event(
        1,
        AgentEvent::ExecutionStatus(echo_agent::agent::ExecutionStatus {
            execution_id: "original-execution".into(),
            request_id: Some("request-original".into()),
            sequence: 1,
            phase: AgentEvent::Cancelled.phase(),
            status: echo_agent::agent::ExecutionStatusKind::Settled,
            reason: None,
            adapter_generated: false,
        }),
    )?;
    let output = texts(vec![
        render(status.clone()),
        render(status),
        render(agent_event(
            2,
            block(AssistantPhase::Commentary, "TaskRun continues", 2, true),
        )?),
        render(agent_event(
            3,
            block(
                AssistantPhase::FinalAnswer,
                "unconfirmed-candidate",
                3,
                true,
            ),
        )?),
        Ok(ChannelRenderEvent::Terminal(TurnOutcome::Cancelled)),
    ])
    .await?;
    assert_eq!(
        output.first().map(String::as_str),
        Some("TaskRun continues")
    );
    assert_eq!(output.len(), 2);
    assert!(!output.concat().contains("original-execution"));
    assert!(
        output
            .last()
            .is_some_and(|message| message == "本次处理已取消。")
    );
    assert!(!output.concat().contains("unconfirmed-candidate"));
    Ok(())
}

// 只替代外部Agent源；驱动、envelope、sink和渠道发送投影全部使用原生产入口。
#[derive(Clone, Copy, Debug)]
enum OriginalExecutionTail {
    Clean,
    TypedError,
    OrdinaryError,
    Unsettled,
}

struct OriginalTailAgent {
    tail: OriginalExecutionTail,
    confirm_body: bool,
    reached_eof: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl echo_agent::agent::Agent for OriginalTailAgent {
    fn name(&self) -> &str {
        "original-tail-source"
    }
    fn model_name(&self) -> &str {
        "in-memory-script"
    }
    fn system_prompt(&self) -> &str {
        ""
    }
    fn execute_stream_message_with_invocation_context<'a>(
        &'a self,
        _message: echo_agent::llm::types::Message,
        _cancel: CancellationToken,
        _invocation: echo_agent::agent::AgentInvocationContext,
    ) -> futures::future::BoxFuture<
        'a,
        echo_agent::error::Result<
            futures::stream::BoxStream<'a, echo_agent::error::Result<AgentEvent>>,
        >,
    > {
        let tail = self.tail;
        let confirm_body = self.confirm_body;
        let reached_eof = self.reached_eof.clone();
        Box::pin(async move {
            Ok(async_stream::stream! {
                // v03只调用原生typed入口；外部source显式提供自身生命周期，不再借旧适配器补终态。
                let status = |kind| AgentEvent::ExecutionStatus(echo_agent::agent::ExecutionStatus {
                    adapter_generated: false,
                    execution_id: "original-tail-execution".into(),
                    request_id: None,
                    sequence: if kind == echo_agent::agent::ExecutionStatusKind::Started { 0 } else { 1 },
                    phase: if kind == echo_agent::agent::ExecutionStatusKind::Started {
                        echo_agent::agent::AgentPhase::Thinking
                    } else {
                        echo_agent::agent::AgentPhase::Terminal
                    },
                    status: kind,
                    reason: None,
                });
                yield Ok(status(echo_agent::agent::ExecutionStatusKind::Started));
                yield Ok(block(AssistantPhase::FinalAnswer, "unconfirmed-tail-candidate", 1, true));
                if confirm_body {
                    yield Ok(AgentEvent::FinalAnswer("original-tail-answer".into()));
                }
                match tail {
                    OriginalExecutionTail::Clean => {
                        yield Ok(status(echo_agent::agent::ExecutionStatusKind::Settled));
                    },
                    OriginalExecutionTail::TypedError => {
                        yield Ok(AgentEvent::error_message("original-tail", "original typed cleanup failed"));
                        yield Ok(status(echo_agent::agent::ExecutionStatusKind::Failed));
                    },
                    OriginalExecutionTail::OrdinaryError => {
                        yield Err(echo_agent::error::ReactError::Other("original tail producer failed".into()));
                        yield Ok(status(echo_agent::agent::ExecutionStatusKind::Failed));
                    },
                    OriginalExecutionTail::Unsettled => {
                        yield Err(echo_agent::error::ReactError::ExecutionNotSettled {
                            run_id: "original-tail-run".into(), execution_id: Some("original-tail-execution".into()),
                        });
                    },
                }
                reached_eof.store(true, std::sync::atomic::Ordering::SeqCst);
            }.boxed())
        })
    }
}

struct OriginalTailChannelSink {
    surface: ChannelSurfaceSink,
    seen_final: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    statuses: std::sync::Arc<std::sync::Mutex<Vec<echo_agent::agent::ExecutionStatus>>>,
}

#[async_trait::async_trait]
impl echo_agent::runtime::EventSink for OriginalTailChannelSink {
    async fn on_event(
        &self,
        envelope: EventEnvelope,
    ) -> echo_agent::error::Result<echo_agent::runtime::SinkControl> {
        if matches!(&envelope.payload, AgentEvent::FinalAnswer(_)) {
            self.seen_final
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        if let AgentEvent::ExecutionStatus(status) = &envelope.payload {
            self.statuses
                .lock()
                .map_err(|_| {
                    echo_agent::error::ReactError::Other(
                        "test status observation lock poisoned".into(),
                    )
                })?
                .push(status.clone());
        }
        if self
            .surface
            .on_event(ChatDriverEvent::Agent(Box::new(envelope)))
        {
            Ok(echo_agent::runtime::SinkControl::Continue)
        } else {
            Err(echo_agent::error::ReactError::Other(
                "original channel sink rejected an envelope".into(),
            ))
        }
    }
}

async fn original_tail_channel_execution(
    tail: OriginalExecutionTail,
    confirm_body: bool,
) -> anyhow::Result<(
    echo_agent::error::Result<echo_agent::runtime::TurnReceipt>,
    usize,
    bool,
    Vec<String>,
    Vec<echo_agent::agent::ExecutionStatus>,
)> {
    let (tx, rx) = tokio::sync::mpsc::channel(super::TEST_EVENT_CAPTURE_CAPACITY);
    let cancel = CancellationToken::new();
    let seen_final = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reached_eof = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let statuses = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = OriginalTailChannelSink {
        surface: ChannelSurfaceSink::new(tx, cancel.clone()),
        seen_final: seen_final.clone(),
        statuses: statuses.clone(),
    };
    let identity = EventIdentity::new("original-tail-stream", "original-tail-turn")?
        .with_conversation_id("original-tail-conversation")?
        .with_run_id("original-tail-run")?
        .with_execution_id("original-tail-execution")?;
    let request = echo_agent::runtime::TurnRequest::new(identity, "verify original physical tail")
        .mode(echo_agent::runtime::TurnMode::Execute)
        .cancel(cancel.clone());
    let result = echo_agent::runtime::AgentTurnDriver
        .drive(
            &OriginalTailAgent {
                tail,
                confirm_body,
                reached_eof: reached_eof.clone(),
            },
            request,
            &sink,
        )
        .await;
    let outcome = match &result {
        Ok(receipt) => Ok(receipt.outcome.clone()),
        Err(echo_agent::error::ReactError::ExecutionNotSettled {
            run_id,
            execution_id,
        }) => Err(crate::chat_driver::ChatTurnError::Observation {
            run_id: run_id.clone(),
            execution_id: execution_id.clone(),
        }),
        Err(error) => Err(crate::chat_driver::ChatTurnError::Error(error.to_string())),
    };
    drop(sink);
    let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
    terminal_tx
        .send(outcome)
        .map_err(|_| anyhow::anyhow!("original terminal observer unavailable"))?;
    let (prompt_tx, prompt_rx) = tokio::sync::broadcast::channel(1);
    drop(prompt_tx);
    let events = super::channel_render_event_stream(
        rx,
        prompt_rx,
        terminal_rx,
        super::ChannelStreamDropGuard(cancel),
    );
    let mut output = aggregate_by_sentence(
        events,
        "feishu".into(),
        "local-test".into(),
        ChatType::Direct,
    )
    .await;
    let mut delivered = Vec::new();
    while let Some(item) = output.next().await {
        match item {
            Ok(message) => delivered.push(message.text),
            Err(_) => break,
        }
    }
    let observed_statuses = statuses
        .lock()
        .map_err(|_| anyhow::anyhow!("test status observation lock poisoned"))?
        .clone();
    Ok((
        result,
        seen_final.load(std::sync::atomic::Ordering::SeqCst),
        reached_eof.load(std::sync::atomic::Ordering::SeqCst),
        delivered,
        observed_statuses,
    ))
}

#[tokio::test]
async fn native_same_execution_tail_failures_never_publish_success_to_channel_sink()
-> anyhow::Result<()> {
    for tail in [
        OriginalExecutionTail::TypedError,
        OriginalExecutionTail::OrdinaryError,
        OriginalExecutionTail::Unsettled,
    ] {
        let (result, seen_final, reached_eof, delivered, _statuses) =
            original_tail_channel_execution(tail, false).await?;
        assert!(
            reached_eof,
            "the original raw producer must reach physical EOF"
        );
        assert_eq!(
            seen_final, 0,
            "a candidate without runtime publication cannot reach the real channel sink"
        );
        assert!(!delivered.concat().contains("original-tail-answer"));
        assert!(!delivered.concat().contains("unconfirmed-tail-candidate"));
        match tail {
            OriginalExecutionTail::Unsettled => assert!(matches!(result,
                Err(echo_agent::error::ReactError::ExecutionNotSettled { run_id, execution_id })
                    if run_id == "original-tail-run" && execution_id.as_deref() == Some("original-tail-execution"))),
            _ => assert!(
                matches!(result, Ok(receipt) if matches!(receipt.outcome, TurnOutcome::Failed(_)))
            ),
        }
    }
    Ok(())
}

#[tokio::test]
async fn native_clean_execution_tail_publishes_one_confirmed_answer_through_original_channel()
-> anyhow::Result<()> {
    let (result, seen_final, reached_eof, delivered, statuses) =
        original_tail_channel_execution(OriginalExecutionTail::Clean, true).await?;
    assert!(reached_eof);
    assert!(matches!(result, Ok(receipt) if receipt.outcome == TurnOutcome::Completed));
    assert_eq!(seen_final, 1);
    assert_eq!(statuses.len(), 2);
    let started = statuses
        .first()
        .ok_or_else(|| anyhow::anyhow!("original Started observation missing"))?;
    let settled = statuses
        .get(1)
        .ok_or_else(|| anyhow::anyhow!("original Settled observation missing"))?;
    assert_eq!(
        started.status,
        echo_agent::agent::ExecutionStatusKind::Started
    );
    assert_eq!(
        settled.status,
        echo_agent::agent::ExecutionStatusKind::Settled
    );
    assert_eq!(started.execution_id, settled.execution_id);
    assert_eq!(delivered, vec!["original-tail-answer".to_string()]);
    assert!(!delivered.concat().contains("unconfirmed-tail-candidate"));
    Ok(())
}

#[tokio::test]
async fn native_published_body_keeps_original_tail_failure_without_promoting_completion()
-> anyhow::Result<()> {
    for tail in [
        OriginalExecutionTail::TypedError,
        OriginalExecutionTail::OrdinaryError,
        OriginalExecutionTail::Unsettled,
    ] {
        let (result, seen_final, reached_eof, delivered, statuses) =
            original_tail_channel_execution(tail, true).await?;
        assert!(
            reached_eof,
            "the original typed producer must reach physical EOF"
        );
        assert_eq!(
            seen_final, 1,
            "a legal runtime publication remains a single fact"
        );
        assert_eq!(
            delivered
                .iter()
                .filter(|text| text.as_str() == "original-tail-answer")
                .count(),
            1,
            "tail={tail:?}, delivered={delivered:?}, result={result:?}"
        );
        assert!(!delivered.concat().contains("unconfirmed-tail-candidate"));
        assert!(
            !statuses
                .iter()
                .any(|status| status.status == echo_agent::agent::ExecutionStatusKind::Settled)
        );
        match tail {
            OriginalExecutionTail::Unsettled => assert!(matches!(result,
                Err(echo_agent::error::ReactError::ExecutionNotSettled { run_id, execution_id })
                    if run_id == "original-tail-run" && execution_id.as_deref() == Some("original-tail-execution"))),
            _ => {
                let receipt = result?;
                assert!(matches!(receipt.outcome, TurnOutcome::Failed(_)));
                assert!(receipt.final_answer.is_none());
                assert!(receipt.final_message_id.is_none());
            }
        }
    }
    Ok(())
}

/// 原HITL provider与原renderer共享同一个foreground；物理收尾不由展示事件推断。
#[tokio::test]
async fn native_hitl_response_target_and_settled_status_keep_original_foreground()
-> anyhow::Result<()> {
    use crate::hitl::{ChannelHumanLoopProvider, ChannelHumanLoopResolution};
    use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
    for channel in ["weixin", "qqbot", "feishu", "wecom", "dingtalk"] {
        let hitl = ChannelHumanLoopProvider::new();
        let prompts = hitl.subscribe_prompts();
        let (driver_tx, driver_rx) = tokio::sync::mpsc::channel(4);
        let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
        let cancel = CancellationToken::new();
        let events = super::channel_render_event_stream(
            driver_rx,
            prompts,
            terminal_rx,
            super::ChannelStreamDropGuard(cancel.clone()),
        );
        let mut output = aggregate_by_sentence(
            events,
            channel.into(),
            "local-test".into(),
            ChatType::Direct,
        )
        .await;
        driver_tx
            .try_send(ChannelRenderEvent::Driver(execution_event(
                "physical-stream",
                "physical-turn",
                "physical-execution",
                1,
                AgentEvent::ExecutionStatus(echo_agent::agent::ExecutionStatus {
                    execution_id: "physical-execution".into(),
                    request_id: Some("native-request-original".into()),
                    sequence: 1,
                    phase: AgentEvent::Cancelled.phase(),
                    status: echo_agent::agent::ExecutionStatusKind::Settled,
                    reason: None,
                    adapter_generated: false,
                }),
            )?))
            .map_err(|_| anyhow::anyhow!("original renderer receiver closed"))?;
        assert!(
            output.next().now_or_never().is_none(),
            "原生Settled只保留在事件中，不能发送内部ID或结束foreground"
        );
        assert!(!cancel.is_cancelled());

        let mut request = HumanLoopRequest::input("确认原生任务继续🙂");
        request.request_id = Some("native-request-original".into());
        // 不改现300s上限，也不实际等待；直接poll原future完成真实注册。
        let pending = hitl.request(request);
        futures::pin_mut!(pending);
        assert!(pending.as_mut().now_or_never().is_none());
        let prompt = tokio::time::timeout(std::time::Duration::from_secs(1), output.next())
            .await?
            .transpose()?
            .ok_or_else(|| anyhow::anyhow!("original HITL prompt missing"))?;
        let response_target = prompt
            .text
            .split("Use /reply ")
            .nth(1)
            .and_then(|text| text.split_whitespace().next())
            .ok_or_else(|| anyhow::anyhow!("original response_target missing"))?;
        assert_ne!(response_target, "native-request-original");
        assert!(matches!(
            hitl.try_resolve_message("/reply native-request-original continue"),
            ChannelHumanLoopResolution::Rejected(_)
        ));
        assert!(pending.as_mut().now_or_never().is_none());
        driver_tx
            .try_send(ChannelRenderEvent::Driver(execution_event(
                "physical-stream",
                "physical-turn",
                "physical-execution",
                2,
                block(
                    AssistantPhase::FinalAnswer,
                    "unconfirmed-native-candidate",
                    2,
                    true,
                ),
            )?))
            .map_err(|_| anyhow::anyhow!("original renderer receiver closed"))?;
        assert!(output.next().now_or_never().is_none());
        assert!(matches!(
            hitl.try_resolve_message(&format!("/reply {response_target} continue")),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        assert!(matches!(pending.await?, HumanLoopResponse::Text(text) if text == "continue"));
        driver_tx
            .try_send(ChannelRenderEvent::Driver(execution_event(
                "physical-stream",
                "physical-turn",
                "physical-execution",
                3,
                AgentEvent::FinalAnswer("original runtime confirmed answer🙂".into()),
            )?))
            .map_err(|_| anyhow::anyhow!("original renderer receiver closed"))?;
        let answer = tokio::time::timeout(std::time::Duration::from_secs(1), output.next())
            .await?
            .transpose()?
            .ok_or_else(|| anyhow::anyhow!("confirmed answer missing"))?;
        assert_eq!(answer.text, "original runtime confirmed answer🙂");
        assert!(output.next().now_or_never().is_none());
        assert!(!cancel.is_cancelled());
        terminal_tx
            .send(Ok(TurnOutcome::Completed))
            .map_err(|_| anyhow::anyhow!("original terminal receiver closed"))?;
        assert!(output.next().now_or_never().is_none(), "必须先排空原driver");
        drop(driver_tx);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), output.next())
                .await?
                .is_none()
        );
        assert!(cancel.is_cancelled());
    }
    Ok(())
}

/// Generic final来自原运行时的验证和结算通知，无原生正文块也必须保留。
#[tokio::test]
async fn native_runtime_final_notice_without_blocks_is_deduplicated_for_all_im_channels()
-> anyhow::Result<()> {
    for channel in ["weixin", "qqbot", "feishu", "wecom", "dingtalk"] {
        let final_event = agent_event(
            1,
            AgentEvent::FinalAnswer("original-runtime-notice🙂".to_string()),
        )?;
        let events = futures::stream::iter(vec![
            render(final_event.clone()),
            render(final_event),
            Ok(ChannelRenderEvent::Terminal(TurnOutcome::Completed)),
        ])
        .boxed();
        let output = aggregate_by_sentence(
            events,
            channel.to_string(),
            "local-test".into(),
            ChatType::Direct,
        )
        .await;
        let messages: Vec<_> = output.map_ok(|message| message.text).try_collect().await?;
        assert_eq!(messages, vec!["original-runtime-notice🙂"]);
    }
    Ok(())
}

/// 超时只结算该HITL请求；原foreground与发送观察必须继续由原owner物理收尾。
#[tokio::test]
async fn native_hitl_timeout_and_reused_request_id_keep_original_foreground_owner()
-> anyhow::Result<()> {
    use crate::foreground_turn::{ForegroundTurnControl, ForegroundTurnSurface};
    use crate::hitl::{ChannelHumanLoopProvider, ChannelHumanLoopResolution};
    use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
    for channel in ["weixin", "qqbot", "feishu", "wecom", "dingtalk"] {
        let foreground = ForegroundTurnControl::default();
        let conversation = format!("native-timeout-{channel}");
        let lease = foreground.begin(
            ForegroundTurnSurface::Channel,
            &conversation,
            "original-root",
        )?;
        let cancel = lease.cancellation_token();
        let hitl = ChannelHumanLoopProvider::new();
        let (driver_tx, driver_rx) = tokio::sync::mpsc::channel(4);
        let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
        let events = super::channel_render_event_stream(
            driver_rx,
            hitl.subscribe_prompts(),
            terminal_rx,
            super::ChannelStreamDropGuard(cancel.clone()),
        );
        let mut output = aggregate_by_sentence(
            events,
            channel.to_string(),
            "local-test".into(),
            ChatType::Direct,
        )
        .await;
        let mut expiring = HumanLoopRequest::input("original expiring native request");
        expiring.request_id = Some("same-request-id".into());
        // 只缩短此夹具的请求期限；生产默认300s上限不变，也不主动sleep。
        expiring.timeout = Some(std::time::Duration::from_millis(1));
        // 注册后即允许合法超时；同时驱动原请求与已订阅提示，不要求首次poll必须Pending。
        let (expired, first_prompt) = tokio::join!(
            tokio::time::timeout(std::time::Duration::from_secs(1), hitl.request(expiring)),
            tokio::time::timeout(std::time::Duration::from_secs(1), output.next()),
        );
        assert!(matches!(expired??, HumanLoopResponse::Timeout));
        let first_prompt = first_prompt?
            .transpose()?
            .ok_or_else(|| anyhow::anyhow!("original timeout prompt missing"))?;
        let expired_target = first_prompt
            .text
            .split("Use /reply ")
            .nth(1)
            .and_then(|value| value.split_whitespace().next())
            .ok_or_else(|| anyhow::anyhow!("expired target missing"))?
            .to_string();
        assert!(matches!(
            hitl.try_resolve_message(&format!("/reply {expired_target} stale")),
            ChannelHumanLoopResolution::Rejected(_)
        ));
        assert!(
            foreground
                .snapshot(ForegroundTurnSurface::Channel, &conversation)
                .is_some()
        );
        assert!(!cancel.is_cancelled());
        assert!(
            output.next().now_or_never().is_none(),
            "HITL超时不能制造foreground完成"
        );

        let mut replacement = HumanLoopRequest::input("replacement native request");
        replacement.request_id = Some("same-request-id".into());
        let pending = hitl.request(replacement);
        futures::pin_mut!(pending);
        assert!(pending.as_mut().now_or_never().is_none());
        let second_prompt = tokio::time::timeout(std::time::Duration::from_secs(1), output.next())
            .await?
            .transpose()?
            .ok_or_else(|| anyhow::anyhow!("replacement prompt missing"))?;
        let current_target = second_prompt
            .text
            .split("Use /reply ")
            .nth(1)
            .and_then(|value| value.split_whitespace().next())
            .ok_or_else(|| anyhow::anyhow!("replacement target missing"))?
            .to_string();
        assert_ne!(expired_target, current_target);
        for wrong in [expired_target.as_str(), "same-request-id"] {
            assert!(matches!(
                hitl.try_resolve_message(&format!("/reply {wrong} stale")),
                ChannelHumanLoopResolution::Rejected(_)
            ));
            assert!(pending.as_mut().now_or_never().is_none());
        }
        assert!(matches!(
            hitl.try_resolve_message(&format!("/reply {current_target} current🙂")),
            ChannelHumanLoopResolution::Resolved(_)
        ));
        assert!(matches!(pending.await?, HumanLoopResponse::Text(text) if text == "current🙂"));
        assert!(
            foreground
                .snapshot(ForegroundTurnSurface::Channel, &conversation)
                .is_some()
        );
        assert!(!cancel.is_cancelled());

        driver_tx
            .try_send(ChannelRenderEvent::Driver(execution_event(
                "original-stream",
                "original-root",
                "original-execution",
                1,
                AgentEvent::ExecutionStatus(echo_agent::agent::ExecutionStatus {
                    execution_id: "original-execution".into(),
                    request_id: None,
                    sequence: 1,
                    phase: AgentEvent::Cancelled.phase(),
                    status: echo_agent::agent::ExecutionStatusKind::Cancelled,
                    reason: None,
                    adapter_generated: false,
                }),
            )?))
            .map_err(|_| anyhow::anyhow!("original status observer closed"))?;
        assert!(
            output.next().now_or_never().is_none(),
            "原生Cancelled观察不能主动发送调试状态或代替物理Terminal"
        );
        assert!(
            foreground
                .snapshot(ForegroundTurnSurface::Channel, &conversation)
                .is_some()
        );
        assert!(!cancel.is_cancelled());
        assert!(output.next().now_or_never().is_none());
        lease.settle_after_observers(TurnOutcome::Cancelled).await?;
        assert!(
            foreground
                .snapshot(ForegroundTurnSurface::Channel, &conversation)
                .is_none()
        );
        terminal_tx
            .send(Ok(TurnOutcome::Cancelled))
            .map_err(|_| anyhow::anyhow!("original terminal observer closed"))?;
        assert!(
            output.next().now_or_never().is_none(),
            "原Terminal仍须排空driver"
        );
        drop(driver_tx);
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(1), output.next())
            .await?
            .transpose()?
            .ok_or_else(|| anyhow::anyhow!("original cancellation receipt missing"))?;
        assert_eq!(terminal.text, "本次处理已取消。");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), output.next())
                .await?
                .is_none()
        );
        assert!(cancel.is_cancelled());
    }
    Ok(())
}

/// 真实输入journal与原生事件都保留；手机只收到公开正文或真实终态。
#[tokio::test]
async fn native_im_diagnostics_remain_in_journal_while_failure_is_readable() -> anyhow::Result<()> {
    use crate::chat_event_log::{ChatEventLog, ChatEventRetention};
    use crate::conversation_input::{
        ConversationInputAddress, ConversationInputFact, ConversationInputOutcome,
        ConversationInputPhase, ConversationInputService,
    };
    use std::sync::Arc;

    let temporary = tempfile::tempdir()?;
    let log = Arc::new(ChatEventLog::open(
        temporary.path(),
        ChatEventRetention::default(),
    )?);
    let service = ConversationInputService::new(log.clone());
    let address = ConversationInputAddress {
        workspace_id: "native-workspace".into(),
        conversation_id: "native-conversation".into(),
    };
    let submitted = service
        .submit(
            address.clone(),
            "private-input-id".into(),
            "NATIVE_WAIT".into(),
            Vec::new(),
        )
        .await?;
    let started = service
        .dispatch_next(&address, "native-im-turn".into())
        .await?
        .ok_or_else(|| anyhow::anyhow!("原输入未dispatch"))?;
    let attempt = started
        .active_attempt
        .ok_or_else(|| anyhow::anyhow!("原输入没有attempt"))?;
    service.mailbox_accepted(attempt.clone()).await?;
    service.drained(attempt.clone()).await?;
    let failure = echo_agent::error::AgentFailure::message("llm_network", "模型服务不可用。");
    service
        .settle_attempt(&attempt, &TurnOutcome::Failed(failure.clone()))
        .await?;
    let lifecycle = log.replay(
        "native-workspace",
        Some("native-conversation"),
        &submitted.identity.input_id,
        0,
    )?;
    assert_eq!(lifecycle.events.len(), 5);
    let expected_input_events = lifecycle.events.clone();
    let mut expected_execution_events = Vec::new();
    let mut events = lifecycle
        .events
        .into_iter()
        .map(|envelope| Ok(ChannelRenderEvent::Journaled(Box::new(envelope))))
        .collect::<Vec<_>>();
    let identity = EventIdentity::new("native-im-stream", "native-im-turn")?
        .with_conversation_id("native-conversation")?
        .with_execution_id("private-execution-id")?;
    for (sequence, status) in [
        (1_u64, echo_agent::agent::ExecutionStatusKind::Started),
        (2_u64, echo_agent::agent::ExecutionStatusKind::Failed),
    ] {
        let event = ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
            &identity,
            sequence,
            None,
            AgentEvent::ExecutionStatus(echo_agent::agent::ExecutionStatus {
                execution_id: "private-execution-id".into(),
                request_id: None,
                sequence: sequence.saturating_sub(1),
                phase: AgentEvent::Cancelled.phase(),
                status,
                reason: Some("内部状态只保留原事件".into()),
                adapter_generated: false,
            }),
        )?));
        let envelope = log.append(
            "native-workspace",
            Some("native-conversation"),
            "native-im-turn",
            event,
        )?;
        expected_execution_events.push(envelope.clone());
        events.push(Ok(ChannelRenderEvent::Journaled(Box::new(envelope))));
    }
    events.push(Ok(ChannelRenderEvent::Terminal(TurnOutcome::Failed(
        failure,
    ))));
    assert_eq!(texts(events).await?, vec!["本次处理失败：模型服务不可用。"]);
    let original = log.replay(
        "native-workspace",
        Some("native-conversation"),
        "native-im-turn",
        0,
    )?;
    // 同一conversation journal包含两类原事实；按typed payload检查，不把
    // replay总数误当原生status数，也不能因手机不显示而丢输入生命周期。
    let inputs = original
        .events
        .iter()
        .filter(|event| matches!(&event.payload, ChatDriverEvent::InputLifecycle(_)))
        .collect::<Vec<_>>();
    let executions = original
        .events
        .iter()
        .filter(|event| {
            matches!(&event.payload, ChatDriverEvent::Agent(envelope)
            if matches!(&envelope.payload, AgentEvent::ExecutionStatus(_)))
        })
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), 5);
    assert_eq!(executions.len(), 2);
    assert_eq!(
        original.events.len(),
        inputs.len().saturating_add(executions.len())
    );
    let mut phases = Vec::new();
    for (actual, expected) in inputs.iter().zip(&expected_input_events) {
        // 包含原envelope/sequence/hash/root及完整payload；不重造owner或phase。
        assert_eq!(
            serde_json::to_value(actual)?,
            serde_json::to_value(expected)?
        );
        let ChatDriverEvent::InputLifecycle(fact) = &actual.payload else {
            return Err(anyhow::anyhow!("原输入typed事实缺失"));
        };
        assert_eq!(fact.identity(), &submitted.identity);
        let phase = match fact.as_ref() {
            ConversationInputFact::Persisted { .. } => ConversationInputPhase::Persisted,
            ConversationInputFact::AttemptStarted {
                attempt: original, ..
            } => {
                assert_eq!(original, &attempt);
                ConversationInputPhase::AttemptStarted
            }
            ConversationInputFact::MailboxAccepted {
                attempt: original, ..
            } => {
                assert_eq!(original, &attempt);
                ConversationInputPhase::MailboxAccepted
            }
            ConversationInputFact::Drained {
                attempt: original, ..
            } => {
                assert_eq!(original, &attempt);
                ConversationInputPhase::Drained
            }
            ConversationInputFact::TurnSettled {
                attempt: original,
                outcome,
                drained,
                ..
            } => {
                assert_eq!(original, &attempt);
                assert_eq!(outcome, &ConversationInputOutcome::Failed);
                assert!(*drained);
                ConversationInputPhase::TurnSettled
            }
            _ => return Err(anyhow::anyhow!("原失败输入的生命周期phase改变")),
        };
        phases.push(phase);
    }
    assert_eq!(
        phases,
        vec![
            ConversationInputPhase::Persisted,
            ConversationInputPhase::AttemptStarted,
            ConversationInputPhase::MailboxAccepted,
            ConversationInputPhase::Drained,
            ConversationInputPhase::TurnSettled
        ]
    );
    for (actual, expected) in executions.iter().zip(&expected_execution_events) {
        assert_eq!(
            serde_json::to_value(actual)?,
            serde_json::to_value(expected)?
        );
        let ChatDriverEvent::Agent(envelope) = &actual.payload else {
            return Err(anyhow::anyhow!("原native envelope缺失"));
        };
        assert_eq!(envelope.stream_id.as_str(), "native-im-stream");
        assert_eq!(envelope.turn_id.as_str(), "native-im-turn");
        assert_eq!(
            envelope.execution_id.as_ref().map(|id| id.as_str()),
            Some("private-execution-id")
        );
        let AgentEvent::ExecutionStatus(status) = &envelope.payload else {
            return Err(anyhow::anyhow!("原native ExecutionStatus缺失"));
        };
        assert_eq!(status.execution_id, "private-execution-id");
        assert!(!status.adapter_generated);
    }
    assert_eq!(
        serde_json::to_value(
            log.replay(
                "native-workspace",
                Some("native-conversation"),
                &submitted.identity.input_id,
                0
            )?
            .events
        )?,
        serde_json::to_value(&original.events)?,
        "两个root查询必须保同一conversation journal的原事实",
    );
    Ok(())
}

#[test]
fn im_main_chat_history_has_input_and_confirmed_reply() -> anyhow::Result<()> {
    crate::state::background_history_tests::run_test(|| async {
        use crate::state::background_history_tests::{ANSWER, PROMPT, assert_dialogue, fixture};
        use echo_agent::channels::{InboundMessage, MessageHandler, SessionConfig, SessionHandler};
        use std::sync::Arc;

        let root = tempfile::tempdir()?;
        let (state, owner) = fixture(root.path()).await?;
        let coordinator = Arc::new(super::ChannelSessionCoordinator::new());
        coordinator.bind_lifecycle_retention(Arc::downgrade(&owner));
        let app = state.clone();
        let observer = coordinator.clone();
        let sessions = SessionHandler::new(
            SessionConfig::default(),
            move |instance: &echo_agent::channels::ChannelSessionInstance| {
                Box::new(super::AppChannelMessageHandler::new(
                    app.clone(),
                    Arc::new(crate::webhook::WebhookEmitter::new()),
                    app.session.foreground_turns.clone(),
                    instance.clone(),
                    coordinator.clone(),
                )) as Box<dyn MessageHandler>
            },
        );
        let message =
            InboundMessage::new("qq", "sender", "chat", ChatType::Direct, PROMPT, "input");
        let conversation = super::AppChannelMessageHandler::conversation_id(
            &message.channel_id,
            message.conversation_id(),
            &message.sender_id,
        );
        let reply =
            tokio::time::timeout(std::time::Duration::from_secs(15), sessions.handle(message))
                .await??;
        assert_eq!(reply.text.trim(), ANSWER);
        // IM 可以在前台仍结算时收到正文。等待原输入泵和服务任务自然收尾，
        // 再用独立分页读验证最终结果，不把第一条出站消息当成回合结束。
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while sessions.has_pending_work()
                || observer
                    .has_pending_service_work()
                    .map_err(anyhow::Error::msg)?
            {
                tokio::task::yield_now().await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert_dialogue(&state, &conversation).await?;
        sessions.close().await?;
        Ok(())
    })
}
