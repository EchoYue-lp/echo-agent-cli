use anyhow::Result;
use echo_agent::{
    agent::{AssistantMessageBlock, AssistantPhase},
    llm::types::Message,
    memory::ConversationStore,
};

use super::*;

fn split_chunks(text: &str, parts: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut chunks = Vec::with_capacity(parts);
    let mut start = 0_usize;
    for index in 0..parts {
        let remaining = chars.len() - start;
        let take = if index + 1 == parts {
            remaining
        } else {
            remaining / (parts - index)
        };
        chunks.push(chars[start..start + take].iter().collect());
        start += take;
    }
    chunks
}

fn sliced_blocks(text: &str, thinking: &str, parts: usize) -> Vec<AssistantMessageBlock> {
    let mut blocks = Vec::with_capacity(parts.saturating_mul(2));
    for (index, delta) in split_chunks(text, parts).into_iter().enumerate() {
        blocks.push(AssistantMessageBlock {
            provider_source: None,
            block_id: format!("slice-text-{index}"),
            request_id: "slice-request".to_string(),
            sequence: u64::try_from(index).unwrap_or(u64::MAX),
            phase: AssistantPhase::FinalAnswer,
            delta,
            complete: true,
            provider: Some("fixture".to_string()),
            reasoning: None,
        });
    }
    for (index, delta) in split_chunks(thinking, parts).into_iter().enumerate() {
        blocks.push(AssistantMessageBlock {
            provider_source: None,
            block_id: format!("slice-thinking-{index}"),
            request_id: "slice-request".to_string(),
            sequence: u64::try_from(parts.saturating_add(index)).unwrap_or(u64::MAX),
            phase: AssistantPhase::Reasoning,
            delta,
            complete: true,
            provider: Some("fixture".to_string()),
            reasoning: None,
        });
    }
    blocks
}

/// V12 slice check at the 07b persistence boundary: the same fixed body and
/// reasoning text, split into 1/100/1000/10000 native blocks, stores one
/// canonical message whose reconstructed bytes are identical to the
/// unsplit input. Slicing changes only the native block facts, never the
/// visible body bytes or the number of transcript rows.
#[tokio::test]
async fn slice_equivalence_keeps_one_body_for_1_100_1000_10000_blocks() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = TranscriptStore::open(&root.path().join("state.sqlite"), "product", "workspace")?;
    store.create_conversation("slice", 1)?;
    let body = "正文🙂abc".repeat(2_000);
    let thinking = "思考ok".repeat(2_500);

    for (index, parts) in [1_usize, 100, 1_000, 10_000].into_iter().enumerate() {
        let blocks = sliced_blocks(&body, &thinking, parts);
        let mut message = Message::assistant(body.clone());
        message.assistant_blocks = Some(blocks.clone());
        message.approved_assistant_blocks = Some(blocks);
        let key = format!("slice-{parts}");
        store.append("slice", 1, &key, message.clone())?;

        let restored = store
            .load("slice", 1, &key)?
            .ok_or_else(|| anyhow::anyhow!("sliced message missing after append"))?;
        assert_eq!(
            serde_json::to_value(&restored)?,
            serde_json::to_value(&message)?,
            "{parts} block slices must round-trip to the exact same canonical message"
        );
        let restored_blocks = restored
            .assistant_blocks
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("native blocks missing"))?;
        let text = restored_blocks
            .iter()
            .filter(|block| block.phase == AssistantPhase::FinalAnswer)
            .map(|block| block.delta.as_str())
            .collect::<String>();
        let reasoning = restored_blocks
            .iter()
            .filter(|block| block.phase == AssistantPhase::Reasoning)
            .map(|block| block.delta.as_str())
            .collect::<String>();
        assert_eq!(
            text, body,
            "visible body bytes must equal the unsplit input"
        );
        assert_eq!(
            reasoning, thinking,
            "reasoning bytes must equal the unsplit input"
        );
        assert_eq!(
            restored_blocks
                .iter()
                .filter(|block| block.phase == AssistantPhase::FinalAnswer)
                .count(),
            parts
        );
        assert_eq!(
            restored_blocks
                .iter()
                .filter(|block| block.phase == AssistantPhase::Reasoning)
                .count(),
            parts
        );

        // Slice count must not create extra transcript rows: one canonical
        // message per fixed input (the earlier slice fixtures remain).
        let messages = store.get_messages("slice").await?;
        assert_eq!(messages.len(), index.saturating_add(1));
        assert_eq!(
            messages.last().and_then(|row| row.content.as_deref()),
            Some(body.as_str())
        );
    }
    Ok(())
}
