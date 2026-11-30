use super::*;
use echo_agent::memory::{
    StoreHistoryContentRef, StoreHistoryField, StoreHistoryMetadataLookup, StoreHistoryMetadataRoot,
};

fn snapshot() -> anyhow::Result<String> {
    Ok(encode_token(&ScopedSnapshot {
        workspace_id: "workspace".into(),
        workspace_generation: "generation".into(),
        conversation_id: "conversation".into(),
        store_snapshot: "original-store-snapshot".into(),
    })?)
}
fn scalar(kind: Kind, value: Value) -> Node {
    Node {
        reference: "opaque-metadata-node".into(),
        path: "/unknown/field".into(),
        position: "9007199254740993".into(),
        name: Some("field".into()),
        kind,
        child_count: None,
        value: Some(StoreHistoryField::Loaded {
            value,
            reference: StoreHistoryContentRef {
                reference: "opaque-physical-metadata".into(),
                bytes: Some(9007199254740993),
                sha256: Some("sha".into()),
            },
        }),
        logical_pointer: None,
    }
}

#[test]
fn metadata_view_is_distinct_from_body_native_and_tool_views() -> anyhow::Result<()> {
    let snapshot = snapshot()?;
    let root = root_reference(
        &snapshot,
        "9007199254740993",
        "version",
        &StoreHistoryMetadataRoot {
            reference: "opaque-root".into(),
            child_count: "0".into(),
        },
    )?;
    let reference = root
        .pointer("/reference/view_ref")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("root missing"))?;
    assert_eq!(
        root.pointer("/reference/kind").and_then(Value::as_str),
        Some("metadata_view")
    );
    let owner = owner(reference, &snapshot)?;
    assert!(owner.path.is_empty());
    assert_eq!(owner.history_message_id, "9007199254740993");
    assert!(super::super::decode_token::<super::super::ScopedContentRef>(reference).is_err());
    assert!(owner.reference == "opaque-root");
    assert!(super::owner(reference, "other-snapshot").is_err());
    for kind in ["body", "native_view", "tool_call_view"] {
        let wrong = encode_token(
            &serde_json::json!({"kind":kind,"snapshot_id":snapshot,"history_message_id":"1","version_id":"version","path":"","reference":"opaque"}),
        )?;
        assert!(super::owner(&wrong, &snapshot).is_err());
    }
    Ok(())
}

#[test]
fn missing_extension_path_is_not_an_absent_message_field() -> anyhow::Result<()> {
    let selectors = vec![MetadataSelector {
        history_message_id: "9007199254740993".into(),
        path: "/unknown".into(),
    }];
    let items = vec![StoreHistoryMetadataLookup {
        message_id: selectors
            .first()
            .ok_or_else(|| anyhow::anyhow!("selector"))?
            .history_message_id
            .clone(),
        version_id: "version".into(),
        envelope_id: "envelope".into(),
        path: "/unknown".into(),
        node: None,
    }];
    let values = lookup_items(&snapshot()?, &selectors, &items)?;
    let value = values.first().ok_or_else(|| anyhow::anyhow!("lookup"))?;
    assert!(value.get("node").is_some_and(Value::is_null));
    assert_eq!(
        value.get("missing_scope").and_then(Value::as_str),
        Some("metadata_extensions")
    );
    assert!(value.get("source_kind").is_none());
    assert!(value.get("state").is_none());
    assert_eq!(
        value.get("envelope_id").and_then(Value::as_str),
        Some("envelope")
    );
    Ok(())
}

#[test]
fn scalar_json_null_empty_containers_and_opaque_text_do_not_collapse() -> anyhow::Result<()> {
    let snapshot = snapshot()?;
    let null = node(&snapshot, "1", "version", &scalar(Kind::Json, Value::Null))?;
    assert_eq!(
        null.pointer("/value/state").and_then(Value::as_str),
        Some("loaded")
    );
    assert!(null.pointer("/value/value").is_some_and(Value::is_null));
    let opaque = r#"{"sequence":18446744073709551616}"#;
    let text = node(
        &snapshot,
        "1",
        "version",
        &scalar(Kind::Text, Value::String(opaque.into())),
    )?;
    assert_eq!(
        text.pointer("/value/value").and_then(Value::as_str),
        Some(opaque)
    );
    assert_eq!(
        text.pointer("/value/reference/field")
            .and_then(Value::as_str),
        Some("metadata_text")
    );
    for kind in [Kind::Object, Kind::Array] {
        let container = Node {
            reference: "node".into(),
            path: "/empty".into(),
            position: "0".into(),
            name: Some("empty".into()),
            kind,
            child_count: Some("0".into()),
            value: None,
            logical_pointer: None,
        };
        let value = node(&snapshot, "1", "version", &container)?;
        assert_eq!(value.get("child_count").and_then(Value::as_str), Some("0"));
        assert!(value.get("value").is_some_and(Value::is_null));
    }
    Ok(())
}

#[test]
fn metadata_scalar_preserves_exact_integers_and_deferred_physical_purpose() -> anyhow::Result<()> {
    let snapshot = snapshot()?;
    let value: Value = serde_json::from_str("18446744073709551616")?;
    let value = node(&snapshot, "1", "version", &scalar(Kind::Json, value))?;
    assert_eq!(
        value.pointer("/value/value").and_then(Value::as_str),
        Some("18446744073709551616")
    );
    assert_eq!(
        value.get("position").and_then(Value::as_str),
        Some("9007199254740993")
    );
    assert_eq!(
        value
            .pointer("/value/reference/bytes")
            .and_then(Value::as_str),
        Some("9007199254740993")
    );
    let mut deferred = scalar(Kind::Text, Value::String("original".into()));
    deferred.value = Some(StoreHistoryField::Deferred {
        reference: StoreHistoryContentRef {
            reference: "blob".into(),
            bytes: Some(400000),
            sha256: None,
        },
    });
    let value = node(&snapshot, "1", "version", &deferred)?;
    assert_eq!(
        value.pointer("/value/state").and_then(Value::as_str),
        Some("deferred")
    );
    assert_eq!(
        value
            .pointer("/value/reference/field")
            .and_then(Value::as_str),
        Some("metadata_text")
    );
    assert!(value.pointer("/value/value").is_none());
    Ok(())
}

#[test]
fn logical_pointers_are_not_auto_resolved_or_approved() -> anyhow::Result<()> {
    let snapshot = snapshot()?;
    for kind in [Kind::Native, Kind::Projection] {
        let logical = Node {
            reference: "node".into(),
            path: "/logical".into(),
            position: "0".into(),
            name: None,
            kind,
            child_count: None,
            value: None,
            logical_pointer: Some("/approved_assistant_blocks".into()),
        };
        let value = node(&snapshot, "1", "version", &logical)?;
        assert_eq!(
            value.get("logical_pointer").and_then(Value::as_str),
            Some("/approved_assistant_blocks")
        );
        assert!(value.get("value").is_some_and(Value::is_null));
        assert!(value.get("final_answer_confirmed").is_none());
        assert!(value.get("source_kind").is_none());
    }
    Ok(())
}

#[test]
fn lookup_batch_rejects_dropped_reordered_or_foreign_path_results() -> anyhow::Result<()> {
    let snapshot = snapshot()?;
    let selectors = vec![
        MetadataSelector {
            history_message_id: "1".into(),
            path: "/a~1b/~0x".into(),
        },
        MetadataSelector {
            history_message_id: "1".into(),
            path: "/other".into(),
        },
    ];
    let good = selectors
        .iter()
        .map(|selector| StoreHistoryMetadataLookup {
            message_id: selector.history_message_id.clone(),
            version_id: "version".into(),
            envelope_id: "envelope".into(),
            path: selector.path.clone(),
            node: None,
        })
        .collect::<Vec<_>>();
    assert_eq!(lookup_items(&snapshot, &selectors, &good)?.len(), 2);
    assert!(lookup_items(&snapshot, &selectors, &[]).is_err());
    let mut reversed = good.clone();
    reversed.reverse();
    assert!(lookup_items(&snapshot, &selectors, &reversed).is_err());
    let mut wrong = good;
    if let Some(item) = wrong.first_mut() {
        item.message_id = "2".into();
    }
    assert!(lookup_items(&snapshot, &selectors, &wrong).is_err());
    Ok(())
}
