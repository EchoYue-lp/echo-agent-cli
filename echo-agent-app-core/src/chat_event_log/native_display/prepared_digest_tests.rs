use super::*;
use echo_agent::agent::{
    AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
};
use echo_agent::llm::types::{ProviderOutputSource, ReasoningBlock};

fn original(reasoning: Option<ReasoningBlock>) -> anyhow::Result<ChatEventEnvelope> {
    let identity = EventIdentity::for_chat(
        Some("conversation".into()),
        "turn",
        "root",
        Some("run".into()),
    )?
    .with_execution_id("execution")?;
    let native = EventEnvelope::new(
        &identity,
        1,
        None,
        AgentEvent::AssistantMessage {
            block: AssistantMessageBlock {
                provider_source: Some(ProviderOutputSource {
                    protocol: echo_agent::llm::LlmApiProtocol::Responses,
                    request_id: "provider-coordinate-distinct-from-block-request".into(),
                    item_id: "native-item".into(),
                    output_index: u32::MAX,
                    content_index: Some(u32::MAX),
                    content_kind: Some("reasoning".into()),
                    phase: Some("analysis".into()),
                }),
                request_id: "native-request".into(),
                block_id: "original-block".into(),
                sequence: u64::MAX,
                phase: AssistantPhase::Reasoning,
                delta: "原文🙂\n\"signed\"".into(),
                complete: false,
                provider: Some("original-provider".into()),
                reasoning,
            },
        },
    )?;
    Ok(ChatEventEnvelope {
        journal_generation: None,
        schema_version: CHAT_EVENT_SCHEMA_VERSION,
        event_id: "original-chat-event".into(),
        content_hash: "change-integrity-is-a-different-preimage".into(),
        sequence: 1,
        stream_id: "original-chat-stream".into(),
        workspace_id: "workspace".into(),
        conversation_id: Some("conversation".into()),
        root_turn_id: "root".into(),
        turn_id: "turn".into(),
        message_id: "root".into(),
        timestamp: native.timestamp,
        payload: ChatDriverEvent::Agent(Box::new(native)),
    })
}

#[test]
fn prepared_witnesses_preserve_original_event_block_and_opaque_preimages() -> anyhow::Result<()> {
    for reasoning in [
        None,
        Some(ReasoningBlock::Signed {
            thinking: "思考原文🙂".into(),
            signature: "opaque-signature".into(),
        }),
        Some(ReasoningBlock::Redacted {
            data: "opaque-redacted".into(),
        }),
        Some(ReasoningBlock::Opaque {
            provider: "original-provider".into(),
            id: "opaque-item".into(),
            data: "opaque-encrypted-bytes".into(),
            summary: vec!["原摘要🙂".into()],
        }),
    ] {
        let event = original(reasoning)?;
        let prepared = native_anchor_refs::PreparedNativeEventDigests::new(&event);
        let expected = event_witnesses(&event)?;
        let actual = event_witnesses_with_digests(&event, Some(&prepared))?;
        assert_eq!(
            actual.len(),
            2,
            "original scope and block witnesses remain separate"
        );
        assert_eq!(
            serde_json::to_value(&actual)?,
            serde_json::to_value(&expected)?
        );
        assert_eq!(prepared.event_sha256(&event)?, json_digest(&event)?.sha256);
        assert_eq!(
            prepared.publication_fact_key(&event)?,
            native_publication_fact_key(&event)?
        );
        let ChatDriverEvent::Agent(agent) = &event.payload else {
            return Err(anyhow::anyhow!("fixture lost original native event"));
        };
        let AgentEvent::AssistantMessage { block } = &agent.payload else {
            return Err(anyhow::anyhow!("fixture lost original native block"));
        };
        assert_eq!(
            prepared.block_sha256(&event)?,
            Some(json_digest(block)?.sha256)
        );
        let value = serde_json::to_value(WitnessSet {
            records: actual.into_iter().map(|(_, witness)| witness).collect(),
            ambiguous: false,
        })?;
        let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(&value)?;
        assert_eq!(json_digest(&value)?.bytes, u64::try_from(bytes.len())?);
    }
    Ok(())
}

#[test]
fn prepared_display_digests_reject_equal_or_foreign_event_rebinding() -> anyhow::Result<()> {
    let event = original(None)?;
    let prepared = native_anchor_refs::PreparedNativeEventDigests::new(&event);
    let equal = event.clone();
    assert!(matches!(
        event_witnesses_with_digests(&equal, Some(&prepared)),
        Err(ChatEventLogError::InvalidIdentity(_))
    ));
    assert!(matches!(
        prepared.publication_fact_key(&equal),
        Err(ChatEventLogError::InvalidIdentity(_))
    ));
    let mut foreign = event.clone();
    foreign.workspace_id = "foreign-workspace".into();
    assert!(matches!(
        event_witnesses_with_digests(&foreign, Some(&prepared)),
        Err(ChatEventLogError::InvalidIdentity(_))
    ));
    let independent = native_anchor_refs::PreparedNativeEventDigests::new(&equal);
    assert_eq!(
        serde_json::to_value(event_witnesses_with_digests(&equal, Some(&independent))?)?,
        serde_json::to_value(event_witnesses(&equal)?)?
    );
    Ok(())
}
