//! 只构造原生信封，地址、代次和游标均由生产日志分配。
use echo_agent::agent::{
    AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
};
use echo_agent_app_core::api::{chat_driver::ChatDriverEvent, chat_event_log::ChatEventLog};

pub fn agent_event(turn: &str, sequence: u64, text: &str) -> anyhow::Result<ChatDriverEvent> {
    let identity = EventIdentity::for_chat(Some("conversation-1".into()), turn, turn, None)?;
    let event = AgentEvent::AssistantMessage {
        block: AssistantMessageBlock {
            provider_source: None,
            block_id: format!("eko-native-fixture-{sequence}"),
            request_id: "eko-native-fixture-request".into(),
            sequence,
            phase: AssistantPhase::Commentary,
            delta: text.into(),
            complete: false,
            provider: Some("eko-native-test-fixture".into()),
            reasoning: None,
        },
    };
    Ok(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
        &identity, sequence, None, event,
    )?)))
}

pub fn append_status(log: &ChatEventLog, status: &str) -> anyhow::Result<()> {
    log.append(
        "workspace-1",
        Some("conversation-1"),
        "turn-1",
        ChatDriverEvent::TurnStatus {
            status: status.into(),
        },
    )?;
    Ok(())
}
