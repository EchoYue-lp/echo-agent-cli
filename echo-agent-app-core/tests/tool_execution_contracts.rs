//! 生产工具仓库与框架回执、原文分页、通知投影的联合合同。
#[path = "support/sqlite_fixture.rs"]
mod sqlite_fixture;

use echo_agent::{
    agent::{ToolInvocation, ToolInvocationRewrite},
    sqlite::{CODEC_JSON, put_json, rusqlite::params},
    tools::{
        ToolFailure, ToolFailureCategory, ToolResult, ToolResultKind,
        tool_execution::INLINE_RESULT_CHUNK_BYTES,
    },
};
use echo_agent_app_core::api::tool_execution::{
    DEFAULT_DETAIL_PAGE_BYTES, ToolExecutionDetailChannel, ToolExecutionDetailChunk,
    ToolExecutionError, ToolExecutionMetadataPart, ToolExecutionOwner, ToolExecutionRepository,
    ToolExecutionStatus,
};
use sha2::Digest;
use sqlite_fixture::{count_rows, sqlite_failure, workspace_database};
use std::{fs, sync::Arc};

fn chat_owner() -> ToolExecutionOwner {
    ToolExecutionOwner::Chat {
        message_id: "message-1".to_string(),
    }
}

fn invocation(name: &str, args: serde_json::Value) -> ToolInvocation {
    ToolInvocation {
        requested_name: name.to_string(),
        requested_args: args.clone(),
        name: name.to_string(),
        args,
        rewrites: Vec::new(),
    }
}

#[test]
fn detail_binding_rejects_other_database_conversation_and_cross_scope_cursors()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let db_a = workspace_database(&temp.path().join("a.sqlite"))?;
    let db_b = workspace_database(&temp.path().join("b.sqlite"))?;
    let a = ToolExecutionRepository::from_database(db_a.clone())?;
    let b = ToolExecutionRepository::from_database(db_b.clone())?;
    let owner = chat_owner();
    let invocation = invocation("shell", serde_json::json!({"command":"same"}));
    let started = a.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation"),
        None,
        "same-call",
        &invocation,
    )?;
    let other = b.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation"),
        None,
        "same-call",
        &invocation,
    )?;
    a.project_finish(
        "workspace-1",
        &owner,
        "same-call",
        &ToolResult::success("原数据库🙂完整正文"),
    )?;
    b.project_finish(
        "workspace-1",
        &owner,
        "same-call",
        &ToolResult::success("另一数据库的正文"),
    )?;
    a.validate_detail_binding(
        "workspace-1",
        "conversation",
        db_a.database_id(),
        &started.summary.detail_ref,
    )?;
    assert!(
        a.validate_detail_binding(
            "workspace-1",
            "conversation",
            db_b.database_id(),
            &started.summary.detail_ref
        )
        .is_err()
    );
    assert!(
        a.validate_detail_binding(
            "workspace-1",
            "other-conversation",
            db_a.database_id(),
            &started.summary.detail_ref
        )
        .is_err()
    );
    assert!(
        b.validate_detail_binding(
            "workspace-1",
            "conversation",
            db_a.database_id(),
            &started.summary.detail_ref
        )
        .is_err()
    );
    let first = a.read_output("workspace-1", &started.summary.detail_ref, None, 4)?;
    let cursor = first
        .next_cursor
        .ok_or("small first page lost original cursor")?;
    assert!(matches!(
        b.read_output("workspace-1", &other.summary.detail_ref, Some(&cursor), 4),
        Err(ToolExecutionError::InvalidCursor(_))
    ));
    assert_ne!(started.summary.database_id, other.summary.database_id);
    Ok(())
}

#[test]
fn start_commits_complete_parent_and_canonical_invocation_under_immediate_foreign_keys()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    let call = invocation(
        "shell",
        serde_json::json!({"command":"中文🙂".repeat(20_000)}),
    );
    database.read_blocking(None, |connection| {
        let enabled: i64 = connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .map_err(sqlite_failure)?;
        assert_eq!(enabled, 1);
        Ok(())
    })?;
    let started = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "parent-before-invocation",
        &call,
    )?;
    assert!(started.changed);
    assert_eq!(started.summary.status, ToolExecutionStatus::Running);
    let second = ToolExecutionRepository::from_database(database.clone())?;
    let replay = second.project_start(
        "workspace-1",
        owner,
        Some("conversation-1"),
        Some("run-1"),
        "parent-before-invocation",
        &call,
    )?;
    assert!(!replay.changed);
    assert_eq!(replay.summary.detail_ref, started.summary.detail_ref);
    let display = second.display_manifest("workspace-1", &started.summary.detail_ref)?;
    assert!(display.invocation.is_none());
    assert!(display.canonical_invocation_json.is_none());
    assert_eq!(
        second
            .detail_manifest("workspace-1", &started.summary.detail_ref)?
            .invocation,
        call
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        1
    );
    assert!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id='invocation'"
        )? > 1
    );
    database.read_blocking(None, |connection| {
        let violations: i64 = connection
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .map_err(sqlite_failure)?;
        assert_eq!(violations, 0);
        Ok(())
    })?;
    Ok(())
}

#[test]
fn invocation_chunk_failure_rolls_back_new_head_and_all_parts_before_retry_and_replay()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    let call = invocation(
        "shell",
        serde_json::json!({"command":"large invocation".repeat(10_000)}),
    );
    let before = count_rows(&database, "SELECT COUNT(*) FROM echo_agent_content_blob")?;
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute_batch(
                "CREATE TRIGGER reject_second_invocation_chunk
             BEFORE INSERT ON echo_exec_output_chunk
             WHEN NEW.stream_id='invocation' AND NEW.position=x'0000000000000001'
             BEGIN SELECT RAISE(ABORT,'injected second canonical invocation chunk'); END;",
            )
            .map_err(sqlite_failure)
    })?;
    let failure = repository.project_start(
        "workspace-1",
        owner.clone(),
        None,
        None,
        "atomic-start",
        &call,
    );
    assert!(
        matches!(&failure,Err(ToolExecutionError::Sqlite(message)) if message.contains("injected second canonical invocation chunk")),
        "start never reached its second canonical chunk: {failure:?}"
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        0
    );
    assert_eq!(
        count_rows(&database, "SELECT COUNT(*) FROM echo_exec_output_chunk")?,
        0
    );
    assert_eq!(
        count_rows(&database, "SELECT COUNT(*) FROM echo_agent_content_blob")?,
        before
    );
    assert!(
        repository
            .checked_summary_for("workspace-1", &owner, "atomic-start")?
            .is_none()
    );
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute_batch("DROP TRIGGER reject_second_invocation_chunk")
            .map_err(sqlite_failure)?;
        Ok(())
    })?;
    for table in [
        "echo_exec_execution",
        "echo_exec_lease",
        "echo_exec_tool_call",
    ] {
        assert_eq!(
            count_rows(&database, &format!("SELECT COUNT(*) FROM {table}"))?,
            0
        );
    }
    let first = repository.project_start(
        "workspace-1",
        owner.clone(),
        None,
        None,
        "atomic-start",
        &call,
    )?;
    let second = ToolExecutionRepository::from_database(database.clone())?;
    let replay = second.project_start("workspace-1", owner, None, None, "atomic-start", &call)?;
    assert!(first.changed);
    assert!(!replay.changed);
    assert_eq!(first.summary.detail_ref, replay.summary.detail_ref);
    assert_eq!(
        second
            .detail_manifest("workspace-1", &first.summary.detail_ref)?
            .invocation,
        call
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        1
    );
    Ok(())
}

#[test]
fn display_manifest_defers_large_arguments_and_envelope_without_faking_an_empty_result()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    let args = invocation(
        "custom",
        serde_json::json!({"argument":"中文🙂".repeat(100_000)}),
    );
    let started = repository.project_start(
        "workspace-1",
        owner.clone(),
        None,
        None,
        "deferred-display",
        &args,
    )?;
    let mut result = ToolResult::success("canonical output");
    result.kind = ToolResultKind::Table {
        columns: vec!["exact-column".into()],
        rows: vec![vec!["完整表格🙂".repeat(100_000)]],
    };
    assert!(serde_json::to_vec(&result.kind)?.len() > 2048);
    result
        .metadata
        .insert("large-exact-opaque".into(), "原值🙂".repeat(100_000));
    repository.project_finish("workspace-1", &owner, "deferred-display", &result)?;
    let display = repository.display_manifest("workspace-1", &started.summary.detail_ref)?;
    assert!(display.invocation.is_none());
    assert!(
        display
            .invocation_ref
            .as_ref()
            .is_some_and(|part| part.byte_length > 4096)
    );
    let shown = display
        .result
        .as_ref()
        .ok_or("terminal display envelope missing")?;
    assert!(shown.canonical_result_deferred && shown.output_present);
    assert!(shown.metadata.is_none() && shown.metadata_deferred);
    assert!(shown.kind.is_none() && shown.kind_deferred);
    assert_eq!(shown.kind_tag, "table");
    assert!(
        serde_json::to_vec(&display)?.len() < 16 * 1024,
        "display manifest inlined canonical large fields"
    );
    for part in [
        ToolExecutionMetadataPart::Invocation,
        ToolExecutionMetadataPart::ResultEnvelope,
    ] {
        let mut cursor = None;
        let mut json = String::new();
        loop {
            let page = repository.read_metadata(
                "workspace-1",
                &started.summary.detail_ref,
                part,
                cursor.as_deref(),
                4096,
            )?;
            assert!(
                page.chunks
                    .iter()
                    .map(|chunk| chunk.text.len())
                    .sum::<usize>()
                    <= 4096
            );
            for chunk in page.chunks {
                json.push_str(&chunk.text);
            }
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            cursor = Some(page.next_cursor.ok_or("metadata remainder lost cursor")?);
        }
        let decoded: serde_json::Value = serde_json::from_str(&json)?;
        match part {
            ToolExecutionMetadataPart::Invocation => {
                assert_eq!(decoded, serde_json::to_value(&args)?)
            }
            ToolExecutionMetadataPart::ResultData => {
                return Err("this test did not request a data part".into());
            }
            ToolExecutionMetadataPart::ResultEnvelope => {
                assert_eq!(
                    decoded.get("kind"),
                    Some(&serde_json::to_value(&result.kind)?)
                );
                assert_eq!(
                    decoded.get("metadata"),
                    Some(&serde_json::to_value(&result.metadata)?)
                );
                assert!(
                    decoded.get("output").is_none()
                        && decoded.get("error").is_none()
                        && decoded.get("data").is_none()
                );
            }
        }
    }
    let canonical = repository.detail_manifest("workspace-1", &started.summary.detail_ref)?;
    assert_eq!(canonical.invocation, args);
    assert_eq!(
        serde_json::to_value(&canonical.result)?,
        serde_json::to_value(Some(result))?
    );
    Ok(())
}

#[test]
fn failed_terminal_head_update_rolls_back_every_canonical_part_then_retries_once()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    let started = repository.project_start(
        "workspace-1",
        owner.clone(),
        None,
        None,
        "atomic-result",
        &invocation("shell", serde_json::json!({"command":"write"})),
    )?;
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute_batch(
                "CREATE TRIGGER abort_tool_finish
             BEFORE UPDATE OF status ON echo_product_tool_execution
             WHEN NEW.status='succeeded'
             BEGIN SELECT RAISE(ABORT,'injected terminal failure'); END;",
            )
            .map_err(sqlite_failure)
    })?;
    let result = ToolResult::success("完整🙂".repeat(100_000));
    assert!(
        repository
            .project_finish("workspace-1", &owner, "atomic-result", &result)
            .is_err()
    );
    assert!(
        repository
            .display_manifest("workspace-1", &started.summary.detail_ref)?
            .result
            .is_none()
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id IN ('output','error','data','envelope')"
        )?,
        0
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_exec_tool_call WHERE result_ref IS NULL AND ended_at IS NULL"
        )?,
        1
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_exec_lease WHERE state='active'"
        )?,
        1
    );
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute_batch("DROP TRIGGER abort_tool_finish")
            .map_err(sqlite_failure)?;
        Ok(())
    })?;
    assert!(
        repository
            .project_finish("workspace-1", &owner, "atomic-result", &result)?
            .changed
    );
    let count = count_rows(&database, "SELECT COUNT(*) FROM echo_exec_output_chunk")?;
    assert!(
        !repository
            .project_finish("workspace-1", &owner, "atomic-result", &result)?
            .changed
    );
    assert_eq!(
        count_rows(&database, "SELECT COUNT(*) FROM echo_exec_output_chunk")?,
        count
    );
    Ok(())
}

#[test]
fn missing_terminal_body_rows_are_errors_instead_of_complete_empty_pages()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    let started = repository.project_start(
        "workspace-1",
        owner.clone(),
        None,
        None,
        "missing-body",
        &invocation("shell", serde_json::json!({"command":"output"})),
    )?;
    repository.project_finish(
        "workspace-1",
        &owner,
        "missing-body",
        &ToolResult::success("中文🙂canonical body"),
    )?;
    database.transaction_blocking(None, |transaction| {
        transaction
            .execute(
                "DELETE FROM echo_exec_output_chunk WHERE execution_id=?1",
                [&started.summary.detail_ref],
            )
            .map_err(sqlite_failure)?;
        Ok(())
    })?;
    assert!(
        repository
            .read_output("workspace-1", &started.summary.detail_ref, None, 4)
            .is_err()
    );
    assert!(
        repository
            .detail_manifest("workspace-1", &started.summary.detail_ref)
            .is_err()
    );
    Ok(())
}

#[test]
fn two_repository_handles_admit_one_identity_and_never_recover_a_live_writer()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let a = Arc::new(ToolExecutionRepository::from_database(database.clone())?);
    let owner = chat_owner();
    let call = invocation("shell", serde_json::json!({"command":"echo once"}));
    let first = a.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "same-call",
        &call,
    )?;
    let b = Arc::new(ToolExecutionRepository::from_database(database.clone())?);
    assert_eq!(
        b.detail_manifest("workspace-1", &first.summary.detail_ref)?
            .status,
        ToolExecutionStatus::Running
    );
    let second = b.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "same-call",
        &call,
    )?;
    assert!(!second.changed);
    assert_eq!(second.summary.detail_ref, first.summary.detail_ref);
    assert!(matches!(
        b.project_start(
            "workspace-1",
            owner.clone(),
            Some("conversation-1"),
            Some("run-1"),
            "same-call",
            &invocation("shell", serde_json::json!({"command":"different"}))
        ),
        Err(ToolExecutionError::ProjectionConflict(_))
    ));
    let start = Arc::new(std::sync::Barrier::new(3));
    let mut joins = Vec::new();
    for repository in [a, b] {
        let start = start.clone();
        let owner = owner.clone();
        let call = call.clone();
        joins.push(std::thread::spawn(move || {
            start.wait();
            repository.project_start(
                "workspace-1",
                owner,
                Some("conversation-1"),
                Some("run-1"),
                "concurrent-call",
                &call,
            )
        }));
    }
    start.wait();
    let mut joins = joins.into_iter();
    let left = joins
        .next()
        .ok_or("missing left admission thread")?
        .join()
        .map_err(|_| "left admission thread panicked")??;
    let right = joins
        .next()
        .ok_or("missing right admission thread")?
        .join()
        .map_err(|_| "right admission thread panicked")??;
    assert_eq!(left.summary.detail_ref, right.summary.detail_ref);
    assert_ne!(left.changed, right.changed);
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        2
    );
    Ok(())
}

#[test]
fn ten_megabyte_result_has_one_body_and_bounded_pages_with_unrelated_settled_history()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    let start = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        None,
        "large-inline",
        &invocation("shell", serde_json::json!({"command":"generate body"})),
    )?;
    let body = "中文🙂abcdefghij".repeat(10 * 1024 * 1024 / 20 + 1);
    assert!(body.len() >= 10 * 1024 * 1024);
    let result = ToolResult::success(body.clone());
    repository.project_finish("workspace-1", &owner, "large-inline", &result)?;
    database.transaction_blocking(None, |transaction| {
        // 原始执行、租约与分块由真实框架写入。用这个终态模板扩充干扰行，
        // 只损坏产品头，选中坏头仍须失败，分页不能扫描无关的 10 万行。
        let seed = "settled-0";
        let call = invocation("read_file", serde_json::json!({"path":"unrelated"}));
        echo_agent::sqlite::tool_execution::admit_in(transaction, "workspace-1",seed,None,"prior",&call)?;
        echo_agent::sqlite::tool_execution::start_in(transaction, seed)?;
        echo_agent::sqlite::tool_execution::finish_in(transaction, seed, &ToolResult::success("ok"))?;
        transaction.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<99999)
             INSERT INTO echo_exec_execution
             SELECT 'settled-'||i,scope_id,parent_execution_id,producer_epoch,kind,status,terminal_reason,revision,started_at,ended_at,payload_ref
             FROM n CROSS JOIN echo_exec_execution WHERE execution_id='settled-0';
             INSERT INTO echo_exec_lease
             SELECT 'lease-'||e.execution_id,e.execution_id,l.owner_kind,l.owner_epoch,l.state,l.cancel_requested,l.created_at,l.released_at
             FROM echo_exec_execution e JOIN echo_exec_lease l ON l.execution_id='settled-0'
             WHERE e.execution_id GLOB 'settled-*' AND e.execution_id<>'settled-0';
             INSERT INTO echo_exec_tool_call
             SELECT e.execution_id,c.invocation_id,c.tool_name,c.arguments_ref,c.result_ref,c.effect_state,c.status,c.started_at,c.ended_at
             FROM echo_exec_execution e JOIN echo_exec_tool_call c ON c.execution_id='settled-0'
             WHERE e.execution_id GLOB 'settled-*' AND e.execution_id<>'settled-0';
             INSERT INTO echo_exec_output_chunk
             SELECT e.execution_id,c.stream_id,c.position,c.byte_offset,c.content_ref,c.byte_length,c.is_terminal
             FROM echo_exec_execution e JOIN echo_exec_output_chunk c ON c.execution_id='settled-0'
             WHERE e.execution_id GLOB 'settled-*' AND e.execution_id<>'settled-0';"
        ).map_err(sqlite_failure)?;
        let bad = put_json(transaction, CODEC_JSON, &serde_json::json!({"not":"a tool header"}))?;
        let mut insert = transaction.prepare(
            "INSERT INTO echo_product_tool_execution(
                detail_ref,invocation_key,conversation_id,run_id,status,payload_content_id,updated_at
             ) VALUES(?1,?2,'unrelated',NULL,'succeeded',?3,'old')"
        ).map_err(sqlite_failure)?;
        for index in 0..100_000 {
            insert.execute(params![format!("settled-{index}"),format!("unrelated:{index}"),bad])
                .map_err(sqlite_failure)?;
        }
        Ok(())
    })?;
    drop(repository);
    let reopened = ToolExecutionRepository::from_database(database.clone())?;
    let (head_size, canonical_bytes, stream_rows): (i64, i64, i64) =
        database.read_blocking(None, |connection| {
            connection
                .query_row(
                    "SELECT
                (SELECT length(c.payload) FROM echo_product_tool_execution t
                 JOIN echo_agent_content_blob c ON c.content_id=t.payload_content_id
                 WHERE t.detail_ref=?1),
                (SELECT COALESCE(SUM(byte_length),0) FROM echo_exec_output_chunk
                 WHERE execution_id=?1 AND stream_id='output'),
                (SELECT COUNT(*) FROM echo_exec_output_chunk
                 WHERE execution_id=?1 AND stream_id='stream')",
                    [&start.summary.detail_ref],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(sqlite_failure)
        })?;
    assert!(
        head_size < 16 * 1024,
        "tool head still contains complete body"
    );
    assert_eq!(canonical_bytes, i64::try_from(body.len())?);
    assert_eq!(
        stream_rows, 0,
        "terminal body was duplicated as a live stream"
    );
    let mut actual = String::new();
    let mut cursor = None;
    loop {
        let page = reopened.read_output(
            "workspace-1",
            &start.summary.detail_ref,
            cursor.as_deref(),
            DEFAULT_DETAIL_PAGE_BYTES,
        )?;
        assert!(
            page.chunks
                .iter()
                .map(|part| part.text.len())
                .sum::<usize>()
                <= DEFAULT_DETAIL_PAGE_BYTES
        );
        for part in page.chunks {
            actual.push_str(&part.text);
        }
        if page.complete {
            assert!(page.next_cursor.is_none());
            break;
        }
        let next = page.next_cursor.ok_or("large body lost continuation")?;
        assert_ne!(cursor.as_deref(), Some(next.as_str()));
        cursor = Some(next);
    }
    assert_eq!(actual, body);
    let detail = reopened.detail_manifest("workspace-1", &start.summary.detail_ref)?;
    assert_eq!(
        serde_json::to_value(&detail.result)?,
        serde_json::to_value(Some(result))?
    );
    assert!(
        reopened
            .detail_manifest("workspace-1", "settled-1")
            .is_err(),
        "selected corrupt authority was silently accepted"
    );
    Ok(())
}

#[test]
fn canonical_invocation_and_rich_result_survive_reopen() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let owner = chat_owner();
    let invocation = ToolInvocation {
        requested_name: "run".to_string(),
        requested_args: serde_json::json!({"command": "build"}),
        name: "shell".to_string(),
        args: serde_json::json!({"command": "./build"}),
        rewrites: vec![ToolInvocationRewrite::Approval],
    };
    let mut result = ToolResult::success_with_kind(ToolResultKind::Json, "{\"status\":\"ok\"}");
    result.data = Some(serde_json::json!({"status": "ok"}));
    result.mime_type = Some("application/json".to_string());
    result
        .metadata
        .insert("source".to_string(), "test".to_string());

    let detail_ref = {
        let repository = ToolExecutionRepository::open(temp.path())?;
        let mutation = repository.project_start(
            "workspace-1",
            owner.clone(),
            Some("conversation-1"),
            Some("run-1"),
            "call-1",
            &invocation,
        )?;
        repository.project_finish("workspace-1", &owner, "call-1", &result)?;
        mutation.summary.detail_ref
    };

    let reopened = ToolExecutionRepository::open(temp.path())?;
    let detail = reopened.detail_manifest("workspace-1", &detail_ref)?;
    assert_eq!(detail.invocation, invocation);
    assert_eq!(
        serde_json::to_value(&detail.result)?,
        serde_json::to_value(Some(result))?
    );
    assert_eq!(detail.status, ToolExecutionStatus::Succeeded);
    // The directory root holds one database authority, not per-detail files.
    let entries = std::fs::read_dir(temp.path())?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    assert!(entries.iter().any(|name| name == "executions.sqlite"));
    assert!(
        entries
            .iter()
            .all(|name| !name.ends_with(".jsonl") && !name.ends_with(".json")),
        "the detail manifest/stream file authority must be gone: {entries:?}"
    );
    Ok(())
}

#[test]
fn typed_failure_category_controls_terminal_status() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-timeout",
        &invocation("shell", serde_json::json!({"command": "sleep 30"})),
    )?;
    let mut result = ToolResult::success("deadline exceeded");
    result.failure = Some(ToolFailure::new(ToolFailureCategory::Timeout));

    let mutation = repository.project_finish("workspace-1", &owner, "call-timeout", &result)?;
    assert_eq!(mutation.summary.status, ToolExecutionStatus::TimedOut);
    Ok(())
}

#[test]
fn replay_is_idempotent_but_identity_conflicts_fail_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    let original_invocation = invocation("shell", serde_json::json!({"command": "true"}));
    let first = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-1",
        &original_invocation,
    )?;
    let replayed = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-1",
        &original_invocation,
    )?;
    assert!(first.changed);
    assert!(!replayed.changed);
    assert_eq!(replayed.summary.detail_ref, first.summary.detail_ref);
    // A replayed start does not create a second durable head.
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        1
    );

    assert!(matches!(
        repository.project_start(
            "workspace-1",
            owner,
            Some("conversation-1"),
            Some("run-1"),
            "call-1",
            &invocation("shell", serde_json::json!({"command": "false"})),
        ),
        Err(ToolExecutionError::ProjectionConflict(_))
    ));
    Ok(())
}

#[test]
fn compact_result_pages_preserve_full_text_with_strict_budget()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    let mutation = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-1",
        &invocation("shell", serde_json::json!({"command": "printf hello"})),
    )?;
    repository.project_finish(
        "workspace-1",
        &owner,
        "call-1",
        &ToolResult::success("hello"),
    )?;

    let page = repository.read_output("workspace-1", &mutation.summary.detail_ref, None, 4)?;
    assert_eq!(
        page.chunks.first().map(|chunk| chunk.text.as_str()),
        Some("hell")
    );
    assert!(!page.complete);
    let next = repository.read_output(
        "workspace-1",
        &mutation.summary.detail_ref,
        page.next_cursor.as_deref(),
        4,
    )?;
    assert_eq!(
        next.chunks.first().map(|chunk| chunk.text.as_str()),
        Some("o")
    );
    assert!(next.complete && next.next_cursor.is_none());
    Ok(())
}

#[test]
fn running_stream_trace_is_paged_without_becoming_a_terminal_result()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    let mutation = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-stream",
        &invocation("shell", serde_json::json!({"command": "build"})),
    )?;
    repository.project_stream(
        "workspace-1",
        &owner,
        "call-stream",
        ToolExecutionDetailChannel::Stdout,
        "building",
    )?;

    let detail = repository.detail_manifest("workspace-1", &mutation.summary.detail_ref)?;
    assert_eq!(detail.status, ToolExecutionStatus::Running);
    assert!(detail.result.is_none());
    assert_eq!(detail.output_bytes, 8);

    let first = repository.read_output("workspace-1", &mutation.summary.detail_ref, None, 4)?;
    assert_eq!(
        first.chunks,
        vec![ToolExecutionDetailChunk {
            channel: ToolExecutionDetailChannel::Stdout,
            text: "buil".to_string(),
        }]
    );
    assert!(!first.complete);
    let cursor = first.next_cursor.ok_or("running stream cursor missing")?;
    let another = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-other",
        &invocation("shell", serde_json::json!({"command": "other"})),
    )?;
    repository.project_stream(
        "workspace-1",
        &owner,
        "call-other",
        ToolExecutionDetailChannel::Stdout,
        "other",
    )?;
    assert!(matches!(
        repository.read_output("workspace-1", &another.summary.detail_ref, Some(&cursor), 4),
        Err(ToolExecutionError::InvalidCursor(_))
    ));

    repository.project_stream(
        "workspace-1",
        &owner,
        "call-stream",
        ToolExecutionDetailChannel::Stderr,
        "warning",
    )?;
    repository.project_finish(
        "workspace-1",
        &owner,
        "call-stream",
        &ToolResult::success("done"),
    )?;
    repository.terminate_orphan(
        "workspace-1",
        &owner,
        "call-other",
        ToolExecutionStatus::Unknown,
    )?;
    let second = repository.read_output(
        "workspace-1",
        &mutation.summary.detail_ref,
        Some(&cursor),
        4,
    )?;
    let mut stdout = String::from("buil");
    let mut stderr = String::new();
    let mut page = second;
    loop {
        assert!(
            page.chunks
                .iter()
                .map(|chunk| chunk.text.len())
                .sum::<usize>()
                <= 4
        );
        for chunk in page.chunks {
            match chunk.channel {
                ToolExecutionDetailChannel::Stdout => stdout.push_str(&chunk.text),
                ToolExecutionDetailChannel::Stderr => stderr.push_str(&chunk.text),
                other => {
                    return Err(
                        format!("terminal result leaked into live stream: {other:?}").into(),
                    );
                }
            }
        }
        if page.complete {
            assert!(page.next_cursor.is_none());
            break;
        }
        let next = page.next_cursor.ok_or("stream remainder lost cursor")?;
        page =
            repository.read_output("workspace-1", &mutation.summary.detail_ref, Some(&next), 4)?;
    }
    assert_eq!(stdout, "building");
    assert_eq!(stderr, "warning");
    assert_eq!(
        repository
            .detail_manifest("workspace-1", &mutation.summary.detail_ref)?
            .output_bytes,
        15
    );
    Ok(())
}

#[test]
fn duplicate_replays_do_not_duplicate_chunks_or_terminal_rows()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-dup",
        &invocation("shell", serde_json::json!({"command": "true"})),
    )?;
    let result = ToolResult::success("done");
    repository.project_stream(
        "workspace-1",
        &owner,
        "call-dup",
        ToolExecutionDetailChannel::Stdout,
        "first",
    )?;
    repository.project_stream(
        "workspace-1",
        &owner,
        "call-dup",
        ToolExecutionDetailChannel::Stdout,
        "second",
    )?;
    let first_finish = repository.project_finish("workspace-1", &owner, "call-dup", &result)?;
    assert!(first_finish.changed);
    let committed_parts = count_rows(&database, "SELECT COUNT(*) FROM echo_exec_output_chunk")?;
    let replayed_finish = repository.project_finish("workspace-1", &owner, "call-dup", &result)?;
    assert!(!replayed_finish.changed);
    assert!(matches!(
        repository.project_stream(
            "workspace-1",
            &owner,
            "call-dup",
            ToolExecutionDetailChannel::Stdout,
            "late",
        ),
        Err(ToolExecutionError::ProjectionConflict(_))
    ));
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id='stream'"
        )?,
        2
    );
    // Canonical invocation, terminal body and terminal envelope are
    // separate single rows. Replaying the terminal must add none of them.
    for field in ["invocation", "output", "envelope"] {
        let sql = format!("SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id='{field}'");
        assert_eq!(count_rows(&database, &sql)?, 1);
    }
    assert_eq!(
        count_rows(&database, "SELECT COUNT(*) FROM echo_exec_output_chunk")?,
        committed_parts
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        1
    );
    let page = repository.read_output(
        "workspace-1",
        &first_finish.summary.detail_ref,
        None,
        DEFAULT_DETAIL_PAGE_BYTES,
    )?;
    assert_eq!(
        page.chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "second"]
    );
    assert!(page.complete);
    Ok(())
}

#[test]
fn oversized_inline_result_is_chunked_and_never_truncated() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    let mutation = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-large",
        &invocation("shell", serde_json::json!({"command": "cat big.log"})),
    )?;
    // Multi-byte characters must survive the chunk boundary exactly.
    let text = "中文输出🙂".repeat(INLINE_RESULT_CHUNK_BYTES);
    let result = ToolResult::success(text.clone());
    repository.project_finish("workspace-1", &owner, "call-large", &result)?;

    let manifest = repository.detail_manifest("workspace-1", &mutation.summary.detail_ref)?;
    assert_eq!(manifest.output_bytes, u64::try_from(text.len())?);
    assert!(
        manifest
            .result
            .as_ref()
            .is_some_and(|result| result.output == text)
    );

    let mut collected = String::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0_usize;
    loop {
        let page = repository.read_output(
            "workspace-1",
            &mutation.summary.detail_ref,
            cursor.as_deref(),
            DEFAULT_DETAIL_PAGE_BYTES,
        )?;
        pages = pages.saturating_add(1);
        let page_bytes = page
            .chunks
            .iter()
            .map(|chunk| chunk.text.len())
            .sum::<usize>();
        assert!(
            page_bytes <= DEFAULT_DETAIL_PAGE_BYTES,
            "page exceeded the byte budget"
        );
        for chunk in page.chunks {
            collected.push_str(&chunk.text);
        }
        if page.complete {
            assert!(page.next_cursor.is_none());
            break;
        }
        let next = page
            .next_cursor
            .ok_or("unfinished page must return a cursor")?;
        assert_ne!(Some(next.clone()), cursor);
        cursor = Some(next);
    }
    assert!(pages > 1, "an oversized result must page");
    assert_eq!(collected, text);
    Ok(())
}

#[test]
fn artifact_reference_keeps_the_body_out_of_the_head_and_pages_it()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let artifact_root = temp.path().join("artifacts");
    fs::create_dir_all(&artifact_root)?;
    let body = "工具输出".repeat(8 * 1024);
    let artifact_path = artifact_root.join("output.log");
    fs::write(&artifact_path, &body)?;
    let canonical_root = fs::canonicalize(&artifact_root)?;
    let canonical_path = fs::canonicalize(&artifact_path)?;
    let artifact = echo_agent::tools::artifact::ToolOutputArtifactRef {
        path: canonical_path,
        artifact_bytes: u64::try_from(body.len())?,
        payload_bytes: u64::try_from(body.len())?,
        sha256: hex::encode(sha2::Sha256::digest(body.as_bytes())),
        retention: "temporary_1h".to_string(),
    };
    let config = echo_agent::tools::artifact::ToolOutputArtifactConfig::new(
        canonical_root,
        artifact.retention.clone(),
    );

    let repository = ToolExecutionRepository::open(temp.path().join("tools"))?;
    repository.register_artifact_config(config);
    let owner = chat_owner();
    let mutation = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-artifact",
        &invocation("shell", serde_json::json!({"command": "make"})),
    )?;
    let mut result = ToolResult::success("[artifact] output spilled");
    result.artifact = Some(artifact.clone());
    repository.project_finish("workspace-1", &owner, "call-artifact", &result)?;

    let manifest = repository.detail_manifest("workspace-1", &mutation.summary.detail_ref)?;
    assert_eq!(manifest.output_bytes, artifact.artifact_bytes);
    let stored = manifest.result.as_ref().ok_or("missing terminal result")?;
    assert_eq!(stored.output, "[artifact] output spilled");
    assert_eq!(stored.artifact.as_ref(), Some(&artifact));
    assert_eq!(
        repository.verified_artifact_reference("workspace-1", &mutation.summary.detail_ref)?,
        Some(artifact.clone())
    );

    // A small budget returns an explicit partial page, never a truncated
    // "complete" result, and the loop reassembles the full body.
    let mut collected = String::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = repository.read_output(
            "workspace-1",
            &mutation.summary.detail_ref,
            cursor.as_deref(),
            4096,
        )?;
        let page_bytes = page
            .chunks
            .iter()
            .map(|chunk| chunk.text.len())
            .sum::<usize>();
        assert!(page_bytes <= 4096);
        for chunk in page.chunks {
            collected.push_str(&chunk.text);
        }
        if page.complete {
            assert!(page.next_cursor.is_none());
            break;
        }
        cursor = page.next_cursor;
        assert!(cursor.is_some(), "unfinished page must return a cursor");
    }
    assert_eq!(collected, body);
    Ok(())
}

#[test]
fn page_budget_boundaries_do_not_report_a_remainder_as_complete()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    let mutation = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-budget",
        &invocation("shell", serde_json::json!({"command": "yes"})),
    )?;
    for index in 0..8 {
        repository.project_stream(
            "workspace-1",
            &owner,
            "call-budget",
            ToolExecutionDetailChannel::Stdout,
            &format!("chunk-{index}"),
        )?;
    }
    // A tiny budget splits within a row, preserving a stable UTF-8 offset cursor.
    let first = repository.read_output("workspace-1", &mutation.summary.detail_ref, None, 1)?;
    assert_eq!(first.chunks.len(), 1);
    assert_eq!(
        first.chunks.first().map(|chunk| chunk.text.as_str()),
        Some("chun")
    );
    assert!(!first.complete);
    assert!(first.next_cursor.is_some());

    repository.project_finish(
        "workspace-1",
        &owner,
        "call-budget",
        &ToolResult::success("done"),
    )?;
    let mut seen = first
        .chunks
        .iter()
        .map(|chunk| chunk.text.clone())
        .collect::<Vec<_>>();
    let mut cursor = first.next_cursor;
    loop {
        let page = repository.read_output(
            "workspace-1",
            &mutation.summary.detail_ref,
            cursor.as_deref(),
            1,
        )?;
        assert!(
            page.chunks
                .iter()
                .map(|chunk| chunk.text.len())
                .sum::<usize>()
                <= 4
        );
        seen.extend(page.chunks.into_iter().map(|chunk| chunk.text));
        if page.complete {
            assert!(page.next_cursor.is_none());
            break;
        }
        cursor = page.next_cursor;
        assert!(cursor.is_some(), "unfinished page must return a cursor");
    }
    assert_eq!(
        seen.concat(),
        (0..8)
            .map(|index| format!("chunk-{index}"))
            .collect::<String>()
    );
    Ok(())
}

#[test]
fn active_conversation_cannot_be_removed() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-1",
        &invocation("shell", serde_json::json!({"command": "true"})),
    )?;
    assert!(matches!(
        repository.remove_conversation("workspace-1", "conversation-1"),
        Err(ToolExecutionError::ActiveConversation(_))
    ));
    repository.terminate_orphan(
        "workspace-1",
        &owner,
        "call-1",
        ToolExecutionStatus::Unknown,
    )?;
    repository.remove_conversation("workspace-1", "conversation-1")?;
    assert!(
        repository
            .summaries_for_conversation("workspace-1", "conversation-1")
            .is_empty()
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        0
    );
    Ok(())
}

#[test]
fn identical_tool_identity_is_isolated_by_workspace() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    let invocation = invocation("shell", serde_json::json!({"command": "true"}));
    let first = repository.project_start(
        "workspace-a",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-1",
        &invocation,
    )?;
    let second = repository.project_start(
        "workspace-b",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-1",
        &invocation,
    )?;

    assert_ne!(first.summary.detail_ref, second.summary.detail_ref);
    assert_eq!(first.summary.workspace_id, "workspace-a");
    assert_eq!(second.summary.workspace_id, "workspace-b");
    assert!(matches!(
        repository.detail_manifest("workspace-b", &first.summary.detail_ref),
        Err(ToolExecutionError::NotFound(_))
    ));

    repository.terminate_orphan(
        "workspace-a",
        &owner,
        "call-1",
        ToolExecutionStatus::Interrupted,
    )?;
    repository.remove_conversation("workspace-a", "conversation-1")?;
    assert!(
        repository
            .summaries_for_conversation("workspace-a", "conversation-1")
            .is_empty()
    );
    assert_eq!(
        repository
            .summaries_for_conversation("workspace-b", "conversation-1")
            .len(),
        1
    );
    Ok(())
}

#[test]
fn workspace_removal_keeps_other_workspace_tool_projection()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    let invocation = invocation("shell", serde_json::json!({"command": "true"}));
    for workspace_id in ["workspace-a", "workspace-b"] {
        repository.project_start(
            workspace_id,
            owner.clone(),
            Some("conversation-1"),
            Some("run-1"),
            "call-1",
            &invocation,
        )?;
        repository.terminate_orphan(
            workspace_id,
            &owner,
            "call-1",
            ToolExecutionStatus::Unknown,
        )?;
    }
    repository.remove_workspace("workspace-a")?;
    assert!(
        repository
            .summaries_for_conversation("workspace-a", "conversation-1")
            .is_empty()
    );
    assert_eq!(
        repository
            .summaries_for_conversation("workspace-b", "conversation-1")
            .len(),
        1
    );
    Ok(())
}

#[test]
fn production_database_owner_is_the_only_authority() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let owner = chat_owner();
    let detail_ref = {
        let repository = ToolExecutionRepository::from_database(database.clone())?;
        let mutation = repository.project_start(
            "workspace-1",
            owner.clone(),
            Some("conversation-1"),
            Some("run-1"),
            "call-db",
            &invocation("shell", serde_json::json!({"command": "true"})),
        )?;
        repository.project_stream(
            "workspace-1",
            &owner,
            "call-db",
            ToolExecutionDetailChannel::Stdout,
            "one",
        )?;
        repository.project_stream(
            "workspace-1",
            &owner,
            "call-db",
            ToolExecutionDetailChannel::Stdout,
            "two",
        )?;
        repository.project_finish(
            "workspace-1",
            &owner,
            "call-db",
            &ToolResult::success("done"),
        )?;
        assert_eq!(
            count_rows(
                &database,
                "SELECT COUNT(*) FROM echo_product_tool_execution"
            )?,
            1
        );
        assert_eq!(
            count_rows(
                &database,
                "SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id='stream'"
            )?,
            2
        );
        use echo_agent::{
            execution::{ExecutionStatus, ExecutionStore, TerminalStatus},
            sqlite::SqliteExecutionStore,
        };
        let kernel = SqliteExecutionStore::new(database.clone());
        let receipt = kernel
            .receipt(&mutation.summary.detail_ref)?
            .ok_or("missing original execution receipt")?;
        assert_eq!(receipt.execution_id, mutation.summary.detail_ref);
        assert_eq!(receipt.scope_id, "workspace-1");
        assert_eq!(
            receipt.status,
            ExecutionStatus::Terminal(TerminalStatus::Settled)
        );
        assert_eq!(
            count_rows(
                &database,
                "SELECT COUNT(*) FROM echo_product_tool_execution p
            JOIN echo_exec_tool_call t ON t.execution_id=p.detail_ref
            JOIN echo_exec_lease l ON l.execution_id=t.execution_id
            WHERE t.effect_state='confirmed' AND t.result_ref IS NOT NULL AND l.state='released'"
            )?,
            1
        );
        mutation.summary.detail_ref
    };
    drop(database);

    // Re-open the same workspace database: the rows, not files, restore it.
    let reopened = ToolExecutionRepository::from_database(workspace_database(
        &temp.path().join("state.sqlite"),
    )?)?;
    let page = reopened.read_output("workspace-1", &detail_ref, None, DEFAULT_DETAIL_PAGE_BYTES)?;
    assert_eq!(
        page.chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<Vec<_>>(),
        vec!["one", "two"]
    );
    assert!(page.complete);
    assert_eq!(
        reopened
            .summary_for("workspace-1", &owner, "call-db")
            .map(|summary| summary.status),
        Some(ToolExecutionStatus::Succeeded)
    );
    Ok(())
}

#[test]
fn multibyte_utf8_and_control_bytes_survive_chunk_and_page_boundaries()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    // 1..4 字节 UTF-8、组合字符、NUL、CRLF 与 DEL 都在原字节里；
    // 约 120 KiB 必须跨过 16 KiB chunk 行边界与 64 KiB 默认页边界。
    let unit = "中🙂e\u{301}\u{0}\r\nA\u{7f}";
    let body = unit.repeat(8192);
    assert!(body.len() > 2 * INLINE_RESULT_CHUNK_BYTES);
    assert!(body.len() > DEFAULT_DETAIL_PAGE_BYTES);

    let started = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-utf8-paged",
        &invocation("shell", serde_json::json!({"command": "printf bytes"})),
    )?;
    repository.project_finish(
        "workspace-1",
        &owner,
        "call-utf8-paged",
        &ToolResult::success(body.clone()),
    )?;
    let detail_ref = started.summary.detail_ref.clone();

    for limit in [1000_usize, DEFAULT_DETAIL_PAGE_BYTES] {
        let mut collected = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0_usize;
        loop {
            let page =
                repository.read_output("workspace-1", &detail_ref, cursor.as_deref(), limit)?;
            assert!(
                page.chunks
                    .iter()
                    .map(|chunk| chunk.text.len())
                    .sum::<usize>()
                    <= limit,
                "page {pages} exceeded the {limit}-byte budget"
            );
            for chunk in page.chunks {
                collected.extend_from_slice(chunk.text.as_bytes());
            }
            pages = pages.saturating_add(1);
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            let next = page.next_cursor.ok_or("unfinished page lost its cursor")?;
            assert_ne!(
                cursor.as_deref(),
                Some(next.as_str()),
                "cursor did not advance"
            );
            cursor = Some(next);
            assert!(pages < 1_000_000, "page loop did not terminate");
        }
        assert!(pages > 1, "a {}-byte body must page", body.len());
        assert_eq!(
            collected,
            body.as_bytes(),
            "page limit {limit} changed the original bytes"
        );
    }
    let manifest = repository.detail_manifest("workspace-1", &detail_ref)?;
    assert_eq!(manifest.output_bytes, u64::try_from(body.len())?);
    assert_eq!(
        manifest
            .result
            .as_ref()
            .map(|result| result.output.as_bytes()),
        Some(body.as_bytes())
    );

    // 流式输出同样经 16 KiB UTF-8 安全分块落盘，分页读取逐字节一致。
    repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-utf8-stream",
        &invocation("shell", serde_json::json!({"command": "printf stream"})),
    )?;
    repository.project_stream(
        "workspace-1",
        &owner,
        "call-utf8-stream",
        ToolExecutionDetailChannel::Stdout,
        &body,
    )?;
    repository.project_finish(
        "workspace-1",
        &owner,
        "call-utf8-stream",
        &ToolResult::success(body.clone()),
    )?;
    let streamed = repository
        .checked_summary_for("workspace-1", &owner, "call-utf8-stream")?
        .ok_or("streamed tool execution missing")?;
    let mut streamed_bytes = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page =
            repository.read_output("workspace-1", &streamed.detail_ref, cursor.as_deref(), 9)?;
        assert!(
            page.chunks
                .iter()
                .map(|chunk| chunk.text.len())
                .sum::<usize>()
                <= 9
        );
        for chunk in page.chunks {
            streamed_bytes.extend_from_slice(chunk.text.as_bytes());
        }
        if page.complete {
            assert!(page.next_cursor.is_none());
            break;
        }
        let next = page.next_cursor.ok_or("missing UTF-8 stream page cursor")?;
        assert_ne!(cursor.as_deref(), Some(next.as_str()));
        cursor = Some(next);
    }
    assert_eq!(streamed_bytes, body.as_bytes());

    // 小页紧贴 clamp 下限：页边界必然落在多字节字符中间和 chunk 行中间。
    let small_body = unit.repeat(23);
    repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-utf8-small",
        &invocation("shell", serde_json::json!({"command": "printf small"})),
    )?;
    repository.project_finish(
        "workspace-1",
        &owner,
        "call-utf8-small",
        &ToolResult::success(small_body.clone()),
    )?;
    let small = repository
        .checked_summary_for("workspace-1", &owner, "call-utf8-small")?
        .ok_or("small tool execution missing")?;
    for limit in [5_usize, 7, 64] {
        let mut collected = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = repository.read_output(
                "workspace-1",
                &small.detail_ref,
                cursor.as_deref(),
                limit,
            )?;
            assert!(
                page.chunks
                    .iter()
                    .map(|chunk| chunk.text.len())
                    .sum::<usize>()
                    <= limit
            );
            for chunk in page.chunks {
                collected.extend_from_slice(chunk.text.as_bytes());
            }
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            let next = page.next_cursor.ok_or("small page lost its cursor")?;
            assert_ne!(cursor.as_deref(), Some(next.as_str()));
            cursor = Some(next);
        }
        assert_eq!(collected, small_body.as_bytes());
    }
    Ok(())
}

#[test]
fn failed_exit_and_unknown_status_are_readable_without_fabricated_success()
-> Result<(), Box<dyn std::error::Error>> {
    use echo_agent::tools::ToolSideEffect;

    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();

    // 失败退出：exit_code 在 metadata，side_effect=possible，output 与 error 并存。
    let failed_call = "call-failed-exit";
    let started = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        failed_call,
        &invocation("shell", serde_json::json!({"command": "exit 7"})),
    )?;
    let mut failed = ToolResult::failure(
        ToolFailureCategory::Permanent,
        "Command execution failed, exit code: 7",
    )
    .with_failure(
        ToolFailure::new(ToolFailureCategory::Permanent).with_side_effect(ToolSideEffect::Possible),
    )
    .with_output("stdout tail\n");
    failed.metadata.insert("exit_code".into(), "7".into());
    let finished = repository.project_finish("workspace-1", &owner, failed_call, &failed)?;
    assert_eq!(
        ToolExecutionStatus::result_status(&failed),
        ToolExecutionStatus::Failed
    );
    assert_eq!(finished.summary.status, ToolExecutionStatus::Unknown);
    use echo_agent::{
        execution::{ExecutionStatus, ExecutionStore, TerminalStatus},
        sqlite::SqliteExecutionStore,
    };
    let kernel = SqliteExecutionStore::new(database.clone());
    let receipt = kernel
        .receipt(&started.summary.detail_ref)?
        .ok_or("missing uncertain execution receipt")?;
    assert_eq!(
        receipt.status,
        ExecutionStatus::Terminal(TerminalStatus::Unknown)
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_exec_tool_call t
        JOIN echo_exec_lease l ON l.execution_id=t.execution_id
        WHERE t.effect_state='unknown' AND t.result_ref IS NOT NULL AND l.state='retained_unknown'"
        )?,
        1
    );
    let detail = repository.detail_manifest("workspace-1", &started.summary.detail_ref)?;
    assert_eq!(detail.status, ToolExecutionStatus::Unknown);
    assert_eq!(
        detail
            .result
            .as_ref()
            .map(ToolExecutionStatus::result_status),
        Some(ToolExecutionStatus::Failed)
    );
    assert_eq!(
        serde_json::to_value(&detail.result)?,
        serde_json::to_value(Some(&failed))?
    );
    let display = repository.display_manifest("workspace-1", &started.summary.detail_ref)?;
    let shown = display.result.ok_or("failed display descriptor missing")?;
    assert!(!shown.success);
    assert_eq!(
        shown.failure.as_ref().map(|failure| failure.side_effect),
        Some(ToolSideEffect::Possible)
    );
    assert_eq!(
        shown
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("exit_code"))
            .map(String::as_str),
        Some("7")
    );
    let page = repository.read_output(
        "workspace-1",
        &started.summary.detail_ref,
        None,
        DEFAULT_DETAIL_PAGE_BYTES,
    )?;
    assert!(page.complete);
    assert_eq!(
        page.chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<String>(),
        "stdout tail\n"
    );
    let mut envelope_text = String::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = repository.read_metadata(
            "workspace-1",
            &started.summary.detail_ref,
            ToolExecutionMetadataPart::ResultEnvelope,
            cursor.as_deref(),
            DEFAULT_DETAIL_PAGE_BYTES,
        )?;
        envelope_text.extend(page.chunks.into_iter().map(|chunk| chunk.text));
        if page.complete {
            assert!(page.next_cursor.is_none());
            break;
        }
        let next = page.next_cursor.ok_or("missing result envelope cursor")?;
        assert_ne!(cursor.as_deref(), Some(next.as_str()));
        cursor = Some(next);
    }
    let envelope: serde_json::Value = serde_json::from_str(&envelope_text)?;
    assert_eq!(
        envelope
            .pointer("/metadata/exit_code")
            .and_then(serde_json::Value::as_str),
        Some("7")
    );
    assert_eq!(
        envelope
            .pointer("/failure/side_effect")
            .and_then(serde_json::Value::as_str),
        Some("possible")
    );
    assert_eq!(
        envelope.get("success").and_then(serde_json::Value::as_bool),
        Some(false)
    );

    // output 为空时，error 正文按 error stream 分块回查。
    let error_only_call = "call-failed-error-only";
    let error_only_started = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        error_only_call,
        &invocation("read_file", serde_json::json!({"path": "missing.txt"})),
    )?;
    repository.project_finish(
        "workspace-1",
        &owner,
        error_only_call,
        &ToolResult::failure(ToolFailureCategory::Permanent, "only the failure body"),
    )?;
    let error_page = repository.read_output(
        "workspace-1",
        &error_only_started.summary.detail_ref,
        None,
        DEFAULT_DETAIL_PAGE_BYTES,
    )?;
    assert!(error_page.complete);
    assert_eq!(
        error_page
            .chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<String>(),
        "only the failure body"
    );
    assert_eq!(
        error_page.chunks.first().map(|chunk| chunk.channel.clone()),
        Some(ToolExecutionDetailChannel::Result)
    );

    // 未知：孤儿终止只给 Unknown；不伪造 result/success。
    let unknown_call = "call-unknown";
    let unknown_started = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        unknown_call,
        &invocation("shell", serde_json::json!({"command": "unfinished"})),
    )?;
    repository.terminate_orphan(
        "workspace-1",
        &owner,
        unknown_call,
        ToolExecutionStatus::Unknown,
    )?;
    let unknown_summary = repository
        .checked_summary_for("workspace-1", &owner, unknown_call)?
        .ok_or("unknown summary missing")?;
    assert_eq!(unknown_summary.status, ToolExecutionStatus::Unknown);
    let unknown = repository.detail_manifest("workspace-1", &unknown_started.summary.detail_ref)?;
    assert_eq!(unknown.status, ToolExecutionStatus::Unknown);
    assert!(unknown.result.is_none());
    let unknown_page = repository.read_output(
        "workspace-1",
        &unknown_started.summary.detail_ref,
        None,
        DEFAULT_DETAIL_PAGE_BYTES,
    )?;
    assert!(unknown_page.chunks.is_empty());
    assert!(unknown_page.complete);
    assert!(unknown_page.next_cursor.is_none());
    let unknown_display =
        repository.display_manifest("workspace-1", &unknown_started.summary.detail_ref)?;
    assert!(unknown_display.result.is_none());
    assert_eq!(unknown_display.output_bytes, 0);
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_exec_tool_call WHERE effect_state='unknown' AND result_ref IS NULL"
        )?,
        1
    );
    assert!(
        repository
            .project_finish(
                "workspace-1",
                &owner,
                unknown_call,
                &ToolResult::success("late")
            )
            .is_err()
    );
    assert_eq!(
        repository
            .detail_manifest("workspace-1", &unknown_started.summary.detail_ref)?
            .status,
        ToolExecutionStatus::Unknown
    );
    Ok(())
}

mod projection {
    use echo_agent::{
        agent::{AgentEvent, ToolInvocation},
        tools::ToolResult,
    };
    use echo_agent_app_core::api::{
        tasks::task_runtime::{
            RuntimeEventKind,
            executor::{ExecEvent, SubagentEventMetadata},
        },
        tool_execution::{ToolExecutionOwner, ToolExecutionRepository, ToolExecutionStatus},
        tool_execution_projection::{SubagentToolStart, ToolExecutionProjector},
    };
    use std::sync::Arc;

    use echo_agent::agent::ToolInvocationRewrite;
    use echo_agent::tools::{ToolFailure, ToolFailureCategory, ToolOutputChannel, ToolStreamEvent};

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            requested_name: "run".to_string(),
            requested_args: serde_json::json!({"command": "build"}),
            name: "shell".to_string(),
            args: serde_json::json!({"command": "./build"}),
            rewrites: vec![ToolInvocationRewrite::Approval],
        }
    }

    fn tool_started(run_id: &str) -> ExecEvent {
        let mut event = ExecEvent::invocation(
            "workspace-1",
            "conversation-1",
            run_id,
            format!("{run_id}:task-1:1:1"),
            RuntimeEventKind::ToolStarted,
            serde_json::json!({
                "call_id": "call-1",
                "invocation": invocation(),
            }),
        );
        event.framework_event = Some(SubagentEventMetadata {
            schema_version: 1,
            event_id: "child-tool-start".into(),
            content_hash: "validated-at-source".into(),
            sequence: 1,
            stream_id: "child-stream".into(),
            turn_id: "child-turn".into(),
            message_id: None,
            execution_id: event.execution_id.clone().unwrap_or_default(),
            parent_event_id: None,
            timestamp: "2026-11-17T00:00:00Z".into(),
            parent_agent: "coordinator".into(),
            agent_name: "reader".into(),
            agent_session_id: Some("child-session".into()),
            child_conversation_id: Some("conversation-1".into()),
            child_turn_id: Some("child-turn".into()),
            child_message_id: None,
            parent_execution_id: None,
            agent_path: None,
        });
        event
    }

    #[test]
    fn agent_projection_preserves_rewrite_and_rich_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        repository.project_start(
            "workspace-1",
            ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            Some("conversation-1"),
            Some("turn-1"),
            "call-1",
            &invocation(),
        )?;
        let started = projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolCall {
                call_id: "call-1".to_string(),
                invocation: invocation(),
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        assert_eq!(started.len(), 1);
        let started = started.first().ok_or("started projection missing")?;

        let mut result = ToolResult::error("deadline exceeded");
        result.failure = Some(ToolFailure::new(ToolFailureCategory::Timeout));
        result.data = Some(serde_json::json!({"retry_after_ms": 1000}));
        result.truncated = true;
        result
            .metadata
            .insert("attempt".to_string(), "1".to_string());
        repository.project_finish(
            "workspace-1",
            &ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            "call-1",
            &result,
        )?;
        projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolResult {
                call_id: "call-1".to_string(),
                name: "shell".to_string(),
                result,
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;

        let detail = repository.detail_manifest("workspace-1", &started.summary.detail_ref)?;
        assert_eq!(detail.invocation.requested_name, "run");
        assert_eq!(detail.invocation.name, "shell");
        assert_eq!(detail.invocation.rewrites.len(), 1);
        let result = detail.result.ok_or("terminal result missing")?;
        assert_eq!(
            result.failure.map(|failure| failure.category),
            Some(ToolFailureCategory::Timeout)
        );
        assert_eq!(
            result.data,
            Some(serde_json::json!({"retry_after_ms": 1000}))
        );
        assert!(result.truncated);
        Ok(())
    }

    #[test]
    fn agent_stream_notifications_do_not_write_tool_body() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        repository.project_start(
            "workspace-1",
            ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            Some("conversation-1"),
            Some("turn-1"),
            "call-stream",
            &invocation(),
        )?;
        let started = projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolCall {
                call_id: "call-stream".to_string(),
                invocation: invocation(),
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        let started = started.first().ok_or("started projection missing")?;
        let updates = projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolStream {
                call_id: "call-stream".to_string(),
                name: "shell".to_string(),
                event: ToolStreamEvent::Output {
                    channel: ToolOutputChannel::Stdout,
                    chunk: "live output".to_string(),
                },
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        assert!(updates.is_empty());
        let detail = repository.detail_manifest("workspace-1", &started.summary.detail_ref)?;
        assert_eq!(detail.status, ToolExecutionStatus::Running);
        assert!(detail.result.is_none());
        let page = repository.read_output("workspace-1", &started.summary.detail_ref, None, 64)?;
        assert!(
            page.chunks.is_empty(),
            "notification cannot write the producer body"
        );
        assert!(!page.complete);
        repository.project_finish(
            "workspace-1",
            &ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            "call-stream",
            &ToolResult::success("live output"),
        )?;
        let page = repository.read_output("workspace-1", &started.summary.detail_ref, None, 64)?;
        assert_eq!(
            page.chunks.first().map(|chunk| chunk.text.as_str()),
            Some("live output")
        );
        assert!(page.complete);
        Ok(())
    }

    #[test]
    fn runtime_tool_output_notification_preserves_the_saved_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        repository.project_start(
            "workspace-1",
            ToolExecutionOwner::Subagent {
                subagent_run_id: "run-1:task-1:1:1".into(),
            },
            Some("conversation-1"),
            Some("run-1"),
            "call-1",
            &invocation(),
        )?;
        let started = projector.project_execution_event_for_conversation(
            &tool_started("run-1"),
            Some("conversation-1"),
        )?;
        let started = started.first().ok_or("started projection missing")?;
        let output = ExecEvent::invocation(
            "workspace-1",
            "conversation-1",
            "run-1",
            "run-1:task-1:1:1",
            RuntimeEventKind::ToolOutput,
            serde_json::json!({
                "call_id": "call-1",
                "name": "shell",
                "channel": "stderr",
                "chunk": "warning",
            }),
        );
        assert!(
            projector
                .project_execution_event_for_conversation(&output, Some("conversation-1"))?
                .is_empty()
        );
        let page = repository.read_output("workspace-1", &started.summary.detail_ref, None, 64)?;
        assert!(page.chunks.is_empty());
        assert!(!page.complete);
        let saved = repository
            .checked_summary_for(
                "workspace-1",
                &ToolExecutionOwner::Subagent {
                    subagent_run_id: "run-1:task-1:1:1".into(),
                },
                "call-1",
            )?
            .ok_or("original child start missing")?;
        assert_eq!(saved.conversation_id.as_deref(), Some("conversation-1"));
        assert_eq!(saved.status, ToolExecutionStatus::Running);
        Ok(())
    }

    #[test]
    fn unowned_child_start_notification_does_not_create_a_tool_row()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        assert!(
            projector
                .project_execution_event(&tool_started("missing-run"))?
                .is_empty()
        );
        assert!(
            repository
                .summaries_for_conversation("workspace-1", "conversation-1")
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn parent_terminal_notification_cannot_settle_a_physical_tool()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);
        repository.project_start(
            "workspace-1",
            ToolExecutionOwner::Chat {
                message_id: "message-1".into(),
            },
            Some("conversation-1"),
            Some("turn-1"),
            "call-1",
            &invocation(),
        )?;
        projector.project_agent_event(
            "workspace-1",
            &AgentEvent::ToolCall {
                call_id: "call-1".to_string(),
                invocation: invocation(),
            },
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        let updates = projector.project_agent_event(
            "workspace-1",
            &AgentEvent::error_message("test", "provider failed"),
            Some("conversation-1"),
            "message-1",
            "turn-1",
        )?;
        assert!(updates.is_empty());
        assert_eq!(
            repository
                .checked_summary_for(
                    "workspace-1",
                    &ToolExecutionOwner::Chat {
                        message_id: "message-1".into(),
                    },
                    "call-1"
                )?
                .map(|summary| summary.status),
            Some(ToolExecutionStatus::Running)
        );
        Ok(())
    }

    #[test]
    fn duplicate_subagent_observers_do_not_reemit_the_same_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = Arc::new(ToolExecutionRepository::open(temp.path())?);
        let projector = ToolExecutionProjector::new(repository.clone(), None);

        let tool_invocation = invocation();
        let start = SubagentToolStart {
            workspace_id: "workspace-1",
            subagent_run_id: "subagent-run-1",
            conversation_id: Some("conversation-1"),
            run_id: Some("run-1"),
            call_id: "call-1",
            invocation: &tool_invocation,
            agent: "explorer",
        };
        repository.project_start(
            start.workspace_id,
            ToolExecutionOwner::Subagent {
                subagent_run_id: start.subagent_run_id.into(),
            },
            start.conversation_id,
            start.run_id,
            start.call_id,
            start.invocation,
        )?;
        let first = projector.project_subagent_started(start)?;
        let replay = projector.project_subagent_started(start)?;
        assert_eq!(first.len(), 1);
        assert!(replay.is_empty());

        let result = ToolResult::success("done");
        repository.project_finish(
            "workspace-1",
            &ToolExecutionOwner::Subagent {
                subagent_run_id: "subagent-run-1".into(),
            },
            "call-1",
            &result,
        )?;
        let first = projector.project_subagent_completed(
            "workspace-1",
            "subagent-run-1",
            "call-1",
            "shell",
            &result,
            "explorer",
        )?;
        let replay = projector.project_subagent_completed(
            "workspace-1",
            "subagent-run-1",
            "call-1",
            "shell",
            &result,
            "explorer",
        )?;
        assert_eq!(first.len(), 1);
        assert!(replay.is_empty());
        Ok(())
    }
}
