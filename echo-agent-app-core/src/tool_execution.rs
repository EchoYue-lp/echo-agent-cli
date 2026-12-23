//! 工具执行的产品投影。工作区、会话和运行绑定由此处负责，
//! 框架在同一事务中持久化执行回执、调用原文、结果和有序输出。
//! detail_ref 是这次执行的唯一地址，invocation_key 只用于产品侧去重。
//! 异步通知对已提交事实只读，不能代替原执行者启动或结算工具。

use echo_agent::agent::ToolInvocation;
use echo_agent::error::ReactError;
#[cfg(test)]
use echo_agent::sqlite::encode_sequence;
use echo_agent::sqlite::rusqlite::{OptionalExtension, params};
use echo_agent::sqlite::{
    CODEC_JSON, SqliteDatabase, get_content, put_json, tool_execution as calls,
};
use echo_agent::tools::ToolResult;
use echo_agent::tools::tool_execution::{
    ArtifactPageRequest, STREAM_KIND, ToolExecutionRuntime, ToolPageError, ToolResultDescriptor,
    result_digest,
};
pub use echo_agent::tools::tool_execution::{
    DEFAULT_DETAIL_PAGE_BYTES, TOOL_ARGS_PREVIEW_CHARS, ToolExecutionContentRef,
    ToolExecutionDetailChannel, ToolExecutionDetailChunk, ToolExecutionDetailPage,
    ToolExecutionMetadataPart, ToolExecutionStatus, preview_args,
};
#[cfg(test)]
use echo_agent::tools::{ToolFailureCategory, tool_execution::STREAM_BATCH_CHUNKS};
use echo_agent::utils::time::now_millis;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use thiserror::Error;

/// Upper bound of the human-readable argument excerpt carried by the activity
/// summary. It is derived once from the complete invocation, so the GUI can
/// render an exact preview without reading per-tool detail payloads.
pub const TOOL_DISPLAY_DETAIL_CHARS: usize = 160;

/// Identity of the standalone database created by [`ToolExecutionRepository::open`].
///
/// Production wiring passes the workspace database to
/// [`ToolExecutionRepository::from_database`]; `open` exists for call sites that
/// only have a data directory (tests, offline tooling, degraded fallback) and
/// must not become a second production authority.
const STANDALONE_GENERATION: &str = "echo-tool-executions-v12";
const STANDALONE_WORKSPACE: &str = "tool-executions";
const STANDALONE_FILE: &str = "executions.sqlite";

/// detail_ref 引用同事务的通用执行身份，invocation_key 唯一限定同一产品调用。
pub(crate) const TOOL_EXECUTION_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_product_tool_execution (
    detail_ref TEXT PRIMARY KEY NOT NULL REFERENCES echo_exec_tool_call(execution_id),
    invocation_key TEXT NOT NULL,
    conversation_id TEXT,
    run_id TEXT,
    status TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_tool_execution_identity ON echo_product_tool_execution(invocation_key);
CREATE INDEX IF NOT EXISTS idx_tool_execution_running ON echo_product_tool_execution(status, detail_ref);
CREATE INDEX IF NOT EXISTS idx_tool_execution_conversation ON echo_product_tool_execution(conversation_id, updated_at, detail_ref);
"#;

#[derive(Debug, Error)]
pub enum ToolExecutionError {
    #[error("invalid tool execution identity: {0}")]
    InvalidIdentity(String),
    #[error("tool execution not found: {0}")]
    NotFound(String),
    #[error("invalid detail cursor: {0}")]
    InvalidCursor(String),
    #[error("tool projection conflicts with the persisted execution: {0}")]
    ProjectionConflict(String),
    #[error("invalid orphan tool terminal status: {0:?}")]
    InvalidTerminalStatus(ToolExecutionStatus),
    #[error("tool artifact root is not registered: {0}")]
    ArtifactRootUnavailable(String),
    #[error("verified application backup artifact cannot be read: {0}")]
    ArtifactRestore(String),
    #[error(
        "tool artifact retention does not match its registered root: expected {expected}, got {actual}"
    )]
    ArtifactRetentionMismatch { expected: String, actual: String },
    #[error("conversation still has active tool executions: {0}")]
    ActiveConversation(String),
    #[error("tool execution SQLite store is unavailable: {0}")]
    Sqlite(String),
    #[error(transparent)]
    ArtifactRead(#[from] echo_agent::tools::files::artifact::ArtifactReadError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type ToolExecutionResult<T> = Result<T, ToolExecutionError>;

impl From<ToolPageError> for ToolExecutionError {
    fn from(error: ToolPageError) -> Self {
        match error {
            ToolPageError::InvalidCursor(cursor) => Self::InvalidCursor(cursor),
            ToolPageError::InvalidOutput(message) => Self::Sqlite(message),
        }
    }
}

/// 一次真实工具启动的值参数；不拥有执行器或另一个状态权威。
pub(crate) struct ToolExecutionStart<'a> {
    pub(crate) workspace_id: &'a str,
    pub(crate) owner: ToolExecutionOwner,
    pub(crate) conversation_id: Option<&'a str>,
    pub(crate) run_id: Option<&'a str>,
    pub(crate) call_id: &'a str,
    pub(crate) invocation: &'a ToolInvocation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolExecutionOwner {
    Chat { message_id: String },
    Subagent { subagent_run_id: String },
}

impl ToolExecutionOwner {
    fn key(&self) -> &str {
        match self {
            Self::Chat { message_id } => message_id,
            Self::Subagent { subagent_run_id } => subagent_run_id,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Chat { .. } => "chat",
            Self::Subagent { .. } => "subagent",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolExecutionSummary {
    /// Persistent physical owner identity; host generation is checked per read.
    pub database_id: String,
    pub id: String,
    pub call_id: String,
    pub owner: ToolExecutionOwner,
    pub workspace_id: String,
    pub conversation_id: Option<String>,
    pub run_id: Option<String>,
    pub name: String,
    pub args_preview: String,
    /// Bounded excerpt of the argument that best describes *what* the call does
    /// (command, path, pattern, query, task title). Derived at projection time
    /// from the complete invocation; `None` for unknown tools, missing fields or
    /// records written before this field existed. Readers must fall back to
    /// `args_preview` and never parse a truncated preview as JSON.
    #[serde(default)]
    pub display_detail: Option<String>,
    pub status: ToolExecutionStatus,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub duration_ms: Option<u64>,
    pub detail_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolExecutionDetailManifest {
    pub id: String,
    pub invocation: ToolInvocation,
    pub status: ToolExecutionStatus,
    pub result: Option<ToolResult>,
    pub output_bytes: u64,
}

/// Bounded GUI metadata. `None` plus a deferred flag means unread, not empty.
/// This type deliberately has no ToolResult output/error/data body fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionDisplayResult {
    pub kind: Option<echo_agent::tools::ToolResultKind>,
    pub kind_tag: String,
    pub kind_deferred: bool,
    pub success: bool,
    pub truncated: bool,
    pub mime_type: Option<String>,
    pub mime_type_deferred: bool,
    pub artifact: Option<echo_agent::tools::artifact::ToolOutputArtifactRef>,
    pub failure: Option<echo_agent::tools::ToolFailure>,
    pub failure_deferred: bool,
    pub metadata: Option<HashMap<String, String>>,
    pub metadata_deferred: bool,
    pub data_present: bool,
    pub data_json: Option<String>,
    pub data_deferred: bool,
    pub data_ref: Option<ToolExecutionContentRef>,
    pub output_present: bool,
    pub error_present: bool,
    pub canonical_result_deferred: bool,
    pub envelope_ref: ToolExecutionContentRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionDisplayManifest {
    pub id: String,
    pub invocation: Option<ToolInvocation>,
    pub canonical_invocation_json: Option<String>,
    pub invocation_ref: Option<ToolExecutionContentRef>,
    pub status: ToolExecutionStatus,
    pub result: Option<ToolExecutionDisplayResult>,
    pub output_bytes: u64,
}

/// Result of applying one canonical event to the durable projection.
///
/// Replayed events return the existing summary with `changed = false`. This
/// lets every surface share the same projector without emitting duplicate UI
/// updates when two canonical event buses observe the same execution.
#[derive(Debug, Clone)]
pub struct ToolExecutionMutation {
    pub summary: ToolExecutionSummary,
    pub changed: bool,
}

/// Complete current value stored in `echo_product_tool_execution.payload_content_id`.
///
/// The relational columns are the queryable projection (detail/execution/
/// conversation/run/status/updated); every other field of the entity - owner,
/// call identity, name, argument excerpts, exact start/finish times, the
/// invocation and terminal envelope are immutable references. Body fields use
/// fixed-size rows, so reading a head never hydrates canonical output. Explicit
/// detail reads reconstruct every original ToolResult field without truncation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredExecution {
    summary: ToolExecutionSummary,
    invocation: Option<ToolInvocation>,
    invocation_bytes: u64,
    result: Option<StoredResult>,
    streamed: bool,
    output_bytes: u64,
}

/// 界面只保存小字段摘要与框架原结果的不可变描述符。保持原有投影字段形状。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredResult {
    display: ToolExecutionDisplayResult,
    #[serde(flatten)]
    descriptor: ToolResultDescriptor,
}

#[derive(Default)]
struct SharedRepositoryState {
    projection_lock: Mutex<()>,
    writer: Mutex<Weak<ToolRuntimeWriter>>,
    output: Mutex<ToolExecutionRuntime>,
}

struct ToolRuntimeWriter {
    // This lease belongs to producer handles. Read-only repository objects
    // retain only Weak here and do not prolong an already retired writer.
    _authority: crate::state::business_authority::BusinessRuntimeAuthority,
    initialized: Mutex<bool>,
}

fn shared_repository_state(database: &SqliteDatabase) -> Arc<SharedRepositoryState> {
    type PhysicalRepositoryOwners = HashMap<(PathBuf, String), Weak<SharedRepositoryState>>;
    static OWNERS: OnceLock<Mutex<PhysicalRepositoryOwners>> = OnceLock::new();
    let mut owners = lock_recover(
        OWNERS.get_or_init(|| Mutex::new(HashMap::new())),
        "tool repository owners",
    );
    owners.retain(|_, owner| owner.strong_count() > 0);
    let key = (
        database.path().to_path_buf(),
        database.database_id().to_owned(),
    );
    if let Some(owner) = owners.get(&key).and_then(Weak::upgrade) {
        return owner;
    }
    let owner = Arc::new(SharedRepositoryState::default());
    owners.insert(key, Arc::downgrade(&owner));
    owner
}

pub struct ToolExecutionRepository {
    database: Option<SqliteDatabase>,
    unavailable: Option<String>,
    shared: Arc<SharedRepositoryState>,
    writer: Mutex<Option<Arc<ToolRuntimeWriter>>>,
    artifact_configs: Mutex<Vec<echo_agent::tools::artifact::ToolOutputArtifactConfig>>,
}

impl ToolExecutionRepository {
    /// Production constructor.
    ///
    /// `database` must be the same business database owner that stores the
    /// session/task rows, so the tool head, its output chunks, the content they
    /// reference and the original operation receipt commit in one owner. The
    /// tables are registered idempotently. This constructor performs no crash
    /// recovery: the admitted business runtime explicitly recovers its running
    /// rows before publishing producers. Read-only construction stays inert.
    pub fn from_database(database: SqliteDatabase) -> ToolExecutionResult<Self> {
        ensure_tool_execution_schema(&database)
            .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
        let shared = shared_repository_state(&database);
        let repository = Self {
            database: Some(database),
            unavailable: None,
            shared,
            writer: Mutex::new(None),
            artifact_configs: Mutex::new(Vec::new()),
        };
        Ok(repository)
    }

    /// Open a standalone tool-execution database rooted at `root`.
    ///
    /// This keeps the historic directory-shaped entry point working for call
    /// sites that only own a data directory. It creates
    /// `{root}/executions.sqlite` and uses it as the single authority - the
    /// previous `{detail_ref}.json` manifest and `{detail_ref}.stream.jsonl`
    /// files are neither written nor read. Production assembly should inject the
    /// workspace database with [`Self::from_database`] instead.
    pub fn open(root: impl Into<PathBuf>) -> ToolExecutionResult<Self> {
        let database = open_standalone_database(&root.into())?;
        let repository = Self::from_database(database)?;
        repository.recover_running_after_owner_admission()?;
        Ok(repository)
    }

    /// Recover only after the caller admitted the original business runtime
    /// owner. Plain SQL repository construction is side-effect free, so another
    /// reader/handle cannot classify a live producer as interrupted.
    pub(crate) fn recover_running_after_owner_admission(&self) -> ToolExecutionResult<()> {
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        // Local correctness: a second process must not settle the first live
        // producer's rows as crash residue. This is an OS owner lease, not an
        // Agent permission-mode gate; plain readers do not acquire it.
        let writer = {
            let mut owned = lock_recover(&self.writer, "tool producer authority");
            if owned.is_none() {
                let mut current =
                    lock_recover(&self.shared.writer, "shared tool producer authority");
                let writer = if let Some(writer) = current.upgrade() {
                    writer
                } else {
                    let database = self.database()?;
                    let authority =
                        crate::state::business_authority::BusinessRuntimeAuthority::acquire(
                            database,
                            &crate::state::business_schema::business_scope_id(database),
                        )
                        .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
                    let writer = Arc::new(ToolRuntimeWriter {
                        _authority: authority,
                        initialized: Mutex::new(false),
                    });
                    *current = Arc::downgrade(&writer);
                    writer
                };
                *owned = Some(writer);
            }
            owned.as_ref().cloned().ok_or_else(|| {
                ToolExecutionError::Sqlite("tool producer authority was not retained".into())
            })?
        };
        let mut initialized = lock_recover(&writer.initialized, "tool recovery initialization");
        if !*initialized {
            self.reconcile_tool_projections()?;
            // 旧生产者仅有已提交的流可恢复，不采用旧句柄遗留的缓冲。
            *self.output() = ToolExecutionRuntime::default();
            *initialized = true;
        }
        Ok(())
    }

    /// Open the standalone database without the restart recovery pass.
    ///
    /// Existing heads stay as persisted (in particular a `running` head is not
    /// settled) and the output buffer starts empty. Kept for call sites that only
    /// need a scratch sink; production uses [`Self::from_database`].
    pub fn without_initialization(root: impl Into<PathBuf>) -> Self {
        match open_standalone_database(&root.into()).and_then(|database| {
            ensure_tool_execution_schema(&database)
                .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
            Ok(database)
        }) {
            Ok(database) => Self {
                shared: shared_repository_state(&database),
                writer: Mutex::new(None),
                database: Some(database),
                unavailable: None,
                artifact_configs: Mutex::new(Vec::new()),
            },
            Err(error) => Self {
                database: None,
                unavailable: Some(error.to_string()),
                shared: Arc::new(SharedRepositoryState::default()),
                writer: Mutex::new(None),
                artifact_configs: Mutex::new(Vec::new()),
            },
        }
    }

    pub fn default_root() -> PathBuf {
        crate::data_root::user_data_path("tool-executions")
    }

    pub fn register_artifact_config(
        &self,
        config: echo_agent::tools::artifact::ToolOutputArtifactConfig,
    ) {
        let mut configs = lock_recover(&self.artifact_configs, "tool artifact roots");
        if configs
            .iter()
            .all(|existing| existing.root_dir != config.root_dir)
        {
            configs.push(config);
        }
    }

    pub fn project_start(
        &self,
        workspace_id: &str,
        owner: ToolExecutionOwner,
        conversation_id: Option<&str>,
        run_id: Option<&str>,
        call_id: &str,
        invocation: &ToolInvocation,
    ) -> ToolExecutionResult<ToolExecutionMutation> {
        self.commit_start(
            ToolExecutionStart {
                workspace_id,
                owner,
                conversation_id,
                run_id,
                call_id,
                invocation,
            },
            false,
            |_| Ok(()),
        )
    }

    /// 原工具副作用前的持久接纳。核同一物理owner，再把原ToolRepo启动
    /// 和调用方原业务见证放在同一事务；不构造native事件或提前写最终结果。
    /// 先前真实ToolCall已写的逻辑Start继续保留，不能因本次准入失败抹掉
    /// 真实观察；没有原逻辑行时，两写随本事务一起回滚。
    pub(crate) fn admit_tool_start(
        &self,
        captured_database: &SqliteDatabase,
        start: ToolExecutionStart<'_>,
        companion: impl FnOnce(
            &echo_agent::sqlite::rusqlite::Connection,
        ) -> echo_agent::error::Result<()>,
    ) -> ToolExecutionResult<ToolExecutionMutation> {
        let actual = self.database()?;
        if !actual.same_owner(captured_database)
            || actual.database_id() != captured_database.database_id()
            || actual.product_data_generation() != captured_database.product_data_generation()
            || actual.workspace_id() != Some(start.workspace_id)
        {
            return Err(ToolExecutionError::ProjectionConflict(
                "tool admission differs from its original physical database/scope/generation"
                    .into(),
            ));
        }
        if start.call_id.trim().is_empty()
            || start.owner.key().trim().is_empty()
            || start.invocation.name.trim().is_empty()
            || start.invocation.requested_name.trim().is_empty()
        {
            return Err(ToolExecutionError::InvalidIdentity(
                "tool admission has incomplete original invocation identity".into(),
            ));
        }
        self.commit_start(start, true, companion)
    }

    fn commit_start(
        &self,
        start: ToolExecutionStart<'_>,
        require_running: bool,
        companion: impl FnOnce(
            &echo_agent::sqlite::rusqlite::Connection,
        ) -> echo_agent::error::Result<()>,
    ) -> ToolExecutionResult<ToolExecutionMutation> {
        self.recover_running_after_owner_admission()?;
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        validate_workspace_id(start.workspace_id)?;
        let database_id = self.database()?.database_id();
        self.database_write(|transaction| {
            let outcome = start_in_transaction(transaction, database_id, &start, require_running)?;
            if let Ok(mutation) = &outcome {
                companion(transaction)?;
                if require_running {
                    calls::start_in(transaction, &mutation.summary.detail_ref)?;
                }
            }
            Ok(outcome)
        })?
    }

    /// Append non-terminal tool output without changing the canonical result.
    ///
    /// Chunks are buffered and committed in bounded batches; a read, close or
    /// removal flushes the pending batch for the execution first, so the
    /// durable stream never hides already-produced output.
    pub fn project_stream(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        call_id: &str,
        channel: ToolExecutionDetailChannel,
        text: &str,
    ) -> ToolExecutionResult<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.recover_running_after_owner_admission()?;
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let summary = self
            .checked_summary_for(workspace_id, owner, call_id)?
            .ok_or_else(|| ToolExecutionError::NotFound(call_id.to_string()))?;
        if summary.status != ToolExecutionStatus::Running {
            return Err(ToolExecutionError::ProjectionConflict(format!(
                "{}:{} stream after terminal {:?}",
                owner.key(),
                call_id,
                summary.status
            )));
        }
        let detail_ref = summary.detail_ref;
        self.output()
            .append(&detail_ref, channel, text, |batch, _| {
                self.commit_output(&detail_ref, batch)
            })
    }

    pub fn project_finish(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        call_id: &str,
        result: &ToolResult,
    ) -> ToolExecutionResult<ToolExecutionMutation> {
        self.recover_running_after_owner_admission()?;
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let existing = self
            .checked_summary_for(workspace_id, owner, call_id)?
            .ok_or_else(|| ToolExecutionError::NotFound(call_id.to_string()))?;
        self.flush_pending(&existing.detail_ref)?;
        let detail_ref = existing.detail_ref.clone();
        let workspace_owned = workspace_id.to_string();
        let mutation = self.database_write(|transaction| {
            let Some(header) = read_header(transaction, &detail_ref)? else {
                return Ok(Err(ToolExecutionError::NotFound(detail_ref.clone())));
            };
            if header.summary.workspace_id != workspace_owned
                || header.summary.owner != *owner
                || header.summary.call_id != call_id
            {
                return Ok(Err(ToolExecutionError::NotFound(detail_ref.clone())));
            }
            project_terminal(transaction, header, result)
        })??;
        if mutation.changed {
            self.output().discard(&mutation.summary.detail_ref);
        }
        Ok(mutation)
    }

    /// Persist the final result from the original execution owner. A cache hit
    /// or a policy rejection can finish without a physical-attempt start.
    /// These are ordinary current-row writes; a save failure never authorizes
    /// replay of a tool's external effects.
    pub(crate) fn save_terminal_result(
        &self,
        captured_database: &SqliteDatabase,
        start: ToolExecutionStart<'_>,
        result: &ToolResult,
        stream_capture_complete: bool,
    ) -> ToolExecutionResult<ToolExecutionMutation> {
        let actual = self.database()?;
        if !actual.same_owner(captured_database)
            || actual.database_id() != captured_database.database_id()
            || actual.product_data_generation() != captured_database.product_data_generation()
            || actual.workspace_id() != Some(start.workspace_id)
            || start.call_id.trim().is_empty()
            || start.owner.key().trim().is_empty()
            || start.invocation.name.trim().is_empty()
            || start.invocation.requested_name.trim().is_empty()
        {
            return Err(ToolExecutionError::ProjectionConflict(
                "tool result differs from its original database/scope/call owner".into(),
            ));
        }
        self.recover_running_after_owner_admission()?;
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let identity = execution_identity(start.workspace_id, &start.owner, start.call_id);
        let mut stream_capture_complete = stream_capture_complete;
        if let Some(existing) =
            self.checked_summary_for(start.workspace_id, &start.owner, start.call_id)?
            && existing.status == ToolExecutionStatus::Running
            && stream_capture_complete
            && let Err(error) = self.flush_pending(&existing.detail_ref)
        {
            tracing::warn!(
                detail_ref = %existing.detail_ref,
                %error,
                "tool stream flush failed before terminal result; preserving the real result with an incomplete stream marker"
            );
            stream_capture_complete = false;
        }
        let mut stored_result = result.clone();
        if !stream_capture_complete {
            stored_result
                .metadata
                .insert("stream_capture_complete".into(), "false".into());
        }
        let database_id = actual.database_id().to_owned();
        let result = self.database_write(|transaction| {
            if let Err(error) = start_in_transaction(transaction, &database_id, &start, false)? {
                return Ok(Err(error));
            }
            let Some(header) = read_header_by_identity(transaction, &identity)? else {
                return Ok(Err(ToolExecutionError::NotFound(start.call_id.to_owned())));
            };
            if header.summary.owner != start.owner
                || header.summary.workspace_id != start.workspace_id
                || header.summary.conversation_id.as_deref() != start.conversation_id
                || header.summary.run_id.as_deref() != start.run_id
            {
                return Ok(Err(ToolExecutionError::ProjectionConflict(format!(
                    "{}:{} terminal owner",
                    start.owner.key(),
                    start.call_id
                ))));
            }
            project_terminal(transaction, header, &stored_result)
        })??;
        if result.changed {
            self.output().discard(&result.summary.detail_ref);
        }
        Ok(result)
    }

    pub fn terminate_orphan(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        call_id: &str,
        status: ToolExecutionStatus,
    ) -> ToolExecutionResult<ToolExecutionMutation> {
        self.recover_running_after_owner_admission()?;
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        if !status.is_orphan_terminal() {
            return Err(ToolExecutionError::InvalidTerminalStatus(status));
        }
        let existing = self
            .checked_summary_for(workspace_id, owner, call_id)?
            .ok_or_else(|| ToolExecutionError::NotFound(call_id.to_string()))?;
        if existing.status != ToolExecutionStatus::Running {
            return Ok(ToolExecutionMutation {
                summary: existing,
                changed: false,
            });
        }
        self.flush_pending(&existing.detail_ref)?;
        let detail_ref = existing.detail_ref.clone();
        let workspace_owned = workspace_id.to_string();
        let outcome = self.database_write(|transaction| {
            let Some(mut header) = read_header(transaction, &detail_ref)? else {
                return Ok(Err(ToolExecutionError::NotFound(detail_ref.clone())));
            };
            if header.summary.workspace_id != workspace_owned {
                return Ok(Err(ToolExecutionError::NotFound(detail_ref.clone())));
            }
            if header.summary.status != ToolExecutionStatus::Running {
                return Ok(Ok(None));
            }
            let finished_at = now_millis();
            header.summary.status = calls::orphan_in(transaction, &detail_ref, status)?;
            header.summary.finished_at = Some(finished_at);
            header.summary.duration_ms =
                Some(finished_at.saturating_sub(header.summary.started_at));
            let (bytes, any) = calls::stream_extent(transaction, &detail_ref)?;
            if header.streamed && bytes != header.output_bytes {
                return Err(ReactError::Other(
                    "terminal tool stream has missing current body rows".into(),
                ));
            }
            header.streamed = any;
            header.output_bytes = bytes;
            update_head(transaction, &detail_ref, &header)?;
            Ok(Ok(Some(header.summary)))
        })??;
        match outcome {
            None => Ok(ToolExecutionMutation {
                summary: existing,
                changed: false,
            }),
            Some(summary) => {
                self.output().discard(&summary.detail_ref);
                Ok(ToolExecutionMutation {
                    summary,
                    changed: true,
                })
            }
        }
    }

    /// Read only bounded GUI projections. Canonical result hydration remains
    /// the explicit `detail_manifest` API and is never part of this request.
    pub fn display_manifest(
        &self,
        workspace_id: &str,
        detail_ref: &str,
    ) -> ToolExecutionResult<ToolExecutionDisplayManifest> {
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let header = self.read_execution(workspace_id, detail_ref)?;
        let canonical_invocation_json = if header.invocation_bytes <= 4096 {
            let json = self.database_read(|connection| {
                calls::load_field(
                    connection,
                    detail_ref,
                    "invocation",
                    header.invocation_bytes,
                )
            })?;
            decode_invocation(&json, &header)
                .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
            Some(json)
        } else {
            None
        };
        Ok(ToolExecutionDisplayManifest {
            id: header.summary.id,
            invocation: header.invocation,
            canonical_invocation_json,
            invocation_ref: Some(ToolExecutionContentRef {
                part: ToolExecutionMetadataPart::Invocation,
                byte_length: header.invocation_bytes,
            }),
            status: header.summary.status,
            result: header.result.map(|result| result.display),
            output_bytes: header
                .output_bytes
                .saturating_add(self.output().pending_bytes(detail_ref)),
        })
    }

    pub fn read_metadata(
        &self,
        workspace_id: &str,
        detail_ref: &str,
        part: ToolExecutionMetadataPart,
        cursor: Option<&str>,
        limit: usize,
    ) -> ToolExecutionResult<ToolExecutionDetailPage> {
        let header = self.read_execution(workspace_id, detail_ref)?;
        let (kind, bytes) = match part {
            ToolExecutionMetadataPart::Invocation => ("invocation", header.invocation_bytes),
            ToolExecutionMetadataPart::ResultData => {
                let result = header.result.as_ref().ok_or_else(|| {
                    ToolExecutionError::NotFound("terminal result data is not available".into())
                })?;
                result.descriptor.data_source().ok_or_else(|| {
                    ToolExecutionError::NotFound("structured result data is absent".into())
                })?
            }
            ToolExecutionMetadataPart::ResultEnvelope => (
                "envelope",
                header
                    .result
                    .as_ref()
                    .ok_or_else(|| {
                        ToolExecutionError::NotFound(
                            "terminal result envelope is not available".into(),
                        )
                    })?
                    .descriptor
                    .envelope_bytes,
            ),
        };
        self.database_read(|connection| {
            Ok(calls::read_page(
                connection,
                detail_ref,
                kind,
                cursor,
                limit,
                true,
                Some(bytes),
            ))
        })?
        .map_err(Into::into)
    }

    pub fn detail_manifest(
        &self,
        workspace_id: &str,
        detail_ref: &str,
    ) -> ToolExecutionResult<ToolExecutionDetailManifest> {
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let header = self.read_flushed(workspace_id, detail_ref)?;
        let (invocation, result) =
            self.database_read(|connection| load_canonical_detail(connection, &header))?;
        Ok(ToolExecutionDetailManifest {
            id: header.summary.id,
            invocation,
            status: header.summary.status,
            result,
            output_bytes: header.output_bytes,
        })
    }

    /// Validate the terminal artifact recorded by one canonical tool detail.
    ///
    /// This uses the repository's registered artifact roots and the framework
    /// canonical reader, so callers cannot display an unscoped, missing,
    /// resized, or SHA-mismatched path supplied only through metadata.
    pub fn verified_artifact_reference(
        &self,
        workspace_id: &str,
        detail_ref: &str,
    ) -> ToolExecutionResult<Option<echo_agent::tools::artifact::ToolOutputArtifactRef>> {
        let manifest = self.read_execution(workspace_id, detail_ref)?;
        let Some(result) = manifest.result.as_ref() else {
            return Ok(None);
        };
        let Some(artifact) = result.descriptor.artifact.clone() else {
            return Ok(None);
        };
        let config = self.artifact_config_for(&artifact.path).ok_or_else(|| {
            ToolExecutionError::ArtifactRootUnavailable(artifact.path.display().to_string())
        })?;
        artifact_page(&config, &artifact, None, 4)?;
        Ok(Some(artifact))
    }

    pub fn read_output(
        &self,
        workspace_id: &str,
        detail_ref: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> ToolExecutionResult<ToolExecutionDetailPage> {
        self.read_output_with_resolver(workspace_id, detail_ref, cursor, limit, None)
    }

    /// Read a tool artifact from an explicitly verified application backup.
    /// The resolver only supplies a package-local path for this bounded read;
    /// the canonical SQLite artifact reference is never rewritten.
    pub fn read_output_with_resolver(
        &self,
        workspace_id: &str,
        detail_ref: &str,
        cursor: Option<&str>,
        limit: usize,
        resolver: Option<&dyn crate::api::application_backup::VerifiedApplicationFileResolver>,
    ) -> ToolExecutionResult<ToolExecutionDetailPage> {
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let header = self.read_flushed(workspace_id, detail_ref)?;
        let terminal = header.summary.status != ToolExecutionStatus::Running;
        // A detail that ever stored chunks is read only through the chunk
        // keyset; otherwise the cursor belongs to the artifact page protocol and
        // must reach `read_artifact_page` untouched instead of being parsed as a
        // chunk position.
        let has_chunks = header.streamed;
        if has_chunks {
            return self
                .database_read(|connection| {
                    Ok(calls::read_page(
                        connection,
                        detail_ref,
                        STREAM_KIND,
                        cursor,
                        limit,
                        terminal,
                        Some(header.output_bytes),
                    ))
                })?
                .map_err(Into::into);
        }
        let Some(result) = header.result.as_ref() else {
            if let Some(cursor) = cursor {
                return Err(ToolExecutionError::InvalidCursor(cursor.to_string()));
            }
            return Ok(ToolExecutionDetailPage {
                chunks: Vec::new(),
                next_cursor: None,
                complete: terminal,
            });
        };
        if let Some(artifact) = result.descriptor.artifact.as_ref() {
            let (config, read_reference) = if let Some(resolver) = resolver {
                let managed = resolver
                    .resolve(
                        crate::api::application_backup::ManagedFileKind::ToolOutput,
                        &artifact.path,
                        artifact.artifact_bytes,
                        &artifact.sha256,
                    )
                    .map_err(|error| ToolExecutionError::ArtifactRestore(error.to_string()))?
                    .ok_or_else(|| {
                        ToolExecutionError::ArtifactRestore(format!(
                            "verified package does not contain {}",
                            artifact.path.display()
                        ))
                    })?;
                if managed.byte_length != artifact.artifact_bytes
                    || !managed.sha256.eq_ignore_ascii_case(&artifact.sha256)
                {
                    return Err(ToolExecutionError::ArtifactRestore(
                        "verified package artifact differs from the SQLite reference".into(),
                    ));
                }
                if !managed.root.is_absolute() || !managed.path.starts_with(&managed.root) {
                    return Err(ToolExecutionError::ArtifactRestore(
                        "verified package artifact escaped its trusted managed root".into(),
                    ));
                }
                let config = echo_agent::tools::artifact::ToolOutputArtifactConfig::new(
                    managed.root,
                    artifact.retention.clone(),
                );
                let mut read_reference = artifact.clone();
                read_reference.path = managed.path;
                read_reference.sha256 = managed.sha256.to_ascii_lowercase();
                (config, read_reference)
            } else {
                let config = self.artifact_config_for(&artifact.path).ok_or_else(|| {
                    ToolExecutionError::ArtifactRootUnavailable(artifact.path.display().to_string())
                })?;
                (config, artifact.clone())
            };
            return artifact_page(&config, &read_reference, cursor, limit);
        }
        let (kind, expected) = result.descriptor.output_source();
        self.database_read(|connection| {
            Ok(calls::read_page(
                connection,
                detail_ref,
                kind,
                cursor,
                limit,
                terminal,
                Some(expected),
            ))
        })?
        .map_err(Into::into)
    }

    pub fn checked_summaries_for_conversation(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> ToolExecutionResult<Vec<ToolExecutionSummary>> {
        let prefix = workspace_identity_prefix(workspace_id);
        self.database_read(|connection| {
            collect_summaries(connection, Some(conversation_id), Some(&prefix), false)
        })
    }
    pub fn summaries_for_conversation(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Vec<ToolExecutionSummary> {
        self.checked_summaries_for_conversation(workspace_id, conversation_id)
            .unwrap_or_else(|error| {
                tracing::error!(%error,"tool summary read failed");
                Vec::new()
            })
    }

    pub fn checked_summary_for(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        call_id: &str,
    ) -> ToolExecutionResult<Option<ToolExecutionSummary>> {
        let identity = execution_identity(workspace_id, owner, call_id);
        self.database_read(|connection| {
            Ok(read_header_by_identity(connection, &identity)?.map(|head| head.summary))
        })
    }

    pub(crate) fn observe_start(
        &self,
        start: ToolExecutionStart<'_>,
    ) -> ToolExecutionResult<Option<ToolExecutionSummary>> {
        let identity = execution_identity(start.workspace_id, &start.owner, start.call_id);
        self.database_read(|connection| {
            let Some(header) = read_header_by_identity(connection, &identity)? else {
                // Invocation notification can precede physical admission. Its
                // observer does not create a second authoritative start.
                return Ok(None);
            };
            if load_invocation(connection, &header)? != *start.invocation
                || header.summary.owner != start.owner
                || header.summary.conversation_id.as_deref() != start.conversation_id
                || header.summary.run_id.as_deref() != start.run_id
            {
                return Err(ReactError::Other(
                    "tool notification differs from the saved original invocation".into(),
                ));
            }
            if header.summary.status != ToolExecutionStatus::Running {
                return Ok(None);
            }
            Ok(Some(header.summary))
        })
    }

    pub(crate) fn observe_result(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        call_id: &str,
        result: &ToolResult,
    ) -> ToolExecutionResult<ToolExecutionSummary> {
        let identity = execution_identity(workspace_id, owner, call_id);
        self.database_read(|connection| {
            let header = read_header_by_identity(connection, &identity)?.ok_or_else(|| {
                ReactError::Other("tool result was not saved by its execution owner".into())
            })?;
            let stored = header.result.as_ref().ok_or_else(|| {
                ReactError::Other("tool notification precedes its saved terminal result".into())
            })?;
            if stored.descriptor.digest != result_digest(result)? {
                // Only this storage-owned annotation may differ from the
                // actual runtime event. Decode through the canonical codec so
                // every other field remains covered by its original digest.
                let (_, saved) = load_canonical_detail(connection, &header)?;
                let mut saved = saved.ok_or_else(|| {
                    ReactError::Other("saved terminal result envelope is unavailable".into())
                })?;
                if saved
                    .metadata
                    .get("stream_capture_complete")
                    .map(String::as_str)
                    != Some("false")
                {
                    return Err(ReactError::Other(
                        "tool notification differs from the saved original result".into(),
                    ));
                }
                saved.metadata.remove("stream_capture_complete");
                let mut actual = result.clone();
                actual.metadata.remove("stream_capture_complete");
                if result_digest(&saved)? != result_digest(&actual)? {
                    return Err(ReactError::Other(
                        "tool notification differs from the saved original result".into(),
                    ));
                }
            }
            Ok(header.summary)
        })
    }

    pub(crate) fn settled_for_owner(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
    ) -> ToolExecutionResult<Vec<ToolExecutionSummary>> {
        let prefix = workspace_identity_prefix(workspace_id);
        self.database_read(|connection| {
            Ok(collect_summaries(connection, None, Some(&prefix), false)?
                .into_iter()
                .filter(|summary| {
                    summary.owner == *owner && summary.status != ToolExecutionStatus::Running
                })
                .collect())
        })
    }
    pub fn summary_for(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        call_id: &str,
    ) -> Option<ToolExecutionSummary> {
        self.checked_summary_for(workspace_id, owner, call_id)
            .unwrap_or_else(|error| {
                tracing::error!(%error,"tool summary read failed");
                None
            })
    }

    pub fn terminate_running_for_owner(
        &self,
        workspace_id: &str,
        owner: &ToolExecutionOwner,
        status: ToolExecutionStatus,
    ) -> ToolExecutionResult<Vec<ToolExecutionSummary>> {
        if !status.is_orphan_terminal() {
            return Err(ToolExecutionError::InvalidTerminalStatus(status));
        }
        let prefix = workspace_identity_prefix(workspace_id);
        let call_ids = self
            .database_read(|connection| collect_summaries(connection, None, Some(&prefix), true))?
            .into_iter()
            .filter(|summary| summary.owner == *owner)
            .map(|summary| summary.call_id)
            .collect::<Vec<_>>();
        let mut summaries = Vec::with_capacity(call_ids.len());
        for call_id in call_ids {
            let mutation = self.terminate_orphan(workspace_id, owner, &call_id, status)?;
            if mutation.changed {
                summaries.push(mutation.summary);
            }
        }
        Ok(summaries)
    }

    pub fn remove_conversation(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> ToolExecutionResult<()> {
        validate_workspace_id(workspace_id)?;
        self.recover_running_after_owner_admission()?;
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let prefix = workspace_identity_prefix(workspace_id);
        let conversation = conversation_id.to_string();
        self.database_write(|transaction| {
            if has_running_for_conversation(transaction, &conversation, &prefix)? {
                return Ok(Err(ToolExecutionError::ActiveConversation(
                    conversation.clone(),
                )));
            }
            delete_projection_rows(transaction, &prefix, Some(&conversation))?;
            Ok(Ok(()))
        })?
    }

    pub fn remove_workspace(&self, workspace_id: &str) -> ToolExecutionResult<()> {
        validate_workspace_id(workspace_id)?;
        self.recover_running_after_owner_admission()?;
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let prefix = workspace_identity_prefix(workspace_id);
        let workspace_owned = workspace_id.to_string();
        self.database_write(|transaction| {
            if has_running_for_workspace(transaction, &prefix)? {
                return Ok(Err(ToolExecutionError::ActiveConversation(
                    workspace_owned.clone(),
                )));
            }
            delete_projection_rows(transaction, &prefix, None)?;
            Ok(Ok(()))
        })?
    }

    fn commit_output(
        &self,
        detail_ref: &str,
        chunks: &[ToolExecutionDetailChunk],
    ) -> ToolExecutionResult<()> {
        let _producer = lock_recover(&self.shared.writer, "tool stream original producer")
            .upgrade()
            .ok_or_else(|| {
                ToolExecutionError::ProjectionConflict(
                    "uncommitted stream belongs to a retired producer".into(),
                )
            })?;
        self.database_write(|tx| {
            let Some(mut head) = read_header(tx, detail_ref)? else {
                // 删除后的迟到通知不能复活旧投影。
                return Ok(());
            };
            if head.summary.status != ToolExecutionStatus::Running {
                return Err(ReactError::Other(
                    "tool stream arrived after terminal settlement".into(),
                ));
            }
            head.output_bytes = calls::append_stream_in(tx, detail_ref, head.output_bytes, chunks)?;
            head.streamed = true;
            update_head(tx, detail_ref, &head)
        })
    }

    fn flush_pending(&self, detail_ref: &str) -> ToolExecutionResult<()> {
        self.output()
            .flush(detail_ref, |batch, _| self.commit_output(detail_ref, batch))
    }

    /// Settle executions a previous process left running.
    /// 同进程内未启动的调用可以暂时显示为中断，等待原结果。跨进程后只有原执行回执
    /// 能区分这种接纳和已明确中断的终态。重复核对不能刷新完成时间或重复写入。
    fn reconcile_tool_projections(&self) -> ToolExecutionResult<()> {
        self.database_write(|transaction| {
            let detail_refs = {
                let mut statement = transaction
                    .prepare(
                        "SELECT detail_ref FROM echo_product_tool_execution
                         WHERE status IN ('running','interrupted')",
                    )
                    .map_err(sqlite_failure)?;
                let mut rows = statement.query([]).map_err(sqlite_failure)?;
                let mut detail_refs = Vec::new();
                while let Some(row) = rows.next().map_err(sqlite_failure)? {
                    detail_refs.push(row.get::<_, String>(0).map_err(sqlite_failure)?);
                }
                detail_refs
            };
            for detail_ref in detail_refs {
                let Some(mut header) = read_header(transaction, &detail_ref)? else {
                    continue;
                };
                let status = calls::recover_in(transaction, &detail_ref)?;
                if header.summary.status == status {
                    continue;
                }
                let finished_at = now_millis();
                header.summary.status = status;
                header.summary.finished_at = Some(finished_at);
                header.summary.duration_ms =
                    Some(finished_at.saturating_sub(header.summary.started_at));
                let (bytes, any) = calls::stream_extent(transaction, &detail_ref)?;
                if header.streamed && bytes != header.output_bytes {
                    return Err(ReactError::Other(
                        "recovering tool stream has missing current body rows".into(),
                    ));
                }
                header.streamed = any;
                header.output_bytes = bytes;
                update_head(transaction, &detail_ref, &header)?;
            }
            Ok(())
        })
    }

    fn read_flushed(
        &self,
        workspace_id: &str,
        detail_ref: &str,
    ) -> ToolExecutionResult<StoredExecution> {
        let original = self.read_execution(workspace_id, detail_ref)?;
        if self.output().pending_bytes(detail_ref) == 0 {
            return Ok(original);
        }
        self.flush_pending(detail_ref)?;
        self.read_execution(workspace_id, detail_ref)
    }

    fn read_execution(
        &self,
        workspace_id: &str,
        detail_ref: &str,
    ) -> ToolExecutionResult<StoredExecution> {
        let detail = detail_ref.to_string();
        let found = self.database_read(|connection| read_header(connection, &detail))?;
        let Some(header) = found else {
            return Err(ToolExecutionError::NotFound(detail_ref.to_string()));
        };
        if header.summary.workspace_id != workspace_id {
            return Err(ToolExecutionError::NotFound(detail_ref.to_string()));
        }
        Ok(header)
    }

    fn database_read<T>(
        &self,
        operation: impl FnOnce(
            &echo_agent::sqlite::rusqlite::Connection,
        ) -> echo_agent::error::Result<T>,
    ) -> ToolExecutionResult<T> {
        self.database()?
            .read_blocking(None, operation)
            .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))
    }

    fn database_write<T>(
        &self,
        operation: impl FnOnce(
            &echo_agent::sqlite::rusqlite::Transaction<'_>,
        ) -> echo_agent::error::Result<T>,
    ) -> ToolExecutionResult<T> {
        self.database()?
            .transaction_blocking(None, operation)
            .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))
    }

    pub fn validate_detail_binding(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        database_id: &str,
        detail_ref: &str,
    ) -> ToolExecutionResult<()> {
        if self.database_id()? != database_id {
            return Err(ToolExecutionError::ProjectionConflict(
                "tool detail belongs to another physical database".into(),
            ));
        }
        let head = self.read_execution(workspace_id, detail_ref)?;
        if head.summary.conversation_id.as_deref() != Some(conversation_id) {
            return Err(ToolExecutionError::ProjectionConflict(
                "tool detail belongs to another conversation".into(),
            ));
        }
        Ok(())
    }

    pub fn database_id(&self) -> ToolExecutionResult<&str> {
        Ok(self.database()?.database_id())
    }

    pub(crate) fn shares_database_owner(
        &self,
        database: &SqliteDatabase,
    ) -> ToolExecutionResult<bool> {
        Ok(self.database()?.same_owner(database))
    }

    fn database(&self) -> ToolExecutionResult<&SqliteDatabase> {
        self.database.as_ref().ok_or_else(|| {
            ToolExecutionError::Sqlite(
                self.unavailable
                    .clone()
                    .unwrap_or_else(|| "tool execution database is not open".to_string()),
            )
        })
    }

    fn artifact_config_for(
        &self,
        path: &Path,
    ) -> Option<echo_agent::tools::artifact::ToolOutputArtifactConfig> {
        let canonical_path = fs::canonicalize(path).ok()?;
        let configs = lock_recover(&self.artifact_configs, "tool artifact roots");
        configs.iter().find_map(|config| {
            let canonical_root = fs::canonicalize(&config.root_dir).ok()?;
            canonical_path
                .starts_with(canonical_root)
                .then(|| config.clone())
        })
    }

    fn output(&self) -> MutexGuard<'_, ToolExecutionRuntime> {
        lock_recover(&self.shared.output, "tool execution output")
    }
}

impl Drop for ToolExecutionRepository {
    /// Commit any still-buffered stream chunks.
    ///
    /// Streaming is batched, so a clean shutdown must not silently discard the
    /// tail of a running tool's output. A hard crash can lose at most one
    /// uncommitted batch; the durable stream still ends at a committed chunk
    /// boundary, and the head payload never claims those bytes.
    fn drop(&mut self) {
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let detail_refs = self
            .output()
            .pending_ids()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        for detail_ref in detail_refs {
            if let Err(error) = self.flush_pending(&detail_ref) {
                tracing::warn!(
                    %detail_ref,
                    %error,
                    "failed to commit buffered tool output while closing the repository"
                );
            }
        }
    }
}

/// Create the tool-execution tables in `database` (idempotent).
///
/// Echo registers this in `state::business_schema` so the tables are created
/// while opening the workspace database; calling it again is a no-op.
pub fn ensure_tool_execution_schema(database: &SqliteDatabase) -> anyhow::Result<()> {
    echo_agent::sqlite::ensure_execution_schema(database)?;
    database
        .transaction_blocking(None, |transaction| {
            transaction
                .execute_batch(TOOL_EXECUTION_DDL)
                .map_err(|error| {
                    ReactError::Other(format!(
                        "create tool execution SQLite tables failed: {error}"
                    ))
                })
        })
        .map_err(anyhow::Error::new)?;
    Ok(())
}

fn open_standalone_database(root: &Path) -> ToolExecutionResult<SqliteDatabase> {
    fs::create_dir_all(root)?;
    SqliteDatabase::open_workspace_core(
        root.join(STANDALONE_FILE),
        STANDALONE_GENERATION,
        STANDALONE_WORKSPACE,
    )
    .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))
}

fn sqlite_failure(error: echo_agent::sqlite::rusqlite::Error) -> ReactError {
    ReactError::Other(format!("tool execution SQLite statement failed: {error}"))
}

/// Injective identity of one execution inside a workspace.
///
/// `echo_product_tool_execution.invocation_key` has no companion scope column, so
/// the workspace, owner kind, owner key and call id are escaped (only `%` and
/// `:`) and joined with `:`: the value is both the exact cache key and a stable
/// prefix the removal paths use to select one workspace's rows.
fn execution_identity(workspace_id: &str, owner: &ToolExecutionOwner, call_id: &str) -> String {
    format!(
        "{}:{}:{}:{}",
        escape_identity(workspace_id),
        owner.kind(),
        escape_identity(owner.key()),
        escape_identity(call_id)
    )
}

fn workspace_identity_prefix(workspace_id: &str) -> String {
    format!("{}:", escape_identity(workspace_id))
}

fn escape_identity(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '%' => escaped.push_str("%25"),
            ':' => escaped.push_str("%3A"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn timestamp_text(millis: u64) -> String {
    let clamped = i64::try_from(millis).unwrap_or(i64::MAX);
    chrono::DateTime::from_timestamp_millis(clamped)
        .map(|value| value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

fn start_in_transaction(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    database_id: &str,
    start: &ToolExecutionStart<'_>,
    require_running: bool,
) -> echo_agent::error::Result<ToolExecutionResult<ToolExecutionMutation>> {
    let workspace_id = start.workspace_id;
    let owner = &start.owner;
    let conversation_id = start.conversation_id;
    let run_id = start.run_id;
    let call_id = start.call_id;
    let invocation = start.invocation;
    let identity = execution_identity(workspace_id, owner, call_id);
    if let Some(header) = read_header_by_identity(transaction, &identity)? {
        let original: ToolInvocation = load_invocation(transaction, &header)?;
        if original != *invocation
            || header.summary.owner != *owner
            || header.summary.workspace_id != workspace_id
            || header.summary.conversation_id.as_deref() != conversation_id
            || header.summary.run_id.as_deref() != run_id
        {
            return Ok(Err(ToolExecutionError::ProjectionConflict(format!(
                "{}:{call_id}",
                owner.key()
            ))));
        }
        if require_running && header.summary.status != ToolExecutionStatus::Running {
            return Ok(Err(ToolExecutionError::ProjectionConflict(format!(
                "{}:{call_id} cannot restart a settled tool execution",
                owner.key()
            ))));
        }
        return Ok(Ok(ToolExecutionMutation {
            summary: header.summary,
            changed: false,
        }));
    }
    let detail_ref = format!(
        "{}-{}",
        echo_agent::tools::artifact::artifact_scope_component(workspace_id),
        uuid::Uuid::new_v4()
    );
    let summary = ToolExecutionSummary {
        database_id: database_id.to_owned(),
        id: detail_ref.clone(),
        call_id: call_id.into(),
        owner: owner.clone(),
        workspace_id: workspace_id.into(),
        conversation_id: conversation_id.map(str::to_owned),
        run_id: run_id.map(str::to_owned),
        name: invocation.name.clone(),
        args_preview: preview_args(&invocation.args),
        display_detail: tool_display_detail(&invocation.name, &invocation.args),
        status: ToolExecutionStatus::Running,
        started_at: now_millis(),
        finished_at: None,
        duration_ms: None,
        detail_ref: detail_ref.clone(),
    };
    let parent = match owner {
        ToolExecutionOwner::Chat { .. } => None,
        ToolExecutionOwner::Subagent { subagent_run_id } => Some(
            echo_agent::execution::agent_execution_id(workspace_id, subagent_run_id),
        ),
    };
    let invocation_bytes = calls::admit_in(
        transaction,
        workspace_id,
        &detail_ref,
        parent.as_deref(),
        call_id,
        invocation,
    )?;
    let header = StoredExecution {
        summary: summary.clone(),
        invocation: bounded_clone(invocation, 4096)?,
        invocation_bytes,
        result: None,
        streamed: false,
        output_bytes: 0,
    };
    insert_head(
        transaction,
        &detail_ref,
        &identity,
        conversation_id,
        run_id,
        &header,
    )?;
    Ok(Ok(ToolExecutionMutation {
        summary,
        changed: true,
    }))
}

fn insert_head(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    detail_ref: &str,
    invocation_key: &str,
    conversation_id: Option<&str>,
    run_id: Option<&str>,
    header: &StoredExecution,
) -> echo_agent::error::Result<()> {
    let content_id = put_json(transaction, CODEC_JSON, header)?;
    transaction
        .execute(
            "INSERT INTO echo_product_tool_execution \
                 (detail_ref, invocation_key, conversation_id, run_id, status, payload_content_id, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                detail_ref,
                invocation_key,
                conversation_id,
                run_id,
                header.summary.status.as_token(),
                content_id,
                timestamp_text(now_millis()),
            ],
        )
        .map_err(|error| {
            ReactError::Other(format!("insert tool execution head '{detail_ref}' failed: {error}"))
        })?;
    Ok(())
}

fn update_head(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    detail_ref: &str,
    header: &StoredExecution,
) -> echo_agent::error::Result<()> {
    let content_id = put_json(transaction, CODEC_JSON, header)?;
    let changed = transaction
        .execute(
            "UPDATE echo_product_tool_execution \
             SET status = ?2, payload_content_id = ?3, updated_at = ?4 WHERE detail_ref = ?1",
            params![
                detail_ref,
                header.summary.status.as_token(),
                content_id,
                timestamp_text(now_millis()),
            ],
        )
        .map_err(|error| {
            ReactError::Other(format!(
                "update tool execution head '{detail_ref}' failed: {error}"
            ))
        })?;
    if changed == 0 {
        return Err(ReactError::Other(format!(
            "tool execution head '{detail_ref}' disappeared during update"
        )));
    }
    Ok(())
}

/// 只核head自己携带的小字段及引用形状。普通GUI不为这个检查读取
/// deferred正文；与完整canonical值的逐值校验由同一load_* codec执行。
fn validate_header_projection(header: &StoredExecution) -> echo_agent::error::Result<()> {
    let invalid = || {
        ReactError::Other("tool head bounded projection shape disagrees with its descriptor".into())
    };
    if header.invocation.is_some() != (header.invocation_bytes <= 4096) {
        return Err(invalid());
    }
    if let Some(invocation) = header.invocation.as_ref() {
        let bytes =
            serde_json::to_vec(invocation).map_err(|error| ReactError::Other(error.to_string()))?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != header.invocation_bytes
            || invocation.name != header.summary.name
            || tool_display_detail(&invocation.name, &invocation.args)
                != header.summary.display_detail
        {
            return Err(invalid());
        }
    }
    let Some(stored) = header.result.as_ref() else {
        if header.summary.status != ToolExecutionStatus::Running
            && !header.summary.status.is_orphan_terminal()
        {
            return Err(invalid());
        }
        return Ok(());
    };
    if header.summary.status == ToolExecutionStatus::Running {
        return Err(invalid());
    }
    let display = &stored.display;
    let stored = &stored.descriptor;
    if display.data_present != stored.data_present
        || stored.data_present != stored.data_bytes.is_some()
        || (stored.data_from_output
            && (!stored.data_present || stored.data_bytes != Some(stored.output_bytes)))
        || display.output_present != (stored.output_bytes > 0)
        || display.error_present != stored.error_bytes.is_some()
        || display.kind_deferred != display.kind.is_none()
        || display.metadata_deferred != display.metadata.is_none()
        || (display.failure_deferred && display.failure.is_some())
        || (display.mime_type_deferred && display.mime_type.is_some())
        || !display.canonical_result_deferred
        || display.artifact != stored.artifact
        || !matches!(
            display.envelope_ref.part,
            ToolExecutionMetadataPart::ResultEnvelope
        )
        || display.envelope_ref.byte_length != stored.envelope_bytes
    {
        return Err(invalid());
    }
    match (&display.data_ref, stored.data_bytes) {
        (None, None) => {}
        (Some(reference), Some(bytes))
            if matches!(reference.part, ToolExecutionMetadataPart::ResultData)
                && reference.byte_length == bytes => {}
        _ => return Err(invalid()),
    }
    if display.data_deferred != stored.data_bytes.is_some_and(|bytes| bytes > 4096)
        || display.data_json.is_some() != stored.data_bytes.is_some_and(|bytes| bytes <= 4096)
    {
        return Err(invalid());
    }
    if let Some(json) = display.data_json.as_ref() {
        if Some(u64::try_from(json.len()).unwrap_or(u64::MAX)) != stored.data_bytes {
            return Err(invalid());
        }
        let _: serde_json::Value = serde_json::from_str(json).map_err(|_| invalid())?;
    }
    if display
        .kind
        .as_ref()
        .is_some_and(|kind| kind_tag(kind) != display.kind_tag)
        || display
            .mime_type
            .as_ref()
            .is_some_and(|value| value.len() > 1024)
    {
        return Err(invalid());
    }
    if let Some(value) = display.kind.as_ref()
        && bounded_clone(value, 2048)?.is_none()
    {
        return Err(invalid());
    }
    if let Some(value) = display.failure.as_ref()
        && bounded_clone(value, 2048)?.is_none()
    {
        return Err(invalid());
    }
    if let Some(value) = display.metadata.as_ref()
        && bounded_clone(value, 4096)?.is_none()
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_record_shape<T: Serialize>(
    bytes: &[u8],
    value: &T,
    label: &str,
) -> echo_agent::error::Result<()> {
    let mut original: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| ReactError::Other(format!("decode {label} shape: {error}")))?;
    canonicalize_json(&mut original);
    if original != canonical_json(value)? {
        return Err(ReactError::Other(format!(
            "{label} has noncanonical/unknown record fields"
        )));
    }
    Ok(())
}

fn read_header(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    detail_ref: &str,
) -> echo_agent::error::Result<Option<StoredExecution>> {
    let indexed = connection
        .query_row(
            "SELECT payload_content_id,invocation_key,conversation_id,run_id,status FROM echo_product_tool_execution WHERE detail_ref = ?1",
            params![detail_ref],
            |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?,row.get::<_,Option<String>>(3)?,row.get::<_,String>(4)?)),
        )
        .optional()
        .map_err(sqlite_failure)?;
    let Some((content_id, identity, conversation, run, status)) = indexed else {
        return Ok(None);
    };
    let payload = read_json_content(connection, &content_id)?;
    let header: StoredExecution = serde_json::from_slice(&payload).map_err(|error| {
        ReactError::Other(format!(
            "decode tool execution head '{detail_ref}' failed: {error}"
        ))
    })?;
    validate_record_shape(&payload, &header, "tool head")?;
    validate_header_projection(&header)?;
    let database_id: String = connection
        .query_row(
            "SELECT database_id FROM echo_agent_database_metadata WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .map_err(sqlite_failure)?;
    if header.summary.database_id != database_id
        || header.summary.id != detail_ref
        || header.summary.detail_ref != detail_ref
        || execution_identity(
            &header.summary.workspace_id,
            &header.summary.owner,
            &header.summary.call_id,
        ) != identity
        || header.summary.conversation_id != conversation
        || header.summary.run_id != run
        || header.summary.status.as_token() != status
    {
        return Err(ReactError::Other(
            "tool head disagrees with indexed execution identity/status".into(),
        ));
    }
    Ok(Some(header))
}

/// 只读包校验复用产品原文读者和内核校验。逐项读取，禁止借还原启动生产者。
pub(crate) fn validate_snapshot(
    db: &echo_agent::sqlite::rusqlite::Connection,
) -> echo_agent::error::Result<()> {
    let orphan = db.prepare(
        "SELECT 1 FROM echo_exec_tool_call c LEFT JOIN echo_product_tool_execution p ON p.detail_ref=c.execution_id
         WHERE p.detail_ref IS NULL LIMIT 1"
    ).and_then(|mut statement|statement.exists([])).map_err(sqlite_failure)?;
    if orphan {
        return Err(ReactError::Other(
            "execution snapshot missing tool projection".into(),
        ));
    }
    let mut statement = db
        .prepare("SELECT detail_ref FROM echo_product_tool_execution")
        .map_err(sqlite_failure)?;
    let mut rows = statement.query([]).map_err(sqlite_failure)?;
    while let Some(row) = rows.next().map_err(sqlite_failure)? {
        let id: String = row.get(0).map_err(sqlite_failure)?;
        let head = read_header(db, &id)?
            .ok_or_else(|| ReactError::Other("missing tool snapshot".into()))?;
        let (invocation, result) = load_canonical_detail(db, &head)?;
        let parent = match &head.summary.owner {
            ToolExecutionOwner::Chat { .. } => None,
            ToolExecutionOwner::Subagent { subagent_run_id } => {
                Some(echo_agent::execution::agent_execution_id(
                    &head.summary.workspace_id,
                    subagent_run_id,
                ))
            }
        };
        calls::validate_snapshot_call(
            db,
            calls::ToolCallProjection {
                execution_id: &id,
                scope_id: &head.summary.workspace_id,
                parent_execution_id: parent.as_deref(),
                invocation_id: &head.summary.call_id,
                tool_name: &invocation.name,
                status: head.summary.status,
                result: result.as_ref(),
                stream_bytes: head.streamed.then_some(head.output_bytes),
            },
        )?;
        if !head.streamed
            && head.output_bytes
                != head
                    .result
                    .as_ref()
                    .map_or(0, |r| r.descriptor.output_length())
        {
            return Err(ReactError::Other(
                "tool output length differs from snapshot".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn visit_snapshot_artifacts(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    mut visit: impl FnMut(&echo_agent::tools::artifact::ToolOutputArtifactRef) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut statement = connection
        .prepare("SELECT detail_ref FROM echo_product_tool_execution WHERE status <> 'running'")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let detail_ref: String = row.get(0)?;
        let header = read_header(connection, &detail_ref)?
            .ok_or_else(|| anyhow::anyhow!("snapshot tool execution disappeared: {detail_ref}"))?;
        if let Some(artifact) = header
            .result
            .as_ref()
            .and_then(|result| result.descriptor.artifact.as_ref())
        {
            visit(artifact)?;
        }
    }
    Ok(())
}

/// 备份/独立恢复的纯Connection读取；不构造Repository、不初始化schema，
/// 不恢复Running。复用正常reader的header、内容SHA和完整字段codec。
#[cfg(test)]
pub(crate) fn restore_tool_summary_for(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    database_id: &str,
    workspace_id: &str,
    owner: &ToolExecutionOwner,
    call_id: &str,
) -> ToolExecutionResult<Option<ToolExecutionSummary>> {
    let header = read_header_by_identity(
        connection,
        &execution_identity(workspace_id, owner, call_id),
    )
    .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
    header
        .map(|header| {
            validate_restore_tool_head(&header, database_id, workspace_id)?;
            Ok(header.summary)
        })
        .transpose()
}

#[cfg(test)]
fn validate_restore_tool_head(
    header: &StoredExecution,
    database_id: &str,
    workspace_id: &str,
) -> ToolExecutionResult<()> {
    if header.summary.database_id != database_id || header.summary.workspace_id != workspace_id {
        return Err(ToolExecutionError::ProjectionConflict(
            "restore tool belongs to another original database or scope".into(),
        ));
    }
    Ok(())
}

/// 完整检查当前head、原始invocation/result和所有已提交chunk。
/// 独立恢复只检查原存量；不把完整读取接进普通GUI分页。
#[cfg(test)]
pub(crate) fn restore_tool_detail_manifest(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    database_id: &str,
    workspace_id: &str,
    detail_ref: &str,
) -> ToolExecutionResult<ToolExecutionDetailManifest> {
    let header = read_header(connection, detail_ref)
        .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?
        .ok_or_else(|| ToolExecutionError::NotFound(detail_ref.into()))?;
    validate_restore_tool_head(&header, database_id, workspace_id)?;
    let (invocation, result) = load_canonical_detail(connection, &header)
        .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
    let stored = header.result.as_ref().map(|stored| &stored.descriptor);
    let kinds = [
        ("invocation", header.invocation_bytes),
        ("envelope", stored.map_or(0, |value| value.envelope_bytes)),
        ("output", stored.map_or(0, |value| value.output_bytes)),
        (
            "error",
            stored.and_then(|value| value.error_bytes).unwrap_or(0),
        ),
        (
            "data",
            stored
                .filter(|value| !value.data_from_output)
                .and_then(|value| value.data_bytes)
                .unwrap_or(0),
        ),
        (
            STREAM_KIND,
            if header.streamed {
                header.output_bytes
            } else {
                0
            },
        ),
    ];
    for (kind, bytes) in kinds {
        let mut cursor = None;
        loop {
            let page = calls::read_page(
                connection,
                detail_ref,
                kind,
                cursor.as_deref(),
                DEFAULT_DETAIL_PAGE_BYTES,
                true,
                Some(bytes),
            )?;
            if page.complete {
                break;
            }
            let next = page.next_cursor.ok_or_else(|| {
                ToolExecutionError::Sqlite("restore tool chunk page has no continuation".into())
            })?;
            if cursor.as_ref() == Some(&next) {
                return Err(ToolExecutionError::Sqlite(
                    "restore tool chunk cursor did not advance".into(),
                ));
            }
            cursor = Some(next);
        }
    }
    Ok(ToolExecutionDetailManifest {
        id: header.summary.id,
        invocation,
        status: header.summary.status,
        result,
        output_bytes: header.output_bytes,
    })
}

fn read_header_by_identity(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    identity: &str,
) -> echo_agent::error::Result<Option<StoredExecution>> {
    let id: Option<String> = connection
        .query_row(
            "SELECT detail_ref FROM echo_product_tool_execution WHERE invocation_key=?1",
            [identity],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_failure)?;
    id.map(|id| read_header(connection, &id))
        .transpose()
        .map(Option::flatten)
}

fn bounded_clone<T: Serialize + Clone>(
    value: &T,
    limit: usize,
) -> echo_agent::error::Result<Option<T>> {
    let bytes = serde_json::to_vec(value).map_err(|error| ReactError::Other(error.to_string()))?;
    Ok((bytes.len() <= limit).then(|| value.clone()))
}

fn load_canonical_detail(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    header: &StoredExecution,
) -> echo_agent::error::Result<(ToolInvocation, Option<ToolResult>)> {
    let invocation = load_invocation(connection, header)?;
    let result = header
        .result
        .as_ref()
        .map(|stored| load_result(connection, &header.summary.detail_ref, stored))
        .transpose()?;
    if result
        .as_ref()
        .is_some_and(|value| ToolExecutionStatus::from(value) != header.summary.status)
    {
        return Err(ReactError::Other(
            "tool terminal status differs from its canonical result".into(),
        ));
    }
    Ok((invocation, result))
}

fn load_invocation(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    header: &StoredExecution,
) -> echo_agent::error::Result<ToolInvocation> {
    let json = calls::load_field(
        connection,
        &header.summary.detail_ref,
        "invocation",
        header.invocation_bytes,
    )?;
    decode_invocation(&json, header)
}

fn decode_invocation(
    json: &str,
    header: &StoredExecution,
) -> echo_agent::error::Result<ToolInvocation> {
    let invocation = calls::decode_invocation(json, header.invocation_bytes)?;
    if invocation.name != header.summary.name
        || preview_args(&invocation.args) != header.summary.args_preview
        || tool_display_detail(&invocation.name, &invocation.args) != header.summary.display_detail
    {
        return Err(ReactError::Other(
            "canonical invocation disagrees with persisted tool summary".into(),
        ));
    }
    if header.invocation != bounded_clone(&invocation, 4096)? {
        return Err(ReactError::Other(
            "tool head inline invocation differs from canonical original".into(),
        ));
    }
    Ok(invocation)
}

fn kind_tag(kind: &echo_agent::tools::ToolResultKind) -> &'static str {
    use echo_agent::tools::ToolResultKind;
    match kind {
        ToolResultKind::Text => "text",
        ToolResultKind::Json => "json",
        ToolResultKind::Image { .. } => "image",
        ToolResultKind::Table { .. } => "table",
        ToolResultKind::Diff { .. } => "diff",
        ToolResultKind::FileReference { .. } => "file_reference",
        ToolResultKind::CommandOutput { .. } => "command_output",
        ToolResultKind::SkillActivation { .. } => "skill_activation",
        ToolResultKind::StructuredError { .. } => "structured_error",
    }
}

fn project_terminal(
    tx: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    mut header: StoredExecution,
    result: &ToolResult,
) -> echo_agent::error::Result<ToolExecutionResult<ToolExecutionMutation>> {
    if let Some(persisted) = header.result.as_ref() {
        if persisted.descriptor.digest == result_digest(result)? {
            return Ok(Ok(ToolExecutionMutation {
                summary: header.summary,
                changed: false,
            }));
        }
        return Ok(Err(ToolExecutionError::ProjectionConflict(format!(
            "{}:{} terminal result",
            header.summary.owner.key(),
            header.summary.call_id
        ))));
    }
    let detail_ref = &header.summary.detail_ref;
    let (streamed_bytes, streamed) = calls::stream_extent(tx, detail_ref)?;
    if header.streamed != streamed || header.output_bytes != streamed_bytes {
        return Err(ReactError::Other(
            "tool stream rows disagree with current head byte count".into(),
        ));
    }
    let (descriptor, data) = calls::finish_in(tx, detail_ref, result)?;
    let display = display_result(result, data.as_deref(), descriptor.envelope_bytes)?;
    let finished_at = now_millis();
    header.summary.status = ToolExecutionStatus::from(result);
    header.summary.finished_at = Some(finished_at);
    header.summary.duration_ms = Some(finished_at.saturating_sub(header.summary.started_at));
    if !streamed {
        header.output_bytes = descriptor.output_length();
    }
    header.result = Some(StoredResult {
        descriptor,
        display,
    });
    update_head(tx, detail_ref, &header)?;
    Ok(Ok(ToolExecutionMutation {
        summary: header.summary,
        changed: true,
    }))
}

fn display_result(
    result: &ToolResult,
    data_text: Option<&str>,
    envelope_bytes: u64,
) -> echo_agent::error::Result<ToolExecutionDisplayResult> {
    let failure = result
        .failure
        .as_ref()
        .map(|failure| bounded_clone(failure, 2048))
        .transpose()?
        .flatten();
    let metadata = bounded_clone(&result.metadata, 4096)?;
    let kind = bounded_clone(&result.kind, 2048)?;
    let mime_type = result
        .mime_type
        .as_ref()
        .filter(|mime| mime.len() <= 1024)
        .cloned();
    let display = ToolExecutionDisplayResult {
        kind_tag: kind_tag(&result.kind).into(),
        kind_deferred: kind.is_none(),
        kind,
        success: result.success,
        truncated: result.truncated,
        mime_type_deferred: result.mime_type.is_some() && mime_type.is_none(),
        mime_type,
        artifact: result.artifact.clone(),
        failure_deferred: result.failure.is_some() && failure.is_none(),
        failure,
        metadata_deferred: metadata.is_none(),
        metadata,
        data_present: result.data.is_some(),
        data_json: data_text
            .filter(|json| json.len() <= 4096)
            .map(str::to_owned),
        data_deferred: data_text.is_some_and(|json| json.len() > 4096),
        data_ref: data_text.map(|json| ToolExecutionContentRef {
            part: ToolExecutionMetadataPart::ResultData,
            byte_length: u64::try_from(json.len()).unwrap_or(u64::MAX),
        }),
        output_present: !result.output.is_empty(),
        error_present: result.error.is_some(),
        canonical_result_deferred: true,
        envelope_ref: ToolExecutionContentRef {
            part: ToolExecutionMetadataPart::ResultEnvelope,
            byte_length: envelope_bytes,
        },
    };
    Ok(display)
}

fn load_result(
    db: &echo_agent::sqlite::rusqlite::Connection,
    detail_ref: &str,
    stored: &StoredResult,
) -> echo_agent::error::Result<ToolResult> {
    let result = calls::load_result(db, detail_ref, &stored.descriptor)?;
    let data_text = result
        .data
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| ReactError::Other(error.to_string()))?;
    let expected = display_result(
        &result,
        data_text.as_deref(),
        stored.descriptor.envelope_bytes,
    )?;
    if canonical_json(&stored.display)? != canonical_json(&expected)? {
        return Err(ReactError::Other(
            "tool result display differs from canonical original".into(),
        ));
    }
    Ok(result)
}

fn artifact_page(
    config: &echo_agent::tools::artifact::ToolOutputArtifactConfig,
    artifact: &echo_agent::tools::artifact::ToolOutputArtifactRef,
    cursor: Option<&str>,
    limit: usize,
) -> ToolExecutionResult<ToolExecutionDetailPage> {
    if artifact.retention != config.retention {
        return Err(ToolExecutionError::ArtifactRetentionMismatch {
            expected: config.retention.clone(),
            actual: artifact.retention.clone(),
        });
    }
    ArtifactPageRequest {
        config,
        artifact,
        cursor,
        limit,
    }
    .read(|config, artifact, cursor, limit| {
        let page = echo_agent::tools::files::artifact::read_artifact_page(
            config,
            artifact,
            cursor,
            echo_agent::tools::files::artifact::ArtifactPageLimit::Bytes(limit),
        )?;
        Ok((page.content, page.next_cursor, page.complete))
    })
}

fn collect_summaries(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    conversation: Option<&str>,
    prefix: Option<&str>,
    running: bool,
) -> echo_agent::error::Result<Vec<ToolExecutionSummary>> {
    let prefix = prefix.ok_or_else(|| {
        ReactError::Other("tool summary query requires a workspace prefix".into())
    })?;
    let upper = format!("{};", prefix.strip_suffix(':').unwrap_or(prefix));
    let filter = if conversation.is_some() {
        "conversation_id=?1"
    } else {
        "?1 IS NULL"
    };
    let status = if running { " AND status='running'" } else { "" };
    let sql = format!(
        "SELECT detail_ref FROM echo_product_tool_execution WHERE {filter} AND invocation_key>=?2 AND invocation_key<?3{status}"
    );
    let mut statement = connection.prepare(&sql).map_err(sqlite_failure)?;
    let ids = statement
        .query_map(params![conversation, prefix, upper], |row| {
            row.get::<_, String>(0)
        })
        .map_err(sqlite_failure)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sqlite_failure)?;
    let mut summaries = ids
        .into_iter()
        .map(|id| {
            read_header(connection, &id)?
                .map(|row| row.summary)
                .ok_or_else(|| ReactError::Other("tool summary disappeared".into()))
        })
        .collect::<echo_agent::error::Result<Vec<_>>>()?;
    summaries.sort_by_key(|summary| summary.started_at);
    Ok(summaries)
}

fn read_json_content(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    content_id: &str,
) -> echo_agent::error::Result<Vec<u8>> {
    let Some((codec, payload)) = get_content(connection, content_id)? else {
        return Err(ReactError::Other(format!(
            "tool execution content '{content_id}' is missing"
        )));
    };
    if codec != CODEC_JSON {
        return Err(ReactError::Other(format!(
            "tool execution content '{content_id}' has unexpected codec '{codec}'"
        )));
    }
    Ok(payload)
}

fn has_running_for_conversation(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    conversation_id: &str,
    workspace_prefix: &str,
) -> echo_agent::error::Result<bool> {
    let count: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM echo_product_tool_execution \
             WHERE conversation_id = ?1 AND status = 'running' \
               AND substr(invocation_key, 1, length(?2)) = ?2",
            params![conversation_id, workspace_prefix],
            |row| row.get(0),
        )
        .map_err(sqlite_failure)?;
    Ok(count != 0)
}

fn has_running_for_workspace(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    workspace_prefix: &str,
) -> echo_agent::error::Result<bool> {
    let count: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM echo_product_tool_execution \
             WHERE status = 'running' AND substr(invocation_key, 1, length(?1)) = ?1",
            params![workspace_prefix],
            |row| row.get(0),
        )
        .map_err(sqlite_failure)?;
    Ok(count != 0)
}

fn delete_projection_rows(
    tx: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    prefix: &str,
    conversation_id: Option<&str>,
) -> echo_agent::error::Result<()> {
    let upper = format!("{};", prefix.strip_suffix(':').unwrap_or(prefix));
    loop {
        let ids = {
            let mut query = tx
                .prepare_cached(
                    "SELECT detail_ref FROM echo_product_tool_execution
                 WHERE invocation_key>=?1 AND invocation_key<?2
                 AND (?3 IS NULL OR conversation_id=?3) LIMIT 128",
                )
                .map_err(sqlite_failure)?;
            query
                .query_map(params![prefix, upper, conversation_id], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(sqlite_failure)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sqlite_failure)?
        };
        for id in &ids {
            tx.execute(
                "DELETE FROM echo_product_tool_execution WHERE detail_ref=?1",
                [id],
            )
            .map_err(sqlite_failure)?;
            calls::delete_in(tx, id)?;
        }
        if ids.len() < 128 {
            return Ok(());
        }
    }
}

/// Extract the bounded, human-readable argument excerpt shown by activity rows.
///
/// Only known fields of known tools are read. The function never parses
/// `args_preview` (which may be truncated JSON), never inspects results, and
/// never infers intent from unrelated text: unknown tools or unknown shapes
/// return `None` so the UI falls back to the original name and argument preview.
pub fn tool_display_detail(name: &str, args: &serde_json::Value) -> Option<String> {
    let object = args.as_object()?;
    let field = match name {
        "shell" => "command",
        "read_file" | "read_artifact" | "write_file" | "edit_file" | "list_dir" => "path",
        "glob" | "grep" | "code_search" => "pattern",
        "web_fetch" => "url",
        "task_create" => {
            let title = object
                .get("tasks")
                .and_then(serde_json::Value::as_array)
                .and_then(|tasks| tasks.first())
                .and_then(|task| task.get("title"))
                .and_then(serde_json::Value::as_str)?;
            return bounded_detail(title);
        }
        "agent_tool" => "task",
        "human_in_loop" => "reasoning",
        // 内置 web_search 已从 Echo 装配移除；MCP/扩展搜索工具以真实暴露名
        // （MCP 为 `mcp__<server>__<tool>`）进入执行记录，不能按字面名沿用
        // 内置 `query` 参数映射，未知工具保持原始参数预览回退。
        _ => return None,
    };
    bounded_detail(object.get(field)?.as_str()?)
}

fn bounded_detail(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let mut chars = value.chars();
    let preview = chars
        .by_ref()
        .take(TOOL_DISPLAY_DETAIL_CHARS)
        .collect::<String>();
    Some(if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    })
}

fn canonical_json<T: Serialize>(value: &T) -> echo_agent::error::Result<serde_json::Value> {
    let mut value = serde_json::to_value(value).map_err(|error| {
        ReactError::Other(format!("serialize tool execution value failed: {error}"))
    })?;
    canonicalize_json(&mut value);
    Ok(value)
}

fn canonicalize_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Array(values) => {
            for value in values {
                canonicalize_json(value);
            }
        }
        serde_json::Value::Object(entries) => {
            for value in entries.values_mut() {
                canonicalize_json(value);
            }
            let mut ordered = std::mem::take(entries).into_iter().collect::<Vec<_>>();
            ordered.sort_by(|left, right| left.0.cmp(&right.0));
            entries.extend(ordered);
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

fn validate_workspace_id(workspace_id: &str) -> ToolExecutionResult<()> {
    if workspace_id.trim().is_empty() {
        return Err(ToolExecutionError::InvalidIdentity(
            "workspace_id must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn lock_recover<'a, T>(mutex: &'a Mutex<T>, label: &str) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        tracing::warn!(%label, "tool execution lock was poisoned; recovering state");
        poisoned.into_inner()
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod pre_effect_admission_tests;

#[cfg(test)]
mod canonical_projection_integrity_tests;
