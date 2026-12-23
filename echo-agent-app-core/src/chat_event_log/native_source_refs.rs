//! Current-format source templates retain typed content references. JSON Pointer
//! addresses logical values only; no original JSON bytes or escapes are parsed.
use super::*;
use echo_agent::sqlite::rusqlite::{Connection, params};
const CODEC: &str = "json/echo-chat-source-references-v1";
const FORMAT: &str = "echo-chat-source-references-v1";
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceReference {
    target_pointer: String,
    content_id: String,
    value_pointer: String,
    codec: String,
    sha256: String,
    bytes: u64,
    text: bool,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceTemplate {
    format: String,
    template: serde_json::Value,
    references: Vec<SourceReference>,
}
fn content_header(
    connection: &Connection,
    id: &str,
) -> Result<(String, u64, String), ChatEventLogError> {
    let (codec, bytes, sha): (String, i64, Vec<u8>) = connection
        .prepare_cached(
            "SELECT codec,byte_length,sha256 FROM echo_agent_content_blob WHERE content_id=?1",
        )
        .and_then(|mut statement| {
            statement.query_row([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        })
        .map_err(|error| storage_error("read original source reference header", error))?;
    if sha.len() != 32 {
        return Err(ChatEventLogError::Storage(
            "source reference SHA length is invalid".into(),
        ));
    }
    Ok((
        codec,
        u64::try_from(bytes).map_err(|error| storage_error("source reference bytes", error))?,
        hex::encode(sha),
    ))
}
fn reference(
    connection: &Connection,
    target: &str,
    id: String,
    value_pointer: &str,
    text: bool,
) -> Result<SourceReference, ChatEventLogError> {
    let (codec, bytes, sha256) = content_header(connection, &id)?;
    Ok(SourceReference {
        target_pointer: target.into(),
        content_id: id,
        value_pointer: value_pointer.into(),
        codec,
        sha256,
        bytes,
        text,
    })
}
fn replace(
    template: &mut serde_json::Value,
    target: &str,
    original: &serde_json::Value,
) -> Result<(), ChatEventLogError> {
    let value = template.pointer_mut(target).ok_or_else(|| {
        ChatEventLogError::Storage(format!("original source pointer {target} is missing"))
    })?;
    if value != original {
        return Err(ChatEventLogError::Storage(
            "original source typed value differs from retained content".into(),
        ));
    }
    *value = serde_json::Value::Null;
    Ok(())
}
fn equal_targets(template: &serde_json::Value, value: &serde_json::Value) -> Vec<String> {
    fn visit(
        node: &serde_json::Value,
        target: &serde_json::Value,
        path: &str,
        out: &mut Vec<String>,
    ) {
        if node == target {
            out.push(path.into());
            return;
        }
        match node {
            serde_json::Value::Object(values) => {
                for (key, value) in values {
                    visit(
                        value,
                        target,
                        &format!("{path}/{}", key.replace('~', "~0").replace('/', "~1")),
                        out,
                    )
                }
            }
            serde_json::Value::Array(values) => {
                for (index, value) in values.iter().enumerate() {
                    visit(value, target, &format!("{path}/{index}"), out)
                }
            }
            _ => {}
        }
    }
    let mut result = Vec::new();
    visit(template, value, "", &mut result);
    result
}
pub(super) fn put_source(
    connection: &Connection,
    scope: &ChatEventScope,
    event: &ChatEventEnvelope,
    stored: &PersistedChatChange,
) -> Result<String, ChatEventLogError> {
    let mut template = serde_json::to_value(stored)
        .map_err(|error| storage_error("encode original source template", error))?;
    let mut references = Vec::new();
    if let ChatDriverEvent::Agent(agent) = &event.payload {
        if let echo_agent::agent::AgentEvent::AssistantMessage { block } = &agent.payload {
            let base = "/event/payload/event/payload/data/block";
            let id = echo_agent::sqlite::put_text(connection, &block.delta)?;
            let target = format!("{base}/delta");
            replace(
                &mut template,
                &target,
                &serde_json::Value::String(block.delta.clone()),
            )?;
            references.push(reference(connection, &target, id, "", true)?);
            for (name, value, codec) in [
                (
                    "reasoning",
                    block
                        .reasoning
                        .as_ref()
                        .map(serde_json::to_value)
                        .transpose()
                        .map_err(|error| storage_error("source reasoning", error))?,
                    echo_agent::sqlite::CODEC_JSON,
                ),
                (
                    "provider_source",
                    block
                        .provider_source
                        .as_ref()
                        .map(serde_json::to_value)
                        .transpose()
                        .map_err(|error| storage_error("source provider", error))?,
                    echo_agent::sqlite::CODEC_PROVIDER_SOURCE,
                ),
            ] {
                if let Some(value) = value {
                    let id = echo_agent::sqlite::put_json(connection, codec, &value)?;
                    let target = format!("{base}/{name}");
                    replace(&mut template, &target, &value)?;
                    references.push(reference(connection, &target, id, "", false)?);
                }
            }
        } else if let echo_agent::agent::AgentEvent::FinalAnswer(answer) = &agent.payload {
            let target = "/event/payload/event/payload/data";
            let id = echo_agent::sqlite::put_text(connection, answer)?;
            replace(
                &mut template,
                target,
                &serde_json::Value::String(answer.clone()),
            )?;
            references.push(reference(connection, target, id, "", true)?);
        }
    }
    let maps_activity = match &event.payload {
        ChatDriverEvent::Execution(_) => true,
        ChatDriverEvent::Agent(agent) => matches!(
            &agent.payload,
            echo_agent::agent::AgentEvent::Chart { .. }
                | echo_agent::agent::AgentEvent::ToolResult { .. }
        ),
        _ => false,
    };
    if maps_activity
        && let Some(id) =
            native_display_activity::activity_source_content_id(connection, scope, event)?
    {
        let (codec, bytes) = echo_agent::sqlite::get_content(connection, &id)?
            .ok_or_else(|| ChatEventLogError::Storage("activity source body missing".into()))?;
        if codec != echo_agent::sqlite::CODEC_JSON {
            return Err(ChatEventLogError::Storage(
                "activity source body codec differs".into(),
            ));
        }
        let body: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|error| storage_error("decode activity source body", error))?;
        let candidate = match &event.payload {
            ChatDriverEvent::Execution(_) => body
                .pointer("/payload/data/event")
                .map(|value| ("/payload/data/event", value)),
            ChatDriverEvent::Agent(agent) => match &agent.payload {
                echo_agent::agent::AgentEvent::Chart { .. }
                | echo_agent::agent::AgentEvent::ToolResult { .. } => body
                    .pointer("/payload/data/spec")
                    .map(|value| ("/payload/data/spec", value)),
                _ => None,
            },
            _ => None,
        };
        if let Some((pointer, value)) = candidate {
            for target in equal_targets(&template, value) {
                if target.is_empty() {
                    continue;
                }
                replace(&mut template, &target, value)?;
                references.push(reference(connection, &target, id.clone(), pointer, false)?);
            }
        }
    }
    let stored = SourceTemplate {
        format: FORMAT.into(),
        template,
        references,
    };
    let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(&stored)
        .map_err(|error| storage_error("encode original source refs", error))?;
    // Validate with the same decoder used on read, including its nesting limit.
    let validated: SourceTemplate = serde_json::from_slice(&bytes)
        .map_err(|error| storage_error("validate original source refs", error))?;
    let source = echo_agent::sqlite::put_content(connection, CODEC, &bytes)?;
    // Every referenced body is a real existing FK, rather than a JSON id that a
    // content collector could mistake for an unowned blob.
    if !validated.references.is_empty() {
        let mut retain = connection
            .prepare_cached(
                "INSERT OR IGNORE INTO echo_product_chat_projection
                 (publication_key,workspace_id,conversation_id,turn_id,source_content_id,
                  selection_present,selection_content_id,revision)
                 VALUES(?1,?2,?3,NULL,?4,0,NULL,?5)",
            )
            .map_err(|error| storage_error("prepare original source body retention", error))?;
        let revision = echo_agent::sqlite::encode_sequence(1);
        for (index, reference) in validated.references.iter().enumerate() {
            let key = format!("source-body:{source}:{index}");
            retain
                .execute(params![
                    key,
                    scope.workspace_id(),
                    scope.conversation_id(),
                    reference.content_id,
                    revision.as_slice(),
                ])
                .map_err(|error| storage_error("retain original source body", error))?;
        }
    }
    Ok(source)
}
pub(super) fn read_source(connection: &Connection, id: &str) -> Result<Vec<u8>, ChatEventLogError> {
    let (codec, bytes) = echo_agent::sqlite::get_content(connection, id)?
        .ok_or_else(|| ChatEventLogError::Storage("original source content missing".into()))?;
    if codec != CODEC {
        return Err(ChatEventLogError::Storage(
            "original chat source codec is invalid".into(),
        ));
    }
    let stored: SourceTemplate = serde_json::from_slice(&bytes)
        .map_err(|error| storage_error("decode original source refs", error))?;
    if stored.format != FORMAT || stored.references.len() > 16 {
        return Err(ChatEventLogError::Storage(
            "original source reference format/count invalid".into(),
        ));
    }
    let mut value = stored.template;
    let mut used = HashSet::new();
    for reference in stored.references {
        if !used.insert(reference.target_pointer.clone()) {
            return Err(ChatEventLogError::Storage(
                "duplicate original source target".into(),
            ));
        }
        let actual = content_header(connection, &reference.content_id)?;
        if actual != (reference.codec.clone(), reference.bytes, reference.sha256) {
            return Err(ChatEventLogError::Storage(
                "original source reference metadata differs".into(),
            ));
        }
        let (codec, bytes) = echo_agent::sqlite::get_content(connection, &reference.content_id)?
            .ok_or_else(|| {
                ChatEventLogError::Storage("original source referenced body missing".into())
            })?;
        let body = if reference.text {
            if codec != echo_agent::sqlite::CODEC_TEXT || !reference.value_pointer.is_empty() {
                return Err(ChatEventLogError::Storage(
                    "original source text codec/pointer invalid".into(),
                ));
            }
            serde_json::Value::String(
                String::from_utf8(bytes)
                    .map_err(|error| storage_error("source text UTF8", error))?,
            )
        } else {
            let body: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|error| storage_error("source JSON body", error))?;
            body.pointer(&reference.value_pointer)
                .cloned()
                .ok_or_else(|| {
                    ChatEventLogError::Storage("original source body pointer missing".into())
                })?
        };
        let target = value
            .pointer_mut(&reference.target_pointer)
            .ok_or_else(|| {
                ChatEventLogError::Storage("original source template target missing".into())
            })?;
        if !target.is_null() {
            return Err(ChatEventLogError::Storage(
                "original source template target was not reserved".into(),
            ));
        }
        *target = body;
    }
    echo_agent::utils::canonical_json::canonical_json_bytes(&value)
        .map_err(|error| storage_error("restore original source logical value", error))
}
