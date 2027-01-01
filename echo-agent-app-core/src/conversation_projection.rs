//! Application-owned conversation projection DTOs.
//!
//! Canonical conversation persistence and search belong to the framework
//! `ConversationStore`. These types only carry UI metadata at the Tauri
//! boundary; this module owns no files or storage lifecycle.

use serde::{Deserialize, Serialize};

/// 消息的序列化表示
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SavedMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub role: String,
    /// Original canonical timestamp, never the GUI load time.
    pub created_at: String,
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_presentation: Option<crate::chat_event_log::NativePresentationSupplement>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub presentation_unavailable: bool,
    /// 原 Framework 消息的块投影；它不拥有执行完成权威。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_blocks: Option<Vec<SavedAssistantBlock>>,
    /// 仅当原执行 owner、FinalAnswer、Settled 和产品 TurnStatus 均核对成功时为 true。
    #[serde(default, skip_serializing_if = "is_false")]
    pub final_answer_confirmed: bool,
    /// 既有 publication 校验匹配到的实际原 Settled，不由 durable Candidate 合成。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_status: Option<echo_agent::agent::ExecutionStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_answer_source: Option<NativeFinalAnswerSource>,
    /// 原已核验 publication 的轮次坐标；Fork 中仍是源坐标，不授予目标 owner。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_source: Option<NativeTurnSource>,
    /// True when this transcript segment came from AgentRouter coordination.
    /// Primary conversation views filter these messages before serialization;
    /// Side Conversation views retain and label them.
    #[serde(default, skip_serializing_if = "is_false")]
    pub internal_agent: bool,
    /// Original typed AgentRouter payload preserved in the canonical input ResourceLink.
    /// This is display provenance, never a direct-user instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_input: Option<crate::agent_router::AgentMessage>,
    pub tool_calls: Option<Vec<SavedToolCall>>,
    /// Tool call result (for tool role messages)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<String>,
    /// Execution order tracking: records the sequence of thinking and tool calls
    /// for correct chronological interleaving when loading from history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_steps: Option<Vec<SavedExecutionStep>>,
    /// User-uploaded attachments (images/documents) attached to this message.
    /// Small resources retain their data URL; artifact-backed text keeps only
    /// display metadata so its body is not duplicated in conversation JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<SavedAttachment>>,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// 应用只读呈现身份，与 canonical 消息及运行时状态保持独立。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NativeTurnSource {
    pub workspace_id: String,
    pub conversation_id: String,
    pub root_turn_id: String,
    pub turn_id: String,
    pub execution_id: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SavedAssistantBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_source: Option<crate::chat_event_log::NativeJournalCursor>,
    pub block: echo_agent::agent::AssistantMessageBlock,
    pub content: String,
}

/// 只读最终呈现坐标；两个 sequence 域保持独立。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeFinalAnswerSource {
    pub execution_id: String,
    pub request_id: String,
    /// 来自实际已匹配 Settled；不与块 sequence 比较。
    pub sequence: u64,
    pub blocks: Vec<NativeFinalAnswerBlock>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeFinalAnswerBlock {
    pub request_id: String,
    pub block_id: String,
    /// approved 原块最后观测的模型响应内 sequence。
    pub sequence: u64,
    pub publication_event_id: String,
}

/// 只归并同一块的原增量。未知阶段可由后继显式事实补齐，不能覆盖已知阶段。
pub fn project_assistant_blocks(
    blocks: Vec<echo_agent::agent::AssistantMessageBlock>,
) -> Result<Vec<SavedAssistantBlock>, String> {
    let mut projected: Vec<SavedAssistantBlock> = Vec::new();
    for block in blocks {
        if let Some(previous) = projected.iter_mut().find(|entry| {
            entry.block.request_id == block.request_id && entry.block.block_id == block.block_id
        }) {
            if previous.block.complete {
                return Err("已完成原生消息块出现后继增量，原记录已保留".to_string());
            }
            if previous.block.phase != echo_agent::agent::AssistantPhase::Unknown
                && previous.block.phase != block.phase
            {
                return Err("原生消息块阶段冲突，原记录已保留".to_string());
            }
            previous.content.push_str(&block.delta);
            previous.block = block;
        } else {
            projected.push(SavedAssistantBlock {
                execution_id: None,
                publication_event_id: None,
                journal_source: None,
                content: block.delta.clone(),
                block,
            });
        }
    }
    Ok(projected)
}

/// 已发布的原生历史视图；它只从原 ChatEventLog 派生，不拥有执行或 Goal 状态。
#[derive(Debug)]
pub struct NativeHistoryPresentation {
    pub blocks: Vec<SavedAssistantBlock>,
    pub content: Option<String>,
    pub final_answer_confirmed: bool,
    pub execution_status: Option<echo_agent::agent::ExecutionStatus>,
    pub final_answer_source: Option<NativeFinalAnswerSource>,
    pub turn_source: Option<NativeTurnSource>,
    pub unavailable: bool,
}

/// 已确认历史在 Fork 目标中的只读 provenance。它复用现有
/// `attachments_json` 产品元数据边界，不注册目标 execution/Run/Goal。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeHistoryImport {
    pub source_workspace_id: String,
    pub source_conversation_id: String,
    pub source_root_turn_id: String,
    pub source_turn_id: String,
    pub source_message_id: String,
    pub execution_id: String,
    pub message_content_sha256: String,
    pub events: Vec<crate::chat_event_log::ChatEventEnvelope>,
}

fn message_serde_sha256(message: &echo_agent::llm::types::Message) -> serde_json::Result<String> {
    use sha2::{Digest as _, Sha256};
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(message)?)))
}

/// 按存储后可复读的完整 Message 生成导入凭据。ACP 可启用 preserve_order，
/// 而 StoredMessage 会递归排序 JSON 容器。复用存储的规则，再按类型序列化，
/// 保留原 Message 的字段顺序、数组顺序和工具参数原文，避免混用 Store 摘要。
pub fn native_history_message_sha256(
    message: &echo_agent::llm::types::Message,
) -> serde_json::Result<String> {
    use echo_agent::llm::types::ContentPart;
    if message.provider_response.is_none()
        && !message.content.parts().is_some_and(|parts| {
            parts
                .iter()
                .any(|part| matches!(part, ContentPart::ResourceLink { .. }))
        })
    {
        return message_serde_sha256(message);
    }
    let normalized = echo_agent::utils::canonical_json::canonical_json_bytes(message)?;
    message_serde_sha256(&serde_json::from_slice(&normalized)?)
}

/// 校验导入内容与来源。旧凭据仍须匹配原 Message 的精确序列化。
/// 导入验证不授予最终回复资格或执行权限。
pub fn verify_native_history_import(
    message: &echo_agent::llm::types::Message,
    import: &NativeHistoryImport,
) -> Result<(), String> {
    use crate::chat_driver::ChatDriverEvent;
    let digest = message_serde_sha256(message).map_err(|error| error.to_string())?;
    if digest != import.message_content_sha256
        && native_history_message_sha256(message).map_err(|error| error.to_string())?
            != import.message_content_sha256
    {
        return Err("导入 native 历史的 canonical Message SHA 不匹配".into());
    }
    if let Some(status) = message.execution_status.as_ref() {
        if status.execution_id != import.execution_id {
            return Err("导入 native 历史 execution 身份不匹配".into());
        }
    } else {
        let progress = native_progress_publication_events(
            message,
            &import.source_workspace_id,
            &import.source_conversation_id,
            &import.events,
        )?;
        let original_records = progress
            .iter()
            .map(echo_agent::utils::canonical_json::canonical_json_bytes)
            .collect::<Result<std::collections::HashSet<_>, _>>()
            .map_err(|error| error.to_string())?;
        let imported_records = import
            .events
            .iter()
            .map(echo_agent::utils::canonical_json::canonical_json_bytes)
            .collect::<Result<std::collections::HashSet<_>, _>>()
            .map_err(|error| error.to_string())?;
        // 仅允许完整原中间块的幂等重放，额外事件或最终授权仍须拒绝。
        if original_records.is_empty() || original_records != imported_records {
            return Err("导入普通进度包含非进度事件或缺少批准记录".into());
        }
    }
    let mut agent_seen = false;
    for event in &import.events {
        if event.workspace_id != import.source_workspace_id
            || event.conversation_id.as_deref() != Some(import.source_conversation_id.as_str())
            || event.root_turn_id != import.source_root_turn_id
            || event.turn_id != import.source_turn_id
            || event.message_id != import.source_message_id
        {
            return Err("导入 native 历史 source scope 不匹配".into());
        }
        match &event.payload {
            ChatDriverEvent::Agent(agent) => {
                if !agent
                    .execution_id
                    .as_ref()
                    .is_some_and(|value| value.as_str() == import.execution_id)
                {
                    return Err("导入 native 历史 Agent execution 身份不匹配".into());
                }
                agent_seen = true;
            }
            ChatDriverEvent::TurnStatus { .. } => {}
            _ => {
                return Err("导入 native 历史包含未批准的事件类型".into());
            }
        }
    }
    if !agent_seen {
        return Err("导入 native 历史缺少 Agent publication".into());
    }
    Ok(())
}

fn publication_agent(
    event: &crate::chat_event_log::ChatEventEnvelope,
) -> Option<&echo_agent::agent::EventEnvelope> {
    match &event.payload {
        crate::chat_driver::ChatDriverEvent::Agent(agent) => Some(agent.as_ref()),
        _ => None,
    }
}

/// 原块的首个已核publication游标；不与block/status的内部sequence混用。
fn publication_block_cursor<'a>(
    events: impl Iterator<Item = &'a crate::chat_event_log::ChatEventEnvelope>,
    block: &echo_agent::agent::AssistantMessageBlock,
) -> Option<crate::chat_event_log::NativeJournalCursor> {
    events
        .filter(|event| {
            matches!(publication_agent(event).map(|agent| &agent.payload),
        Some(echo_agent::agent::AgentEvent::AssistantMessage {block:published})
        if published.request_id == block.request_id && published.block_id == block.block_id)
        })
        .min_by_key(|event| event.sequence)
        .map(|event| crate::chat_event_log::NativeJournalCursor {
            stream_id: event.stream_id.clone(),
            sequence: event.sequence,
        })
}

fn publication_scope_matches(
    left: &crate::chat_event_log::ChatEventEnvelope,
    right: &crate::chat_event_log::ChatEventEnvelope,
) -> bool {
    left.workspace_id == right.workspace_id
        && left.conversation_id == right.conversation_id
        && left.root_turn_id == right.root_turn_id
        && left.turn_id == right.turn_id
        && left.message_id == right.message_id
}

fn publication_turn_source<'a>(
    events: impl Iterator<Item = &'a crate::chat_event_log::ChatEventEnvelope>,
) -> Option<NativeTurnSource> {
    let mut source = None;
    for event in events {
        let Some(agent) = publication_agent(event) else {
            continue;
        };
        let execution_id = agent.execution_id.as_ref()?.as_str();
        let conversation_id = event.conversation_id.as_deref()?;
        if event.workspace_id.trim().is_empty()
            || conversation_id.trim().is_empty()
            || event.root_turn_id.trim().is_empty()
            || event.turn_id.trim().is_empty()
            || execution_id.trim().is_empty()
            || agent.conversation_id.as_ref().map(|id| id.as_str()) != Some(conversation_id)
            || agent.turn_id.as_str() != event.turn_id
            || agent.message_id.as_ref().map(|id| id.as_str()) != Some(event.message_id.as_str())
            || event.root_turn_id != event.message_id
        {
            return None;
        }
        let next = NativeTurnSource {
            workspace_id: event.workspace_id.clone(),
            conversation_id: conversation_id.to_string(),
            root_turn_id: event.root_turn_id.clone(),
            turn_id: event.turn_id.clone(),
            execution_id: execution_id.to_string(),
        };
        if source.as_ref().is_some_and(|previous| previous != &next) {
            return None;
        }
        source = Some(next);
    }
    source
}

/// 原生纯工具回复仍保留原模型请求号；这不是工具或任务完成证明。
pub(crate) fn tool_only_request_id(message: &echo_agent::llm::types::Message) -> Option<&str> {
    if message.role != echo_agent::llm::types::Role::Assistant
        || message.execution_status.is_some()
        || (message.assistant_blocks.is_none() && message.approved_assistant_blocks.is_none())
        || message
            .approved_assistant_blocks
            .as_ref()
            .is_some_and(|blocks| !blocks.is_empty())
        || message.tool_calls.as_ref().is_none_or(Vec::is_empty)
    {
        return None;
    }
    let metadata = message.provider_response.as_ref()?;
    let request_id = metadata
        .request_id
        .as_deref()
        .filter(|request| !request.trim().is_empty())?;
    for call in message.tool_calls.as_deref().unwrap_or_default() {
        if let Some(source) = call.provider_source.as_ref()
            && (source.request_id != request_id || source.protocol != metadata.protocol)
        {
            return None;
        }
    }
    Some(request_id)
}

/// 无终态坐标的进度须匹配原批准块，纯工具回复须匹配原 ToolPending 请求。
/// 返回原 envelope，供 Fork 原样迁移；不赋予最终回复或执行完成资格。
pub fn native_progress_publication_events(
    message: &echo_agent::llm::types::Message,
    workspace_id: &str,
    conversation_id: &str,
    events: &[crate::chat_event_log::ChatEventEnvelope],
) -> Result<Vec<crate::chat_event_log::ChatEventEnvelope>, String> {
    use echo_agent::agent::{AgentEvent, AssistantPhase};
    use std::collections::HashSet;

    if message.role != echo_agent::llm::types::Role::Assistant || message.execution_status.is_some()
    {
        return Ok(Vec::new());
    }
    let has_tool_calls = message
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty());
    let mut selected: Vec<crate::chat_event_log::ChatEventEnvelope> = Vec::new();
    let mut outer_ids = HashSet::new();
    let mut inner_ids = HashSet::new();
    for approved in message
        .approved_assistant_blocks
        .as_deref()
        .unwrap_or_default()
    {
        // Reasoning 保留其原生类型供独立折叠；缺 phase 的工具前正文保持 Unknown。
        // 无工具的 Unknown 和最终块仍不具有本路径的呈现或迁移资格。
        let eligible = match approved.phase {
            AssistantPhase::Reasoning => true,
            AssistantPhase::Commentary | AssistantPhase::PartialAnswer => {
                approved.reasoning.is_none()
            }
            AssistantPhase::Unknown => has_tool_calls && approved.reasoning.is_none(),
            _ => false,
        };
        if !eligible {
            continue;
        }
        let mut matches = events.iter().filter(|event| {
            event.workspace_id == workspace_id
                && event.conversation_id.as_deref() == Some(conversation_id)
                && publication_agent(event).is_some_and(|agent| {
                    matches!(&agent.payload, AgentEvent::AssistantMessage { block } if block == approved)
                })
        });
        let event = matches
            .next()
            .ok_or_else(|| "已批准进度缺少原发布记录，原始消息已保留".to_string())?;
        let original = echo_agent::utils::canonical_json::canonical_json_bytes(event)
            .map_err(|error| error.to_string())?;
        for replay in matches {
            // 同一完整原记录可以重放；新 outer/inner 身份、顺序或载荷仍是歧义。
            let replay = echo_agent::utils::canonical_json::canonical_json_bytes(replay)
                .map_err(|error| error.to_string())?;
            if replay != original {
                return Err("已批准进度的发布身份不唯一，原始消息已保留".to_string());
            }
        }
        let agent =
            publication_agent(event).ok_or_else(|| "普通进度缺少 Agent envelope".to_string())?;
        if agent.execution_id.is_none()
            || agent.conversation_id.as_ref().map(|id| id.as_str())
                != event.conversation_id.as_deref()
            || agent.turn_id.as_str() != event.turn_id
            || agent.message_id.as_ref().map(|id| id.as_str()) != Some(event.message_id.as_str())
            || event.root_turn_id != event.message_id
            || !outer_ids.insert(event.event_id.clone())
            || !inner_ids.insert(agent.event_id.to_string())
        {
            return Err("普通进度的原发布坐标冲突，原始消息已保留".to_string());
        }
        if let Some(first) = selected.first() {
            let original = publication_agent(first)
                .ok_or_else(|| "首条普通进度缺少 Agent envelope".to_string())?;
            if !publication_scope_matches(event, first)
                || agent.execution_id != original.execution_id
                || agent.stream_id != original.stream_id
                || agent.run_id != original.run_id
            {
                return Err("普通进度跨越原执行或消息边界，原始消息已保留".to_string());
            }
        }
        if let Some(previous) = selected.last() {
            let original = publication_agent(previous)
                .ok_or_else(|| "前条普通进度缺少 Agent envelope".to_string())?;
            if event.sequence <= previous.sequence || agent.sequence <= original.sequence {
                return Err("普通进度的原发布顺序冲突，原始消息已保留".to_string());
            }
        }
        selected.push(event.clone());
    }
    if selected.is_empty()
        && let Some(request_id) = tool_only_request_id(message)
    {
        let mut original = None;
        for event in events {
            let Some(agent) = publication_agent(event) else {
                continue;
            };
            let AgentEvent::ExecutionStatus(status) = &agent.payload else {
                continue;
            };
            if event.workspace_id != workspace_id
                || event.conversation_id.as_deref() != Some(conversation_id)
                || status.status != echo_agent::agent::ExecutionStatusKind::ToolPending
                || status.request_id.as_deref() != Some(request_id)
                || status.adapter_generated
            {
                continue;
            }
            if publication_turn_source(std::iter::once(event)).is_none()
                || agent.execution_id.as_ref().map(|id| id.as_str())
                    != Some(status.execution_id.as_str())
                || status.phase != echo_agent::agent::AgentPhase::Acting
            {
                return Err("原工具请求的执行身份不一致，原始消息已保留".into());
            }
            let encoded = echo_agent::utils::canonical_json::canonical_json_bytes(event)
                .map_err(|error| error.to_string())?;
            if original
                .as_ref()
                .is_some_and(|(_, previous)| previous != &encoded)
            {
                return Err("原工具请求存在多个发布来源，原始消息已保留".into());
            }
            original = Some((event, encoded));
        }
        if let Some((event, _)) = original {
            selected.push(event.clone());
        }
    }
    Ok(selected)
}

pub fn project_native_history_publication(
    message: &echo_agent::llm::types::Message,
    workspace_id: &str,
    conversation_id: &str,
    events: &[crate::chat_event_log::ChatEventEnvelope],
) -> Result<Option<NativeHistoryPresentation>, String> {
    use echo_agent::agent::{AgentEvent, ExecutionStatusKind};
    use std::collections::HashSet;

    if message.role != echo_agent::llm::types::Role::Assistant
        || (message.assistant_blocks.is_none()
            && message.approved_assistant_blocks.is_none()
            && message.execution_status.is_none())
    {
        return Ok(None);
    }
    let mut view = NativeHistoryPresentation {
        blocks: Vec::new(),
        content: None,
        final_answer_confirmed: false,
        execution_status: None,
        final_answer_source: None,
        turn_source: None,
        unavailable: true,
    };
    let Some(expected) = message.execution_status.as_ref() else {
        let published =
            native_progress_publication_events(message, workspace_id, conversation_id, events)?;
        view.turn_source = publication_turn_source(published.iter());
        let blocks = published
            .iter()
            .filter_map(|event| match &publication_agent(event)?.payload {
                AgentEvent::AssistantMessage { block } => Some(block.clone()),
                _ => None,
            })
            .collect();
        view.blocks = project_assistant_blocks(blocks)?;
        for view in &mut view.blocks {
            view.publication_event_id = published.iter().find_map(|event| {
                let agent = publication_agent(event)?;
                matches!(&agent.payload, AgentEvent::AssistantMessage { block } if block == &view.block)
                    .then(|| agent.event_id.to_string())
            });
            view.journal_source = publication_block_cursor(published.iter(), &view.block);
            view.execution_id = published.iter().find_map(|event| {
                let agent = publication_agent(event)?;
                match &agent.payload {
                    AgentEvent::AssistantMessage { block } if block == &view.block => {
                        agent.execution_id.as_ref().map(ToString::to_string)
                    }
                    _ => None,
                }
            });
        }
        view.unavailable = view.blocks.is_empty();
        return Ok(Some(view));
    };
    let Some(request_id) = expected.request_id.as_deref() else {
        return Ok(Some(view));
    };
    if expected.execution_id.trim().is_empty() || request_id.trim().is_empty() {
        return Ok(Some(view));
    }

    // 只接原实际 owner。EKO 原 for_chat 必须薄转交既有 driver_execution_context；
    // 头缺执行身份时保未确认，不从文字/块前缀/同一Run反推 owner。
    let owned: Vec<_> = events
        .iter()
        .filter(|event| {
            event.workspace_id == workspace_id
                && event.conversation_id.as_deref() == Some(conversation_id)
                && publication_agent(event).is_some_and(|agent| {
                    agent
                        .execution_id
                        .as_ref()
                        .is_some_and(|id| id.as_str() == expected.execution_id)
                })
        })
        .collect();
    let scopes: HashSet<_> = owned
        .iter()
        .map(|event| (&event.root_turn_id, &event.turn_id, &event.message_id))
        .collect();
    if scopes.len() != 1 {
        return Ok(Some(view));
    }
    view.turn_source = publication_turn_source(owned.iter().copied());

    // approved 本身只给 payload 资格；实际呈现还须与原已发布事件逐字段一致。
    // Some(empty) 和 None 均不回退 provider raw assistant_blocks。
    let mut used_publications = HashSet::new();
    let mut selected = Vec::new();
    let mut previous_sequence = None;
    let mut missing = false;
    for approved in message
        .approved_assistant_blocks
        .as_deref()
        .unwrap_or_default()
    {
        if approved.request_id != request_id {
            missing = true;
            continue;
        }
        let published = owned.iter().find_map(|event| {
            let agent = publication_agent(event)?;
            if used_publications.contains(agent.event_id.as_str()) {
                return None;
            }
            match &agent.payload {
                AgentEvent::AssistantMessage { block } if *block == *approved => {
                    Some((*event, agent.event_id.as_str(), block))
                }
                _ => None,
            }
        });
        let Some((event, event_id, block)) = published else {
            missing = true;
            continue;
        };
        if previous_sequence.is_some_and(|sequence| event.sequence <= sequence) {
            return Err("原生历史的已发布块顺序冲突，原始记录已保留".to_string());
        }
        previous_sequence = Some(event.sequence);
        used_publications.insert(event_id);
        selected.push(block.clone());
    }
    view.blocks = project_assistant_blocks(selected)?;
    // 上面每项均已逐字段匹配同一 owner 的实际原 publication；raw 回退不带本字段。
    for block in &mut view.blocks {
        block.execution_id = Some(expected.execution_id.clone());
        block.journal_source = publication_block_cursor(owned.iter().copied(), &block.block);
        block.publication_event_id = owned.iter().find_map(|event| {
            let agent = publication_agent(event)?;
            matches!(&agent.payload, AgentEvent::AssistantMessage { block: published } if published == &block.block)
                .then(|| agent.event_id.to_string())
        });
    }

    let mut terminal_ids = HashSet::new();
    let terminals: Vec<_> = owned
        .iter()
        .filter_map(|event| {
            let agent = publication_agent(event)?;
            let AgentEvent::ExecutionStatus(status) = &agent.payload else {
                return None;
            };
            if status.execution_id != expected.execution_id
                || !matches!(
                    status.status,
                    ExecutionStatusKind::Settled
                        | ExecutionStatusKind::Failed
                        | ExecutionStatusKind::Cancelled
                )
                || !terminal_ids.insert(agent.event_id.as_str())
            {
                return None;
            }
            Some((*event, status))
        })
        .collect();
    let terminal = match terminals.as_slice() {
        [(event, status)]
            if status.status == ExecutionStatusKind::Settled
                && status.request_id == expected.request_id
                && status.sequence == expected.sequence =>
        {
            Some((*event, *status))
        }
        _ => None,
    };
    let Some((settled_event, actual_settled)) = terminal else {
        view.unavailable = missing || view.blocks.is_empty();
        return Ok(Some(view));
    };

    let mut final_ids = HashSet::new();
    let finals: Vec<_> = owned
        .iter()
        .filter_map(|event| {
            let agent = publication_agent(event)?;
            if event.sequence >= settled_event.sequence
                || !publication_scope_matches(event, settled_event)
                || !final_ids.insert(agent.event_id.as_str())
            {
                return None;
            }
            match &agent.payload {
                AgentEvent::FinalAnswer(answer) => Some(answer.as_str()),
                _ => None,
            }
        })
        .collect();
    let expected_text = message.content.as_text().unwrap_or_default();
    let answer_matches = match finals.as_slice() {
        [published] => {
            use sha2::{Digest, Sha256};
            !expected_text.trim().is_empty()
                && expected_text.as_bytes() == published.as_bytes()
                && Sha256::digest(expected_text.as_bytes()) == Sha256::digest(published.as_bytes())
        }
        _ => false,
    };

    // Frame AgentExecDone 与产品 Turn/TaskRun 仍分开。原产品关闭若失败/取消，
    // 不能因为前面曾有模型 final 或 Frame settled 就开放成功回复操作。
    let product_terminal = events
        .iter()
        .filter(|event| {
            event.sequence > settled_event.sequence
                && publication_scope_matches(event, settled_event)
        })
        .filter_map(|event| match &event.payload {
            crate::chat_driver::ChatDriverEvent::TurnStatus { status }
                if matches!(status.as_str(), "completed" | "failed" | "cancelled") =>
            {
                Some((event.sequence, status.as_str()))
            }
            _ => None,
        })
        .max_by_key(|(sequence, _)| *sequence);
    view.final_answer_confirmed =
        answer_matches && product_terminal.is_some_and(|(_, status)| status == "completed");
    if view.final_answer_confirmed {
        view.content = Some(expected_text.to_string());
        view.execution_status = Some(actual_settled.clone());
        // 这里只投影原已批准且实际发布的块坐标，不重做最终校验、不读 raw 候选。
        // 明确 final phase 存在时，Unknown 不是最终候选；否则原正常候选为 Unknown。
        let phase = if view
            .blocks
            .iter()
            .any(|item| item.block.phase == echo_agent::agent::AssistantPhase::FinalAnswer)
        {
            echo_agent::agent::AssistantPhase::FinalAnswer
        } else {
            echo_agent::agent::AssistantPhase::Unknown
        };
        let selected = view
            .blocks
            .iter()
            .filter(|item| item.block.phase == phase && item.block.request_id == request_id)
            .filter_map(|item| {
                Some(NativeFinalAnswerBlock {
                    request_id: item.block.request_id.clone(),
                    block_id: item.block.block_id.clone(),
                    sequence: item.block.sequence,
                    publication_event_id: item.publication_event_id.clone()?,
                })
            })
            .collect();
        view.final_answer_source = Some(NativeFinalAnswerSource {
            execution_id: actual_settled.execution_id.clone(),
            request_id: request_id.to_string(),
            sequence: actual_settled.sequence,
            blocks: selected,
        });
    }
    view.unavailable = missing || (!view.final_answer_confirmed && view.blocks.is_empty());
    Ok(Some(view))
}

/// A persisted attachment reference (stored inside SavedMessage).
///
/// `url` is a complete data URL for small inline resources and empty for
/// artifact-backed text resources.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SavedAttachment {
    pub name: String,
    pub mime_type: String,
    pub url: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Execution step for tracking thinking/tool interleaving order
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SavedExecutionStep {
    #[serde(rename = "type")]
    pub step_type: String, // "thinking" or "tool"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

/// 当前消息的 UI 附件元数据；仅接受 object，不解析旧 thinking 数组或 round 投影。
#[derive(Debug, Serialize, Deserialize)]
pub struct AttachmentsPayload {
    /// Stable GUI message identity used to attach TaskRun/Subagent history after reload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Frontend display text. The canonical `StoredMessage.content` remains
    /// the agent-facing projection (for example an artifact reference).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_content: Option<String>,
    #[serde(default)]
    pub execution_steps: Vec<SavedExecutionStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_history_import: Option<NativeHistoryImport>,
    /// Fork的只读展示补充；与原publication许可分开，不能用于核准正文或执行。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_presentation_import: Option<crate::chat_event_log::NativePresentationSupplement>,
    /// Real user-uploaded attachments (images/documents). Despite the column
    /// name `attachments_json` historically holding thinking segments, this key
    /// holds the actual attachment data URL so messages render on reload.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<SavedAttachment>,
}

impl AttachmentsPayload {
    /// 当前格式只有 object；旧数组不能被按字段顺序误解成当前 struct。
    pub fn parse(s: &str) -> Option<Self> {
        let value = serde_json::from_str::<serde_json::Value>(s).ok()?;
        if !value.is_object() {
            return None;
        }
        serde_json::from_value(value).ok()
    }
}

/// GUI 保留 Framework 原调用的 id/type/function/arguments，不另造平铺协议。
pub type SavedToolCall = echo_agent::llm::types::ToolCall;

#[cfg(test)]
mod tests {
    use super::*;

    fn shared_import_original_fixture()
    -> Result<(echo_agent::llm::types::Message, NativeHistoryImport), Box<dyn std::error::Error>>
    {
        use crate::chat_driver::ChatDriverEvent;
        use crate::chat_event_log::{ChatEventLog, ChatEventRetention};
        use echo_agent::agent::{
            AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
        };
        use sha2::{Digest, Sha256};
        let directory = tempfile::tempdir()?;
        let block = AssistantMessageBlock {
            provider_source: None,
            block_id: "original-block".into(),
            request_id: "original-model-request".into(),
            sequence: u64::MAX,
            phase: AssistantPhase::Commentary,
            delta: "原始进度🙂 {not-json}".into(),
            complete: true,
            provider: Some("fixture".into()),
            reasoning: None,
        };
        let mut message = echo_agent::llm::types::Message::assistant(block.delta.clone());
        message.assistant_blocks = Some(vec![block.clone()]);
        message.approved_assistant_blocks = Some(vec![block]);
        let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
        let identity = EventIdentity::new("original-stream", "original-turn")?
            .with_conversation_id("original-conversation")?
            .with_message_id("original-root")?
            .with_execution_id("original-execution")?;
        log.append(
            "original-workspace",
            Some("original-conversation"),
            "original-root",
            ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                &identity,
                1,
                None,
                AgentEvent::AssistantMessage {
                    block: message
                        .assistant_blocks
                        .as_ref()
                        .and_then(|blocks| blocks.first())
                        .ok_or("original block missing")?
                        .clone(),
                },
            )?)),
        )?;
        let events = log.native_history_publications(
            "original-workspace",
            "original-conversation",
            &message,
        )?;
        let source = publication_turn_source(events.iter()).ok_or("original source missing")?;
        let message_id = events
            .first()
            .ok_or("original publication missing")?
            .message_id
            .clone();
        let import = NativeHistoryImport {
            source_workspace_id: source.workspace_id,
            source_conversation_id: source.conversation_id,
            source_root_turn_id: source.root_turn_id,
            source_turn_id: source.turn_id,
            source_message_id: message_id,
            execution_id: source.execution_id,
            message_content_sha256: hex::encode(Sha256::digest(serde_json::to_vec(&message)?)),
            events,
        };
        Ok((message, import))
    }

    #[test]
    fn shared_native_import_accepts_original_progress_and_idempotent_records()
    -> Result<(), Box<dyn std::error::Error>> {
        let (message, mut import) = shared_import_original_fixture()?;
        verify_native_history_import(&message, &import)?;
        let view = project_native_history_publication(
            &message,
            &import.source_workspace_id,
            &import.source_conversation_id,
            &import.events,
        )?
        .ok_or("original progress view missing")?;
        assert!(!view.final_answer_confirmed);
        assert_eq!(view.blocks.len(), 1);
        assert!(view.execution_status.is_none());
        import.events.push(
            import
                .events
                .first()
                .ok_or("original record missing")?
                .clone(),
        );
        verify_native_history_import(&message, &import)?;
        Ok(())
    }

    #[test]
    fn shared_native_import_keeps_provider_values_across_map_orders()
    -> Result<(), Box<dyn std::error::Error>> {
        use echo_agent::llm::types::ProviderResponseMetadata;
        use sha2::{Digest, Sha256};
        let (mut message, mut import) = shared_import_original_fixture()?;
        let response: ProviderResponseMetadata = serde_json::from_str(
            r#"{"protocol":"chat_completions","provider":"fixture","usage":{"z":[null,18446744073709551616],"a":1}}"#,
        )?;
        message.provider_response = Some(response);
        let original = serde_json::to_vec(&message)?;
        import.message_content_sha256 = hex::encode(Sha256::digest(&original));
        verify_native_history_import(&message, &import)?;
        import.message_content_sha256 = native_history_message_sha256(&message)?;
        verify_native_history_import(&message, &import)?;
        assert_eq!(serde_json::to_vec(&message)?, original);
        let usage = message
            .provider_response
            .as_mut()
            .and_then(|p| p.usage.as_mut())
            .ok_or("usage missing")?;
        usage.sort_all_objects();
        assert_eq!(
            hex::encode(Sha256::digest(serde_json::to_vec(&message)?)),
            import.message_content_sha256
        );
        verify_native_history_import(&message, &import)?;
        let changed = message
            .provider_response
            .as_mut()
            .ok_or("provider metadata missing")?;
        changed.usage = Some(serde_json::from_str(
            r#"{"a":1,"z":[18446744073709551616,null]}"#,
        )?);
        assert!(verify_native_history_import(&message, &import).is_err());
        Ok(())
    }

    #[test]
    fn shared_native_import_keeps_serde_digest_distinct_from_canonical_message_and_block()
    -> Result<(), Box<dyn std::error::Error>> {
        use sha2::{Digest, Sha256};
        let (message, import) = shared_import_original_fixture()?;
        let canonical = hex::encode(Sha256::digest(
            echo_agent::utils::canonical_json::canonical_json_bytes(&message)?,
        ));
        assert_ne!(canonical, import.message_content_sha256);
        let mut wrong = import.clone();
        wrong.message_content_sha256 = canonical;
        assert!(verify_native_history_import(&message, &wrong).is_err());
        let block = message
            .approved_assistant_blocks
            .as_ref()
            .and_then(|blocks| blocks.first())
            .ok_or("original block missing")?;
        wrong.message_content_sha256 = hex::encode(Sha256::digest(
            echo_agent::utils::canonical_json::canonical_json_bytes(block)?,
        ));
        assert!(verify_native_history_import(&message, &wrong).is_err());
        let mut changed = message.clone();
        changed.content = echo_agent::llm::types::MessageContent::Text("changed candidate".into());
        assert!(verify_native_history_import(&changed, &import).is_err());
        Ok(())
    }

    #[test]
    fn shared_native_import_rejects_foreign_scope_execution_and_unapproved_event_kinds()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::chat_driver::ChatDriverEvent;
        use echo_agent::agent::{AgentPhase, ExecutionStatus, ExecutionStatusKind};
        use sha2::{Digest, Sha256};
        let (mut message, mut import) = shared_import_original_fixture()?;
        message.execution_status = Some(ExecutionStatus {
            adapter_generated: false,
            execution_id: import.execution_id.clone(),
            request_id: Some("original-model-request".into()),
            sequence: u64::MAX,
            phase: AgentPhase::Thinking,
            status: ExecutionStatusKind::Candidate,
            reason: None,
        });
        import.message_content_sha256 = hex::encode(Sha256::digest(serde_json::to_vec(&message)?));
        verify_native_history_import(&message, &import)?;
        for index in 0..5 {
            let mut wrong = import.clone();
            let event = wrong.events.first_mut().ok_or("original event missing")?;
            match index {
                0 => event.workspace_id = "foreign".into(),
                1 => event.conversation_id = Some("foreign".into()),
                2 => event.root_turn_id = "foreign".into(),
                3 => event.turn_id = "foreign".into(),
                _ => event.message_id = "foreign".into(),
            }
            assert!(verify_native_history_import(&message, &wrong).is_err());
        }
        let mut foreign = import.clone();
        foreign.execution_id = "foreign".into();
        assert!(verify_native_history_import(&message, &foreign).is_err());
        let mut wrong = import.clone();
        let event = wrong.events.first_mut().ok_or("event missing")?;
        let ChatDriverEvent::Agent(agent) = &mut event.payload else {
            return Err("original fixture must have Agent event".into());
        };
        agent.execution_id =
            echo_agent::agent::EventIdentity::new("foreign-stream", "foreign-turn")?
                .with_execution_id("foreign")?
                .execution_id;
        assert!(verify_native_history_import(&message, &wrong).is_err());
        let mut no_agent = import.clone();
        no_agent.events.clear();
        assert!(verify_native_history_import(&message, &no_agent).is_err());
        let mut wrong = import;
        wrong.events.first_mut().ok_or("event missing")?.payload = ChatDriverEvent::ExecutionPath {
            observed_path: "foreign/path".into(),
        };
        assert!(verify_native_history_import(&message, &wrong).is_err());
        Ok(())
    }

    #[test]
    fn shared_native_import_progress_rejects_extra_nonprogress_events()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::chat_driver::ChatDriverEvent;
        let (message, mut import) = shared_import_original_fixture()?;
        let mut extra = import.events.first().ok_or("record missing")?.clone();
        extra.payload = ChatDriverEvent::TurnStatus {
            status: "completed".into(),
        };
        import.events.push(extra);
        assert!(verify_native_history_import(&message, &import).is_err());
        Ok(())
    }

    #[test]
    fn native_turn_source_survives_original_journal_reopen_without_final_inference()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::chat_driver::ChatDriverEvent;
        use crate::chat_event_log::{ChatEventLog, ChatEventRetention};
        use echo_agent::agent::{
            AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
        };
        let directory = tempfile::tempdir()?;
        let block = AssistantMessageBlock {
            provider_source: None,
            block_id: "progress-block".into(),
            request_id: "provider-request".into(),
            sequence: 0,
            phase: AssistantPhase::Commentary,
            delta: "先核对原来源🙂".into(),
            complete: true,
            provider: None,
            reasoning: None,
        };
        let mut message = echo_agent::llm::types::Message::assistant(block.delta.clone());
        message.assistant_blocks = Some(vec![block.clone()]);
        message.approved_assistant_blocks = Some(vec![block.clone()]);
        {
            let log = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
            let identity = EventIdentity::new("stream", "turn")?
                .with_conversation_id("conversation")?
                .with_message_id("root")?
                .with_execution_id("execution")?;
            let event =
                EventEnvelope::new(&identity, 1, None, AgentEvent::AssistantMessage { block })?;
            log.append(
                "workspace",
                Some("conversation"),
                "root",
                ChatDriverEvent::Agent(Box::new(event)),
            )?;
        }
        let reopened = ChatEventLog::open(directory.path(), ChatEventRetention::default())?;
        let events = reopened.native_history_publications("workspace", "conversation", &message)?;
        let view =
            project_native_history_publication(&message, "workspace", "conversation", &events)?
                .ok_or("native view missing")?;
        let expected = NativeTurnSource {
            workspace_id: "workspace".into(),
            conversation_id: "conversation".into(),
            root_turn_id: "root".into(),
            turn_id: "turn".into(),
            execution_id: "execution".into(),
        };
        assert_eq!(view.turn_source, Some(expected.clone()));
        assert_eq!(
            serde_json::from_value::<NativeTurnSource>(serde_json::to_value(&expected)?)?,
            expected
        );
        assert!(!view.final_answer_confirmed);
        assert_eq!(view.blocks.len(), 1);
        let mut conflict = events.clone();
        if let Some(event) = conflict.first_mut() {
            event.turn_id = "foreign-turn".into();
        }
        assert!(publication_turn_source(conflict.iter()).is_none());
        Ok(())
    }

    #[test]
    fn native_message_projection_keeps_exact_identity_and_phase() -> Result<(), String> {
        let first: echo_agent::agent::AssistantMessageBlock =
            serde_json::from_value(serde_json::json!({
                "block_id":"body", "request_id":"request-a", "sequence":0,
                "phase":"commentary", "delta":"先检查", "complete":false,
                "provider":"fixture", "reasoning":null,
            }))
            .map_err(|error| error.to_string())?;
        let mut second = first.clone();
        second.delta = "，再验证。".to_string();
        second.complete = true;
        let mut other = first.clone();
        other.request_id = "request-b".to_string();
        other.delta = "另一请求".to_string();
        other.complete = true;
        let projected = project_assistant_blocks(vec![first, second.clone(), other])?;
        assert_eq!(projected.len(), 2);
        let first = projected.first().ok_or("native block missing")?;
        assert_eq!(first.content, "先检查，再验证。");
        assert_eq!(first.block, second);
        let restored: Vec<SavedAssistantBlock> = serde_json::from_str(
            &serde_json::to_string(&projected).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        assert_eq!(restored.first().map(|view| &view.block), Some(&second));
        Ok(())
    }

    #[test]
    fn native_message_projection_rejects_known_phase_conflict_and_late_delta() -> Result<(), String>
    {
        let first: echo_agent::agent::AssistantMessageBlock =
            serde_json::from_value(serde_json::json!({
                "block_id":"body", "request_id":"request", "sequence":0,
                "phase":"commentary", "delta":"公开正文", "complete":false,
                "provider":null, "reasoning":null,
            }))
            .map_err(|error| error.to_string())?;
        let mut conflict = first.clone();
        conflict.phase = echo_agent::agent::AssistantPhase::Reasoning;
        assert!(project_assistant_blocks(vec![first.clone(), conflict]).is_err());
        let mut completed = first.clone();
        completed.complete = true;
        assert!(project_assistant_blocks(vec![completed, first]).is_err());
        Ok(())
    }

    #[test]
    fn test_saved_message_serialize() -> Result<(), String> {
        let msg = SavedMessage {
            message_id: Some("message-1".to_string()),
            role: "user".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            content: Some("hello".to_string()),
            native_presentation: None,
            presentation_unavailable: false,
            assistant_blocks: None,
            final_answer_confirmed: false,
            execution_status: None,
            final_answer_source: None,
            turn_source: None,
            internal_agent: false,
            agent_input: None,
            tool_calls: None,
            execution_steps: None,
            tool_result: None,
            attachments: None,
        };
        let json = serde_json::to_string(&msg).map_err(|error| error.to_string())?;
        assert!(json.contains("\"role\":\"user\""));
        Ok(())
    }

    #[test]
    fn attachments_payload_round_trips_current_tool_steps_without_retired_fields()
    -> Result<(), String> {
        let payload = AttachmentsPayload {
            message_id: Some("message-1".to_string()),
            display_content: Some("visible text".to_string()),
            execution_steps: vec![SavedExecutionStep {
                step_type: "tool".to_string(),
                index: None,
                call_id: Some("call-1".to_string()),
            }],
            native_history_import: None,
            native_presentation_import: None,
            attachments: Vec::new(),
        };
        let encoded = serde_json::to_string(&payload).map_err(|error| error.to_string())?;
        let decoded = AttachmentsPayload::parse(&encoded).ok_or("current payload missing")?;
        assert_eq!(
            decoded
                .execution_steps
                .first()
                .and_then(|step| step.call_id.as_deref()),
            Some("call-1")
        );
        let wire: serde_json::Value =
            serde_json::from_str(&encoded).map_err(|error| error.to_string())?;
        assert!(wire.get("thinking_segments").is_none());
        assert!(wire.get("execution_rounds").is_none());
        Ok(())
    }

    #[test]
    fn execution_steps_store_tool_call_identity() -> Result<(), String> {
        let step = SavedExecutionStep {
            step_type: "tool".to_string(),
            index: None,
            call_id: Some("call-42".to_string()),
        };
        let value = serde_json::to_value(step).map_err(|error| error.to_string())?;
        assert_eq!(
            value.get("call_id").and_then(serde_json::Value::as_str),
            Some("call-42")
        );
        assert!(value.get("index").is_none());
        Ok(())
    }

    #[test]
    fn attachments_payload_rejects_non_object_input() {
        for raw in [r#"["分析","完成"]"#, "[]", "null", "42", r#""text""#] {
            assert!(AttachmentsPayload::parse(raw).is_none());
        }
    }
}

#[path = "conversation_resource_display.rs"]
mod resource_display;
pub use resource_display::{
    ResourceDisplayAttachment, ResourceDisplayContentKind, ResourceDisplayPage,
    ResourceDisplayPart, ResourceDisplayPartKind, read_non_assistant_history_display_page,
};
