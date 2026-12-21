// SQLite business-table authority for ordinary chat.
//
// This module is the durable side of the chat lane: turns, queued input/HITL/
// command-watch controls, publication/presentation acceptance, usage and the
// bounded change log all live in the five `echo_agent_chat_*` tables that the
// design chapter declares as the current-format authority.
//
// Design rules enforced here (see
// `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/design.md`
// §业务表权威与状态恢复 and §历史分页与界面接纳):
//
// - current business state is a real row set; recovery reads the rows directly
//   and never replays an event history to rebuild them;
// - one business unit (row change + content reference + receipt) is committed
//   in a single `SqliteDatabase::transaction_blocking` call;
// - `chat_change` is an append-only, position-ordered read log for subscription
//   catch-up and history display. It is not the sole recovery source;
// - publication selection keeps `None` (present = 0), explicit empty
//   (`present = 1` with real empty content) and non-empty projections apart so
//   a reader can never guess "not read yet" as "everything approved";
// - sequences/revisions are 8-byte BLOBs because SQLite INTEGER cannot carry
//   the full `u64` range;
// - one event per row; the whole event collection is never stored in one blob.
//
// The DDL below is copied column by column from
// `chapters/01-数据库表设计.md` (`### 聊天回合、输入、接纳与使用量`).

/// Exact current-format DDL for the chat business tables.
///
/// Idempotent: every statement is `CREATE ... IF NOT EXISTS`, so registering the
/// domain on reopen performs no write beyond reading the schema.
pub(crate) const CHAT_EVENT_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS echo_agent_chat_turn (
    turn_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    conversation_epoch BLOB NOT NULL CHECK (typeof(conversation_epoch) = 'blob' AND length(conversation_epoch) = 8),
    root_turn_id TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_chat_turn_conversation ON echo_agent_chat_turn(workspace_id, conversation_id, created_at, turn_id);

CREATE TABLE IF NOT EXISTS echo_agent_chat_control (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    control_id TEXT NOT NULL,
    turn_id TEXT REFERENCES echo_agent_chat_turn(turn_id),
    control_kind TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    position BLOB CHECK (position IS NULL OR (typeof(position) = 'blob' AND length(position) = 8)),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    activity_body_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (workspace_id, conversation_id, control_id)
);
CREATE INDEX IF NOT EXISTS idx_chat_control_pending ON echo_agent_chat_control(workspace_id, conversation_id, control_kind, status, position, control_id);
CREATE INDEX IF NOT EXISTS idx_chat_control_active_scope ON echo_agent_chat_control(control_kind, status, workspace_id, conversation_id, control_id);

CREATE TABLE IF NOT EXISTS echo_agent_chat_publication (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    publication_key TEXT NOT NULL,
    turn_id TEXT REFERENCES echo_agent_chat_turn(turn_id),
    source_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    selection_present INTEGER NOT NULL CHECK (selection_present IN (0, 1)),
    selection_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    CHECK (selection_present = 1 OR selection_content_id IS NULL),
    PRIMARY KEY (workspace_id, conversation_id, publication_key)
);

CREATE TABLE IF NOT EXISTS echo_agent_chat_usage (
    turn_id TEXT NOT NULL REFERENCES echo_agent_chat_turn(turn_id),
    usage_id TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (turn_id, usage_id)
);

CREATE TABLE IF NOT EXISTS echo_agent_chat_change (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    change_id TEXT NOT NULL,
    position BLOB NOT NULL CHECK (typeof(position) = 'blob' AND length(position) = 8),
    change_kind TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, conversation_id, change_id),
    UNIQUE (workspace_id, conversation_id, position)
);
"#;

/// Create every chat business table in the already-open database.
///
/// Runs in one transaction so a half-created domain is never observable, and it
/// is idempotent on reopen because the DDL only uses `IF NOT EXISTS`.
pub(crate) fn ensure_chat_event_schema(
    database: &echo_agent::sqlite::SqliteDatabase,
) -> anyhow::Result<()> {
    database
        .transaction_blocking(None, |connection| {
            connection.execute_batch(CHAT_EVENT_DDL).map_err(|error| {
                echo_agent::error::ReactError::Other(format!(
                    "create chat business tables: {error}"
                ))
            })?;
            Ok(())
        })
        .map_err(anyhow::Error::new)?;
    Ok(())
}

/// Business address of one chat stream.
///
/// `conversation_id` is the product conversation address; `workspace_id` scopes
/// it inside the owning workspace database. `conversation_epoch` is stored for
/// turns so a retired epoch cannot be revived by a late writer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ChatEventScope {
    workspace_id: String,
    conversation_id: String,
    conversation_epoch: u64,
}

impl ChatEventScope {
    pub(crate) fn new(
        workspace_id: impl Into<String>,
        conversation_id: impl Into<String>,
        conversation_epoch: u64,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            conversation_id: conversation_id.into(),
            conversation_epoch,
        }
    }

    pub(crate) fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    pub(crate) fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    pub(crate) fn conversation_epoch(&self) -> u64 {
        self.conversation_epoch
    }
}

/// Current state of one chat turn as stored in `echo_agent_chat_turn`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatTurnSnapshot {
    pub turn_id: String,
    pub workspace_id: String,
    pub conversation_id: String,
    pub conversation_epoch: u64,
    pub root_turn_id: String,
    pub status: String,
    pub revision: u64,
    pub payload: serde_json::Value,
    pub created_at: String,
    pub updated_at: String,
}

/// One turn write.
///
/// `expected_revision = None` is the idempotent "start this turn" form: an
/// existing row is returned unchanged. `Some(revision)` is the only way to move
/// a turn forward, so a late writer that observed an older revision is rejected
/// instead of overwriting newer current state.
#[derive(Debug, Clone)]
pub(crate) struct ChatTurnWrite<'a> {
    pub turn_id: &'a str,
    pub root_turn_id: &'a str,
    pub status: &'a str,
    pub payload: serde_json::Value,
    pub expected_revision: Option<u64>,
}

/// Current state of one control entity (queued input, HITL, command watch, ...)
/// as stored in `echo_agent_chat_control`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatControlSnapshot {
    pub control_id: String,
    pub workspace_id: String,
    pub conversation_id: String,
    pub turn_id: Option<String>,
    pub control_kind: String,
    pub status: String,
    pub revision: u64,
    pub position: Option<u64>,
    pub payload: serde_json::Value,
}

/// One control write. `control_kind` distinguishes the original entity; the
/// payload keeps the complete original type so no domain rule is re-invented.
#[derive(Debug, Clone)]
pub(crate) struct ChatControlWrite<'a> {
    pub control_id: &'a str,
    pub turn_id: Option<&'a str>,
    pub control_kind: &'a str,
    pub status: &'a str,
    pub payload: serde_json::Value,
    /// `None` for unordered controls (HITL); `Some` for queue-ordered ones.
    pub position: Option<u64>,
    pub expected_revision: Option<u64>,
}

/// Acceptance selection of a publication.
///
/// The three states are distinct all the way through storage:
/// `Absent` → `selection_present = 0`, `Selected(vec![])` → `present = 1` with a
/// real empty array, `Selected(rows)` → `present = 1` with the rows. A reader
/// must never turn `Absent` into an empty set nor fall back to raw blocks.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ChatPublicationSelection {
    Absent,
    Selected(Vec<serde_json::Value>),
}

impl ChatPublicationSelection {
    fn present(&self) -> bool {
        matches!(self, Self::Selected(_))
    }

    fn rows(&self) -> &[serde_json::Value] {
        match self {
            Self::Absent => &[],
            Self::Selected(rows) => rows,
        }
    }
}

/// Current state of one publication/presentation acceptance row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatPublicationSnapshot {
    pub publication_key: String,
    pub workspace_id: String,
    pub conversation_id: String,
    pub turn_id: Option<String>,
    pub source: serde_json::Value,
    pub selection: ChatPublicationSelection,
    pub revision: u64,
    pub source_content_id: String,
    pub selection_content_id: Option<String>,
}

/// One publication write. The source keeps its original identity/values; the
/// selection is the acceptance projection and may be absent or explicitly empty.
#[derive(Debug, Clone)]
pub(crate) struct ChatPublicationWrite<'a> {
    pub publication_key: &'a str,
    pub turn_id: Option<&'a str>,
    pub source: serde_json::Value,
    pub selection: ChatPublicationSelection,
    pub expected_revision: Option<u64>,
}

/// One usage fact for a turn. Usage rows are written in the same transaction as
/// the change that caused them, so a reported usage never survives without its
/// originating change (and vice versa).
#[derive(Debug, Clone)]
pub(crate) struct ChatUsageWrite {
    pub usage_id: String,
    pub payload: serde_json::Value,
}

/// One usage fact committed together with a change.
///
/// `attempt_key` is the stable attempt identity of the provider call. The stored
/// row id is that key scoped to the committed change position, so repeated
/// transport of the same fact is retained (a duplicate identity with another
/// payload stays observable as a conflict instead of being overwritten).
#[derive(Debug, Clone)]
pub(crate) struct ChatUsageFact {
    pub attempt_key: String,
    pub payload: serde_json::Value,
}

/// Snapshot of one stored usage row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatUsageSnapshot {
    pub turn_id: String,
    pub usage_id: String,
    pub payload: serde_json::Value,
}

/// One change to append to the bounded, position-ordered read log.
///
/// Positions and the envelope identity are assigned by the store, inside the
/// same transaction that writes the row. Callers never invent a sequence, so a
/// late writer cannot collide with a committed position.
#[derive(Debug, Clone)]
pub(crate) struct ChatChangeWrite<'a> {
    pub workspace_id: &'a str,
    pub conversation_id: &'a str,
    pub root_turn_id: &'a str,
    pub turn_id: &'a str,
    pub message_id: &'a str,
    pub timestamp: DateTime<Utc>,
    pub change_kind: &'a str,
    pub payload: ChatDriverEvent,
}

/// Optional current-state writes committed together with one appended change.
///
/// Everything here is written inside the same `BEGIN IMMEDIATE` transaction as
/// the change row, so a reader can never observe the fact without its current
/// state (or the reverse). That atomicity is what replaces the old
/// "append record, then fold into the in-memory pin map" pair.
#[derive(Debug, Default)]
pub(crate) struct ChatChangeCommit<'a> {
    /// Frozen head observed before a caller folds its next current-state update.
    /// A concurrent append invalidates that fold instead of accepting its stale queue.
    pub expected_head: Option<u64>,
    /// Exact durable conversation generation observed by the original producer.
    pub expected_generation: Option<String>,
    /// Production turns retain the exact original change blob, without a second event body.
    pub turn_payload_from_change: bool,
    /// Insert-if-absent turn row. An existing row is returned unchanged.
    pub turn: Option<ChatTurnWrite<'a>>,
    /// Idempotent status advance of that turn row (terminal statuses win).
    pub turn_status: Option<&'a str>,
    pub usage: Vec<ChatUsageFact>,
    /// Current control rows (queued input, command watch, native checkpoint, ...)
    /// stored with the change that caused them.
    pub controls: Vec<ChatControlWrite<'a>>,
    /// Assign queue positions (in order) to every control without a position.
    pub enqueue_controls: bool,
}

/// One retained conversation address inside this database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatScopeAddress {
    pub workspace_id: String,
    pub conversation_id: String,
}

/// Stored form of one change row. Kept as its own value per row: the identity
/// columns live in real columns and the payload keeps the original event
/// serde shape, so an event is never re-encoded through another DTO.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedChatChange {
    schema_version: u16,
    content_hash: String,
    event: PersistedChatEvent,
}

/// Process-wide notification fan-out for committed changes.
///
/// Keyed by database identity so two handles on the same database share one
/// signal. Subscribers re-read the tables from their own position, so a lost
/// wake-up delays but never loses a change.
#[derive(Debug)]
struct ChatChangeSignal {
    latest: Mutex<u64>,
    committed: std::sync::Condvar,
}

impl ChatChangeSignal {
    fn new() -> Self {
        Self {
            latest: Mutex::new(0),
            committed: std::sync::Condvar::new(),
        }
    }

    fn publish(&self, position: u64) {
        let mut latest = self
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if position > *latest {
            *latest = position;
        }
        drop(latest);
        self.committed.notify_all();
    }

    #[cfg(test)]
    fn wait_after(&self, after: u64, timeout: std::time::Duration) -> u64 {
        let latest = self
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *latest > after {
            return *latest;
        }
        let (guard, _timeout) = self
            .committed
            .wait_timeout_while(latest, timeout, |latest| *latest <= after)
            .unwrap_or_else(|error| error.into_inner());
        *guard
    }
}

fn chat_change_signals() -> &'static Mutex<HashMap<String, Weak<ChatChangeSignal>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Weak<ChatChangeSignal>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn shared_chat_change_signal(database_id: &str) -> Arc<ChatChangeSignal> {
    let mut registry = chat_change_signals()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    registry.retain(|_, signal| signal.strong_count() > 0);
    if let Some(signal) = registry.get(database_id).and_then(Weak::upgrade) {
        return signal;
    }
    let signal = Arc::new(ChatChangeSignal::new());
    registry.insert(database_id.to_string(), Arc::downgrade(&signal));
    signal
}

/// SQLite business-table authority for one chat domain.
///
/// Cloning is cheap and shares the same underlying database owner and
/// notification signal, so callers pass it around freely.
#[derive(Clone)]
pub(crate) struct ChatEventStore {
    database: echo_agent::sqlite::SqliteDatabase,
    signal: Arc<ChatChangeSignal>,
}

impl std::fmt::Debug for ChatEventStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChatEventStore")
            .field("database_id", &self.database.database_id())
            .finish_non_exhaustive()
    }
}

/// One read snapshot of the chat-change boundary of one conversation.
///
/// `head` and `retained_floor` come from the same SQLite read snapshot as the
/// scope generation, so a caller never pairs a head from before a prune with a
/// floor from after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatChangeSnapshot {
    /// Current scope generation (`None` before the first write / after removal).
    pub identity: Option<JournalIdentity>,
    /// Authoritative head from the coverage publication (same source as append).
    pub head: u64,
    /// Lowest retained change position (`None` when no change row remains).
    pub retained_floor: Option<u64>,
}

/// Result of one bounded replay read taken from a single frozen snapshot.
#[derive(Debug)]
pub(crate) struct ChatReplayWindow {
    /// Present so callers/tests can compare the scope generation of the
    /// snapshot. The public `ChatEventReplay` JSON stays unchanged.
    #[allow(dead_code)]
    pub journal_identity: Option<JournalIdentity>,
    /// The frozen head used as the upper bound of `events`.
    pub latest_cursor: u64,
    pub retained_earliest_cursor: Option<u64>,
    pub returned_earliest_cursor: Option<u64>,
    pub truncated: bool,
    pub events: Vec<ChatEventEnvelope>,
}

impl ChatEventStore {
    pub(crate) fn new(database: echo_agent::sqlite::SqliteDatabase) -> Self {
        let signal = shared_chat_change_signal(database.database_id());
        Self { database, signal }
    }

    pub(crate) fn database(&self) -> &echo_agent::sqlite::SqliteDatabase {
        &self.database
    }

    /// Idempotent current-format schema entry point.
    ///
    /// The chat owner also serves Weixin control claims from the delivery tables
    /// (`echo_agent_delivery`), so it ensures that schema too: a chat database
    /// opened without the full business bootstrap must still be able to answer
    /// those claims instead of failing on a missing table.
    pub(crate) fn ensure_schema(&self) -> Result<(), ChatEventLogError> {
        ensure_chat_event_schema(&self.database).map_err(|error| {
            ChatEventLogError::Storage(format!("create chat business schema: {error}"))
        })?;
        echo_agent::delivery::ensure_delivery_schema(&self.database)
            .map_err(|error| ChatEventLogError::Storage(format!("create delivery schema: {error}")))
    }

    /// The two existing domain DDL constants are the only shape specification.
    /// Inspect their fixed table/index declarations without executing any DDL or
    /// touching payloads. Repeat even when the physical owner is already cached.
    #[cfg(any(feature = "channels", test, feature = "test-utils"))]
    fn verify_existing_schema(&self) -> Result<(), ChatEventLogError> {
        use echo_agent::sqlite::rusqlite::OptionalExtension as _;
        let normalized = |sql: &str| {
            let sql = sql
                .replacen("CREATE TABLE IF NOT EXISTS ", "CREATE TABLE ", 1)
                .replacen("CREATE INDEX IF NOT EXISTS ", "CREATE INDEX ", 1);
            let mut quoted = false;
            sql.chars()
                .filter(|character| {
                    if *character == '\'' {
                        quoted = !quoted;
                    }
                    quoted || !character.is_ascii_whitespace()
                })
                .collect::<String>()
        };
        read_business(&self.database, |connection| {
            for ddl in [CHAT_EVENT_DDL, echo_agent::delivery::DELIVERY_DDL] {
                for declaration in ddl.split(';').map(str::trim).filter(|sql| !sql.is_empty()) {
                    let (kind, tail) = if let Some(tail) =
                        declaration.strip_prefix("CREATE TABLE IF NOT EXISTS ")
                    {
                        ("table", tail)
                    } else if let Some(tail) =
                        declaration.strip_prefix("CREATE INDEX IF NOT EXISTS ")
                    {
                        ("index", tail)
                    } else {
                        return Err(ChatEventLogError::Storage(
                            "unsupported Chat/Delivery domain declaration".into(),
                        ));
                    };
                    let name = tail
                        .split(|character: char| {
                            character.is_ascii_whitespace() || character == '('
                        })
                        .next()
                        .filter(|name| !name.is_empty())
                        .ok_or_else(|| {
                            ChatEventLogError::Storage(
                                "Chat/Delivery declaration has no object name".into(),
                            )
                        })?;
                    let existing: Option<(String, String)> = connection
                        .query_row(
                            "SELECT type,sql FROM sqlite_schema WHERE name=?1",
                            [name],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()
                        .map_err(|error| {
                            storage_error("inspect existing Chat/Delivery schema", error)
                        })?;
                    if !existing.is_some_and(|(actual_kind, sql)| {
                        actual_kind == kind && normalized(&sql) == normalized(declaration)
                    }) {
                        return Err(ChatEventLogError::Storage(format!(
                            "existing Chat/Delivery authority has missing or incompatible {name}; existing state preserved"
                        )));
                    }
                }
            }
            // Preparing the actual field projections also checks SQLite's
            // currently loaded schema, rather than trusting only catalog text.
            for sql in [
                "SELECT workspace_id,conversation_id,control_id,turn_id,control_kind,status,revision,position,payload_content_id FROM echo_agent_chat_control INDEXED BY idx_chat_control_active_scope LIMIT 0",
                "SELECT turn_id,workspace_id,conversation_id,conversation_epoch,root_turn_id,status,revision,payload_content_id,created_at,updated_at FROM echo_agent_chat_turn LIMIT 0",
                "SELECT workspace_id,conversation_id,publication_key,turn_id,source_content_id,selection_present,selection_content_id,revision FROM echo_agent_chat_publication LIMIT 0",
                "SELECT turn_id,usage_id,payload_content_id FROM echo_agent_chat_usage LIMIT 0",
                "SELECT workspace_id,conversation_id,change_id,position,change_kind,payload_content_id,created_at FROM echo_agent_chat_change LIMIT 0",
                "SELECT scope_id,delivery_id,target_key,status,revision,current_attempt_id,next_attempt_at,envelope_content_id,updated_at FROM echo_agent_delivery INDEXED BY idx_delivery_target LIMIT 0",
                "SELECT scope_id,delivery_id,attempt_id,attempt,status,payload_content_id FROM echo_agent_delivery_attempt LIMIT 0",
            ] {
                connection.prepare(sql).map_err(|error| {
                    storage_error("verify existing Chat/Delivery current fields", error)
                })?;
            }
            Ok(())
        })
    }

    fn current_generation(
        &self,
        workspace: &str,
        conversation: &str,
    ) -> Result<Option<JournalIdentity>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            read_chat_generation(connection, &chat_event_scope(workspace, conversation))
        })
    }
    fn ensure_generation(
        &self,
        workspace: &str,
        conversation: &str,
    ) -> Result<JournalIdentity, ChatEventLogError> {
        write_business(&self.database, |connection| {
            ensure_chat_generation(connection, &chat_event_scope(workspace, conversation))
        })
    }

    /// Highest committed change position for the scope (`0` when empty).
    pub(crate) fn latest_change_position(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<u64, ChatEventLogError> {
        read_business(&self.database, |connection| {
            current_chat_position(connection, &chat_event_scope(workspace_id, conversation_id))
        })
    }

    /// Lowest retained change position (`None` when the scope has no changes).
    pub(crate) fn earliest_change_position(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<Option<u64>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            read_position(
                connection,
                "SELECT position FROM echo_agent_chat_change
                 WHERE workspace_id = ?1 AND conversation_id = ?2
                 ORDER BY position ASC LIMIT 1",
                workspace_id,
                conversation_id,
            )
        })
    }

    /// Bounded read of changes strictly after `after_position`, in order.
    ///
    /// `limit` bounds both rows and (implicitly) the work: the query is served
    /// by the unique `(workspace, conversation, position)` index, so a reader
    /// never materialises the whole history to slice it in memory.
    pub(crate) fn read_changes(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        after_position: u64,
        limit: usize,
    ) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            read_changes_in_range(
                connection,
                workspace_id,
                conversation_id,
                after_position,
                None,
                limit,
            )
        })
    }

    /// One read snapshot of the conversation's current change boundary.
    pub(crate) fn change_snapshot(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<ChatChangeSnapshot, ChatEventLogError> {
        read_business(&self.database, |connection| {
            let snapshot = connection
                .unchecked_transaction()
                .map_err(|error| storage_error("start chat change snapshot", error))?;
            read_change_snapshot_in(&snapshot, workspace_id, conversation_id)
        })
    }

    /// Bounded replay read from one snapshot with a frozen upper bound.
    ///
    /// The returned `latest_cursor` is the `head` used to bound `events`
    /// (`position <= head`); the retained floor and `truncated` flag come from
    /// the same snapshot. A concurrent append can only change a later read; it
    /// can never leak an event past the cursor reported here.
    #[cfg(test)]
    pub(crate) fn replay_window(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        after_cursor: u64,
        max_replay_events: usize,
    ) -> Result<ChatReplayWindow, ChatEventLogError> {
        self.replay_window_bound(
            workspace_id,
            conversation_id,
            after_cursor,
            max_replay_events,
            None,
            false,
        )
    }

    fn replay_window_bound(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        after_cursor: u64,
        max_replay_events: usize,
        expected_generation: Option<&str>,
        require_generation: bool,
    ) -> Result<ChatReplayWindow, ChatEventLogError> {
        if max_replay_events == 0 {
            return Err(ChatEventLogError::InvalidIdentity(
                "chat replay requires a positive event limit".to_string(),
            ));
        }
        read_business(&self.database, |connection| {
            let snapshot = connection
                .unchecked_transaction()
                .map_err(|error| storage_error("start chat replay snapshot", error))?;
            let boundary = read_change_snapshot_in(&snapshot, workspace_id, conversation_id)?;
            let latest_cursor = boundary.head;
            let generation_matches =
                boundary.identity.as_ref().map(|identity| identity.as_str()) == expected_generation;
            let after_cursor = if require_generation && !generation_matches {
                0
            } else {
                after_cursor
            };
            if latest_cursor == 0 {
                return Ok(ChatReplayWindow {
                    journal_identity: boundary.identity,
                    latest_cursor: 0,
                    retained_earliest_cursor: None,
                    returned_earliest_cursor: None,
                    truncated: false,
                    events: Vec::new(),
                });
            }
            // The coverage publication is the authoritative head. A change row
            // after it cannot belong to the frozen window; the old unbounded
            // replay decoded such rows and rejected a selected-address identity
            // mismatch. Refuse the inconsistent snapshot instead of silently
            // skipping the tail, so both the frozen head and the selected
            // stream/address validation stay enforced.
            let tail = read_position(
                &snapshot,
                "SELECT position FROM echo_agent_chat_change
                 WHERE workspace_id = ?1 AND conversation_id = ?2
                 ORDER BY position DESC LIMIT 1",
                workspace_id,
                conversation_id,
            )?;
            if let Some(tail) = tail
                && tail > latest_cursor
            {
                return Err(ChatEventLogError::Storage(format!(
                    "chat change position {tail} lies beyond authoritative head {latest_cursor}; selected-address identity cannot be validated"
                )));
            }
            let retained_earliest_cursor = boundary
                .retained_floor
                .unwrap_or_else(|| latest_cursor.saturating_add(1));
            let floor_cursor = retained_earliest_cursor.saturating_sub(1);
            let requested_after = after_cursor.max(floor_cursor);
            let replay_limit = u64::try_from(max_replay_events).unwrap_or(u64::MAX);
            let cap_after = latest_cursor.saturating_sub(replay_limit);
            let effective_after = requested_after.max(cap_after);
            let mut events = read_changes_in_range(
                &snapshot,
                workspace_id,
                conversation_id,
                effective_after,
                Some(latest_cursor),
                max_replay_events,
            )?;
            for event in &mut events {
                event.journal_generation = boundary
                    .identity
                    .as_ref()
                    .map(|identity| identity.as_str().to_owned());
            }
            let returned_earliest_cursor = events.first().map(|event| event.sequence);
            let truncated = after_cursor < floor_cursor || requested_after < cap_after;
            Ok(ChatReplayWindow {
                journal_identity: boundary.identity,
                latest_cursor,
                retained_earliest_cursor: Some(retained_earliest_cursor),
                returned_earliest_cursor,
                truncated,
                events,
            })
        })
    }

    /// Append one change and commit every requested current-state write with it.
    ///
    /// All of the following happen inside one `BEGIN IMMEDIATE` transaction: the
    /// turn CAS, the usage rows, the payload content and the change row. If any
    /// part is rejected (a stale turn revision, for example) nothing is stored,
    /// so a reader can never observe usage without its change or the reverse.
    pub(crate) fn append_change(
        &self,
        scope: &ChatEventScope,
        change: ChatChangeWrite<'_>,
        commit: ChatChangeCommit<'_>,
    ) -> Result<ChatEventEnvelope, ChatEventLogError> {
        #[cfg(feature = "test-utils")]
        let measurement = {
            let bytes = stream_write_metrics::encoded_bytes(std::iter::once(&change.payload));
            (std::time::Instant::now(), bytes)
        };
        #[cfg(feature = "test-utils")]
        let mut attempt = stream_write_metrics::WriteAttempt::new(
            &self.database,
            false,
            1,
            measurement.1,
            measurement.0,
        );
        let outcome = write_business(&self.database, |transaction| {
            #[cfg(feature = "test-utils")]
            let body = attempt.begin_body();
            let result = self.append_change_in_transaction(transaction, scope, change, commit);
            #[cfg(feature = "test-utils")]
            body.finish(result.is_ok());
            result
        });
        #[cfg(feature = "test-utils")]
        attempt.finish(outcome.is_ok());
        let envelope = outcome?;
        self.signal.publish(envelope.sequence);
        Ok(envelope)
    }

    fn append_change_in_transaction(
        &self,
        transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
        scope: &ChatEventScope,
        change: ChatChangeWrite<'_>,
        commit: ChatChangeCommit<'_>,
    ) -> Result<ChatEventEnvelope, ChatEventLogError> {
        self.append_change_with_native_state(transaction, scope, change, commit, None)
    }

    fn append_change_with_native_state(
        &self,
        transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
        scope: &ChatEventScope,
        change: ChatChangeWrite<'_>,
        commit: ChatChangeCommit<'_>,
        mut batch: Option<&mut NativeStreamBatch>,
    ) -> Result<ChatEventEnvelope, ChatEventLogError> {
        if scope.workspace_id != change.workspace_id
            || scope.conversation_id != change.conversation_id
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "chat change address does not match its scope".to_string(),
            ));
        }
        if scope.conversation_epoch == 0 {
            return Err(ChatEventLogError::InvalidIdentity(
                "conversation epoch must be positive".to_string(),
            ));
        }
        if change.turn_id.trim().is_empty()
            || change.root_turn_id.trim().is_empty()
            || change.message_id.trim().is_empty()
            || change.change_kind.trim().is_empty()
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "chat change identity fields must not be empty".to_string(),
            ));
        }
        if change.message_id != change.root_turn_id {
            return Err(ChatEventLogError::InvalidIdentity(
                "chat change root message does not match its turn".to_string(),
            ));
        }
        validate_driver_event(&change.payload)?;

        let stream = stream_id(
            change.workspace_id,
            Some(change.conversation_id),
            change.root_turn_id,
        )?;
        let generation = match batch.as_deref() {
            Some(batch) => batch.generation.clone(),
            None => ensure_chat_generation(transaction, scope)?,
        };
        if commit
            .expected_generation
            .as_deref()
            .is_some_and(|expected| expected != generation.as_str())
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        // The position is assigned first: every row committed with this change
        // (usage identity, queue position) can then reference it without a
        // second read of the same table.
        let position = match batch.as_deref() {
            Some(batch) => batch.next_position()?,
            None => next_change_position(transaction, change.workspace_id, change.conversation_id)?,
        };
        if let Some(expected) = commit.expected_head {
            let actual = position.saturating_sub(1);
            if expected != actual {
                return Err(ChatEventLogError::StaleRevision {
                    identity: stream.clone(),
                    expected,
                    actual,
                });
            }
        }
        let persisted = PersistedChatEvent {
            schema_version: CHAT_EVENT_SCHEMA_VERSION,
            stream_id: stream.clone(),
            workspace_id: change.workspace_id.to_string(),
            conversation_id: Some(change.conversation_id.to_string()),
            root_turn_id: change.root_turn_id.to_string(),
            turn_id: change.turn_id.to_string(),
            message_id: change.message_id.to_string(),
            timestamp: change.timestamp,
            payload: change.payload.clone(),
        };
        let content_hash = change_content_hash(position, &persisted)?;
        let change_id = stable_event_id(&stream, position, &content_hash);
        let envelope = ChatEventEnvelope {
            journal_generation: Some(generation.as_str().to_owned()),
            schema_version: CHAT_EVENT_SCHEMA_VERSION,
            event_id: change_id.clone(),
            content_hash: content_hash.clone(),
            sequence: position,
            stream_id: stream.clone(),
            workspace_id: persisted.workspace_id.clone(),
            conversation_id: persisted.conversation_id.clone(),
            root_turn_id: persisted.root_turn_id.clone(),
            turn_id: persisted.turn_id.clone(),
            message_id: persisted.message_id.clone(),
            timestamp: persisted.timestamp,
            payload: persisted.payload.clone(),
        };
        native_display_activity::commit_native_display_activity(transaction, scope, &envelope)?;
        let payload_content_id = native_source_refs::put_source(
            transaction,
            scope,
            &envelope,
            &PersistedChatChange {
                schema_version: CHAT_EVENT_SCHEMA_VERSION,
                content_hash,
                event: persisted,
            },
        )?;
        if let Some(turn) = &commit.turn {
            if commit.turn_payload_from_change {
                write_turn_from_original_change(
                    transaction,
                    scope,
                    turn,
                    &payload_content_id,
                    &envelope,
                )?;
            } else {
                write_turn(transaction, scope, turn)?;
            }
        }
        if let Some(status) = commit.turn_status {
            apply_turn_status(transaction, scope, change.turn_id, status)?;
        }
        if self
            .database
            .uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT)
        {
            crate::state::transcript::commit_final_body(transaction, &envelope)?;
        }
        hitl_current::commit(transaction, scope, &envelope, &payload_content_id)?;
        for usage in &commit.usage {
            write_usage_fact(transaction, change.turn_id, usage, position)?;
        }
        let mut next_position = None;
        for control in &commit.controls {
            let mut control = control.clone();
            if control.position.is_none() && commit.enqueue_controls {
                let position = match next_position {
                    Some(position) => position,
                    None => {
                        let assigned = next_control_position(
                            transaction,
                            scope.workspace_id(),
                            scope.conversation_id(),
                        )?;
                        next_position = Some(assigned);
                        assigned
                    }
                };
                control.position = Some(position);
            }
            if control.control_kind == CHAT_CONTROL_CHANNEL_DELIVERY {
                let mut next: PersistedChannelDelivery =
                    serde_json::from_value(control.payload.clone())
                        .map_err(|error| storage_error("decode next channel state", error))?;
                if let Some(previous) = read_control(transaction, scope, control.control_id)? {
                    let previous: PersistedChannelDelivery =
                        serde_json::from_value(previous.payload).map_err(|error| {
                            storage_error("decode current channel request", error)
                        })?;
                    if previous.root_turn_id != next.root_turn_id
                        || previous.original_fact.id() != next.fact.id()
                    {
                        return Err(ChatEventLogError::InvalidIdentity(
                            "channel request owner changed".into(),
                        ));
                    }
                    next.original_fact = previous.original_fact;
                    next.original_position = previous.original_position;
                    #[cfg(any(feature = "channels", test))]
                    if next.namespace.is_none() {
                        next.namespace = previous.namespace;
                    }
                }
                control.payload = serde_json::to_value(next)
                    .map_err(|error| storage_error("encode channel current state", error))?;
            }
            // Preserve the revision the producer observed before folding.
            // Reading a newer revision here would turn the CAS into an
            // unconditional overwrite of a stale queue/control payload.
            write_control(transaction, scope, &control)?;
        }
        #[cfg(feature = "channels")]
        if batch.is_none()
            && self
                .database
                .uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT)
        {
            commit_compact_im_output(transaction, scope, &generation, &envelope)?;
        }
        let position_bytes = echo_agent::sqlite::encode_sequence(position);
        transaction
            .prepare_cached(
                "INSERT INTO echo_agent_chat_change
                 (workspace_id, conversation_id, change_id, position, change_kind, payload_content_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .and_then(|mut statement| {
                statement.execute(echo_agent::sqlite::rusqlite::params![
                    change.workspace_id,
                    change.conversation_id,
                    change_id,
                    position_bytes.as_slice(),
                    change.change_kind,
                    payload_content_id,
                    envelope.timestamp.to_rfc3339(),
                ])
            })
            .map_err(|error| storage_error("insert chat change", error))?;
        if let Some(fact_key) = command_cell_watch_fact_key(&envelope.payload) {
            write_control(
                transaction,
                scope,
                &ChatControlWrite {
                    control_id: &format!("fact:{fact_key}"),
                    turn_id: None,
                    control_kind: CHAT_CONTROL_FACT_RECEIPT,
                    status: "committed",
                    payload: serde_json::to_value(&envelope)
                        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?,
                    position: Some(position),
                    expected_revision: None,
                },
            )?;
        }
        {
            let prepared = native_anchor_refs::PreparedNativeEventDigests::new(&envelope);
            if let Some(batch) = batch.as_mut() {
                batch.fold(self, transaction, scope, &envelope, Some(&prepared))?;
            } else {
                commit_native_current_state(self, transaction, scope, &envelope, Some(&prepared))?;
            }
            native_display::commit_display_witnesses(
                transaction,
                scope,
                &envelope,
                Some(&prepared),
            )?;
        }
        Ok(envelope)
    }

    /// Preserve every original stream observation in one physical transaction.
    /// Positions, source digests and all publication rows remain per event.
    fn append_stream_changes(
        &self,
        scope: &ChatEventScope,
        generation: &JournalIdentity,
        expected_head: u64,
        changes: Vec<ChatChangeWrite<'_>>,
    ) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
        #[cfg(feature = "test-utils")]
        let measurement = {
            let bytes =
                stream_write_metrics::encoded_bytes(changes.iter().map(|change| &change.payload));
            (std::time::Instant::now(), changes.len(), bytes)
        };
        #[cfg(feature = "test-utils")]
        let mut attempt = stream_write_metrics::WriteAttempt::new(
            &self.database,
            true,
            measurement.1,
            measurement.2,
            measurement.0,
        );
        let outcome = write_business(&self.database, |transaction| {
            #[cfg(feature = "test-utils")]
            let body = attempt.begin_body();
            if changes.is_empty() {
                #[cfg(feature = "test-utils")]
                body.finish(true);
                return Ok(Vec::new());
            }
            let mut batch = NativeStreamBatch::load(
                transaction,
                scope,
                generation,
                expected_head,
                changes.len(),
            )?;
            let mut result = Vec::with_capacity(changes.len());
            for (index, change) in changes.into_iter().enumerate() {
                if !is_batchable_stream_event(&change.payload) {
                    return Err(ChatEventLogError::InvalidEvent(
                        "stream batch contains a semantic flush boundary".into(),
                    ));
                }
                let index = u64::try_from(index).map_err(|_| {
                    ChatEventLogError::InvalidEvent("stream batch position overflow".into())
                })?;
                let observed_head = expected_head.checked_add(index).ok_or_else(|| {
                    ChatEventLogError::InvalidEvent("stream batch position overflow".into())
                })?;
                let status = turn_status_label(&change.payload).to_string();
                let turn = ChatTurnWrite {
                    turn_id: change.turn_id,
                    root_turn_id: change.root_turn_id,
                    status: &status,
                    // The original source reference supplies the actual turn payload.
                    payload: serde_json::Value::Null,
                    expected_revision: None,
                };
                result.push(self.append_change_with_native_state(
                    transaction,
                    scope,
                    change,
                    ChatChangeCommit {
                        expected_head: Some(observed_head),
                        expected_generation: Some(generation.as_str().into()),
                        turn_payload_from_change: true,
                        turn: Some(turn),
                        ..Default::default()
                    },
                    Some(&mut batch),
                )?);
            }
            #[cfg(feature = "channels")]
            if self
                .database
                .uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT)
            {
                compact_im::commit_compact_im_stream_batch(
                    transaction,
                    scope,
                    generation,
                    &result,
                )?;
            }
            batch.save(transaction, scope)?;
            #[cfg(feature = "test-utils")]
            body.finish(true);
            Ok(result)
        });
        #[cfg(feature = "test-utils")]
        attempt.finish(outcome.is_ok());
        let envelopes = outcome?;
        if let Some(last) = envelopes.last() {
            self.signal.publish(last.sequence);
        }
        Ok(envelopes)
    }

    /// Start a turn idempotently (`expected_revision = None`).
    #[cfg(test)]
    pub(crate) fn begin_turn(
        &self,
        scope: &ChatEventScope,
        write: ChatTurnWrite<'_>,
    ) -> Result<ChatTurnSnapshot, ChatEventLogError> {
        write_business(&self.database, |transaction| {
            write_turn(transaction, scope, &write)
        })
    }

    /// Advance a turn with a compare-and-swap on its stored revision.
    #[cfg(test)]
    pub(crate) fn advance_turn(
        &self,
        scope: &ChatEventScope,
        write: ChatTurnWrite<'_>,
    ) -> Result<ChatTurnSnapshot, ChatEventLogError> {
        if write.expected_revision.is_none() {
            return Err(ChatEventLogError::InvalidIdentity(
                "advancing a chat turn requires the observed revision".to_string(),
            ));
        }
        write_business(&self.database, |transaction| {
            write_turn(transaction, scope, &write)
        })
    }

    #[cfg(test)]
    pub(crate) fn turn(
        &self,
        turn_id: &str,
    ) -> Result<Option<ChatTurnSnapshot>, ChatEventLogError> {
        read_business(&self.database, |connection| read_turn(connection, turn_id))
    }

    /// Only current turn identities; lists/usage never hydrate original event bodies.
    pub(crate) fn turn_ids_for_conversation(
        &self,
        workspace: &str,
        conversation: &str,
    ) -> Result<Vec<String>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            let mut statement=connection.prepare("SELECT turn_id FROM echo_agent_chat_turn WHERE workspace_id=?1 AND conversation_id=?2 ORDER BY created_at,turn_id").map_err(|error|storage_error("prepare turn identities",error))?;
            let rows = statement
                .query_map(
                    echo_agent::sqlite::rusqlite::params![workspace, conversation],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|error| storage_error("read turn identities", error))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| storage_error("decode turn identity", error))
        })
    }

    #[cfg(test)]
    pub(crate) fn put_control(
        &self,
        scope: &ChatEventScope,
        write: ChatControlWrite<'_>,
    ) -> Result<ChatControlSnapshot, ChatEventLogError> {
        write_business(&self.database, |transaction| {
            write_control(transaction, scope, &write)
        })
    }

    /// Enqueue an ordered control (for example a queued user input).
    ///
    /// The position is assigned inside the transaction as `max(position) + 1`,
    /// so concurrent enqueues cannot share an ordering slot.
    #[cfg(test)]
    pub(crate) fn enqueue_control(
        &self,
        scope: &ChatEventScope,
        mut write: ChatControlWrite<'_>,
    ) -> Result<ChatControlSnapshot, ChatEventLogError> {
        if write.position.is_some() {
            return Err(ChatEventLogError::InvalidIdentity(
                "enqueue assigns the control position itself".to_string(),
            ));
        }
        write_business(&self.database, |transaction| {
            write.position = Some(next_control_position(
                transaction,
                scope.workspace_id(),
                scope.conversation_id(),
            )?);
            write_control(transaction, scope, &write)
        })
    }

    /// Settle a control with a compare-and-swap on its stored revision.
    #[cfg(test)]
    pub(crate) fn settle_control(
        &self,
        scope: &ChatEventScope,
        control_id: &str,
        expected_revision: u64,
        status: &str,
    ) -> Result<ChatControlSnapshot, ChatEventLogError> {
        write_business(&self.database, |transaction| {
            let current = read_control(transaction, scope, control_id)?.ok_or_else(|| {
                ChatEventLogError::InvalidIdentity(format!(
                    "chat control {control_id} does not exist"
                ))
            })?;
            if current.workspace_id != scope.workspace_id()
                || current.conversation_id != scope.conversation_id()
            {
                return Err(ChatEventLogError::InvalidIdentity(
                    "chat control does not belong to the requested scope".to_string(),
                ));
            }
            let write = ChatControlWrite {
                control_id,
                turn_id: current.turn_id.as_deref(),
                control_kind: &current.control_kind,
                status,
                payload: current.payload.clone(),
                position: current.position,
                expected_revision: Some(expected_revision),
            };
            write_control(transaction, scope, &write)
        })
    }

    #[cfg(test)]
    pub(crate) fn control(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        control_id: &str,
    ) -> Result<Option<ChatControlSnapshot>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            read_control(
                connection,
                &chat_event_scope(workspace_id, conversation_id),
                control_id,
            )
        })
    }

    /// One control row addressed inside an exact conversation.
    pub(crate) fn conversation_control(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        control_id: &str,
    ) -> Result<Option<ChatControlSnapshot>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            read_control(
                connection,
                &chat_event_scope(workspace_id, conversation_id),
                control_id,
            )
        })
    }

    /// Unconditional upsert of one control row (derived current state, e.g. a
    /// native-history checkpoint). The revision still increments monotonically so
    /// a reader can tell whether the row moved between two reads.
    #[cfg(test)]
    pub(crate) fn set_control(
        &self,
        scope: &ChatEventScope,
        write: ChatControlWrite<'_>,
    ) -> Result<ChatControlSnapshot, ChatEventLogError> {
        write_business(&self.database, |transaction| {
            let current = read_control(transaction, scope, write.control_id)?;
            let expected_revision = current.as_ref().map(|control| control.revision);
            let mut write = write.clone();
            write.expected_revision = expected_revision;
            if current.is_none() {
                write.expected_revision = None;
            }
            write_control(transaction, scope, &write)
        })
    }

    /// Current controls of one kind, ordered by their queue position when set.
    pub(crate) fn controls(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        control_kind: &str,
        status: Option<&str>,
    ) -> Result<Vec<ChatControlSnapshot>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT control_id, workspace_id, conversation_id, turn_id, control_kind,
                            status, revision, position, payload_content_id
                     FROM echo_agent_chat_control
                     WHERE workspace_id = ?1 AND conversation_id = ?2 AND control_kind = ?3
                       AND (?4 IS NULL OR status = ?4)
                     ORDER BY position IS NULL, position ASC, control_id ASC",
                )
                .map_err(|error| storage_error("prepare control list", error))?;
            let mut rows = statement
                .query(echo_agent::sqlite::rusqlite::params![
                    workspace_id,
                    conversation_id,
                    control_kind,
                    status
                ])
                .map_err(|error| storage_error("query controls", error))?;
            let mut controls = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| storage_error("read control row", error))?
            {
                controls.push(decode_control(connection, row)?);
            }
            Ok(controls)
        })
    }

    #[cfg(test)]
    pub(crate) fn put_publication(
        &self,
        scope: &ChatEventScope,
        write: ChatPublicationWrite<'_>,
    ) -> Result<ChatPublicationSnapshot, ChatEventLogError> {
        write_business(&self.database, |transaction| {
            write_publication(transaction, scope, &write)
        })
    }

    pub(crate) fn publication(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        publication_key: &str,
    ) -> Result<Option<ChatPublicationSnapshot>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT publication_key, workspace_id, conversation_id, turn_id,
                            source_content_id, selection_present, selection_content_id, revision
                     FROM echo_agent_chat_publication
                     WHERE workspace_id = ?1 AND conversation_id = ?2 AND publication_key = ?3",
                )
                .map_err(|error| storage_error("prepare publication read", error))?;
            let mut rows = statement
                .query(echo_agent::sqlite::rusqlite::params![
                    workspace_id,
                    conversation_id,
                    publication_key
                ])
                .map_err(|error| storage_error("query publication", error))?;
            match rows
                .next()
                .map_err(|error| storage_error("read publication row", error))?
            {
                Some(row) => Ok(Some(decode_publication(connection, row)?)),
                None => Ok(None),
            }
        })
    }

    /// Store one usage fact for a turn (idempotent for an identical payload).
    #[cfg(test)]
    pub(crate) fn put_usage(
        &self,
        turn_id: &str,
        usage: ChatUsageWrite,
    ) -> Result<ChatUsageSnapshot, ChatEventLogError> {
        write_business(&self.database, |transaction| {
            write_usage(transaction, turn_id, &usage)?;
            Ok(ChatUsageSnapshot {
                turn_id: turn_id.to_string(),
                usage_id: usage.usage_id,
                payload: usage.payload,
            })
        })
    }

    pub(crate) fn usage_for_turn(
        &self,
        turn_id: &str,
    ) -> Result<Vec<ChatUsageSnapshot>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT usage_id, payload_content_id FROM echo_agent_chat_usage
                     WHERE turn_id = ?1 ORDER BY usage_id ASC",
                )
                .map_err(|error| storage_error("prepare usage list", error))?;
            let mut rows = statement
                .query(echo_agent::sqlite::rusqlite::params![turn_id])
                .map_err(|error| storage_error("query usage", error))?;
            let mut usage = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| storage_error("read usage row", error))?
            {
                let usage_id: String = row
                    .get(0)
                    .map_err(|error| storage_error("read usage id", error))?;
                let payload_content_id: String = row
                    .get(1)
                    .map_err(|error| storage_error("read usage payload ref", error))?;
                let bytes = read_content(connection, &payload_content_id)?;
                usage.push(ChatUsageSnapshot {
                    turn_id: turn_id.to_string(),
                    usage_id,
                    payload: decode_json(&bytes, "usage payload")?,
                });
            }
            Ok(usage)
        })
    }

    /// Register a bounded reader that catches up from its own delivered position.
    #[cfg(test)]
    pub(crate) fn subscribe(
        &self,
        scope: ChatEventScope,
        batch_limit: usize,
    ) -> ChatChangeSubscription {
        ChatChangeSubscription {
            store: self.clone(),
            scope,
            delivered: 0,
            batch_limit: batch_limit.max(1),
        }
    }

    /// Every retained conversation address in this database.
    ///
    /// Recovery enumerates current business rows instead of walking journal
    /// directories. `chat_change` is the primary list; controls and turns are
    /// included so a conversation whose change log was already pruned (or that
    /// only holds queued input) is still discovered.
    #[cfg(any(feature = "channels", test))]
    pub(crate) fn enumerate_scopes(&self) -> Result<Vec<ChatScopeAddress>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT workspace_id, conversation_id FROM echo_agent_chat_change
                     UNION
                     SELECT workspace_id, conversation_id FROM echo_agent_chat_control
                     UNION
                     SELECT workspace_id, conversation_id FROM echo_agent_chat_turn
                     UNION
                     SELECT workspace_id, conversation_id FROM echo_agent_chat_publication
                     ORDER BY workspace_id ASC, conversation_id ASC",
                )
                .map_err(|error| storage_error("prepare scope enumeration", error))?;
            let mut rows = statement
                .query([])
                .map_err(|error| storage_error("query scopes", error))?;
            let mut scopes = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| storage_error("read scope row", error))?
            {
                scopes.push(ChatScopeAddress {
                    workspace_id: row
                        .get(0)
                        .map_err(|error| storage_error("read scope workspace", error))?,
                    conversation_id: row
                        .get(1)
                        .map_err(|error| storage_error("read scope conversation", error))?,
                });
            }
            Ok(scopes)
        })
    }

    /// Current control rows of one conversation for a set of kinds.
    /// Does any current row still describe this conversation?
    ///
    /// Discovery enumerates a snapshot of the row set; a scope whose rows are all
    /// gone between discovery and the follow-up read lost its source authority,
    /// so that read must report an incomplete scan instead of "no input".
    pub(crate) fn scope_exists(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<bool, ChatEventLogError> {
        read_business(&self.database, |connection| {
            connection
                .query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM echo_agent_chat_change
                          WHERE workspace_id = ?1 AND conversation_id = ?2
                         UNION ALL
                         SELECT 1 FROM echo_agent_chat_control
                          WHERE workspace_id = ?1 AND conversation_id = ?2
                         UNION ALL
                         SELECT 1 FROM echo_agent_chat_turn
                          WHERE workspace_id = ?1 AND conversation_id = ?2
                         UNION ALL
                         SELECT 1 FROM echo_agent_chat_publication
                          WHERE workspace_id = ?1 AND conversation_id = ?2
                     )",
                    echo_agent::sqlite::rusqlite::params![workspace_id, conversation_id],
                    |row| row.get::<_, i64>(0),
                )
                .map(|exists| exists != 0)
                .map_err(|error| storage_error("read scope existence", error))
        })
    }

    #[cfg(test)]
    pub(crate) fn conversation_controls(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<Vec<ChatControlSnapshot>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            let mut statement = connection
                .prepare(
                    "SELECT control_id, workspace_id, conversation_id, turn_id, control_kind,
                            status, revision, position, payload_content_id
                     FROM echo_agent_chat_control
                     WHERE workspace_id = ?1 AND conversation_id = ?2
                     ORDER BY position IS NULL, position ASC, control_id ASC",
                )
                .map_err(|error| storage_error("prepare conversation controls", error))?;
            let mut rows = statement
                .query(echo_agent::sqlite::rusqlite::params![
                    workspace_id,
                    conversation_id
                ])
                .map_err(|error| storage_error("query conversation controls", error))?;
            let mut controls = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|error| storage_error("read control row", error))?
            {
                controls.push(decode_control(connection, row)?);
            }
            Ok(controls)
        })
    }
    pub(crate) fn active_control_scopes(&self) -> Result<Vec<ChatScopeAddress>, ChatEventLogError> {
        read_business(&self.database, |connection| {
            let mut result = Vec::new();
            let mut workspace = String::new();
            let mut conversation = String::new();
            loop {
                let branches=[
                    ("queued_input","status IN ('persisted','attempt_started','mailbox_accepted','drained','turn_settled','deferred','recovery_required')"),
                    ("command_watch","status IN ('ready','started')"),
                    ("command_cell","status='active'"),
                    ("channel_delivery","status IN ('projecting','prepared','started','unknown')"),
                    ("hitl","status IN ('pending','unknown')"),
                ].into_iter().map(|(kind,status)|format!("SELECT workspace_id,conversation_id FROM echo_agent_chat_control INDEXED BY idx_chat_control_active_scope WHERE control_kind='{kind}' AND {status} AND (workspace_id>?1 OR (workspace_id=?1 AND conversation_id>?2))"))
                    .collect::<Vec<_>>().join(" UNION ")+" ORDER BY workspace_id,conversation_id LIMIT 512";
                let mut statement = connection
                    .prepare(&branches)
                    .map_err(|error| storage_error("prepare active chat scopes", error))?;
                let mut rows = statement
                    .query(echo_agent::sqlite::rusqlite::params![
                        workspace,
                        conversation
                    ])
                    .map_err(|error| storage_error("read active chat scopes", error))?;
                let mut count = 0;
                while let Some(row) = rows
                    .next()
                    .map_err(|error| storage_error("read active scope header", error))?
                {
                    workspace = row
                        .get(0)
                        .map_err(|error| storage_error("active scope workspace", error))?;
                    conversation = row
                        .get(1)
                        .map_err(|error| storage_error("active scope conversation", error))?;
                    result.push(ChatScopeAddress {
                        workspace_id: workspace.clone(),
                        conversation_id: conversation.clone(),
                    });
                    count += 1;
                }
                if count < 512 {
                    break;
                }
            }
            Ok(result)
        })
    }

    /// Only control entities needed by the active fold. Stable command-fact
    /// receipts are queried by identity and never decoded during recovery.
    pub(crate) fn recovery_controls(
        &self,
        workspace: &str,
        conversation: &str,
    ) -> Result<Vec<ChatControlSnapshot>, ChatEventLogError> {
        // The existing (workspace,conversation,kind,status,position,id) index
        // selects active states. Keyset pages bound each SQL/decoder batch;
        // settled bodies remain durable and are loaded only by exact identity.
        read_business(&self.database, |connection| {
            let mut result = Vec::new();
            let mut after_kind = String::new();
            let mut after_id = String::new();
            loop {
                let query = active_recovery_query();
                let mut statement = connection
                    .prepare(&query)
                    .map_err(|error| storage_error("prepare active chat controls", error))?;
                let mut rows = statement
                    .query(echo_agent::sqlite::rusqlite::params![
                        workspace,
                        conversation,
                        after_kind,
                        after_id
                    ])
                    .map_err(|error| storage_error("read active chat controls", error))?;
                let mut count = 0usize;
                while let Some(row) = rows
                    .next()
                    .map_err(|error| storage_error("read active control row", error))?
                {
                    let control = decode_control(connection, row)?;
                    after_kind = control.control_kind.clone();
                    after_id = control.control_id.clone();
                    result.push(control);
                    count += 1;
                }
                if count < 512 {
                    break;
                }
            }
            Ok(result)
        })
    }
}

fn active_recovery_query() -> String {
    // Separate branches force the existing kind/status index to select each
    // active partition before sorting. A broad OR across kinds can otherwise
    // degenerate into scanning every settled header in the conversation.
    [
        ("input_queue",""),
        ("queued_input"," AND status IN ('persisted','attempt_started','mailbox_accepted','drained','turn_settled','deferred','recovery_required')"),
        ("command_watch"," AND status IN ('ready','started')"),
        ("command_cell"," AND status='active'"),
        ("channel_delivery"," AND status IN ('projecting','prepared','started','unknown')"),
    ].into_iter().map(|(kind,status)|format!("SELECT control_id,workspace_id,conversation_id,turn_id,control_kind,status,revision,position,payload_content_id FROM echo_agent_chat_control INDEXED BY idx_chat_control_pending WHERE workspace_id=?1 AND conversation_id=?2 AND control_kind='{kind}'{status} AND (control_kind>?3 OR (control_kind=?3 AND control_id>?4))"))
        .collect::<Vec<_>>().join(" UNION ALL ")+" ORDER BY control_kind,control_id LIMIT 512"
}

/// Bounded catch-up reader over the committed change log.
///
/// The delivered position lives on the subscriber, not in the tables, and every
/// read goes back to the authoritative rows. A notification that never arrives
/// therefore only delays a read; it cannot lose a committed change.
#[derive(Clone)]
#[cfg(test)]
pub(crate) struct ChatChangeSubscription {
    store: ChatEventStore,
    scope: ChatEventScope,
    delivered: u64,
    batch_limit: usize,
}

#[cfg(test)]
impl std::fmt::Debug for ChatChangeSubscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChatChangeSubscription")
            .field("workspace_id", &self.scope.workspace_id)
            .field("conversation_id", &self.scope.conversation_id)
            .field("delivered", &self.delivered)
            .field("batch_limit", &self.batch_limit)
            .finish()
    }
}

#[cfg(test)]
impl ChatChangeSubscription {
    pub(crate) fn delivered_position(&self) -> u64 {
        self.delivered
    }

    /// Read the next bounded batch after the delivered position.
    pub(crate) fn read(&mut self) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
        let events = self.store.read_changes(
            self.scope.workspace_id(),
            self.scope.conversation_id(),
            self.delivered,
            self.batch_limit,
        )?;
        if let Some(last) = events.last() {
            self.delivered = last.sequence;
        }
        Ok(events)
    }

    /// Wait for a commit after the delivered position, then read one batch.
    ///
    /// Returns an empty batch on timeout; the caller keeps its position and may
    /// simply call again.
    pub(crate) fn read_blocking(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
        self.store.signal.wait_after(self.delivered, timeout);
        self.read()
    }
}

fn storage_error(context: &str, error: impl std::fmt::Display) -> ChatEventLogError {
    ChatEventLogError::Storage(format!("{context}: {error}"))
}

/// Run one read while keeping the domain error type.
///
/// The SQLite owner reports `ReactError`; this wrapper stores the original
/// domain error (so a stale-revision conflict keeps its variant) and only
/// stringifies it for the transport error.
fn read_business<T>(
    database: &echo_agent::sqlite::SqliteDatabase,
    operation: impl FnOnce(&echo_agent::sqlite::rusqlite::Connection) -> Result<T, ChatEventLogError>,
) -> Result<T, ChatEventLogError> {
    let mut failure: Option<ChatEventLogError> = None;
    let result = database.read_blocking(None, |connection| match operation(connection) {
        Ok(value) => Ok(value),
        Err(error) => {
            let message = error.to_string();
            failure = Some(error);
            Err(echo_agent::error::ReactError::Other(message))
        }
    });
    match (result, failure) {
        (Ok(value), _) => Ok(value),
        (Err(_), Some(error)) => Err(error),
        (Err(error), None) => Err(ChatEventLogError::Storage(error.to_string())),
    }
}

#[cfg(test)]
thread_local! {
    // Count this thread's actual successful Chat transactions, after SQLite
    // returned from commit. A loop of single-event writes increments per commit.
    static COMMITTED_CHAT_TRANSACTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Run one `BEGIN IMMEDIATE` transaction while keeping the domain error type.
fn write_business<T>(
    database: &echo_agent::sqlite::SqliteDatabase,
    operation: impl FnOnce(
        &echo_agent::sqlite::rusqlite::Transaction<'_>,
    ) -> Result<T, ChatEventLogError>,
) -> Result<T, ChatEventLogError> {
    let mut failure: Option<ChatEventLogError> = None;
    let result = database.transaction_blocking(None, |transaction| match operation(transaction) {
        Ok(value) => Ok(value),
        Err(error) => {
            let message = error.to_string();
            failure = Some(error);
            Err(echo_agent::error::ReactError::Other(message))
        }
    });
    match (result, failure) {
        (Ok(value), _) => {
            #[cfg(test)]
            COMMITTED_CHAT_TRANSACTIONS.with(|count| count.set(count.get().saturating_add(1)));
            Ok(value)
        }
        (Err(_), Some(error)) => Err(error),
        (Err(error), None) => Err(ChatEventLogError::Storage(error.to_string())),
    }
}

fn read_content(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    content_id: &str,
) -> Result<Vec<u8>, ChatEventLogError> {
    match echo_agent::sqlite::get_content(connection, content_id)? {
        Some((_codec, bytes)) => Ok(bytes),
        None => Err(ChatEventLogError::Storage(format!(
            "chat business row references missing content {content_id}"
        ))),
    }
}

fn decode_json(bytes: &[u8], subject: &str) -> Result<serde_json::Value, ChatEventLogError> {
    serde_json::from_slice(bytes).map_err(|error| {
        ChatEventLogError::Storage(format!("{subject} is not valid JSON: {error}"))
    })
}

fn decode_sequence_bytes(bytes: &[u8]) -> Result<u64, ChatEventLogError> {
    echo_agent::sqlite::decode_sequence(bytes).map_err(ChatEventLogError::from)
}

fn read_position(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    sql: &str,
    workspace_id: &str,
    conversation_id: &str,
) -> Result<Option<u64>, ChatEventLogError> {
    let mut statement = connection
        .prepare(sql)
        .map_err(|error| storage_error("prepare position read", error))?;
    let mut rows = statement
        .query(echo_agent::sqlite::rusqlite::params![
            workspace_id,
            conversation_id
        ])
        .map_err(|error| storage_error("query position", error))?;
    match rows
        .next()
        .map_err(|error| storage_error("read position row", error))?
    {
        Some(row) => {
            let bytes: Vec<u8> = row
                .get(0)
                .map_err(|error| storage_error("read position bytes", error))?;
            Ok(Some(decode_sequence_bytes(&bytes)?))
        }
        None => Ok(None),
    }
}

/// The append position belongs to the current coverage row. Retained history
/// may be empty without resetting the conversation's generation or sequence.
const CHAT_SCOPE_GENERATION_CONTROL: &str = "__chat_scope_generation";
fn read_chat_generation(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
) -> Result<Option<JournalIdentity>, ChatEventLogError> {
    let Some(row) = read_control(connection, scope, CHAT_SCOPE_GENERATION_CONTROL)? else {
        return Ok(None);
    };
    if row.control_kind != "scope_generation" {
        return Err(ChatEventLogError::Storage(
            "chat scope generation has another control kind".into(),
        ));
    }
    let identity = row
        .payload
        .as_str()
        .ok_or_else(|| ChatEventLogError::Storage("chat scope generation is invalid".into()))?;
    JournalIdentity::parse(identity).map(Some).map_err(|error| {
        ChatEventLogError::Storage(format!("chat scope generation is invalid: {error}"))
    })
}
fn ensure_chat_generation(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
) -> Result<JournalIdentity, ChatEventLogError> {
    if let Some(generation) = read_chat_generation(connection, scope)? {
        return Ok(generation);
    }
    let generation = JournalIdentity::new();
    write_control(
        connection,
        scope,
        &ChatControlWrite {
            control_id: CHAT_SCOPE_GENERATION_CONTROL,
            turn_id: None,
            control_kind: "scope_generation",
            status: "current",
            payload: serde_json::Value::String(generation.as_str().into()),
            position: None,
            expected_revision: None,
        },
    )?;
    Ok(generation)
}

fn current_chat_position(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
) -> Result<u64, ChatEventLogError> {
    if let Some(current) = read_publication(connection, scope, "coverage")? {
        return current
            .source
            .get("sequence")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                ChatEventLogError::Storage("native current coverage has no valid position".into())
            });
    }
    let has_history = read_position(connection,
        "SELECT position FROM echo_agent_chat_change WHERE workspace_id=?1 AND conversation_id=?2 ORDER BY position DESC LIMIT 1",
        scope.workspace_id(), scope.conversation_id())?.is_some();
    if has_history {
        return Err(ChatEventLogError::Storage(
            "native current coverage is missing; history cannot recreate its authority".into(),
        ));
    }
    Ok(0)
}

fn next_change_position(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    workspace_id: &str,
    conversation_id: &str,
) -> Result<u64, ChatEventLogError> {
    let latest =
        current_chat_position(connection, &chat_event_scope(workspace_id, conversation_id))?;
    latest.checked_add(1).ok_or_else(|| {
        ChatEventLogError::Storage("chat change position overflowed u64".to_string())
    })
}

fn next_control_position(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    workspace_id: &str,
    conversation_id: &str,
) -> Result<u64, ChatEventLogError> {
    let mut statement = connection
        .prepare(
            "SELECT position FROM echo_agent_chat_control
             WHERE workspace_id = ?1 AND conversation_id = ?2 AND position IS NOT NULL
             ORDER BY position DESC LIMIT 1",
        )
        .map_err(|error| storage_error("prepare control position read", error))?;
    let mut rows = statement
        .query(echo_agent::sqlite::rusqlite::params![
            workspace_id,
            conversation_id
        ])
        .map_err(|error| storage_error("query control position", error))?;
    let latest = match rows
        .next()
        .map_err(|error| storage_error("read control position row", error))?
    {
        Some(row) => {
            let bytes: Vec<u8> = row
                .get(0)
                .map_err(|error| storage_error("read control position bytes", error))?;
            decode_sequence_bytes(&bytes)?
        }
        None => 0,
    };
    latest.checked_add(1).ok_or_else(|| {
        ChatEventLogError::Storage("chat control position overflowed u64".to_string())
    })
}

fn change_content_hash(
    position: u64,
    persisted: &PersistedChatEvent,
) -> Result<String, ChatEventLogError> {
    envelope_content_hash(EnvelopeIntegrity {
        schema_version: persisted.schema_version,
        sequence: position,
        stream_id: &persisted.stream_id,
        workspace_id: &persisted.workspace_id,
        conversation_id: persisted.conversation_id.as_deref(),
        root_turn_id: &persisted.root_turn_id,
        turn_id: &persisted.turn_id,
        message_id: &persisted.message_id,
        timestamp: persisted.timestamp,
        payload: &persisted.payload,
    })
}

/// Rebuild one envelope from its stored row and re-verify its identity.
fn decode_change(
    change_id: &str,
    position: u64,
    change_kind: &str,
    bytes: &[u8],
    workspace_id: &str,
    conversation_id: &str,
) -> Result<ChatEventEnvelope, ChatEventLogError> {
    let stored: PersistedChatChange = serde_json::from_slice(bytes).map_err(|error| {
        ChatEventLogError::Storage(format!("chat change payload is not valid JSON: {error}"))
    })?;
    if stored.schema_version != CHAT_EVENT_SCHEMA_VERSION {
        return Err(ChatEventLogError::Storage(format!(
            "chat change uses unsupported schema version {}",
            stored.schema_version
        )));
    }
    let persisted = stored.event;
    if persisted.schema_version != CHAT_EVENT_SCHEMA_VERSION {
        return Err(ChatEventLogError::Storage(format!(
            "chat change event uses unsupported schema version {}",
            persisted.schema_version
        )));
    }
    validate_driver_event(&persisted.payload)?;
    if persisted.workspace_id != workspace_id
        || persisted.conversation_id.as_deref() != Some(conversation_id)
        || persisted.message_id != persisted.root_turn_id
        || persisted.stream_id
            != stream_id(workspace_id, Some(conversation_id), &persisted.root_turn_id)?
    {
        return Err(ChatEventLogError::Storage(
            "chat change identity does not match its stored address".to_string(),
        ));
    }
    let recomputed = change_content_hash(position, &persisted)?;
    if recomputed != stored.content_hash {
        return Err(ChatEventLogError::Storage(
            "chat change content hash does not match its payload".to_string(),
        ));
    }
    let expected_id = stable_event_id(&persisted.stream_id, position, &recomputed);
    if expected_id != change_id {
        return Err(ChatEventLogError::Storage(
            "chat change id does not match its position and content".to_string(),
        ));
    }
    // `change_kind` is the stored discriminator; it must agree with the payload
    // so a corrupted kind cannot be served as another entity.
    if chat_driver_event_kind(&persisted.payload) != change_kind {
        return Err(ChatEventLogError::Storage(format!(
            "chat change {change_id} stores kind {change_kind} for another payload"
        )));
    }
    Ok(ChatEventEnvelope {
        journal_generation: None,
        schema_version: persisted.schema_version,
        event_id: change_id.to_string(),
        content_hash: recomputed,
        sequence: position,
        stream_id: persisted.stream_id,
        workspace_id: persisted.workspace_id,
        conversation_id: persisted.conversation_id,
        root_turn_id: persisted.root_turn_id,
        turn_id: persisted.turn_id,
        message_id: persisted.message_id,
        timestamp: persisted.timestamp,
        payload: persisted.payload,
    })
}

#[derive(Serialize, Deserialize)]
struct TurnOriginalSource {
    content_id: String,
    change_id: String,
    change_kind: String,
    sequence: u64,
}
fn write_turn_from_original_change(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    write: &ChatTurnWrite<'_>,
    content: &str,
    event: &ChatEventEnvelope,
) -> Result<(), ChatEventLogError> {
    use echo_agent::sqlite::rusqlite::OptionalExtension as _;
    if write.expected_revision.is_some() {
        return Err(ChatEventLogError::InvalidIdentity(
            "original change turn admission is insert-only".into(),
        ));
    }
    let current: Option<(String, String, String)> = connection
        .prepare_cached(
            "SELECT workspace_id,conversation_id,root_turn_id
             FROM echo_agent_chat_turn WHERE turn_id=?1",
        )
        .and_then(|mut statement| {
            statement
                .query_row([write.turn_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()
        })
        .map_err(|error| storage_error("read turn admission header", error))?;
    if let Some((workspace, conversation, root)) = current {
        return if workspace == scope.workspace_id()
            && conversation == scope.conversation_id()
            && root == write.root_turn_id
        {
            Ok(())
        } else {
            Err(ChatEventLogError::InvalidIdentity(
                "chat turn does not belong to requested scope".into(),
            ))
        };
    }
    let now = Utc::now().to_rfc3339();
    connection.execute("INSERT INTO echo_agent_chat_turn(turn_id,workspace_id,conversation_id,conversation_epoch,root_turn_id,status,revision,payload_content_id,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)",echo_agent::sqlite::rusqlite::params![write.turn_id,scope.workspace_id(),scope.conversation_id(),echo_agent::sqlite::encode_sequence(scope.conversation_epoch()).to_vec(),write.root_turn_id,write.status,echo_agent::sqlite::encode_sequence(1).to_vec(),content,now]).map_err(|error|storage_error("admit original referenced turn",error))?;
    let id = format!("turn-source:{}", write.turn_id);
    write_control(
        connection,
        scope,
        &ChatControlWrite {
            control_id: &id,
            turn_id: Some(write.turn_id),
            control_kind: "turn_original_source",
            status: "current",
            payload: serde_json::to_value(TurnOriginalSource {
                content_id: content.into(),
                change_id: event.event_id.clone(),
                change_kind: chat_driver_event_kind(&event.payload).into(),
                sequence: event.sequence,
            })
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?,
            position: Some(event.sequence),
            expected_revision: None,
        },
    )?;
    Ok(())
}

fn write_turn(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    write: &ChatTurnWrite<'_>,
) -> Result<ChatTurnSnapshot, ChatEventLogError> {
    if write.turn_id.trim().is_empty()
        || write.root_turn_id.trim().is_empty()
        || write.status.trim().is_empty()
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "chat turn identity and status must not be empty".to_string(),
        ));
    }
    let payload_content_id =
        echo_agent::sqlite::put_json(connection, echo_agent::sqlite::CODEC_JSON, &write.payload)?;
    let now = Utc::now().to_rfc3339();
    match write.expected_revision {
        None => {
            if let Some(current) = read_turn(connection, write.turn_id)? {
                if current.workspace_id != scope.workspace_id()
                    || current.conversation_id != scope.conversation_id()
                {
                    return Err(ChatEventLogError::InvalidIdentity(
                        "chat turn does not belong to the requested scope".to_string(),
                    ));
                }
                return Ok(current);
            }
            connection
                .execute(
                    "INSERT INTO echo_agent_chat_turn
                     (turn_id, workspace_id, conversation_id, conversation_epoch, root_turn_id,
                      status, revision, payload_content_id, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                    echo_agent::sqlite::rusqlite::params![
                        write.turn_id,
                        scope.workspace_id(),
                        scope.conversation_id(),
                        echo_agent::sqlite::encode_sequence(scope.conversation_epoch()).to_vec(),
                        write.root_turn_id,
                        write.status,
                        echo_agent::sqlite::encode_sequence(1).to_vec(),
                        payload_content_id,
                        now,
                    ],
                )
                .map_err(|error| storage_error("insert chat turn", error))?;
            read_turn(connection, write.turn_id)?.ok_or_else(|| {
                ChatEventLogError::Storage(format!(
                    "chat turn {} disappeared after insert",
                    write.turn_id
                ))
            })
        }
        Some(expected) => {
            let current = read_turn(connection, write.turn_id)?.ok_or_else(|| {
                ChatEventLogError::StaleRevision {
                    identity: write.turn_id.to_string(),
                    expected,
                    actual: 0,
                }
            })?;
            if current.workspace_id != scope.workspace_id()
                || current.conversation_id != scope.conversation_id()
            {
                return Err(ChatEventLogError::InvalidIdentity(
                    "chat turn does not belong to the requested scope".to_string(),
                ));
            }
            if current.revision != expected {
                return Err(ChatEventLogError::StaleRevision {
                    identity: write.turn_id.to_string(),
                    expected,
                    actual: current.revision,
                });
            }
            let next = expected.checked_add(1).ok_or_else(|| {
                ChatEventLogError::Storage("chat turn revision overflowed u64".to_string())
            })?;
            let affected = connection
                .execute(
                    "UPDATE echo_agent_chat_turn
                     SET root_turn_id = ?3, status = ?4, revision = ?5,
                         payload_content_id = ?6, updated_at = ?7
                     WHERE turn_id = ?1 AND revision = ?2",
                    echo_agent::sqlite::rusqlite::params![
                        write.turn_id,
                        echo_agent::sqlite::encode_sequence(expected).to_vec(),
                        write.root_turn_id,
                        write.status,
                        echo_agent::sqlite::encode_sequence(next).to_vec(),
                        payload_content_id,
                        now,
                    ],
                )
                .map_err(|error| storage_error("update chat turn", error))?;
            if affected != 1 {
                let actual = read_turn(connection, write.turn_id)?
                    .map(|turn| turn.revision)
                    .unwrap_or(0);
                return Err(ChatEventLogError::StaleRevision {
                    identity: write.turn_id.to_string(),
                    expected,
                    actual,
                });
            }
            connection.execute("DELETE FROM echo_agent_chat_control WHERE workspace_id=?1 AND conversation_id=?2 AND control_id=?3",echo_agent::sqlite::rusqlite::params![scope.workspace_id(),scope.conversation_id(),format!("turn-source:{}",write.turn_id)]).map_err(|error|storage_error("retire turn source marker for explicit payload update",error))?;
            read_turn(connection, write.turn_id)?.ok_or_else(|| {
                ChatEventLogError::Storage(format!(
                    "chat turn {} disappeared after update",
                    write.turn_id
                ))
            })
        }
    }
}

/// Advance the stored status of a turn idempotently.
///
/// A terminal status is final: a late "running" fact from another owner must not
/// resurrect a completed/failed/cancelled turn. Only the turn's own conversation
/// may advance it.
fn apply_turn_status(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    turn_id: &str,
    status: &str,
) -> Result<(), ChatEventLogError> {
    if status.trim().is_empty() {
        return Ok(());
    }
    use echo_agent::sqlite::rusqlite::OptionalExtension as _;
    let current:Option<(String,String,String,Vec<u8>)>=connection.query_row("SELECT workspace_id,conversation_id,status,revision FROM echo_agent_chat_turn WHERE turn_id=?1",[turn_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).optional().map_err(|error|storage_error("read turn status header",error))?;
    let Some((workspace, conversation, current_status, revision)) = current else {
        return Ok(());
    };
    if workspace != scope.workspace_id() || conversation != scope.conversation_id() {
        return Err(ChatEventLogError::InvalidIdentity(
            "chat turn does not belong to requested scope".into(),
        ));
    }
    if current_status == status || turn_status_is_terminal(&current_status) {
        return Ok(());
    }
    let revision = decode_sequence_bytes(&revision)?;
    let next = revision
        .checked_add(1)
        .ok_or_else(|| ChatEventLogError::Storage("chat turn revision overflowed".into()))?;
    let affected = connection
        .execute(
            "UPDATE echo_agent_chat_turn
             SET status = ?3, revision = ?4, updated_at = ?5
             WHERE turn_id = ?1 AND revision = ?2",
            echo_agent::sqlite::rusqlite::params![
                turn_id,
                echo_agent::sqlite::encode_sequence(revision).to_vec(),
                status,
                echo_agent::sqlite::encode_sequence(next).to_vec(),
                Utc::now().to_rfc3339(),
            ],
        )
        .map_err(|error| storage_error("advance chat turn status", error))?;
    if affected != 1 {
        return Err(ChatEventLogError::StaleRevision {
            identity: turn_id.to_string(),
            expected: revision,
            actual: read_turn(connection, turn_id)?
                .map(|turn| turn.revision)
                .unwrap_or(0),
        });
    }
    Ok(())
}

/// Terminal turn statuses are final; nothing may move a turn out of them.
pub(crate) fn turn_status_is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled")
}

fn decode_turn(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    row: &echo_agent::sqlite::rusqlite::Row<'_>,
) -> Result<ChatTurnSnapshot, ChatEventLogError> {
    let turn_id: String = row
        .get(0)
        .map_err(|error| storage_error("read turn id", error))?;
    let workspace_id: String = row
        .get(1)
        .map_err(|error| storage_error("read turn workspace", error))?;
    let conversation_id: String = row
        .get(2)
        .map_err(|error| storage_error("read turn conversation", error))?;
    let conversation_epoch: Vec<u8> = row
        .get(3)
        .map_err(|error| storage_error("read turn epoch", error))?;
    let root_turn_id: String = row
        .get(4)
        .map_err(|error| storage_error("read turn root", error))?;
    let status: String = row
        .get(5)
        .map_err(|error| storage_error("read turn status", error))?;
    let revision: Vec<u8> = row
        .get(6)
        .map_err(|error| storage_error("read turn revision", error))?;
    let payload_content_id: String = row
        .get(7)
        .map_err(|error| storage_error("read turn payload ref", error))?;
    let created_at: String = row
        .get(8)
        .map_err(|error| storage_error("read turn created_at", error))?;
    let updated_at: String = row
        .get(9)
        .map_err(|error| storage_error("read turn updated_at", error))?;
    let bytes = read_content(connection, &payload_content_id)?;
    let payload = if let Some(marker) = read_control(
        connection,
        &chat_event_scope(&workspace_id, &conversation_id),
        &format!("turn-source:{turn_id}"),
    )? {
        let source: TurnOriginalSource = serde_json::from_value(marker.payload)
            .map_err(|error| storage_error("decode original turn source marker", error))?;
        if marker.control_kind != "turn_original_source" || source.content_id != payload_content_id
        {
            return Err(ChatEventLogError::Storage(
                "turn original source reference mismatch".into(),
            ));
        }
        let bytes = native_source_refs::read_source(connection, &payload_content_id)?;
        let event = decode_change(
            &source.change_id,
            source.sequence,
            &source.change_kind,
            &bytes,
            &workspace_id,
            &conversation_id,
        )?;
        serde_json::to_value(event.payload)
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?
    } else {
        decode_json(&bytes, "turn payload")?
    };
    Ok(ChatTurnSnapshot {
        turn_id,
        workspace_id,
        conversation_id,
        conversation_epoch: decode_sequence_bytes(&conversation_epoch)?,
        root_turn_id,
        status,
        revision: decode_sequence_bytes(&revision)?,
        payload,
        created_at,
        updated_at,
    })
}

fn read_turn(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    turn_id: &str,
) -> Result<Option<ChatTurnSnapshot>, ChatEventLogError> {
    let mut statement = connection
        .prepare(
            "SELECT turn_id, workspace_id, conversation_id, conversation_epoch, root_turn_id,
                    status, revision, payload_content_id, created_at, updated_at
             FROM echo_agent_chat_turn WHERE turn_id = ?1",
        )
        .map_err(|error| storage_error("prepare turn read", error))?;
    let mut rows = statement
        .query(echo_agent::sqlite::rusqlite::params![turn_id])
        .map_err(|error| storage_error("query turn", error))?;
    match rows
        .next()
        .map_err(|error| storage_error("read turn row", error))?
    {
        Some(row) => decode_turn(connection, row).map(Some),
        None => Ok(None),
    }
}

fn write_usage_fact(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    turn_id: &str,
    fact: &ChatUsageFact,
    position: u64,
) -> Result<(), ChatEventLogError> {
    if fact.attempt_key.trim().is_empty() {
        return Err(ChatEventLogError::InvalidIdentity(
            "chat usage attempt key must not be empty".to_string(),
        ));
    }
    write_usage(
        connection,
        turn_id,
        &ChatUsageWrite {
            usage_id: format!("{}@{position}", fact.attempt_key),
            payload: fact.payload.clone(),
        },
    )
}

fn write_usage(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    turn_id: &str,
    usage: &ChatUsageWrite,
) -> Result<(), ChatEventLogError> {
    if usage.usage_id.trim().is_empty() {
        return Err(ChatEventLogError::InvalidIdentity(
            "chat usage id must not be empty".to_string(),
        ));
    }
    let payload_content_id =
        echo_agent::sqlite::put_json(connection, echo_agent::sqlite::CODEC_JSON, &usage.payload)?;
    if let Some(existing) = read_usage_content_id(connection, turn_id, &usage.usage_id)? {
        let stored = read_content(connection, &existing)?;
        let requested = read_content(connection, &payload_content_id)?;
        return if stored == requested {
            Ok(())
        } else {
            Err(ChatEventLogError::Storage(format!(
                "chat usage {} of turn {turn_id} was already stored with another payload",
                usage.usage_id
            )))
        };
    }
    connection
        .execute(
            "INSERT INTO echo_agent_chat_usage (turn_id, usage_id, payload_content_id)
             VALUES (?1, ?2, ?3)",
            echo_agent::sqlite::rusqlite::params![turn_id, usage.usage_id, payload_content_id],
        )
        .map_err(|error| storage_error("insert chat usage", error))?;
    Ok(())
}

fn read_usage_content_id(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    turn_id: &str,
    usage_id: &str,
) -> Result<Option<String>, ChatEventLogError> {
    let mut statement = connection
        .prepare(
            "SELECT payload_content_id FROM echo_agent_chat_usage
             WHERE turn_id = ?1 AND usage_id = ?2",
        )
        .map_err(|error| storage_error("prepare usage read", error))?;
    let mut rows = statement
        .query(echo_agent::sqlite::rusqlite::params![turn_id, usage_id])
        .map_err(|error| storage_error("query usage", error))?;
    match rows
        .next()
        .map_err(|error| storage_error("read usage row", error))?
    {
        Some(row) => {
            Ok(Some(row.get(0).map_err(|error| {
                storage_error("read usage payload ref", error)
            })?))
        }
        None => Ok(None),
    }
}

fn write_control(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    write: &ChatControlWrite<'_>,
) -> Result<ChatControlSnapshot, ChatEventLogError> {
    if write.control_id.trim().is_empty()
        || write.control_kind.trim().is_empty()
        || write.status.trim().is_empty()
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "chat control identity, kind and status must not be empty".to_string(),
        ));
    }
    let payload_content_id =
        echo_agent::sqlite::put_json(connection, echo_agent::sqlite::CODEC_JSON, &write.payload)?;
    let position = write
        .position
        .map(|position| echo_agent::sqlite::encode_sequence(position).to_vec());
    // `turn_id` is a nullable convenience link: queued input may be admitted before
    // its turn row exists, and the authoritative turn reference stays in the
    // payload. Referencing a turn that was never materialised would be a foreign
    // key violation, so the column only carries an existing turn.
    let turn_id = match write.turn_id {
        Some(turn) if turn_exists(connection, turn)? => Some(turn),
        _ => None,
    };
    match write.expected_revision {
        None => {
            if let Some(current) = read_control(connection, scope, write.control_id)? {
                // The queue position is store-owned: a retried enqueue keeps the
                // position it was first given instead of shifting the queue.
                return if current.control_kind == write.control_kind
                    && current.status == write.status
                    && current.payload == write.payload
                    && current.turn_id.as_deref() == turn_id
                {
                    Ok(current)
                } else {
                    Err(ChatEventLogError::Storage(format!(
                        "chat control {} already exists with another current state",
                        write.control_id
                    )))
                };
            }
            connection
                .execute(
                    "INSERT INTO echo_agent_chat_control
                     (control_id, workspace_id, conversation_id, turn_id, control_kind,
                      status, revision, position, payload_content_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    echo_agent::sqlite::rusqlite::params![
                        write.control_id,
                        scope.workspace_id(),
                        scope.conversation_id(),
                        turn_id,
                        write.control_kind,
                        write.status,
                        echo_agent::sqlite::encode_sequence(1).to_vec(),
                        position,
                        payload_content_id,
                    ],
                )
                .map_err(|error| storage_error("insert chat control", error))?;
            read_control(connection, scope, write.control_id)?.ok_or_else(|| {
                ChatEventLogError::Storage(format!(
                    "chat control {} disappeared after insert",
                    write.control_id
                ))
            })
        }
        Some(expected) => {
            let current = read_control(connection, scope, write.control_id)?.ok_or_else(|| {
                ChatEventLogError::StaleRevision {
                    identity: write.control_id.to_string(),
                    expected,
                    actual: 0,
                }
            })?;
            if current.workspace_id != scope.workspace_id()
                || current.conversation_id != scope.conversation_id()
            {
                return Err(ChatEventLogError::InvalidIdentity(
                    "chat control does not belong to the requested scope".to_string(),
                ));
            }
            if current.revision != expected {
                return Err(ChatEventLogError::StaleRevision {
                    identity: write.control_id.to_string(),
                    expected,
                    actual: current.revision,
                });
            }
            let next = expected.checked_add(1).ok_or_else(|| {
                ChatEventLogError::Storage("chat control revision overflowed u64".to_string())
            })?;
            let affected = connection
                .execute(
                    "UPDATE echo_agent_chat_control
                     SET turn_id = ?3, control_kind = ?4, status = ?5, revision = ?6,
                         position = ?7, payload_content_id = ?8
                     WHERE control_id = ?1 AND revision = ?2
                       AND workspace_id = ?9 AND conversation_id = ?10",
                    echo_agent::sqlite::rusqlite::params![
                        write.control_id,
                        echo_agent::sqlite::encode_sequence(expected).to_vec(),
                        turn_id,
                        write.control_kind,
                        write.status,
                        echo_agent::sqlite::encode_sequence(next).to_vec(),
                        position,
                        payload_content_id,
                        scope.workspace_id(),
                        scope.conversation_id(),
                    ],
                )
                .map_err(|error| storage_error("update chat control", error))?;
            if affected != 1 {
                let actual = read_control(connection, scope, write.control_id)?
                    .map(|control| control.revision)
                    .unwrap_or(0);
                return Err(ChatEventLogError::StaleRevision {
                    identity: write.control_id.to_string(),
                    expected,
                    actual,
                });
            }
            read_control(connection, scope, write.control_id)?.ok_or_else(|| {
                ChatEventLogError::Storage(format!(
                    "chat control {} disappeared after update",
                    write.control_id
                ))
            })
        }
    }
}

fn decode_control(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    row: &echo_agent::sqlite::rusqlite::Row<'_>,
) -> Result<ChatControlSnapshot, ChatEventLogError> {
    let control_id: String = row
        .get(0)
        .map_err(|error| storage_error("read control id", error))?;
    let workspace_id: String = row
        .get(1)
        .map_err(|error| storage_error("read control workspace", error))?;
    let conversation_id: String = row
        .get(2)
        .map_err(|error| storage_error("read control conversation", error))?;
    let turn_id: Option<String> = row
        .get(3)
        .map_err(|error| storage_error("read control turn", error))?;
    let control_kind: String = row
        .get(4)
        .map_err(|error| storage_error("read control kind", error))?;
    let status: String = row
        .get(5)
        .map_err(|error| storage_error("read control status", error))?;
    let revision: Vec<u8> = row
        .get(6)
        .map_err(|error| storage_error("read control revision", error))?;
    let position: Option<Vec<u8>> = row
        .get(7)
        .map_err(|error| storage_error("read control position", error))?;
    let payload_content_id: String = row
        .get(8)
        .map_err(|error| storage_error("read control payload ref", error))?;
    let bytes = read_content(connection, &payload_content_id)?;
    Ok(ChatControlSnapshot {
        control_id,
        workspace_id,
        conversation_id,
        turn_id,
        control_kind,
        status,
        revision: decode_sequence_bytes(&revision)?,
        position: position.as_deref().map(decode_sequence_bytes).transpose()?,
        payload: decode_json(&bytes, "control payload")?,
    })
}

/// Does one current turn row exist? Used to keep the nullable control link valid.
fn turn_exists(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    turn_id: &str,
) -> Result<bool, ChatEventLogError> {
    let mut statement = connection
        .prepare("SELECT 1 FROM echo_agent_chat_turn WHERE turn_id = ?1")
        .map_err(|error| storage_error("prepare turn existence", error))?;
    let mut rows = statement
        .query(echo_agent::sqlite::rusqlite::params![turn_id])
        .map_err(|error| storage_error("query turn existence", error))?;
    Ok(rows
        .next()
        .map_err(|error| storage_error("read turn existence", error))?
        .is_some())
}

fn read_control(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    control_id: &str,
) -> Result<Option<ChatControlSnapshot>, ChatEventLogError> {
    let mut statement = connection
        .prepare_cached(
            "SELECT control_id, workspace_id, conversation_id, turn_id, control_kind,
                    status, revision, position, payload_content_id
             FROM echo_agent_chat_control
             WHERE workspace_id = ?1 AND conversation_id = ?2 AND control_id = ?3",
        )
        .map_err(|error| storage_error("prepare control read", error))?;
    let mut rows = statement
        .query(echo_agent::sqlite::rusqlite::params![
            scope.workspace_id(),
            scope.conversation_id(),
            control_id
        ])
        .map_err(|error| storage_error("query control", error))?;
    match rows
        .next()
        .map_err(|error| storage_error("read control row", error))?
    {
        Some(row) => decode_control(connection, row).map(Some),
        None => Ok(None),
    }
}

fn write_publication(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    write: &ChatPublicationWrite<'_>,
) -> Result<ChatPublicationSnapshot, ChatEventLogError> {
    if write.publication_key.trim().is_empty() {
        return Err(ChatEventLogError::InvalidIdentity(
            "chat publication key must not be empty".to_string(),
        ));
    }
    let source_content_id =
        echo_agent::sqlite::put_json(connection, echo_agent::sqlite::CODEC_JSON, &write.source)?;
    // `Absent` must not carry an empty body: explicit empty is a real array.
    let selection_content_id = if write.selection.present() {
        Some(echo_agent::sqlite::put_json(
            connection,
            echo_agent::sqlite::CODEC_JSON,
            &write.selection.rows(),
        )?)
    } else {
        None
    };
    let present = i64::from(write.selection.present());
    match write.expected_revision {
        None => {
            if let Some(current) = read_publication(connection, scope, write.publication_key)? {
                return if current.source == write.source
                    && current.selection == write.selection
                    && current.turn_id.as_deref() == write.turn_id
                {
                    Ok(current)
                } else {
                    Err(ChatEventLogError::Storage(format!(
                        "chat publication {} already exists with another current state",
                        write.publication_key
                    )))
                };
            }
            connection
                .execute(
                    "INSERT INTO echo_agent_chat_publication
                     (publication_key, workspace_id, conversation_id, turn_id, source_content_id,
                      selection_present, selection_content_id, revision)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    echo_agent::sqlite::rusqlite::params![
                        write.publication_key,
                        scope.workspace_id(),
                        scope.conversation_id(),
                        write.turn_id,
                        source_content_id,
                        present,
                        selection_content_id,
                        echo_agent::sqlite::encode_sequence(1).to_vec(),
                    ],
                )
                .map_err(|error| storage_error("insert chat publication", error))?;
            read_publication(connection, scope, write.publication_key)?.ok_or_else(|| {
                ChatEventLogError::Storage(format!(
                    "chat publication {} disappeared after insert",
                    write.publication_key
                ))
            })
        }
        Some(expected) => {
            let current =
                read_publication(connection, scope, write.publication_key)?.ok_or_else(|| {
                    ChatEventLogError::StaleRevision {
                        identity: write.publication_key.to_string(),
                        expected,
                        actual: 0,
                    }
                })?;
            if current.revision != expected {
                return Err(ChatEventLogError::StaleRevision {
                    identity: write.publication_key.to_string(),
                    expected,
                    actual: current.revision,
                });
            }
            let next = expected.checked_add(1).ok_or_else(|| {
                ChatEventLogError::Storage("chat publication revision overflowed u64".to_string())
            })?;
            let affected = connection
                .execute(
                    "UPDATE echo_agent_chat_publication
                     SET turn_id = ?3, source_content_id = ?4, selection_present = ?5,
                         selection_content_id = ?6, revision = ?7
                     WHERE publication_key = ?1 AND revision = ?2
                       AND workspace_id = ?8 AND conversation_id = ?9",
                    echo_agent::sqlite::rusqlite::params![
                        write.publication_key,
                        echo_agent::sqlite::encode_sequence(expected).to_vec(),
                        write.turn_id,
                        source_content_id,
                        present,
                        selection_content_id,
                        echo_agent::sqlite::encode_sequence(next).to_vec(),
                        scope.workspace_id(),
                        scope.conversation_id(),
                    ],
                )
                .map_err(|error| storage_error("update chat publication", error))?;
            if affected != 1 {
                let actual = read_publication(connection, scope, write.publication_key)?
                    .map(|publication| publication.revision)
                    .unwrap_or(0);
                return Err(ChatEventLogError::StaleRevision {
                    identity: write.publication_key.to_string(),
                    expected,
                    actual,
                });
            }
            read_publication(connection, scope, write.publication_key)?.ok_or_else(|| {
                ChatEventLogError::Storage(format!(
                    "chat publication {} disappeared after update",
                    write.publication_key
                ))
            })
        }
    }
}

fn decode_publication(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    row: &echo_agent::sqlite::rusqlite::Row<'_>,
) -> Result<ChatPublicationSnapshot, ChatEventLogError> {
    let publication_key: String = row
        .get(0)
        .map_err(|error| storage_error("read publication key", error))?;
    let workspace_id: String = row
        .get(1)
        .map_err(|error| storage_error("read publication workspace", error))?;
    let conversation_id: String = row
        .get(2)
        .map_err(|error| storage_error("read publication conversation", error))?;
    let turn_id: Option<String> = row
        .get(3)
        .map_err(|error| storage_error("read publication turn", error))?;
    let source_content_id: String = row
        .get(4)
        .map_err(|error| storage_error("read publication source ref", error))?;
    let selection_present: i64 = row
        .get(5)
        .map_err(|error| storage_error("read publication selection flag", error))?;
    let selection_content_id: Option<String> = row
        .get(6)
        .map_err(|error| storage_error("read publication selection ref", error))?;
    let revision: Vec<u8> = row
        .get(7)
        .map_err(|error| storage_error("read publication revision", error))?;
    let source_bytes = read_content(connection, &source_content_id)?;
    let selection = match selection_present {
        0 => {
            if selection_content_id.is_some() {
                return Err(ChatEventLogError::Storage(format!(
                    "chat publication {publication_key} has a selection body without being present"
                )));
            }
            ChatPublicationSelection::Absent
        }
        1 => {
            let content_id = selection_content_id.clone().ok_or_else(|| {
                ChatEventLogError::Storage(format!(
                    "chat publication {publication_key} is present without a selection body"
                ))
            })?;
            let bytes = read_content(connection, &content_id)?;
            let rows: Vec<serde_json::Value> = serde_json::from_slice(&bytes).map_err(|error| {
                ChatEventLogError::Storage(format!(
                    "chat publication {publication_key} selection is not an array: {error}"
                ))
            })?;
            ChatPublicationSelection::Selected(rows)
        }
        other => {
            return Err(ChatEventLogError::Storage(format!(
                "chat publication {publication_key} has an invalid selection flag {other}"
            )));
        }
    };
    Ok(ChatPublicationSnapshot {
        publication_key,
        workspace_id,
        conversation_id,
        turn_id,
        source: decode_json(&source_bytes, "publication source")?,
        selection,
        revision: decode_sequence_bytes(&revision)?,
        source_content_id,
        selection_content_id,
    })
}

fn read_publication(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    publication_key: &str,
) -> Result<Option<ChatPublicationSnapshot>, ChatEventLogError> {
    let mut statement = connection
        .prepare(
            "SELECT publication_key, workspace_id, conversation_id, turn_id,
                    source_content_id, selection_present, selection_content_id, revision
             FROM echo_agent_chat_publication
             WHERE workspace_id = ?1 AND conversation_id = ?2 AND publication_key = ?3",
        )
        .map_err(|error| storage_error("prepare publication read", error))?;
    let mut rows = statement
        .query(echo_agent::sqlite::rusqlite::params![
            scope.workspace_id(),
            scope.conversation_id(),
            publication_key
        ])
        .map_err(|error| storage_error("query publication", error))?;
    match rows
        .next()
        .map_err(|error| storage_error("read publication row", error))?
    {
        Some(row) => decode_publication(connection, row).map(Some),
        None => Ok(None),
    }
}

/// Stable discriminator for the stored change/control entity.
pub(crate) fn chat_driver_event_kind(event: &ChatDriverEvent) -> &'static str {
    match event {
        ChatDriverEvent::Agent(_) => "agent",
        ChatDriverEvent::Execution(_) => "execution",
        ChatDriverEvent::TurnStatus { .. } => "turn_status",
        ChatDriverEvent::ExecutionPath { .. } => "execution_path",
        ChatDriverEvent::TurnConfiguration { .. } => "turn_configuration",
        ChatDriverEvent::Interrupt { .. } => "interrupt",
        ChatDriverEvent::InputLifecycle(_) => "input_lifecycle",
        ChatDriverEvent::WeixinControlDelivery(_) => "weixin_control_delivery",
        ChatDriverEvent::ChannelDelivery(_) => "channel_delivery",
        ChatDriverEvent::ApprovalRequest { .. } => "approval_request",
        ChatDriverEvent::InputRequest { .. } => "input_request",
        ChatDriverEvent::SelectionRequest { .. } => "selection_request",
        ChatDriverEvent::HitlRequestReleased { .. } => "hitl_request_released",
        ChatDriverEvent::ContextCompressed { .. } => "context_compressed",
        ChatDriverEvent::ExtensionReceipt(_) => "extension_receipt",
        ChatDriverEvent::CommandCellStarted { .. } => "command_cell_started",
        ChatDriverEvent::CommandCellSettled { .. } => "command_cell_settled",
        ChatDriverEvent::CommandCellWatchReady { .. } => "command_cell_watch_ready",
        ChatDriverEvent::CommandCellWatchDeliveryStarted { .. } => {
            "command_cell_watch_delivery_started"
        }
        ChatDriverEvent::CommandCellWatchAcknowledged { .. } => "command_cell_watch_acknowledged",
    }
}

/// Control kinds owned by the chat lane. Other business domains keep their own.
pub(crate) const CHAT_CONTROL_QUEUED_INPUT: &str = "queued_input";
pub(crate) const CHAT_CONTROL_HITL: &str = "hitl";
pub(crate) const CHAT_CONTROL_COMMAND_WATCH: &str = "command_watch";
pub(crate) const CHAT_CONTROL_COMMAND_CELL: &str = "command_cell";
pub(crate) const CHAT_CONTROL_INPUT_QUEUE: &str = "input_queue";
pub(crate) const CHAT_CONTROL_CHANNEL_DELIVERY: &str = "channel_delivery";
#[cfg(test)]
pub(crate) const CHAT_CONTROL_NATIVE_CHECKPOINT: &str = "native_checkpoint";
const CHAT_CONTROL_FACT_RECEIPT: &str = "command_fact";

pub(crate) fn visit_snapshot_command_cells(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    mut visit: impl FnMut(&crate::tasks::task_runtime::types::BackgroundCellState) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut statement = connection.prepare(
        "SELECT control_id, workspace_id, conversation_id, turn_id, control_kind,
                status, revision, position, payload_content_id
         FROM echo_agent_chat_control
         WHERE control_kind = ?1",
    )?;
    let mut rows = statement.query([CHAT_CONTROL_COMMAND_CELL])?;
    while let Some(row) = rows.next()? {
        let control = decode_control(connection, row)?;
        let stored: PersistedCommandCell = serde_json::from_value(control.payload)?;
        let expected_status = if stored.cell.is_active() {
            "active"
        } else {
            "settled"
        };
        anyhow::ensure!(
            stored.cell.cell_id == control.control_id && control.status == expected_status,
            "snapshot command cell disagrees with its control row"
        );
        if !stored.cell.is_active() {
            visit(&stored.cell)?;
        }
    }
    let mut statement = connection.prepare(
        "SELECT control_id, workspace_id, conversation_id, turn_id, control_kind,
                status, revision, position, payload_content_id
         FROM echo_agent_chat_control
         WHERE control_kind = ?1 AND status = 'ready'",
    )?;
    let mut rows = statement.query([CHAT_CONTROL_COMMAND_WATCH])?;
    while let Some(row) = rows.next()? {
        let control = decode_control(connection, row)?;
        let PersistedCommandWatch::Ready { result } = serde_json::from_value(control.payload)?
        else {
            anyhow::bail!("snapshot command watch disagrees with its ready control row");
        };
        anyhow::ensure!(
            command_cell_watch_receipt_key(&result.receipt) == control.control_id
                && result.receipt.workspace_id == control.workspace_id
                && result.receipt.conversation_id == control.conversation_id
                && result.receipt.cell_id == result.cell.cell_id
                && !result.cell.is_active(),
            "snapshot command watch disagrees with its ready control row"
        );
        visit(&result.cell)?;
    }
    Ok(())
}

/// Read one change range inside the caller's snapshot.
///
/// `through_position = None` keeps the old unbounded read. A `Some(through)`
/// read never returns a change after that position, so a replay snapshot cannot
/// leak a concurrently appended tail past its reported head.
fn read_changes_in_range(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    workspace_id: &str,
    conversation_id: &str,
    after_position: u64,
    through_position: Option<u64>,
    limit: usize,
) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
    if through_position.is_some_and(|through| after_position >= through) {
        return Ok(Vec::new());
    }
    let after = echo_agent::sqlite::encode_sequence(after_position).to_vec();
    let through =
        through_position.map(|position| echo_agent::sqlite::encode_sequence(position).to_vec());
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = {
        let mut statement = connection
            .prepare(
                "SELECT change_id, position, change_kind, payload_content_id
                     FROM echo_agent_chat_change
                     WHERE workspace_id = ?1 AND conversation_id = ?2 AND position > ?3
                       AND (?5 IS NULL OR position <= ?5)
                     ORDER BY position ASC LIMIT ?4",
            )
            .map_err(|error| storage_error("prepare change read", error))?;
        let mut rows = statement
            .query(echo_agent::sqlite::rusqlite::params![
                workspace_id,
                conversation_id,
                after,
                limit,
                through
            ])
            .map_err(|error| storage_error("query changes", error))?;
        let mut collected = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| storage_error("read change row", error))?
        {
            let change_id: String = row
                .get(0)
                .map_err(|error| storage_error("read change id", error))?;
            let position: Vec<u8> = row
                .get(1)
                .map_err(|error| storage_error("read change position", error))?;
            let change_kind: String = row
                .get(2)
                .map_err(|error| storage_error("read change kind", error))?;
            let payload_content_id: String = row
                .get(3)
                .map_err(|error| storage_error("read change payload ref", error))?;
            let position = echo_agent::sqlite::decode_sequence(&position)?;
            let bytes = native_source_refs::read_source(connection, &payload_content_id)?;
            collected.push((change_id, position, change_kind, bytes));
        }
        collected
    };
    let generation =
        read_chat_generation(connection, &chat_event_scope(workspace_id, conversation_id))?
            .map(|generation| generation.as_str().to_owned());
    let mut events = Vec::with_capacity(rows.len());
    for (change_id, position, change_kind, bytes) in rows {
        let mut event = decode_change(
            &change_id,
            position,
            &change_kind,
            &bytes,
            workspace_id,
            conversation_id,
        )?;
        event.journal_generation = generation.clone();
        events.push(event);
    }
    Ok(events)
}

/// Read the change boundary of one conversation from the caller's snapshot.
fn read_change_snapshot_in(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    workspace_id: &str,
    conversation_id: &str,
) -> Result<ChatChangeSnapshot, ChatEventLogError> {
    let scope = chat_event_scope(workspace_id, conversation_id);
    let head = current_chat_position(connection, &scope)?;
    let retained_floor = read_position(
        connection,
        "SELECT position FROM echo_agent_chat_change
         WHERE workspace_id = ?1 AND conversation_id = ?2
         ORDER BY position ASC LIMIT 1",
        workspace_id,
        conversation_id,
    )?;
    let identity = read_chat_generation(connection, &scope)?;
    Ok(ChatChangeSnapshot {
        identity,
        head,
        retained_floor,
    })
}

#[cfg(test)]
mod range_snapshot_tests {
    use super::*;

    const WORKSPACE: &str = "snapshot-workspace";
    const CONVERSATION: &str = "snapshot-conversation";
    const TURN: &str = "snapshot-turn";

    fn append_status(log: &ChatEventLog) -> Result<ChatEventEnvelope, String> {
        log.append(
            WORKSPACE,
            Some(CONVERSATION),
            TURN,
            ChatDriverEvent::TurnStatus {
                status: "running".to_string(),
            },
        )
        .map_err(|error| error.to_string())
    }

    #[test]
    fn replay_window_reports_frozen_head_and_uses_it_as_upper_bound() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for _ in 0..5 {
            append_status(&log)?;
        }
        let store = log.store.get().map_err(|error| error.to_string())?;
        let window = store
            .replay_window(WORKSPACE, CONVERSATION, 0, 2)
            .map_err(|error| error.to_string())?;
        assert_eq!(window.latest_cursor, 5);
        assert_eq!(window.retained_earliest_cursor, Some(1));
        assert_eq!(window.returned_earliest_cursor, Some(4));
        assert!(window.truncated, "the read is capped at the replay budget");
        assert!(
            window
                .events
                .iter()
                .all(|event| event.sequence <= window.latest_cursor),
            "a replay snapshot must never serve an event past its reported head"
        );
        assert_eq!(
            window
                .events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert!(
            window.journal_identity.is_some(),
            "the window carries the scope generation it was read under"
        );

        // An absent scope reports an empty window without inventing a generation.
        let empty = store
            .replay_window(WORKSPACE, "snapshot-absent", 0, 10)
            .map_err(|error| error.to_string())?;
        assert_eq!(empty.latest_cursor, 0);
        assert!(empty.events.is_empty());
        assert!(!empty.truncated);
        assert!(empty.journal_identity.is_none());
        Ok(())
    }

    #[test]
    fn change_snapshot_matches_head_floor_and_generation_after_prune() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for _ in 0..5 {
            append_status(&log)?;
        }
        let store = log.store.get().map_err(|error| error.to_string())?;
        let snapshot = store
            .change_snapshot(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?;
        assert_eq!(snapshot.head, 5);
        assert_eq!(snapshot.retained_floor, Some(1));
        assert_eq!(
            snapshot.head,
            store
                .latest_change_position(WORKSPACE, CONVERSATION)
                .map_err(|error| error.to_string())?
        );
        assert_eq!(
            snapshot.retained_floor,
            store
                .earliest_change_position(WORKSPACE, CONVERSATION)
                .map_err(|error| error.to_string())?
        );
        let identity = snapshot
            .identity
            .clone()
            .ok_or("snapshot identity missing")?;

        store
            .prune_conversation_retention(WORKSPACE, CONVERSATION, 2, 0)
            .map_err(|error| error.to_string())?;
        let pruned = store
            .change_snapshot(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?;
        assert_eq!(pruned.head, 5, "pruning must not move the coverage head");
        assert_eq!(pruned.retained_floor, Some(4));
        assert_eq!(pruned.identity, Some(identity));
        let window = store
            .replay_window(WORKSPACE, CONVERSATION, 0, 10)
            .map_err(|error| error.to_string())?;
        assert_eq!(window.retained_earliest_cursor, Some(4));
        assert_eq!(window.returned_earliest_cursor, Some(4));
        assert_eq!(window.latest_cursor, 5);
        assert!(
            window.truncated,
            "reading from cursor 0 crosses the new floor"
        );
        Ok(())
    }

    #[test]
    fn bounded_change_read_never_crosses_through_position() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for _ in 0..5 {
            append_status(&log)?;
        }
        let database = log
            .store
            .get()
            .map_err(|error| error.to_string())?
            .database()
            .clone();
        let seqs = read_business(&database, |connection| {
            let events =
                read_changes_in_range(connection, WORKSPACE, CONVERSATION, 0, Some(3), 10)?;
            Ok(events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>())
        })
        .map_err(|error| error.to_string())?;
        assert_eq!(seqs, vec![1, 2, 3], "through bound bounds the SQL range");
        let none = read_business(&database, |connection| {
            let events =
                read_changes_in_range(connection, WORKSPACE, CONVERSATION, 3, Some(3), 10)?;
            Ok(events.len())
        })
        .map_err(|error| error.to_string())?;
        assert_eq!(none, 0);
        // The legacy unbounded helper keeps its old behaviour.
        let store = log.store.get().map_err(|error| error.to_string())?;
        assert_eq!(
            store
                .read_changes(WORKSPACE, CONVERSATION, 0, 10)
                .map_err(|error| error.to_string())?
                .len(),
            5
        );
        Ok(())
    }

    #[test]
    fn replay_cursor_does_not_bind_generation_after_delete_recreate() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for _ in 0..2 {
            append_status(&log)?;
        }
        let store = log.store.get().map_err(|error| error.to_string())?;
        let first = store
            .replay_window(WORKSPACE, CONVERSATION, 0, 10)
            .map_err(|error| error.to_string())?;
        let first_identity = first
            .journal_identity
            .clone()
            .ok_or("first identity missing")?;
        log.remove_conversation(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?;
        for _ in 0..2 {
            append_status(&log)?;
        }
        let second = store
            .replay_window(WORKSPACE, CONVERSATION, 0, 10)
            .map_err(|error| error.to_string())?;
        let second_identity = second
            .journal_identity
            .clone()
            .ok_or("second identity missing")?;
        assert_ne!(
            first_identity, second_identity,
            "delete + recreate starts a new chat scope generation"
        );
        assert_eq!(second.latest_cursor, 2, "positions restart at 1");
        let rebound = log
            .replay_for_generation(
                WORKSPACE,
                Some(CONVERSATION),
                TURN,
                2,
                Some(first_identity.as_str()),
            )
            .map_err(|error| error.to_string())?;
        assert!(rebound.cursor_reset);
        assert_eq!(
            rebound
                .events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            rebound.journal_generation.as_deref(),
            Some(second_identity.as_str())
        );
        assert!(
            rebound
                .events
                .iter()
                .all(|event| event.journal_generation == rebound.journal_generation)
        );
        let same = log
            .replay_for_generation(
                WORKSPACE,
                Some(CONVERSATION),
                TURN,
                1,
                Some(second_identity.as_str()),
            )
            .map_err(|error| error.to_string())?;
        assert!(!same.cursor_reset);
        assert_eq!(same.events.len(), 1);

        // The old numeric cursor (1) is indistinguishable from a cursor of the
        // new generation: replay reads the replacement event at position 2.
        let replay = log
            .replay(WORKSPACE, Some(CONVERSATION), TURN, 1)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            replay
                .events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![2]
        );
        Ok(())
    }

    #[test]
    fn replay_rejects_change_rows_beyond_the_authoritative_head() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        for _ in 0..2 {
            append_status(&log)?;
        }
        let store = log.store.get().map_err(|error| error.to_string())?;
        let database = store.database().clone();
        // Move the last row to a position past the coverage head. A bounded
        // replay would skip this row entirely (the old unbounded replay decoded
        // it), so the head/tail consistency guard must reject it.
        write_business(&database, |transaction| {
            let changed = transaction
                .execute(
                    "UPDATE echo_agent_chat_change SET position = ?1
                     WHERE workspace_id = ?2 AND conversation_id = ?3 AND position = ?4",
                    echo_agent::sqlite::rusqlite::params![
                        echo_agent::sqlite::encode_sequence(3).to_vec(),
                        WORKSPACE,
                        CONVERSATION,
                        echo_agent::sqlite::encode_sequence(2).to_vec(),
                    ],
                )
                .map_err(|error| storage_error("move a chat change row past its head", error))?;
            assert_eq!(changed, 1);
            Ok(())
        })
        .map_err(|error| error.to_string())?;
        let replay = log.replay(WORKSPACE, Some(CONVERSATION), TURN, 0);
        assert!(
            matches!(&replay, Err(ChatEventLogError::Storage(_))),
            "a change row beyond the authoritative head must be rejected, not skipped"
        );
        let window = store.replay_window(WORKSPACE, CONVERSATION, 0, 10);
        assert!(
            window.is_err(),
            "the window read must reject the same inconsistent tail"
        );
        Ok(())
    }
}
