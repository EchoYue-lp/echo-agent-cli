use super::*;
use echo_agent::sqlite::DatabaseKind;
use sha2::Digest;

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

fn workspace_database(
    path: &std::path::Path,
) -> Result<SqliteDatabase, Box<dyn std::error::Error>> {
    Ok(SqliteDatabase::open_workspace_core(
        path,
        "tool-execution-test-generation",
        "workspace-1",
    )?)
}

fn count_rows(database: &SqliteDatabase, sql: &str) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(database.read_blocking(None, |connection| {
        connection
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .map_err(|error| ReactError::Other(error.to_string()))
    })?)
}

#[test]
fn structured_result_and_error_round_trip_without_duplicate_output_data()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path())?;
    let owner = chat_owner();
    let started = repository.project_start(
        "workspace-1",
        owner.clone(),
        None,
        None,
        "json-result",
        &invocation("custom", serde_json::json!({"large_integer":u64::MAX})),
    )?;
    let display = repository.display_manifest("workspace-1", &started.summary.detail_ref)?;
    assert!(
        display
            .canonical_invocation_json
            .as_deref()
            .is_some_and(|json| json.contains("18446744073709551615"))
    );
    let mut result = ToolResult::success_json(
        serde_json::json!({"integer":u64::MAX,"values":[false,null,"中文🙂"]}),
    );
    result.error = Some(String::new());
    result
        .metadata
        .insert("opaque".into(), "signed-original".into());
    repository.project_finish("workspace-1", &owner, "json-result", &result)?;
    let detail = repository.detail_manifest("workspace-1", &started.summary.detail_ref)?;
    assert_eq!(
        canonical_json(&detail.result)?,
        canonical_json(&Some(result))?
    );
    let header = repository.read_execution("workspace-1", &started.summary.detail_ref)?;
    assert!(
        header
            .result
            .as_ref()
            .is_some_and(|result| result.descriptor.data_from_output)
    );
    assert_eq!(
        count_rows(
            repository.database()?,
            "SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id='data'"
        )?,
        0
    );
    Ok(())
}

#[test]
fn preview_is_utf8_safe() {
    let args = serde_json::json!({"text": "你🙂".repeat(200)});
    let preview = preview_args(&args);
    assert!(preview.chars().count() <= TOOL_ARGS_PREVIEW_CHARS.saturating_add(3));
    assert!(preview.ends_with("..."));
}

#[test]
fn display_detail_uses_known_fields_only() {
    let detail = |name: &str, args: serde_json::Value| tool_display_detail(name, &args);
    assert_eq!(
        detail("shell", serde_json::json!({"command": "cargo test"})).as_deref(),
        Some("cargo test")
    );
    assert_eq!(
        detail("read_file", serde_json::json!({"path": "README.md"})).as_deref(),
        Some("README.md")
    );
    assert_eq!(
        detail("grep", serde_json::json!({"pattern": "fn main"})).as_deref(),
        Some("fn main")
    );
    assert_eq!(
        detail(
            "web_fetch",
            serde_json::json!({"url": "https://example.com"})
        )
        .as_deref(),
        Some("https://example.com")
    );
    // Echo 只移除了内置 web_search；MCP/扩展搜索仍以真实暴露名记录，
    // 不再为历史内置名保留专有参数提取。
    assert_eq!(
        detail("web_search", serde_json::json!({"query": "rust 2024"})),
        None
    );
    assert_eq!(
        detail(
            "task_create",
            serde_json::json!({"tasks": [{"title": "分析当前项目架构"}]})
        )
        .as_deref(),
        Some("分析当前项目架构")
    );
    // Unknown tools, missing fields and non-string values stay on the
    // original name/args preview fallback instead of guessing.
    assert_eq!(detail("mcp_custom", serde_json::json!({"x": "y"})), None);
    assert_eq!(detail("shell", serde_json::json!({})), None);
    assert_eq!(detail("shell", serde_json::json!({"command": "  "})), None);
    assert_eq!(detail("read_file", serde_json::json!({"path": 42})), None);
    assert_eq!(
        detail("shell", serde_json::json!({"text": "你🙂".repeat(200)})),
        None
    );
}

#[test]
fn display_detail_is_bounded_and_utf8_safe() {
    let detail = tool_display_detail("shell", &serde_json::json!({"command": "你🙂".repeat(200)}))
        .unwrap_or_default();
    assert_eq!(detail.chars().count(), TOOL_DISPLAY_DETAIL_CHARS + 1);
    assert!(detail.ends_with('…'));
}

#[test]
fn stored_head_without_display_detail_still_loads() -> Result<(), Box<dyn std::error::Error>> {
    let invocation = invocation("shell", serde_json::json!({"command":"ls"}));
    let invocation_bytes = u64::try_from(serde_json::to_vec(&invocation)?.len())?;
    // Only the optional display field is absent. All required current
    // storage fields remain present; this is not an old-format adoption.
    let current_head_without_display_detail = serde_json::json!({
        "summary": {
            "database_id": "fixture-database",
            "id": "detail-1",
            "call_id": "call-1",
            "owner": {"kind": "chat", "message_id": "message-1"},
            "workspace_id": "workspace-1",
            "conversation_id": null,
            "run_id": null,
            "name": "shell",
            "args_preview": "{\"command\":\"ls\"}",
            "status": "running",
            "started_at": 1,
            "finished_at": null,
            "duration_ms": null,
            "detail_ref": "detail-1"
        },
        "invocation": invocation,
        "invocation_bytes": invocation_bytes,
        "result": null,
        "streamed": false,
        "output_bytes": 0
    });
    let header: StoredExecution = serde_json::from_value(current_head_without_display_detail)?;
    assert_eq!(header.summary.display_detail, None);
    Ok(())
}

#[test]
fn schema_creation_is_idempotent_and_matches_the_designed_columns()
-> Result<(), Box<dyn std::error::Error>> {
    let database =
        SqliteDatabase::open_in_memory_core(DatabaseKind::Workspace, "tools", Some("ws"))?;
    ensure_tool_execution_schema(&database)?;
    ensure_tool_execution_schema(&database)?;
    let count = count_rows(
        &database,
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN \
         ('echo_product_tool_execution','echo_exec_output_chunk','echo_exec_execution','echo_exec_lease','echo_exec_tool_call')",
    )?;
    assert_eq!(count, 5);
    let broken = count_rows(&database, "SELECT COUNT(*) FROM pragma_foreign_key_check")?;
    assert_eq!(broken, 0);
    database.read_blocking(None, |connection| {
        let columns = |table: &str| -> Result<Vec<String>, ReactError> {
            let mut statement = connection
                .prepare(&format!("PRAGMA table_info({table})"))
                .map_err(|error| ReactError::Other(error.to_string()))?;
            let mut rows = statement
                .query([])
                .map_err(|error| ReactError::Other(error.to_string()))?;
            let mut names = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| ReactError::Other(error.to_string()))?
            {
                names.push(
                    row.get::<_, String>(1)
                        .map_err(|error| ReactError::Other(error.to_string()))?,
                );
            }
            Ok(names)
        };
        assert_eq!(
            columns("echo_product_tool_execution")?,
            vec![
                "detail_ref",
                "invocation_key",
                "conversation_id",
                "run_id",
                "status",
                "payload_content_id",
                "updated_at"
            ]
        );
        assert_eq!(
            columns("echo_exec_output_chunk")?,
            vec![
                "execution_id",
                "stream_id",
                "position",
                "byte_offset",
                "content_ref",
                "byte_length",
                "is_terminal"
            ]
        );
        Ok(())
    })?;
    Ok(())
}

#[test]
fn stream_batches_commit_once_per_batch_and_reopen_sees_every_chunk()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let owner = chat_owner();
    let detail_ref = {
        let repository = ToolExecutionRepository::open(temp.path())?;
        let mutation = repository.project_start(
            "workspace-1",
            owner.clone(),
            Some("conversation-1"),
            Some("run-1"),
            "call-batch",
            &invocation("shell", serde_json::json!({"command": "journalctl"})),
        )?;
        // Fewer stream chunks than the batch bound: no stream is durable
        // yet. The separate canonical invocation is already committed.
        repository.project_stream(
            "workspace-1",
            &owner,
            "call-batch",
            ToolExecutionDetailChannel::Stdout,
            "one",
        )?;
        assert_eq!(
            count_rows(
                repository.database()?,
                "SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id='stream'"
            )?,
            0
        );
        for index in 0..STREAM_BATCH_CHUNKS {
            repository.project_stream(
                "workspace-1",
                &owner,
                "call-batch",
                ToolExecutionDetailChannel::Stdout,
                &format!("line-{index}"),
            )?;
        }
        // The batch bound commits the buffer as one transaction and the
        // remaining tail stays buffered until the next flush point.
        assert_eq!(
            count_rows(
                repository.database()?,
                "SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id='stream'"
            )?,
            i64::try_from(STREAM_BATCH_CHUNKS).unwrap_or(i64::MAX)
        );
        mutation.summary.detail_ref
    };

    let reopened = ToolExecutionRepository::open(temp.path())?;
    let mut texts = Vec::new();
    let mut cursor = None;
    loop {
        let page = reopened.read_output("workspace-1", &detail_ref, cursor.as_deref(), 64)?;
        texts.extend(page.chunks.into_iter().map(|chunk| chunk.text));
        if page.complete {
            assert!(page.next_cursor.is_none());
            break;
        }
        cursor = page.next_cursor;
        assert!(cursor.is_some(), "unfinished page must return a cursor");
    }
    // Strict page budgets may split a persisted stream chunk at a page
    // boundary. Verify the exact durable producer count and complete text,
    // rather than treating transport fragments as original row identities.
    assert_eq!(
        count_rows(
            reopened.database()?,
            "SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id='stream'"
        )?,
        i64::try_from(STREAM_BATCH_CHUNKS + 1)?
    );
    let expected_text = std::iter::once("one".to_owned())
        .chain((0..STREAM_BATCH_CHUNKS).map(|index| format!("line-{index}")))
        .collect::<String>();
    assert_eq!(texts.concat(), expected_text);
    assert_eq!(texts.first().map(String::as_str), Some("one"));
    let expected_last = format!("line-{}", STREAM_BATCH_CHUNKS - 1);
    assert_eq!(
        texts.last().map(String::as_str),
        Some(expected_last.as_str())
    );
    Ok(())
}

#[test]
fn unstarted_terminal_result_and_logical_start_share_one_transaction()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let repository = ToolExecutionRepository::open(temp.path().join("tools"))?;
    let database = repository.database()?.clone();
    let invocation = invocation("read_file", serde_json::json!({"path":"notes.md"}));
    let start = || ToolExecutionStart {
        workspace_id: STANDALONE_WORKSPACE,
        owner: chat_owner(),
        conversation_id: Some("conversation-1"),
        run_id: Some("run-1"),
        call_id: "atomic-terminal",
        invocation: &invocation,
    };
    let result = ToolResult::success_json(serde_json::json!({"opaque":"signed🙂","max":u64::MAX}));
    let before = count_rows(
        &database,
        "SELECT COUNT(*) FROM echo_product_tool_execution",
    )?;
    database.transaction_blocking(None, |connection| {
        connection.execute_batch(
            "CREATE TRIGGER refuse_terminal_result BEFORE UPDATE ON echo_product_tool_execution WHEN NEW.status != 'running' BEGIN SELECT RAISE(ABORT, 'terminal result injected failure'); END;"
        ).map_err(sqlite_failure)
    })?;
    assert!(
        repository
            .save_terminal_result(&database, start(), &result, true)
            .is_err()
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        before,
        "a failed first terminal write must not leave a synthetic Running row"
    );
    assert_eq!(
        count_rows(&database, "SELECT COUNT(*) FROM echo_agent_content_blob")?,
        0,
        "failed terminal write must roll back invocation and result content"
    );
    database.transaction_blocking(None, |connection| {
        connection
            .execute_batch("DROP TRIGGER refuse_terminal_result")
            .map_err(sqlite_failure)
    })?;
    let saved = repository.save_terminal_result(&database, start(), &result, true)?;
    assert_eq!(saved.summary.status, ToolExecutionStatus::Succeeded);
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        1
    );
    let detail = repository.detail_manifest(STANDALONE_WORKSPACE, &saved.summary.detail_ref)?;
    assert_eq!(
        serde_json::to_value(detail.result)?,
        serde_json::to_value(Some(result))?
    );
    Ok(())
}

#[test]
fn stream_capture_failures_preserve_committed_chunks_and_the_true_terminal_result()
-> Result<(), Box<dyn std::error::Error>> {
    for chunk_write_failed in [false, true] {
        let temp = tempfile::tempdir()?;
        let repository = ToolExecutionRepository::open(temp.path().join("tools"))?;
        let database = repository.database()?.clone();
        let invocation = invocation("shell", serde_json::json!({"command":"actual effect"}));
        let owner = chat_owner();
        let start = || ToolExecutionStart {
            workspace_id: STANDALONE_WORKSPACE,
            owner: owner.clone(),
            conversation_id: Some("conversation-1"),
            run_id: None,
            call_id: "partial-stream",
            invocation: &invocation,
        };
        repository.admit_tool_start(&database, start(), |_| Ok(()))?;
        let mut committed = String::new();
        for index in 0..STREAM_BATCH_CHUNKS {
            let text = format!("committed-{index}🙂");
            repository.project_stream(
                STANDALONE_WORKSPACE,
                &owner,
                "partial-stream",
                ToolExecutionDetailChannel::Stderr,
                &text,
            )?;
            committed.push_str(&text);
        }
        database.transaction_blocking(None, |connection| {
            connection.execute_batch("CREATE TRIGGER refuse_stream BEFORE INSERT ON echo_exec_output_chunk WHEN NEW.stream_id='stream' BEGIN SELECT RAISE(ABORT, 'stream write injected failure'); END;")
                .map_err(sqlite_failure)
        })?;
        let tail = if chunk_write_failed {
            STREAM_BATCH_CHUNKS
        } else {
            1
        };
        for index in 0..tail {
            let written = repository.project_stream(
                STANDALONE_WORKSPACE,
                &owner,
                "partial-stream",
                ToolExecutionDetailChannel::Stdout,
                "uncommitted tail",
            );
            assert_eq!(written.is_err(), chunk_write_failed && index + 1 == tail);
        }
        let actual = if chunk_write_failed {
            ToolResult::failure(ToolFailureCategory::Permanent, "actual process failure")
        } else {
            ToolResult::success("actual process success")
        };
        let saved =
            repository.save_terminal_result(&database, start(), &actual, !chunk_write_failed)?;
        assert_eq!(saved.summary.status, ToolExecutionStatus::from(&actual));
        let mut stored = repository
            .detail_manifest(STANDALONE_WORKSPACE, &saved.summary.detail_ref)?
            .result
            .ok_or("terminal result missing")?;
        assert_eq!(
            stored.metadata.remove("stream_capture_complete").as_deref(),
            Some("false")
        );
        assert_eq!(
            serde_json::to_value(stored)?,
            serde_json::to_value(&actual)?
        );
        assert!(!actual.metadata.contains_key("stream_capture_complete"));
        repository.observe_result(STANDALONE_WORKSPACE, &owner, "partial-stream", &actual)?;
        let mut changed = actual.clone();
        changed.output.push_str("forged notification");
        assert!(
            repository
                .observe_result(STANDALONE_WORKSPACE, &owner, "partial-stream", &changed)
                .is_err()
        );
        let mut cursor = None;
        let mut body = String::new();
        loop {
            let page = repository.read_output(
                STANDALONE_WORKSPACE,
                &saved.summary.detail_ref,
                cursor.as_deref(),
                64,
            )?;
            for chunk in page.chunks {
                assert_eq!(chunk.channel, ToolExecutionDetailChannel::Stderr);
                body.push_str(&chunk.text);
            }
            if page.complete {
                break;
            }
            cursor = page.next_cursor;
            assert!(cursor.is_some());
        }
        assert_eq!(
            body, committed,
            "committed prefix survives; failed pending batches are not advertised as complete capture"
        );
        assert_eq!(
            count_rows(
                &database,
                "SELECT COUNT(*) FROM echo_exec_output_chunk WHERE stream_id='stream'"
            )?,
            i64::try_from(STREAM_BATCH_CHUNKS)?
        );
        assert!(repository.output().pending_ids().next().is_none());
    }
    Ok(())
}

#[derive(Clone)]
struct ExactPackageArtifactResolver {
    original: PathBuf,
    restored: PathBuf,
    byte_length: u64,
    sha256: String,
}

impl crate::api::application_backup::VerifiedApplicationFileResolver
    for ExactPackageArtifactResolver
{
    fn resolve(
        &self,
        kind: crate::api::application_backup::ManagedFileKind,
        original_path: &Path,
        byte_length: u64,
        sha256: &str,
    ) -> Result<
        Option<crate::api::application_backup::VerifiedManagedFile>,
        crate::api::application_backup::ApplicationBackupError,
    > {
        if kind != crate::api::application_backup::ManagedFileKind::ToolOutput
            || original_path != self.original
            || byte_length != self.byte_length
            || sha256 != self.sha256
        {
            return Ok(None);
        }
        Ok(Some(crate::api::application_backup::VerifiedManagedFile {
            root: self
                .restored
                .parent()
                .ok_or_else(|| anyhow::anyhow!("fake verified package path has no root"))?
                .to_path_buf(),
            path: self.restored.clone(),
            byte_length: self.byte_length,
            sha256: self.sha256.clone(),
        }))
    }

    fn resolve_declared(
        &self,
        _: crate::api::application_backup::ManagedFileKind,
        _: &Path,
    ) -> Result<
        Option<crate::api::application_backup::VerifiedManagedFile>,
        crate::api::application_backup::ApplicationBackupError,
    > {
        Ok(None)
    }

    fn resolve_artifact_reference(
        &self,
        original_path: &Path,
        expected_sha256: Option<&str>,
    ) -> Result<
        Option<crate::api::application_backup::VerifiedManagedFile>,
        crate::api::application_backup::ApplicationBackupError,
    > {
        if original_path != self.original
            || expected_sha256.is_some_and(|value| value != self.sha256)
        {
            return Ok(None);
        }
        Ok(Some(crate::api::application_backup::VerifiedManagedFile {
            root: self
                .restored
                .parent()
                .ok_or_else(|| anyhow::anyhow!("fake verified package path has no root"))?
                .to_path_buf(),
            path: self.restored.clone(),
            byte_length: self.byte_length,
            sha256: self.sha256.clone(),
        }))
    }
}

#[test]
fn verified_package_reader_pages_saved_artifact_when_original_source_is_unavailable()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let restored_root = temp.path().join("application-backup/files/tool-output");
    fs::create_dir_all(&restored_root)?;
    let body = "restored tool output🙂".repeat(16);
    let restored_path = restored_root.join("output.log");
    fs::write(&restored_path, &body)?;
    let original_path = temp.path().join("unavailable-source/output.log");
    assert!(!original_path.exists());
    let artifact = echo_agent::tools::artifact::ToolOutputArtifactRef {
        path: original_path.clone(),
        artifact_bytes: u64::try_from(body.len())?,
        payload_bytes: u64::try_from(body.len())?,
        sha256: hex::encode(sha2::Sha256::digest(body.as_bytes())),
        retention: "conversation_or_30d".into(),
    };
    let repository = ToolExecutionRepository::open(temp.path().join("tool-db"))?;
    let owner = chat_owner();
    let start = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "restored-artifact",
        &invocation("shell", serde_json::json!({"command":"build"})),
    )?;
    let mut result = ToolResult::success("[artifact] tool result");
    result.artifact = Some(artifact.clone());
    repository.project_finish("workspace-1", &owner, "restored-artifact", &result)?;

    assert!(matches!(
        repository.read_output("workspace-1", &start.summary.detail_ref, None, 8),
        Err(ToolExecutionError::ArtifactRootUnavailable(_))
    ));
    let resolver = ExactPackageArtifactResolver {
        original: original_path,
        restored: restored_path,
        byte_length: artifact.artifact_bytes,
        sha256: artifact.sha256.clone(),
    };
    let mut missing_package_mapping = resolver.clone();
    missing_package_mapping.original = temp.path().join("another-source/output.log");
    assert!(matches!(
        repository.read_output_with_resolver(
            "workspace-1",
            &start.summary.detail_ref,
            None,
            8,
            Some(&missing_package_mapping),
        ),
        Err(ToolExecutionError::ArtifactRestore(_))
    ));
    let mut collected = String::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = repository.read_output_with_resolver(
            "workspace-1",
            &start.summary.detail_ref,
            cursor.as_deref(),
            8,
            Some(&resolver),
        )?;
        for chunk in page.chunks {
            collected.push_str(&chunk.text);
        }
        if page.complete {
            break;
        }
        cursor = page.next_cursor;
        assert!(
            cursor.is_some(),
            "unfinished restored page must return a cursor"
        );
    }
    assert_eq!(collected, body);
    assert_eq!(
        serde_json::to_value(
            repository
                .detail_manifest("workspace-1", &start.summary.detail_ref)?
                .result
        )?,
        serde_json::to_value(Some(result))?,
        "package reads must not rewrite the canonical database reference"
    );
    Ok(())
}

#[test]
fn unavailable_store_fails_closed_instead_of_falling_back_to_files() {
    let repository = ToolExecutionRepository {
        database: None,
        unavailable: Some("no owner".to_string()),
        shared: Arc::new(SharedRepositoryState::default()),
        writer: Mutex::new(None),
        artifact_configs: Mutex::new(Vec::new()),
    };
    let error = repository
        .project_start(
            "workspace-1",
            chat_owner(),
            None,
            None,
            "call",
            &invocation("shell", serde_json::json!({})),
        )
        .err();
    assert!(matches!(error, Some(ToolExecutionError::Sqlite(_))));
    assert!(
        repository
            .summary_for("workspace-1", &chat_owner(), "call")
            .is_none()
    );
}

#[test]
fn summary_reads_never_hydrate_or_substitute_the_detail_body()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    let body = "ORIGINAL-ONLY-BODY: 中文🙂\r\n".repeat(512);
    let started = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "call-summary-only",
        &invocation("shell", serde_json::json!({"command": "echo body"})),
    )?;
    repository.project_finish(
        "workspace-1",
        &owner,
        "call-summary-only",
        &ToolResult::success(body.clone()),
    )?;
    let detail_ref = started.summary.detail_ref.clone();
    // 先确认正文确实可读（chunk 行在场）。
    let first_page =
        repository.read_output("workspace-1", &detail_ref, None, DEFAULT_DETAIL_PAGE_BYTES)?;
    assert!(first_page.complete);
    assert_eq!(
        first_page
            .chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect::<String>(),
        body
    );
    // 只删 output 正文行，保留 head / invocation / envelope。
    let deleted = database.transaction_blocking(None, |transaction| {
        transaction
            .execute(
                "DELETE FROM echo_exec_output_chunk WHERE execution_id=?1 AND stream_id='output'",
                [&detail_ref],
            )
            .map_err(|error| ReactError::Other(error.to_string()))
    })?;
    assert!(deleted > 0, "fixture produced no output chunk rows");

    // 摘要与 display 只读 head：仍可读，且不携带正文。
    let summary = repository
        .checked_summary_for("workspace-1", &owner, "call-summary-only")?
        .ok_or("head-only summary disappeared")?;
    assert_eq!(summary.detail_ref, detail_ref);
    assert_eq!(summary.status, ToolExecutionStatus::Succeeded);
    assert_eq!(
        summary.args_preview,
        preview_args(&serde_json::json!({"command": "echo body"}))
    );
    let listed = repository.checked_summaries_for_conversation("workspace-1", "conversation-1")?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].detail_ref, detail_ref);
    let summary_json = serde_json::to_string(&summary)?;
    assert!(!summary_json.contains("ORIGINAL-ONLY-BODY"));
    assert!(!summary_json.contains("中文🙂"));
    let display = repository.display_manifest("workspace-1", &detail_ref)?;
    assert_eq!(display.status, ToolExecutionStatus::Succeeded);
    assert_eq!(display.id, detail_ref);

    // 正文读必须失败，且不回退到摘要/预览。
    assert!(
        repository
            .read_output("workspace-1", &detail_ref, None, DEFAULT_DETAIL_PAGE_BYTES)
            .is_err()
    );
    assert!(
        repository
            .detail_manifest("workspace-1", &detail_ref)
            .is_err()
    );
    Ok(())
}

#[test]
fn observation_reads_cannot_create_or_complete_a_tool_execution()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = workspace_database(&temp.path().join("state.sqlite"))?;
    let repository = ToolExecutionRepository::from_database(database.clone())?;
    let owner = chat_owner();
    let call_invocation = invocation("shell", serde_json::json!({"command": "true"}));
    fn start<'a>(
        owner: &'a ToolExecutionOwner,
        invocation: &'a ToolInvocation,
        call_id: &'a str,
    ) -> ToolExecutionStart<'a> {
        ToolExecutionStart {
            workspace_id: "workspace-1",
            owner: owner.clone(),
            conversation_id: Some("conversation-1"),
            run_id: Some("run-1"),
            call_id,
            invocation,
        }
    }

    // 无行：观察起点不创建；观察终态也不能创建。
    assert!(
        repository
            .observe_start(start(&owner, &call_invocation, "observed-only"))?
            .is_none()
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        0
    );
    assert!(
        repository
            .observe_result(
                "workspace-1",
                &owner,
                "observed-only",
                &ToolResult::success("observed")
            )
            .is_err()
    );
    assert_eq!(
        count_rows(
            &database,
            "SELECT COUNT(*) FROM echo_product_tool_execution"
        )?,
        0
    );

    // 真实 owner 写 Running 后，观察只读回 summary，不写终态。
    let started = repository.project_start(
        "workspace-1",
        owner.clone(),
        Some("conversation-1"),
        Some("run-1"),
        "observed-running",
        &call_invocation,
    )?;
    let observed = repository.observe_start(start(&owner, &call_invocation, "observed-running"))?;
    assert_eq!(
        observed.as_ref().map(|summary| summary.detail_ref.clone()),
        Some(started.summary.detail_ref.clone())
    );
    assert!(
        repository
            .observe_result(
                "workspace-1",
                &owner,
                "observed-running",
                &ToolResult::success("premature")
            )
            .is_err()
    );
    let still = repository
        .checked_summary_for("workspace-1", &owner, "observed-running")?
        .ok_or("running summary disappeared")?;
    assert_eq!(still.status, ToolExecutionStatus::Running);
    assert!(
        repository
            .settled_for_owner("workspace-1", &owner)?
            .is_empty()
    );
    let still = repository
        .checked_summary_for("workspace-1", &owner, "observed-running")?
        .ok_or("running summary disappeared after observation")?;
    assert_eq!(still.status, ToolExecutionStatus::Running);

    // 真实 project_finish 才写终态；之后观察不回归、不重写。
    let result = ToolResult::success("real result");
    let finished = repository.project_finish("workspace-1", &owner, "observed-running", &result)?;
    assert_eq!(finished.summary.status, ToolExecutionStatus::Succeeded);
    assert!(
        repository
            .observe_start(start(&owner, &call_invocation, "observed-running"))?
            .is_none()
    );
    let observed_result =
        repository.observe_result("workspace-1", &owner, "observed-running", &result)?;
    assert_eq!(observed_result.status, ToolExecutionStatus::Succeeded);
    assert_eq!(observed_result.detail_ref, started.summary.detail_ref);
    assert!(
        repository
            .observe_result(
                "workspace-1",
                &owner,
                "observed-running",
                &ToolResult::success("different")
            )
            .is_err()
    );
    let after = repository
        .checked_summary_for("workspace-1", &owner, "observed-running")?
        .ok_or("terminal summary disappeared")?;
    assert_eq!(after.status, ToolExecutionStatus::Succeeded);
    let detail = repository.detail_manifest("workspace-1", &started.summary.detail_ref)?;
    assert_eq!(
        detail.result.as_ref().map(|result| result.output.as_str()),
        Some("real result")
    );
    Ok(())
}
