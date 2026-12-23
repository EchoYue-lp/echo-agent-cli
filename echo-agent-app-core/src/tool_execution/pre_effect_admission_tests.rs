use super::*;
fn counts(database: &SqliteDatabase) -> Result<(i64, i64, i64), Box<dyn std::error::Error>> {
    Ok(database.read_blocking(None, |connection| {
        let count = |table: &str| {
            connection
                .query_row(table, [], |row| row.get::<_, i64>(0))
                .map_err(sqlite_failure)
        };
        Ok((
            count("SELECT COUNT(*) FROM echo_product_tool_execution")?,
            count("SELECT COUNT(*) FROM echo_exec_output_chunk")?,
            count("SELECT COUNT(*) FROM echo_agent_content_blob")?,
        ))
    })?)
}

#[test]
fn canonical_admission_rolls_back_when_original_owner_check_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = SqliteDatabase::open_workspace_core(
        temp.path().join("state.sqlite"),
        "admission",
        "workspace-a",
    )?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let invocation = ToolInvocation {
        requested_name: "agent_tool".into(),
        requested_args: serde_json::json!({"task":"原始问题"}),
        name: "agent_tool".into(),
        args: serde_json::json!({"task":"明确改写的问题"}),
        rewrites: vec![echo_agent::agent::ToolInvocationRewrite::Approval],
    };
    let owner = ToolExecutionOwner::Chat {
        message_id: "source-message".into(),
    };
    let start = || ToolExecutionStart {
        workspace_id: "workspace-a",
        owner: owner.clone(),
        conversation_id: Some("source-conversation"),
        run_id: Some("source-run"),
        call_id: "parent-call",
        invocation: &invocation,
    };
    let before = counts(&database)?;
    let failure = repository.admit_tool_start(&database, start(), |_| {
        Err(ReactError::Other("original owner check failed".into()))
    });
    assert!(failure.is_err());
    assert_eq!(
        counts(&database)?,
        before,
        "owner rejection must roll back head, chunks and contents"
    );
    let first = repository.admit_tool_start(&database, start(), |_| Ok(()))?;
    let duplicate = repository.admit_tool_start(&database, start(), |_| Ok(()))?;
    assert!(first.changed);
    assert!(!duplicate.changed);
    assert_eq!(first.summary.detail_ref, duplicate.summary.detail_ref);
    assert_eq!(
        repository
            .detail_manifest("workspace-a", &first.summary.detail_ref)?
            .invocation,
        invocation
    );
    assert_eq!(counts(&database)?.0, 1);
    repository.save_terminal_result(
        &database,
        start(),
        &ToolResult::success("actual original result"),
        true,
    )?;
    assert!(
        repository
            .admit_tool_start(&database, start(), |_| Ok(()))
            .is_err(),
        "settled invocation cannot restart physical effects"
    );
    assert_eq!(counts(&database)?.0, 1);
    Ok(())
}

#[test]
fn saved_logical_start_survives_rejected_attempt_and_cache_can_finish_without_attempt()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = SqliteDatabase::open_workspace_core(
        temp.path().join("state.sqlite"),
        "logical-vs-physical",
        "workspace-a",
    )?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let invocation = ToolInvocation {
        requested_name: "read_file".into(),
        requested_args: serde_json::json!({"path":"source.md"}),
        name: "read_file".into(),
        args: serde_json::json!({"path":"source.md"}),
        rewrites: Vec::new(),
    };
    let owner = ToolExecutionOwner::Chat {
        message_id: "source-message".into(),
    };
    let start = |call_id| ToolExecutionStart {
        workspace_id: "workspace-a",
        owner: owner.clone(),
        conversation_id: Some("source-conversation"),
        run_id: Some("source-run"),
        call_id,
        invocation: &invocation,
    };
    let logical = repository.project_start(
        "workspace-a",
        owner.clone(),
        Some("source-conversation"),
        Some("source-run"),
        "observed-call",
        &invocation,
    )?;
    let before = counts(&database)?;
    assert!(
        repository
            .admit_tool_start(&database, start("observed-call"), |_| Err(
                ReactError::Other("original owner check failed".into())
            ))
            .is_err()
    );
    assert_eq!(counts(&database)?, before);
    let same = repository
        .checked_summary_for("workspace-a", &owner, "observed-call")?
        .ok_or("original logical call disappeared")?;
    assert_eq!(same.detail_ref, logical.summary.detail_ref);
    assert_eq!(same.status, ToolExecutionStatus::Running);
    let mut result = ToolResult::success("original cached value");
    result
        .metadata
        .insert("framework_result_source".into(), "read_cache".into());
    let saved = repository.save_terminal_result(&database, start("cache-call"), &result, true)?;
    assert_eq!(saved.summary.status, ToolExecutionStatus::Succeeded);
    database.read_blocking(None, |db| {
        let (not_started, effect): (bool, String) = db
            .query_row(
                "SELECT e.started_at IS NULL AND t.started_at IS NULL, t.effect_state
             FROM echo_exec_execution e JOIN echo_exec_tool_call t USING (execution_id)
             WHERE e.execution_id=?1 AND e.status='settled'",
                [&saved.summary.detail_ref],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(sqlite_failure)?;
        assert!(not_started);
        assert_eq!(effect, "not_applied");
        Ok(())
    })?;
    assert_eq!(
        serde_json::to_value(
            repository
                .detail_manifest("workspace-a", &saved.summary.detail_ref)?
                .result
        )?,
        serde_json::to_value(Some(result))?
    );
    assert!(
        repository
            .admit_tool_start(&database, start("cache-call"), |_| Ok(()))
            .is_err(),
        "late attempt cannot restart a completed cache call"
    );
    Ok(())
}

#[test]
fn child_start_keeps_its_execution_owner_and_rejects_a_different_physical_database()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = SqliteDatabase::open_workspace_core(
        temp.path().join("state.sqlite"),
        "child-admission",
        "workspace-a",
    )?;
    let other = SqliteDatabase::open_workspace_core(
        temp.path().join("other.sqlite"),
        "child-admission",
        "workspace-a",
    )?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let invocation = ToolInvocation {
        requested_name: "read_file".into(),
        requested_args: serde_json::json!({"path":"原件.md"}),
        name: "read_file".into(),
        args: serde_json::json!({"path":"原件.md"}),
        rewrites: Vec::new(),
    };
    let start = || ToolExecutionStart {
        workspace_id: "workspace-a",
        owner: ToolExecutionOwner::Subagent {
            subagent_run_id: "child-execution".into(),
        },
        conversation_id: Some("child-session"),
        run_id: Some("original-run"),
        call_id: "child-read",
        invocation: &invocation,
    };
    let called = std::sync::atomic::AtomicBool::new(false);
    assert!(
        repository
            .admit_tool_start(&other, start(), |_| {
                called.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .is_err()
    );
    assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        database.read_blocking(None, |connection| connection
            .query_row(
                "SELECT COUNT(*) FROM echo_product_tool_execution",
                [],
                |row| row.get::<_, i64>(0)
            )
            .map_err(sqlite_failure))?,
        0
    );
    let admitted = repository.admit_tool_start(&database, start(), |_| Ok(()))?;
    assert_eq!(
        admitted.summary.owner,
        ToolExecutionOwner::Subagent {
            subagent_run_id: "child-execution".into()
        }
    );
    assert_eq!(
        admitted.summary.conversation_id.as_deref(),
        Some("child-session")
    );
    assert_eq!(admitted.summary.run_id.as_deref(), Some("original-run"));
    assert!(
        repository
            .checked_summary_for(
                "workspace-a",
                &ToolExecutionOwner::Chat {
                    message_id: "source-message".into()
                },
                "child-read"
            )?
            .is_none()
    );
    let mut changed = invocation.clone();
    changed.requested_args = serde_json::json!({"path":"另一份原件.md"});
    assert!(
        repository
            .admit_tool_start(
                &database,
                ToolExecutionStart {
                    invocation: &changed,
                    ..start()
                },
                |_| Ok(())
            )
            .is_err(),
        "canonical equality does not permit rebinding requested input"
    );
    Ok(())
}

#[test]
fn restore_connection_reuses_full_codecs_without_initialization_and_rejects_corrupt_chunks()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = SqliteDatabase::open_workspace_core(
        temp.path().join("state.sqlite"),
        "restore-tools",
        "workspace-a",
    )?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = ToolExecutionOwner::Chat {
        message_id: "source-message".into(),
    };
    let invocation = ToolInvocation {
        requested_name: "shell".into(),
        requested_args: serde_json::json!({"command":"原始输入".repeat(5000)}),
        name: "shell".into(),
        args: serde_json::json!({"command":"最终输入".repeat(5000)}),
        rewrites: vec![echo_agent::agent::ToolInvocationRewrite::Approval],
    };
    let started = repository.project_start(
        "workspace-a",
        owner.clone(),
        Some("source-conversation"),
        Some("source-run"),
        "canonical-call",
        &invocation,
    )?;
    let mut result =
        ToolResult::success_json(serde_json::json!({"integer":u64::MAX,"opaque":"签名原字节"}));
    result.output = "完整输出🙂".repeat(12_000);
    result.metadata.insert("original".into(), "exact".into());
    repository.project_finish("workspace-a", &owner, "canonical-call", &result)?;
    let readonly = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
        database.path(),
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let summary = restore_tool_summary_for(
        &readonly,
        database.database_id(),
        "workspace-a",
        &owner,
        "canonical-call",
    )?
    .ok_or("restored original summary missing")?;
    assert_eq!(summary.detail_ref, started.summary.detail_ref);
    let restored = restore_tool_detail_manifest(
        &readonly,
        database.database_id(),
        "workspace-a",
        &summary.detail_ref,
    )?;
    assert_eq!(restored.invocation, invocation);
    assert_eq!(
        serde_json::to_value(restored.result)?,
        serde_json::to_value(Some(result))?
    );
    assert_eq!(
        readonly.total_changes(),
        0,
        "pure restore may not initialize/recover/rewrite the source"
    );
    assert!(
        restore_tool_detail_manifest(
            &readonly,
            "another-database",
            "workspace-a",
            &summary.detail_ref
        )
        .is_err()
    );
    database.transaction_blocking(None,|connection| {
        connection.execute("UPDATE echo_exec_output_chunk SET byte_length=byte_length-1 WHERE execution_id=?1 AND stream_id='output' AND position=?2",
            params![summary.detail_ref,encode_sequence(0).to_vec()]).map_err(sqlite_failure)?;Ok(())
    })?;
    assert!(
        restore_tool_detail_manifest(
            &readonly,
            database.database_id(),
            "workspace-a",
            &summary.detail_ref
        )
        .is_err()
    );
    Ok(())
}
