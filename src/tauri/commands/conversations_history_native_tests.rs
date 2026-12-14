use super::*;
use echo_agent::memory::{
    StoreHistoryContentRef, StoreHistoryExecutionCoordinates, StoreHistoryToolCallManifest,
};

fn snapshot() -> anyhow::Result<String> {
    Ok(encode_token(&ScopedSnapshot {
        workspace_id: "workspace".into(),
        workspace_generation: "generation".into(),
        conversation_id: "conversation".into(),
        store_snapshot: "store-snapshot".into(),
    })?)
}
fn body(bytes: Option<u64>) -> StoreHistoryContentRef {
    StoreHistoryContentRef {
        reference: "opaque-physical-ref".into(),
        bytes,
        sha256: Some("content-sha".into()),
    }
}
fn info() -> StoreHistoryMessageInfo {
    StoreHistoryMessageInfo {
        confirmed_answer: None,
        metadata_extensions: None,
        canonical_ordinal: u64::MAX,
        native: true,
        native_manifest: Some(echo_agent::memory::StoreHistoryNativeManifest {
            version_id: "version".into(),
            message_digest: "message-digest".into(),
            candidate_content: None,
            raw: None,
            approved: Some(StoreHistoryNativeView {
                reference: "empty-approved-view".into(),
                block_count: 0,
                sources: Vec::new(),
                sources_complete: true,
            }),
        }),
        metadata_complete: false,
        raw_blocks: None,
        approved_blocks: Some(0),
        execution_status: StoreHistoryField::Absent,
        provider_response: StoreHistoryField::Absent,
        tool_calls: Some(StoreHistoryToolCallManifest {
            count: "0".into(),
            reference: "empty-calls".into(),
        }),
        execution_coordinates: StoreHistoryField::Absent,
        provider_response_coordinates: StoreHistoryField::Absent,
    }
}

#[test]
fn body_view_and_tool_view_tokens_have_distinct_purposes() -> anyhow::Result<()> {
    let snapshot = snapshot()?;
    let value = message_info(&snapshot, "9007199254740993", &info())?;
    let view = value
        .pointer("/native_manifest/approved/view_ref")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("view missing"))?;
    let calls = value
        .pointer("/tool_calls/view_ref")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("calls missing"))?;
    assert!(view_owner(view, &snapshot, true).is_ok());
    assert!(view_owner(view, &snapshot, false).is_err());
    assert!(view_owner(calls, &snapshot, false).is_ok());
    assert!(view_owner(calls, "other snapshot", false).is_err());
    assert!(decode_token::<super::super::ScopedContentRef>(view).is_err());
    let reference = content_reference(&snapshot, "part_delta", &body(Some(7)))?;
    assert_eq!(reference.get("bytes").and_then(Value::as_str), Some("7"));
    let token = reference
        .get("ref")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("body missing"))?;
    assert!(decode_token::<super::super::ScopedContentRef>(token).is_ok());
    assert!(view_owner(token, &snapshot, true).is_err());
    Ok(())
}

#[test]
fn raw_absent_approved_empty_and_exact_counts_survive_wire() -> anyhow::Result<()> {
    let value = message_info(&snapshot()?, "9007199254740993", &info())?;
    assert!(
        value
            .pointer("/native_manifest/raw")
            .is_some_and(Value::is_null)
    );
    assert_eq!(
        value
            .pointer("/native_manifest/approved/block_count")
            .and_then(Value::as_str),
        Some("0")
    );
    assert_eq!(
        value.get("canonical_ordinal").and_then(Value::as_str),
        Some("18446744073709551615")
    );
    assert_eq!(
        value.pointer("/tool_calls/count").and_then(Value::as_str),
        Some("0")
    );
    assert_eq!(value.get("publication_pending"), Some(&Value::Bool(true)));
    assert!(value.get("final_answer_confirmed").is_none());
    Ok(())
}

#[test]
fn loaded_deferred_and_absent_fields_preserve_original_presence() -> anyhow::Result<()> {
    let snapshot = snapshot()?;
    let absent = field::<Value>(&snapshot, "provider_response", &StoreHistoryField::Absent)?;
    let deferred = field::<Value>(
        &snapshot,
        "provider_response",
        &StoreHistoryField::Deferred {
            reference: body(Some(9007199254740993)),
        },
    )?;
    let loaded = field(
        &snapshot,
        "provider_response",
        &StoreHistoryField::Loaded {
            value: serde_json::json!({"request_id":"","model":null,"usage":{"tokens":u64::MAX}}),
            reference: body(Some(100)),
        },
    )?;
    assert_eq!(absent.get("state").and_then(Value::as_str), Some("absent"));
    assert!(absent.get("value").is_none());
    assert_eq!(
        deferred.get("state").and_then(Value::as_str),
        Some("deferred")
    );
    assert!(deferred.get("value").is_none());
    assert_eq!(
        deferred.pointer("/reference/bytes").and_then(Value::as_str),
        Some("9007199254740993")
    );
    assert_eq!(
        loaded.pointer("/value/request_id").and_then(Value::as_str),
        Some("")
    );
    assert!(loaded.pointer("/value/model").is_some_and(Value::is_null));
    assert_eq!(
        loaded
            .pointer("/value/usage/tokens")
            .and_then(Value::as_str),
        Some("18446744073709551615")
    );
    Ok(())
}

#[test]
fn loaded_arbitrary_precision_integers_remain_exact_without_coercing_decimals() -> anyhow::Result<()>
{
    let value: Value = serde_json::from_str(
        r#"{"usage":{"above_u64":18446744073709551616,"below_i64":-9223372036854775809,"fraction":1.25,"scientific":1.25e-4},"opaque":"18446744073709551616"}"#,
    )?;
    let loaded = field(
        &snapshot()?,
        "provider_response",
        &StoreHistoryField::Loaded {
            value,
            reference: body(Some(200)),
        },
    )?;
    assert_eq!(
        loaded
            .pointer("/value/usage/above_u64")
            .and_then(Value::as_str),
        Some("18446744073709551616")
    );
    assert_eq!(
        loaded
            .pointer("/value/usage/below_i64")
            .and_then(Value::as_str),
        Some("-9223372036854775809")
    );
    assert!(
        loaded
            .pointer("/value/usage/fraction")
            .is_some_and(Value::is_number)
    );
    assert!(
        loaded
            .pointer("/value/usage/scientific")
            .is_some_and(Value::is_number)
    );
    assert_eq!(
        loaded.pointer("/value/opaque").and_then(Value::as_str),
        Some("18446744073709551616")
    );
    Ok(())
}

#[test]
fn execution_mini_does_not_become_a_confirmed_message_status() -> anyhow::Result<()> {
    let mut info = info();
    info.execution_coordinates = StoreHistoryField::Loaded {
        value: StoreHistoryExecutionCoordinates {
            execution_id: "execution".into(),
            request_id: None,
            sequence: u64::MAX.to_string(),
            phase: echo_agent::agent::AgentPhase::Thinking,
            status: echo_agent::agent::ExecutionStatusKind::Candidate,
        },
        reference: body(Some(200)),
    };
    let value = message_info(&snapshot()?, "1", &info)?;
    assert_eq!(
        value
            .pointer("/execution_coordinates/value/sequence")
            .and_then(Value::as_str),
        Some("18446744073709551615")
    );
    assert!(
        value
            .pointer("/execution_coordinates/value/request_id")
            .is_some_and(Value::is_null)
    );
    assert_eq!(
        value
            .pointer("/execution_status/state")
            .and_then(Value::as_str),
        Some("absent")
    );
    assert!(value.get("final_answer_confirmed").is_none());
    Ok(())
}

#[test]
fn virtual_whole_json_is_not_wrapped_as_physical_body() -> anyhow::Result<()> {
    for field in [
        "content",
        "attachments_json",
        "part_delta",
        "execution_status",
    ] {
        assert!(content_reference(&snapshot()?, field, &body(None)).is_err());
    }
    for field in [
        "raw",
        "approved",
        "whole_native",
        "part_source:raw:0:opaque",
    ] {
        assert!(content_reference(&snapshot()?, field, &body(Some(1))).is_err());
    }
    for field in [
        "execution_coordinates",
        "provider_response_coordinates",
        "part_source_coordinates",
        "tool_source_coordinates",
        "part_reasoning",
        "provider_source",
    ] {
        assert_eq!(content_format(field)?, "json");
    }
    assert_eq!(content_format("part_delta")?, "utf8");
    Ok(())
}

#[test]
fn header_position_progress_rejects_duplicates_false_completion_and_no_progress()
-> anyhow::Result<()> {
    validate_progress(
        &["9007199254740993".into(), "9007199254740994".into()],
        true,
        Some("new"),
        Some("old"),
    )?;
    assert!(validate_progress(&["1".into(), "1".into()], false, None, None).is_err());
    assert!(validate_progress(&[], true, Some("next"), None).is_err());
    assert!(validate_progress(&["1".into()], true, Some("same"), Some("same")).is_err());
    assert!(validate_progress(&["1".into()], false, Some("next"), None).is_err());
    for value in ["01", "+1", "-1", "18446744073709551616"] {
        assert!(decimal(value).is_err());
    }
    Ok(())
}
