use super::{ExecEvent, ExecEventScope, RuntimeEventKind, SubagentEventMetadata};
use ts_rs::TS;

#[test]
fn export_exec_event_typescript_contract() -> Result<(), String> {
    ExecEventScope::export().map_err(|error| error.to_string())?;
    RuntimeEventKind::export().map_err(|error| error.to_string())?;
    SubagentEventMetadata::export().map_err(|error| error.to_string())?;
    ExecEvent::export().map_err(|error| error.to_string())?;
    Ok(())
}

#[test]
fn app_owned_exec_event_serializes_absent_framework_metadata_as_null() -> Result<(), String> {
    let value = serde_json::to_value(ExecEvent::run(
        "workspace-1",
        "conversation-1",
        "run-1",
        RuntimeEventKind::RunStarted,
        serde_json::json!({}),
    ))
    .map_err(|error| error.to_string())?;
    assert!(
        value
            .get("framework_event")
            .is_some_and(serde_json::Value::is_null)
    );
    Ok(())
}
