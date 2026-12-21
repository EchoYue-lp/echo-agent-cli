//! Application-owned durable tool-execution projection.
//!
//! Each execution has one head row (`echo_agent_tool_execution`) holding the
//! bounded invocation/result references, and zero or more
//! ordered output-chunk rows (`echo_agent_tool_output_chunk`) holding the
//! non-terminal stdout/stderr/progress stream. The stream is *not* a second
//! terminal result: only [`ToolExecutionStatus::Running`] executions accept
//! chunks, and closing the head freezes them. A start is the original observed
//! logical call being processed; it is not proof that external effects began.
//! Final typed results are saved by the original invocation before async
//! consumers observe them; a pending row is not proof of external success.
//!
//! Both tables live in the same [`SqliteDatabase`] owner as the rest of the
//! session/task business tables, so the detail head, its chunks, and the
//! content they reference commit together. There is no detail manifest file and
//! no `<detail_ref>.stream.jsonl`: the database rows are the only authority, and
//! a re-open reads them back instead of scanning a directory.
//!
//! Write and read bounds:
//!
//! - streaming chunks are buffered and committed in bounded batches (see
//!   [`STREAM_BATCH_CHUNKS`]/[`STREAM_BATCH_BYTES`]), so a token-per-token tool
//!   stream does not turn into one transaction per chunk;
//! - reads page by the `(detail_ref, position)` keyset with a byte budget and a
//!   hard row cap, so a page never depends on the size of the whole output and
//!   never reports an unread remainder as complete;
//! - oversized terminal text and large tool artifacts stay content/artifact
//!   references: the head payload never becomes the only way to read a huge
//!   output, and `ToolResult.artifact` keeps its verified-reader path.

use echo_agent::agent::ToolInvocation;
use echo_agent::error::ReactError;
use echo_agent::sqlite::rusqlite::{OptionalExtension, params};
use echo_agent::sqlite::{
    CODEC_JSON, SqliteDatabase, decode_sequence, encode_sequence, get_content, put_json,
};
use echo_agent::tools::{ToolFailureCategory, ToolResult};
use echo_agent::utils::time::now_millis;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use thiserror::Error;

pub const TOOL_ARGS_PREVIEW_CHARS: usize = 160;
/// Upper bound of the human-readable argument excerpt carried by the activity
/// summary. It is derived once from the complete invocation, so the GUI can
/// render an exact preview without reading per-tool detail payloads.
pub const TOOL_DISPLAY_DETAIL_CHARS: usize = 160;
pub const DEFAULT_DETAIL_PAGE_BYTES: usize = 64 * 1024;

/// Maximum number of buffered chunks committed in one stream transaction.
///
/// A tool that emits one chunk per output read or per model token would
/// otherwise open a SQLite write transaction per chunk; the batch keeps the
/// durable stream trailing the live one by at most this many chunks (or the
/// byte bound below), while every read flushes first so a reader never misses
/// committed-pending output.
const STREAM_BATCH_CHUNKS: usize = 32;
/// Maximum buffered chunk payload bytes committed in one stream transaction.
const STREAM_BATCH_BYTES: usize = 64 * 1024;
/// Hard cap on chunk rows inspected for one page, independent of the byte budget.
const CHUNK_PAGE_ROWS: usize = 512;
/// Terminal text larger than one page is stored as position-addressed chunks so
/// a reader can page it without the head payload being the read path.
const INLINE_RESULT_CHUNK_BYTES: usize = 16 * 1024;
const CHUNK_CURSOR_PREFIX: &str = "chunks-v2";
const STREAM_KIND: &str = "stream";

/// Identity of the standalone database created by [`ToolExecutionRepository::open`].
///
/// Production wiring passes the workspace database to
/// [`ToolExecutionRepository::from_database`]; `open` exists for call sites that
/// only have a data directory (tests, offline tooling, degraded fallback) and
/// must not become a second production authority.
const STANDALONE_GENERATION: &str = "echo-tool-executions-1";
const STANDALONE_WORKSPACE: &str = "tool-executions";
const STANDALONE_FILE: &str = "executions.sqlite";

/// DDL for the durable tool-execution authority.
///
/// Transcribed verbatim from
/// `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/chapters/01-数据库表设计.md`
/// (§ 工具输出、Trace 与保留引用). Undescribed head fields (owner/call/name/time/
/// arguments preview) are not relational columns: they live losslessly in the
/// referenced content payload, which also carries the canonical invocation and
/// terminal result.
pub(crate) const TOOL_EXECUTION_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_tool_execution (
    detail_ref TEXT PRIMARY KEY,
    execution_id TEXT NOT NULL,
    conversation_id TEXT,
    run_id TEXT,
    status TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_tool_execution_identity ON echo_agent_tool_execution(execution_id);
CREATE INDEX IF NOT EXISTS idx_tool_execution_running ON echo_agent_tool_execution(status, detail_ref);
CREATE INDEX IF NOT EXISTS idx_tool_execution_conversation ON echo_agent_tool_execution(conversation_id, updated_at, detail_ref);

CREATE TABLE IF NOT EXISTS echo_agent_tool_output_chunk (
    detail_ref TEXT NOT NULL REFERENCES echo_agent_tool_execution(detail_ref) ON DELETE CASCADE,
    stream_kind TEXT NOT NULL DEFAULT 'stream' CHECK (stream_kind IN ('stream','output','error','data','invocation','envelope')),
    text_bytes INTEGER NOT NULL CHECK (text_bytes >= 0 AND text_bytes <= 16384),
    position BLOB NOT NULL CHECK (typeof(position) = 'blob' AND length(position) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (detail_ref, stream_kind, position)
);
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Interrupted,
    Unknown,
}

impl From<&ToolResult> for ToolExecutionStatus {
    fn from(result: &ToolResult) -> Self {
        result.failure.as_ref().map_or_else(
            || {
                if result.success {
                    Self::Succeeded
                } else {
                    Self::Failed
                }
            },
            |failure| match failure.category {
                ToolFailureCategory::Timeout => Self::TimedOut,
                ToolFailureCategory::Cancelled => Self::Cancelled,
                ToolFailureCategory::InvalidArguments
                | ToolFailureCategory::Unavailable
                | ToolFailureCategory::Transient
                | ToolFailureCategory::Permanent
                | ToolFailureCategory::PartialSideEffect => Self::Failed,
            },
        )
    }
}

impl ToolExecutionStatus {
    fn is_orphan_terminal(self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::TimedOut | Self::Interrupted | Self::Unknown
        )
    }

    /// Stable on-disk spelling used by `echo_agent_tool_execution.status`.
    fn as_token(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Interrupted => "interrupted",
            Self::Unknown => "unknown",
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionDetailChannel {
    Stdout,
    Stderr,
    Log,
    Result,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolExecutionDetailChunk {
    pub channel: ToolExecutionDetailChannel,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolExecutionDetailPage {
    pub chunks: Vec<ToolExecutionDetailChunk>,
    pub next_cursor: Option<String>,
    pub complete: bool,
}

/// An exact part reference within this scoped execution, never a naked SQL id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionContentRef {
    pub part: ToolExecutionMetadataPart,
    pub byte_length: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionMetadataPart {
    Invocation,
    ResultEnvelope,
    ResultData,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CanonicalResultEnvelope {
    kind: echo_agent::tools::ToolResultKind,
    success: bool,
    failure: Option<echo_agent::tools::ToolFailure>,
    truncated: bool,
    mime_type: Option<String>,
    artifact: Option<echo_agent::tools::artifact::ToolOutputArtifactRef>,
    metadata: HashMap<String, String>,
    effects: Vec<echo_agent::tools::ToolEffect>,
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

/// Complete current value stored in `echo_agent_tool_execution.payload_content_id`.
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

/// Small terminal descriptor. Body fields are immutable, fixed-size chunk rows;
/// envelope decoding and canonical body reconstruction are explicit detail work.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredResult {
    envelope_bytes: u64,
    display: ToolExecutionDisplayResult,
    digest: String,
    output_bytes: u64,
    error_bytes: Option<u64>,
    data_present: bool,
    data_bytes: Option<u64>,
    data_from_output: bool,
    artifact: Option<echo_agent::tools::artifact::ToolOutputArtifactRef>,
}

/// One stored output chunk (`echo_agent_tool_output_chunk.payload_content_id`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredChunk {
    channel: ToolExecutionDetailChannel,
    text: String,
}

/// Buffered chunks for one execution, committed as one transaction.
#[derive(Default)]
struct PendingBatch {
    chunks: Vec<StoredChunk>,
    bytes: usize,
}

impl PendingBatch {
    fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    fn push(&mut self, chunk: StoredChunk) {
        self.bytes = self.bytes.saturating_add(chunk.text.len());
        self.chunks.push(chunk);
    }

    fn is_full(&self) -> bool {
        self.chunks.len() >= STREAM_BATCH_CHUNKS || self.bytes >= STREAM_BATCH_BYTES
    }
}

#[derive(Default)]
struct RepositoryState {
    /// Queryable head cache: `execution identity -> summary`.
    ///
    /// Only locally active writes enter this cache; cold open never loads
    /// completed history. Public summary reads resolve the SQL identity, and
    /// every cached value remains a disposable projection of its current row.
    summaries: HashMap<String, ToolExecutionSummary>,
    /// Chunks produced by this process but not yet committed.
    pending: HashMap<String, PendingBatch>,
    /// Live output byte counter for the executions this process streamed.
    live_output_bytes: HashMap<String, u64>,
}

#[derive(Default)]
struct SharedRepositoryState {
    projection_lock: Mutex<()>,
    writer: Mutex<Weak<ToolRuntimeWriter>>,
    state: Mutex<RepositoryState>,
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
            self.recover_running_executions()?;
            // No live producer owns these in-memory buffers. As with a process
            // crash, only SQL-committed chunks survive this owner boundary.
            let mut state = self.lock_state();
            state.pending.clear();
            state.live_output_bytes.clear();
            state.summaries.clear();
            *initialized = true;
        }
        Ok(())
    }

    /// Open the standalone database without the restart recovery pass.
    ///
    /// Existing heads stay as persisted (in particular a `running` head is not
    /// settled) and the head cache starts empty. Kept for call sites that only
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
        let identity = execution_identity(start.workspace_id, &start.owner, start.call_id);
        let database_id = self.database()?.database_id().to_owned();
        let outcome = self.database_write(|transaction| {
            let outcome = start_in_transaction(transaction, &database_id, &start, require_running)?;
            if outcome.is_ok() {
                companion(transaction)?;
            }
            Ok(outcome)
        })??;
        if outcome.summary.status == ToolExecutionStatus::Running {
            self.lock_state()
                .summaries
                .insert(identity, outcome.summary.clone());
        }
        Ok(outcome)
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
        for part in split_inline_result(text) {
            let full = {
                let mut state = self.lock_state();
                let batch = state.pending.entry(detail_ref.clone()).or_default();
                batch.push(StoredChunk {
                    channel: channel.clone(),
                    text: part.clone(),
                });
                let full = batch.is_full();
                let counter = state
                    .live_output_bytes
                    .entry(detail_ref.clone())
                    .or_insert(0);
                *counter = counter.saturating_add(u64::try_from(part.len()).unwrap_or(u64::MAX));
                full
            };
            if full {
                self.flush_pending(&detail_ref)?;
            }
        }
        Ok(())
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
        let key = execution_identity(workspace_id, owner, call_id);
        let existing = self
            .checked_summary_for(workspace_id, owner, call_id)?
            .ok_or_else(|| ToolExecutionError::NotFound(call_id.to_string()))?;
        self.flush_pending(&existing.detail_ref)?;
        let detail_ref = existing.detail_ref.clone();
        let workspace_owned = workspace_id.to_string();
        let result_for_write = result;
        let outcome = self.database_write(|transaction| {
            let Some(mut header) = read_header(transaction, &detail_ref)? else {
                return Ok(Err(ToolExecutionError::NotFound(detail_ref.clone())));
            };
            if header.summary.workspace_id != workspace_owned {
                return Ok(Err(ToolExecutionError::NotFound(detail_ref.clone())));
            }
            if let Some(persisted) = header.result.as_ref() {
                if persisted.digest == result_digest(result_for_write)? {
                    return Ok(Ok(None));
                }
                return Ok(Err(ToolExecutionError::ProjectionConflict(format!(
                    "{}:{} terminal result",
                    owner.key(),
                    call_id
                ))));
            }
            let finished_at = now_millis();
            header.summary.status = ToolExecutionStatus::from(result_for_write);
            header.summary.finished_at = Some(finished_at);
            header.summary.duration_ms =
                Some(finished_at.saturating_sub(header.summary.started_at));
            let streamed = chunk_text_bytes(transaction, &detail_ref)?;
            let has_chunks = streamed.1;
            if header.streamed && header.output_bytes != streamed.0 {
                return Err(ReactError::Other(
                    "tool stream rows disagree with current head byte count".into(),
                ));
            }
            header.streamed = has_chunks;
            header.output_bytes = if has_chunks {
                streamed.0
            } else {
                result_for_write.artifact.as_ref().map_or_else(
                    || u64::try_from(result_text(result_for_write).len()).unwrap_or(u64::MAX),
                    |artifact| artifact.artifact_bytes,
                )
            };
            header.result = Some(store_result(transaction, &detail_ref, result_for_write)?);
            update_head(transaction, &detail_ref, &header)?;
            Ok(Ok(Some(header.summary)))
        })??;
        match outcome {
            None => Ok(ToolExecutionMutation {
                summary: existing,
                changed: false,
            }),
            Some(summary) => {
                let mut state = self.lock_state();
                state.summaries.remove(&key);
                state.live_output_bytes.remove(&summary.detail_ref);
                Ok(ToolExecutionMutation {
                    summary,
                    changed: true,
                })
            }
        }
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
            let admitted = start_in_transaction(transaction, &database_id, &start, false)?;
            let admitted = match admitted {
                Ok(value) => value,
                Err(error) => return Ok(Err(error)),
            };
            let Some(mut header) = read_header_by_identity(transaction, &identity)? else {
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
            if let Some(persisted) = header.result.as_ref() {
                if persisted.digest == result_digest(&stored_result)? {
                    return Ok(Ok(ToolExecutionMutation {
                        summary: header.summary,
                        changed: false,
                    }));
                }
                return Ok(Err(ToolExecutionError::ProjectionConflict(format!(
                    "{}:{} terminal result",
                    start.owner.key(),
                    start.call_id
                ))));
            }
            let finished_at = now_millis();
            header.summary.status = ToolExecutionStatus::from(&stored_result);
            header.summary.finished_at = Some(finished_at);
            header.summary.duration_ms =
                Some(finished_at.saturating_sub(header.summary.started_at));
            let streamed = chunk_text_bytes(transaction, &header.summary.detail_ref)?;
            if header.streamed && header.output_bytes != streamed.0 {
                return Err(ReactError::Other(
                    "tool stream rows disagree with current head byte count".into(),
                ));
            }
            header.streamed = streamed.1;
            header.output_bytes = if streamed.1 {
                streamed.0
            } else {
                stored_result.artifact.as_ref().map_or_else(
                    || u64::try_from(result_text(&stored_result).len()).unwrap_or(u64::MAX),
                    |artifact| artifact.artifact_bytes,
                )
            };
            header.result = Some(store_result(
                transaction,
                &header.summary.detail_ref,
                &stored_result,
            )?);
            update_head(transaction, &header.summary.detail_ref, &header)?;
            let _ = admitted;
            Ok(Ok(ToolExecutionMutation {
                summary: header.summary,
                changed: true,
            }))
        })??;
        if result.changed {
            let mut state = self.lock_state();
            state.summaries.remove(&identity);
            state.live_output_bytes.remove(&result.summary.detail_ref);
            state.pending.remove(&result.summary.detail_ref);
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
        let key = execution_identity(workspace_id, owner, call_id);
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
            header.summary.status = status;
            header.summary.finished_at = Some(finished_at);
            header.summary.duration_ms =
                Some(finished_at.saturating_sub(header.summary.started_at));
            let (bytes, any) = chunk_text_bytes(transaction, &detail_ref)?;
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
                let mut state = self.lock_state();
                state.summaries.remove(&key);
                state.live_output_bytes.remove(&summary.detail_ref);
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
        let header = self.read_execution(workspace_id, detail_ref)?;
        let canonical_invocation_json = if header.invocation_bytes <= 4096 {
            let json = self.database_read(|connection| {
                load_text_field(connection, detail_ref, "invocation")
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
            output_bytes: self
                .live_output_bytes(detail_ref)
                .unwrap_or(header.output_bytes),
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
                let bytes = result.data_bytes.ok_or_else(|| {
                    ToolExecutionError::NotFound("structured result data is absent".into())
                })?;
                (
                    if result.data_from_output {
                        "output"
                    } else {
                        "data"
                    },
                    bytes,
                )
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
                    .envelope_bytes,
            ),
        };
        self.database_read(|connection| {
            Ok(read_chunk_page_kind(
                connection,
                detail_ref,
                kind,
                cursor,
                limit.clamp(4, DEFAULT_DETAIL_PAGE_BYTES),
                true,
                Some(bytes),
            ))
        })?
    }

    pub fn detail_manifest(
        &self,
        workspace_id: &str,
        detail_ref: &str,
    ) -> ToolExecutionResult<ToolExecutionDetailManifest> {
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        self.flush_pending(detail_ref)?;
        let header = self.read_execution(workspace_id, detail_ref)?;
        let (invocation, result) =
            self.database_read(|connection| load_canonical_detail(connection, &header))?;
        Ok(ToolExecutionDetailManifest {
            id: header.summary.id,
            invocation,
            status: header.summary.status,
            result,
            output_bytes: self
                .live_output_bytes(detail_ref)
                .unwrap_or(header.output_bytes),
        })
    }

    /// Bytes streamed by this process for one execution, if it streamed any.
    fn live_output_bytes(&self, detail_ref: &str) -> Option<u64> {
        self.lock_state().live_output_bytes.get(detail_ref).copied()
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
        let Some(artifact) = result.artifact.clone() else {
            return Ok(None);
        };
        let config = self.artifact_config_for(&artifact.path).ok_or_else(|| {
            ToolExecutionError::ArtifactRootUnavailable(artifact.path.display().to_string())
        })?;
        if artifact.retention != config.retention {
            return Err(ToolExecutionError::ArtifactRetentionMismatch {
                expected: config.retention,
                actual: artifact.retention,
            });
        }
        let _verified = echo_agent::tools::files::artifact::read_artifact_page(
            &config,
            &artifact,
            None,
            echo_agent::tools::files::artifact::ArtifactPageLimit::Bytes(4),
        )?;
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
        let limit = limit.clamp(4, DEFAULT_DETAIL_PAGE_BYTES);
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        self.flush_pending(detail_ref)?;
        let header = self.read_execution(workspace_id, detail_ref)?;
        let terminal = header.summary.status != ToolExecutionStatus::Running;
        // A detail that ever stored chunks is read only through the chunk
        // keyset; otherwise the cursor belongs to the artifact page protocol and
        // must reach `read_artifact_page` untouched instead of being parsed as a
        // chunk position.
        let has_chunks = header.streamed;
        if has_chunks {
            // The SQL layer only reports `ReactError`; the page-level outcome
            // (including `InvalidCursor`) is carried inside the value so the
            // original variant survives the read.
            return self.database_read(|connection| {
                Ok(read_chunk_page_kind(
                    connection,
                    detail_ref,
                    STREAM_KIND,
                    cursor,
                    limit,
                    terminal,
                    terminal.then_some(header.output_bytes),
                ))
            })?;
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
        if let Some(artifact) = result.artifact.as_ref() {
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
            let page = echo_agent::tools::files::artifact::read_artifact_page(
                &config,
                &read_reference,
                cursor,
                echo_agent::tools::files::artifact::ArtifactPageLimit::Bytes(limit),
            )?;
            return Ok(ToolExecutionDetailPage {
                chunks: (!page.content.is_empty())
                    .then_some(ToolExecutionDetailChunk {
                        channel: ToolExecutionDetailChannel::Log,
                        text: page.content,
                    })
                    .into_iter()
                    .collect(),
                next_cursor: page.next_cursor,
                complete: page.complete,
            });
        }
        let kind = if result.output_bytes > 0 {
            "output"
        } else {
            "error"
        };
        let expected = if kind == "output" {
            result.output_bytes
        } else {
            result.error_bytes.unwrap_or(0)
        };
        self.database_read(|connection| {
            Ok(read_chunk_page_kind(
                connection,
                detail_ref,
                kind,
                cursor,
                limit,
                terminal,
                Some(expected),
            ))
        })?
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
            if stored.digest != result_digest(result)? {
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
        let outcome = self.database_write(|transaction| {
            if has_running_for_conversation(transaction, &conversation, &prefix)? {
                return Ok(Err(ToolExecutionError::ActiveConversation(
                    conversation.clone(),
                )));
            }
            delete_conversation_rows(transaction, &conversation, &prefix)?;
            Ok(Ok(()))
        })?;
        if outcome.is_ok() {
            let mut state = self.lock_state();
            state.summaries.retain(|_, summary| {
                summary.workspace_id != workspace_id
                    || summary.conversation_id.as_deref() != Some(conversation_id)
            });
            let live = state
                .summaries
                .values()
                .map(|summary| summary.detail_ref.clone())
                .collect::<Vec<_>>();
            state
                .pending
                .retain(|detail_ref, _| live.iter().any(|live| live == detail_ref));
            state
                .live_output_bytes
                .retain(|detail_ref, _| live.iter().any(|live| live == detail_ref));
        }
        outcome
    }

    pub fn remove_workspace(&self, workspace_id: &str) -> ToolExecutionResult<()> {
        validate_workspace_id(workspace_id)?;
        self.recover_running_after_owner_admission()?;
        let _projection = lock_recover(&self.shared.projection_lock, "tool execution projection");
        let prefix = workspace_identity_prefix(workspace_id);
        let workspace_owned = workspace_id.to_string();
        let outcome = self.database_write(|transaction| {
            if has_running_for_workspace(transaction, &prefix)? {
                return Ok(Err(ToolExecutionError::ActiveConversation(
                    workspace_owned.clone(),
                )));
            }
            delete_workspace_rows(transaction, &prefix)?;
            Ok(Ok(()))
        })?;
        if outcome.is_ok() {
            let mut state = self.lock_state();
            state
                .summaries
                .retain(|_, summary| summary.workspace_id != workspace_id);
            let live = state
                .summaries
                .values()
                .map(|summary| summary.detail_ref.clone())
                .collect::<Vec<_>>();
            state
                .pending
                .retain(|detail_ref, _| live.iter().any(|live| live == detail_ref));
            state
                .live_output_bytes
                .retain(|detail_ref, _| live.iter().any(|live| live == detail_ref));
        }
        outcome
    }

    /// Commit any buffered chunks for `detail_ref` (caller holds the lock).
    fn flush_pending(&self, detail_ref: &str) -> ToolExecutionResult<()> {
        let batch = {
            let mut state = self.lock_state();
            state.pending.remove(detail_ref).unwrap_or_default()
        };
        if batch.is_empty() {
            return Ok(());
        }
        let detail_for_write = detail_ref.to_string();
        let producer = lock_recover(&self.shared.writer, "tool stream original producer").upgrade();
        let result = if let Some(_producer) = producer {
            self.database_write(|transaction| {
                if read_header(transaction, &detail_for_write)?.is_none() {
                    // The head is gone (conversation/workspace removal); drop the
                    // buffered chunks instead of resurrecting a retired detail.
                    return Ok(());
                }
                let mut position = next_chunk_position(transaction, &detail_for_write)?;
                for chunk in &batch.chunks {
                    insert_chunk(transaction, &detail_for_write, position, chunk)?;
                    position = position.saturating_add(1);
                }
                let Some(mut head) = read_header(transaction, &detail_for_write)? else {
                    return Err(ReactError::Other(
                        "tool head disappeared while flushing".into(),
                    ));
                };
                if head.summary.status != ToolExecutionStatus::Running {
                    return Err(ReactError::Other(
                        "tool stream arrived after terminal settlement".into(),
                    ));
                }
                head.streamed = true;
                head.output_bytes = head
                    .output_bytes
                    .saturating_add(u64::try_from(batch.bytes).unwrap_or(u64::MAX));
                update_head(transaction, &detail_for_write, &head)?;
                Ok(())
            })
        } else {
            Err(ToolExecutionError::ProjectionConflict(
                "uncommitted stream belongs to a retired producer".into(),
            ))
        };
        if result.is_err() {
            // Never lose output that the caller already produced: keep the
            // batch and retry on the next flush.
            let mut state = self.lock_state();
            let restored = state.pending.entry(detail_ref.to_string()).or_default();
            let mut chunks = std::mem::take(&mut restored.chunks);
            chunks.extend(batch.chunks);
            restored.chunks = chunks;
            restored.bytes = restored.bytes.saturating_add(batch.bytes);
        }
        result
    }

    /// Settle executions a previous process left running.
    fn recover_running_executions(&self) -> ToolExecutionResult<()> {
        self.database_write(|transaction| {
            let detail_refs = {
                let mut statement = transaction
                    .prepare(
                        "SELECT detail_ref FROM echo_agent_tool_execution WHERE status = 'running'",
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
                if header.summary.status != ToolExecutionStatus::Running {
                    continue;
                }
                let finished_at = now_millis();
                header.summary.status = ToolExecutionStatus::Interrupted;
                header.summary.finished_at = Some(finished_at);
                header.summary.duration_ms =
                    Some(finished_at.saturating_sub(header.summary.started_at));
                let (bytes, any) = chunk_text_bytes(transaction, &detail_ref)?;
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

    fn lock_state(&self) -> MutexGuard<'_, RepositoryState> {
        lock_recover(&self.shared.state, "tool execution repository")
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
        let detail_refs = {
            let state = lock_recover(&self.shared.state, "tool execution repository");
            state.pending.keys().cloned().collect::<Vec<_>>()
        };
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
/// `echo_agent_tool_execution.execution_id` has no companion scope column, so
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
    let invocation_json =
        serde_json::to_string(invocation).map_err(|error| ReactError::Other(error.to_string()))?;
    let header = StoredExecution {
        summary: summary.clone(),
        invocation: bounded_clone(invocation, 4096)?,
        invocation_bytes: u64::try_from(invocation_json.len()).unwrap_or(u64::MAX),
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
    // Chunk rows have an immediate FK to this exact complete head.
    // Both writes commit together; any chunk failure rolls back the
    // head and immutable content instead of publishing a partial start.
    store_text_field(transaction, &detail_ref, "invocation", &invocation_json)?;
    Ok(Ok(ToolExecutionMutation {
        summary,
        changed: true,
    }))
}

fn insert_head(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    detail_ref: &str,
    execution_id: &str,
    conversation_id: Option<&str>,
    run_id: Option<&str>,
    header: &StoredExecution,
) -> echo_agent::error::Result<()> {
    let content_id = put_json(transaction, CODEC_JSON, header)?;
    transaction
        .execute(
            "INSERT INTO echo_agent_tool_execution \
                 (detail_ref, execution_id, conversation_id, run_id, status, payload_content_id, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                detail_ref,
                execution_id,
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
            "UPDATE echo_agent_tool_execution \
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
            "SELECT payload_content_id,execution_id,conversation_id,run_id,status FROM echo_agent_tool_execution WHERE detail_ref = ?1",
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

pub(crate) fn visit_snapshot_artifacts(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    mut visit: impl FnMut(&echo_agent::tools::artifact::ToolOutputArtifactRef) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut statement = connection
        .prepare("SELECT detail_ref FROM echo_agent_tool_execution WHERE status <> 'running'")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let detail_ref: String = row.get(0)?;
        let header = read_header(connection, &detail_ref)?
            .ok_or_else(|| anyhow::anyhow!("snapshot tool execution disappeared: {detail_ref}"))?;
        if let Some(artifact) = header
            .result
            .as_ref()
            .and_then(|result| result.artifact.as_ref())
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
    let stored = header.result.as_ref();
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
            let page = read_chunk_page_kind(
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

fn read_typed_content<T: serde::de::DeserializeOwned>(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    id: &str,
) -> echo_agent::error::Result<T> {
    let bytes = read_json_content(connection, id)?;
    serde_json::from_slice(&bytes)
        .map_err(|error| ReactError::Other(format!("decode tool content failed: {error}")))
}

fn read_header_by_identity(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    identity: &str,
) -> echo_agent::error::Result<Option<StoredExecution>> {
    let id: Option<String> = connection
        .query_row(
            "SELECT detail_ref FROM echo_agent_tool_execution WHERE execution_id=?1",
            [identity],
            |row| row.get(0),
        )
        .optional()
        .map_err(sqlite_failure)?;
    id.map(|id| read_header(connection, &id))
        .transpose()
        .map(Option::flatten)
}

fn result_digest(result: &ToolResult) -> echo_agent::error::Result<String> {
    let bytes = serde_json::to_vec(&canonical_json(result)?)
        .map_err(|error| ReactError::Other(error.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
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
    let json = load_text_field(connection, &header.summary.detail_ref, "invocation")?;
    decode_invocation(&json, header)
}

fn decode_invocation(
    json: &str,
    header: &StoredExecution,
) -> echo_agent::error::Result<ToolInvocation> {
    if u64::try_from(json.len()).unwrap_or(u64::MAX) != header.invocation_bytes {
        return Err(ReactError::Other(
            "canonical invocation byte length mismatch".into(),
        ));
    }
    let invocation: ToolInvocation = serde_json::from_str(json)
        .map_err(|error| ReactError::Other(format!("decode canonical invocation: {error}")))?;
    if invocation.name != header.summary.name
        || preview_args(&invocation.args) != header.summary.args_preview
        || tool_display_detail(&invocation.name, &invocation.args) != header.summary.display_detail
    {
        return Err(ReactError::Other(
            "canonical invocation disagrees with persisted tool summary".into(),
        ));
    }
    validate_record_shape(json.as_bytes(), &invocation, "canonical tool invocation")?;
    if header.invocation != bounded_clone(&invocation, 4096)? {
        return Err(ReactError::Other(
            "tool head inline invocation differs from canonical original".into(),
        ));
    }
    Ok(invocation)
}

fn store_text_field(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    detail: &str,
    field: &str,
    text: &str,
) -> echo_agent::error::Result<()> {
    for (position, text) in split_inline_result(text).into_iter().enumerate() {
        insert_chunk_kind(
            transaction,
            detail,
            field,
            u64::try_from(position).unwrap_or(u64::MAX),
            &StoredChunk {
                channel: ToolExecutionDetailChannel::Result,
                text,
            },
        )?;
    }
    Ok(())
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

fn store_result(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    detail: &str,
    result: &ToolResult,
) -> echo_agent::error::Result<StoredResult> {
    let envelope = CanonicalResultEnvelope {
        kind: result.kind.clone(),
        success: result.success,
        failure: result.failure.clone(),
        truncated: result.truncated,
        mime_type: result.mime_type.clone(),
        artifact: result.artifact.clone(),
        metadata: result.metadata.clone(),
        effects: result.effects.clone(),
    };
    let digest = result_digest(result)?;
    store_text_field(transaction, detail, "output", &result.output)?;
    if let Some(error) = result.error.as_ref() {
        store_text_field(transaction, detail, "error", error)?;
    }
    let data_text = result
        .data
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| ReactError::Other(error.to_string()))?;
    let data_from_output = data_text.as_deref() == Some(result.output.as_str());
    if !data_from_output && let Some(data) = data_text.as_ref() {
        store_text_field(transaction, detail, "data", data)?;
    }
    let envelope_json =
        serde_json::to_string(&envelope).map_err(|error| ReactError::Other(error.to_string()))?;
    store_text_field(transaction, detail, "envelope", &envelope_json)?;
    let envelope_bytes = u64::try_from(envelope_json.len()).unwrap_or(u64::MAX);
    result_descriptor(result, data_text.as_deref(), envelope_bytes, digest)
}

fn result_descriptor(
    result: &ToolResult,
    data_text: Option<&str>,
    envelope_bytes: u64,
    digest: String,
) -> echo_agent::error::Result<StoredResult> {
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
    Ok(StoredResult {
        envelope_bytes,
        display,
        digest,
        output_bytes: u64::try_from(result.output.len()).unwrap_or(u64::MAX),
        error_bytes: result
            .error
            .as_ref()
            .map(|error| u64::try_from(error.len()).unwrap_or(u64::MAX)),
        data_present: result.data.is_some(),
        data_bytes: data_text.map(|json| u64::try_from(json.len()).unwrap_or(u64::MAX)),
        data_from_output: data_text == Some(result.output.as_str()),
        artifact: result.artifact.clone(),
    })
}

fn load_text_field(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    detail: &str,
    field: &str,
) -> echo_agent::error::Result<String> {
    let mut statement=connection.prepare("SELECT position,payload_content_id,text_bytes FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind=?2 ORDER BY position").map_err(sqlite_failure)?;
    let mut rows = statement
        .query(params![detail, field])
        .map_err(sqlite_failure)?;
    let mut text = String::new();
    let mut expected = 0_u64;
    while let Some(row) = rows.next().map_err(sqlite_failure)? {
        let position: Vec<u8> = row.get(0).map_err(sqlite_failure)?;
        let id: String = row.get(1).map_err(sqlite_failure)?;
        let bytes: i64 = row.get(2).map_err(sqlite_failure)?;
        let chunk: StoredChunk = read_typed_content(connection, &id)?;
        if decode_sequence(&position)? != expected
            || usize::try_from(bytes).ok() != Some(chunk.text.len())
            || chunk.text.len() > INLINE_RESULT_CHUNK_BYTES
        {
            return Err(ReactError::Other(
                "canonical tool field has an invalid chunk sequence/length".into(),
            ));
        }
        text.push_str(&chunk.text);
        expected = expected.saturating_add(1);
    }

    Ok(text)
}

fn load_result(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    detail: &str,
    stored: &StoredResult,
) -> echo_agent::error::Result<ToolResult> {
    let json = load_text_field(connection, detail, "envelope")?;
    if u64::try_from(json.len()).unwrap_or(u64::MAX) != stored.envelope_bytes {
        return Err(ReactError::Other(
            "canonical result envelope byte length mismatch".into(),
        ));
    }
    let envelope: CanonicalResultEnvelope = serde_json::from_str(&json)
        .map_err(|error| ReactError::Other(format!("decode result envelope: {error}")))?;
    validate_record_shape(json.as_bytes(), &envelope, "canonical tool result envelope")?;
    let mut result = ToolResult {
        kind: envelope.kind,
        success: envelope.success,
        output: String::new(),
        error: None,
        failure: envelope.failure,
        data: None,
        truncated: envelope.truncated,
        mime_type: envelope.mime_type,
        artifact: envelope.artifact,
        metadata: envelope.metadata,
        effects: envelope.effects,
        model_content: Vec::new(),
    };
    result.output = load_text_field(connection, detail, "output")?;
    result.error = if stored.error_bytes.is_some() {
        Some(load_text_field(connection, detail, "error")?)
    } else {
        None
    };
    if stored.data_present {
        let json = if stored.data_from_output {
            result.output.clone()
        } else {
            load_text_field(connection, detail, "data")?
        };
        result.data = Some(serde_json::from_str(&json).map_err(|error| {
            ReactError::Other(format!("decode canonical tool data failed: {error}"))
        })?);
    }
    if result_digest(&result)? != stored.digest {
        return Err(ReactError::Other(
            "canonical tool result digest mismatch".into(),
        ));
    }
    let data_text = result
        .data
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| ReactError::Other(error.to_string()))?;
    let expected = result_descriptor(
        &result,
        data_text.as_deref(),
        u64::try_from(json.len()).unwrap_or(u64::MAX),
        stored.digest.clone(),
    )?;
    if canonical_json(stored)? != canonical_json(&expected)? {
        return Err(ReactError::Other(
            "tool result display/descriptor differs from canonical original".into(),
        ));
    }
    Ok(result)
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
        "SELECT detail_ref FROM echo_agent_tool_execution WHERE {filter} AND execution_id>=?2 AND execution_id<?3{status}"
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

fn insert_chunk(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    detail: &str,
    position: u64,
    chunk: &StoredChunk,
) -> echo_agent::error::Result<()> {
    insert_chunk_kind(transaction, detail, STREAM_KIND, position, chunk)
}
fn insert_chunk_kind(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    detail: &str,
    kind: &str,
    position: u64,
    chunk: &StoredChunk,
) -> echo_agent::error::Result<()> {
    let id = put_json(transaction, CODEC_JSON, chunk)?;
    transaction.execute("INSERT INTO echo_agent_tool_output_chunk(detail_ref,stream_kind,position,text_bytes,payload_content_id) VALUES(?1,?2,?3,?4,?5)",params![detail,kind,encode_sequence(position).to_vec(),i64::try_from(chunk.text.len()).unwrap_or(i64::MAX),id]).map_err(sqlite_failure)?;
    Ok(())
}
fn next_chunk_position(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    detail: &str,
) -> echo_agent::error::Result<u64> {
    let position:Option<Vec<u8>>=transaction.query_row("SELECT position FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind='stream' ORDER BY position DESC LIMIT 1",[detail],|row|row.get(0)).optional().map_err(sqlite_failure)?;
    position
        .map(|bytes| decode_sequence(&bytes).map(|value| value.saturating_add(1)))
        .transpose()
        .map(|value| value.unwrap_or(0))
}
fn chunk_text_bytes(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    detail: &str,
) -> echo_agent::error::Result<(u64, bool)> {
    let (bytes,count):(i64,i64)=transaction.query_row("SELECT COALESCE(SUM(text_bytes),0),COUNT(*) FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind='stream'",[detail],|row|Ok((row.get(0)?,row.get(1)?))).map_err(sqlite_failure)?;
    Ok((
        u64::try_from(bytes).map_err(|error| ReactError::Other(error.to_string()))?,
        count > 0,
    ))
}

/// Decode at most one fixed 16KiB body row beyond the returned byte budget.
/// The cursor includes its exact body field and UTF-8 boundary within a row.
fn read_chunk_page_kind(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    detail: &str,
    kind: &str,
    cursor: Option<&str>,
    limit: usize,
    terminal: bool,
    expected_bytes: Option<u64>,
) -> ToolExecutionResult<ToolExecutionDetailPage> {
    let (start, offset, before) = parse_chunk_cursor(detail, kind, cursor)?;
    let mut statement=connection.prepare("SELECT position,payload_content_id,text_bytes FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind=?2 AND position>=?3 ORDER BY position LIMIT ?4").map_err(|error|ToolExecutionError::Sqlite(error.to_string()))?;
    let mut rows = statement
        .query(params![
            detail,
            kind,
            encode_sequence(start).to_vec(),
            i64::try_from(CHUNK_PAGE_ROWS).unwrap_or(i64::MAX)
        ])
        .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
    let mut chunks = Vec::new();
    let mut consumed = 0_usize;
    let mut next_position = start;
    let mut next_offset = offset;
    while let Some(row) = rows
        .next()
        .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?
    {
        let encoded: Vec<u8> = row
            .get(0)
            .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
        let position = decode_sequence(&encoded)
            .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
        if position != next_position {
            return Err(ToolExecutionError::Sqlite(
                "tool body chunk sequence has a gap".into(),
            ));
        }
        let id: String = row
            .get(1)
            .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
        let stored_bytes: i64 = row
            .get(2)
            .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
        let chunk: StoredChunk = read_typed_content(connection, &id)
            .map_err(|error| ToolExecutionError::Sqlite(error.to_string()))?;
        if usize::try_from(stored_bytes).ok() != Some(chunk.text.len())
            || chunk.text.len() > INLINE_RESULT_CHUNK_BYTES
        {
            return Err(ToolExecutionError::Sqlite(
                "tool chunk byte length disagrees with current row".into(),
            ));
        }
        let from = if position == start { offset } else { 0 };
        let remainder = chunk
            .text
            .get(from..)
            .ok_or_else(|| ToolExecutionError::InvalidCursor(cursor.unwrap_or_default().into()))?;
        let remaining = limit.saturating_sub(consumed);
        let text: String = remainder
            .chars()
            .scan(0_usize, |bytes, character| {
                let next = bytes.saturating_add(character.len_utf8());
                if next > remaining {
                    None
                } else {
                    *bytes = next;
                    Some(character)
                }
            })
            .collect();
        if text.is_empty() && !remainder.is_empty() {
            break;
        }
        let read = text.len();
        consumed = consumed.saturating_add(read);
        if !text.is_empty() {
            chunks.push(ToolExecutionDetailChunk {
                channel: chunk.channel,
                text,
            });
        }
        if from.saturating_add(read) < chunk.text.len() {
            next_position = position;
            next_offset = from.saturating_add(read);
            break;
        }
        next_position = position.saturating_add(1);
        next_offset = 0;
        if consumed >= limit {
            break;
        }
    }
    let has_more:i64=connection.query_row("SELECT EXISTS(SELECT 1 FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind=?2 AND position>=?3)",params![detail,kind,encode_sequence(next_position).to_vec()],|row|row.get(0)).map_err(|error|ToolExecutionError::Sqlite(error.to_string()))?;
    let total = before.saturating_add(u64::try_from(consumed).unwrap_or(u64::MAX));
    if expected_bytes
        .is_some_and(|expected| total > expected || (has_more == 0 && total != expected))
    {
        return Err(ToolExecutionError::Sqlite(
            "tool body bytes disagree with the canonical terminal descriptor".into(),
        ));
    }
    Ok(ToolExecutionDetailPage {
        chunks,
        next_cursor: (has_more != 0 || !terminal)
            .then(|| chunk_cursor(detail, kind, next_position, next_offset, total)),
        complete: terminal && has_more == 0,
    })
}
fn chunk_cursor(detail: &str, kind: &str, position: u64, offset: usize, consumed: u64) -> String {
    format!("{CHUNK_CURSOR_PREFIX}:{detail}:{kind}:{position}:{offset}:{consumed}")
}
fn parse_chunk_cursor(
    detail: &str,
    kind: &str,
    cursor: Option<&str>,
) -> ToolExecutionResult<(u64, usize, u64)> {
    let Some(cursor) = cursor else {
        return Ok((0, 0, 0));
    };
    let prefix = format!("{CHUNK_CURSOR_PREFIX}:{detail}:{kind}:");
    let parsed = cursor.strip_prefix(&prefix).and_then(|value| {
        let mut pieces = value.split(':');
        let position = pieces.next()?.parse().ok()?;
        let offset = pieces.next()?.parse().ok()?;
        let consumed = pieces.next()?.parse().ok()?;
        if pieces.next().is_some() {
            return None;
        }
        Some((position, offset, consumed))
    });
    parsed.ok_or_else(|| ToolExecutionError::InvalidCursor(cursor.into()))
}

fn has_running_for_conversation(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    conversation_id: &str,
    workspace_prefix: &str,
) -> echo_agent::error::Result<bool> {
    let count: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM echo_agent_tool_execution \
             WHERE conversation_id = ?1 AND status = 'running' \
               AND substr(execution_id, 1, length(?2)) = ?2",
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
            "SELECT COUNT(*) FROM echo_agent_tool_execution \
             WHERE status = 'running' AND substr(execution_id, 1, length(?1)) = ?1",
            params![workspace_prefix],
            |row| row.get(0),
        )
        .map_err(sqlite_failure)?;
    Ok(count != 0)
}

fn delete_conversation_rows(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    conversation_id: &str,
    workspace_prefix: &str,
) -> echo_agent::error::Result<()> {
    transaction
        .execute(
            "DELETE FROM echo_agent_tool_execution \
             WHERE conversation_id = ?1 AND substr(execution_id, 1, length(?2)) = ?2",
            params![conversation_id, workspace_prefix],
        )
        .map_err(sqlite_failure)?;
    Ok(())
}

fn delete_workspace_rows(
    transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    workspace_prefix: &str,
) -> echo_agent::error::Result<()> {
    transaction
        .execute(
            "DELETE FROM echo_agent_tool_execution \
             WHERE substr(execution_id, 1, length(?1)) = ?1",
            params![workspace_prefix],
        )
        .map_err(sqlite_failure)?;
    Ok(())
}

/// Split an oversized inline terminal text into UTF-8 safe, bounded slices.
fn split_inline_result(text: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        if current.len().saturating_add(character.len_utf8()) > INLINE_RESULT_CHUNK_BYTES {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(character);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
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

pub fn preview_args(args: &serde_json::Value) -> String {
    let serialized = serde_json::to_string(args).unwrap_or_default();
    if serialized.chars().count() <= TOOL_ARGS_PREVIEW_CHARS {
        serialized
    } else {
        format!(
            "{}...",
            serialized
                .chars()
                .take(TOOL_ARGS_PREVIEW_CHARS)
                .collect::<String>()
        )
    }
}

fn result_text(result: &ToolResult) -> &str {
    if result.output.is_empty() {
        result.error.as_deref().unwrap_or_default()
    } else {
        &result.output
    }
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
mod tests {
    use super::*;
    use echo_agent::agent::ToolInvocationRewrite;
    use echo_agent::sqlite::DatabaseKind;
    use echo_agent::tools::ToolFailure;
    use echo_agent::tools::ToolResultKind;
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
            count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?,
            1
        );
        assert!(
            count_rows(
                &database,
                "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='invocation'"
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
        database.transaction_blocking(None,|transaction| {
            transaction.execute_batch("CREATE TRIGGER reject_second_invocation_chunk BEFORE INSERT ON echo_agent_tool_output_chunk WHEN NEW.stream_kind='invocation' AND NEW.position=x'0000000000000001' BEGIN SELECT RAISE(ABORT,'injected second canonical invocation chunk'); END;").map_err(sqlite_failure)?;
            Ok(())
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
            count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?,
            0
        );
        assert_eq!(
            count_rows(
                &database,
                "SELECT COUNT(*) FROM echo_agent_tool_output_chunk"
            )?,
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
        let first = repository.project_start(
            "workspace-1",
            owner.clone(),
            None,
            None,
            "atomic-start",
            &call,
        )?;
        let second = ToolExecutionRepository::from_database(database.clone())?;
        let replay =
            second.project_start("workspace-1", owner, None, None, "atomic-start", &call)?;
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
            count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?,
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
            canonical_json(&canonical.result)?,
            canonical_json(&Some(result))?
        );
        Ok(())
    }

    #[test]
    fn failed_terminal_head_update_rolls_back_every_canonical_part_then_retries_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = ToolExecutionRepository::open(temp.path())?;
        let owner = chat_owner();
        let started = repository.project_start(
            "workspace-1",
            owner.clone(),
            None,
            None,
            "atomic-result",
            &invocation("shell", serde_json::json!({"command":"write"})),
        )?;
        repository.database_write(|transaction|{transaction.execute_batch("CREATE TRIGGER abort_tool_finish BEFORE UPDATE OF status ON echo_agent_tool_execution WHEN NEW.status='succeeded' BEGIN SELECT RAISE(ABORT,'injected terminal failure'); END;").map_err(sqlite_failure)?;Ok(())})?;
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
                repository.database()?,
                "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind IN ('output','error','data','envelope')"
            )?,
            0
        );
        repository.database_write(|transaction| {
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
        let count = count_rows(
            repository.database()?,
            "SELECT COUNT(*) FROM echo_agent_tool_output_chunk",
        )?;
        assert!(
            !repository
                .project_finish("workspace-1", &owner, "atomic-result", &result)?
                .changed
        );
        assert_eq!(
            count_rows(
                repository.database()?,
                "SELECT COUNT(*) FROM echo_agent_tool_output_chunk"
            )?,
            count
        );
        Ok(())
    }

    #[test]
    fn missing_terminal_body_rows_are_errors_instead_of_complete_empty_pages()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = ToolExecutionRepository::open(temp.path())?;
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
        repository.database_write(|transaction| {
            transaction
                .execute(
                    "DELETE FROM echo_agent_tool_output_chunk WHERE detail_ref=?1",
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
            count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?,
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
        database.transaction_blocking(None,|transaction|{
            let bad=put_json(transaction,CODEC_JSON,&serde_json::json!({"not":"a tool header"}))?;
            let mut insert=transaction.prepare("INSERT INTO echo_agent_tool_execution(detail_ref,execution_id,conversation_id,run_id,status,payload_content_id,updated_at) VALUES(?1,?2,'unrelated',NULL,'succeeded',?3,'old')").map_err(sqlite_failure)?;
            for index in 0..100_000 {insert.execute(params![format!("settled-{index}"),format!("unrelated:{index}"),bad]).map_err(sqlite_failure)?;}
            Ok(())
        })?;
        drop(repository);
        let reopened = ToolExecutionRepository::from_database(database.clone())?;
        let (head_size,canonical_bytes,stream_rows):(i64,i64,i64)=database.read_blocking(None,|connection|connection.query_row(
            "SELECT (SELECT length(c.payload) FROM echo_agent_tool_execution t JOIN echo_agent_content_blob c ON c.content_id=t.payload_content_id WHERE t.detail_ref=?1), (SELECT COALESCE(SUM(text_bytes),0) FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind='output'), (SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind='stream')",[&start.summary.detail_ref],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).map_err(sqlite_failure))?;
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
            canonical_json(&detail.result)?,
            canonical_json(&Some(result))?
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
                .is_some_and(|result| result.data_from_output)
        );
        assert_eq!(
            count_rows(
                repository.database()?,
                "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='data'"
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
        let detail =
            tool_display_detail("shell", &serde_json::json!({"command": "你🙂".repeat(200)}))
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
             ('echo_agent_tool_execution','echo_agent_tool_output_chunk')",
        )?;
        assert_eq!(count, 2);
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
                columns("echo_agent_tool_execution")?,
                vec![
                    "detail_ref",
                    "execution_id",
                    "conversation_id",
                    "run_id",
                    "status",
                    "payload_content_id",
                    "updated_at"
                ]
            );
            assert_eq!(
                columns("echo_agent_tool_output_chunk")?,
                vec![
                    "detail_ref",
                    "stream_kind",
                    "text_bytes",
                    "position",
                    "payload_content_id"
                ]
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn canonical_invocation_and_rich_result_survive_reopen()
    -> Result<(), Box<dyn std::error::Error>> {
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
            canonical_json(&detail.result)?,
            canonical_json(&Some(result))?
        );
        assert_eq!(detail.status, ToolExecutionStatus::Succeeded);
        // The directory root holds one database authority, not per-detail files.
        let entries = std::fs::read_dir(temp.path())?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert!(entries.iter().any(|name| name == STANDALONE_FILE));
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
        let repository = ToolExecutionRepository::open(temp.path())?;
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
                repository.database()?,
                "SELECT COUNT(*) FROM echo_agent_tool_execution"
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
    fn restart_marks_running_execution_interrupted_and_terminal_replay_corrects_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = chat_owner();
        let detail_ref = {
            let repository = ToolExecutionRepository::open(temp.path())?;
            repository
                .project_start(
                    "workspace-1",
                    owner.clone(),
                    Some("conversation-1"),
                    Some("run-1"),
                    "call-1",
                    &invocation("shell", serde_json::json!({"command": "true"})),
                )?
                .summary
                .detail_ref
        };
        let reopened = ToolExecutionRepository::open(temp.path())?;
        assert_eq!(
            reopened.detail_manifest("workspace-1", &detail_ref)?.status,
            ToolExecutionStatus::Interrupted
        );
        let result = ToolResult::success("done");
        let corrected = reopened.project_finish("workspace-1", &owner, "call-1", &result)?;
        assert_eq!(corrected.summary.status, ToolExecutionStatus::Succeeded);
        assert_eq!(corrected.summary.detail_ref, detail_ref);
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
            page = repository.read_output(
                "workspace-1",
                &mutation.summary.detail_ref,
                Some(&next),
                4,
            )?;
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
                    "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='stream'"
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
                    "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='stream'"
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
                "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='stream'"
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
    fn duplicate_replays_do_not_duplicate_chunks_or_terminal_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let repository = ToolExecutionRepository::open(temp.path())?;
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
        let committed_parts = count_rows(
            repository.database()?,
            "SELECT COUNT(*) FROM echo_agent_tool_output_chunk",
        )?;
        let replayed_finish =
            repository.project_finish("workspace-1", &owner, "call-dup", &result)?;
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
                repository.database()?,
                "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='stream'"
            )?,
            2
        );
        // Canonical invocation, terminal body and terminal envelope are
        // separate single rows. Replaying the terminal must add none of them.
        for field in ["invocation", "output", "envelope"] {
            let sql = format!(
                "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='{field}'"
            );
            assert_eq!(count_rows(repository.database()?, &sql)?, 1);
        }
        assert_eq!(
            count_rows(
                repository.database()?,
                "SELECT COUNT(*) FROM echo_agent_tool_output_chunk"
            )?,
            committed_parts
        );
        assert_eq!(
            count_rows(
                repository.database()?,
                "SELECT COUNT(*) FROM echo_agent_tool_execution"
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
    fn oversized_inline_result_is_chunked_and_never_truncated()
    -> Result<(), Box<dyn std::error::Error>> {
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
        assert_eq!(
            manifest.output_bytes,
            u64::try_from(text.len()).unwrap_or(u64::MAX)
        );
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
            artifact_bytes: u64::try_from(body.len()).unwrap_or(u64::MAX),
            payload_bytes: u64::try_from(body.len()).unwrap_or(u64::MAX),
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
                break;
            }
            cursor = page.next_cursor;
            assert!(cursor.is_some(), "unfinished page must return a cursor");
        }
        assert_eq!(collected, body);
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
        let result =
            ToolResult::success_json(serde_json::json!({"opaque":"signed🙂","max":u64::MAX}));
        let before = count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?;
        database.transaction_blocking(None, |connection| {
            connection.execute_batch(
                "CREATE TRIGGER refuse_terminal_result BEFORE UPDATE ON echo_agent_tool_execution WHEN NEW.status != 'running' BEGIN SELECT RAISE(ABORT, 'terminal result injected failure'); END;"
            ).map_err(sqlite_failure)
        })?;
        assert!(
            repository
                .save_terminal_result(&database, start(), &result, true)
                .is_err()
        );
        assert_eq!(
            count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?,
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
            count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?,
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
                connection.execute_batch("CREATE TRIGGER refuse_stream BEFORE INSERT ON echo_agent_tool_output_chunk WHEN NEW.stream_kind='stream' BEGIN SELECT RAISE(ABORT, 'stream write injected failure'); END;")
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
            let saved = repository.save_terminal_result(
                &database,
                start(),
                &actual,
                !chunk_write_failed,
            )?;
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
                    "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='stream'"
                )?,
                i64::try_from(STREAM_BATCH_CHUNKS)?
            );
            assert!(repository.lock_state().pending.is_empty());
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
        let repository = ToolExecutionRepository::open(temp.path())?;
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
                repository.database()?,
                "SELECT COUNT(*) FROM echo_agent_tool_execution"
            )?,
            0
        );
        Ok(())
    }

    #[test]
    fn identical_tool_identity_is_isolated_by_workspace() -> Result<(), Box<dyn std::error::Error>>
    {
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
                count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?,
                1
            );
            assert_eq!(
                count_rows(
                    &database,
                    "SELECT COUNT(*) FROM echo_agent_tool_output_chunk WHERE stream_kind='stream'"
                )?,
                2
            );
            mutation.summary.detail_ref
        };
        drop(database);

        // Re-open the same workspace database: the rows, not files, restore it.
        let reopened = ToolExecutionRepository::from_database(workspace_database(
            &temp.path().join("state.sqlite"),
        )?)?;
        let page =
            reopened.read_output("workspace-1", &detail_ref, None, DEFAULT_DETAIL_PAGE_BYTES)?;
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
            let page = repository.read_output(
                "workspace-1",
                &streamed.detail_ref,
                cursor.as_deref(),
                9,
            )?;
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
            cursor = page.next_cursor;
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
        let repository = ToolExecutionRepository::open(temp.path())?;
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
            ToolFailure::new(ToolFailureCategory::Permanent)
                .with_side_effect(ToolSideEffect::Possible),
        )
        .with_output("stdout tail\n");
        failed.metadata.insert("exit_code".into(), "7".into());
        let finished = repository.project_finish("workspace-1", &owner, failed_call, &failed)?;
        assert_eq!(finished.summary.status, ToolExecutionStatus::Failed);
        let detail = repository.detail_manifest("workspace-1", &started.summary.detail_ref)?;
        assert_eq!(detail.status, ToolExecutionStatus::Failed);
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
            cursor = page.next_cursor;
        }
        let envelope: serde_json::Value = serde_json::from_str(&envelope_text)?;
        assert_eq!(envelope["metadata"]["exit_code"], "7");
        assert_eq!(envelope["failure"]["side_effect"], "possible");
        assert_eq!(envelope["success"], false);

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
        let unknown =
            repository.detail_manifest("workspace-1", &unknown_started.summary.detail_ref)?;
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
        Ok(())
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
                    "DELETE FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind='output'",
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
        let listed =
            repository.checked_summaries_for_conversation("workspace-1", "conversation-1")?;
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
            count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?,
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
            count_rows(&database, "SELECT COUNT(*) FROM echo_agent_tool_execution")?,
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
        let observed =
            repository.observe_start(start(&owner, &call_invocation, "observed-running"))?;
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
        let finished =
            repository.project_finish("workspace-1", &owner, "observed-running", &result)?;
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
}

#[cfg(test)]
mod pre_effect_admission_tests {
    use super::*;
    fn counts(database: &SqliteDatabase) -> Result<(i64, i64, i64), Box<dyn std::error::Error>> {
        Ok(database.read_blocking(None, |connection| {
            let count = |table: &str| {
                connection
                    .query_row(table, [], |row| row.get::<_, i64>(0))
                    .map_err(sqlite_failure)
            };
            Ok((
                count("SELECT COUNT(*) FROM echo_agent_tool_execution")?,
                count("SELECT COUNT(*) FROM echo_agent_tool_output_chunk")?,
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
        let saved =
            repository.save_terminal_result(&database, start("cache-call"), &result, true)?;
        assert_eq!(saved.summary.status, ToolExecutionStatus::Succeeded);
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
                    "SELECT COUNT(*) FROM echo_agent_tool_execution",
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
            connection.execute("UPDATE echo_agent_tool_output_chunk SET text_bytes=text_bytes-1 WHERE detail_ref=?1 AND stream_kind='output' AND position=?2",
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
}

#[cfg(test)]
mod canonical_projection_integrity_tests {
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
            "SELECT payload_content_id FROM echo_agent_tool_execution WHERE detail_ref=?1",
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
            "UPDATE echo_agent_tool_execution SET payload_content_id=?1,status=?2 WHERE detail_ref=?3",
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
                "SELECT payload_content_id FROM echo_agent_tool_execution WHERE detail_ref=?1",
                [&second.summary.detail_ref],
                |row| row.get(0),
            )?;
            connection.execute(
                "UPDATE echo_agent_tool_execution SET payload_content_id=?1 WHERE detail_ref=?2",
                params![other, started.summary.detail_ref],
            )?;
            assert_eq!(
                connection.query_row(
                    "SELECT COUNT(*) FROM pragma_foreign_key_check",
                    [],
                    |row| row.get::<_, i64>(0)
                )?,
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
            connection.execute("DELETE FROM echo_agent_tool_output_chunk WHERE detail_ref=?1 AND stream_kind='output' AND position=?2",params![start.summary.detail_ref,encode_sequence(0).to_vec()]).map_err(sqlite_failure)?;Ok(())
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
}
