//! Current terminal results and original native facts. Display history may be
//! pruned without losing either a result or its producer's idempotency key.

use serde::{Deserialize, Serialize};

use super::business_tables::records::ShadowError;
use super::types::{RunTurnStatus, RuntimeEventKind, RuntimeTaskEvent};

pub(crate) const TASK_TEXT_CODEC: &str = "json/echo-task-text-ref-v1";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TaskValueField {
    AssistantDelta,
    Reasoning,
    ProviderSource,
    FinalAnswer,
    DirectAnswer,
    SubagentOutput,
}
impl TaskValueField {
    fn pointer(self) -> &'static str {
        match self {
            Self::AssistantDelta => "/payload/agent_envelope/payload/data/block/delta",
            Self::Reasoning => "/payload/agent_envelope/payload/data/block/reasoning",
            Self::ProviderSource => "/payload/agent_envelope/payload/data/block/provider_source",
            Self::FinalAnswer => "/payload/agent_envelope/payload/data",
            Self::DirectAnswer => "/payload/direct_result/final_answer",
            Self::SubagentOutput => "/payload/full_output",
        }
    }
    fn text(self) -> bool {
        !matches!(self, Self::Reasoning | Self::ProviderSource)
    }
    fn pin(self, id: &str) -> Result<String, ShadowError> {
        serde_json::to_string(&(id, self)).map_err(|error| ShadowError::Encode(error.to_string()))
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskValueReference {
    field: TaskValueField,
    body_content_id: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskTextReference {
    event: serde_json::Value,
    references: Vec<TaskValueReference>,
}

type EncodedRuntimeText = (String, Vec<(String, String, bool)>);

pub(crate) fn encode_runtime_text(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    event: &RuntimeTaskEvent,
) -> Result<Option<EncodedRuntimeText>, ShadowError> {
    let (fields, id, direct) = if event.event_type == RuntimeEventKind::Note
        && event
            .payload
            .get("kind")
            .and_then(serde_json::Value::as_str)
            == Some("native_agent_event")
    {
        let envelope = native_envelope(event)?;
        let fields = match &envelope.payload {
            echo_agent::agent::AgentEvent::AssistantMessage { .. } => vec![
                TaskValueField::AssistantDelta,
                TaskValueField::Reasoning,
                TaskValueField::ProviderSource,
            ],
            echo_agent::agent::AgentEvent::FinalAnswer(_) => vec![TaskValueField::FinalAnswer],
            _ => return Ok(None),
        };
        (fields, envelope.event_id.to_string(), false)
    } else if event.event_type == RuntimeEventKind::SubagentReleased {
        if event
            .payload
            .get("full_output")
            .and_then(serde_json::Value::as_str)
            .is_none()
        {
            return Ok(None);
        }
        (
            vec![TaskValueField::SubagentOutput],
            serde_json::to_string(&(
                event.step_id.as_deref().ok_or_else(|| {
                    ShadowError::Encode("original Subagent output has no physical execution".into())
                })?,
                event.seq,
            ))
            .map_err(|error| ShadowError::Encode(error.to_string()))?,
            false,
        )
    } else if event.event_type == RuntimeEventKind::RunTurnFinished
        && event
            .payload
            .pointer("/direct_result/source")
            .and_then(serde_json::Value::as_str)
            == Some("receipt")
    {
        if event
            .payload
            .pointer("/direct_result/final_answer")
            .and_then(serde_json::Value::as_str)
            .is_none()
        {
            return Ok(None);
        }
        let turn = event
            .payload
            .get("turn_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ShadowError::Encode("direct result original turn is missing".into()))?;
        (vec![TaskValueField::DirectAnswer], turn.to_string(), true)
    } else {
        return Ok(None);
    };
    let mut value =
        serde_json::to_value(event).map_err(|error| ShadowError::Encode(error.to_string()))?;
    let mut references = Vec::new();
    let mut pins = Vec::new();
    for field in fields {
        let Some(body) = value.pointer_mut(field.pointer()) else {
            continue;
        };
        if body.is_null() {
            continue;
        }
        let body_content_id = if field.text() {
            echo_agent::sqlite::put_text(
                connection,
                body.as_str()
                    .ok_or_else(|| ShadowError::Encode("original text is not a string".into()))?,
            )
        } else {
            echo_agent::sqlite::put_json(connection, echo_agent::sqlite::CODEC_JSON, &*body)
        }
        .map_err(|error| ShadowError::Encode(error.to_string()))?;
        *body = serde_json::Value::Null;
        pins.push((field.pin(&id)?, body_content_id.clone(), direct));
        references.push(TaskValueReference {
            field,
            body_content_id,
        });
    }
    let metadata = echo_agent::sqlite::put_json(
        connection,
        TASK_TEXT_CODEC,
        &TaskTextReference {
            event: value,
            references,
        },
    )
    .map_err(|error| ShadowError::Encode(error.to_string()))?;
    Ok(Some((metadata, pins)))
}

pub(crate) fn decode_runtime_text(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    bytes: &[u8],
) -> Result<serde_json::Value, ShadowError> {
    use echo_agent::sqlite::rusqlite::OptionalExtension;
    let mut reference: TaskTextReference =
        serde_json::from_slice(bytes).map_err(|error| ShadowError::Decode(error.to_string()))?;
    let skeleton: RuntimeTaskEvent = serde_json::from_value(reference.event.clone())
        .map_err(|error| ShadowError::Decode(error.to_string()))?;
    let direct = skeleton.event_type == RuntimeEventKind::RunTurnFinished;
    let id = if direct {
        if skeleton
            .payload
            .pointer("/direct_result/source")
            .and_then(serde_json::Value::as_str)
            != Some("receipt")
        {
            return Err(ShadowError::Decode("invalid original direct source".into()));
        }
        skeleton
            .payload
            .get("turn_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ShadowError::Decode("direct source turn is missing".into()))?
            .to_string()
    } else if skeleton.event_type == RuntimeEventKind::SubagentReleased {
        serde_json::to_string(&(
            skeleton.step_id.as_deref().ok_or_else(|| {
                ShadowError::Decode("original Subagent output execution is missing".into())
            })?,
            skeleton.seq,
        ))
        .map_err(|error| ShadowError::Decode(error.to_string()))?
    } else {
        let header: echo_agent::agent::EventEnvelope<serde_json::Value> = serde_json::from_value(
            skeleton
                .payload
                .get("agent_envelope")
                .cloned()
                .ok_or_else(|| ShadowError::Decode("native source header missing".into()))?,
        )
        .map_err(|error| ShadowError::Decode(error.to_string()))?;
        header.event_id.to_string()
    };
    let family = if direct { "direct_body" } else { "native_body" };
    let mut fields = std::collections::BTreeSet::new();
    if reference.references.is_empty() {
        return Err(ShadowError::Decode(
            "text source references are missing".into(),
        ));
    }
    for body in reference.references {
        if !fields.insert(body.field)
            || matches!(body.field, TaskValueField::DirectAnswer) != direct
            || matches!(body.field, TaskValueField::SubagentOutput)
                != (skeleton.event_type == RuntimeEventKind::SubagentReleased)
        {
            return Err(ShadowError::Decode(
                "source references changed their original typed fields".into(),
            ));
        }
        let pin:Option<String>=connection.query_row("SELECT payload_content_id FROM echo_product_task_record WHERE run_id=?1 AND record_kind=?2 AND record_id=?3",echo_agent::sqlite::rusqlite::params![skeleton.run_id,family,body.field.pin(&id)?],|row|row.get(0)).optional().map_err(|error|ShadowError::Decode(error.to_string()))?;
        if pin.as_deref() != Some(body.body_content_id.as_str()) {
            return Err(ShadowError::Decode(
                "source lost its current original content reference".into(),
            ));
        }
        let (codec, bytes) = echo_agent::sqlite::get_content(connection, &body.body_content_id)
            .map_err(|error| ShadowError::Decode(error.to_string()))?
            .ok_or_else(|| ShadowError::Decode("original source content is missing".into()))?;
        let value = if body.field.text() {
            if codec != echo_agent::sqlite::CODEC_TEXT {
                return Err(ShadowError::Decode(
                    "original text has the wrong codec".into(),
                ));
            }
            serde_json::Value::String(
                String::from_utf8(bytes).map_err(|error| ShadowError::Decode(error.to_string()))?,
            )
        } else {
            if codec != echo_agent::sqlite::CODEC_JSON {
                return Err(ShadowError::Decode(
                    "original structured source has the wrong codec".into(),
                ));
            }
            serde_json::from_slice(&bytes)
                .map_err(|error| ShadowError::Decode(error.to_string()))?
        };
        let target = reference
            .event
            .pointer_mut(body.field.pointer())
            .ok_or_else(|| ShadowError::Decode("original source field is missing".into()))?;
        if !target.is_null() {
            return Err(ShadowError::Decode(
                "source template contains an unexpected second body".into(),
            ));
        }
        *target = value;
    }
    if !direct && skeleton.event_type != RuntimeEventKind::SubagentReleased {
        let event: RuntimeTaskEvent = serde_json::from_value(reference.event.clone())
            .map_err(|error| ShadowError::Decode(error.to_string()))?;
        native_envelope(&event)?;
    }
    Ok(reference.event)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum DirectResultSource {
    /// Reuse the immutable Note blob already retained by the native-fact row.
    Native { event_id: String },
    /// Explicit embeddings can return a receipt without a native witness.
    /// Keep None, an explicit empty answer, and nonempty answers distinct.
    Receipt { final_answer: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectRunResult {
    pub run_id: String,
    pub turn_id: String,
    pub status: RunTurnStatus,
    pub final_message_id: Option<String>,
    pub final_answer: Option<String>,
}

pub(crate) fn native_envelope(
    event: &RuntimeTaskEvent,
) -> Result<echo_agent::agent::EventEnvelope, ShadowError> {
    if event.event_type != RuntimeEventKind::Note
        || event
            .payload
            .get("kind")
            .and_then(serde_json::Value::as_str)
            != Some("native_agent_event")
    {
        return Err(ShadowError::Decode(
            "current native fact is not an original Agent Note".into(),
        ));
    }
    let envelope: echo_agent::agent::EventEnvelope = serde_json::from_value(
        event
            .payload
            .get("agent_envelope")
            .cloned()
            .ok_or_else(|| {
                ShadowError::Decode("current native fact has no original envelope".into())
            })?,
    )
    .map_err(|error| ShadowError::Decode(error.to_string()))?;
    if envelope.run_id.as_ref().map(|id| id.as_str()) != Some(event.run_id.as_str())
        || envelope.execution_id.as_ref().map(|id| id.as_str()) != event.step_id.as_deref()
    {
        return Err(ShadowError::Decode(
            "current native fact changed its original owner".into(),
        ));
    }
    let violations =
        echo_agent::agent::validate_envelope_trajectory(std::slice::from_ref(&envelope));
    if !violations.is_empty() {
        return Err(ShadowError::Decode(format!(
            "native source integrity: {}",
            violations.join("; ")
        )));
    }
    Ok(envelope)
}

pub(crate) fn native_final_status(
    turn_id: &str,
    message_id: Option<&str>,
    answer: &str,
) -> Result<String, ShadowError> {
    use sha2::{Digest, Sha256};
    let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(&serde_json::json!([
        message_id, answer
    ]))
    .map_err(|error| ShadowError::Encode(error.to_string()))?;
    Ok(format!(
        "final_answer:{turn_id}:{:x}",
        Sha256::digest(bytes)
    ))
}

impl super::store::TaskRuntimeStore {
    pub fn direct_run_result(
        &self,
        run_id: &str,
    ) -> Result<Option<DirectRunResult>, super::StoreError> {
        let Some(state) = self.get_run_state(run_id)? else {
            return Ok(None);
        };
        let Some(turn) = state.continuation.and_then(|state| state.last_turn) else {
            return Ok(None);
        };
        self.direct_result_for_turn(run_id, &turn.turn_id)
    }

    pub(crate) fn direct_result_for_turn(
        &self,
        run_id: &str,
        turn_id: &str,
    ) -> Result<Option<DirectRunResult>, super::StoreError> {
        let Some(event) = self.repository.current_direct_result(run_id, turn_id)? else {
            return Ok(None);
        };
        if event.run_id != run_id
            || event.event_type != RuntimeEventKind::RunTurnFinished
            || event
                .payload
                .get("turn_id")
                .and_then(serde_json::Value::as_str)
                != Some(turn_id)
        {
            return Err(super::StoreError::InvalidPlan(
                "current direct result belongs to another original turn".into(),
            ));
        }
        let status = event
            .payload
            .get("status")
            .and_then(serde_json::Value::as_str)
            .and_then(RunTurnStatus::from_wire)
            .ok_or_else(|| {
                super::StoreError::InvalidPlan("current direct result has no typed terminal".into())
            })?;
        if status == RunTurnStatus::Running {
            return Err(super::StoreError::InvalidPlan(
                "direct result is not terminal".into(),
            ));
        }
        let final_message_id = event
            .payload
            .get("final_message_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let source_value = event.payload.get("direct_result").cloned().ok_or_else(|| {
            super::StoreError::InvalidPlan(
                "current direct result has no original result source".into(),
            )
        })?;
        if source_value
            .get("source")
            .and_then(serde_json::Value::as_str)
            == Some("receipt")
            && source_value.get("final_answer").is_none()
        {
            return Err(super::StoreError::InvalidPlan(
                "direct receipt lost its explicit answer presence".into(),
            ));
        }
        let source: DirectResultSource = serde_json::from_value(source_value)?;
        let final_answer = match source {
            DirectResultSource::Receipt { final_answer } => final_answer,
            DirectResultSource::Native { event_id } => {
                let event = self
                    .repository
                    .current_native_fact(run_id, &event_id)?
                    .ok_or_else(|| {
                        super::StoreError::InvalidPlan(
                            "current direct result lost its original native fact".into(),
                        )
                    })?;
                let envelope = native_envelope(&event)?;
                if envelope.event_id.as_str() != event_id
                    || envelope.turn_id.as_str() != turn_id
                    || envelope.message_id.as_ref().map(|id| id.as_str())
                        != final_message_id.as_deref()
                {
                    return Err(super::StoreError::InvalidPlan(
                        "direct result reference changed its original native identity".into(),
                    ));
                }
                match envelope.payload {
                    echo_agent::agent::AgentEvent::FinalAnswer(answer) => Some(answer),
                    _ => {
                        return Err(super::StoreError::InvalidPlan(
                            "direct result source is not an original final answer".into(),
                        ));
                    }
                }
            }
        };
        Ok(Some(DirectRunResult {
            run_id: run_id.to_string(),
            turn_id: turn_id.to_string(),
            status,
            final_message_id,
            final_answer,
        }))
    }
}
