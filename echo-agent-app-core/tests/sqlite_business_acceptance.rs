//! 新格式 SQLite 的独立 headless 生产装配验收。
//!
//! 显式 ignored 是因为该用例要求调用者提供尚不存在的隔离数据根，并把
//! EKO_DATA_DIR 指向其 user/。不访问 GUI、真实 Provider 或已有用户数据。

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use echo_agent::{
    agent::{AgentHandle, AssistantMessageBlock, AssistantPhase, ToolInvocation},
    evolution::ReviewConfig,
    llm::types::{ContentPart, FunctionCall, Message, MessageContent, ToolCall},
    memory::{
        self, ConversationStore, MemoryMeta, MemorySource, MemoryType, NewConversation,
        PersistenceCallContext, Store, StoreHistoryContentRequest, StoreHistoryField,
        StoreHistoryPageRequest, StoreHistoryPartPageRequest, StoreHistoryToolCallPageRequest,
    },
    scheduler::{
        CronTask, ScheduleConfig, ScheduleOccurrenceDraft, ScheduleSettlement, ScheduleStore,
    },
    sqlite::SqliteDatabase,
    state::{AgentCheckpoint, RuntimeStateStore},
    tools::artifact::{ToolOutputArtifactIdentity, ToolOutputArtifactRef, persist_tool_output},
    trace::{Run, RunEvent, RunStatus, RunStore, SqliteRunStore},
};
use echo_agent_app_core::api::application_backup::inspect_application_snapshot;
use echo_agent_app_core::api::{
    AppState,
    agent_router::{AgentAddress, AgentMessage},
    chat_driver::ChatDriverEvent,
    config::{ConfiguredModel, EkoConfig, ModelProviderConfig},
    conversation_input::{ConversationInputAddress, ConversationInputPayload},
    evolution::{
        EvidenceCandidateDraft, EvidenceKind, EvidenceRef, EvidenceSource, EvolutionStore,
        ReviewIntegration,
    },
    hitl::HitlDispatcher,
    infra::{self, AgentCreateParams},
    mcp_config_runtime::McpConfigRuntime,
    product_data_io::ProductDataIoService,
    scheduler::open_business_schedule_store,
    side_conversation::{SideConversationCreateRequest, SideConversationService},
    tasks::task_runtime::{AttendedMode, DomainProfile, TaskRuntimeStore},
    tool_execution::{
        ToolExecutionDetailChannel, ToolExecutionMetadataPart, ToolExecutionOwner,
        ToolExecutionRepository,
    },
    workspace::WorkspaceId,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn fresh_root() -> Result<PathBuf> {
    let root = PathBuf::from(
        std::env::var("ECHO_SQLITE_ACCEPTANCE_ROOT")
            .context("explicit ECHO_SQLITE_ACCEPTANCE_ROOT is required")?,
    );
    ensure!(root.is_absolute(), "acceptance root must be absolute");
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("workspace root")?;
    ensure!(
        root.starts_with(repository.join(".echo-semantic/local")),
        "new root must be inside workspace evidence directory"
    );
    ensure!(
        !root.exists(),
        "acceptance root must not exist; preserve every earlier run"
    );
    let expected_user = root.join("user");
    ensure!(
        std::env::var_os("EKO_DATA_DIR").map(PathBuf::from).as_ref() == Some(&expected_user),
        "EKO_DATA_DIR must name exactly the fresh root's user directory"
    );
    fs::create_dir_all(&expected_user)?;
    Ok(root)
}

#[cfg(target_os = "macos")]
fn make_backup_acl_inheritable(path: &Path) -> Result<()> {
    let status = std::process::Command::new("/bin/chmod")
        .args([
            "+a",
            "everyone allow list,search,readattr,file_inherit,directory_inherit",
        ])
        .arg(path)
        .status()?;
    ensure!(status.success(), "failed to configure inherited ACL");
    Ok(())
}

#[cfg(target_os = "macos")]
fn assert_no_backup_acl(path: &Path) -> Result<()> {
    let output = std::process::Command::new("/bin/ls")
        .arg("-led")
        .arg(path)
        .output()?;
    ensure!(output.status.success(), "failed to inspect backup ACL");
    ensure!(
        String::from_utf8_lossy(&output.stdout).lines().count() == 1,
        "backup path inherited an ACL"
    );
    Ok(())
}

fn config() -> EkoConfig {
    let mut config = EkoConfig::default();
    config.agent.name = "sqlite-acceptance".to_string();
    config.model_providers.insert(
        "synthetic".to_string(),
        ModelProviderConfig {
            name: "Synthetic no-network provider".to_string(),
            base_url: Some("http://127.0.0.1:9/v1".to_string()),
            requires_api_key: false,
            ..Default::default()
        },
    );
    config.configured_models.push(ConfiguredModel {
        id: "synthetic-model".to_string(),
        display_name: "Synthetic".to_string(),
        provider: "synthetic".to_string(),
        model: "synthetic".to_string(),
        ..Default::default()
    });
    config
}

fn database(store: &dyn ConversationStore) -> Result<SqliteDatabase> {
    memory::SqliteConversationTransaction::for_store(store)
        .map(|participant| participant.database().clone())
        .context("factory did not return a SQLite participant")
}

fn conversation(id: &str) -> NewConversation {
    NewConversation {
        conversation_id: id.to_string(),
        user_id: "synthetic-only".to_string(),
        agent_type: None,
        title: Some(id.to_string()),
    }
}

fn error(error: impl std::fmt::Display) -> echo_agent::error::ReactError {
    echo_agent::error::ReactError::Other(error.to_string())
}

fn inventory(root: &Path) -> Result<Vec<Value>> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            ensure!(!kind.is_symlink(), "unexpected symlink in isolated root");
            if kind.is_dir() {
                pending.push(entry.path());
                continue;
            }
            if kind.is_file() {
                let path = entry.path();
                let relative = path.strip_prefix(root)?.to_string_lossy().to_string();
                let name = entry.file_name().to_string_lossy().to_string();
                ensure!(
                    !name.ends_with(".jsonl"),
                    "internal JSONL produced: {relative}"
                );
                ensure!(
                    ![
                        "store.json",
                        "curator-state.json",
                        "target.json",
                        "plan.json",
                        "run-state.json",
                        "history-cursor.json"
                    ]
                    .contains(&name.as_str())
                        && !name.ends_with(".checkpoint.json"),
                    "file business authority produced: {relative}"
                );
                files.push(json!({"path": relative, "bytes":entry.metadata()?.len()}));
            }
        }
    }
    files.sort_by_key(|row| {
        row.get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    });
    Ok(files)
}

fn sql_counts(database: &SqliteDatabase) -> Result<Value> {
    database
        .read_blocking(None, sql_counts_on)
        .map_err(Into::into)
}

/// Exact per-table counts, retired-graph absence and foreign-key integrity of
/// one connection. Shared by the live owner and the read-only package checker so
/// both inspect the snapshot under the same strict rules.
fn sql_counts_on(
    connection: &echo_agent::sqlite::rusqlite::Connection,
) -> echo_agent::error::Result<Value> {
    let mut names = connection.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name").map_err(error)?;
    let names = names
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(error)?;
    let mut counts = serde_json::Map::new();
    for name in names {
        if !["echo_agent_", "echo_product_", "echo_exec_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            return Err(error(format!("unprefixed table {name}")));
        }
        if name.starts_with("echo_agent_journal_") {
            return Err(error(format!("generic journal table in Echo core {name}")));
        }
        if [
            "echo_agent_plan_task",
            "echo_agent_task_dependency",
            "echo_agent_subagent_run",
        ]
        .contains(&name.as_str())
        {
            return Err(error(format!(
                "retired application graph table in Echo core {name}"
            )));
        }
        let escaped = name.replace('"', "\"\"");
        let count: i64 = connection
            .query_row(&format!("SELECT count(*) FROM \"{escaped}\""), [], |row| {
                row.get(0)
            })
            .map_err(error)?;
        counts.insert(name, json!(count));
    }
    for required in [
        "echo_product_task_run",
        "echo_product_task_goal",
        "echo_product_task_todo",
        "echo_product_task_record",
        "echo_product_task_operation_receipt",
        "echo_product_notification_obligation",
        "echo_product_notification_attempt",
        "echo_product_schedule",
        "echo_product_occurrence",
        "echo_product_chat_turn",
        "echo_product_chat_projection",
        "echo_product_tool_execution",
        "echo_product_review_candidate",
        "echo_exec_execution",
        "echo_exec_lease",
        "echo_exec_tool_call",
        "echo_exec_command_cell",
        "echo_exec_output_chunk",
    ] {
        if !counts.contains_key(required) {
            return Err(error(format!("missing current table {required}")));
        }
    }
    if counts["echo_product_task_goal"] != counts["echo_product_task_run"] {
        return Err(error("missing Goal for current Run"));
    }
    for table in ["echo_product_task_run", "echo_product_task_record"] {
        let mut query = connection
            .prepare(&format!("PRAGMA table_info({table})"))
            .map_err(error)?;
        let columns = query
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(error)?;
        if columns.iter().any(|name| {
            matches!(
                name.as_str(),
                "plan_revision" | "task_id" | "subagent_run_id"
            )
        }) {
            return Err(error("retired graph column in current runtime schema"));
        }
    }
    let graph_records:i64=connection.query_row("SELECT COUNT(*) FROM echo_product_task_record WHERE record_kind IN ('plan','plan_head','plan_task','task_dependency','subagent_run','task_claim','attempt_snapshot')",[],|row|row.get(0)).map_err(error)?;
    if graph_records != 0 {
        return Err(error("retired graph current records in runtime authority"));
    }
    let violation = connection
        .prepare("PRAGMA foreign_key_check")
        .map_err(error)?
        .query([])
        .map_err(error)?
        .next()
        .map_err(error)?
        .is_some();
    if violation {
        return Err(error("foreign key check failed"));
    }
    Ok(Value::Object(counts))
}

/// Inspect an immutable published package without changing one byte of it.
///
/// The snapshot keeps its WAL journal mode, so an ordinary read/write open would
/// merge journals and rewrite the header the package manifest digests; even a
/// plain `mode=ro` open creates `-shm`/`-wal` sidecars inside the package. The
/// acceptance fixture therefore reads the published bytes with a read-only
/// `immutable` connection, which takes no locks and creates no sidecars.
fn inspect_published_package(path: &Path) -> Result<(Value, Value)> {
    let text = path
        .to_str()
        .context("published package path is not UTF-8")?;
    let uri = format!("file:{text}?immutable=1");
    let connection = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
        uri,
        echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_URI
            | echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let counts = sql_counts_on(&connection)?;
    let schema = schema_inventory(&connection)?;
    Ok((counts, schema))
}

/// Every published package file by relative path, size and SHA-256, so a reader
/// can prove the package neither changed nor gained journal/lease sidecars.
fn package_fingerprint(root: &Path) -> Result<Value> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            ensure!(!kind.is_symlink(), "published package contains a symlink");
            if kind.is_dir() {
                pending.push(entry.path());
                continue;
            }
            let path = entry.path();
            files.push(json!({
                "path": path.strip_prefix(root)?.to_string_lossy(),
                "bytes": entry.metadata()?.len(),
                "sha256": file_sha256(&path)?,
            }));
        }
    }
    files.sort_by(|left, right| left["path"].as_str().cmp(&right["path"].as_str()));
    Ok(Value::Array(files))
}

/// Per-table differences between two exact count maps, in table order.
fn count_differences(before: &Value, after: &Value) -> Value {
    let empty = serde_json::Map::new();
    let before = before.as_object().map_or(&empty, |object| object);
    let after = after.as_object().map_or(&empty, |object| object);
    let mut names = before
        .keys()
        .chain(after.keys())
        .cloned()
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    Value::Array(
        names
            .into_iter()
            .filter_map(|name| {
                let left = before.get(&name);
                let right = after.get(&name);
                (left != right).then(|| json!({"table":name,"before":left,"after":right}))
            })
            .collect(),
    )
}

fn source_snapshot() -> Result<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("workspace source root")?;
    let mut paths = Vec::new();
    // Ask each real Git repository for tracked and nonignored new inputs. This
    // covers every workspace crate (including build.rs/examples/tests), Cargo
    // manifests/locks, toolchain and .cargo configuration, not selected src dirs.
    for repository in ["echo-agent", "echo-agent-cli"] {
        let output = std::process::Command::new("git")
            .args([
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ])
            .current_dir(root.join(repository))
            .output()?;
        ensure!(
            output.status.success(),
            "cannot enumerate actual Rust/Cargo source inputs"
        );
        for name in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
        {
            let relative = PathBuf::from(String::from_utf8(name.to_vec())?);
            let filename = relative
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if relative
                .extension()
                .is_some_and(|extension| extension == "rs")
                || matches!(
                    filename,
                    "Cargo.toml" | "Cargo.lock" | "rust-toolchain" | "rust-toolchain.toml"
                )
                || relative
                    .components()
                    .any(|part| part.as_os_str() == ".cargo")
            {
                let path = root.join(repository).join(relative);
                if path.is_file() {
                    paths.push(path);
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    ensure!(!paths.is_empty(), "Rust/Cargo input inventory is empty");
    let mut hasher = Sha256::new();
    for path in paths {
        let name = path.strip_prefix(root)?.to_string_lossy();
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update(Sha256::digest(fs::read(path)?));
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn verify_bounded_tool_display(
    repository: &ToolExecutionRepository,
    scope: &str,
    detail: &str,
) -> Result<Value> {
    let display = repository.display_manifest(scope, detail)?;
    ensure!(
        display.invocation.is_none() && display.canonical_invocation_json.is_none(),
        "large canonical invocation leaked into display"
    );
    ensure!(
        display
            .invocation_ref
            .as_ref()
            .is_some_and(|reference| reference.byte_length > 4_096),
        "large invocation not explicitly deferred"
    );
    let result = display
        .result
        .as_ref()
        .context("large terminal display result")?;
    ensure!(
        result.canonical_result_deferred
            && result.data_present
            && result.data_deferred
            && result.data_json.is_none(),
        "large structured result was hidden or inlined"
    );
    ensure!(
        result.metadata_deferred && result.metadata.is_none(),
        "large metadata envelope leaked into display"
    );
    ensure!(
        serde_json::to_vec(&display)?.len() < 16_384,
        "display payload exceeded bounded metadata budget"
    );
    let mut facts = serde_json::Map::new();
    for (name, part) in [
        ("invocation", ToolExecutionMetadataPart::Invocation),
        ("envelope", ToolExecutionMetadataPart::ResultEnvelope),
        ("data", ToolExecutionMetadataPart::ResultData),
    ] {
        let first = repository.read_metadata(scope, detail, part, None, 4_096)?;
        let repeated = repository.read_metadata(scope, detail, part, None, 4_096)?;
        ensure!(
            first == repeated,
            "same immutable tool metadata cursor changed on reread"
        );
        ensure!(
            !first.complete,
            "large metadata first page must report partial, not fake empty/complete"
        );
        let mut cursor = None;
        let mut text = String::new();
        let mut pages = 0usize;
        loop {
            let page = repository.read_metadata(scope, detail, part, cursor.as_deref(), 4_096)?;
            ensure!(
                page.chunks
                    .iter()
                    .map(|chunk| chunk.text.len())
                    .sum::<usize>()
                    <= 4_096,
                "tool metadata page exceeded byte budget"
            );
            for chunk in page.chunks {
                text.push_str(&chunk.text);
            }
            pages = pages.saturating_add(1);
            if page.complete {
                ensure!(
                    page.next_cursor.is_none(),
                    "terminal tool metadata retained a next cursor"
                );
                break;
            }
            let next = page
                .next_cursor
                .context("partial tool metadata has no continuation")?;
            ensure!(
                cursor.as_ref() != Some(&next),
                "tool metadata cursor did not advance"
            );
            cursor = Some(next);
        }
        let value: Value = serde_json::from_str(&text)?;
        if name == "invocation" {
            ensure!(
                value.pointer("/args/unsigned").and_then(Value::as_u64) == Some(u64::MAX),
                "invocation unsigned integer lost precision"
            );
        }
        if name == "data" {
            ensure!(
                value.get("unsigned").and_then(Value::as_u64) == Some(u64::MAX),
                "result unsigned integer lost precision"
            );
        }
        facts.insert(name.to_string(),json!({"bytes":text.len(),"sha256":hex::encode(Sha256::digest(text.as_bytes())),"pages":pages}));
    }
    Ok(Value::Object(facts))
}

async fn verify_trace_pages(store: &dyn RunStore) -> Result<Value> {
    let header = store
        .load_trace_header("acceptance-trace")
        .await?
        .context("Trace selected header")?;
    ensure!(
        header.snapshot.event_count == 2,
        "Trace current event count changed"
    );
    let roster = store
        .list_trace_headers_page("acceptance-run", None, 1)
        .await?;
    ensure!(
        roster.items.len() == 1 && roster.complete,
        "bounded selected Trace roster differs"
    );
    let first = store
        .read_event_page(&header.snapshot, None, 1, 1_024)
        .await?;
    let repeated = store
        .read_event_page(&header.snapshot, None, 1, 1_024)
        .await?;
    ensure!(
        serde_json::to_value(&first)? == serde_json::to_value(repeated)?,
        "Trace same cursor reread changed"
    );
    ensure!(
        first.items.len() == 1 && !first.complete && first.next_cursor.is_some(),
        "Trace page did not expose a real continuation"
    );
    let page = store
        .read_event_page(&header.snapshot, first.next_cursor.as_deref(), 1, 1_024)
        .await?;
    let item = page.items.first().context("Trace large event descriptor")?;
    ensure!(
        page.complete && page.items.len() == 1 && item.canonical_json.is_none(),
        "large Trace event was inlined or replaced by fake empty"
    );
    ensure!(
        item.content_ref.byte_length > 1_024,
        "Trace large content reference missing byte length"
    );
    let first_part = store
        .read_event_content(&item.content_ref, 0, 4_096)
        .await?;
    let repeated_part = store
        .read_event_content(&item.content_ref, 0, 4_096)
        .await?;
    ensure!(
        serde_json::to_value(&first_part)? == serde_json::to_value(repeated_part)?,
        "Trace same immutable range changed on reread"
    );
    ensure!(
        !first_part.complete && first_part.next_offset.is_some(),
        "large Trace content falsely complete"
    );
    let mut bytes = Vec::new();
    let mut offset = 0u64;
    let mut chunks = 0usize;
    loop {
        let part = store
            .read_event_content(&item.content_ref, offset, 4_096)
            .await?;
        ensure!(
            part.bytes.len() <= 4_096,
            "Trace content range exceeded budget"
        );
        bytes.extend(part.bytes);
        chunks = chunks.saturating_add(1);
        if let Some(next) = part.next_offset {
            ensure!(next > offset, "Trace range did not advance");
            offset = next;
        } else {
            ensure!(part.complete, "Trace range ended without complete");
            break;
        }
    }
    ensure!(
        hex::encode(Sha256::digest(&bytes)) == item.content_ref.sha256,
        "Trace content ref hash mismatch"
    );
    let canonical: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        canonical.pointer("/args/unsigned").and_then(Value::as_u64) == Some(u64::MAX),
        "Trace large unsigned integer lost precision"
    );
    let wire = serde_json::to_value(&item.content_ref)?;
    ensure!(
        wire.get("position").and_then(Value::as_str) == Some(item.position.to_string().as_str()),
        "Trace position is not exact decimal-string wire"
    );
    Ok(
        json!({"event_count":"2","large_event_sha256":item.content_ref.sha256,"large_event_bytes":bytes.len(),"bounded_content_chunks":chunks,"large_unsigned_decimal":u64::MAX.to_string()}),
    )
}

async fn seed_and_verify_native(
    conversations: &dyn ConversationStore,
    runtime: &dyn RuntimeStateStore,
    database: &SqliteDatabase,
) -> Result<Value> {
    let original_arguments = format!(
        "{{ \"unsigned\" : {}, \"argument\" : \"{}\" }}",
        u64::MAX,
        "参数原文🧪".repeat(8_192)
    );
    let mut assistant = Message::assistant("native canonical assistant".to_string());
    assistant.content = MessageContent::Parts(vec![ContentPart::Text {
        text: "共享Parts正文中文🧪".repeat(128),
    }]);
    assistant.tool_calls = Some(vec![ToolCall {
        provider_source: None,
        id: "native-call".to_string(),
        call_type: "function".to_string(),
        function: FunctionCall {
            name: "synthetic_large".to_string(),
            arguments: original_arguments.clone(),
        },
    }]);
    let blocks = vec![
        AssistantMessageBlock {
            provider_source: None,
            block_id: "native-block".to_string(),
            request_id: "native-request".to_string(),
            sequence: u64::MAX - 1,
            phase: AssistantPhase::Commentary,
            delta: "原始块一🧪".to_string(),
            complete: false,
            provider: Some("synthetic".to_string()),
            reasoning: None,
        },
        AssistantMessageBlock {
            provider_source: None,
            block_id: "native-block".to_string(),
            request_id: "native-request".to_string(),
            sequence: u64::MAX,
            phase: AssistantPhase::Commentary,
            delta: "原始块二🧪".to_string(),
            complete: true,
            provider: Some("synthetic".to_string()),
            reasoning: None,
        },
    ];
    assistant.assistant_blocks = Some(blocks.clone());
    assistant.approved_assistant_blocks = Some(blocks);
    let messages = vec![
        Message::user_multimodal(vec![
            ContentPart::Text {
                text: "native request".to_string(),
            },
            ContentPart::File {
                name: "opaque-fixture.txt".to_string(),
                content: "YWJj".repeat(8_192),
            },
        ]),
        assistant,
        // A canonical checkpoint is a completed tool exchange, even in this
        // explicitly manual native serialization matrix. It must retain the
        // real pairing contract rather than suppressing its missing-result guard.
        Message::tool_result(
            "native-call".to_string(),
            "synthetic_large".to_string(),
            "synthetic native result 中文🧪".to_string(),
        )
        .with_tool_result_is_error(false),
    ];
    conversations
        .create_conversation(conversation("acceptance-native"))
        .await?;
    conversations
        .save_messages(
            "acceptance-native",
            &memory::project_messages("acceptance-native", &messages)?,
        )
        .await?;
    let mut checkpoint = AgentCheckpoint::new("acceptance-native");
    checkpoint.payload = AgentCheckpoint::prepare_payload(messages.clone(), None)?;
    runtime.save_checkpoint(&checkpoint).await?;
    let expected = json!({"typed_messages_sha256":hex::encode(Sha256::digest(serde_json::to_vec(&messages)?)),"tool_arguments_sha256":hex::encode(Sha256::digest(original_arguments.as_bytes())),"tool_arguments_bytes":original_arguments.len()});
    verify_native(conversations, runtime, database, &expected).await?;
    Ok(expected)
}

async fn verify_native(
    conversations: &dyn ConversationStore,
    runtime: &dyn RuntimeStateStore,
    database: &SqliteDatabase,
    expected: &Value,
) -> Result<()> {
    let messages = runtime
        .get_checkpoint("acceptance-native")
        .await?
        .context("native checkpoint")?
        .restore_runtime_payload()?
        .messages;
    ensure!(
        hex::encode(Sha256::digest(serde_json::to_vec(&messages)?))
            == manifest_text(expected, "typed_messages_sha256")?,
        "typed native Parts/raw/approved/tool Args changed"
    );
    let result = messages.last().context("native paired ToolResult")?;
    ensure!(
        messages.len() == 3
            && result.role == echo_agent::llm::types::Role::Tool
            && result.tool_call_id.as_deref() == Some("native-call")
            && result.name.as_deref() == Some("synthetic_large")
            && result.content.as_text_ref() == Some("synthetic native result 中文🧪")
            && result.tool_result_is_error == Some(false),
        "typed native ToolResult pairing identity/name/body/error observation changed"
    );
    let page = conversations
        .get_history_page(
            PersistenceCallContext::with_timeout(Duration::from_secs(30))?,
            StoreHistoryPageRequest {
                conversation_id: "acceptance-native".to_string(),
                snapshot: None,
                before: None,
                limit: 1,
                byte_budget: 4_096,
            },
        )
        .await?;
    ensure!(
        page.messages.len() == 1 && page.has_more,
        "native first page must remain a single ToolResult row with older history"
    );
    let first = page
        .messages
        .first()
        .context("native first-page ToolResult")?;
    ensure!(
        first.role == "tool" && first.content.as_deref() == Some("synthetic native result 中文🧪"),
        "native first-page ToolResult content/role changed"
    );
    let original_snapshot = page.snapshot.snapshot_id.clone();
    let before = page
        .next_before_id
        .clone()
        .context("paired ToolResult page has no earlier native call cursor")?;
    let page = conversations
        .get_history_page(
            PersistenceCallContext::with_timeout(Duration::from_secs(30))?,
            StoreHistoryPageRequest {
                conversation_id: "acceptance-native".to_string(),
                snapshot: Some(original_snapshot.clone()),
                before: Some(before),
                limit: 1,
                byte_budget: 4_096,
            },
        )
        .await?;
    ensure!(
        page.snapshot.snapshot_id == original_snapshot && page.messages.len() == 1,
        "native assistant page changed its frozen source or row budget"
    );
    let info = page
        .message_info
        .values()
        .find(|info| info.tool_calls.is_some())
        .context("native tool-call manifest")?;
    let manifest = info
        .native_manifest
        .as_ref()
        .context("native block manifest")?;
    for view in [manifest.raw.as_ref(), manifest.approved.as_ref()] {
        let view = view.context("raw/approved view was lost")?;
        let parts = conversations
            .get_history_part_page(
                PersistenceCallContext::with_timeout(Duration::from_secs(30))?,
                StoreHistoryPartPageRequest {
                    conversation_id: "acceptance-native".to_string(),
                    snapshot: page.snapshot.snapshot_id.clone(),
                    view_reference: view.reference.clone(),
                    after: None,
                    limit: 2,
                    byte_budget: 8_192,
                },
            )
            .await?;
        let sequences: Vec<_> = parts
            .items
            .iter()
            .map(|part| part.sequence.as_str())
            .collect();
        ensure!(
            sequences
                == [(u64::MAX - 1).to_string(), u64::MAX.to_string()]
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            "native sequence lost u64 precision/order"
        );
    }
    let calls = info.tool_calls.as_ref().context("tool-call manifest")?;
    let calls = conversations
        .get_history_tool_call_page(
            PersistenceCallContext::with_timeout(Duration::from_secs(30))?,
            StoreHistoryToolCallPageRequest {
                conversation_id: "acceptance-native".to_string(),
                snapshot: page.snapshot.snapshot_id.clone(),
                reference: calls.reference.clone(),
                after: None,
                limit: 1,
                byte_budget: 4_096,
            },
        )
        .await?;
    let call = calls.items.first().context("native call header")?;
    ensure!(
        call.arguments_canonical_sha256.is_some(),
        "valid original argument JSON lost canonical proof"
    );
    let reference = match &call.arguments {
        StoreHistoryField::Deferred { reference } => reference,
        _ => anyhow::bail!("large original tool arguments must be deferred"),
    };
    let mut cursor = None;
    let mut original = String::new();
    loop {
        let request = StoreHistoryContentRequest {
            conversation_id: "acceptance-native".to_string(),
            snapshot: page.snapshot.snapshot_id.clone(),
            reference: reference.reference.clone(),
            cursor: cursor.clone(),
            limit: 4_096,
        };
        let chunk = conversations
            .read_history_content(
                PersistenceCallContext::with_timeout(Duration::from_secs(30))?,
                request.clone(),
            )
            .await?;
        let again = conversations
            .read_history_content(
                PersistenceCallContext::with_timeout(Duration::from_secs(30))?,
                request,
            )
            .await?;
        ensure!(
            serde_json::to_value(&chunk)? == serde_json::to_value(again)?,
            "native argument same cursor reread changed"
        );
        ensure!(
            chunk.content.len() <= 4_096,
            "native argument content exceeded budget"
        );
        original.push_str(&chunk.content);
        if chunk.complete {
            break;
        }
        let next = chunk
            .next_cursor
            .context("native argument partial has no cursor")?;
        ensure!(
            cursor.as_ref() != Some(&next),
            "native content cursor did not advance"
        );
        cursor = Some(next);
    }
    ensure!(
        hex::encode(Sha256::digest(original.as_bytes()))
            == manifest_text(expected, "tool_arguments_sha256")?,
        "original argument string spacing/bytes changed"
    );
    ensure!(
        serde_json::from_str::<Value>(&original)?
            .get("unsigned")
            .and_then(Value::as_u64)
            == Some(u64::MAX),
        "native tool argument integer lost precision"
    );
    let stored_argument_copies = database.read_blocking(None, |connection| {
        connection
            .query_row(
                "SELECT count(*) FROM echo_agent_content_blob WHERE payload=?1",
                [original.as_bytes()],
                |row| row.get::<_, i64>(0),
            )
            .map_err(error)
    })?;
    ensure!(
        stored_argument_copies == 1,
        "expected one copy of the original tool argument bytes, found {stored_argument_copies}"
    );
    let (raw, approved, bodies): (String, String, i64) = database.read_blocking(None, |connection| {
        connection.query_row(
            "WITH carrier AS (
                 SELECT COALESCE(m.inline_payload, b.payload) AS payload
                 FROM echo_product_message m
                 LEFT JOIN echo_agent_content_blob b ON b.content_id=m.content_id
                 WHERE m.conversation_id='acceptance-native' AND m.role='assistant'
             ), packed AS (
                 SELECT COALESCE(json_extract(CAST(payload AS TEXT), '$.native'), CAST(payload AS TEXT)) AS value
                 FROM carrier
             )
             SELECT json_extract(value, '$.raw'), json_extract(value, '$.approved'),
                    json_array_length(value, '$.parts') FROM packed",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).map_err(error)
    })?;
    ensure!(
        serde_json::from_str::<Vec<usize>>(&raw)? == [0, 1]
            && serde_json::from_str::<Vec<usize>>(&approved)? == [0, 1]
            && bodies == 2,
        "two original blocks must share identical ordered storage positions in both views"
    );
    Ok(())
}

#[cfg(feature = "test-utils")]
#[derive(Default, serde::Serialize)]
struct PublicDriverObservations {
    first_visible_ns: Option<u64>,
    first_durably_delivered_visible_ns: Option<u64>,
    visible_events: u64,
    native_blocks: u64,
    complete_output: bool,
    durably_delivered_events: u64,
}
#[cfg(feature = "test-utils")]
struct PublicDriverSink {
    started: Instant,
    observations: std::sync::Mutex<PublicDriverObservations>,
}
#[cfg(feature = "test-utils")]
impl PublicDriverSink {
    fn observe(&self, event: &ChatDriverEvent, durable: bool) {
        let visible = match event {
            ChatDriverEvent::Agent(envelope) => {
                matches!(&envelope.payload, echo_agent::agent::AgentEvent::AssistantMessage { block } if !block.delta.is_empty())
                    || matches!(&envelope.payload, echo_agent::agent::AgentEvent::FinalAnswer(text) if !text.is_empty())
            }
            _ => false,
        };
        let mut observations = self
            .observations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let ns = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        if durable
            && let ChatDriverEvent::Agent(envelope) = event
            && let echo_agent::agent::AgentEvent::AssistantMessage { block } = &envelope.payload
            && block.request_id == "public-driver-native-request"
        {
            observations.native_blocks = observations.native_blocks.saturating_add(1);
            observations.complete_output = block.complete
                && block.block_id == "public-driver-native-block"
                && block.delta
                    == (0..128)
                        .map(|i| format!("流式正文{i:03}🙂 "))
                        .collect::<String>();
        }
        if visible {
            observations.visible_events = observations.visible_events.saturating_add(1);
            observations.first_visible_ns.get_or_insert(ns);
            if durable {
                observations
                    .first_durably_delivered_visible_ns
                    .get_or_insert(ns);
            }
        }
        if durable {
            observations.durably_delivered_events =
                observations.durably_delivered_events.saturating_add(1);
        }
    }
}
#[cfg(feature = "test-utils")]
impl echo_agent_app_core::api::chat_driver::ChatSink for PublicDriverSink {
    fn on_event(&self, event: ChatDriverEvent) -> bool {
        self.observe(&event, false);
        true
    }
    fn on_journaled_event(
        &self,
        envelope: echo_agent_app_core::api::chat_event_log::ChatEventEnvelope,
    ) -> bool {
        self.observe(&envelope.payload, true);
        true
    }
}

#[cfg(feature = "test-utils")]
#[derive(Clone)]
struct PersistenceStageObservation(Arc<std::sync::Mutex<Vec<Value>>>);
#[cfg(feature = "test-utils")]
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for PersistenceStageObservation {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        #[derive(Default)]
        struct StageFields {
            message: String,
            stage: Option<String>,
            elapsed_us: Option<u64>,
            remaining_ms: Option<u64>,
        }
        impl tracing::field::Visit for StageFields {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                match field.name() {
                    "message" => self.message = value.to_string(),
                    "stage" => self.stage = Some(value.to_string()),
                    _ => {}
                }
            }
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                match field.name() {
                    "elapsed_us" => self.elapsed_us = Some(value),
                    "remaining_ms" => self.remaining_ms = Some(value),
                    _ => {}
                }
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                match field.name() {
                    "message" => self.message = format!("{value:?}"),
                    "stage" => {
                        self.stage = Some(format!("{value:?}").trim_matches('"').to_string())
                    }
                    "elapsed_us" => self.elapsed_us = format!("{value:?}").parse().ok(),
                    "remaining_ms" => self.remaining_ms = format!("{value:?}").parse().ok(),
                    _ => {}
                }
            }
        }
        let mut values = StageFields::default();
        event.record(&mut values);
        if values.message.contains("persistence stage left")
            && let (Some(stage), Some(elapsed_us)) = (values.stage, values.elapsed_us)
        {
            self.0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(json!({"stage":stage,"elapsed_us":elapsed_us,"remaining_ms":values.remaining_ms}));
        }
    }
}
#[cfg(feature = "test-utils")]
fn observe_persistence_stages() -> Result<PersistenceStageObservation> {
    use tracing_subscriber::prelude::*;
    let observation = PersistenceStageObservation(Default::default());
    let subscriber = tracing_subscriber::registry()
        .with(tracing::level_filters::LevelFilter::DEBUG)
        .with(observation.clone());
    tracing::subscriber::set_global_default(subscriber).map_err(|error|anyhow::anyhow!("install metadata-only persistence stage observation in this exact standalone test: {error}"))?;
    Ok(observation)
}

/// Shared public contract, not a private GUI, IM or cron adapter. TaskRun is
/// created by the real admission/driver, with no test-written row or Plan.
#[cfg(feature = "test-utils")]
async fn exercise_public_driver(state: &AppState, root: &Path) -> Result<Value> {
    use echo_agent::llm::types::DeltaMessage;
    use echo_agent::testing::{MockLlmClient, StreamChunk};
    use echo_agent_app_core::api::{
        chat_driver::{ChatSink, InputReceiptObserver, TurnOutcome},
        chat_event_log::{ChatSurface, bind_surface_chat_sink},
        chat_resources::ChatResources,
        conversation_input::ConversationInputSource,
        foreground_turn::ForegroundTurnSurface,
        prepared_turn::{PreparedUserTurn, UserTurnInput},
        tasks::task_runtime::{RunTurnBinding, RunTurnOrigin, TaskRunStatus, TurnVisibility},
    };
    let persistence_stages = observe_persistence_stages()?;
    let conversation_id = "public-driver-conversation";
    let turn_id = "public-driver-turn";
    let run_id = "public-driver-run";
    let cwd = root.join("separate-execution-cwd");
    fs::create_dir_all(&cwd)?;
    let input_path = cwd.join("representative-tool-input.txt");
    fs::write(
        &input_path,
        (0..5_000)
            .map(|i| format!("{i:05}: 真实本机工具与存储根分离🙂 {}\n", "x".repeat(64)))
            .collect::<String>(),
    )?;
    let (captured, foreground) = state
        .conversations()
        .begin_scoped_chat_turn_owned(ForegroundTurnSurface::Gui, conversation_id, turn_id)
        .await?;
    let database = captured.sqlite_database().map_err(anyhow::Error::msg)?;
    let scope = captured.execution_scope().workspace_id().to_string();
    ensure!(
        database.workspace_id() == Some(scope.as_str()),
        "captured runtime lost DB scope"
    );
    ensure!(
        captured.tool_executions().database_id()? == database.database_id(),
        "captured tools use a different DB"
    );
    let product_root = captured.product_data_root();
    let artifact_config = captured.artifact_config();
    ensure!(
        product_root != cwd
            && artifact_config.root_dir != cwd
            && artifact_config.root_dir.starts_with(&product_root),
        "artifact storage followed execution cwd"
    );
    ensure!(
        captured.uploads_dir().starts_with(&product_root)
            && captured
                .user_input_spill_dir()
                .starts_with(&artifact_config.root_dir),
        "captured resource roots disagree"
    );
    captured
        .conversation_store()
        .context("captured conversations")?
        .create_conversation(conversation(conversation_id))
        .await?;
    let inputs = captured.conversation_inputs();
    let address = ConversationInputAddress {
        workspace_id: scope.clone(),
        conversation_id: conversation_id.to_string(),
    };
    let original = "Read the prepared local fixture and report its contents briefly.";
    let start = Instant::now();
    let saved = inputs
        .submit(
            address.clone(),
            "public-driver-input".to_string(),
            original.to_string(),
            Vec::new(),
        )
        .await?;
    let admission_commit_ns = u64::try_from(start.elapsed().as_nanos())?;
    let started = inputs
        .dispatch_selected(saved.identity, saved.queue_revision, turn_id.to_string())
        .await?;
    let attempt = started
        .active_attempt
        .clone()
        .context("real dispatched input attempt")?;
    let binding = RunTurnBinding {
        domain_plugin: None,
        run_id: Some(run_id.to_string()),
        turn_id: turn_id.to_string(),
        root_message_id: turn_id.to_string(),
        origin: RunTurnOrigin::User,
        transcript_visibility: TurnVisibility::Visible,
        expected_resume: None,
    };
    let (binding, source) = state
        .conversations()
        .bind_initial_user_input(
            &captured,
            ConversationInputSource::Gui,
            &started,
            Some(binding),
        )
        .await
        .map_err(anyhow::Error::msg)?;
    let prepared = PreparedUserTurn::build(UserTurnInput {
        text: original,
        attachments: &[],
        spill_dir: &captured.user_input_spill_dir(),
        conversation_id: Some(conversation_id),
        turn_id: Some(turn_id),
    })?;
    let mut chunks = Vec::new();
    for i in 0..128usize {
        chunks.push(StreamChunk::Delta(Box::new(DeltaMessage {
            role: (i == 0).then(|| "assistant".to_string()),
            content: Some(format!("流式正文{i:03}🙂 ")),
            // Keep all 128 native transport deltas. Only their complete
            // model block may reach the durable sink.
            assistant_blocks: Some(vec![AssistantMessageBlock {
                provider_source: None,
                block_id: "public-driver-native-block".to_string(),
                request_id: "public-driver-native-request".to_string(),
                sequence: u64::try_from(i)?,
                phase: AssistantPhase::Unknown,
                delta: format!("流式正文{i:03}🙂 "),
                complete: i == 127,
                provider: None,
                reasoning: None,
            }]),
            ..Default::default()
        })));
    }
    chunks.push(StreamChunk::Terminal {
        finish_reason: Some("stop".to_string()),
        usage: None,
    });
    let model = Arc::new(MockLlmClient::new()
        .then_tool_call("public-driver-activate-hitl", "tool_search", r#"{"query":"human_in_loop","limit":1}"#)
        .then_tool_call("public-driver-hitl", "human_in_loop", json!({"reasoning":"Confirm the prepared local fixture before reading it","approval_type":"LLM","tool":"read_file"}).to_string())
        .then_tool_call("public-driver-read", "read_file", json!({"path":input_path}).to_string())
        .with_stream_script(chunks));
    let agent = captured.primary_agent();
    let configured_model = model.clone();
    let configured_cwd = cwd.clone();
    let configured_artifact = artifact_config.clone();
    let configured_trace = captured.trace_store();
    agent
        .write(move |agent| -> Result<()> {
            ensure!(
                agent.critic_owner().is_none(),
                "ordinary Echo agent attached a Critic"
            );
            agent.set_llm_client(configured_model);
            agent.set_working_dir(Some(configured_cwd));
            agent.set_tool_output_artifacts(Some(configured_artifact));
            agent.set_run_store(configured_trace);
            agent.set_conversation_id(conversation_id);
            Ok(())
        })
        .await?;
    let observations = Arc::new(PublicDriverSink {
        started: Instant::now(),
        observations: Default::default(),
    });
    let log = captured.chat_events();
    let hitl_scope = echo_agent_app_core::api::hitl::HitlRequestScope {
        workspace_id: Some(scope.clone()),
        host_generation: Some(
            captured
                .workspace_io_receipt()
                .host_generation()
                .to_string(),
        ),
        conversation_id: Some(conversation_id.to_string()),
        root_turn_id: Some(turn_id.to_string()),
        turn_id: Some(turn_id.to_string()),
        run_id: Some(run_id.to_string()),
        ..Default::default()
    };
    let human = Arc::new(
        echo_agent_app_core::api::hitl::ChannelHumanLoopProvider::new()
            .with_scope(hitl_scope.clone())
            .with_journal(log.clone()),
    );
    let mut prompts = human.subscribe_prompts();
    let reply_human = human.clone();
    let reply_log = log.clone();
    let reply_scope = scope.clone();
    let reply_model = model.clone();
    let hitl_response = tokio::spawn(async move {
        use echo_agent_app_core::api::{
            chat_event_log::HitlRequestStatus,
            hitl::{ChannelHumanLoopResolution, HitlRequestKind},
        };
        let result = async {
        // The prompt is only the original provider's arrival signal. Identity
        // is read from its checked typed current row, never parsed from text.
        tokio::time::timeout(Duration::from_secs(5), prompts.recv()).await
            .with_context(|| format!("original canonical HITL provider did not publish its prompt within the existing 5s budget; model_calls={}", reply_model.call_count()))??;
        let page = reply_log.active_hitl_requests(&reply_scope, conversation_id, None, 1)?;
        ensure!(
            page.requests.len() == 1 && !page.has_more,
            "original HITL request was not the unique active typed wait"
        );
        let current = page
            .requests
            .into_iter()
            .next()
            .context("canonical HITL current row")?;
        ensure!(
            current.status == HitlRequestStatus::Pending && current.outcome.is_none(),
            "original HITL did not begin Pending/None"
        );
        ensure!(
            current.receipt.identity.kind == HitlRequestKind::Input
                && current.receipt.identity.scope == hitl_scope,
            "provider did not preserve original captured task/turn/runtime scope"
        );
        let source = reply_log.hitl_request_source(&current.receipt)?;
        ensure!(
            matches!(&source.payload,ChatDriverEvent::InputRequest{identity:Some(identity),..} if identity==&current.receipt.identity),
            "canonical source pin does not point to the original paired request"
        );
        let source_sha256 = hex::encode(Sha256::digest(serde_json::to_vec(&source)?));
        ensure!(
            matches!(
                reply_human.try_resolve_message(&format!(
                    "/reply {} 继续",
                    current.receipt.identity.response_target
                )),
                ChannelHumanLoopResolution::Resolved(_)
            ),
            "original targeted provider reply was rejected"
        );
        Ok::<_, anyhow::Error>((current.receipt.identity, source_sha256, current.revision))
        }.await;
        if result.is_err() {
            // A failed controlled responder must release its original provider
            // request, not leave the real driver waiting for a default timeout.
            reply_human.close_now("controlled canonical HITL responder failed");
        }
        result
    });
    let append_observation_started = Instant::now();
    let writes = log.observe_stream_writes().map_err(anyhow::Error::msg)?;
    let sink: Arc<dyn ChatSink> = bind_surface_chat_sink(
        ChatSurface::Gui,
        observations.clone(),
        log,
        captured.tool_executions(),
        scope.clone(),
        Some(conversation_id.to_string()),
        turn_id,
    );
    let resources = Arc::new(ChatResources {
        execution_scope: captured.execution_scope().clone(),
        workspace_io_receipt: Some(captured.workspace_io_receipt()),
        pool: captured.pool(),
        store: captured.task_runtime(),
        sink,
        webhook_emitter: None,
        conv_id: Some(conversation_id.to_string()),
        root_message_id: turn_id.to_string(),
        attachments: prepared.inline_attachment_refs(),
        cancel: foreground.cancellation_token(),
        review_integration: captured.review_integration(),
        memory_generation: None,
        human_loop_provider: Some(human.clone()),
        notification_source: None,
    });
    let observer_inputs = inputs.clone();
    let observer_attempt = attempt.clone();
    let observer: InputReceiptObserver = Arc::new(move |receipt| {
        let service = observer_inputs.clone();
        let attempt = observer_attempt.clone();
        Box::pin(async move {
            service
                .observe_turn_input_through_drain(attempt, receipt)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    });
    let terminal_observations = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let projected_terminal = terminal_observations.clone();
    let terminal_inputs = inputs.clone();
    let terminal_attempt = attempt.clone();
    let drive_started = Instant::now();
    let outcome =
        echo_agent_app_core::api::foreground_turn::drive_foreground_chat_with_source_ingress(
            foreground,
            &agent,
            &prepared,
            resources,
            Some(binding),
            Some(source),
            observer,
            move |outcome| {
                let inputs = terminal_inputs.clone();
                let attempt = terminal_attempt.clone();
                let observations = projected_terminal.clone();
                async move {
                    let started = Instant::now();
                    let result = inputs.settle_attempt(&attempt, &outcome).await;
                    let elapsed_ns = u64::try_from(started.elapsed().as_nanos())
                        .map_err(|error| error.to_string())?;
                    let mut observations = observations
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    match result {
                        Ok(receipt) => {
                            observations.push(json!({"elapsed_ns":elapsed_ns,"receipt":receipt}));
                            Ok(())
                        }
                        Err(error) => {
                            observations
                                .push(json!({"elapsed_ns":elapsed_ns,"error":error.to_string()}));
                            Err(error.to_string())
                        }
                    }
                }
            },
        )
        .await?;
    let drive_to_terminal_ns = u64::try_from(drive_started.elapsed().as_nanos())?;
    ensure!(
        matches!(outcome, TurnOutcome::Completed),
        "public foreground driver returned real outcome={outcome:?}; model calls={}",
        model.call_count()
    );
    let (hitl_identity, hitl_source_sha256, hitl_pending_revision) = hitl_response.await??;
    let hitl_current = captured
        .chat_events()
        .current_hitl_request(&hitl_identity)?
        .context("completed original HITL current row")?;
    ensure!(
        hitl_current.status == echo_agent_app_core::api::chat_event_log::HitlRequestStatus::Settled
            && hitl_current.outcome
                == Some(echo_agent_app_core::api::hitl::HitlRequestOutcome::Answered),
        "real provider response did not commit Settled/SomeAnswered"
    );
    let hitl_source = captured
        .chat_events()
        .hitl_request_source(&hitl_current.receipt)?;
    ensure!(
        hex::encode(Sha256::digest(serde_json::to_vec(&hitl_source)?)) == hitl_source_sha256,
        "settling the request changed its original canonical source pin"
    );
    ensure!(
        captured
            .chat_events()
            .active_hitl_requests(&scope, conversation_id, None, 1)?
            .requests
            .is_empty(),
        "settled original HITL remains active"
    );
    let hitl = json!({"identity":hitl_identity,"status":"settled","outcome":"answered","pending_revision":hitl_pending_revision,"revision":hitl_current.revision,"source_envelope_sha256":hitl_source_sha256,
        "qualification":"actual human_in_loop tool and original scoped ChannelHumanLoopProvider with typed current/reply; controlled headless reply, not IM network transport"});
    let terminal_observations = terminal_observations
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    ensure!(
        !terminal_observations.is_empty(),
        "foreground terminal owner did not invoke its original durable projection"
    );
    let mut input_terminal_commit_ns = 0u64;
    for observation in &terminal_observations {
        input_terminal_commit_ns = input_terminal_commit_ns.saturating_add(
            observation
                .get("elapsed_ns")
                .and_then(Value::as_u64)
                .context("actual terminal commit timing")?,
        );
        ensure!(
            observation.get("error").is_none(),
            "actual input terminal projection failed: {observation}"
        );
    }
    let terminal = inputs.list(&address).await?;
    let task_runtime = captured.task_runtime().context("captured TaskRuntime")?;
    task_runtime.wait_for_run_driver_idle(run_id).await;
    let run = task_runtime
        .get_run(run_id)?
        .context("driver did not create its TaskRun")?;
    ensure!(
        run.status == TaskRunStatus::Completed
            && serde_json::to_value(&run)?.get("plan_id").is_none(),
        "ordinary driver was forced to create a Plan or lost its terminal"
    );
    for (call_id, expected_name) in [
        ("public-driver-activate-hitl", "tool_search"),
        ("public-driver-hitl", "human_in_loop"),
    ] {
        let summary = captured
            .tool_executions()
            .checked_summary_for(
                &scope,
                &ToolExecutionOwner::Chat {
                    message_id: turn_id.to_string(),
                },
                call_id,
            )?
            .with_context(|| {
                format!("actual {expected_name} did not reach the original ToolRepo")
            })?;
        ensure!(
            summary.name == expected_name,
            "original tool call identity changed"
        );
        let canonical = captured
            .tool_executions()
            .detail_manifest(&scope, &summary.detail_ref)?;
        ensure!(
            canonical
                .result
                .as_ref()
                .is_some_and(|result| result.success),
            "actual {expected_name} returned unavailable/failed despite a completed model turn"
        );
    }
    let tool = captured
        .tool_executions()
        .checked_summary_for(
            &scope,
            &ToolExecutionOwner::Chat {
                message_id: turn_id.to_string(),
            },
            "public-driver-read",
        )?
        .context("real tool missed captured repository")?;
    let detail = captured
        .tool_executions()
        .detail_manifest(&scope, &tool.detail_ref)?;
    ensure!(
        detail.result.as_ref().is_some_and(|result| result.success),
        "real local tool failed"
    );
    let checkpoint = captured
        .runtime_state_store()
        .context("captured runtime store")?
        .get_checkpoint(conversation_id)
        .await?
        .context("real driver missed terminal checkpoint")?;
    ensure!(
        !checkpoint.restore_runtime_payload()?.messages.is_empty(),
        "terminal checkpoint window is empty"
    );
    let traces = captured.trace_store().list_by_parent_run(run_id).await?;
    ensure!(
        !traces.is_empty(),
        "real driver Trace missed captured owner"
    );
    let metrics = writes.finish();
    let append_observation_ns = u64::try_from(append_observation_started.elapsed().as_nanos())?;
    let measured_commits = metrics.single_commits.saturating_add(metrics.batch_commits);
    let commits_per_second = if append_observation_ns > 0 {
        Some((measured_commits as f64) * 1_000_000_000.0 / (append_observation_ns as f64))
    } else {
        None
    };
    ensure!(
        metrics.committed_events > 0
            && metrics.committed_encoded_bytes > 0
            && metrics.failed_transactions == 0,
        "real append metrics missing or failed: {metrics:?}"
    );
    ensure!(
        metrics.batch_commits == 0,
        "ordinary model deltas reached persistent batching: {metrics:?}"
    );
    let first = serde_json::to_value(
        &*observations
            .observations
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
    )?;
    ensure!(
        first["native_blocks"] == json!(1) && first["complete_output"] == json!(true),
        "expected one exact original block after 128 deltas: {first}"
    );
    ensure!(
        first
            .get("first_visible_ns")
            .is_some_and(|value| !value.is_null()),
        "real output was never visible to the headless sink"
    );
    let checkpoint_stage_attempts = persistence_stages
        .0
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let selected_checkpoint_stages: Vec<_> = checkpoint_stage_attempts
        .iter()
        .filter(|row| {
            row.get("stage")
                .and_then(Value::as_str)
                .is_some_and(|stage| {
                    stage.contains("checkpoint")
                        || stage.contains("joint")
                        || stage.contains("prepare_cas")
                        || stage.contains("transcript_ack")
                })
        })
        .cloned()
        .collect();
    ensure!(
        !selected_checkpoint_stages.is_empty(),
        "real critical checkpoint operation stage timings were not observed"
    );
    // read_file applies its original 4000-token page budget before the generic
    // 32 KiB output policy. A large source is therefore an inline control, not
    // evidence that a complete-output artifact must exist.
    let read_result = detail.result.as_ref().context("real read_file result")?;
    ensure!(
        fs::metadata(&input_path)?.len() == 565_000 && artifact_config.threshold_bytes == 32 * 1024,
        "original fixture size or captured spill threshold changed"
    );
    ensure!(
        read_result.artifact.is_none()
            && read_result.output.len() == 17_967
            && read_result.truncated
            && read_result
                .metadata
                .get("output_handling")
                .map(String::as_str)
                == Some("inline")
            && read_result
                .metadata
                .get("truncation_reason")
                .map(String::as_str)
                == Some("token_budget"),
        "path-only read_file lost its original bounded inline behavior"
    );
    for (key, expected) in [
        ("start_line", "1"),
        ("end_line", "154"),
        ("total_lines", "5000"),
        ("remaining_lines", "4846"),
        ("original_bytes", "17967"),
        ("returned_bytes", "17967"),
    ] {
        ensure!(
            read_result.metadata.get(key).map(String::as_str) == Some(expected),
            "original read_file page metadata changed: {key}"
        );
    }
    ensure!(
        read_result.metadata.get("content_hash") == Some(&file_sha256(&input_path)?)
            && read_result
                .metadata
                .get("estimated_tokens")
                .context("read_file token count")?
                .parse::<u64>()?
                <= 4000,
        "read_file lost its source SHA or exceeded its original token budget"
    );
    let report = json!({"qualification":"public captured runtime/input/driver contract; controlled Mock-model calls, real local read_file and canonical human_in_loop provider/current/reply; private GUI/IM/cron adapters and live Provider not signed",
        "scope":scope,"database_id":database.database_id(),"product_data_root":product_root,"execution_cwd":cwd,"artifact_root":artifact_config.root_dir,
        "ordinary_no_plan":true,"application_graph_schema_absent":true,"canonical_hitl":hitl,"actual_pool_present":captured.pool().is_some(),"model_execution":"captured primary direct; no pool routing call is configured for this actual path","checkpoint_stage_attempts":selected_checkpoint_stages,"persistence_stage_attempts":checkpoint_stage_attempts,"run_id":run_id,"input_terminal":terminal,"turn_outcome":"completed","turn_outcome_proof":"the original public foreground outcome was explicitly matched as TurnOutcome::Completed before this report","terminal_commit_observations":terminal_observations,"turn_receipt_exposure":"public foreground wrapper returns the original outcome; full private receipt not exposed","model_calls":model.call_count(),"trace_runs":traces.len(),"tool_detail_ref":tool.detail_ref,"canonical_artifact":detail.result.as_ref().and_then(|result|result.artifact.clone()),
        "timings_ns":{"minimal_input_registration_commit":admission_commit_ns,"driver_until_returned_terminal":drive_to_terminal_ns,"input_terminal_commit":input_terminal_commit_ns},
        "visibility":first,"chat_write_metrics":metrics,"chat_append_observation_ns":append_observation_ns,"chat_append_commits_per_second":commits_per_second,
        "metric_scope":"Chat original append SQL transactions and encoded ChatDriverEvent bytes only; headless visible event time, not GUI paint or whole DB/WAL costs",
        "checkpoint_timing_qualification":"PersistenceStage elapsed_us measures actual original operation attempts, including errors/cancellation; Drop is not a successful COMMIT receipt. Final real outcome and typed terminal checkpoint are independently verified. Bare SQL COMMIT-only latency is not isolated",
        "inline_control":{"source_path":input_path,"source_bytes":565000,"source_sha256":file_sha256(&input_path)?,"returned_bytes":read_result.output.len(),"original_token_budget":4000,"original_spill_threshold_bytes":artifact_config.threshold_bytes,"metadata":read_result.metadata},
        "not_measured":["bare SQL checkpoint COMMIT-only duration","all TaskRuntime transaction costs","actual external send latency","private GUI/IM/cron adapters","complex Goal/DAG/Subagent execution"]});
    agent
        .write(|agent| agent.set_conversation_id("acceptance-main"))
        .await;
    Ok(report)
}

/// A distinct public-driver invocation produces a genuinely large stdout.
/// The original read_file scene and its counters/phase metrics stay separate.
#[cfg(feature = "test-utils")]
async fn exercise_public_artifact_driver(state: &AppState, root: &Path) -> Result<Value> {
    use echo_agent::testing::MockLlmClient;
    use echo_agent_app_core::api::{
        chat_driver::{ChatSink, InputReceiptObserver, TurnOutcome},
        chat_event_log::{ChatSurface, HitlRequestStatus, bind_surface_chat_sink},
        chat_resources::ChatResources,
        conversation_input::ConversationInputSource,
        foreground_turn::ForegroundTurnSurface,
        hitl::{ChannelHumanLoopResolution, HitlRequestKind},
        prepared_turn::{PreparedUserTurn, UserTurnInput},
        tasks::task_runtime::{RunTurnBinding, RunTurnOrigin, TaskRunStatus, TurnVisibility},
    };
    let conversation_id = "public-artifact-conversation";
    let turn_id = "public-artifact-turn";
    let run_id = "public-artifact-run";
    let call_id = "public-artifact-shell";
    let cwd = root.join("separate-execution-cwd");
    let input_path = cwd.join("representative-tool-input.txt");
    ensure!(
        input_path.is_absolute(),
        "shell fixture path must be absolute"
    );
    // Match the original tool-catalog fixture's quoted program+argument form.
    // The public driver retains its captured execution root as the actual cwd.
    let command = format!(
        "cat '{}'",
        input_path
            .to_str()
            .context("shell fixture path must be UTF-8")?
            .replace('\'', "'\\''")
    );
    let input_bytes = fs::read(&input_path)?;
    ensure!(
        input_bytes.len() == 565_000,
        "large stdout source fixture changed"
    );
    let input_sha256 = hex::encode(Sha256::digest(&input_bytes));
    let (captured, foreground) = state
        .conversations()
        .begin_scoped_chat_turn_owned(ForegroundTurnSurface::Gui, conversation_id, turn_id)
        .await?;
    let database = captured.sqlite_database().map_err(anyhow::Error::msg)?;
    let scope = captured.execution_scope().workspace_id().to_string();
    let artifact_config = captured.artifact_config();
    ensure!(
        database.workspace_id() == Some(scope.as_str())
            && captured.tool_executions().database_id()? == database.database_id(),
        "large-output scene lost its original captured SQLite owner"
    );
    ensure!(
        artifact_config.threshold_bytes == 32 * 1024
            && artifact_config
                .root_dir
                .starts_with(captured.product_data_root())
            && artifact_config.root_dir != cwd,
        "large-output scene changed the original spill policy or managed root"
    );
    captured
        .conversation_store()
        .context("large-output conversation owner")?
        .create_conversation(conversation(conversation_id))
        .await?;
    let inputs = captured.conversation_inputs();
    let address = ConversationInputAddress {
        workspace_id: scope.clone(),
        conversation_id: conversation_id.to_string(),
    };
    let original = "Use the original shell tool to cat the prepared local fixture, then report completion briefly.";
    let saved = inputs
        .submit(
            address.clone(),
            "public-artifact-input".to_string(),
            original.to_string(),
            Vec::new(),
        )
        .await?;
    let started = inputs
        .dispatch_selected(saved.identity, saved.queue_revision, turn_id.to_string())
        .await?;
    let attempt = started
        .active_attempt
        .clone()
        .context("large-output dispatched input attempt")?;
    let binding = RunTurnBinding {
        domain_plugin: None,
        run_id: Some(run_id.to_string()),
        turn_id: turn_id.to_string(),
        root_message_id: turn_id.to_string(),
        origin: RunTurnOrigin::User,
        transcript_visibility: TurnVisibility::Visible,
        expected_resume: None,
    };
    let (binding, source) = state
        .conversations()
        .bind_initial_user_input(
            &captured,
            ConversationInputSource::Gui,
            &started,
            Some(binding),
        )
        .await
        .map_err(anyhow::Error::msg)?;
    let prepared = PreparedUserTurn::build(UserTurnInput {
        text: original,
        attachments: &[],
        spill_dir: &captured.user_input_spill_dir(),
        conversation_id: Some(conversation_id),
        turn_id: Some(turn_id),
    })?;
    // Original ToolPack discovery/permission paths; no test tool registration,
    // role mutation, artificial spill or threshold override.
    let model = Arc::new(
        MockLlmClient::new()
            .then_tool_call(
                "public-artifact-activate-shell",
                "tool_search",
                r#"{"query":"shell","limit":1}"#,
            )
            .then_tool_call(call_id, "shell", json!({"command":command}).to_string())
            .with_response("The local fixture was read with the shell tool."),
    );
    let agent = captured.primary_agent();
    let configured_model = model.clone();
    let configured_cwd = cwd.clone();
    let configured_artifact = artifact_config.clone();
    let configured_trace = captured.trace_store();
    agent
        .write(move |agent| -> Result<()> {
            ensure!(
                agent.critic_owner().is_none(),
                "ordinary Echo agent attached a Critic"
            );
            agent.set_llm_client(configured_model);
            agent.set_working_dir(Some(configured_cwd));
            agent.set_tool_output_artifacts(Some(configured_artifact));
            agent.set_run_store(configured_trace);
            agent.set_conversation_id(conversation_id);
            Ok(())
        })
        .await?;
    let observations = Arc::new(PublicDriverSink {
        started: Instant::now(),
        observations: Default::default(),
    });
    let log = captured.chat_events();
    let hitl_scope = echo_agent_app_core::api::hitl::HitlRequestScope {
        workspace_id: Some(scope.clone()),
        host_generation: Some(
            captured
                .workspace_io_receipt()
                .host_generation()
                .to_string(),
        ),
        conversation_id: Some(conversation_id.to_string()),
        root_turn_id: Some(turn_id.to_string()),
        turn_id: Some(turn_id.to_string()),
        run_id: Some(run_id.to_string()),
        ..Default::default()
    };
    let human = Arc::new(
        echo_agent_app_core::api::hitl::ChannelHumanLoopProvider::new()
            .with_scope(hitl_scope.clone())
            .with_journal(log.clone()),
    );
    let mut prompts = human.subscribe_prompts();
    let (stop_reply, mut reply_done) = tokio::sync::watch::channel(false);
    let reply_human = human.clone();
    let reply_log = log.clone();
    let reply_scope = scope.clone();
    let reply_command = command.clone();
    let approval_response = tokio::spawn(async move {
        let result = async {
            let mut receipts = Vec::new();
            loop {
                tokio::select! {
                    _ = reply_done.changed() => break,
                    prompt = prompts.recv() => { prompt?; }
                }
                let page = reply_log.active_hitl_requests(&reply_scope, conversation_id, None, 1)?;
                ensure!(page.requests.len() == 1 && !page.has_more,
                    "large-output approval was not the unique original typed wait");
                let current = page.requests.into_iter().next().context("large-output approval current")?;
                ensure!(current.status == HitlRequestStatus::Pending && current.outcome.is_none()
                    && current.receipt.identity.kind == HitlRequestKind::Approval
                    && current.receipt.identity.scope == hitl_scope,
                    "large-output tool requested a different scope or approval kind");
                let source = reply_log.hitl_request_source(&current.receipt)?;
                ensure!(matches!(&source.payload,ChatDriverEvent::ApprovalRequest{identity:Some(identity),tool_name,args,..}
                    if identity == &current.receipt.identity && tool_name == "shell" && args.get("command").and_then(Value::as_str) == Some(reply_command.as_str())),
                    "large-output approval did not refer to the original shell command");
                let sha = hex::encode(Sha256::digest(serde_json::to_vec(&source)?));
                ensure!(matches!(reply_human.try_resolve_message(&format!("/reply {} y",current.receipt.identity.response_target)),
                    ChannelHumanLoopResolution::Resolved(_)), "original shell approval reply was rejected");
                receipts.push(json!({"identity":current.receipt.identity,"source_envelope_sha256":sha,"pending_revision":current.revision}));
            }
            Ok::<_,anyhow::Error>(receipts)
        }.await;
        if result.is_err() {
            reply_human.close_now("controlled shell approval responder failed");
        }
        result
    });
    let sink: Arc<dyn ChatSink> = bind_surface_chat_sink(
        ChatSurface::Gui,
        observations.clone(),
        log,
        captured.tool_executions(),
        scope.clone(),
        Some(conversation_id.to_string()),
        turn_id,
    );
    let resources = Arc::new(ChatResources {
        execution_scope: captured.execution_scope().clone(),
        workspace_io_receipt: Some(captured.workspace_io_receipt()),
        pool: captured.pool(),
        store: captured.task_runtime(),
        sink,
        webhook_emitter: None,
        conv_id: Some(conversation_id.to_string()),
        root_message_id: turn_id.to_string(),
        attachments: prepared.inline_attachment_refs(),
        cancel: foreground.cancellation_token(),
        review_integration: captured.review_integration(),
        memory_generation: None,
        human_loop_provider: Some(human.clone()),
        notification_source: None,
    });
    let observer_inputs = inputs.clone();
    let observer_attempt = attempt.clone();
    let observer: InputReceiptObserver = Arc::new(move |receipt| {
        let inputs = observer_inputs.clone();
        let attempt = observer_attempt.clone();
        Box::pin(async move {
            inputs
                .observe_turn_input_through_drain(attempt, receipt)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    });
    let terminal_inputs = inputs.clone();
    let terminal_attempt = attempt.clone();
    let driven =
        echo_agent_app_core::api::foreground_turn::drive_foreground_chat_with_source_ingress(
            foreground,
            &agent,
            &prepared,
            resources,
            Some(binding),
            Some(source),
            observer,
            move |outcome| {
                let inputs = terminal_inputs.clone();
                let attempt = terminal_attempt.clone();
                async move {
                    inputs
                        .settle_attempt(&attempt, &outcome)
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                }
            },
        )
        .await;
    let _ = stop_reply.send(true);
    let approvals = approval_response.await??;
    let outcome = driven?;
    ensure!(
        matches!(outcome, TurnOutcome::Completed),
        "large-output public driver returned real outcome={outcome:?}; model_calls={}",
        model.call_count()
    );
    for approval in &approvals {
        let identity = serde_json::from_value(manifest_field(approval, "identity")?.clone())?;
        let current = captured
            .chat_events()
            .current_hitl_request(&identity)?
            .context("settled original shell approval")?;
        ensure!(
            current.status == HitlRequestStatus::Settled
                && current.outcome
                    == Some(echo_agent_app_core::api::hitl::HitlRequestOutcome::Answered),
            "shell approval did not settle through the original provider"
        );
        let source = captured
            .chat_events()
            .hitl_request_source(&current.receipt)?;
        ensure!(
            hex::encode(Sha256::digest(serde_json::to_vec(&source)?))
                == manifest_text(approval, "source_envelope_sha256")?,
            "shell approval source pin changed"
        );
    }
    ensure!(
        captured
            .chat_events()
            .active_hitl_requests(&scope, conversation_id, None, 1)?
            .requests
            .is_empty(),
        "large-output scene left an active HITL request"
    );
    let tasks = captured
        .task_runtime()
        .context("large-output TaskRuntime owner")?;
    tasks.wait_for_run_driver_idle(run_id).await;
    let run = tasks
        .get_run(run_id)?
        .context("large-output actual TaskRun")?;
    ensure!(
        run.status == TaskRunStatus::Completed
            && serde_json::to_value(&run)?.get("plan_id").is_none(),
        "large-output driver lost its ordinary no-Plan terminal"
    );
    let owner = ToolExecutionOwner::Chat {
        message_id: turn_id.to_string(),
    };
    let mut shell_detail = None;
    let mut shell_summary = None;
    for (expected_call, expected_name) in [
        ("public-artifact-activate-shell", "tool_search"),
        (call_id, "shell"),
    ] {
        let summary = captured
            .tool_executions()
            .checked_summary_for(&scope, &owner, expected_call)?
            .with_context(|| {
                format!("actual large-output {expected_name} missed original ToolRepo")
            })?;
        ensure!(
            summary.database_id == database.database_id()
                && summary.workspace_id == scope
                && summary.conversation_id.as_deref() == Some(conversation_id)
                && summary.name == expected_name
                && summary.call_id == expected_call
                && summary.owner == owner,
            "large-output canonical tool identity drifted"
        );
        let detail = captured
            .tool_executions()
            .detail_manifest(&scope, &summary.detail_ref)?;
        ensure!(
            detail.result.as_ref().is_some_and(|result| result.success),
            "actual large-output {expected_name} failed despite the completed model turn"
        );
        if expected_call == call_id {
            shell_detail = Some(detail);
            shell_summary = Some(summary);
        }
    }
    let detail = shell_detail.context("required original shell detail")?;
    let summary = shell_summary.context("required original shell summary")?;
    ensure!(
        detail.invocation.name == "shell" && detail.invocation.args == json!({"command":command}),
        "large-output detail does not describe the original shell invocation"
    );
    let result = detail
        .result
        .as_ref()
        .context("required original shell result")?;
    ensure!(
        result.metadata.get("working_dir").map(String::as_str)
            == Some(
                captured
                    .execution_scope()
                    .root()
                    .to_str()
                    .context("captured shell execution root must be UTF-8")?
            ),
        "shell execution cwd changed from the original captured scope root"
    );
    let artifact = result
        .artifact
        .as_ref()
        .context("real large stdout did not produce its mandatory artifact")?;
    ensure!(
        result.metadata.get("output_handling").map(String::as_str) == Some("spilled")
            && result.metadata.get("stdout_bytes").map(String::as_str) == Some("565000")
            && result.metadata.get("stderr_bytes").map(String::as_str) == Some("0")
            && artifact.payload_bytes == u64::try_from(input_bytes.len())?
            && artifact.artifact_bytes > u64::try_from(artifact_config.threshold_bytes)?,
        "actual shell output did not naturally spill all original stdout under the unchanged policy"
    );
    let expected_artifact = [b"\n[stdout]\n".as_slice(), input_bytes.as_slice()].concat();
    ensure!(
        fs::read(&artifact.path)? == expected_artifact
            && artifact.artifact_bytes == u64::try_from(expected_artifact.len())?
            && file_sha256(&artifact.path)? == artifact.sha256,
        "real shell complete-output artifact lost original bytes or channel framing"
    );
    let checkpoint = captured
        .runtime_state_store()
        .context("large-output runtime checkpoint owner")?
        .get_checkpoint(conversation_id)
        .await?
        .context("large-output terminal checkpoint")?;
    ensure!(
        !checkpoint.restore_runtime_payload()?.messages.is_empty(),
        "large-output checkpoint window is empty"
    );
    let traces = captured.trace_store().list_by_parent_run(run_id).await?;
    ensure!(
        !traces.is_empty(),
        "large-output Trace missed its original owner"
    );
    let terminal = inputs.list(&address).await?;
    let application_backup = exercise_public_artifact_backup(&captured, root, artifact)?;
    let verified = echo_agent_app_core::api::application_backup::VerifiedApplicationBackup::open_restored_root(
        root.join("application-backup-package"))?.context("large-output verified package")?;
    let stream = read_tool_output_from_verified_package(
        &captured.tool_executions(),
        &scope,
        &summary.detail_ref,
        verified.as_ref(),
    )?;
    ensure!(
        stream.as_bytes() == input_bytes.as_slice(),
        "real shell stdout keyset paging lost source bytes"
    );
    let report = json!({"qualification":"independent public captured runtime/input/driver with controlled Mock model, original ToolPack shell cat and original permission/HITL path; no live Provider or GUI qualification",
        "scope":scope,"database_id":database.database_id(),"conversation_id":conversation_id,"turn_id":turn_id,"run_id":run_id,"call_id":call_id,
        "ordinary_no_plan":true,"turn_outcome":"completed","model_calls":model.call_count(),"trace_runs":traces.len(),"input_terminal":terminal,
        "canonical_approvals":approvals,"tool_detail_ref":summary.detail_ref,"canonical_tool_summary":summary,"canonical_tool_detail":detail,
        "canonical_artifact":artifact,"source_path":input_path,"source_bytes":input_bytes.len(),"source_sha256":input_sha256,
        "stream_bytes":stream.len(),"stream_sha256":hex::encode(Sha256::digest(stream.as_bytes())),
        "original_spill_threshold_bytes":artifact_config.threshold_bytes,"application_backup":application_backup});
    agent
        .write(|agent| agent.set_conversation_id("acceptance-main"))
        .await;
    Ok(report)
}

/// Verify the entire physical artifact through the original Framework pager.
/// Shell stream chunks omit the artifact's channel framing, so they have a
/// separate SHA witness and are never substituted for this file check.
#[cfg(feature = "test-utils")]
fn verify_complete_managed_artifact(
    resolver: &dyn echo_agent_app_core::api::application_backup::VerifiedApplicationFileResolver,
    artifact: &ToolOutputArtifactRef,
) -> Result<Value> {
    use echo_agent::tools::{
        artifact::ToolOutputArtifactConfig,
        files::artifact::{ArtifactPageLimit, read_artifact_page},
    };
    use echo_agent_app_core::api::application_backup::ManagedFileKind;
    let resolved = resolver
        .resolve(
            ManagedFileKind::ToolOutput,
            &artifact.path,
            artifact.artifact_bytes,
            &artifact.sha256,
        )?
        .context("verified manifest did not map the actual complete tool artifact")?;
    ensure!(
        resolved.byte_length == artifact.artifact_bytes
            && resolved.sha256 == artifact.sha256
            && file_sha256(&resolved.path)? == artifact.sha256,
        "verified complete artifact differs from its original reference"
    );
    let config = ToolOutputArtifactConfig::new(resolved.root.clone(), artifact.retention.clone());
    let mut reference = artifact.clone();
    reference.path = resolved.path.clone();
    let mut cursor = None;
    let mut bytes = Vec::new();
    let mut pages = 0usize;
    loop {
        let page = read_artifact_page(
            &config,
            &reference,
            cursor.as_deref(),
            ArtifactPageLimit::Bytes(4096),
        )?;
        bytes.extend_from_slice(page.content.as_bytes());
        pages += 1;
        if page.complete {
            break;
        }
        cursor = Some(
            page.next_cursor
                .context("unfinished complete artifact page has no cursor")?,
        );
    }
    ensure!(
        pages > 1
            && u64::try_from(bytes.len())? == artifact.artifact_bytes
            && hex::encode(Sha256::digest(&bytes)) == artifact.sha256,
        "complete artifact paging lost bytes or changed the original full-file SHA"
    );
    Ok(
        json!({"pages":pages,"byte_length":bytes.len(),"sha256":artifact.sha256,
        "resolved_path":resolved.path,"trusted_root":resolved.root,"source_fallback_used":false}),
    )
}

#[cfg(feature = "test-utils")]
fn exercise_public_artifact_backup(
    captured: &echo_agent_app_core::api::state::ScopedChatRuntime,
    root: &Path,
    tool_artifact: &ToolOutputArtifactRef,
) -> Result<Value> {
    let database = captured.sqlite_database().map_err(anyhow::Error::msg)?;
    let scope = captured.execution_scope().workspace_id().to_string();
    let application_backup_root = root.join("application-backup-package");
    echo_agent_app_core::api::application_backup::create_application_backup(
        captured,
        &application_backup_root,
    )?;
    let verified_backup = echo_agent_app_core::api::application_backup::VerifiedApplicationBackup::open_restored_root(
        &application_backup_root,
    )?
    .context("production application backup did not open")?;
    ensure!(
        verified_backup.matches_database(&database)? && verified_backup.scope_id()? == scope,
        "application package changed its captured database or workspace identity"
    );
    use echo_agent_app_core::api::application_backup::{
        ManagedFileKind, VerifiedApplicationFileResolver,
    };
    let package_artifact = VerifiedApplicationFileResolver::resolve(
        verified_backup.as_ref(),
        ManagedFileKind::ToolOutput,
        &tool_artifact.path,
        tool_artifact.artifact_bytes,
        &tool_artifact.sha256,
    )?
    .context("production manifest did not map the actual tool output")?;
    ensure!(
        file_sha256(&package_artifact.path)? == tool_artifact.sha256,
        "package resolver changed the original tool output"
    );
    let restored_root = root.join("restored-application-data");
    echo_agent_app_core::api::application_backup::restore_application_backup(
        &application_backup_root,
        &restored_root,
    )?;
    let restored_backup = echo_agent_app_core::api::application_backup::VerifiedApplicationBackup::open_restored_root(
        &restored_root,
    )?
    .context("restored application data root lost its manifest")?;
    let restored_receipt = inspect_application_snapshot(&restored_root.join("state.sqlite"))?;
    ensure!(
        restored_receipt.database_id == database.database_id()
            && restored_receipt.product_data_generation == database.product_data_generation()
            && restored_backup.matches_database(&database)?,
        "package restore changed original SQLite identity"
    );
    let restored_artifact = VerifiedApplicationFileResolver::resolve(
        restored_backup.as_ref(),
        ManagedFileKind::ToolOutput,
        &tool_artifact.path,
        tool_artifact.artifact_bytes,
        &tool_artifact.sha256,
    )?
    .context("restored package did not resolve the canonical tool output")?;
    ensure!(
        file_sha256(&restored_artifact.path)? == tool_artifact.sha256,
        "restored package tool output SHA changed"
    );

    let package_pages = verify_complete_managed_artifact(verified_backup.as_ref(), tool_artifact)?;
    let restored_pages = verify_complete_managed_artifact(restored_backup.as_ref(), tool_artifact)?;
    Ok(
        json!({"package_root":application_backup_root,"restored_data_root":restored_root,
        "manifest_scope":scope,"database_id":restored_receipt.database_id,
        "tool_output_original_path":tool_artifact.path,"tool_output_restored_path":restored_artifact.path,
        "tool_output_sha256":tool_artifact.sha256,"source_fallback_used":false,
        "package_full_artifact_paging":package_pages,"restored_full_artifact_paging":restored_pages}),
    )
}

fn file_sha256(path: &Path) -> Result<String> {
    Ok(hex::encode(Sha256::digest(fs::read(path)?)))
}

/// A complete table/index/trigger/view manifest is checked before any owner
/// can run CREATE IF NOT EXISTS and accidentally mask a missing app table.
fn schema_inventory(
    connection: &echo_agent::sqlite::rusqlite::Connection,
) -> echo_agent::error::Result<Value> {
    let mut statement = connection.prepare("SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name").map_err(error)?;
    let rows = statement
        .query_map([], |row| {
            Ok(
                json!({"type":row.get::<_,String>(0)?,"name":row.get::<_,String>(1)?,
        "table":row.get::<_,String>(2)?,"sql":row.get::<_,Option<String>>(3)?}),
            )
        })
        .map_err(error)?;
    Ok(Value::Array(
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(error)?,
    ))
}

fn manifest_field<'a>(manifest: &'a Value, name: &str) -> Result<&'a Value> {
    manifest
        .get(name)
        .with_context(|| format!("backup manifest field {name}"))
}
fn manifest_text<'a>(manifest: &'a Value, name: &str) -> Result<&'a str> {
    manifest_field(manifest, name)?
        .as_str()
        .with_context(|| format!("backup manifest string {name}"))
}

fn read_tool_output_from_verified_package(
    repository: &ToolExecutionRepository,
    scope: &str,
    detail_ref: &str,
    resolver: &dyn echo_agent_app_core::api::application_backup::VerifiedApplicationFileResolver,
) -> Result<String> {
    let mut cursor = None;
    let mut output = String::new();
    loop {
        let page = repository.read_output_with_resolver(
            scope,
            detail_ref,
            cursor.as_deref(),
            4096,
            Some(resolver),
        )?;
        for chunk in page.chunks {
            output.push_str(&chunk.text);
        }
        if page.complete {
            return Ok(output);
        }
        cursor = Some(
            page.next_cursor
                .context("unfinished tool output page has no cursor")?,
        );
    }
}

/// Mandatory actual-driver identity and full-file/stream witnesses. This is
/// shared by the first independent restore and both rebackup child phases.
#[cfg(feature = "test-utils")]
fn verify_public_artifact_contract(
    repository: &ToolExecutionRepository,
    scope: &str,
    resolver: &dyn echo_agent_app_core::api::application_backup::VerifiedApplicationFileResolver,
    public: &Value,
    original_path_unavailable: bool,
) -> Result<Value> {
    ensure!(
        public.get("ordinary_no_plan").and_then(Value::as_bool) == Some(true)
            && manifest_text(public, "scope")? == scope
            && manifest_text(public, "database_id")? == repository.database_id()?,
        "real shell artifact contract belongs to another execution/database scope"
    );
    let artifact: ToolOutputArtifactRef =
        serde_json::from_value(manifest_field(public, "canonical_artifact")?.clone())?;
    if original_path_unavailable {
        ensure!(
            !artifact.path.exists(),
            "restore still has access to the original real shell artifact path"
        );
    }
    let owner = ToolExecutionOwner::Chat {
        message_id: manifest_text(public, "turn_id")?.to_string(),
    };
    let summary = repository
        .checked_summary_for(scope, &owner, manifest_text(public, "call_id")?)?
        .context("restored actual shell call identity")?;
    ensure!(
        summary.detail_ref == manifest_text(public, "tool_detail_ref")?
            && serde_json::to_value(&summary)?
                == *manifest_field(public, "canonical_tool_summary")?,
        "restore changed the original shell call/detail/owner identity"
    );
    let detail = repository.detail_manifest(scope, &summary.detail_ref)?;
    ensure!(serde_json::to_value(&detail)? == *manifest_field(public,"canonical_tool_detail")?
        && detail.result.as_ref().is_some_and(|result|result.success && result.artifact.as_ref() == Some(&artifact)),
        "restore changed the original real shell result or raw artifact reference");
    let full_artifact = verify_complete_managed_artifact(resolver, &artifact)?;
    let stream =
        read_tool_output_from_verified_package(repository, scope, &summary.detail_ref, resolver)?;
    let stream_sha256 = hex::encode(Sha256::digest(stream.as_bytes()));
    ensure!(
        u64::try_from(stream.len())?
            == manifest_field(public, "stream_bytes")?
                .as_u64()
                .context("original shell stream bytes")?
            && stream_sha256 == manifest_text(public, "stream_sha256")?
            && stream_sha256 == manifest_text(public, "source_sha256")?,
        "restore changed complete original shell stdout stream bytes/SHA"
    );
    Ok(
        json!({"detail_ref":summary.detail_ref,"call_id":summary.call_id,"original_path_unavailable":original_path_unavailable,
        "full_artifact":full_artifact,"stream_bytes":stream.len(),"stream_sha256":stream_sha256,"raw_reference_unchanged":true}),
    )
}

async fn seed_rebackup_resources(
    captured: &echo_agent_app_core::api::state::ScopedChatRuntime,
    label: &str,
) -> Result<Value> {
    use base64::Engine;
    use echo_agent_app_core::api::{
        attachments::{AttachmentRef, save_attachment},
        prepared_turn::{PreparedUserTurn, UserTurnInput},
        types::{AttachmentData, AttachmentSource},
    };
    let conversation_id = format!("rebackup-{label}-conversation");
    let run_id = format!("rebackup-{label}-run");
    let call_id = format!("rebackup-{label}-output");
    let conversations = captured
        .conversation_store()
        .context("rebackup conversation owner")?;
    conversations
        .create_conversation(conversation(&conversation_id))
        .await?;
    let tasks = captured
        .task_runtime()
        .context("rebackup TaskRuntime owner")?;
    tasks.create_run(
        &run_id,
        captured.execution_scope().workspace_id(),
        &conversation_id,
        &format!("rebackup-{label}-root"),
        DomainProfile::General,
        "retain managed resources",
        "rebackup-fixture",
        AttendedMode::Attended,
    )?;
    let attachment_body = format!("{label}: 原路径附件🙂");
    let attachment_data = AttachmentData {
        name: format!("{label}-upload.txt"),
        mime_type: "text/plain".into(),
        data: base64::engine::general_purpose::STANDARD.encode(attachment_body.as_bytes()),
        size: u64::try_from(attachment_body.len())?,
        source: AttachmentSource::Upload,
    };
    let attachment_path = save_attachment(&attachment_data, &captured.uploads_dir())?;
    let attachment = AttachmentRef::from_saved(attachment_path, &attachment_data);
    tasks.set_run_attachments(&run_id, std::slice::from_ref(&attachment))?;
    let spill_body = format!("{label}: 用户原始长文本🙂\n").repeat(2048);
    let spill_dir = captured.user_input_spill_dir();
    let prepared = PreparedUserTurn::build(UserTurnInput {
        text: &spill_body,
        attachments: &[],
        spill_dir: &spill_dir,
        conversation_id: Some(&conversation_id),
        turn_id: Some(label),
    })?;
    ensure!(
        prepared.resources.len() == 1,
        "rebackup input must use its actual spill resource"
    );
    let spill = prepared.resources[0].clone();
    ensure!(
        spill.bytes == u64::try_from(spill_body.len())?
            && spill.sha256.as_deref()
                == Some(hex::encode(Sha256::digest(spill_body.as_bytes())).as_str()),
        "prepared spill did not retain original bytes/SHA"
    );
    conversations
        .save_messages(
            &conversation_id,
            &memory::project_messages(&conversation_id, &[prepared.to_message()?])?,
        )
        .await?;
    let artifact_config = captured.artifact_config().threshold_bytes(1);
    let tool_body = format!("{label}: 已保存的工具输出🙂\n").repeat(512);
    let mut artifact = persist_tool_output(
        artifact_config.clone(),
        ToolOutputArtifactIdentity {
            conversation_id: Some(conversation_id.clone()),
            run_id: Some(run_id.clone()),
            call_id: call_id.clone(),
            tool_name: "synthetic_rebackup_output".into(),
        },
        &tool_body,
    )?
    .context("rebackup tool output spill")?;
    // A legitimate repeated filename in a new data root must preserve both
    // original aliases. Bind this real file path before saving its ToolResult.
    let repeated_name = artifact_config.root_dir.join("report.txt");
    ensure!(
        !repeated_name.exists(),
        "same-name output fixture would replace an existing file"
    );
    fs::rename(&artifact.path, &repeated_name)?;
    artifact.path = repeated_name;
    let tools = captured.tool_executions();
    tools.register_artifact_config(artifact_config);
    let owner = ToolExecutionOwner::Chat {
        message_id: format!("rebackup-{label}-message"),
    };
    let invocation = ToolInvocation {
        requested_name: "synthetic_rebackup_output".into(),
        requested_args: json!({"label":label}),
        name: "synthetic_rebackup_output".into(),
        args: json!({"label":label}),
        rewrites: Vec::new(),
    };
    let started = tools.project_start(
        captured.execution_scope().workspace_id(),
        owner.clone(),
        Some(&conversation_id),
        Some(&run_id),
        &call_id,
        &invocation,
    )?;
    let mut result = echo_agent::tools::ToolResult::success("retained fixture output");
    result.artifact = Some(artifact.clone());
    tools.project_finish(
        captured.execution_scope().workspace_id(),
        &owner,
        &call_id,
        &result,
    )?;
    Ok(
        json!({"run_id":run_id,"conversation_id":conversation_id,"attachment":attachment,
        "attachment_bytes":attachment_data.size,"attachment_sha256":hex::encode(Sha256::digest(attachment_body.as_bytes())),
        "spill":spill,"spill_body_sha256":hex::encode(Sha256::digest(spill_body.as_bytes())),
        "stored_messages":conversations.get_messages(&conversation_id).await?,
        "run_attachments":tasks.get_run(&run_id)?.context("seeded Run missing")?.attachments,
        "tool_detail_ref":started.summary.detail_ref,"tool_artifact":artifact,
        "tool_detail":tools.detail_manifest(captured.execution_scope().workspace_id(), &started.summary.detail_ref)?,
        "tool_body_sha256":hex::encode(Sha256::digest(tool_body.as_bytes()))}),
    )
}

async fn verify_rebackup_resources(
    captured: &echo_agent_app_core::api::state::ScopedChatRuntime,
    expected: &Value,
    original_paths_unavailable: bool,
) -> Result<Value> {
    use echo_agent::tools::files::artifact::{ArtifactPageLimit, read_artifact_page};
    use echo_agent_app_core::api::{
        attachments::AttachmentRef,
        prepared_turn::{InputResourceRef, PreparedUserTurn, UserTurnInput},
    };
    let tasks = captured
        .task_runtime()
        .context("rebackup read TaskRuntime")?;
    let run_id = manifest_text(expected, "run_id")?;
    let conversation_id = manifest_text(expected, "conversation_id")?;
    let run = tasks
        .get_run(run_id)?
        .context("rebackup original Run missing")?;
    ensure!(
        serde_json::to_value(&run.attachments)? == *manifest_field(expected, "run_attachments")?,
        "rebackup rewrote the original TaskRun attachment refs"
    );
    let conversations = captured
        .conversation_store()
        .context("rebackup read conversation owner")?;
    ensure!(
        serde_json::to_value(conversations.get_messages(conversation_id).await?)?
            == *manifest_field(expected, "stored_messages")?,
        "rebackup rewrote original canonical message/raw refs"
    );
    let attachment: AttachmentRef =
        serde_json::from_value(manifest_field(expected, "attachment")?.clone())?;
    let spill: InputResourceRef =
        serde_json::from_value(manifest_field(expected, "spill")?.clone())?;
    let artifact: ToolOutputArtifactRef =
        serde_json::from_value(manifest_field(expected, "tool_artifact")?.clone())?;
    if original_paths_unavailable {
        for path in [&attachment.path, &spill.path, &artifact.path] {
            ensure!(
                !path.exists(),
                "rebackup verification can still access original path {}",
                path.display()
            );
        }
    }
    let resolver = captured
        .verified_application_file_resolver()
        .map_err(anyhow::Error::msg)?
        .context("rebackup captured manifest resolver")?;
    let spill_dir = captured.user_input_spill_dir();
    let prepared = PreparedUserTurn::build_with_resolver(
        UserTurnInput {
            text: "read the saved attachment",
            attachments: std::slice::from_ref(&attachment),
            spill_dir: &spill_dir,
            conversation_id: Some("rebackup-read"),
            turn_id: Some(run_id),
        },
        Some(resolver.as_ref()),
    )?;
    let attachment_result = &prepared.resources[0];
    ensure!(
        attachment_result.bytes
            == manifest_field(expected, "attachment_bytes")?
                .as_u64()
                .context("attachment size")?
            && attachment_result.sha256.as_deref()
                == Some(manifest_text(expected, "attachment_sha256")?),
        "PreparedUserTurn did not read the exact saved attachment through the captured resolver"
    );
    let resolved = resolver
        .resolve_artifact_reference(&spill.path, spill.sha256.as_deref())?
        .context("rebackup user-input spill mapping")?;
    ensure!(
        resolved.byte_length == spill.bytes
            && Some(resolved.sha256.as_str()) == spill.sha256.as_deref(),
        "rebackup user-input reference changed its length/SHA"
    );
    let mut config = captured.artifact_config();
    config.root_dir = resolved.root;
    let reference = ToolOutputArtifactRef {
        path: resolved.path,
        artifact_bytes: spill.bytes,
        payload_bytes: spill.bytes,
        sha256: resolved.sha256,
        retention: artifact.retention.clone(),
    };
    let mut cursor = None;
    let mut spill_bytes = Vec::new();
    let mut pages = 0usize;
    loop {
        let page = read_artifact_page(
            &config,
            &reference,
            cursor.as_deref(),
            ArtifactPageLimit::Bytes(4096),
        )?;
        spill_bytes.extend_from_slice(page.content.as_bytes());
        pages += 1;
        if page.complete {
            break;
        }
        cursor = Some(
            page.next_cursor
                .context("unfinished restored spill has no cursor")?,
        );
    }
    ensure!(
        pages > 1
            && hex::encode(Sha256::digest(&spill_bytes))
                == manifest_text(expected, "spill_body_sha256")?,
        "Framework artifact paging changed the stored user-input spill"
    );
    let tools = captured.tool_executions();
    let detail_ref = manifest_text(expected, "tool_detail_ref")?;
    ensure!(
        serde_json::to_value(
            tools.detail_manifest(captured.execution_scope().workspace_id(), detail_ref)?
        )? == *manifest_field(expected, "tool_detail")?,
        "rebackup rewrote canonical ToolResult or original artifact ref"
    );
    let output = read_tool_output_from_verified_package(
        &tools,
        captured.execution_scope().workspace_id(),
        detail_ref,
        resolver.as_ref(),
    )?;
    ensure!(
        hex::encode(Sha256::digest(output.as_bytes()))
            == manifest_text(expected, "tool_body_sha256")?,
        "ToolRepo restored paging changed original output"
    );
    prepared.cleanup_resources(&spill_dir)?;
    ensure!(
        serde_json::to_value(
            tasks
                .get_run(run_id)?
                .context("read changed original Run")?
                .attachments
        )? == *manifest_field(expected, "run_attachments")?,
        "reading rebound persisted original refs"
    );
    Ok(
        json!({"run_id":run_id,"attachment_sha256":manifest_text(expected,"attachment_sha256")?,
        "spill_sha256":manifest_text(expected,"spill_body_sha256")?,"spill_pages":pages,
        "tool_output_sha256":manifest_text(expected,"tool_body_sha256")?,"original_paths_unavailable":original_paths_unavailable}),
    )
}

const ORIGINAL_HOT_MEMORY: &str = "# Memory\n\n- Release notes use the project template.\n";
const REVISED_HOT_MEMORY: &str =
    "# Memory\n\n- Production release notes include a rollback section.\n";
const ORIGINAL_LEARNED_RULES: &str =
    "# Agent Rules\n\n- Production releases require confirmation.\n";

fn verify_restored_memory_files(
    data_root: &Path,
    hot_memory: &str,
    learned_rules: Option<&str>,
) -> Result<()> {
    ensure!(
        fs::read_to_string(data_root.join("MEMORY.md"))? == hot_memory,
        "restored hot memory differs at the active data root"
    );
    let rules_path = data_root.join("learned-rules.md");
    match learned_rules {
        Some(expected) => ensure!(
            fs::read_to_string(&rules_path)? == expected,
            "restored learned rules differ at the active data root"
        ),
        None => ensure!(
            matches!(fs::symlink_metadata(&rules_path), Err(error) if error.kind() == std::io::ErrorKind::NotFound),
            "a deleted learned-rules file reappeared after the second restore"
        ),
    }
    Ok(())
}

async fn rebackup_production_probe(restore_user: &Path, scenario: &Value) -> Result<Value> {
    use echo_agent_app_core::api::runtime::{
        ApplicationLifecycleOwner, ApplicationLifecycleReason,
    };
    let conversations = infra::create_conversation_store_in(restore_user)?;
    let runtime_state = infra::create_runtime_state_store_in(restore_user)?;
    let database = database(conversations.as_ref())?;
    let scope = manifest_text(scenario, "scope")?;
    let memory = Arc::new(memory::SqliteMemoryKv::new(database.clone(), scope)?);
    let review = Arc::new(
        ReviewIntegration::new_scoped(
            ReviewConfig::default(),
            restore_user.to_path_buf(),
            memory,
            scope.to_string(),
            "global".to_string(),
        )
        .with_evolution_store(Arc::new(EvolutionStore::new(database.clone(), scope)?)),
    );
    let created = infra::create_agent_with_diagnostics(
        &AgentCreateParams {
            model: Some("synthetic-model".into()),
            system_prompt: Some("Passive isolated backup verification.".into()),
            conversation_store: Some(conversations.clone()),
            state_store: Some(runtime_state.clone()),
            product_data_io: Some(ProductDataIoService::new()),
            ..Default::default()
        },
        &config(),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let command_runtime = created.command_cell_runtime;
    let primary = AgentHandle::new(created.agent);
    #[cfg(feature = "test-utils")]
    let model = Arc::new(echo_agent::testing::MockLlmClient::new());
    #[cfg(feature = "test-utils")]
    {
        let bound = model.clone();
        primary
            .write(move |agent| agent.set_llm_client(bound))
            .await;
    }
    let state = AppState::from_shared(
        primary.clone(),
        Some(created.model_consumers),
        Arc::new(HitlDispatcher::new()),
        Some(conversations.clone()),
        Some(runtime_state.clone()),
        config(),
        Arc::new(McpConfigRuntime::from_snapshot(
            restore_user.join("mcp.json"),
            Default::default(),
        )),
        ProductDataIoService::new(),
    )?
    .with_command_cell_runtime(command_runtime.clone())?
    .with_review_integration(Some(review));
    let mut lifecycle = ApplicationLifecycleOwner::new(echo_agent::agent::CancellationToken::new());
    lifecycle.bind_primary_agent(primary.clone());
    lifecycle.bind_command_cell_runtime(command_runtime.clone());
    lifecycle.bind_task_runtime(
        state
            .tasks
            .runtime
            .as_ref()
            .context("rebackup original task owner")?
            .clone(),
    );
    let result: Result<Value> = Box::pin(async {
        let captured = state.workspace_access().chat_runtime_for_scope(scope).await?;
        ensure!(captured.sqlite_database().map_err(anyhow::Error::msg)?.same_owner(&database),
            "rebackup production assembly lost the original database owner");
        let old = manifest_field(scenario,"old_resources")?;
        let old_read = verify_rebackup_resources(&captured,old,true).await?;
        #[cfg(feature="test-utils")]
        let public_artifact_read = {
            let resolver = captured.verified_application_file_resolver().map_err(anyhow::Error::msg)?
                .context("rebackup captured real shell artifact resolver")?;
            verify_public_artifact_contract(&captured.tool_executions(),scope,resolver.as_ref(),
                manifest_field(scenario,"public_artifact_driver_contract")?,true)?
        };
        #[cfg(not(feature="test-utils"))]
        let public_artifact_read = json!({"status":"not_measured","reason":"program built without test-utils"});
        let pending_target: AgentAddress = serde_json::from_value(manifest_field(scenario,"target")?.clone())?;
        let pending_before = state.agent_router.pending(&pending_target).await?;
        ensure!(serde_json::to_value(&pending_before)? == *manifest_field(scenario,"router_pending")?,
            "passive rebackup assembly changed original Pending delivery");
        let side_target: AgentAddress = serde_json::from_value(manifest_field(scenario,"side_target")?.clone())?;
        ensure!(serde_json::to_value(state.agent_router.pending(&side_target).await?)?
            == *manifest_field(scenario,"side_pending")?, "passive rebackup assembly consumed the original Side prompt");
        ensure!(serde_json::to_value(state.agent_router.list_groups().await?)?
            == *manifest_field(scenario,"router_groups")?, "passive rebackup assembly changed original Agent/Side relations");
        let phase = manifest_text(scenario,"rebackup_phase")?;
        let details = if phase == "create" {
            ensure!(sql_counts(&database)? == *manifest_field(scenario,"base_counts")?,
                "passive R1 construction changed original business row counts");
            let new = seed_rebackup_resources(&captured,"new").await?;
            let new_counts = sql_counts(&database)?;
            verify_rebackup_resources(&captured,old,true).await?;
            let installed = echo_agent_app_core::api::application_backup::VerifiedApplicationBackup::capture_managed_files(
                restore_user,&database)?.context("first restore mapping missing")?;
            let inherited = installed.manifest().scopes[0].managed_files.first()
                .context("first restore has no carried file")?;
            let inherited_path = restore_user.join(&inherited.relative_path);
            let original_bytes = fs::read(&inherited_path)?;
            let negative_root = restore_user.parent().context("negative evidence parent")?;
            let damaged_bytes = b"retained corrupt inherited-file negative control";
            fs::write(negative_root.join("rebackup-damaged-source.bin"),damaged_bytes)?;
            fs::write(&inherited_path,damaged_bytes)?;
            let damaged_destination = negative_root.join("rebackup-must-not-publish-damaged");
            let damaged_result = echo_agent_app_core::api::application_backup::create_application_backup(
                &captured,&damaged_destination);
            fs::write(&inherited_path,&original_bytes)?;
            let damaged_error = damaged_result.expect_err("rebackup published a corrupted inherited file");
            ensure!(!damaged_destination.exists(),"bad inherited source left a published package");
            let missing_evidence = negative_root.join("rebackup-retained-missing-source.bin");
            fs::rename(&inherited_path,&missing_evidence)?;
            let missing_destination = negative_root.join("rebackup-must-not-publish-missing");
            let missing_result = echo_agent_app_core::api::application_backup::create_application_backup(
                &captured,&missing_destination);
            fs::rename(&missing_evidence,&inherited_path)?;
            let missing_error = missing_result.expect_err("rebackup published a missing inherited file");
            ensure!(!missing_destination.exists(),"missing inherited source left a published package");
            ensure!(file_sha256(&inherited_path)? == inherited.sha256,"negative control changed original retained bytes");
            verify_restored_memory_files(
                restore_user, ORIGINAL_HOT_MEMORY, Some(ORIGINAL_LEARNED_RULES),
            )?;
            fs::write(restore_user.join("MEMORY.md"), REVISED_HOT_MEMORY)?;
            fs::remove_file(restore_user.join("learned-rules.md"))?;
            let destination = PathBuf::from(manifest_text(scenario,"b2")?);
            echo_agent_app_core::api::application_backup::create_application_backup(&captured,&destination)?;
            let package = echo_agent_app_core::api::application_backup::VerifiedApplicationBackup::open_restored_root(&destination)?
                .context("second backup package failed full inspection")?;
            #[cfg(feature="test-utils")]
            let _b2_real_artifact = verify_public_artifact_contract(&captured.tool_executions(),scope,package.as_ref(),
                manifest_field(scenario,"public_artifact_driver_contract")?,true)?;
            for inherited in &installed.manifest().scopes[0].managed_files {
                ensure!(package.manifest().scopes[0].managed_files.contains(inherited),
                    "second backup lost an original manifest alias: {}",inherited.original_path.display());
            }
            let old_output: ToolOutputArtifactRef = serde_json::from_value(manifest_field(old,"tool_artifact")?.clone())?;
            let new_output: ToolOutputArtifactRef = serde_json::from_value(manifest_field(&new,"tool_artifact")?.clone())?;
            ensure!(old_output.path.file_name() == new_output.path.file_name()
                && old_output.path != new_output.path && old_output.sha256 != new_output.sha256,
                "rebackup must exercise same-name, different-alias, different-byte tool outputs");
            let original_entry = package.manifest().scopes[0].managed_files.iter()
                .find(|file|file.original_path == old_output.path).context("old same-name alias missing")?;
            let current_entry = package.manifest().scopes[0].managed_files.iter()
                .find(|file|file.original_path == new_output.path).context("new same-name alias missing")?;
            ensure!(original_entry.relative_path != current_entry.relative_path,
                "different same-name aliases share one package target");
            ensure!(sql_counts(&database)? == new_counts,"rebackup or negative controls wrote canonical database rows");
            json!({"b2":destination,"old_resources":old,"new_resources":new,
                "database_id":database.database_id(),"counts":sql_counts(&database)?,
                "manifest":package.manifest(),"pending":pending_before,
                "same_name_output":{"old_alias":old_output.path,"new_alias":new_output.path,
                    "old_package_path":original_entry.relative_path,"new_package_path":current_entry.relative_path,
                    "old_sha256":old_output.sha256,"new_sha256":new_output.sha256},
                "bad_source_controls":{"damaged_error":format!("{damaged_error:#}"),
                    "damaged_bytes":negative_root.join("rebackup-damaged-source.bin"),
                    "missing_error":format!("{missing_error:#}"),"both_destinations_unpublished":true}})
        } else {
            ensure!(phase == "read", "unknown rebackup verification phase");
            for root in manifest_field(scenario,"unavailable_roots")?.as_array().context("unavailable roots")? {
                ensure!(!Path::new(root.as_str().context("unavailable root path")?).exists(),
                    "second restore still has an earlier source/package root");
            }
            let new_read = verify_rebackup_resources(&captured,manifest_field(scenario,"new_resources")?,true).await?;
            ensure!(sql_counts(&database)? == *manifest_field(scenario,"counts")?, "second restore changed exact row counts");
            verify_restored_memory_files(restore_user, REVISED_HOT_MEMORY, None)?;
            json!({"old":old_read,"new":new_read,"old_and_new_three_kinds_read":true,
                "edited_hot_memory_and_removed_rule_verified":true})
        };
        ensure!(serde_json::to_value(state.agent_router.pending(&pending_target).await?)?
            == *manifest_field(scenario,"router_pending")?, "rebackup consumed a Pending message");
        ensure!(serde_json::to_value(state.agent_router.pending(&side_target).await?)?
            == *manifest_field(scenario,"side_pending")?, "rebackup consumed the original Side prompt");
        ensure!(serde_json::to_value(state.agent_router.list_groups().await?)?
            == *manifest_field(scenario,"router_groups")?, "rebackup changed original Agent/Side relations");
        #[cfg(feature="test-utils")]
        ensure!(model.call_count() == 0, "passive backup probe unexpectedly invoked a model");
        Ok(json!({"details":details,"public_artifact_driver":public_artifact_read,"assembly":"original production factory/AppState/command runtime/LifecycleOwner; scheduler and delivery services not started",
            "background_services_started":false,"old_effects_replayed":false}))
    }).await;
    let settled = lifecycle
        .settle(ApplicationLifecycleReason::Shutdown, None)
        .await
        .wait_final()
        .await;
    let clean = settled.is_clean();
    let settlement = format!("{settled:?}");
    drop(settled);
    drop(state);
    drop(primary);
    drop(command_runtime);
    drop(conversations);
    drop(runtime_state);
    drop(database);
    match result {
        Ok(mut report) => {
            ensure!(clean, "passive rebackup lifecycle failed: {settlement}");
            report["lifecycle"] = json!({"clean":true,"receipt":settlement});
            Ok(report)
        }
        Err(error) => Err(error.context(format!("lifecycle clean={clean}: {settlement}"))),
    }
}

fn run_restore_probe(
    root: &Path,
    restore_user: &Path,
    manifest: &Path,
    label: &str,
) -> Result<Value> {
    let report_path = root.join(format!("restore-{label}.report.json"));
    ensure!(!report_path.exists(), "restore probe evidence exists");
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "restore_business_backup_probe",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("ECHO_SQLITE_BACKUP_RESTORE_USER", restore_user)
        .env("ECHO_SQLITE_BACKUP_MANIFEST", manifest)
        .env("ECHO_SQLITE_BACKUP_RESTORE_REPORT", &report_path)
        .env("EKO_DATA_DIR", restore_user)
        .env_remove("ECHO_SQLITE_ACCEPTANCE_ROOT")
        .output()?;
    let stdout = root.join(format!("restore-{label}.stdout.log"));
    let stderr = root.join(format!("restore-{label}.stderr.log"));
    fs::write(&stdout, &output.stdout)?;
    fs::write(&stderr, &output.stderr)?;
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        output.status.signal()
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let mut receipt = json!({"label":label,"exit_code":output.status.code(),"signal":signal,"stdout":stdout,"stderr":stderr,
        "stdout_sha256":hex::encode(Sha256::digest(&output.stdout)),"stderr_sha256":hex::encode(Sha256::digest(&output.stderr)),"report":report_path});
    if output.status.success() {
        receipt["result"] = serde_json::from_slice(&fs::read(&report_path)?)?;
    }
    fs::write(
        root.join(format!("restore-{label}.receipt.json")),
        serde_json::to_vec_pretty(&receipt)?,
    )?;
    ensure!(
        output.status.success(),
        "independent restore probe had a non-success natural exit; see raw receipt"
    );
    Ok(receipt)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "internal independent-process backup restore probe; only invoked by the exact acceptance test"]
async fn restore_business_backup_probe() -> Result<()> {
    let restore_user = PathBuf::from(std::env::var("ECHO_SQLITE_BACKUP_RESTORE_USER")?);
    let manifest_path = PathBuf::from(std::env::var("ECHO_SQLITE_BACKUP_MANIFEST")?);
    let report_path = PathBuf::from(std::env::var("ECHO_SQLITE_BACKUP_RESTORE_REPORT")?);
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("workspace")?;
    ensure!(
        restore_user.is_absolute()
            && restore_user.starts_with(workspace.join(".echo-semantic/local")),
        "restore must stay inside explicit test evidence"
    );
    ensure!(
        manifest_path.starts_with(workspace.join(".echo-semantic/local"))
            && report_path.starts_with(workspace.join(".echo-semantic/local")),
        "manifest/report outside test evidence"
    );
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    let source_database = PathBuf::from(manifest_text(&manifest, "source_database_path")?);
    ensure!(
        !source_database.exists(),
        "original source database must be unavailable during restore"
    );
    let restored_database_path = restore_user.join("state.sqlite");
    ensure!(
        restored_database_path.is_file(),
        "restore probe must not create a new database"
    );
    if manifest.get("rebackup_phase").is_some() {
        let report = rebackup_production_probe(&restore_user, &manifest).await?;
        fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
        println!("restored-rebackup={report}");
        return Ok(());
    }
    let verified_backup =
        echo_agent_app_core::api::application_backup::VerifiedApplicationBackup::open_restored_root(
            &restore_user,
        )?
        .context("restored application package manifest missing")?;
    verify_restored_memory_files(
        &restore_user,
        ORIGINAL_HOT_MEMORY,
        Some(ORIGINAL_LEARNED_RULES),
    )?;
    let typed_inventory =
        echo_agent_app_core::api::state::inspect_run_component_file(&restored_database_path)
            .map_err(|error| {
                let category = if error.to_string().contains("business schema") {
                    "RESTORE_COMPONENT_REJECTED"
                } else {
                    "RESTORE_ROW_INVENTORY_REJECTED"
                };
                anyhow::anyhow!("{category}: {error:#}")
            })?;
    {
        let connection = echo_agent::sqlite::rusqlite::Connection::open_with_flags(
            &restored_database_path,
            echo_agent::sqlite::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        ensure!(
            schema_inventory(&connection)? == *manifest_field(&manifest, "schema")?,
            "RESTORE_SCHEMA_REJECTED: complete Echo business schema/index manifest mismatch"
        );
    }
    ensure!(
        serde_json::to_value(&typed_inventory)? == *manifest_field(&manifest, "row_inventory")?,
        "RESTORE_ROW_INVENTORY_REJECTED: row inventory differs from original snapshot"
    );
    let inspected = inspect_application_snapshot(&restored_database_path)?;
    ensure!(
        inspected.database_id == manifest_text(&manifest, "database_id")?,
        "restore identity mismatch"
    );
    let conversations = infra::create_conversation_store_in(&restore_user)?;
    let runtime = infra::create_runtime_state_store_in(&restore_user)?;
    let database = database(conversations.as_ref())?;
    let scope = manifest_text(&manifest, "scope")?;
    ensure!(
        verified_backup.matches_database(&database)? && verified_backup.scope_id()? == scope,
        "restored package database or scope identity changed"
    );
    let expected = manifest_field(&manifest, "expected")?;
    let tasks = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), scope)?;
    let run = tasks
        .get_run("acceptance-run")
        .map_err(|error| anyhow::anyhow!("RESTORE_TASK_CURRENT_REJECTED: {error}"))?
        .context("RESTORE_TASK_CURRENT_REJECTED: TaskRun missing")?;
    ensure!(
        serde_json::to_value(run)? == *manifest_field(expected, "task_run")?,
        "RESTORE_TASK_CURRENT_REJECTED: current row differs"
    );
    println!("restored-domain=TaskRuntime");
    let checkpoint = runtime
        .get_checkpoint("acceptance-main")
        .await?
        .context("restore checkpoint")?;
    ensure!(
        serde_json::to_value(checkpoint.restore_runtime_payload()?.messages)?
            == *manifest_field(expected, "checkpoint_messages")?,
        "restore typed checkpoint differs"
    );
    let messages = conversations.get_messages("acceptance-main").await?;
    ensure!(messages.len() == 2, "restore transcript missing");
    let side_id = manifest_text(expected, "side_conversation_id")?;
    ensure!(
        conversations.get_conversation(side_id).await?.is_some(),
        "restore Side snapshot missing"
    );
    println!("restored-domain=Conversation/typed checkpoint/Side snapshot");
    let chat = Arc::new(
        echo_agent_app_core::api::chat_event_log::ChatEventLog::from_database(database.clone())?,
    );
    let address = ConversationInputAddress {
        workspace_id: scope.to_string(),
        conversation_id: "acceptance-main".to_string(),
    };
    ensure!(
        serde_json::to_value(chat.conversation_input_frontier(&address).await?)?
            == *manifest_field(expected, "chat_frontier")?,
        "restore chat current queue differs"
    );
    println!("restored-domain=Chat control");
    let router = echo_agent_app_core::api::agent_router::AgentRouter::with_database(
        restore_user.join("agent-router"),
        database.clone(),
    )?;
    let target: AgentAddress = serde_json::from_value(manifest_field(expected, "target")?.clone())?;
    ensure!(
        router.target_exists(&target).await?,
        "restore target discovery missing"
    );
    ensure!(
        serde_json::to_value(router.pending(&target).await?)?
            == *manifest_field(expected, "router_pending")?,
        "restore delivery current row differs"
    );
    ensure!(
        serde_json::to_value(router.list_groups().await?)?
            == *manifest_field(expected, "router_groups")?,
        "restore Agent/Side relations differ"
    );
    println!("restored-domain=Agent delivery/discovery/groups");
    let schedule = open_business_schedule_store(&database)?;
    let occurrence = schedule
        .load_occurrence(manifest_text(expected, "occurrence_id")?)?
        .context("restore cron occurrence")?;
    ensure!(
        occurrence.status.is_terminal(),
        "restore cron terminal lost"
    );
    ensure!(
        schedule.in_flight_claims(50)?.is_empty(),
        "restore created an in-flight cron effect"
    );
    println!("restored-domain=cron current occurrence");

    let memory: Arc<dyn Store> = Arc::new(memory::SqliteMemoryKv::new(database.clone(), scope)?);
    ensure!(
        memory
            .get(
                echo_agent::evolution::layer::WARM_NAMESPACE,
                "acceptance-memory"
            )
            .await?
            .context("restore memory")?
            .value
            == *manifest_field(expected, "memory_value")?,
        "restore KV current value differs"
    );
    let evolution = Arc::new(EvolutionStore::new(database.clone(), scope)?);
    let review = ReviewIntegration::new(ReviewConfig::default(), restore_user.clone(), memory)
        .with_evolution_store(evolution);
    let expected_candidate = manifest_field(expected, "candidate")?;
    let candidate = review
        .evidence_store()
        .get(manifest_text(expected_candidate, "candidate_id")?)
        .map_err(anyhow::Error::msg)?
        .context("restore evidence candidate")?;
    ensure!(
        serde_json::to_value(candidate)? == *expected_candidate,
        "restore Review Inbox current value differs"
    );
    let lease = review.lease_generation()?;
    let _skill = lease.skill_mutation_authority()?;
    println!("restored-domain=KV/Review Inbox/skill authority binding");
    let tools = ToolExecutionRepository::from_database(database.clone())?;
    ensure!(
        serde_json::to_value(tools.read_output(
            scope,
            manifest_text(expected, "tool_detail_ref")?,
            None,
            4096
        )?)? == *manifest_field(expected, "tool_output")?,
        "restore tool stream differs"
    );
    let artifact_detail_ref = manifest_text(expected, "artifact_detail_ref")?;
    let artifact_result = tools
        .detail_manifest(scope, artifact_detail_ref)?
        .result
        .context("restored application artifact result missing")?;
    let artifact_reference = artifact_result
        .artifact
        .context("restored application artifact reference missing")?;
    ensure!(
        !artifact_reference.path.exists(),
        "original tool output path became available after restoring the package"
    );
    use echo_agent_app_core::api::application_backup::{
        ManagedFileKind, VerifiedApplicationFileResolver,
    };
    let resolved_artifact = VerifiedApplicationFileResolver::resolve(
        verified_backup.as_ref(),
        ManagedFileKind::ToolOutput,
        &artifact_reference.path,
        artifact_reference.artifact_bytes,
        &artifact_reference.sha256,
    )?
    .context("verified application manifest did not map the original tool output")?;
    ensure!(
        file_sha256(&resolved_artifact.path)? == artifact_reference.sha256,
        "restored application tool output SHA differs"
    );
    let artifact_body = read_tool_output_from_verified_package(
        &tools,
        scope,
        artifact_detail_ref,
        verified_backup.as_ref(),
    )?;
    ensure!(
        hex::encode(Sha256::digest(artifact_body.as_bytes()))
            == manifest_text(expected, "artifact_body_sha256")?,
        "restored artifact body differs via the verified package reader"
    );
    #[cfg(feature = "test-utils")]
    let public_artifact_read = verify_public_artifact_contract(
        &tools,
        scope,
        verified_backup.as_ref(),
        manifest_field(expected, "public_artifact_driver_contract")?,
        true,
    )?;
    #[cfg(not(feature = "test-utils"))]
    let public_artifact_read =
        json!({"status":"not_measured","reason":"this program was built without test-utils"});
    ensure!(
        verify_bounded_tool_display(
            &tools,
            scope,
            manifest_text(expected, "large_tool_detail_ref")?
        )? == *manifest_field(expected, "bounded_tools")?,
        "restored bounded tool metadata differs"
    );
    println!("restored-domain=tool chunks/manifest-resolved application artifact");
    let trace = SqliteRunStore::for_database(database.clone())?;
    ensure!(
        serde_json::to_value(
            trace
                .load("acceptance-trace")
                .await?
                .context("restore Trace")?
        )? == *manifest_field(expected, "trace")?,
        "restore Trace differs"
    );
    ensure!(
        verify_trace_pages(&trace).await? == *manifest_field(expected, "bounded_trace")?,
        "restored Trace page/content witness differs"
    );
    verify_native(
        &*conversations,
        &*runtime,
        &database,
        manifest_field(expected, "native")?,
    )
    .await?;
    if let Some(public) = expected
        .get("public_driver_contract")
        .filter(|value| value.get("ordinary_no_plan").and_then(Value::as_bool) == Some(true))
    {
        let expected_hitl = manifest_field(public, "canonical_hitl")?;
        let identity: echo_agent_app_core::api::hitl::HitlRequestIdentity =
            serde_json::from_value(manifest_field(expected_hitl, "identity")?.clone())?;
        // The old receipt contains its old physical DB path. Re-mint the checked
        // receipt from this restored current row and the original value identity.
        let current = chat
            .current_hitl_request(&identity)?
            .context("restored actual HITL current row")?;
        ensure!(
            current.status == echo_agent_app_core::api::chat_event_log::HitlRequestStatus::Settled
                && current.outcome
                    == Some(echo_agent_app_core::api::hitl::HitlRequestOutcome::Answered),
            "backup lost real HITL Settled/SomeAnswered"
        );
        ensure!(
            Some(current.revision) == expected_hitl.get("revision").and_then(Value::as_u64),
            "backup changed the original HITL revision"
        );
        let source = chat.hitl_request_source(&current.receipt)?;
        ensure!(
            matches!(&source.payload,ChatDriverEvent::InputRequest{identity:Some(original),..} if original==&identity),
            "backup HITL source pin is not the original request"
        );
        ensure!(
            hex::encode(Sha256::digest(serde_json::to_vec(&source)?))
                == manifest_text(expected_hitl, "source_envelope_sha256")?,
            "backup changed original HITL source bytes"
        );
        let run_id = manifest_text(public, "run_id")?;
        let run = tasks
            .get_run(run_id)?
            .context("restored public driver current TaskRun")?;
        ensure!(
            run.status == echo_agent_app_core::api::tasks::task_runtime::TaskRunStatus::Completed
                && serde_json::to_value(&run)?.get("plan_id").is_none(),
            "restore lost the real no-Plan terminal"
        );
        ensure!(
            tools
                .detail_manifest(scope, manifest_text(public, "tool_detail_ref")?)?
                .result
                .as_ref()
                .is_some_and(|result| result.success),
            "restore lost actual local tool result"
        );
        let read_detail =
            tools.detail_manifest(scope, manifest_text(public, "tool_detail_ref")?)?;
        let read_result = read_detail
            .result
            .as_ref()
            .context("restored real read_file result")?;
        ensure!(
            read_result.artifact.is_none()
                && read_result.output.len() == 17_967
                && serde_json::to_value(&read_result.metadata)?
                    == *manifest_field(manifest_field(public, "inline_control")?, "metadata")?,
            "restore changed the original inline read_file page or manufactured an artifact"
        );
        ensure!(
            !trace.list_by_parent_run(run_id).await?.is_empty(),
            "restore lost actual public-driver Trace"
        );
        ensure!(
            runtime
                .get_checkpoint("public-driver-conversation")
                .await?
                .is_some(),
            "restore lost real terminal checkpoint"
        );
    }
    #[cfg(feature = "test-utils")]
    {
        let public = manifest_field(expected, "public_artifact_driver_contract")?;
        let run_id = manifest_text(public, "run_id")?;
        let run = tasks
            .get_run(run_id)?
            .context("restored real shell TaskRun")?;
        ensure!(
            run.status == echo_agent_app_core::api::tasks::task_runtime::TaskRunStatus::Completed
                && serde_json::to_value(&run)?.get("plan_id").is_none(),
            "restore lost the independent real shell no-Plan terminal"
        );
        ensure!(
            !trace.list_by_parent_run(run_id).await?.is_empty(),
            "restore lost real shell Trace"
        );
        ensure!(
            runtime
                .get_checkpoint(manifest_text(public, "conversation_id")?)
                .await?
                .is_some(),
            "restore lost real shell checkpoint"
        );
        for approval in manifest_field(public, "canonical_approvals")?
            .as_array()
            .context("original shell approvals")?
        {
            let identity = serde_json::from_value(manifest_field(approval, "identity")?.clone())?;
            let current = chat
                .current_hitl_request(&identity)?
                .context("restored original shell approval")?;
            ensure!(
                current.status
                    == echo_agent_app_core::api::chat_event_log::HitlRequestStatus::Settled
                    && current.outcome
                        == Some(echo_agent_app_core::api::hitl::HitlRequestOutcome::Answered),
                "restore changed original shell approval outcome"
            );
            let source = chat.hitl_request_source(&current.receipt)?;
            ensure!(
                hex::encode(Sha256::digest(serde_json::to_vec(&source)?))
                    == manifest_text(approval, "source_envelope_sha256")?,
                "restore changed original shell approval source"
            );
        }
    }
    let deletion = echo_agent_app_core::api::conversation_deletion::ConversationDeletionService::from_database(database.clone(),ProductDataIoService::new())?;
    deletion
        .ensure_admission_allowed("acceptance-main", None)
        .await?;
    ensure!(
        sql_counts(&database)? == *manifest_field(&manifest, "counts")?,
        "restore business row counts changed"
    );
    ensure!(
        !source_database.exists(),
        "restore unexpectedly recreated the original source database"
    );
    let report = json!({"pid":std::process::id(),"database_id":database.database_id(),"restore_database_path":database.path(),"source_database_original_path_unavailable":true,
        "verified_domains":["complete schema and indexes before initialisation","TaskRuntime current row","conversation/transcript/typed checkpoint/Side snapshot","chat current control","Agent delivery/target/group rows","cron terminal occurrence","KV","Review Inbox","skill authority binding","tool stream","manifest-resolved application tool output via original paged reader","Trace","deletion normal admission"],
        "resource_resolution":{"original_path":artifact_reference.path,"original_path_unavailable":true,"package_path":resolved_artifact.path,"byte_length":resolved_artifact.byte_length,"sha256":resolved_artifact.sha256,"source_fallback_used":false,"public_artifact_driver":public_artifact_read}});
    fs::write(report_path, serde_json::to_vec_pretty(&report)?)?;
    review
        .shutdown_background_reviews()
        .await
        .map_err(anyhow::Error::msg)?;
    tasks
        .shutdown_operations()
        .await
        .map_err(anyhow::Error::msg)?;
    println!("restored-backup={report}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a new explicitly isolated EKO_DATA_DIR; run serially after source freeze"]
async fn fresh_root_production_assembly() -> Result<()> {
    let source_before = source_snapshot()?;
    let root = fresh_root()?;
    let started = Instant::now();
    let user = root.join("user");
    let conversations = infra::create_conversation_store_in(&user)?;
    let runtime = infra::create_runtime_state_store_in(&user)?;
    let database = database(conversations.as_ref())?;
    let database_id = database.database_id().to_string();
    let scope = database
        .workspace_id()
        .context("global identified scope")?
        .to_string();
    let memory: Arc<dyn Store> = Arc::new(memory::SqliteMemoryKv::new(database.clone(), &scope)?);
    let evolution = Arc::new(EvolutionStore::new(database.clone(), &scope)?);
    let review = Arc::new(
        ReviewIntegration::new_scoped(
            ReviewConfig::default(),
            user.clone(),
            memory.clone(),
            scope.clone(),
            "global".to_string(),
        )
        .with_evolution_store(evolution),
    );
    let created = infra::create_agent_with_diagnostics(
        &AgentCreateParams {
            model: Some("synthetic-model".to_string()),
            system_prompt: Some("Synthetic isolated acceptance. Use the configured scripted model and local fixture tools only.".to_string()),
            conversation_store: Some(conversations.clone()),
            state_store: Some(runtime.clone()),
            conversation_id: Some("acceptance-main".to_string()),
            product_data_io: Some(ProductDataIoService::new()),
            ..Default::default()
        },
        &config(),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    ensure!(
        created.agent.state_store().is_some(),
        "production agent lost runtime owner"
    );
    // The factory's command service owns the same chat database. Move this
    // public Arc out explicitly so no partially moved CreatedAgent keeps it
    // alive beyond the original lifecycle drain and source-closure proof.
    let command_cell_runtime = created.command_cell_runtime;
    let primary = AgentHandle::new(created.agent);
    let state = AppState::from_shared(
        primary.clone(),
        Some(created.model_consumers),
        Arc::new(HitlDispatcher::new()),
        Some(conversations.clone()),
        Some(runtime.clone()),
        config(),
        Arc::new(McpConfigRuntime::from_snapshot(
            user.join("mcp.json"),
            Default::default(),
        )),
        ProductDataIoService::new(),
    )?
    .with_command_cell_runtime(command_cell_runtime.clone())?
    .with_review_integration(Some(review.clone()));

    // Direct AppState composition still needs its real application lifecycle
    // owner. TaskRuntime retains only a Weak projection for driver admission;
    // this strong owner must survive all work and source backup reads below.
    let mut application_lifecycle =
        echo_agent_app_core::api::runtime::ApplicationLifecycleOwner::new(
            echo_agent::agent::CancellationToken::new(),
        );
    application_lifecycle.bind_command_cell_runtime(command_cell_runtime.clone());
    application_lifecycle.bind_primary_agent(primary.clone());
    application_lifecycle.bind_task_runtime(
        state
            .tasks
            .runtime
            .as_ref()
            .context("original application TaskRuntime owner")?
            .clone(),
    );

    conversations
        .create_conversation(conversation("acceptance-main"))
        .await?;
    let messages = vec![
        Message::user("中文输入 🧪".to_string()),
        Message::assistant("已接纳正文".to_string()),
    ];
    conversations
        .save_messages(
            "acceptance-main",
            &memory::project_messages("acceptance-main", &messages)?,
        )
        .await?;
    let first_page = conversations
        .get_history_page(
            PersistenceCallContext::with_timeout(Duration::from_secs(30))?,
            StoreHistoryPageRequest {
                conversation_id: "acceptance-main".to_string(),
                snapshot: None,
                before: None,
                limit: 1,
                byte_budget: 4096,
            },
        )
        .await?;
    ensure!(
        first_page.messages.len() == 1 && first_page.has_more,
        "bounded history did not return a partial page"
    );
    let older = conversations
        .get_history_page(
            PersistenceCallContext::with_timeout(Duration::from_secs(30))?,
            StoreHistoryPageRequest {
                conversation_id: "acceptance-main".to_string(),
                snapshot: Some(first_page.snapshot.snapshot_id.clone()),
                before: first_page.next_before_id.clone(),
                limit: 1,
                byte_budget: 4096,
            },
        )
        .await?;
    ensure!(
        older.messages.len() == 1 && !older.has_more,
        "frozen history deep page failed"
    );
    let mut checkpoint = AgentCheckpoint::new("acceptance-main");
    checkpoint.payload = AgentCheckpoint::prepare_payload(messages.clone(), None)?;
    runtime.save_checkpoint(&checkpoint).await?;
    let restored = runtime
        .get_checkpoint("acceptance-main")
        .await?
        .context("checkpoint")?
        .restore_runtime_payload()?;
    ensure!(
        serde_json::to_value(restored.messages)? == serde_json::to_value(&messages)?,
        "typed hydrate changed messages"
    );

    #[cfg(feature = "test-utils")]
    let public_driver_contract = exercise_public_driver(&state, &root).await?;
    #[cfg(not(feature = "test-utils"))]
    let public_driver_contract = json!({"status":"not_measured","reason":"enable test-utils for real public driver and batch observations"});
    #[cfg(feature = "test-utils")]
    let public_artifact_driver_contract =
        Box::pin(exercise_public_artifact_driver(&state, &root)).await?;
    #[cfg(not(feature = "test-utils"))]
    let public_artifact_driver_contract = json!({"status":"not_measured","reason":"enable test-utils for the independent real shell stdout/spill public-driver scene"});

    let tasks = state
        .tasks
        .runtime
        .as_ref()
        .context("production global TaskRuntime")?;
    tasks.create_run(
        "acceptance-run",
        &scope,
        "acceptance-main",
        "acceptance-message",
        DomainProfile::General,
        "verify current state",
        "agent_run",
        AttendedMode::Attended,
    )?;
    ensure!(
        tasks.get_run("acceptance-run")?.is_some(),
        "TaskRuntime create/read failed"
    );
    let reopened_tasks =
        TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), scope.clone())?;
    ensure!(
        reopened_tasks.get_run("acceptance-run")?.is_some(),
        "global production TaskRuntime did not persist in shared owner"
    );

    let address = ConversationInputAddress {
        workspace_id: scope.clone(),
        conversation_id: "acceptance-main".to_string(),
    };
    let payload = ConversationInputPayload::new("queued GUI input".to_string(), vec![])?;
    let receipt = state
        .storage
        .chat_events
        .submit_conversation_input(
            address.clone(),
            "acceptance-input".to_string(),
            payload.clone(),
        )
        .await?;
    let duplicate = state
        .storage
        .chat_events
        .submit_conversation_input(address.clone(), "acceptance-input".to_string(), payload)
        .await?;
    ensure!(
        !receipt.duplicate && duplicate.duplicate,
        "conversation input idempotency failed"
    );
    let peer_log = Arc::new(
        echo_agent_app_core::api::chat_event_log::ChatEventLog::from_database(database.clone())?,
    );
    let frontier = peer_log.conversation_input_frontier(&address).await?;
    ensure!(
        serde_json::to_value(frontier)?
            .to_string()
            .contains("acceptance-input"),
        "second owner lost pending input"
    );
    // Actual canonical HITL production/current/source-pin and outcome coverage
    // belongs to public_driver_contract above; no identity-free synthetic event
    // is admitted as a substitute for a real provider request.

    let target = AgentAddress::new(WorkspaceId::from_name(&scope), "acceptance-target");
    let mut message =
        AgentMessage::user_text(None, target.clone(), "synthetic inter-agent delivery");
    message.message_id = "acceptance-delivery".to_string();
    state.agent_router.enqueue(message.clone()).await?;
    state.agent_router.enqueue(message).await?;
    ensure!(
        state.agent_router.pending(&target).await?.len() == 1,
        "Agent delivery duplicate admission"
    );
    let peer_router = echo_agent_app_core::api::agent_router::AgentRouter::with_database(
        user.join("agent-router"),
        database.clone(),
    )?;
    ensure!(
        peer_router.target_exists(&target).await?,
        "cold Agent target discovery lost SQL state"
    );

    let side = SideConversationService::new(state.agent_router.clone());
    let side_receipt = side
        .create(
            conversations.clone(),
            SideConversationCreateRequest {
                workspace_id: scope.clone(),
                parent_conversation_id: "acceptance-main".to_string(),
                request_id: "side-request".to_string(),
                prompt: "parallel synthetic exploration".to_string(),
                title: Some("验收支线".to_string()),
                model_id: None,
            },
        )
        .await?;
    ensure!(
        conversations
            .get_conversation(&side_receipt.entry.conversation_id)
            .await?
            .is_some(),
        "Side snapshot absent"
    );
    ensure!(
        side.list_for_parent(conversations.clone(), &scope, "acceptance-main")
            .await?
            .len()
            == 1,
        "Side relation lost"
    );

    let owner = ToolExecutionOwner::Chat {
        message_id: "acceptance-message".to_string(),
    };
    let invocation = ToolInvocation {
        requested_name: "synthetic_read".to_string(),
        requested_args: json!({"path":"fixture"}),
        name: "synthetic_read".to_string(),
        args: json!({"path":"fixture"}),
        rewrites: vec![],
    };
    let tool = state.storage.tool_executions.project_start(
        &scope,
        owner.clone(),
        Some("acceptance-main"),
        None,
        "acceptance-call",
        &invocation,
    )?;
    state.storage.tool_executions.project_stream(
        &scope,
        &owner,
        "acceptance-call",
        ToolExecutionDetailChannel::Stdout,
        "输出中文🧪\n",
    )?;
    state.storage.tool_executions.project_finish(
        &scope,
        &owner,
        "acceptance-call",
        &echo_agent::tools::ToolResult::success("complete"),
    )?;
    let output =
        state
            .storage
            .tool_executions
            .read_output(&scope, &tool.summary.detail_ref, None, 4096)?;
    ensure!(
        !output.chunks.is_empty() && output.complete,
        "tool output stream was not persisted/read"
    );

    // Reuse the trusted captured policy, including retention. A synthetic
    // alternate retention on the same registered root would be an invalid
    // fixture, not a product restore test.
    let artifact_config = state
        .workspace_access()
        .chat_runtime_for_scope(&scope)
        .await?
        .artifact_config()
        .threshold_bytes(1);
    let artifact_body = "真实注册的外部工具产物 中文🧪\n".repeat(2_048);
    let artifact = persist_tool_output(
        artifact_config.clone(),
        ToolOutputArtifactIdentity {
            conversation_id: Some("acceptance-main".to_string()),
            run_id: Some("acceptance-run".to_string()),
            call_id: "acceptance-artifact-call".to_string(),
            tool_name: "synthetic_read".to_string(),
        },
        &artifact_body,
    )?
    .context("artifact spill was not produced")?;
    state
        .storage
        .tool_executions
        .register_artifact_config(artifact_config.clone());
    let artifact_tool = state.storage.tool_executions.project_start(
        &scope,
        owner.clone(),
        Some("acceptance-main"),
        Some("acceptance-run"),
        "acceptance-artifact-call",
        &invocation,
    )?;
    let mut artifact_result =
        echo_agent::tools::ToolResult::success("[artifact] synthetic retained output");
    artifact_result.artifact = Some(artifact.clone());
    state.storage.tool_executions.project_finish(
        &scope,
        &owner,
        "acceptance-artifact-call",
        &artifact_result,
    )?;
    ensure!(
        state
            .storage
            .tool_executions
            .verified_artifact_reference(&scope, &artifact_tool.summary.detail_ref)?
            == Some(artifact.clone()),
        "production repository did not verify the registered canonical artifact"
    );

    let large_args = json!({"argument":"工具参数中文🧪".repeat(8_192),"unsigned":u64::MAX});
    let large_invocation = ToolInvocation {
        requested_name: "synthetic_large".to_string(),
        requested_args: large_args.clone(),
        name: "synthetic_large".to_string(),
        args: large_args,
        rewrites: Vec::new(),
    };
    let large_tool = state.storage.tool_executions.project_start(
        &scope,
        owner.clone(),
        Some("acceptance-main"),
        None,
        "acceptance-large-call",
        &large_invocation,
    )?;
    let mut large_result =
        echo_agent::tools::ToolResult::success("large canonical result".repeat(4_096));
    large_result.data = Some(json!({"result":"精确大数据🧪".repeat(8_192),"unsigned":u64::MAX}));
    large_result
        .metadata
        .insert("opaque-large-metadata".to_string(), "原值🧪".repeat(8_192));
    state.storage.tool_executions.project_finish(
        &scope,
        &owner,
        "acceptance-large-call",
        &large_result,
    )?;
    let bounded_tools = verify_bounded_tool_display(
        &state.storage.tool_executions,
        &scope,
        &large_tool.summary.detail_ref,
    )?;
    let native = seed_and_verify_native(&*conversations, &*runtime, &database).await?;

    let lease = review.lease_generation()?;
    lease
        .layer_manager()?
        .write_memory(
            "acceptance-memory",
            "This synthetic project uses SQLite.",
            MemoryMeta::new(
                MemoryType::ProjectFact,
                MemorySource::ExplicitSave,
                "storage",
            ),
        )
        .await?;
    let candidate = review
        .evidence_store()
        .upsert(EvidenceCandidateDraft {
            kind: EvidenceKind::ProjectFact,
            scope: None,
            content: "Synthetic review candidate".to_string(),
            evidence: vec![EvidenceRef {
                source: EvidenceSource::BackgroundReviewer,
                source_run_id: Some("acceptance-run".to_string()),
                source_role: None,
                source_turn: None,
                source_memory_key: None,
                quote: "Synthetic observed storage fact".to_string(),
            }],
            memory_source: Some(MemorySource::AutoExtracted),
            topic: Some("storage".to_string()),
            action: None,
            confidence: 0.8,
        })
        .map_err(anyhow::Error::msg)?;
    ensure!(
        review
            .evidence_store()
            .list()
            .map_err(anyhow::Error::msg)?
            .iter()
            .any(|row| row.candidate_id == candidate.candidate_id),
        "Review Inbox SQL row absent"
    );
    // A shared audit row before first skill binding must not prevent that binding.
    let _skill = lease.skill_mutation_authority()?;

    let schedule = open_business_schedule_store(&database)?;
    let now = chrono::Utc::now();
    let task = CronTask::new("acceptance-cron", "0 * * * *", "synthetic cron payload");
    schedule.store_schedule(&ScheduleConfig::for_task(&task, 0, Some(now))?)?;
    let admitted = schedule.admit_occurrence(&ScheduleOccurrenceDraft::for_task(&task, now)?)?;
    let claim = schedule.claim_occurrence(now)?.context("cron claim")?;
    schedule.begin_occurrence_effect(&claim, now)?;
    ensure!(
        schedule.settle_occurrence_claim(
            &claim,
            &ScheduleSettlement::settled(Some("synthetic completed".to_string())),
            now
        )?,
        "cron same-owner settlement failed"
    );
    ensure!(
        schedule
            .load_occurrence(&admitted.occurrence().occurrence_id)?
            .is_some_and(|row| row.status.is_terminal()),
        "cron terminal current row absent"
    );

    let trace = SqliteRunStore::for_database(database.clone())?;
    let run = Run {
        run_id: "acceptance-trace".to_string(),
        parent_run_id: Some("acceptance-run".to_string()),
        agent_name: "synthetic".to_string(),
        model: "no-network".to_string(),
        provider: None,
        turn_id: Some("acceptance-turn".to_string()),
        execution_id: None,
        session_id: "acceptance-main".to_string(),
        status: RunStatus::Running,
        input: "synthetic trace".to_string(),
        events: vec![],
        final_output: None,
        error: None,
        token_usage: Default::default(),
        timings: Default::default(),
        started_at: now,
        finished_at: None,
    };
    trace.save(run).await?;
    trace
        .append_event(
            "acceptance-trace",
            RunEvent::BudgetDecision {
                decision: "final_only".to_string(),
                reason: "synthetic".to_string(),
                iteration: 1,
                reported_model_tokens: 0,
                usage_complete: true,
            },
        )
        .await?;
    ensure!(
        trace
            .load("acceptance-trace")
            .await?
            .context("trace")?
            .events
            .len()
            == 1,
        "enabled Trace event absent"
    );

    let source_database_path = database.path().to_path_buf();
    let mut business_name = source_database_path
        .file_name()
        .context("source database filename")?
        .to_os_string();
    business_name.push(format!(
        ".business-runtime-{:x}",
        Sha256::digest(scope.as_bytes())
    ));
    let source_business_key = source_database_path.with_file_name(business_name);
    let active_business_error =
        match echo_agent::utils::fs::try_exclusive_file_lease(&source_business_key) {
            Ok(guard) => {
                drop(guard);
                anyhow::bail!(
                    "business producer lease unexpectedly absent while AppState is active"
                );
            }
            Err(error) => error,
        };
    ensure!(
        active_business_error.kind() == std::io::ErrorKind::WouldBlock,
        "business producer negative control failed for another reason: {active_business_error}"
    );
    let active_owner_lease_error =
        match echo_agent::utils::fs::try_exclusive_file_lease(&source_database_path) {
            Ok(guard) => {
                drop(guard);
                anyhow::bail!(
                    "exclusive source lease was acquired while its SQLite owner was active"
                );
            }
            Err(error) => error,
        };
    ensure!(
        active_owner_lease_error.kind() == std::io::ErrorKind::WouldBlock,
        "active-owner exclusive lease negative control failed for another reason: {active_owner_lease_error}"
    );

    trace
        .append_event(
            "acceptance-trace",
            RunEvent::ToolCall {
                call_id: "trace-large-call".to_string(),
                name: "synthetic_large".to_string(),
                args: Some(
                    json!({"argument":"Trace原生大参数🧪".repeat(8_192),"unsigned":u64::MAX}),
                ),
                risk: None,
                duration_ms: 1,
            },
        )
        .await?;
    let bounded_trace = verify_trace_pages(&trace).await?;
    let rebackup_old_resources = {
        let captured = state
            .workspace_access()
            .chat_runtime_for_scope(&scope)
            .await?;
        seed_rebackup_resources(&captured, "old").await?
    };
    // Quiesce writers while retaining the workspace memory owner for the backup.
    state.shutdown_agent_deliveries().await?;
    state
        .task_runtime_service()
        .shutdown_command_cells()
        .await
        .map_err(anyhow::Error::msg)?;
    tasks
        .shutdown_operations()
        .await
        .map_err(anyhow::Error::msg)?;
    reopened_tasks
        .shutdown_operations()
        .await
        .map_err(anyhow::Error::msg)?;
    fs::write(user.join("MEMORY.md"), ORIGINAL_HOT_MEMORY)?;
    fs::write(user.join("learned-rules.md"), ORIGINAL_LEARNED_RULES)?;
    let files = inventory(&user)?;
    // Some scenario reads lazily register their routing target row. This sample
    // documents that expected behaviour; the snapshot baseline is taken after
    // every read below, immediately before the backup, so the strict equality
    // compares the snapshot with the source at snapshot time.
    let counts_before_reads = sql_counts(&database)?;
    let expected = json!({
        "task_run":tasks.get_run("acceptance-run")?.context("backup TaskRun")?,
        "checkpoint_messages":messages,
        "chat_frontier":peer_log.conversation_input_frontier(&address).await?,
        "router_pending":state.agent_router.pending(&target).await?,
        "router_groups":state.agent_router.list_groups().await?,
        "side_conversation_id":side_receipt.entry.conversation_id,
        "side_pending":state.agent_router.pending(&AgentAddress::new(
            WorkspaceId::from_name(&scope),&side_receipt.entry.conversation_id)).await?,
        "tool_detail_ref":tool.summary.detail_ref,
        "tool_output":output,
        "large_tool_detail_ref":large_tool.summary.detail_ref,
        "bounded_tools":bounded_tools,
        "native":native,
        "artifact_detail_ref":artifact_tool.summary.detail_ref,
        "artifact_body_sha256":hex::encode(Sha256::digest(artifact_body.as_bytes())),
        "memory_value":memory.get(echo_agent::evolution::layer::WARM_NAMESPACE, "acceptance-memory").await?.context("backup memory")?.value,
        "candidate":candidate,
        "trace":trace.load("acceptance-trace").await?.context("backup trace")?,
        "bounded_trace":bounded_trace,
        "occurrence_id":admitted.occurrence().occurrence_id,
        "target":target,
        "public_driver_contract":public_driver_contract,
        "public_artifact_driver_contract":public_artifact_driver_contract,
    });
    let bundle = root.join("backup-bundle");
    #[cfg(target_os = "macos")]
    make_backup_acl_inheritable(&root)?;
    let counts_before = sql_counts(&database)?;
    let schema = database.read_blocking(None, schema_inventory)?;
    let captured_backup_runtime = state
        .workspace_access()
        .chat_runtime_for_scope(&scope)
        .await?;
    ensure!(
        captured_backup_runtime
            .sqlite_database()
            .map_err(anyhow::Error::msg)?
            .database_id()
            == database.database_id(),
        "backup runtime changed its original SQLite owner"
    );
    echo_agent_app_core::api::application_backup::create_application_backup(
        &captured_backup_runtime,
        &bundle,
    )?;
    drop(captured_backup_runtime);
    ensure!(bundle.is_dir(), "captured application package is missing");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            fs::metadata(&bundle)?.permissions().mode() & 0o077 == 0,
            "application backup is accessible to other local accounts"
        );
    }
    let backup_database_path = bundle.join("state.sqlite");
    #[cfg(target_os = "macos")]
    for path in [&bundle, &backup_database_path] {
        assert_no_backup_acl(path)?;
    }
    let inspected = inspect_application_snapshot(&backup_database_path)?;
    ensure!(
        inspected.database_id == database_id,
        "reopened backup identity changed"
    );
    let typed_inventory =
        echo_agent_app_core::api::state::inspect_run_component_file(&backup_database_path)?;
    // The published package is immutable: inspect it read-only, and keep the
    // exact pre/post counts, per-table differences and file digests so a failing
    // equality is attributable instead of guessed.
    let package_before = package_fingerprint(&bundle)?;
    let counts_source_after = sql_counts(&database)?;
    let (backup_counts, backup_schema) = inspect_published_package(&backup_database_path)?;
    let package_after = package_fingerprint(&bundle)?;
    let manifest_recorded_sha256 =
        fs::read(bundle.join("application-backup").join("manifest.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|manifest| {
                manifest
                    .pointer("/scopes/0/database/sha256")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
    fs::write(
        root.join("backup-consistency-diagnostics.json"),
        serde_json::to_vec_pretty(&json!({
            "inspection":"read-only immutable connection; no writable open of the published package",
            "counts_before_reads":counts_before_reads,
            "differences_before_reads_to_before":count_differences(&counts_before_reads,&counts_before),
            "counts_before":counts_before,
            "counts_source_after":counts_source_after,
            "counts_backup":backup_counts,
            "differences_before_to_source_after":count_differences(&counts_before,&counts_source_after),
            "differences_before_to_backup":count_differences(&counts_before,&backup_counts),
            "differences_source_after_to_backup":count_differences(&counts_source_after,&backup_counts),
            "schema_equal":backup_schema == schema,
            "package_unchanged_by_inspection":package_after == package_before,
            "package_before":package_before,
            "package_after":package_after,
            "manifest_recorded_database_sha256":manifest_recorded_sha256,
            "backup_database_sha256":file_sha256(&backup_database_path)?,
        }))?,
    )?;
    ensure!(
        package_after == package_before,
        "read-only inspection changed the published package bytes"
    );
    ensure!(
        backup_counts == counts_before,
        "consistent backup lost committed WAL rows"
    );
    ensure!(
        backup_schema == schema,
        "complete Echo schema/index differs in snapshot"
    );
    let manifest = json!({"database_id":database_id,"product_data_generation":database.product_data_generation(),"scope":scope,
        "source_database_path":database.path(),"schema":schema,"counts":counts_before,"expected":expected,
        "row_inventory":typed_inventory,"application_package_root":bundle,
        "rebackup_old_resources":rebackup_old_resources});
    let manifest_path = root.join("backup-scenario.json");
    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;
    fs::File::open(&manifest_path)?.sync_all()?;
    let bundle_database_sha256 = file_sha256(&backup_database_path)?;

    let bad = root.join("bad-backup.sqlite");
    fs::write(&bad, b"this is not a SQLite backup")?;
    let before_bad = fs::read(&bad)?;
    ensure!(
        inspect_application_snapshot(&bad).is_err(),
        "bad backup accepted"
    );
    ensure!(
        fs::read(&bad)? == before_bad,
        "bad backup validation modified original"
    );
    ensure!(
        database.backup_to(&bad).is_err() && fs::read(&bad)? == before_bad,
        "backup overwrote caller file"
    );

    // All source owners are dropped before the source directory is retained
    // under a different name. Only data created by this test is moved.
    review
        .shutdown_background_reviews()
        .await
        .map_err(anyhow::Error::msg)?;
    let application_shutdown = application_lifecycle
        .settle(
            echo_agent_app_core::api::runtime::ApplicationLifecycleReason::Shutdown,
            None,
        )
        .await
        .wait_final()
        .await;
    ensure!(
        application_shutdown.is_clean(),
        "original application lifecycle did not cleanly drain: {application_shutdown:?}"
    );
    drop(application_shutdown);
    drop(command_cell_runtime);
    drop(_skill);
    drop(lease);
    drop(review);
    drop(memory);
    drop(side);
    drop(peer_router);
    drop(peer_log);
    drop(trace);
    drop(schedule);
    drop(reopened_tasks);
    drop(state);
    drop(primary);
    drop(conversations);
    drop(runtime);
    drop(database);
    // The same lifetime sidecar must be exclusively lockable before renaming
    // the source. A successful macOS rename alone does not prove a DB is closed.
    // This proves all cooperating SqliteDatabase lifetime holders have drained;
    // it is deliberately not an inventory of arbitrary raw SQLite file handles.
    let source_closed_lease =
        echo_agent::utils::fs::try_exclusive_file_lease(&source_database_path)
            .context("source SQLite owners have not all released their shared lifetime lease")?;
    let source_closed_lease_path = source_closed_lease.path().to_path_buf();
    let source_business_closed_lease =
        echo_agent::utils::fs::try_exclusive_file_lease(&source_business_key)
            .context("source business runtime producer guards have not all drained")?;
    let source_business_sidecar_path = source_business_closed_lease.path().to_path_buf();
    let retained = root.join("source-retained");
    ensure!(
        !retained.exists(),
        "source retention destination already exists"
    );
    fs::rename(&user, &retained)?;
    ensure!(
        !user.join("state.sqlite").exists(),
        "original source database path is still available"
    );
    ensure!(
        !artifact.path.exists(),
        "original artifact was not moved away with the retained source"
    );
    let restore_user = root.join("independent-restore").join("user");
    fs::create_dir_all(
        restore_user
            .parent()
            .context("independent restore parent")?,
    )?;
    echo_agent_app_core::api::application_backup::restore_application_backup(
        &bundle,
        &restore_user,
    )?;
    #[cfg(target_os = "macos")]
    for path in [&restore_user, &restore_user.join("state.sqlite")] {
        assert_no_backup_acl(path)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            fs::metadata(&restore_user)?.permissions().mode() & 0o077 == 0,
            "restored application data is accessible to other local accounts"
        );
    }
    let restored = run_restore_probe(&root, &restore_user, &manifest_path, "positive")?;
    ensure!(
        file_sha256(&bundle.join("state.sqlite"))? == bundle_database_sha256,
        "original bundle database changed during restore controls"
    );
    // The original full B1 -> R1 probe above remains mandatory. Reuse its exact
    // child selector for passive production-owner rebackup and second restore.
    let b2 = root.join("backup-bundle-2");
    let r1_scenario = root.join("rebackup-r1-scenario.json");
    let create_scenario = json!({"rebackup_phase":"create","scope":scope,
        "source_database_path":source_database_path,"old_resources":rebackup_old_resources,"public_artifact_driver_contract":public_artifact_driver_contract,
        "target":target,"router_pending":manifest_field(&expected,"router_pending")?,"b2":b2,
        "base_counts":counts_before,"side_target":AgentAddress::new(WorkspaceId::from_name(&scope),manifest_text(&expected,"side_conversation_id")?),
        "side_pending":manifest_field(&expected,"side_pending")?,"router_groups":manifest_field(&expected,"router_groups")?});
    fs::write(&r1_scenario, serde_json::to_vec_pretty(&create_scenario)?)?;
    let rebackup_created = run_restore_probe(&root, &restore_user, &r1_scenario, "r1-rebackup")?;
    let b2_details = rebackup_created
        .pointer("/result/details")
        .context("R1 rebackup child did not return its exact receipt")?;
    ensure!(
        manifest_text(b2_details, "database_id")? == database_id,
        "second backup changed original database identity"
    );
    let r1_closed =
        echo_agent::utils::fs::try_exclusive_file_lease(&restore_user.join("state.sqlite"))?;
    let r1_business_key = restore_user.join(
        source_business_key
            .file_name()
            .context("original business lease filename")?,
    );
    let r1_business_closed = echo_agent::utils::fs::try_exclusive_file_lease(&r1_business_key)?;
    ensure!(
        file_sha256(&bundle.join("state.sqlite"))? == bundle_database_sha256,
        "R1 rebackup modified the original immutable B1 database"
    );
    let b1_retained = root.join("b1-retained");
    let r1_retained = root.join("r1-retained");
    ensure!(
        !b1_retained.exists() && !r1_retained.exists(),
        "rebackup retained evidence target exists"
    );
    fs::rename(&bundle, &b1_retained)?;
    fs::rename(&restore_user, &r1_retained)?;
    for unavailable in [&user, &bundle, &restore_user] {
        ensure!(
            !unavailable.exists(),
            "second restore can still use an earlier source root"
        );
    }
    let r2_user = root.join("second-independent-restore").join("user");
    fs::create_dir_all(r2_user.parent().context("second restore parent")?)?;
    echo_agent_app_core::api::application_backup::restore_application_backup(&b2, &r2_user)?;
    let r2_scenario = root.join("rebackup-r2-scenario.json");
    let read_scenario = json!({"rebackup_phase":"read","scope":scope,
        "source_database_path":source_database_path,"old_resources":rebackup_old_resources,"public_artifact_driver_contract":public_artifact_driver_contract,
        "new_resources":manifest_field(b2_details,"new_resources")?,"counts":manifest_field(b2_details,"counts")?,
        "target":target,"router_pending":manifest_field(&expected,"router_pending")?,
        "side_target":AgentAddress::new(WorkspaceId::from_name(&scope),manifest_text(&expected,"side_conversation_id")?),
        "side_pending":manifest_field(&expected,"side_pending")?,"router_groups":manifest_field(&expected,"router_groups")?,
        "unavailable_roots":[user,bundle,restore_user]});
    fs::write(&r2_scenario, serde_json::to_vec_pretty(&read_scenario)?)?;
    let rebackup_read = run_restore_probe(&root, &r2_user, &r2_scenario, "r2-read")?;
    ensure!(
        rebackup_read.pointer("/result/details/old_and_new_three_kinds_read")
            == Some(&Value::Bool(true)),
        "second independent child did not read all old/new managed resource kinds"
    );
    ensure!(
        rebackup_read.pointer("/result/details/edited_hot_memory_and_removed_rule_verified")
            == Some(&Value::Bool(true)),
        "second independent child did not locate the updated memory and removed rule"
    );
    drop(r1_business_closed);
    drop(r1_closed);
    ensure!(
        source_snapshot()? == source_before,
        "production source changed during acceptance"
    );
    let report = json!({"source_snapshot_sha256":source_before,"validation_classes":{"manual_store_matrix":"direct business/native store consumers; does not sign entry adapters","public_driver":"controlled Mock model invocations plus real local read_file and canonical HITL provider/current/reply when test-utils is enabled","backup":"independent process reads original business APIs and canonical source receipts from restored database"},"qualification":"isolated manual store/native/business matrix plus controlled Mock-model public foreground driver with real local tool/canonical HITL, and independent-process business backup restore; no live Provider, GUI or IM transport", "database_id":database_id,
        "scope":scope,"elapsed_ms":started.elapsed().as_secs_f64()*1000.0,"tables":counts_before,"data_files":files,"public_driver_contract":public_driver_contract,"public_artifact_driver_contract":public_artifact_driver_contract,
        "backup":{"package_root":bundle,"database_path":backup_database_path,"database_id":inspected.database_id,"bytes":inspected.bytes,"format_version":inspected.format_version,"sha256":bundle_database_sha256},
        "rebackup":{"create_receipt":rebackup_created,"second_restore_receipt":rebackup_read,
            "first_package_retained":b1_retained,"first_restore_retained":r1_retained,"second_package":b2,
            "second_restore":r2_user,"source_b1_r1_original_paths_unavailable":true},
        "restore":{"positive":restored,"restored_data_root":restore_user,"retained_source":retained,"source_database_original_path_unavailable":true,
            "source_owner_shutdown_proof":{"active_owner_exclusive_error_kind":"WouldBlock","exclusive_lease_acquired_before_rename":true,
                "original_source_database_path":source_database_path,"original_sidecar_path":source_closed_lease_path,"business_runtime_sidecar_path":source_business_sidecar_path,"business_producer_guard_drained":true,
                "exclusive_guard_retained_across_rename_and_restore":true,
                "scope":"all SqliteDatabase owners participating in the stable shared/exclusive lifetime lease protocol; no claim about arbitrary naked SQLite FDs"}},
        "not_exercised":["manual GUI and GUI <= 1 second","real Provider","IM or phone transport","cron wall-clock/background runner","Subagent execution","Fork/Handoff full lifecycle","automatic complete external resource discovery","arbitrary absolute asset path relocation","precise main CI"]});
    fs::write(
        root.join("acceptance-report.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    println!("{}", serde_json::to_string(&report)?);
    drop(source_business_closed_lease);
    drop(source_closed_lease);
    Ok(())
}
