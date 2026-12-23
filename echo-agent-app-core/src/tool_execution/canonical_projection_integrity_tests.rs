use super::*;
use serde_json::{Value, json};

fn mutate_backup_head(
    path: &Path,
    detail: &str,
    mutate: impl FnOnce(&mut Value),
) -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = echo_agent::sqlite::rusqlite::Connection::open(path)?;
    connection.execute_batch("PRAGMA foreign_keys=ON")?;
    let transaction = connection.transaction()?;
    let content: String = transaction.query_row(
        "SELECT payload_content_id FROM echo_product_tool_execution WHERE detail_ref=?1",
        [detail],
        |row| row.get(0),
    )?;
    let mut value: Value = serde_json::from_slice(&read_json_content(&transaction, &content)?)?;
    mutate(&mut value);
    let changed = put_json(&transaction, CODEC_JSON, &value)?;
    assert_ne!(
        content, changed,
        "a corruption control must actually change its original body"
    );
    let status = value
        .pointer("/summary/status")
        .and_then(Value::as_str)
        .ok_or("original typed status missing")?;
    transaction.execute(
        "UPDATE echo_product_tool_execution SET payload_content_id=?1,status=?2 WHERE detail_ref=?3",
        params![changed,status,detail],
    )?;
    assert!(
        transaction.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get::<_, i64>(0)
        })? == 0
    );
    transaction.commit()?;
    connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    Ok(())
}

fn reject_without_rewriting(
    path: &Path,
    database_id: &str,
    detail: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = fs::read(path)?;
    let connection = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
        path,
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let error = restore_tool_detail_manifest(&connection, database_id, "workspace-a", detail)
        .err()
        .ok_or("corrupt canonical projection was accepted")?;
    assert!(!error.to_string().is_empty());
    let normal = read_header(&connection, detail).and_then(|header| {
        let header =
            header.ok_or_else(|| ReactError::Other("original header is missing".into()))?;
        load_canonical_detail(&connection, &header)
    });
    assert!(
        normal.is_err(),
        "the original full reader and restore path must use the same canonical validator"
    );
    assert_eq!(connection.total_changes(), 0);
    drop(connection);
    assert_eq!(
        fs::read(path)?,
        bytes,
        "rejecting a backup must preserve its exact database bytes"
    );
    Ok(())
}

#[test]
fn valid_sha_inline_display_and_foreign_head_corruptions_are_rejected_readonly()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = SqliteDatabase::open_workspace_core(
        temp.path().join("source.sqlite"),
        "canonical-projection",
        "workspace-a",
    )?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = ToolExecutionOwner::Chat {
        message_id: "source-message".into(),
    };
    let invocation = ToolInvocation {
        requested_name: "read_file".into(),
        requested_args: json!({"path":"alpha"}),
        name: "read_file".into(),
        args: json!({"path":"source.md"}),
        rewrites: vec![echo_agent::agent::ToolInvocationRewrite::Approval],
    };
    let started = repository.project_start(
        "workspace-a",
        owner.clone(),
        Some("source-conversation"),
        Some("source-run"),
        "source-call",
        &invocation,
    )?;
    let mut result = ToolResult::success_json(json!({"proof":"alpha"}));
    result.output = "canonical original output".into();
    result.metadata.insert("proof".into(), "alpha".into());
    repository.project_finish("workspace-a", &owner, "source-call", &result)?;
    let second = repository.project_start(
        "workspace-a",
        owner.clone(),
        Some("source-conversation"),
        Some("source-run"),
        "other-call",
        &invocation,
    )?;
    repository.project_finish(
        "workspace-a",
        &owner,
        "other-call",
        &ToolResult::success("other original result"),
    )?;
    let original = repository.detail_manifest("workspace-a", &started.summary.detail_ref)?;
    assert_eq!(original.invocation, invocation);
    assert_eq!(
        serde_json::to_value(original.result)?,
        serde_json::to_value(Some(result.clone()))?
    );
    for case in 0..12 {
        let path = temp.path().join(format!("corrupt-{case}.sqlite"));
        database.backup_to(&path)?;
        mutate_backup_head(&path, &started.summary.detail_ref, |head| match case {
            0 => head["invocation"]["requested_args"]["path"] = json!("bravo"),
            1 => head["invocation"] = Value::Null,
            2 => head["invocation"]["undeclared_shape"] = json!(true),
            3 => head["result"]["display"]["metadata"]["proof"] = json!("bravo"),
            4 => head["result"]["display"]["data_json"] = json!("{\"proof\":\"bravo\"}"),
            5 => head["result"]["display"]["success"] = json!(false),
            6 => {
                head["result"]["display"]["metadata"] = Value::Null;
                head["result"]["display"]["metadata_deferred"] = json!(true);
            }
            7 => head["result"]["display"]["envelope_ref"]["part"] = json!("result_data"),
            8 => head["result"]["display"]["data_ref"]["byte_length"] = json!(1),
            9 => head["result"]["display"]["undeclared_shape"] = json!(true),
            10 => head["summary"]["status"] = json!("failed"),
            _ => {
                head["result"]["output_bytes"] = json!(0);
                head["result"]["display"]["output_present"] = json!(false);
            }
        })?;
        reject_without_rewriting(&path, database.database_id(), &started.summary.detail_ref)?;
    }
    let path = temp.path().join("foreign-head.sqlite");
    database.backup_to(&path)?;
    {
        let connection = echo_agent::sqlite::rusqlite::Connection::open(&path)?;
        connection.execute_batch("PRAGMA foreign_keys=ON")?;
        let other: String = connection.query_row(
            "SELECT payload_content_id FROM echo_product_tool_execution WHERE detail_ref=?1",
            [&second.summary.detail_ref],
            |row| row.get(0),
        )?;
        connection.execute(
            "UPDATE echo_product_tool_execution SET payload_content_id=?1 WHERE detail_ref=?2",
            params![other, started.summary.detail_ref],
        )?;
        assert_eq!(
            connection.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get::<_, i64>(0)
            })?,
            0
        );
        connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    }
    reject_without_rewriting(&path, database.database_id(), &started.summary.detail_ref)?;
    // Corrupt candidates never rewrite or replace the original source.
    assert_eq!(
        repository
            .detail_manifest("workspace-a", &started.summary.detail_ref)?
            .invocation,
        invocation
    );
    assert_eq!(
        serde_json::to_value(
            repository
                .detail_manifest("workspace-a", &started.summary.detail_ref)?
                .result
        )?,
        serde_json::to_value(Some(result))?
    );
    Ok(())
}

#[test]
fn canonical_descriptor_retains_deferred_rich_fields_explicit_empty_and_unknown()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = SqliteDatabase::open_workspace_core(
        temp.path().join("source.sqlite"),
        "deferred-projection",
        "workspace-a",
    )?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = ToolExecutionOwner::Subagent {
        subagent_run_id: "child-execution".into(),
    };
    let invocation = ToolInvocation {
        requested_name: "custom".into(),
        requested_args: json!({"opaque":"alpha🙂".repeat(3000)}),
        name: "custom".into(),
        args: json!({"opaque":"exact🙂".repeat(3000)}),
        rewrites: Vec::new(),
    };
    let start = repository.project_start(
        "workspace-a",
        owner.clone(),
        Some("child-session"),
        Some("source-run"),
        "rich-call",
        &invocation,
    )?;
    let mut result =
        ToolResult::success_json(json!({"n":u64::MAX,"opaque":"原字节🙂".repeat(2000)}));
    result.kind = echo_agent::tools::ToolResultKind::Table {
        columns: vec!["source".into()],
        rows: vec![vec!["完整表格🙂".repeat(1000)]],
    };
    result.output = "完整正文🙂".repeat(20_000);
    result.error = Some(String::new());
    result.mime_type = Some("原类型".repeat(800));
    result
        .metadata
        .insert("opaque".into(), "原元数据🙂".repeat(1000));
    result = result.with_failure(
        echo_agent::tools::ToolFailure::new(ToolFailureCategory::Permanent)
            .with_postcondition("原失败后置条件🙂".repeat(1000)),
    );
    repository.project_finish("workspace-a", &owner, "rich-call", &result)?;
    let display = repository.display_manifest("workspace-a", &start.summary.detail_ref)?;
    assert!(display.invocation.is_none() && display.canonical_invocation_json.is_none());
    let rich = display.result.ok_or("rich result descriptor missing")?;
    assert!(
        rich.kind_deferred
            && rich.metadata_deferred
            && rich.failure_deferred
            && rich.mime_type_deferred
            && rich.data_deferred
    );
    assert!(
        rich.data_json.is_none()
            && rich.kind.is_none()
            && rich.metadata.is_none()
            && rich.failure.is_none()
            && rich.mime_type.is_none()
    );
    assert!(
        rich.error_present
            && rich.output_present
            && rich.data_present
            && rich.canonical_result_deferred
    );
    let read = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
        database.path(),
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let detail = restore_tool_detail_manifest(
        &read,
        database.database_id(),
        "workspace-a",
        &start.summary.detail_ref,
    )?;
    assert_eq!(detail.invocation, invocation);
    assert_eq!(
        serde_json::to_value(detail.result)?,
        serde_json::to_value(Some(result))?
    );
    assert_eq!(read.total_changes(), 0);
    drop(read);
    // The normal display consumer remains bounded: unread large output is
    // still deferred rather than forcing full hydration just to return metadata.
    database.transaction_blocking(None,|connection| {
        connection.execute("DELETE FROM echo_exec_output_chunk WHERE execution_id=?1 AND stream_id='output' AND position=?2",params![start.summary.detail_ref,encode_sequence(0).to_vec()]).map_err(sqlite_failure)?;Ok(())
    })?;
    assert!(
        repository
            .display_manifest("workspace-a", &start.summary.detail_ref)?
            .result
            .is_some_and(|value| value.canonical_result_deferred)
    );
    let read = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
        database.path(),
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    assert!(
        restore_tool_detail_manifest(
            &read,
            database.database_id(),
            "workspace-a",
            &start.summary.detail_ref
        )
        .is_err()
    );
    drop(read);
    let small = repository.project_start(
        "workspace-a",
        owner.clone(),
        Some("child-session"),
        Some("source-run"),
        "empty-call",
        &ToolInvocation {
            requested_name: "custom".into(),
            requested_args: json!({}),
            name: "custom".into(),
            args: json!({}),
            rewrites: Vec::new(),
        },
    )?;
    let mut empty = ToolResult::success("");
    empty.error = Some(String::new());
    empty.mime_type = Some(String::new());
    repository.project_finish("workspace-a", &owner, "empty-call", &empty)?;
    assert_eq!(
        serde_json::to_value(
            repository
                .detail_manifest("workspace-a", &small.summary.detail_ref)?
                .result
        )?,
        serde_json::to_value(Some(empty))?
    );
    let null_call = repository.project_start(
        "workspace-a",
        owner.clone(),
        Some("child-session"),
        Some("source-run"),
        "null-data-call",
        &ToolInvocation {
            requested_name: "custom".into(),
            requested_args: json!({}),
            name: "custom".into(),
            args: json!({}),
            rewrites: Vec::new(),
        },
    )?;
    let null = ToolResult::success_json(Value::Null);
    repository.project_finish("workspace-a", &owner, "null-data-call", &null)?;
    let display = repository
        .display_manifest("workspace-a", &null_call.summary.detail_ref)?
        .result
        .ok_or("explicit JSON null descriptor missing")?;
    assert!(display.data_present && !display.data_deferred);
    assert_eq!(display.data_json.as_deref(), Some("null"));
    assert_eq!(
        serde_json::to_value(
            repository
                .detail_manifest("workspace-a", &null_call.summary.detail_ref)?
                .result
        )?,
        serde_json::to_value(Some(null))?
    );
    let orphan = repository.project_start(
        "workspace-a",
        owner.clone(),
        Some("child-session"),
        Some("source-run"),
        "unknown-call",
        &ToolInvocation {
            requested_name: "custom".into(),
            requested_args: json!({}),
            name: "custom".into(),
            args: json!({}),
            rewrites: Vec::new(),
        },
    )?;
    repository.terminate_orphan(
        "workspace-a",
        &owner,
        "unknown-call",
        ToolExecutionStatus::Unknown,
    )?;
    let read = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
        database.path(),
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let unknown = restore_tool_detail_manifest(
        &read,
        database.database_id(),
        "workspace-a",
        &orphan.summary.detail_ref,
    )?;
    assert_eq!(unknown.status, ToolExecutionStatus::Unknown);
    assert!(unknown.result.is_none());
    Ok(())
}
