//! Read-only content-root and nested-reference inventory for Echo SQLite format 12.
//!
//! This module never writes, never deletes and exposes no retention action. It
//! walks the application content pool and the contracted reference sites inside
//! one read-only transaction, decodes known codecs by site, and reports
//! `live / pinned / candidate / unknown` sets plus stable reason codes.
//!
//! Two independent traversals of the same frozen snapshot are compared. Any
//! decode failure, unknown codec/shape, missing target, codec mismatch, missing
//! pin, or scan disagreement blocks candidate eligibility: `candidate` is empty
//! and everything not proven live is reported as `unknown` ("retain").
//!
//! The module is deliberately app-side. Framework code (`08c`) only supplies a
//! generic verified snapshot traversal; application table names and codec wire
//! shapes are owned here. The framework VerifiedSnapshot and ContentVisitor
//! traverse the same caller-owned transaction. Application decoders retain
//! classification and comparison ownership.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use echo_agent::sqlite::{
    CODEC_JSON, CODEC_PROVIDER_SOURCE, CODEC_TEXT, SqliteDatabase,
    execution::CODEC_EXECUTION_BYTES,
    rusqlite::{Connection, Transaction},
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::state::transcript::FORMAT_VERSION;
#[cfg(test)]
use echo_agent::sqlite::get_content;

// ---------------------------------------------------------------------------
// Codec and site identifiers (all stable, anonymous, safe to report).
// ---------------------------------------------------------------------------

const CODEC_COMPACT_MESSAGE: &str = "echo-compact-message-v1";
const CODEC_CHAT_SOURCE: &str = "json/echo-chat-source-references-v1";
const CODEC_TASK_TEXT: &str = "json/echo-task-text-ref-v1";

const SITE_MESSAGE_BODY: &str = "message.content_id";
const SITE_MESSAGE_INLINE: &str = "message.inline_payload";
const SITE_CHECKPOINT_INLINE: &str = "runtime_checkpoint_message.inline_message";
const SITE_MESSAGE_BLOCK_TEXT: &str = "message.block_text_refs";
const SITE_MESSAGE_REASONING: &str = "message.reasoning_text_ref";
const SITE_MESSAGE_TOOL_ARGUMENTS: &str = "message.tool_argument_refs";
const SITE_CHAT_SOURCE: &str = "chat.source_references";
const SITE_TASK_TEXT: &str = "task_record.text_references";
const SITE_ACTIVITY_BODY: &str = "chat_control.native_display_activity.body_content_id";
const SITE_HITL_SOURCE: &str = "chat_control.hitl.source_content_id";
const SITE_TURN_SOURCE: &str = "chat_control.turn_original_source.content_id";
const SITE_INVOCATION_RESULT: &str = "task_record.agent_invocation.result_content_id";
const SITE_CONTENT: &str = "content";

const BLOCK_INLINE_LIMIT: u64 = 1024;
const TOOL_ARGUMENT_INLINE_LIMIT: u64 = 64 * 1024;

// ---------------------------------------------------------------------------
// Public (crate) types.
// ---------------------------------------------------------------------------

/// Verified database identity an inventory scan is bound to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ContentInventoryScope {
    pub database_id: String,
    pub product_data_generation: String,
    pub workspace_id: Option<String>,
    pub database_kind: String,
    pub format_version: i64,
}

impl ContentInventoryScope {
    /// Expected scope of an already opened application-format database owner.
    pub(crate) fn from_database(database: &SqliteDatabase) -> Self {
        Self {
            database_id: database.database_id().to_owned(),
            product_data_generation: database.product_data_generation().to_owned(),
            workspace_id: database.workspace_id().map(str::to_owned),
            database_kind: database.kind().as_str().to_owned(),
            format_version: FORMAT_VERSION,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InventoryOutcome {
    Complete,
    Blocked,
}

/// One reference edge discovered in the snapshot.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum InventoryEdge {
    /// One of the 33 registered business foreign-key columns.
    Root {
        table: &'static str,
        column: &'static str,
        content_id: String,
    },
    /// A decode-only inline root (`message.inline_payload`, checkpoint message).
    InlineRoot {
        site: &'static str,
        content_id: String,
    },
    /// A nested reference emitted by a codec/site decoder.
    Nested {
        from: String,
        site: &'static str,
        content_id: String,
    },
}

/// Stable blocker codes. Any entry makes the round `Blocked` (no candidates).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum InventoryBlocker {
    SchemaDrift,
    UnknownCodec(String),
    UnknownRecordKind(String),
    UnknownControlKind(String),
    MalformedPayload(&'static str),
    UnknownShape(&'static str),
    MissingContent(&'static str),
    CodecMismatch {
        site: &'static str,
        expected: String,
        actual: String,
    },
    MissingPin(&'static str),
    DuplicateReference(&'static str),
    SnapshotChanged,
    CorruptContent(&'static str),
    ReadFailed(&'static str),
}

impl InventoryBlocker {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::SchemaDrift => "schema_drift",
            Self::UnknownCodec(_) => "unknown_codec",
            Self::UnknownRecordKind(_) => "unknown_record_kind",
            Self::UnknownControlKind(_) => "unknown_control_kind",
            Self::MalformedPayload(_) => "malformed_payload",
            Self::UnknownShape(_) => "unknown_shape",
            Self::MissingContent(_) => "missing_content",
            Self::CodecMismatch { .. } => "codec_mismatch",
            Self::MissingPin(_) => "missing_pin",
            Self::DuplicateReference(_) => "duplicate_reference",
            Self::SnapshotChanged => "snapshot_changed",
            Self::CorruptContent(_) => "corrupt_content",
            Self::ReadFailed(_) => "read_failed",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReasonStat {
    pub blocks: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct InventoryTotals {
    pub pool_blocks: u64,
    pub pool_bytes: u64,
    pub live_blocks: u64,
    pub live_bytes: u64,
    pub pinned_blocks: u64,
    pub pinned_bytes: u64,
    pub candidate_blocks: u64,
    pub candidate_bytes: u64,
    pub unknown_blocks: u64,
    pub unknown_bytes: u64,
    pub shared_blocks: u64,
    pub shared_bytes: u64,
    pub exclusive_blocks: u64,
    pub exclusive_bytes: u64,
    pub edge_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InventoryComparison {
    pub equal: bool,
    pub differences: Vec<&'static str>,
}

/// Canonical result of one complete traversal of the frozen snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InventoryScan {
    pub scope: ContentInventoryScope,
    pub pool: BTreeMap<String, PoolEntry>,
    pub edges: Vec<InventoryEdge>,
    pub live: BTreeSet<String>,
    pub pinned: BTreeSet<String>,
    pub candidate: BTreeSet<String>,
    pub unknown: BTreeSet<String>,
    pub blockers: BTreeSet<InventoryBlocker>,
    pub reasons: BTreeMap<String, ReasonStat>,
    pub totals: InventoryTotals,
    pub pool_fingerprint: String,
}

/// Public result of `scan_content_inventory(_in)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContentInventoryReport {
    pub scope: ContentInventoryScope,
    pub outcome: InventoryOutcome,
    pub scan: InventoryScan,
    pub comparison: InventoryComparison,
}

/// Anonymous aggregate: counts, byte sizes and reason/blocker codes only.
/// It carries no content id, row key, path or payload bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ContentInventorySummary {
    pub outcome: &'static str,
    pub database_id: String,
    pub product_data_generation: String,
    pub totals: InventoryTotals,
    pub reason_blocks: BTreeMap<String, u64>,
    pub blocker_counts: BTreeMap<String, u64>,
}

/// Scans one already opened Echo application-format 12 database, read-only.
///
/// This is the only async entry point. It opens a deferred read transaction on
/// the caller-supplied owner, runs two independent traversals of the same
/// snapshot and returns a report. Parse/validation failures are reported as
/// `Blocked` with an empty `candidate` set; only an unusable owner/snapshot
/// becomes `Err`.
pub(crate) async fn scan_content_inventory(
    database: &SqliteDatabase,
) -> Result<ContentInventoryReport, ContentInventoryError> {
    if !database.uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT) {
        return Err(ContentInventoryError::UnsupportedFormat);
    }
    let expected = ContentInventoryScope::from_database(database);
    database
        .read(None, move |connection| {
            let transaction = connection
                .unchecked_transaction()
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            let report = scan_content_inventory_in(&transaction, &expected)
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            transaction
                .commit()
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(report)
        })
        .await
        .map_err(|error| ContentInventoryError::Read(error.to_string()))
}

/// Same inventory inside a caller-owned read-only transaction.
///
/// `08c` (or a later integration) can reuse this without opening another
/// connection; the transaction must stay read-only and hold the same snapshot
/// the caller is inspecting.
pub(crate) fn scan_content_inventory_in(
    transaction: &Transaction<'_>,
    expected: &ContentInventoryScope,
) -> Result<ContentInventoryReport, ContentInventoryError> {
    let observed = read_observed_scope(transaction)?;
    if &observed != expected {
        return Err(ContentInventoryError::IdentityMismatch);
    }

    let data_version_before = data_version(transaction)?;
    let mut first = scan_once(transaction, ScanOrder::ColumnDriven)?;
    let second = scan_once(transaction, ScanOrder::TableDriven)?;
    let data_version_after = data_version(transaction)?;

    let mut comparison = compare_scan_parts(&first, &second);
    if data_version_before != data_version_after {
        first.blockers.insert(InventoryBlocker::SnapshotChanged);
        comparison.equal = false;
        comparison.differences.push("data_version");
    }
    let blocked = !first.blockers.is_empty() || !comparison.equal;
    let outcome = if blocked {
        InventoryOutcome::Blocked
    } else {
        InventoryOutcome::Complete
    };
    let scan = finish_scan(first, expected.clone(), blocked);
    Ok(ContentInventoryReport {
        scope: expected.clone(),
        outcome,
        scan,
        comparison,
    })
}

/// Anonymous counts/sizes for a report (no content id, row key, path or body).
pub(crate) fn anonymous_summary(report: &ContentInventoryReport) -> ContentInventorySummary {
    let mut blocker_counts: BTreeMap<String, u64> = BTreeMap::new();
    for blocker in &report.scan.blockers {
        *blocker_counts.entry(blocker.code().to_owned()).or_insert(0) += 1;
    }
    let reason_blocks = report
        .scan
        .reasons
        .iter()
        .map(|(code, stat)| (code.clone(), stat.blocks))
        .collect();
    ContentInventorySummary {
        outcome: match report.outcome {
            InventoryOutcome::Complete => "complete",
            InventoryOutcome::Blocked => "blocked",
        },
        database_id: report.scope.database_id.clone(),
        product_data_generation: report.scope.product_data_generation.clone(),
        totals: report.scan.totals.clone(),
        reason_blocks,
        blocker_counts,
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ContentInventoryError {
    #[error("content inventory requires the current Echo application SQLite format")]
    UnsupportedFormat,
    #[error("content inventory snapshot identity does not match the expected database")]
    IdentityMismatch,
    #[error("content inventory SQLite read failed: {0}")]
    Read(String),
}

// ---------------------------------------------------------------------------
// Pool metadata and root registry.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PoolEntry {
    pub codec: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootHintKind {
    None,
    MessageBody,
    ControlKind,
    RecordKind,
}

#[derive(Clone, Copy, Debug)]
struct RootColumn {
    table: &'static str,
    column: &'static str,
    codecs: &'static [&'static str],
    hint: RootHintKind,
}

const ROOT_TEXT: &[&str] = &[CODEC_TEXT];
const ROOT_JSON: &[&str] = &[CODEC_JSON];
const ROOT_MESSAGE: &[&str] = &[CODEC_COMPACT_MESSAGE];
const ROOT_JSON_OR_SOURCE: &[&str] = &[CODEC_JSON, CODEC_CHAT_SOURCE];
const ROOT_SOURCE: &[&str] = &[CODEC_CHAT_SOURCE];
const ROOT_JSON_OR_TEXT: &[&str] = &[
    CODEC_TEXT,
    CODEC_JSON,
    CODEC_PROVIDER_SOURCE,
    CODEC_CHAT_SOURCE,
];
const ROOT_JSON_OR_TASK: &[&str] = &[CODEC_TEXT, CODEC_JSON, CODEC_TASK_TEXT];

/// The 33 business content foreign-key columns of application format 12.
///
/// `echo_agent_content_hash_window.content_id` is an integrity-window FK, not a
/// business root: it is excluded here and validated through `get_content`.
/// `ROOT_COLUMNS` is the app-side authority; F's framework format-10 constants
/// are independent and never used to validate format 12.
static ROOT_COLUMNS: &[RootColumn] = &[
    RootColumn {
        table: "echo_exec_command_cell",
        column: "snapshot_ref",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_message",
        column: "text_content_id",
        codecs: ROOT_TEXT,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_message",
        column: "content_id",
        codecs: ROOT_MESSAGE,
        hint: RootHintKind::MessageBody,
    },
    RootColumn {
        table: "echo_product_conversation_visibility",
        column: "transfer_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_conversation_handoff",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_chat_turn",
        column: "payload_content_id",
        codecs: ROOT_JSON_OR_SOURCE,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_chat_change",
        column: "payload_content_id",
        codecs: ROOT_SOURCE,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_chat_usage",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_chat_control",
        column: "payload_content_id",
        codecs: ROOT_JSON_OR_SOURCE,
        hint: RootHintKind::ControlKind,
    },
    RootColumn {
        table: "echo_product_chat_control",
        column: "activity_body_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_chat_projection",
        column: "source_content_id",
        codecs: ROOT_JSON_OR_TEXT,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_chat_projection",
        column: "selection_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_task_goal",
        column: "goal_content_id",
        codecs: ROOT_TEXT,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_task_run",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_task_record",
        column: "payload_content_id",
        codecs: ROOT_JSON_OR_TASK,
        hint: RootHintKind::RecordKind,
    },
    RootColumn {
        table: "echo_product_task_operation_receipt",
        column: "result_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_task_todo",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_tool_execution",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_exec_output_chunk",
        column: "content_ref",
        codecs: &[CODEC_JSON, CODEC_EXECUTION_BYTES],
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_agent_group",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_notification_obligation",
        column: "envelope_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_notification_attempt",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_schedule",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_occurrence",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_agent_memory_kv",
        column: "value_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_agent_mutation_operation",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_agent_change_entry",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_review_candidate",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_product_review_operation",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_agent_trace_run",
        column: "summary_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_agent_trace_run",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_agent_trace_event",
        column: "descriptor_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
    RootColumn {
        table: "echo_agent_trace_event",
        column: "payload_content_id",
        codecs: ROOT_JSON,
        hint: RootHintKind::None,
    },
];

// ---------------------------------------------------------------------------
// Internal scan structures.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanOrder {
    ColumnDriven,
    TableDriven,
}

impl ScanOrder {
    fn forward(self) -> bool {
        matches!(self, Self::ColumnDriven)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum JsonSite {
    ActivityHeader,
    HitlWait,
    TurnOriginalSource,
    AgentInvocation,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ContentHint {
    stored_envelope: bool,
    json_sites: BTreeSet<JsonSite>,
}

struct RootHit {
    column: &'static RootColumn,
    content_id: String,
    hint: ContentHint,
}

#[derive(Default)]
struct ScanParts {
    pool: BTreeMap<String, PoolEntry>,
    pool_fingerprint: String,
    edges: BTreeSet<InventoryEdge>,
    live: BTreeSet<String>,
    pinned: BTreeSet<String>,
    blockers: BTreeSet<InventoryBlocker>,
    reasons: BTreeMap<String, BTreeSet<String>>,
    incoming: BTreeMap<String, u64>,
}

struct DecodedRef {
    site: &'static str,
    target: String,
    expected_codec: &'static str,
}

fn read_error(error: impl std::fmt::Display) -> ContentInventoryError {
    ContentInventoryError::Read(error.to_string())
}

fn read_observed_scope(
    connection: &Connection,
) -> Result<ContentInventoryScope, ContentInventoryError> {
    connection
        .query_row(
            "SELECT database_id, product_data_generation, workspace_id, database_kind, format_version \
             FROM echo_agent_database_metadata WHERE singleton = 1",
            [],
            |row| {
                Ok(ContentInventoryScope {
                    database_id: row.get(0)?,
                    product_data_generation: row.get(1)?,
                    workspace_id: row.get(2)?,
                    database_kind: row.get(3)?,
                    format_version: row.get(4)?,
                })
            },
        )
        .map_err(read_error)
}

fn data_version(connection: &Connection) -> Result<i64, ContentInventoryError> {
    connection
        .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
        .map_err(read_error)
}

fn fingerprint(pool: &BTreeMap<String, PoolEntry>) -> String {
    let mut hasher = Sha256::new();
    for (content_id, entry) in pool {
        hasher.update(content_id.as_bytes());
        hasher.update([0]);
        hasher.update(entry.codec.as_bytes());
        hasher.update([0]);
        hasher.update(entry.bytes.to_be_bytes());
        hasher.update(entry.sha256.as_bytes());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

fn add_reason(reasons: &mut BTreeMap<String, BTreeSet<String>>, code: String, content_id: &str) {
    reasons
        .entry(code)
        .or_default()
        .insert(content_id.to_owned());
}

fn add_reason_stat(reasons: &mut BTreeMap<String, BTreeSet<String>>, code: &str, content_id: &str) {
    reasons
        .entry(code.to_owned())
        .or_default()
        .insert(content_id.to_owned());
}

fn merge_hint(hints: &mut BTreeMap<String, ContentHint>, content_id: &str, hint: &ContentHint) {
    if hint.stored_envelope || !hint.json_sites.is_empty() {
        let entry = hints.entry(content_id.to_owned()).or_default();
        entry.stored_envelope |= hint.stored_envelope;
        entry.json_sites.extend(hint.json_sites.iter().copied());
    }
}

fn control_hint(kind: Option<&str>) -> ContentHint {
    let mut hint = ContentHint::default();
    match kind {
        Some("native_display_activity") => {
            hint.json_sites.insert(JsonSite::ActivityHeader);
        }
        Some("hitl") => {
            hint.json_sites.insert(JsonSite::HitlWait);
        }
        Some("turn_original_source") => {
            hint.json_sites.insert(JsonSite::TurnOriginalSource);
        }
        Some("hitl_source")
        | Some("scope_generation")
        | Some("native_anchor_index")
        | Some("native_display_witness")
        | Some("native_display_activity_call")
        | Some("native_display_activity_root")
        | Some("command_watch")
        | Some("command_cell")
        | Some("input_queue")
        | Some("queued_input")
        | Some("channel_delivery")
        | Some("native_checkpoint")
        | Some("command_fact") => {}
        _ => {}
    }
    hint
}

fn record_hint(kind: Option<&str>) -> ContentHint {
    let mut hint = ContentHint::default();
    if kind == Some("agent_invocation") {
        hint.json_sites.insert(JsonSite::AgentInvocation);
    }
    hint
}

// ---------------------------------------------------------------------------
// Root enumeration: column-driven (A) and table-driven (B).
// ---------------------------------------------------------------------------

fn enumerate_roots(
    connection: &Connection,
    order: ScanOrder,
) -> Result<Vec<RootHit>, ContentInventoryError> {
    if order.forward() {
        enumerate_roots_by_column(connection)
    } else {
        enumerate_roots_by_table(connection)
    }
}

fn enumerate_roots_by_column(
    connection: &Connection,
) -> Result<Vec<RootHit>, ContentInventoryError> {
    let mut hits = Vec::new();
    for column in ROOT_COLUMNS {
        match column.hint {
            RootHintKind::None => {
                let sql = format!(
                    "SELECT \"{}\" FROM \"{}\" WHERE \"{}\" IS NOT NULL",
                    column.column, column.table, column.column
                );
                let mut statement = connection.prepare(&sql).map_err(read_error)?;
                let mut rows = statement.query([]).map_err(read_error)?;
                while let Some(row) = rows.next().map_err(read_error)? {
                    let content_id: String = row.get(0).map_err(read_error)?;
                    hits.push(RootHit {
                        column,
                        content_id,
                        hint: ContentHint::default(),
                    });
                }
            }
            RootHintKind::MessageBody => {
                let sql = "SELECT \"content_id\", \"stored_envelope\" FROM \"echo_product_message\" WHERE \"content_id\" IS NOT NULL";
                let mut statement = connection.prepare(sql).map_err(read_error)?;
                let mut rows = statement.query([]).map_err(read_error)?;
                while let Some(row) = rows.next().map_err(read_error)? {
                    let content_id: String = row.get(0).map_err(read_error)?;
                    let stored: i64 = row.get(1).map_err(read_error)?;
                    hits.push(RootHit {
                        column,
                        content_id,
                        hint: ContentHint {
                            stored_envelope: stored != 0,
                            json_sites: BTreeSet::new(),
                        },
                    });
                }
            }
            RootHintKind::ControlKind => {
                let sql = "SELECT \"payload_content_id\", \"control_kind\" FROM \"echo_product_chat_control\" WHERE \"payload_content_id\" IS NOT NULL";
                let mut statement = connection.prepare(sql).map_err(read_error)?;
                let mut rows = statement.query([]).map_err(read_error)?;
                while let Some(row) = rows.next().map_err(read_error)? {
                    let content_id: String = row.get(0).map_err(read_error)?;
                    let kind: Option<String> = row.get(1).map_err(read_error)?;
                    hits.push(RootHit {
                        column,
                        content_id,
                        hint: control_hint(kind.as_deref()),
                    });
                }
            }
            RootHintKind::RecordKind => {
                let sql = "SELECT \"payload_content_id\", \"record_kind\" FROM \"echo_product_task_record\" WHERE \"payload_content_id\" IS NOT NULL";
                let mut statement = connection.prepare(sql).map_err(read_error)?;
                let mut rows = statement.query([]).map_err(read_error)?;
                while let Some(row) = rows.next().map_err(read_error)? {
                    let content_id: String = row.get(0).map_err(read_error)?;
                    let kind: Option<String> = row.get(1).map_err(read_error)?;
                    hits.push(RootHit {
                        column,
                        content_id,
                        hint: record_hint(kind.as_deref()),
                    });
                }
            }
        }
    }
    Ok(hits)
}

fn enumerate_roots_by_table(
    connection: &Connection,
) -> Result<Vec<RootHit>, ContentInventoryError> {
    let mut tables: Vec<&'static str> = Vec::new();
    for column in ROOT_COLUMNS {
        if !tables.contains(&column.table) {
            tables.push(column.table);
        }
    }
    tables.reverse();

    let mut hits = Vec::new();
    for table in tables {
        let columns: Vec<&'static RootColumn> = ROOT_COLUMNS
            .iter()
            .filter(|column| column.table == table)
            .collect();
        let mut extras: Vec<&'static str> = Vec::new();
        for column in &columns {
            let extra = match column.hint {
                RootHintKind::MessageBody => Some("stored_envelope"),
                RootHintKind::ControlKind => Some("control_kind"),
                RootHintKind::RecordKind => Some("record_kind"),
                RootHintKind::None => None,
            };
            if let Some(extra) = extra
                && !extras.contains(&extra)
            {
                extras.push(extra);
            }
        }

        let mut select: Vec<String> = columns
            .iter()
            .map(|column| format!("\"{}\"", column.column))
            .collect();
        for extra in &extras {
            select.push(format!("\"{extra}\""));
        }
        let predicates: Vec<String> = columns
            .iter()
            .map(|column| format!("\"{}\" IS NOT NULL", column.column))
            .collect();
        let sql = format!(
            "SELECT {} FROM \"{table}\" WHERE {}",
            select.join(", "),
            predicates.join(" OR ")
        );
        let mut statement = connection.prepare(&sql).map_err(read_error)?;
        let mut rows = statement.query([]).map_err(read_error)?;
        while let Some(row) = rows.next().map_err(read_error)? {
            let mut stored_envelope = false;
            let mut control_kind: Option<String> = None;
            let mut record_kind: Option<String> = None;
            for (offset, extra) in extras.iter().enumerate() {
                let index = columns.len() + offset;
                match *extra {
                    "stored_envelope" => {
                        let stored: i64 = row.get(index).map_err(read_error)?;
                        stored_envelope = stored != 0;
                    }
                    "control_kind" => {
                        control_kind = row.get(index).map_err(read_error)?;
                    }
                    "record_kind" => {
                        record_kind = row.get(index).map_err(read_error)?;
                    }
                    _ => {}
                }
            }
            for (index, column) in columns.iter().enumerate() {
                let content_id: Option<String> = row.get(index).map_err(read_error)?;
                let Some(content_id) = content_id else {
                    continue;
                };
                let hint = match column.hint {
                    RootHintKind::None => ContentHint::default(),
                    RootHintKind::MessageBody => ContentHint {
                        stored_envelope,
                        json_sites: BTreeSet::new(),
                    },
                    RootHintKind::ControlKind => control_hint(control_kind.as_deref()),
                    RootHintKind::RecordKind => record_hint(record_kind.as_deref()),
                };
                hits.push(RootHit {
                    column,
                    content_id,
                    hint,
                });
            }
        }
    }
    Ok(hits)
}

// ---------------------------------------------------------------------------
// Pinned seeds: explicit lifecycle retention predicates.
// ---------------------------------------------------------------------------

fn collect_ids(connection: &Connection, sql: &str) -> Result<Vec<String>, ContentInventoryError> {
    let mut statement = connection.prepare(sql).map_err(read_error)?;
    let mut rows = statement.query([]).map_err(read_error)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(read_error)? {
        out.push(row.get::<_, String>(0).map_err(read_error)?);
    }
    Ok(out)
}

fn enumerate_pinned_seeds(
    connection: &Connection,
) -> Result<Vec<(String, &'static str)>, ContentInventoryError> {
    let mut seeds = Vec::new();
    let queries: &[(&str, &'static str)] = &[
        (
            "SELECT envelope_content_id FROM echo_product_notification_obligation WHERE status <> 'turn_settled'",
            "pending_delivery",
        ),
        (
            "SELECT a.payload_content_id FROM echo_product_notification_attempt a \
             JOIN echo_product_notification_obligation d ON d.scope_id = a.scope_id AND d.delivery_id = a.delivery_id \
             WHERE d.status <> 'turn_settled'",
            "pending_delivery",
        ),
        (
            "SELECT payload_content_id FROM echo_product_chat_control",
            "control_state",
        ),
        (
            "SELECT activity_body_content_id FROM echo_product_chat_control \
             WHERE activity_body_content_id IS NOT NULL",
            "control_state",
        ),
        (
            "SELECT payload_content_id FROM echo_agent_mutation_operation \
             WHERE phase IN ('prepared', 'effects_applied')",
            "pending_mutation",
        ),
        (
            "SELECT payload_content_id FROM echo_product_review_operation WHERE status = 'prepared'",
            "pending_review",
        ),
        (
            "SELECT payload_content_id FROM echo_product_review_candidate WHERE status = 'pending'",
            "pending_approval",
        ),
        (
            "SELECT payload_content_id FROM echo_product_conversation_handoff WHERE completed = 0",
            "pending_handoff",
        ),
        (
            "SELECT transfer_content_id FROM echo_product_conversation_visibility \
             WHERE transfer_content_id IS NOT NULL",
            "pending_transfer",
        ),
        (
            "SELECT payload_content_id FROM echo_product_task_run \
             WHERE status IN ('pending', 'running', 'paused')",
            "active_run",
        ),
        (
            "SELECT goal_content_id FROM echo_product_task_run JOIN echo_product_task_goal USING(run_id) \
             WHERE status IN ('pending', 'running', 'paused')",
            "active_run",
        ),
        (
            "SELECT payload_content_id FROM echo_product_tool_execution WHERE status = 'running'",
            "active_tool",
        ),
        (
            "SELECT c.content_ref FROM echo_exec_output_chunk c \
             JOIN echo_exec_execution e ON e.execution_id = c.execution_id \
             WHERE e.status = 'running'",
            "active_tool",
        ),
        (
            "SELECT payload_content_id FROM echo_product_occurrence \
             WHERE status IN ('pending', 'in_progress')",
            "pending_occurrence",
        ),
        (
            "SELECT payload_content_id FROM echo_product_task_todo \
             WHERE status IN ('pending', 'in_progress')",
            "pending_todo",
        ),
        (
            "SELECT value_content_id FROM echo_agent_memory_kv",
            "user_retained",
        ),
    ];
    for (sql, rule) in queries {
        for content_id in collect_ids(connection, sql)? {
            seeds.push((content_id, *rule));
        }
    }
    Ok(seeds)
}

// ---------------------------------------------------------------------------
// Schema cross-check: actual content FK set must equal ROOT_COLUMNS.
// ---------------------------------------------------------------------------

fn check_schema(
    connection: &Connection,
    blockers: &mut BTreeSet<InventoryBlocker>,
) -> Result<bool, ContentInventoryError> {
    let mut statement = connection
        .prepare(
            "SELECT name, sql FROM sqlite_schema WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '%_fts%'",
        )
        .map_err(read_error)?;
    let mut rows = statement.query([]).map_err(read_error)?;
    let mut observed: BTreeSet<(String, String)> = BTreeSet::new();
    let mut actions_ok = true;
    while let Some(row) = rows.next().map_err(read_error)? {
        let name: String = row.get(0).map_err(read_error)?;
        let sql: Option<String> = row.get(1).map_err(read_error)?;
        if sql.as_deref().is_some_and(|sql| {
            sql.trim_start()
                .to_ascii_uppercase()
                .starts_with("CREATE VIRTUAL")
        }) {
            continue;
        }
        if name == "echo_agent_content_hash_window" {
            continue;
        }
        let pragma = format!("PRAGMA foreign_key_list(\"{}\")", name.replace('"', "\"\""));
        let mut fk_statement = connection.prepare(&pragma).map_err(read_error)?;
        let mut fk_rows = fk_statement.query([]).map_err(read_error)?;
        while let Some(fk_row) = fk_rows.next().map_err(read_error)? {
            let target: String = fk_row.get(2).map_err(read_error)?;
            let from: String = fk_row.get(3).map_err(read_error)?;
            let on_delete: String = fk_row.get(6).map_err(read_error)?;
            if target == "echo_agent_content_blob" {
                if !on_delete.eq_ignore_ascii_case("NO ACTION") {
                    actions_ok = false;
                }
                observed.insert((name.clone(), from));
            }
        }
    }
    let expected: BTreeSet<(String, String)> = ROOT_COLUMNS
        .iter()
        .map(|column| (column.table.to_owned(), column.column.to_owned()))
        .collect();
    if observed != expected || !actions_ok {
        blockers.insert(InventoryBlocker::SchemaDrift);
        return Ok(false);
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Content decoding by codec, with site context for json/canonical.
// ---------------------------------------------------------------------------

const PACKED_MESSAGE_KEYS: &[&str] = &[
    "message",
    "parts",
    "raw",
    "approved",
    "tool_argument_refs",
    "block_text_refs",
    "reasoning_text_ref",
];
const STORED_ENVELOPE_KEYS: &[&str] = &[
    "native",
    "native_text",
    "text_from_row",
    "restore_original_text",
    "attachments",
    "attachment_overrides",
    "attachment_removals",
    "tool_calls",
    "project_tool_calls",
    "tool_result",
];
const CHAT_SOURCE_KEYS: &[&str] = &["format", "template", "references"];
const CHAT_SOURCE_REFERENCE_KEYS: &[&str] = &[
    "target_pointer",
    "content_id",
    "value_pointer",
    "codec",
    "sha256",
    "bytes",
    "text",
];
const TASK_TEXT_KEYS: &[&str] = &["event", "references"];
const TASK_TEXT_REFERENCE_KEYS: &[&str] = &["field", "body_content_id"];
const TASK_TEXT_FIELDS: &[&str] = &[
    "assistant_delta",
    "reasoning",
    "provider_source",
    "final_answer",
    "direct_answer",
    "subagent_output",
];

fn decode_content(
    codec: &str,
    payload: &[u8],
    hint: &ContentHint,
    pool: &BTreeMap<String, PoolEntry>,
) -> Result<Vec<DecodedRef>, InventoryBlocker> {
    match codec {
        CODEC_TEXT => {
            if std::str::from_utf8(payload).is_err() {
                return Err(InventoryBlocker::MalformedPayload("text/utf-8"));
            }
            Ok(Vec::new())
        }
        CODEC_EXECUTION_BYTES => Ok(Vec::new()),
        CODEC_JSON => decode_json_content(payload, hint, pool),
        CODEC_PROVIDER_SOURCE => {
            if serde_json::from_slice::<Value>(payload).is_err() {
                return Err(InventoryBlocker::MalformedPayload(
                    "json/provider-output-source-v1",
                ));
            }
            Ok(Vec::new())
        }
        CODEC_COMPACT_MESSAGE => decode_compact_message(payload, hint.stored_envelope, pool),
        CODEC_CHAT_SOURCE => decode_chat_source(payload, pool),
        CODEC_TASK_TEXT => decode_task_text_refs(payload, pool),
        other => Err(InventoryBlocker::UnknownCodec(other.to_owned())),
    }
}

fn decode_json_content(
    payload: &[u8],
    hint: &ContentHint,
    pool: &BTreeMap<String, PoolEntry>,
) -> Result<Vec<DecodedRef>, InventoryBlocker> {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|_| InventoryBlocker::MalformedPayload("json/canonical"))?;
    let mut out = Vec::new();
    for site in &hint.json_sites {
        if value.as_object().is_none() {
            return Err(InventoryBlocker::MalformedPayload("json/canonical"));
        }
        out.extend(decode_json_site(*site, &value, pool)?);
    }
    Ok(out)
}

fn decode_json_site(
    site: JsonSite,
    value: &Value,
    pool: &BTreeMap<String, PoolEntry>,
) -> Result<Vec<DecodedRef>, InventoryBlocker> {
    let object = value
        .as_object()
        .ok_or(InventoryBlocker::MalformedPayload("json/canonical"))?;
    match site {
        JsonSite::ActivityHeader => {
            let target = object
                .get("body_content_id")
                .and_then(Value::as_str)
                .ok_or(InventoryBlocker::MalformedPayload(SITE_ACTIVITY_BODY))?
                .to_owned();
            let bytes = object
                .get("body_bytes")
                .and_then(Value::as_u64)
                .ok_or(InventoryBlocker::MalformedPayload(SITE_ACTIVITY_BODY))?;
            let sha256 = object
                .get("body_sha256")
                .and_then(Value::as_str)
                .ok_or(InventoryBlocker::MalformedPayload(SITE_ACTIVITY_BODY))?;
            let entry = pool
                .get(&target)
                .ok_or(InventoryBlocker::MissingContent(SITE_ACTIVITY_BODY))?;
            if entry.bytes != bytes || entry.sha256.as_str() != sha256 {
                return Err(InventoryBlocker::MalformedPayload(SITE_ACTIVITY_BODY));
            }
            Ok(vec![DecodedRef {
                site: SITE_ACTIVITY_BODY,
                target,
                expected_codec: CODEC_JSON,
            }])
        }
        JsonSite::HitlWait => {
            let target = value
                .pointer("/source/content_id")
                .and_then(Value::as_str)
                .ok_or(InventoryBlocker::MalformedPayload(SITE_HITL_SOURCE))?
                .to_owned();
            if !pool.contains_key(&target) {
                return Err(InventoryBlocker::MissingContent(SITE_HITL_SOURCE));
            }
            Ok(vec![DecodedRef {
                site: SITE_HITL_SOURCE,
                target,
                expected_codec: CODEC_CHAT_SOURCE,
            }])
        }
        JsonSite::TurnOriginalSource => {
            let target = object
                .get("content_id")
                .and_then(Value::as_str)
                .ok_or(InventoryBlocker::MalformedPayload(SITE_TURN_SOURCE))?
                .to_owned();
            if !pool.contains_key(&target) {
                return Err(InventoryBlocker::MissingContent(SITE_TURN_SOURCE));
            }
            Ok(vec![DecodedRef {
                site: SITE_TURN_SOURCE,
                target,
                expected_codec: CODEC_CHAT_SOURCE,
            }])
        }
        JsonSite::AgentInvocation => match object.get("result") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Object(result)) => {
                let target = result
                    .get("content_id")
                    .and_then(Value::as_str)
                    .ok_or(InventoryBlocker::MalformedPayload(SITE_INVOCATION_RESULT))?
                    .to_owned();
                if !pool.contains_key(&target) {
                    return Err(InventoryBlocker::MissingContent(SITE_INVOCATION_RESULT));
                }
                Ok(vec![DecodedRef {
                    site: SITE_INVOCATION_RESULT,
                    target,
                    expected_codec: CODEC_JSON,
                }])
            }
            Some(_) => Err(InventoryBlocker::MalformedPayload(SITE_INVOCATION_RESULT)),
        },
    }
}

fn decode_compact_message(
    payload: &[u8],
    stored_envelope: bool,
    pool: &BTreeMap<String, PoolEntry>,
) -> Result<Vec<DecodedRef>, InventoryBlocker> {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|_| InventoryBlocker::MalformedPayload(SITE_MESSAGE_BODY))?;
    let object = value
        .as_object()
        .ok_or(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BODY))?;

    let packed: &serde_json::Map<String, Value> = if stored_envelope {
        if object
            .keys()
            .any(|key| !STORED_ENVELOPE_KEYS.contains(&key.as_str()))
        {
            return Err(InventoryBlocker::UnknownShape(SITE_MESSAGE_BODY));
        }
        match object.get("native") {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::Object(native)) => native,
            Some(_) => return Err(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BODY)),
        }
    } else {
        object
    };

    if packed
        .keys()
        .any(|key| !PACKED_MESSAGE_KEYS.contains(&key.as_str()))
    {
        return Err(InventoryBlocker::UnknownShape(SITE_MESSAGE_BODY));
    }
    let message = packed
        .get("message")
        .and_then(Value::as_object)
        .ok_or(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BODY))?;
    let parts = packed
        .get("parts")
        .and_then(Value::as_array)
        .ok_or(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BODY))?;

    for key in ["raw", "approved"] {
        match packed.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::Array(indices)) => {
                for index in indices {
                    let index = index
                        .as_u64()
                        .ok_or(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BODY))?;
                    if usize::try_from(index).map_or(true, |index| index >= parts.len()) {
                        return Err(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BODY));
                    }
                }
            }
            Some(_) => return Err(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BODY)),
        }
    }

    let mut out = Vec::new();

    if let Some(references) = packed.get("block_text_refs") {
        let references = references
            .as_array()
            .ok_or(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BLOCK_TEXT))?;
        if references.len() != parts.len() {
            return Err(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BLOCK_TEXT));
        }
        for (index, reference) in references.iter().enumerate() {
            if reference.is_null() {
                continue;
            }
            let text_id = reference
                .as_str()
                .ok_or(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BLOCK_TEXT))?;
            let delta_empty = parts[index]
                .get("delta")
                .and_then(Value::as_str)
                .is_some_and(|delta| delta.is_empty());
            if !delta_empty {
                return Err(InventoryBlocker::MalformedPayload(SITE_MESSAGE_BLOCK_TEXT));
            }
            let entry = pool
                .get(text_id)
                .ok_or(InventoryBlocker::MissingContent(SITE_MESSAGE_BLOCK_TEXT))?;
            check_text_reference(entry, BLOCK_INLINE_LIMIT, SITE_MESSAGE_BLOCK_TEXT)?;
            out.push(DecodedRef {
                site: SITE_MESSAGE_BLOCK_TEXT,
                target: text_id.to_owned(),
                expected_codec: CODEC_TEXT,
            });
        }
    }

    if let Some(reference) = packed.get("reasoning_text_ref")
        && !reference.is_null()
    {
        let text_id = reference
            .as_str()
            .ok_or(InventoryBlocker::MalformedPayload(SITE_MESSAGE_REASONING))?;
        if message
            .get("reasoning_content")
            .and_then(Value::as_str)
            .is_none_or(|reasoning| !reasoning.is_empty())
        {
            return Err(InventoryBlocker::MalformedPayload(SITE_MESSAGE_REASONING));
        }
        let entry = pool
            .get(text_id)
            .ok_or(InventoryBlocker::MissingContent(SITE_MESSAGE_REASONING))?;
        check_text_reference(entry, BLOCK_INLINE_LIMIT, SITE_MESSAGE_REASONING)?;
        out.push(DecodedRef {
            site: SITE_MESSAGE_REASONING,
            target: text_id.to_owned(),
            expected_codec: CODEC_TEXT,
        });
    }

    if let Some(references) = packed.get("tool_argument_refs") {
        let references = references
            .as_array()
            .ok_or(InventoryBlocker::MalformedPayload(
                SITE_MESSAGE_TOOL_ARGUMENTS,
            ))?;
        let calls: &[Value] = match message.get("tool_calls") {
            Some(Value::Array(calls)) => calls.as_slice(),
            _ => &[],
        };
        if references.len() != calls.len() {
            return Err(InventoryBlocker::MalformedPayload(
                SITE_MESSAGE_TOOL_ARGUMENTS,
            ));
        }
        for (index, reference) in references.iter().enumerate() {
            if reference.is_null() {
                continue;
            }
            let argument_id = reference
                .as_str()
                .ok_or(InventoryBlocker::MalformedPayload(
                    SITE_MESSAGE_TOOL_ARGUMENTS,
                ))?;
            let arguments_empty = calls[index]
                .get("function")
                .and_then(|function| function.get("arguments"))
                .and_then(Value::as_str)
                .is_some_and(|arguments| arguments.is_empty());
            if !arguments_empty {
                return Err(InventoryBlocker::MalformedPayload(
                    SITE_MESSAGE_TOOL_ARGUMENTS,
                ));
            }
            let entry = pool
                .get(argument_id)
                .ok_or(InventoryBlocker::MissingContent(
                    SITE_MESSAGE_TOOL_ARGUMENTS,
                ))?;
            check_text_reference(
                entry,
                TOOL_ARGUMENT_INLINE_LIMIT,
                SITE_MESSAGE_TOOL_ARGUMENTS,
            )?;
            out.push(DecodedRef {
                site: SITE_MESSAGE_TOOL_ARGUMENTS,
                target: argument_id.to_owned(),
                expected_codec: CODEC_TEXT,
            });
        }
    }

    Ok(out)
}

fn check_text_reference(
    entry: &PoolEntry,
    minimum_exclusive: u64,
    site: &'static str,
) -> Result<(), InventoryBlocker> {
    if entry.codec != CODEC_TEXT || entry.bytes <= minimum_exclusive {
        return Err(InventoryBlocker::MalformedPayload(site));
    }
    Ok(())
}

fn decode_chat_source(
    payload: &[u8],
    pool: &BTreeMap<String, PoolEntry>,
) -> Result<Vec<DecodedRef>, InventoryBlocker> {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|_| InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
    let object = value
        .as_object()
        .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
    if object
        .keys()
        .any(|key| !CHAT_SOURCE_KEYS.contains(&key.as_str()))
    {
        return Err(InventoryBlocker::UnknownShape(SITE_CHAT_SOURCE));
    }
    if object.get("format").and_then(Value::as_str) != Some("echo-chat-source-references-v1") {
        return Err(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE));
    }
    let template = object
        .get("template")
        .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
    let references = object
        .get("references")
        .and_then(Value::as_array)
        .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
    if references.len() > 16 {
        return Err(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE));
    }
    let mut targets = BTreeSet::new();
    let mut out = Vec::new();
    for reference in references {
        let reference = reference
            .as_object()
            .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
        if reference
            .keys()
            .any(|key| !CHAT_SOURCE_REFERENCE_KEYS.contains(&key.as_str()))
        {
            return Err(InventoryBlocker::UnknownShape(SITE_CHAT_SOURCE));
        }
        let target_pointer = reference
            .get("target_pointer")
            .and_then(Value::as_str)
            .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
        if !targets.insert(target_pointer.to_owned()) {
            return Err(InventoryBlocker::DuplicateReference(SITE_CHAT_SOURCE));
        }
        if let Some(target) = template.pointer(target_pointer) {
            if !target.is_null() {
                return Err(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE));
            }
        } else {
            return Err(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE));
        }
        let content_id = reference
            .get("content_id")
            .and_then(Value::as_str)
            .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
        let codec = reference
            .get("codec")
            .and_then(Value::as_str)
            .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
        let sha256 = reference
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
        let bytes = reference
            .get("bytes")
            .and_then(Value::as_u64)
            .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
        let text = reference
            .get("text")
            .and_then(Value::as_bool)
            .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
        let value_pointer = reference
            .get("value_pointer")
            .and_then(Value::as_str)
            .ok_or(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE))?;
        let entry = pool
            .get(content_id)
            .ok_or(InventoryBlocker::MissingContent(SITE_CHAT_SOURCE))?;
        let expected = if text {
            if !value_pointer.is_empty() {
                return Err(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE));
            }
            CODEC_TEXT
        } else {
            match codec {
                CODEC_JSON => CODEC_JSON,
                CODEC_PROVIDER_SOURCE => CODEC_PROVIDER_SOURCE,
                _ => return Err(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE)),
            }
        };
        if entry.codec != codec || entry.bytes != bytes || entry.sha256.as_str() != sha256 {
            return Err(InventoryBlocker::MalformedPayload(SITE_CHAT_SOURCE));
        }
        out.push(DecodedRef {
            site: SITE_CHAT_SOURCE,
            target: content_id.to_owned(),
            expected_codec: expected,
        });
    }
    Ok(out)
}

fn decode_task_text_refs(
    payload: &[u8],
    pool: &BTreeMap<String, PoolEntry>,
) -> Result<Vec<DecodedRef>, InventoryBlocker> {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|_| InventoryBlocker::MalformedPayload(SITE_TASK_TEXT))?;
    let object = value
        .as_object()
        .ok_or(InventoryBlocker::MalformedPayload(SITE_TASK_TEXT))?;
    if object
        .keys()
        .any(|key| !TASK_TEXT_KEYS.contains(&key.as_str()))
    {
        return Err(InventoryBlocker::UnknownShape(SITE_TASK_TEXT));
    }
    if object.get("event").and_then(Value::as_object).is_none() {
        return Err(InventoryBlocker::MalformedPayload(SITE_TASK_TEXT));
    }
    let references = object
        .get("references")
        .and_then(Value::as_array)
        .ok_or(InventoryBlocker::MalformedPayload(SITE_TASK_TEXT))?;
    if references.is_empty() {
        return Err(InventoryBlocker::MalformedPayload(SITE_TASK_TEXT));
    }
    let mut fields = BTreeSet::new();
    let mut out = Vec::new();
    for reference in references {
        let reference = reference
            .as_object()
            .ok_or(InventoryBlocker::MalformedPayload(SITE_TASK_TEXT))?;
        if reference
            .keys()
            .any(|key| !TASK_TEXT_REFERENCE_KEYS.contains(&key.as_str()))
        {
            return Err(InventoryBlocker::UnknownShape(SITE_TASK_TEXT));
        }
        let field = reference
            .get("field")
            .and_then(Value::as_str)
            .ok_or(InventoryBlocker::MalformedPayload(SITE_TASK_TEXT))?;
        if !TASK_TEXT_FIELDS.contains(&field) || !fields.insert(field.to_owned()) {
            return Err(InventoryBlocker::MalformedPayload(SITE_TASK_TEXT));
        }
        let content_id = reference
            .get("body_content_id")
            .and_then(Value::as_str)
            .ok_or(InventoryBlocker::MalformedPayload(SITE_TASK_TEXT))?;
        let entry = pool
            .get(content_id)
            .ok_or(InventoryBlocker::MissingContent(SITE_TASK_TEXT))?;
        let expected = match field {
            "reasoning" | "provider_source" => CODEC_JSON,
            _ => CODEC_TEXT,
        };
        if entry.codec != expected {
            return Err(InventoryBlocker::CodecMismatch {
                site: SITE_TASK_TEXT,
                expected: expected.to_owned(),
                actual: entry.codec.clone(),
            });
        }
        out.push(DecodedRef {
            site: SITE_TASK_TEXT,
            target: content_id.to_owned(),
            expected_codec: expected,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Traversal: decode once, add edges/reasons, compare two independent scans.
// ---------------------------------------------------------------------------

struct InlineMessage {
    owner: String,
    stored_envelope: bool,
    payload: Vec<u8>,
}

fn collect_inline_messages(
    connection: &Connection,
) -> Result<Vec<InlineMessage>, ContentInventoryError> {
    let mut messages = Vec::new();
    let mut statement = connection
        .prepare(
            "SELECT id, inline_payload, stored_envelope FROM echo_product_message \
             WHERE content_id IS NULL AND inline_payload IS NOT NULL ORDER BY id",
        )
        .map_err(read_error)?;
    let mut rows = statement.query([]).map_err(read_error)?;
    while let Some(row) = rows.next().map_err(read_error)? {
        let id: i64 = row.get(0).map_err(read_error)?;
        let payload: Vec<u8> = row.get(1).map_err(read_error)?;
        let stored: i64 = row.get(2).map_err(read_error)?;
        messages.push(InlineMessage {
            owner: format!("message:{id}"),
            stored_envelope: stored != 0,
            payload,
        });
    }
    let mut statement = connection
        .prepare(
            "SELECT runtime_state_id, position, inline_message FROM echo_product_runtime_checkpoint_message \
             WHERE inline_message IS NOT NULL ORDER BY runtime_state_id, position",
        )
        .map_err(read_error)?;
    let mut rows = statement.query([]).map_err(read_error)?;
    while let Some(row) = rows.next().map_err(read_error)? {
        let state: String = row.get(0).map_err(read_error)?;
        let position: i64 = row.get(1).map_err(read_error)?;
        let payload: Vec<u8> = row.get(2).map_err(read_error)?;
        messages.push(InlineMessage {
            owner: format!("checkpoint:{state}:{position}"),
            stored_envelope: false,
            payload,
        });
    }
    Ok(messages)
}

/// Some row-state columns are known not to carry content references. They must
/// still parse as JSON: a malformed value could be hiding an unregistered
/// reference shape, and this round would then have no deletion eligibility.
fn check_row_states(
    connection: &Connection,
    blockers: &mut BTreeSet<InventoryBlocker>,
) -> Result<(), ContentInventoryError> {
    let queries = [
        "SELECT state FROM echo_product_runtime_scope",
        "SELECT envelope FROM echo_product_runtime_checkpoint WHERE envelope IS NOT NULL",
        "SELECT pending FROM echo_product_im_output WHERE pending IS NOT NULL",
    ];
    for sql in queries {
        let mut statement = connection.prepare(sql).map_err(read_error)?;
        let mut rows = statement.query([]).map_err(read_error)?;
        while let Some(row) = rows.next().map_err(read_error)? {
            let payload: Vec<u8> = row.get(0).map_err(read_error)?;
            if serde_json::from_slice::<Value>(&payload).is_err() {
                blockers.insert(InventoryBlocker::MalformedPayload("row_state"));
            }
        }
    }
    Ok(())
}

/// Validate every content in the pool, not only the reachable part.
///
/// Unknown/legacy codecs and malformed candidate-shaped blobs are retained:
/// they cannot be proven safe for deletion and therefore block the round even
/// when no registered root points at them.
fn validate_pool_contents(
    pool: &BTreeMap<String, PoolEntry>,
    payloads: &BTreeMap<String, Vec<u8>>,
    blockers: &mut BTreeSet<InventoryBlocker>,
) {
    for (content_id, entry) in pool {
        let Some(payload) = payloads.get(content_id) else {
            blockers.insert(InventoryBlocker::MissingContent(SITE_CONTENT));
            continue;
        };
        let outcome: Result<(), InventoryBlocker> = match entry.codec.as_str() {
            CODEC_TEXT => {
                if std::str::from_utf8(payload).is_ok() {
                    Ok(())
                } else {
                    Err(InventoryBlocker::MalformedPayload("text/utf-8"))
                }
            }
            CODEC_EXECUTION_BYTES => Ok(()),
            CODEC_JSON => match serde_json::from_slice::<Value>(payload) {
                Ok(_) => Ok(()),
                Err(_) => Err(InventoryBlocker::MalformedPayload("json/canonical")),
            },
            CODEC_PROVIDER_SOURCE => match serde_json::from_slice::<Value>(payload) {
                Ok(_) => Ok(()),
                Err(_) => Err(InventoryBlocker::MalformedPayload(
                    "json/provider-output-source-v1",
                )),
            },
            CODEC_COMPACT_MESSAGE => {
                // The stored_envelope bit lives in a row column for message
                // roots; for the census just distinguish the two wire shapes.
                let stored_envelope = serde_json::from_slice::<Value>(payload)
                    .ok()
                    .and_then(|value| {
                        value
                            .as_object()
                            .map(|object| object.contains_key("native"))
                    })
                    .unwrap_or(false);
                decode_compact_message(payload, stored_envelope, pool).map(|_| ())
            }
            CODEC_CHAT_SOURCE => decode_chat_source(payload, pool).map(|_| ()),
            CODEC_TASK_TEXT => decode_task_text_refs(payload, pool).map(|_| ()),
            other => Err(InventoryBlocker::UnknownCodec(other.to_owned())),
        };
        if let Err(blocker) = outcome {
            blockers.insert(blocker);
        }
    }
}

fn apply_references(
    connection: &Connection,
    parts: &mut ScanParts,
    from: &str,
    references: Vec<DecodedRef>,
) -> Vec<String> {
    let mut targets = Vec::new();
    for reference in references {
        let Some(target_codec) = parts
            .pool
            .get(&reference.target)
            .map(|entry| entry.codec.clone())
        else {
            parts
                .blockers
                .insert(InventoryBlocker::MissingContent(reference.site));
            continue;
        };
        if target_codec != reference.expected_codec {
            parts.blockers.insert(InventoryBlocker::CodecMismatch {
                site: reference.site,
                expected: reference.expected_codec.to_owned(),
                actual: target_codec,
            });
        }
        parts.edges.insert(InventoryEdge::Nested {
            from: from.to_owned(),
            site: reference.site,
            content_id: reference.target.clone(),
        });
        add_reason(
            &mut parts.reasons,
            format!("nested:{}", reference.site),
            &reference.target,
        );
        *parts.incoming.entry(reference.target.clone()).or_insert(0) += 1;
        if reference.site == SITE_TASK_TEXT {
            // R1 bodies must also be pinned by the task record family
            // (`native_body` / `direct_body`); a missing pin is not safe.
            let pinned = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM echo_product_task_record WHERE record_kind IN ('native_body', 'direct_body') AND payload_content_id = ?1)",
                [reference.target.as_str()],
                |row| row.get::<_, i64>(0),
            );
            match pinned {
                Ok(1) => {}
                Ok(_) => {
                    parts
                        .blockers
                        .insert(InventoryBlocker::MissingPin(SITE_TASK_TEXT));
                }
                Err(_) => {
                    parts
                        .blockers
                        .insert(InventoryBlocker::ReadFailed(SITE_TASK_TEXT));
                }
            }
        }
        if !targets.contains(&reference.target) {
            targets.push(reference.target);
        }
    }
    targets
}

fn decode_one(
    connection: &Connection,
    content_id: &str,
    hint: &ContentHint,
    parts: &mut ScanParts,
    payloads: &BTreeMap<String, Vec<u8>>,
) -> Vec<String> {
    let Some(codec) = parts.pool.get(content_id).map(|entry| entry.codec.clone()) else {
        parts
            .blockers
            .insert(InventoryBlocker::MissingContent(SITE_CONTENT));
        return Vec::new();
    };
    let Some(payload) = payloads.get(content_id) else {
        parts
            .blockers
            .insert(InventoryBlocker::MissingContent(SITE_CONTENT));
        return Vec::new();
    };
    let decoded = decode_content(&codec, payload, hint, &parts.pool);
    match decoded {
        Ok(references) => apply_references(connection, parts, content_id, references),
        Err(blocker) => {
            parts.blockers.insert(blocker);
            Vec::new()
        }
    }
}

fn scan_once(
    transaction: &Transaction<'_>,
    order: ScanOrder,
) -> Result<ScanParts, ContentInventoryError> {
    let connection: &Connection = transaction;
    let observed = read_observed_scope(connection)?;
    let scope = echo_agent::sqlite::ContentInventoryScope::new(
        observed.database_id,
        observed.product_data_generation,
        observed.workspace_id,
        &observed.database_kind,
        observed.format_version,
    )
    .map_err(read_error)?;
    let snapshot = echo_agent::sqlite::VerifiedSnapshot::from_transaction(transaction, &scope)
        .map_err(read_error)?;
    let mut collector = PoolCollector::default();
    snapshot.visit_content(&mut collector).map_err(read_error)?;
    let payloads = collector.payloads;
    let mut parts = ScanParts {
        pool: collector.pool,
        ..ScanParts::default()
    };
    parts.pool_fingerprint = fingerprint(&parts.pool);
    if !check_schema(connection, &mut parts.blockers)? {
        return Ok(parts);
    }
    check_row_states(connection, &mut parts.blockers)?;
    validate_pool_contents(&parts.pool, &payloads, &mut parts.blockers);

    let mut hints: BTreeMap<String, ContentHint> = BTreeMap::new();
    let mut seeds: BTreeSet<String> = BTreeSet::new();
    for hit in enumerate_roots(connection, order)? {
        let Some(entry) = parts.pool.get(&hit.content_id).cloned() else {
            parts
                .blockers
                .insert(InventoryBlocker::MissingContent(hit.column.table));
            continue;
        };
        if !hit.column.codecs.contains(&entry.codec.as_str()) {
            parts.blockers.insert(InventoryBlocker::CodecMismatch {
                site: hit.column.table,
                expected: hit.column.codecs.join("|"),
                actual: entry.codec.clone(),
            });
        }
        parts.edges.insert(InventoryEdge::Root {
            table: hit.column.table,
            column: hit.column.column,
            content_id: hit.content_id.clone(),
        });
        add_reason(
            &mut parts.reasons,
            format!("fk_root:{}.{}", hit.column.table, hit.column.column),
            &hit.content_id,
        );
        *parts.incoming.entry(hit.content_id.clone()).or_insert(0) += 1;
        merge_hint(&mut hints, &hit.content_id, &hit.hint);
        seeds.insert(hit.content_id);
    }

    // Inline (non-FK) roots: message payloads stored inline and checkpoint
    // messages stored inline. Both are echo-compact-message-v1 and have no
    // content id of their own; their nested edges start at an inline owner.
    let mut inline_targets: Vec<String> = Vec::new();
    for inline in collect_inline_messages(connection)? {
        let decoded = decode_compact_message(&inline.payload, inline.stored_envelope, &parts.pool);
        match decoded {
            Ok(references) => {
                inline_targets.extend(apply_references(
                    connection,
                    &mut parts,
                    &inline.owner,
                    references,
                ));
            }
            Err(blocker) => {
                parts.blockers.insert(blocker);
            }
        }
    }

    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut outgoing: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut queue: VecDeque<String> = seeds.iter().cloned().collect();
    // Inline message nested targets were already recorded as edges; they still
    // belong to the live closure, so enqueue them for the decode/validation
    // pass (a text blob is UTF-8 checked; a nested source reference resolves).
    for target in inline_targets {
        if parts.pool.contains_key(&target) {
            queue.push_back(target);
        }
    }
    while let Some(content_id) = pop_work(&mut queue, order) {
        if !visited.insert(content_id.clone()) {
            continue;
        }
        parts.live.insert(content_id.clone());
        let cached = outgoing.get(&content_id).cloned();
        let targets = match cached {
            Some(targets) => targets,
            None => {
                let hint = hints.get(&content_id).cloned().unwrap_or_default();
                let targets = decode_one(connection, &content_id, &hint, &mut parts, &payloads);
                outgoing.insert(content_id.clone(), targets.clone());
                targets
            }
        };
        for target in targets {
            parts.live.insert(target.clone());
            queue.push_back(target);
        }
    }

    // Pinned closure: explicit retention predicates only. It is allowed to
    // overlap live (in format 12 most pinned rows are also FK roots).
    let mut pinned: BTreeSet<String> = BTreeSet::new();
    let mut pqueue: VecDeque<(String, &'static str)> = VecDeque::new();
    for (content_id, rule) in enumerate_pinned_seeds(connection)? {
        if parts.pool.contains_key(&content_id) {
            pqueue.push_back((content_id, rule));
        }
    }
    while let Some((content_id, rule)) = pqueue.pop_front() {
        add_reason_stat(&mut parts.reasons, &format!("retain:{rule}"), &content_id);
        if !pinned.insert(content_id.clone()) {
            continue;
        }
        let cached = outgoing.get(&content_id).cloned();
        let targets = match cached {
            Some(targets) => targets,
            None => {
                let hint = hints.get(&content_id).cloned().unwrap_or_default();
                let targets = decode_one(connection, &content_id, &hint, &mut parts, &payloads);
                outgoing.insert(content_id.clone(), targets.clone());
                targets
            }
        };
        for target in targets {
            pqueue.push_back((target, rule));
        }
    }
    parts.pinned = pinned;

    Ok(parts)
}

fn pop_work(queue: &mut VecDeque<String>, order: ScanOrder) -> Option<String> {
    if order.forward() {
        queue.pop_front()
    } else {
        queue.pop_back()
    }
}

fn compare_scan_parts(a: &ScanParts, b: &ScanParts) -> InventoryComparison {
    let mut differences = Vec::new();
    if a.pool_fingerprint != b.pool_fingerprint {
        differences.push("pool");
    }
    if a.edges != b.edges {
        differences.push("edges");
    }
    if a.live != b.live {
        differences.push("live");
    }
    if a.pinned != b.pinned {
        differences.push("pinned");
    }
    if a.blockers != b.blockers {
        differences.push("blockers");
    }
    if a.reasons != b.reasons {
        differences.push("reasons");
    }
    if a.incoming != b.incoming {
        differences.push("incoming");
    }
    InventoryComparison {
        equal: differences.is_empty(),
        differences,
    }
}

fn finish_scan(parts: ScanParts, scope: ContentInventoryScope, blocked: bool) -> InventoryScan {
    let mut candidate = BTreeSet::new();
    let mut unknown = BTreeSet::new();
    for content_id in parts.pool.keys() {
        if parts.live.contains(content_id) || parts.pinned.contains(content_id) {
            continue;
        }
        if blocked {
            unknown.insert(content_id.clone());
        } else {
            candidate.insert(content_id.clone());
        }
    }

    let mut reasons: BTreeMap<String, ReasonStat> = BTreeMap::new();
    for (code, members) in &parts.reasons {
        let mut blocks = 0u64;
        let mut bytes = 0u64;
        for content_id in members {
            if let Some(entry) = parts.pool.get(content_id) {
                blocks += 1;
                bytes = bytes.saturating_add(entry.bytes);
            }
        }
        reasons.insert(code.clone(), ReasonStat { blocks, bytes });
    }
    for content_id in &candidate {
        let entry = &parts.pool[content_id];
        let stat = reasons.entry("unblocked".to_owned()).or_default();
        stat.blocks += 1;
        stat.bytes = stat.bytes.saturating_add(entry.bytes);
    }
    for content_id in &unknown {
        let entry = &parts.pool[content_id];
        let stat = reasons.entry("unknown".to_owned()).or_default();
        stat.blocks += 1;
        stat.bytes = stat.bytes.saturating_add(entry.bytes);
    }

    let totals = compute_totals(
        &parts.pool,
        &parts.live,
        &parts.pinned,
        &candidate,
        &unknown,
        &parts.incoming,
        parts.edges.len(),
    );

    InventoryScan {
        scope,
        pool: parts.pool,
        edges: parts.edges.into_iter().collect(),
        live: parts.live,
        pinned: parts.pinned,
        candidate,
        unknown,
        blockers: parts.blockers,
        reasons,
        totals,
        pool_fingerprint: parts.pool_fingerprint,
    }
}

fn set_bytes(pool: &BTreeMap<String, PoolEntry>, ids: &BTreeSet<String>) -> u64 {
    ids.iter()
        .filter_map(|content_id| pool.get(content_id))
        .fold(0u64, |total, entry| total.saturating_add(entry.bytes))
}

fn compute_totals(
    pool: &BTreeMap<String, PoolEntry>,
    live: &BTreeSet<String>,
    pinned: &BTreeSet<String>,
    candidate: &BTreeSet<String>,
    unknown: &BTreeSet<String>,
    incoming: &BTreeMap<String, u64>,
    edge_count: usize,
) -> InventoryTotals {
    let mut shared_blocks = 0u64;
    let mut shared_bytes = 0u64;
    let mut union = live.clone();
    union.extend(pinned.iter().cloned());
    for content_id in &union {
        if incoming.get(content_id).copied().unwrap_or(0) >= 2 {
            shared_blocks += 1;
            if let Some(entry) = pool.get(content_id) {
                shared_bytes = shared_bytes.saturating_add(entry.bytes);
            }
        }
    }
    let union_blocks = u64::try_from(union.len()).unwrap_or(u64::MAX);
    let union_bytes = set_bytes(pool, &union);
    InventoryTotals {
        pool_blocks: u64::try_from(pool.len()).unwrap_or(u64::MAX),
        pool_bytes: pool
            .values()
            .fold(0u64, |total, entry| total.saturating_add(entry.bytes)),
        live_blocks: u64::try_from(live.len()).unwrap_or(u64::MAX),
        live_bytes: set_bytes(pool, live),
        pinned_blocks: u64::try_from(pinned.len()).unwrap_or(u64::MAX),
        pinned_bytes: set_bytes(pool, pinned),
        candidate_blocks: u64::try_from(candidate.len()).unwrap_or(u64::MAX),
        candidate_bytes: set_bytes(pool, candidate),
        unknown_blocks: u64::try_from(unknown.len()).unwrap_or(u64::MAX),
        unknown_bytes: set_bytes(pool, unknown),
        shared_blocks,
        shared_bytes,
        exclusive_blocks: union_blocks.saturating_sub(shared_blocks),
        exclusive_bytes: union_bytes.saturating_sub(shared_bytes),
        edge_count: u64::try_from(edge_count).unwrap_or(u64::MAX),
    }
}

// ---------------------------------------------------------------------------
// 同一事务中的框架 visitor，只在应用层解释业务 codec。
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PoolCollector {
    pool: BTreeMap<String, PoolEntry>,
    payloads: BTreeMap<String, Vec<u8>>,
}

impl echo_agent::sqlite::ContentVisitor for PoolCollector {
    fn visit(
        &mut self,
        item: echo_agent::sqlite::ContentView<'_>,
    ) -> echo_agent::error::Result<()> {
        self.pool.insert(
            item.content_id.to_owned(),
            PoolEntry {
                codec: item.codec.to_owned(),
                bytes: item.byte_length,
                sha256: hex::encode(&item.sha256[..]),
            },
        );
        self.payloads
            .insert(item.content_id.to_owned(), item.payload.to_vec());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests live in the sibling test file to keep this module navigable.
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "content_inventory_tests.rs"]
mod tests;
