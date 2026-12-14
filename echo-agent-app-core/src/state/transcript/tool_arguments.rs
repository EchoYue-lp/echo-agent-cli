use echo_agent::{
    error::{MemoryError, Result},
    llm::types::Message,
    sqlite::{CODEC_TEXT, get_content, put_content, rusqlite::Connection},
};

pub(in crate::state) fn spill(
    connection: &Connection,
    message: &mut Message,
) -> Result<Vec<Option<String>>> {
    let Some(calls) = message.tool_calls.as_mut() else {
        return Ok(Vec::new());
    };
    if calls
        .iter()
        .all(|call| call.function.arguments.len() <= super::INLINE_LIMIT)
    {
        return Ok(Vec::new());
    }
    calls
        .iter_mut()
        .map(|call| {
            let argument = &mut call.function.arguments;
            if argument.len() <= super::INLINE_LIMIT {
                return Ok(None);
            }
            let id = put_content(connection, CODEC_TEXT, argument.as_bytes())?;
            argument.clear();
            Ok(Some(id))
        })
        .collect()
}

pub(in crate::state) fn restore(
    connection: &Connection,
    message: &mut Message,
    references: Vec<Option<String>>,
) -> Result<()> {
    if references.is_empty() {
        return Ok(());
    }
    let calls = message
        .tool_calls
        .as_mut()
        .filter(|calls| calls.len() == references.len())
        .ok_or_else(|| invalid("tool argument references disagree with call positions"))?;
    for (call, reference) in calls.iter_mut().zip(references) {
        let Some(reference) = reference else {
            continue;
        };
        if !call.function.arguments.is_empty() {
            return Err(invalid("tool argument has two storage locations").into());
        }
        call.function.arguments = read(connection, &reference)?;
    }
    Ok(())
}

pub(in crate::state) fn read(connection: &Connection, reference: &str) -> Result<String> {
    let (_, bytes) = get_content(connection, reference)?
        .filter(|(codec, bytes)| codec == CODEC_TEXT && bytes.len() > super::INLINE_LIMIT)
        .ok_or_else(|| invalid("missing or invalid tool argument content"))?;
    Ok(String::from_utf8(bytes).map_err(|error| invalid(error.to_string()))?)
}

fn invalid(message: impl Into<String>) -> MemoryError {
    MemoryError::SerializationError(message.into())
}
