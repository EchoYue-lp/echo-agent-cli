use super::*;
use echo_agent::agent::{
    AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
};
#[tokio::test]
async fn origin_qualifies_only_original_public_body_and_keeps_zero_sequence() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(temp.path(), Default::default())?;
    let reader = log.channel_reader("workspace", Some("conversation"), "root")?;
    let origin = reader.origin()?;
    drop(reader);
    let identity = EventIdentity::new("stream", "root")?.with_conversation_id("conversation")?;
    let make = |outer,
                sequence,
                phase,
                text: &str,
                complete,
                block_id: &str|
     -> anyhow::Result<ChatDriverEvent> {
        Ok(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
            &identity,
            outer,
            None,
            AgentEvent::AssistantMessage {
                block: AssistantMessageBlock {
                    provider_source: None,
                    block_id: block_id.into(),
                    request_id: "request".into(),
                    sequence,
                    phase,
                    delta: text.into(),
                    complete,
                    provider: None,
                    reasoning: None,
                },
            },
        )?)))
    };
    log.append(
        "workspace",
        Some("conversation"),
        "root",
        make(
            1,
            0,
            AssistantPhase::Unknown,
            "original-prefix🙂",
            false,
            "body",
        )?,
    )?;
    log.append(
        "workspace",
        Some("conversation"),
        "root",
        make(
            2,
            0,
            AssistantPhase::Unknown,
            "private-candidate",
            false,
            "candidate",
        )?,
    )?;
    let partial = log.append(
        "workspace",
        Some("conversation"),
        "root",
        make(3, 1, AssistantPhase::PartialAnswer, "", true, "candidate")?,
    )?;
    let selection = |event: &ChatEventEnvelope| -> anyhow::Result<ChannelBodySelection> {
        let ChatDriverEvent::Agent(agent) = &event.payload else {
            return Err(anyhow::anyhow!("missing original envelope"));
        };
        let AgentEvent::AssistantMessage { block } = &agent.payload else {
            return Err(anyhow::anyhow!("missing original block"));
        };
        Ok(ChannelBodySelection {
            key: channel_body_key(agent, block)?,
            through: event.sequence,
            event_id: event.event_id.clone(),
            content_hash: event.content_hash.clone(),
        })
    };
    assert_eq!(
        origin
            .public_body(selection(&partial)?, 1024, None)
            .await
            .map_err(anyhow::Error::msg)?,
        ""
    );
    let commentary = log.append(
        "workspace",
        Some("conversation"),
        "root",
        make(
            4,
            1,
            AssistantPhase::Commentary,
            "public-tail",
            true,
            "body",
        )?,
    )?;
    let selected = selection(&commentary)?;
    let expected = "original-prefix🙂public-tail";
    assert_eq!(
        origin
            .public_body(selected.clone(), 1024, None)
            .await
            .map_err(anyhow::Error::msg)?,
        expected
    );
    log.append(
        "workspace",
        Some("conversation"),
        "later-root",
        ChatDriverEvent::TurnStatus {
            status: "running".into(),
        },
    )?;
    assert_eq!(
        origin
            .public_body(selected.clone(), 1024, None)
            .await
            .map_err(anyhow::Error::msg)?,
        expected
    );
    let mut forged = selected;
    forged.content_hash = "changed".into();
    assert!(origin.public_body(forged, 1024, None).await.is_err());
    Ok(())
}
