//! 按原公开活动逐条保存的当前投影，以及绑定原批准来源的有界读取。
//!
//! 这里只复用 `presentation_record` 的领域分类。数据库行和游标不会授予
//! publication 资格；读者先经过原 native display verifier，再核同一代际来源。

use super::*;
use crate::conversation_projection::{NativeHistoryImport, NativeTurnSource};
use crate::tasks::task_runtime::executor::ExecEvent;
use echo_agent::agent::CancellationToken;
use echo_agent::memory::{
    ConversationStore, PersistenceCallContext, SqliteConversationStore, StoreHistoryContentChunk,
    StoreHistoryContentRef, StoreHistoryContentRequest, StoreHistoryField,
    StoreHistoryMetadataKind, StoreHistoryMetadataNode, StoreHistoryMetadataNodesRequest,
    StoreHistoryMetadataPageRequest, StoreHistoryMetadataSelector,
};
use echo_agent::sqlite::rusqlite::{Connection, OptionalExtension, params};
use echo_agent::sqlite::{CODEC_JSON, decode_sequence, encode_sequence, get_content};
use serde::de::DeserializeOwned;

const KIND: &str = "native_display_activity";
const CALL_KIND: &str = "native_display_activity_call";
const ROOT_KIND: &str = "native_display_activity_root";
const PREFIX: &str = "display-activity:";
const FORMAT: &str = "native-display-activity-v1";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const INLINE_BYTES: usize = 16 * 1024;
const MAX_PAGE_BYTES: usize = 256 * 1024;
const MAX_PAGE_ITEMS: usize = 50;

fn storage(error: impl std::fmt::Display) -> ChatEventLogError {
    ChatEventLogError::Storage(error.to_string())
}
fn invalid(message: impl Into<String>) -> ChatEventLogError {
    ChatEventLogError::InvalidIdentity(message.into())
}
fn encoded<T: Serialize>(value: &T) -> Result<Vec<u8>, ChatEventLogError> {
    echo_agent::utils::canonical_json::canonical_json_bytes(value).map_err(storage)
}
fn sha(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}
fn token<T: Serialize>(purpose: &str, value: &T) -> Result<String, ChatEventLogError> {
    let bytes = encoded(value)?;
    if bytes.len() > MAX_HEADER_BYTES {
        return Err(invalid("native activity token exceeds its metadata budget"));
    }
    Ok(format!("{purpose}.{}", hex::encode(bytes)))
}
fn parse<T: DeserializeOwned>(purpose: &str, value: &str) -> Result<T, ChatEventLogError> {
    let prefix = format!("{purpose}.");
    let body = value
        .strip_prefix(&prefix)
        .filter(|value| value.len() <= MAX_HEADER_BYTES.saturating_mul(2))
        .ok_or_else(|| invalid("native activity reference purpose or size is invalid"))?;
    let bytes = hex::decode(body).map_err(storage)?;
    serde_json::from_slice(&bytes).map_err(storage)
}
fn partition(root: &str) -> String {
    sha(root.as_bytes())
}
fn record_id(event: &ChatEventEnvelope) -> String {
    format!(
        "{PREFIX}{}:{:016x}",
        partition(&event.root_turn_id),
        event.sequence
    )
}

/// 公共活动的有界身份头；大 Chart/Exec payload 不进入此结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayActivityHeader {
    pub cursor: NativeJournalCursor,
    pub event_id: String,
    pub content_hash: String,
    pub timestamp: DateTime<Utc>,
    pub scope: NativePresentationScope,
    pub payload_kind: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayActivityBodyRef {
    pub reference: String,
    pub bytes: u64,
    pub sha256: String,
    pub codec: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "public Rust payload shape and inline history records are preserved"
)]
pub enum NativeDisplayActivityItem {
    Inline {
        record: NativePresentationRecord,
    },
    Deferred {
        header: NativeDisplayActivityHeader,
        body_ref: NativeDisplayActivityBodyRef,
    },
}
#[derive(Debug, Clone)]
pub struct NativeDisplayActivityRequest {
    pub after: Option<String>,
    pub limit: usize,
    pub byte_budget: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayActivityPage {
    pub source: NativeTurnSource,
    pub journal_identity: JournalIdentity,
    pub through_sequence: u64,
    pub first_observed_sequence: u64,
    /// 原投影已处理到冻结读点；不表示本页已加载全部活动。
    pub prefix_complete: bool,
    pub items: Vec<NativeDisplayActivityItem>,
    pub has_more: bool,
    pub next_after: Option<String>,
    pub complete: bool,
    pub pending_detail_count: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredActivity {
    format: String,
    header: NativeDisplayActivityHeader,
    body_content_id: String,
    body_bytes: u64,
    body_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attribution: Option<ActivityAttribution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent_preview: Option<Box<ExecEvent>>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ActivityAttribution {
    Execution(String),
    ParentExecution(String),
    Turn(String),
    Unknown,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CallGroup {
    signatures: Vec<String>,
    first: NativePresentationRecord,
    ambiguous: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActivityCursor {
    format: String,
    source: NativeTurnSource,
    database_id: String,
    generation: JournalIdentity,
    head: u64,
    after: u64,
    after_count: u64,
    expected_count: u64,
    snapshot_sha256: String,
    message_id: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActivityBodyToken {
    format: String,
    source: NativeTurnSource,
    snapshot_sha256: String,
    message_id: String,
    version_id: String,
    message_digest: String,
    database_id: String,
    generation: JournalIdentity,
    head: u64,
    control_id: String,
    content_id: String,
    bytes: u64,
    sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BodyCursor {
    reference_sha256: String,
    offset: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SubagentHistoryCursor {
    generation: JournalIdentity,
    snapshot_sha256: String,
    head: u64,
    partition: String,
    position: u64,
}

#[derive(Debug, Serialize)]
pub struct SubagentHistoryPage {
    pub records: Vec<SubagentHistoryRecord>,
    pub next_cursor: Option<String>,
    pub incomplete: bool,
}

#[derive(Debug, Serialize)]
pub struct SubagentHistoryRecord {
    #[serde(flatten)]
    record: NativePresentationRecord,
    preview_only: bool,
}

fn subagent_preview(event: &ExecEvent) -> Box<ExecEvent> {
    let mut payload = serde_json::Map::new();
    for field in ["task", "mode", "isolation", "stream_id"] {
        if let Some(value) = event.payload.get(field).and_then(serde_json::Value::as_str) {
            let preview: String = value.chars().take(256).collect();
            payload.insert(field.into(), preview.into());
        }
    }
    for field in [
        "duration_ms",
        "tokens_used",
        "iterations",
        "background",
        "requested_after",
        "available_from",
        "latest_sequence",
    ] {
        if let Some(value) = event.payload.get(field)
            && (value.is_number() || value.is_boolean() || value.is_null())
        {
            payload.insert(field.into(), value.clone());
        }
    }
    Box::new(ExecEvent {
        workspace_id: event.workspace_id.clone(),
        conversation_id: event.conversation_id.clone(),
        run_id: event.run_id.clone(),
        scope: event.scope,
        execution_id: event.execution_id.clone(),
        event: event.event,
        agent: event.agent.clone(),
        payload: payload.into(),
        framework_event: event.framework_event.clone(),
    })
}

/// Subagent navigation reads only already published lifecycle activities.
pub async fn read_subagent_history_page(
    log: &ChatEventLog,
    context: PersistenceCallContext,
    scope: NativeHistoryManifestScope,
    cursor: Option<String>,
) -> Result<SubagentHistoryPage, ChatEventLogError> {
    let database = log.store.get()?.database().clone();
    if database.database_id() != scope.store_snapshot.database_id {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    database
        .read(Some(context), move |connection| {
            Ok(read_subagent_history_in_connection(
                connection,
                scope,
                cursor.as_deref(),
            ))
        })
        .await
        .map_err(storage)?
}

fn read_subagent_history_in_connection(
    connection: &Connection,
    scope: NativeHistoryManifestScope,
    cursor: Option<&str>,
) -> Result<SubagentHistoryPage, ChatEventLogError> {
    const LIMIT: i64 = 24;
    let tx = echo_agent::sqlite::rusqlite::Transaction::new_unchecked(
        connection,
        echo_agent::sqlite::rusqlite::TransactionBehavior::Deferred,
    )
    .map_err(storage)?;
    let workspace = scope.workspace_id;
    let conversation = scope.store_snapshot.conversation_id;
    let owner = chat_event_scope(&workspace, &conversation);
    let snapshot_sha256 = sha(scope.store_snapshot.snapshot_id.as_bytes());
    let mut page = SubagentHistoryPage {
        records: Vec::new(),
        next_cursor: None,
        incomplete: false,
    };
    let latest = current_chat_position(&tx, &owner)?;
    if latest == 0 && cursor.is_none() {
        return Ok(page);
    }
    let generation =
        read_chat_generation(&tx, &owner)?.ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
    let mut seek = match cursor {
        Some(value) => parse::<SubagentHistoryCursor>("subagent-history-v1", value)?,
        None => SubagentHistoryCursor {
            generation: generation.clone(),
            snapshot_sha256: snapshot_sha256.clone(),
            head: latest,
            partition: String::new(),
            position: 0,
        },
    };
    if seek.generation != generation
        || seek.snapshot_sha256 != snapshot_sha256
        || seek.head > latest
        || seek.position > seek.head
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    page.incomplete = coverage(&tx, &owner).is_err();
    let mut statement = tx
        .prepare(
            "SELECT c.control_id,c.status,c.position FROM echo_product_chat_control c
         JOIN echo_agent_content_blob b ON b.content_id=c.payload_content_id
         WHERE c.workspace_id=?1 AND c.conversation_id=?2 AND c.control_kind=?3
           AND (c.status,c.position)>(?4,?5) AND c.position<=?6
           AND json_extract(CAST(b.payload AS TEXT),'$.header.payload_kind')='subagent'
         ORDER BY c.status,c.position,c.control_id LIMIT ?7",
        )
        .map_err(storage)?;
    let mut rows = statement
        .query(params![
            workspace,
            conversation,
            KIND,
            seek.partition,
            encode_sequence(seek.position).as_slice(),
            encode_sequence(seek.head).as_slice(),
            LIMIT + 1,
        ])
        .map_err(storage)?;
    let mut count = 0;
    while let Some(row) = rows.next().map_err(storage)? {
        if count == LIMIT {
            page.next_cursor = Some(token("subagent-history-v1", &seek)?);
            break;
        }
        let id: String = row.get(0).map_err(storage)?;
        let partition_key: String = row.get(1).map_err(storage)?;
        let position =
            decode_sequence(&row.get::<_, Vec<u8>>(2).map_err(storage)?).map_err(storage)?;
        let current = read_bounded_control(&tx, &owner, &id)?
            .ok_or_else(|| storage("selected Subagent history activity disappeared"))?;
        let stored: StoredActivity = serde_json::from_value(current.payload).map_err(storage)?;
        let root = &stored.header.scope.root_turn_id;
        let source = NativeTurnSource {
            workspace_id: workspace.clone(),
            conversation_id: conversation.clone(),
            root_turn_id: root.clone(),
            turn_id: stored.header.scope.turn_id.clone(),
            execution_id: String::new(),
        };
        validate_header(
            &stored,
            &source,
            &stream_id(&workspace, Some(&conversation), root)?,
            position,
        )?;
        if partition_key != partition(root) || current.position != Some(position) {
            return Err(invalid(
                "Subagent history activity has another seek identity",
            ));
        }
        let preview_only = stored.body_bytes > INLINE_BYTES as u64;
        let record = if preview_only {
            validate_body_header(&tx, &stored)?;
            let event = match stored.subagent_preview {
                Some(event) => event,
                None => match load_record(&tx, &stored)?.payload {
                    NativePresentationPayload::Subagent { event } => subagent_preview(&event),
                    _ => return Err(invalid("Subagent history activity has another kind")),
                },
            };
            NativePresentationRecord {
                cursor: stored.header.cursor,
                event_id: stored.header.event_id,
                content_hash: stored.header.content_hash,
                timestamp: stored.header.timestamp,
                scope: stored.header.scope,
                payload: NativePresentationPayload::Subagent { event },
            }
        } else {
            load_record(&tx, &stored)?
        };
        if !matches!(&record.payload, NativePresentationPayload::Subagent { event }
            if event.workspace_id == workspace && event.conversation_id == conversation)
        {
            return Err(invalid("Subagent history activity has another scope"));
        }
        page.records.push(SubagentHistoryRecord {
            record,
            preview_only,
        });
        seek.partition = partition_key;
        seek.position = position;
        count += 1;
    }
    Ok(page)
}

fn payload_kind(payload: &NativePresentationPayload) -> &'static str {
    match payload {
        NativePresentationPayload::ToolCall { .. } => "tool_call",
        NativePresentationPayload::Chart { .. } => "chart",
        NativePresentationPayload::Subagent { .. } => "subagent",
        NativePresentationPayload::QuestionRequest { .. } => "question_request",
        NativePresentationPayload::QuestionReleased { .. } => "question_released",
    }
}
fn header(record: &NativePresentationRecord) -> NativeDisplayActivityHeader {
    NativeDisplayActivityHeader {
        cursor: record.cursor.clone(),
        event_id: record.event_id.clone(),
        content_hash: record.content_hash.clone(),
        timestamp: record.timestamp,
        scope: record.scope.clone(),
        payload_kind: payload_kind(&record.payload).into(),
    }
}
fn call_key(event: &ChatEventEnvelope) -> Result<Option<String>, ChatEventLogError> {
    let ChatDriverEvent::Agent(agent) = &event.payload else {
        return Ok(None);
    };
    let (call_id, name) = match &agent.payload {
        echo_agent::agent::AgentEvent::ToolCall {
            call_id,
            invocation,
        } => (call_id.as_str(), invocation.name.as_str()),
        echo_agent::agent::AgentEvent::ToolResult { call_id, name, .. } => {
            (call_id.as_str(), name.as_str())
        }
        _ => return Ok(None),
    };
    native_publication_key(
        "activity-call",
        &(
            &event.workspace_id,
            &event.conversation_id,
            &event.root_turn_id,
            &event.turn_id,
            &event.message_id,
            &agent.execution_id,
            call_id,
            name,
        ),
    )
    .map(Some)
}
fn read_bounded_control(
    connection: &Connection,
    scope: &ChatEventScope,
    id: &str,
) -> Result<Option<ChatControlSnapshot>, ChatEventLogError> {
    let bytes: Option<i64> = connection
        .query_row(
            "SELECT b.byte_length FROM echo_product_chat_control c
             JOIN echo_agent_content_blob b ON b.content_id=c.payload_content_id
             WHERE c.workspace_id=?1 AND c.conversation_id=?2 AND c.control_id=?3",
            params![scope.workspace_id(), scope.conversation_id(), id],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    if bytes.is_some_and(|value| value < 0 || value > MAX_HEADER_BYTES as i64) {
        return Err(storage("native activity current header exceeds its bound"));
    }
    read_control(connection, scope, id)
}
fn chart_predecessors(
    connection: &Connection,
    scope: &ChatEventScope,
    event: &ChatEventEnvelope,
) -> Result<Vec<NativePresentationRecord>, ChatEventLogError> {
    let Some(key) = call_key(event)? else {
        return Ok(Vec::new());
    };
    let Some(row) = read_bounded_control(connection, scope, &key)? else {
        return Ok(Vec::new());
    };
    if row.control_kind != CALL_KIND {
        return Err(storage("native activity call index has another kind"));
    }
    let group: CallGroup = serde_json::from_value(row.payload).map_err(storage)?;
    // 原 normalized_chart_calls 仅把完全相同 native envelope 的重复别名折成一次。
    // 不同原件即冲突，不因 call ID 相同吞掉歧义。
    if group.ambiguous || group.signatures.len() != 1 {
        return Ok(Vec::new());
    }
    let latest_alias = row
        .position
        .ok_or_else(|| invalid("native activity call index has no original position"))?;
    if latest_alias < group.first.cursor.sequence {
        return Err(invalid(
            "native activity call aliases reversed their original order",
        ));
    }
    if latest_alias > group.first.cursor.sequence {
        // The original reducer only collapses multiple aliases while their
        // first original remains retained. A single call keeps its original
        // public projection after pruning; aliases need this extra proof.
        let retained_floor = read_position(
            connection,
            "SELECT position FROM echo_product_chat_change
             WHERE workspace_id=?1 AND conversation_id=?2 ORDER BY position ASC LIMIT 1",
            scope.workspace_id(),
            scope.conversation_id(),
        )?
        .unwrap_or(event.sequence);
        if group.first.cursor.sequence < retained_floor {
            return Ok(Vec::new());
        }
    }
    Ok(vec![group.first])
}

/// 由 ChatEventLog 原 append 事务调用；不提交独立事务、不加载整个 root。
pub(super) fn commit_native_display_activity(
    connection: &Connection,
    scope: &ChatEventScope,
    event: &ChatEventEnvelope,
) -> Result<(), ChatEventLogError> {
    // Each root keeps only a small full-loader locator/count. An activity
    // advances its count in O(1); ordinary non-activity events do not rewrite it.
    let root_key = presentation_key(&event.stream_id, &event.root_turn_id)?;
    let locator = serde_json::json!({"format":FORMAT,"key":root_key,"root_turn_id":event.root_turn_id,"record_count":0});
    match read_bounded_control(connection, scope, &root_key)? {
        Some(current)
            if current.control_kind == ROOT_KIND
                && current
                    .payload
                    .get("format")
                    .and_then(serde_json::Value::as_str)
                    == Some(FORMAT)
                && current
                    .payload
                    .get("key")
                    .and_then(serde_json::Value::as_str)
                    == Some(root_key.as_str())
                && current
                    .payload
                    .get("root_turn_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(event.root_turn_id.as_str())
                && current
                    .payload
                    .get("record_count")
                    .and_then(serde_json::Value::as_u64)
                    .is_some() => {}
        Some(_) => {
            return Err(invalid(
                "native activity root locator lost its original scope",
            ));
        }
        None => {
            write_control(
                connection,
                scope,
                &ChatControlWrite {
                    control_id: &root_key,
                    turn_id: None,
                    control_kind: ROOT_KIND,
                    status: &partition(&event.root_turn_id),
                    payload: locator,
                    position: None,
                    expected_revision: None,
                },
            )?;
        }
    }
    let direct = presentation_record(event, &[]);
    if let Some(record) = &direct
        && matches!(record.payload, NativePresentationPayload::ToolCall { .. })
        && let (Some(key), ChatDriverEvent::Agent(agent)) = (call_key(event)?, &event.payload)
    {
        let current = read_bounded_control(connection, scope, &key)?;
        let signature = sha(&encoded(agent.as_ref())?);
        let mut group = current
            .as_ref()
            .map(|row| serde_json::from_value::<CallGroup>(row.payload.clone()))
            .transpose()
            .map_err(storage)?
            .unwrap_or_else(|| CallGroup {
                signatures: Vec::new(),
                first: record.clone(),
                ambiguous: false,
            });
        if event
            .sequence
            .saturating_sub(group.first.cursor.sequence)
            .saturating_add(1)
            > u64::try_from(NATIVE_HISTORY_PROJECTION_BATCH).map_err(storage)?
        {
            // 原 reducer 在同一有界原件 span 之外不会折叠调用别名。
            group.ambiguous = true;
        }
        if !group.signatures.contains(&signature) {
            if group.signatures.len() < 2 {
                group.signatures.push(signature);
            } else {
                group.ambiguous = true;
            }
        }
        write_control(
            connection,
            scope,
            &ChatControlWrite {
                control_id: &key,
                turn_id: None,
                control_kind: CALL_KIND,
                status: &partition(&event.root_turn_id),
                payload: serde_json::to_value(group).map_err(storage)?,
                position: Some(event.sequence),
                expected_revision: current.as_ref().map(|row| row.revision),
            },
        )?;
    }
    let previous = if direct.is_none() && has_public_chart_result(event) {
        chart_predecessors(connection, scope, event)?
    } else {
        Vec::new()
    };
    let Some(record) = direct.or_else(|| presentation_record(event, &previous)) else {
        return Ok(());
    };
    let body = encoded(&record)?;
    let body_content_id = echo_agent::sqlite::put_content(connection, CODEC_JSON, &body)?;
    let direct_body = matches!(record.payload, NativePresentationPayload::ToolCall { .. });
    if !direct_body {
        // The public body is a real FK from a typed current publication row.
        // A content id embedded only in the small JSON header would not survive GC.
        let body_key = format!(
            "activity-body:{}:{:016x}",
            partition(&event.root_turn_id),
            event.sequence
        );
        let retained: Option<(String, i64)> = connection
            .query_row(
                "SELECT source_content_id,selection_present FROM echo_product_chat_projection
         WHERE workspace_id=?1 AND conversation_id=?2 AND publication_key=?3",
                params![scope.workspace_id(), scope.conversation_id(), body_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage)?;
        if let Some((content_id, selection_present)) = retained {
            if content_id != body_content_id || selection_present != 0 {
                return Err(invalid(
                    "native activity body carrier names another original record",
                ));
            }
        } else {
            connection.execute(
            "INSERT INTO echo_product_chat_projection
             (workspace_id,conversation_id,publication_key,turn_id,source_content_id,selection_present,selection_content_id,revision)
             VALUES(?1,?2,?3,NULL,?4,0,NULL,?5)",
            params![scope.workspace_id(),scope.conversation_id(),body_key,body_content_id,encode_sequence(1).as_slice()],
        ).map_err(storage)?;
        }
    }
    let stored = StoredActivity {
        format: FORMAT.into(),
        header: header(&record),
        body_content_id,
        body_bytes: u64::try_from(body.len()).map_err(storage)?,
        body_sha256: sha(&body),
        attribution: Some(attribution(&record)),
        subagent_preview: match &record.payload {
            NativePresentationPayload::Subagent { event } if body.len() > INLINE_BYTES => {
                Some(subagent_preview(event))
            }
            _ => None,
        },
    };
    if encoded(&stored)?.len() > MAX_HEADER_BYTES {
        return Err(storage("native activity identity header exceeds its bound"));
    }
    let id = record_id(event);
    let current = read_bounded_control(connection, scope, &id)?;
    if let Some(current) = current {
        let mut old: StoredActivity = serde_json::from_value(current.payload).map_err(storage)?;
        if old.attribution.is_none() {
            old.attribution = stored.attribution.clone();
        }
        if old.subagent_preview.is_none() {
            old.subagent_preview = stored.subagent_preview.clone();
        }
        if encoded(&old)? == encoded(&stored)? {
            return validate_body_header(connection, &old);
        }
        return Err(invalid(
            "native activity sequence names another original record",
        ));
    }
    if direct_body {
        let header_id = echo_agent::sqlite::put_json(connection, CODEC_JSON, &stored)?;
        connection
            .execute(
                "INSERT INTO echo_product_chat_control
             (workspace_id,conversation_id,control_id,control_kind,status,revision,position,
              payload_content_id,activity_body_content_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    scope.workspace_id(),
                    scope.conversation_id(),
                    id,
                    KIND,
                    partition(&event.root_turn_id),
                    encode_sequence(1).as_slice(),
                    encode_sequence(event.sequence).as_slice(),
                    header_id,
                    stored.body_content_id
                ],
            )
            .map_err(storage)?;
    } else {
        write_control(
            connection,
            scope,
            &ChatControlWrite {
                control_id: &id,
                turn_id: None,
                control_kind: KIND,
                status: &partition(&event.root_turn_id),
                payload: serde_json::to_value(stored).map_err(storage)?,
                position: Some(event.sequence),
                expected_revision: None,
            },
        )?;
    }
    let root_row = read_bounded_control(connection, scope, &root_key)?
        .ok_or_else(|| storage("native activity root locator disappeared"))?;
    let mut locator = root_row.payload;
    let count = locator
        .get("record_count")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| invalid("native activity root locator has no exact count"))?
        .checked_add(1)
        .ok_or_else(|| invalid("native activity count overflow"))?;
    locator["record_count"] = serde_json::json!(count);
    write_control(
        connection,
        scope,
        &ChatControlWrite {
            control_id: &root_key,
            turn_id: None,
            control_kind: ROOT_KIND,
            status: &partition(&event.root_turn_id),
            payload: locator,
            position: None,
            expected_revision: Some(root_row.revision),
        },
    )?;
    Ok(())
}

/// 原 append 在活动 hook 成功后调用；只返回该原事件的单条 FK 正文。
/// 原 source codec 自行核大子值相等后以标准 JSONPointer 引用，不能据此授 publication。
pub(super) fn activity_source_content_id(
    connection: &Connection,
    scope: &ChatEventScope,
    event: &ChatEventEnvelope,
) -> Result<Option<String>, ChatEventLogError> {
    let Some(current) = read_bounded_control(connection, scope, &record_id(event))? else {
        return Ok(None);
    };
    let stored: StoredActivity = serde_json::from_value(current.payload).map_err(storage)?;
    if current.control_kind != KIND
        || current.position != Some(event.sequence)
        || stored.header.event_id != event.event_id
        || stored.header.content_hash != event.content_hash
        || stored.header.scope.workspace_id != event.workspace_id
        || stored.header.scope.conversation_id != event.conversation_id
        || stored.header.scope.root_turn_id != event.root_turn_id
    {
        return Err(invalid(
            "native activity source ref differs from its original event",
        ));
    }
    validate_body_header(connection, &stored)?;
    Ok(Some(stored.body_content_id))
}

fn validate_header(
    stored: &StoredActivity,
    source: &NativeTurnSource,
    stream: &str,
    sequence: u64,
) -> Result<(), ChatEventLogError> {
    if stored.format != FORMAT
        || stored.header.cursor.sequence != sequence
        || stored.header.cursor.stream_id != stream
        || stored.header.scope.workspace_id != source.workspace_id
        || stored.header.scope.conversation_id.as_deref() != Some(source.conversation_id.as_str())
        || stored.header.scope.root_turn_id != source.root_turn_id
        || stored.header.event_id.is_empty()
        || stored.header.content_hash.is_empty()
        || stored.body_sha256.len() != 64
    {
        return Err(invalid("native activity header lost its original identity"));
    }
    Ok(())
}

/// Snapshot validation has already verified the content hashes and foreign keys.
/// Check the nullable carrier against the original activity header as well.
pub(crate) fn validate_snapshot_activity_bodies(connection: &Connection) -> anyhow::Result<()> {
    let inconsistent: bool = connection.query_row(
        "SELECT EXISTS (
           SELECT 1
           FROM echo_product_chat_control AS activity
           JOIN echo_agent_content_blob AS original
             ON original.content_id=activity.payload_content_id
           WHERE activity.control_kind=?1
             AND CASE
               WHEN json_extract(CAST(original.payload AS TEXT), '$.header.payload_kind')='tool_call'
               THEN activity.activity_body_content_id IS NULL
                 OR activity.activity_body_content_id IS NOT
                     json_extract(CAST(original.payload AS TEXT), '$.body_content_id')
               ELSE activity.activity_body_content_id IS NOT NULL
             END
         )",
        [KIND],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        !inconsistent,
        "native tool activity body lost its current FK"
    );
    Ok(())
}

fn validate_body_header(
    connection: &Connection,
    stored: &StoredActivity,
) -> Result<(), ChatEventLogError> {
    if stored.header.payload_kind == "tool_call" {
        let id = format!(
            "{PREFIX}{}:{:016x}",
            partition(&stored.header.scope.root_turn_id),
            stored.header.cursor.sequence
        );
        let carrier: Option<String> = connection
            .query_row(
                "SELECT activity_body_content_id FROM echo_product_chat_control
             WHERE workspace_id=?1 AND conversation_id=?2 AND control_id=?3 AND control_kind=?4
               AND activity_body_content_id IS NOT NULL",
                params![
                    stored.header.scope.workspace_id,
                    stored.header.scope.conversation_id,
                    id,
                    KIND
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?;
        if carrier.as_deref() != Some(stored.body_content_id.as_str()) {
            return Err(storage("native tool activity body lost its current FK"));
        }
    } else {
        let body_key = format!(
            "activity-body:{}:{:016x}",
            partition(&stored.header.scope.root_turn_id),
            stored.header.cursor.sequence
        );
        let carrier:Option<(String,i64,Option<String>)> = connection.query_row(
        "SELECT source_content_id,selection_present,selection_content_id FROM echo_product_chat_projection
         WHERE workspace_id=?1 AND conversation_id=?2 AND publication_key=?3",
        params![stored.header.scope.workspace_id,stored.header.scope.conversation_id,body_key],
        |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional().map_err(storage)?;
        if carrier.as_ref().is_none_or(|(id, present, selection)| {
            id != &stored.body_content_id || *present != 0 || selection.is_some()
        }) {
            return Err(storage("native activity body lost its current FK carrier"));
        }
    }
    let metadata: Option<(String, i64, Vec<u8>)> = connection
        .query_row(
            "SELECT codec,byte_length,sha256 FROM echo_agent_content_blob WHERE content_id=?1",
            [&stored.body_content_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(storage)?;
    let Some((codec, bytes, digest)) = metadata else {
        return Err(storage("native activity body is missing"));
    };
    if codec != CODEC_JSON
        || u64::try_from(bytes).map_err(storage)? != stored.body_bytes
        || hex::encode(digest) != stored.body_sha256
    {
        return Err(storage(
            "native activity body reference disagrees with its current header",
        ));
    }
    Ok(())
}
fn load_record(
    connection: &Connection,
    stored: &StoredActivity,
) -> Result<NativePresentationRecord, ChatEventLogError> {
    validate_body_header(connection, stored)?;
    let (_, bytes) = get_content(connection, &stored.body_content_id)?
        .ok_or_else(|| storage("native activity body disappeared"))?;
    let record: NativePresentationRecord = serde_json::from_slice(&bytes).map_err(storage)?;
    if encoded(&header(&record))? != encoded(&stored.header)? {
        return Err(invalid("native activity body has another header"));
    }
    if stored
        .attribution
        .as_ref()
        .is_some_and(|owner| *owner != attribution(&record))
    {
        return Err(invalid(
            "native activity body has another execution attribution",
        ));
    }
    Ok(record)
}

/// 旧 full-history 接口的显式全量 loader；普通分页不调用它。
pub(super) fn load_native_display_activity_full(
    connection: &Connection,
    workspace: &str,
    conversation: &str,
    root: &str,
) -> Result<Vec<NativePresentationRecord>, ChatEventLogError> {
    let scope = chat_event_scope(workspace, conversation);
    let source = NativeTurnSource {
        workspace_id: workspace.into(),
        conversation_id: conversation.into(),
        root_turn_id: root.into(),
        turn_id: root.into(),
        execution_id: String::new(),
    };
    let stream = stream_id(workspace, Some(conversation), root)?;
    let mut statement = connection
        .prepare("SELECT control_id,position FROM echo_product_chat_control WHERE workspace_id=?1 AND conversation_id=?2 AND control_kind=?3 AND status=?4 ORDER BY position,control_id")
        .map_err(storage)?;
    let mut rows = statement
        .query(params![workspace, conversation, KIND, partition(root)])
        .map_err(storage)?;
    let mut records = Vec::new();
    while let Some(row) = rows.next().map_err(storage)? {
        let id: String = row.get(0).map_err(storage)?;
        let position: Vec<u8> = row.get(1).map_err(storage)?;
        let sequence = decode_sequence(&position).map_err(storage)?;
        let current = read_bounded_control(connection, &scope, &id)?
            .ok_or_else(|| storage("native activity current row disappeared"))?;
        let stored: StoredActivity = serde_json::from_value(current.payload).map_err(storage)?;
        validate_header(&stored, &source, &stream, sequence)?;
        records.push(load_record(connection, &stored)?);
    }
    Ok(records)
}

/// Existing full-history checkpoint compatibility is reconstructed explicitly
/// from typed current records. The durable locator itself is always small.
pub(super) fn load_native_display_activity_checkpoint(
    connection: &Connection,
    workspace: &str,
    conversation: &str,
    key: &str,
    generation: &JournalIdentity,
    head: u64,
) -> Result<Option<serde_json::Value>, ChatEventLogError> {
    let scope = chat_event_scope(workspace, conversation);
    let Some(locator) = read_bounded_control(connection, &scope, key)? else {
        return Ok(None);
    };
    let root = locator
        .payload
        .get("root_turn_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid("native activity full locator has no original root"))?;
    let stream = stream_id(workspace, Some(conversation), root)?;
    if locator.control_kind != ROOT_KIND
        || locator
            .payload
            .get("format")
            .and_then(serde_json::Value::as_str)
            != Some(FORMAT)
        || locator
            .payload
            .get("key")
            .and_then(serde_json::Value::as_str)
            != Some(key)
        || presentation_key(&stream, root)? != key
        || read_chat_generation(connection, &scope)?.as_ref() != Some(generation)
        || coverage(connection, &scope)?.1 < head
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let records = load_native_display_activity_full(connection, workspace, conversation, root)?;
    if locator
        .payload
        .get("record_count")
        .and_then(serde_json::Value::as_u64)
        != Some(u64::try_from(records.len()).map_err(storage)?)
        || records.iter().any(|record| record.cursor.sequence > head)
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    serde_json::to_value(PersistedCheckpoint {
        journal_identity: generation.as_str().into(),
        sequence: head,
        state: NativePresentationCheckpoint {
            key: key.into(),
            root_turn_id: root.into(),
            records,
        },
    })
    .map(Some)
    .map_err(storage)
}

fn check_request(request: &NativeDisplayActivityRequest) -> Result<(), ChatEventLogError> {
    if !(1..=MAX_PAGE_ITEMS).contains(&request.limit)
        || !(4096..=MAX_PAGE_BYTES).contains(&request.byte_budget)
    {
        return Err(invalid(
            "native activity pages require 1..=50 items and 4096..=262144 bytes",
        ));
    }
    Ok(())
}
async fn validate_store_snapshot(
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    cancel: &CancellationToken,
) -> Result<(), ChatEventLogError> {
    if cancel.is_cancelled() {
        return Err(ChatEventLogError::NativeHistoryReadCancelled);
    }
    let snapshot = &selection.scope.store_snapshot;
    let verified = store
        .validate_history_snapshot(context, &snapshot.conversation_id, &snapshot.snapshot_id)
        .await
        .map_err(storage)?;
    if !super::native_manifest::same_snapshot(snapshot, &verified) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    Ok(())
}
async fn approve_source(
    log: &ChatEventLog,
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    source: &NativeTurnSource,
    cancel: &CancellationToken,
) -> Result<(), ChatEventLogError> {
    let approval = super::native_display::approve_native_history_display_page(
        log, store, context, selection, cancel,
    )
    .await?;
    if approval.turn_source.as_ref() != Some(source) {
        return Err(invalid(
            "native activity source has no matching original approved publication",
        ));
    }
    Ok(())
}
fn coverage(
    connection: &Connection,
    scope: &ChatEventScope,
) -> Result<(u64, u64), ChatEventLogError> {
    let row = read_publication(connection, scope, "coverage")?
        .ok_or_else(|| storage("native activity current coverage is missing"))?;
    let head = row
        .source
        .get("sequence")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| storage("native activity coverage has no exact current head"))?;
    let presentation = row
        .source
        .pointer("/state/presentation")
        .ok_or_else(|| storage("native activity presentation coverage is missing"))?;
    let version = presentation
        .get("projection_version")
        .and_then(serde_json::Value::as_u64);
    let first = presentation
        .get("first_observed_sequence")
        .and_then(serde_json::Value::as_u64);
    let through = presentation
        .get("through_sequence")
        .and_then(serde_json::Value::as_u64);
    if version != Some(u64::from(NATIVE_PRESENTATION_VERSION))
        || first != Some(1)
        || through != Some(head)
    {
        return Err(storage(
            "native activity current coverage is incomplete or foreign",
        ));
    }
    Ok((first.unwrap_or(1), head))
}
fn attribution(record: &NativePresentationRecord) -> ActivityAttribution {
    let scope = &record.scope;
    let Some(conversation) = scope.conversation_id.as_deref() else {
        return ActivityAttribution::Unknown;
    };
    match &record.payload {
        NativePresentationPayload::ToolCall { execution_id, .. }
        | NativePresentationPayload::Chart { execution_id, .. } => execution_id
            .clone()
            .map_or(ActivityAttribution::Unknown, ActivityAttribution::Execution),
        NativePresentationPayload::Subagent { event }
            if event.workspace_id == scope.workspace_id
                && event.conversation_id == conversation =>
        {
            event
                .framework_event
                .as_ref()
                .and_then(|metadata| metadata.parent_execution_id.clone())
                .map_or(
                    ActivityAttribution::Unknown,
                    ActivityAttribution::ParentExecution,
                )
        }
        NativePresentationPayload::QuestionRequest { identity, .. }
        | NativePresentationPayload::QuestionReleased { identity, .. }
            if identity
                .scope
                .workspace_id
                .as_deref()
                .is_none_or(|id| id == scope.workspace_id)
                && identity
                    .scope
                    .conversation_id
                    .as_deref()
                    .is_none_or(|id| id == conversation) =>
        {
            identity
                .scope
                .turn_id
                .clone()
                .map_or(ActivityAttribution::Unknown, ActivityAttribution::Turn)
        }
        _ => ActivityAttribution::Unknown,
    }
}

fn matches_execution(
    scope: &NativePresentationScope,
    owner: &ActivityAttribution,
    source: &NativeTurnSource,
) -> bool {
    if scope.workspace_id != source.workspace_id
        || scope.conversation_id.as_deref() != Some(source.conversation_id.as_str())
        || scope.root_turn_id != source.root_turn_id
    {
        return false;
    }
    match owner {
        ActivityAttribution::Execution(execution) => {
            execution == &source.execution_id
                && scope.turn_id == source.turn_id
                && scope.message_id == source.root_turn_id
        }
        ActivityAttribution::ParentExecution(execution) => execution == &source.execution_id,
        ActivityAttribution::Turn(turn) => turn == &source.turn_id,
        ActivityAttribution::Unknown => false,
    }
}

fn belongs_to_execution(record: &NativePresentationRecord, source: &NativeTurnSource) -> bool {
    matches_execution(&record.scope, &attribution(record), source)
}

fn local_page(
    connection: &Connection,
    database_id: &str,
    selection: &NativeApprovedPartSelection,
    source: &NativeTurnSource,
    request: &NativeDisplayActivityRequest,
    execution_only: bool,
) -> Result<NativeDisplayActivityPage, ChatEventLogError> {
    super::native_display::verify_display_source_in_connection(connection, source)?;
    let scope = chat_event_scope(&source.workspace_id, &source.conversation_id);
    let generation = read_chat_generation(connection, &scope)?
        .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
    let (first, latest) = coverage(connection, &scope)?;
    let snapshot_sha256 = sha(selection.scope.store_snapshot.snapshot_id.as_bytes());
    let root_key = presentation_key(
        &stream_id(
            &source.workspace_id,
            Some(&source.conversation_id),
            &source.root_turn_id,
        )?,
        &source.root_turn_id,
    )?;
    let root = read_bounded_control(connection, &scope, &root_key)?
        .ok_or_else(|| storage("native activity current root locator is missing"))?;
    let record_count = root
        .payload
        .get("record_count")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| invalid("native activity root has no exact record count"))?;
    if root.control_kind != ROOT_KIND
        || root
            .payload
            .get("root_turn_id")
            .and_then(serde_json::Value::as_str)
            != Some(source.root_turn_id.as_str())
    {
        return Err(invalid(
            "native activity root locator lost original identity",
        ));
    }
    let cursor: ActivityCursor = match request.after.as_deref() {
        Some(value) => {
            let cursor: ActivityCursor = parse("nda1", value)?;
            if cursor.format != FORMAT
                || &cursor.source != source
                || cursor.database_id != database_id
                || cursor.generation != generation
                || cursor.head > latest
                || cursor.after > cursor.head
                || cursor.after_count > cursor.expected_count
                || cursor.expected_count > record_count
                || cursor.snapshot_sha256 != snapshot_sha256
                || cursor.message_id != selection.selector.message_id
            {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            cursor
        }
        None => ActivityCursor {
            format: FORMAT.into(),
            source: source.clone(),
            database_id: database_id.into(),
            generation: generation.clone(),
            head: latest,
            after: 0,
            after_count: 0,
            expected_count: record_count,
            snapshot_sha256: snapshot_sha256.clone(),
            message_id: selection.selector.message_id.clone(),
        },
    };
    let mut result = NativeDisplayActivityPage {
        source: source.clone(),
        journal_identity: generation.clone(),
        through_sequence: cursor.head,
        first_observed_sequence: first,
        prefix_complete: first == 1,
        items: Vec::new(),
        has_more: false,
        next_after: None,
        complete: true,
        pending_detail_count: 0,
    };
    let mut statement = connection
        .prepare(
            "SELECT control_id,position FROM echo_product_chat_control
         WHERE workspace_id=?1 AND conversation_id=?2 AND control_kind=?3 AND status=?4
           AND position>?5 AND position<=?6 ORDER BY position,control_id LIMIT ?7",
        )
        .map_err(storage)?;
    let mut rows = statement
        .query(params![
            source.workspace_id,
            source.conversation_id,
            KIND,
            partition(&source.root_turn_id),
            encode_sequence(cursor.after).as_slice(),
            encode_sequence(cursor.head).as_slice(),
            i64::try_from(request.limit.saturating_add(1)).map_err(storage)?
        ])
        .map_err(storage)?;
    let stream = stream_id(
        &source.workspace_id,
        Some(&source.conversation_id),
        &source.root_turn_id,
    )?;
    let mut after = cursor.after;
    let mut after_count = cursor.after_count;
    while let Some(row) = rows.next().map_err(storage)? {
        if after_count.saturating_sub(cursor.after_count) >= request.limit as u64 {
            result.has_more = true;
            break;
        }
        let id: String = row.get(0).map_err(storage)?;
        let position: Vec<u8> = row.get(1).map_err(storage)?;
        let sequence = decode_sequence(&position).map_err(storage)?;
        let current = read_bounded_control(connection, &scope, &id)?
            .ok_or_else(|| storage("selected native activity header disappeared"))?;
        if current.control_kind != KIND || current.position != Some(sequence) {
            return Err(invalid(
                "native activity current row and seek index disagree",
            ));
        }
        let stored: StoredActivity = serde_json::from_value(current.payload).map_err(storage)?;
        validate_header(&stored, source, &stream, sequence)?;
        validate_body_header(connection, &stored)?;
        let needs_legacy_attribution = execution_only && stored.attribution.is_none();
        let original = if needs_legacy_attribution || stored.body_bytes <= INLINE_BYTES as u64 {
            Some(load_record(connection, &stored)?)
        } else {
            None
        };
        let matches = if let Some(owner) = &stored.attribution {
            matches_execution(&stored.header.scope, owner, source)
        } else {
            original
                .as_ref()
                .is_some_and(|record| belongs_to_execution(record, source))
        };
        if execution_only && !matches {
            after = sequence;
            after_count = after_count
                .checked_add(1)
                .ok_or_else(|| invalid("native activity seek count overflow"))?;
            if after_count > cursor.expected_count {
                return Err(invalid(
                    "native activity current rows exceed the original root count",
                ));
            }
            continue;
        }
        let body_token = ActivityBodyToken {
            format: FORMAT.into(),
            source: source.clone(),
            snapshot_sha256: snapshot_sha256.clone(),
            message_id: selection.selector.message_id.clone(),
            version_id: selection.selector.manifest.version_id.clone(),
            message_digest: selection.selector.manifest.message_digest.clone(),
            database_id: database_id.into(),
            generation: generation.clone(),
            head: cursor.head,
            control_id: id,
            content_id: stored.body_content_id.clone(),
            bytes: stored.body_bytes,
            sha256: stored.body_sha256.clone(),
        };
        let deferred = NativeDisplayActivityItem::Deferred {
            header: stored.header.clone(),
            body_ref: NativeDisplayActivityBodyRef {
                reference: token("ndab1", &body_token)?,
                bytes: stored.body_bytes,
                sha256: stored.body_sha256.clone(),
                codec: "json".into(),
            },
        };
        let item =
            if let Some(record) = original.filter(|_| stored.body_bytes <= INLINE_BYTES as u64) {
                let inline = NativeDisplayActivityItem::Inline { record };
                if encoded(&inline)?.len() <= encoded(&deferred)?.len().max(INLINE_BYTES) {
                    inline
                } else {
                    deferred
                }
            } else {
                deferred
            };
        let deferred_item = matches!(item, NativeDisplayActivityItem::Deferred { .. });
        result.items.push(item);
        let continuation = token(
            "nda1",
            &ActivityCursor {
                after: sequence,
                ..cursor.clone()
            },
        )?;
        if encoded(&result)?
            .len()
            .saturating_add(continuation.len())
            .saturating_add(32)
            > request.byte_budget
        {
            result.items.pop();
            result.has_more = true;
            if result.items.is_empty() {
                return Err(invalid(
                    "one native activity identity exceeds the requested byte budget",
                ));
            }
            break;
        }
        after = sequence;
        after_count = after_count
            .checked_add(1)
            .ok_or_else(|| invalid("native activity seek count overflow"))?;
        if after_count > cursor.expected_count {
            return Err(invalid(
                "native activity current rows exceed the original root count",
            ));
        }
        if deferred_item {
            result.pending_detail_count = result.pending_detail_count.saturating_add(1);
        }
    }
    if result.has_more {
        result.next_after = Some(token(
            "nda1",
            &ActivityCursor {
                after,
                after_count,
                ..cursor.clone()
            },
        )?);
    }
    if !result.has_more && after_count != cursor.expected_count {
        return Err(invalid("native activity current root has a missing record"));
    }
    result.complete = !result.has_more && result.pending_detail_count == 0;
    if encoded(&result)?.len() > request.byte_budget {
        return Err(invalid("native activity response exceeds its byte budget"));
    }
    Ok(result)
}

/// 读取同一冻结消息所批准来源的活动小页。任何 source hint 都必须重新过原批准器。
pub async fn approve_native_history_activity_page(
    log: &ChatEventLog,
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    source: &NativeTurnSource,
    request: NativeDisplayActivityRequest,
    cancel: &CancellationToken,
) -> Result<NativeDisplayActivityPage, ChatEventLogError> {
    approve_history_activity(
        log,
        store,
        context,
        (selection, source),
        request,
        cancel,
        false,
    )
    .await
}

pub async fn approve_native_history_execution_activity_page(
    log: &ChatEventLog,
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    source: &NativeTurnSource,
    request: NativeDisplayActivityRequest,
    cancel: &CancellationToken,
) -> Result<NativeDisplayActivityPage, ChatEventLogError> {
    approve_history_activity(
        log,
        store,
        context,
        (selection, source),
        request,
        cancel,
        true,
    )
    .await
}

async fn approve_history_activity(
    log: &ChatEventLog,
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    (selection, source): (&NativeApprovedPartSelection, &NativeTurnSource),
    request: NativeDisplayActivityRequest,
    cancel: &CancellationToken,
    execution_only: bool,
) -> Result<NativeDisplayActivityPage, ChatEventLogError> {
    check_request(&request)?;
    approve_source(log, store, context, selection, source, cancel).await?;
    if matches!(
        selection.selector.import,
        NativeProvenanceField::Present { .. } | NativeProvenanceField::Unloaded { .. }
    ) {
        let mut page =
            imported_page(log, store, context, selection, source, request, cancel).await?;
        if execution_only {
            page.items.retain(|item| match item {
                NativeDisplayActivityItem::Inline { record } => {
                    belongs_to_execution(record, source)
                }
                NativeDisplayActivityItem::Deferred { header, .. } => {
                    header.scope.turn_id == source.turn_id
                }
            });
            page.pending_detail_count = page
                .items
                .iter()
                .filter(|item| matches!(item, NativeDisplayActivityItem::Deferred { .. }))
                .count();
            page.complete = !page.has_more && page.pending_detail_count == 0;
        }
        return Ok(page);
    }
    let database = log.store.get()?.database().clone();
    let database_id = database.database_id().to_string();
    let owned_selection = selection.clone();
    let owned_source = source.clone();
    let result = database
        .read(Some(context), move |connection| {
            Ok(local_page(
                connection,
                &database_id,
                &owned_selection,
                &owned_source,
                &request,
                execution_only,
            ))
        })
        .await
        .map_err(storage)??;
    validate_store_snapshot(store, context, selection, cancel).await?;
    Ok(result)
}

fn body_token_matches_selection(
    token: &ActivityBodyToken,
    selection: &NativeApprovedPartSelection,
) -> bool {
    token.format == FORMAT
        && token.snapshot_sha256 == sha(selection.scope.store_snapshot.snapshot_id.as_bytes())
        && token.message_id == selection.selector.message_id
        && token.version_id == selection.selector.manifest.version_id
        && token.message_digest == selection.selector.manifest.message_digest
}
fn local_body_chunk(
    connection: &Connection,
    database_id: &str,
    reference: &str,
    body: &ActivityBodyToken,
    offset: u64,
    limit: usize,
) -> Result<StoreHistoryContentChunk, ChatEventLogError> {
    if body.database_id != database_id {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    super::native_display::verify_display_source_in_connection(connection, &body.source)?;
    let scope = chat_event_scope(&body.source.workspace_id, &body.source.conversation_id);
    if read_chat_generation(connection, &scope)?.as_ref() != Some(&body.generation) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let current = read_bounded_control(connection, &scope, &body.control_id)?
        .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
    if current.control_kind != KIND || current.position.is_none_or(|sequence| sequence > body.head)
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let stored: StoredActivity = serde_json::from_value(current.payload).map_err(storage)?;
    validate_header(
        &stored,
        &body.source,
        &stream_id(
            &body.source.workspace_id,
            Some(&body.source.conversation_id),
            &body.source.root_turn_id,
        )?,
        current
            .position
            .ok_or_else(|| invalid("native activity position is missing"))?,
    )?;
    if stored.body_content_id != body.content_id
        || stored.body_bytes != body.bytes
        || stored.body_sha256 != body.sha256
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    validate_body_header(connection, &stored)?;
    let mut bytes = echo_agent::sqlite::read_verified_content_range(
        connection,
        &body.content_id,
        offset,
        limit,
    )?
    .ok_or_else(|| storage("native activity body disappeared during bounded read"))?;
    if let Err(error) = std::str::from_utf8(&bytes) {
        if error.error_len().is_some() {
            return Err(storage("native activity body is not valid UTF-8"));
        }
        bytes.truncate(error.valid_up_to());
    }
    if bytes.is_empty() && offset < body.bytes {
        return Err(invalid("native activity body read made no progress"));
    }
    let length = u64::try_from(bytes.len()).map_err(storage)?;
    let next = offset
        .checked_add(length)
        .ok_or_else(|| invalid("native activity body cursor overflow"))?;
    if next > body.bytes {
        return Err(invalid("native activity body exceeds its declared size"));
    }
    Ok(StoreHistoryContentChunk {
        reference: reference.into(),
        content: String::from_utf8(bytes).map_err(storage)?,
        bytes: body.bytes,
        complete: next == body.bytes,
        next_cursor: if next == body.bytes {
            None
        } else {
            Some(token(
                "ndac1",
                &BodyCursor {
                    reference_sha256: sha(reference.as_bytes()),
                    offset: next,
                },
            )?)
        },
    })
}

/// 大活动正文的原来源绑定读取；不接受裸 content_id，也不跨物理数据库读。
#[expect(
    clippy::too_many_arguments,
    reason = "public reader preserves its existing source-selection and paging API"
)]
pub async fn read_native_history_activity_body(
    log: &ChatEventLog,
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    reference: &str,
    cursor: Option<String>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<StoreHistoryContentChunk, ChatEventLogError> {
    if !(4..=65536).contains(&limit) {
        return Err(invalid(
            "native activity body limit must be 4..=65536 bytes",
        ));
    }
    if reference.starts_with("ndabi1.") {
        return imported_body_chunk(
            log, store, context, selection, reference, cursor, limit, cancel,
        )
        .await;
    }
    let body: ActivityBodyToken = parse("ndab1", reference)?;
    if !body_token_matches_selection(&body, selection) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    approve_source(log, store, context, selection, &body.source, cancel).await?;
    let offset = match cursor {
        None => 0,
        Some(value) => {
            let cursor: BodyCursor = parse("ndac1", &value)?;
            if cursor.reference_sha256 != sha(reference.as_bytes()) {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            cursor.offset
        }
    };
    let database = log.store.get()?.database().clone();
    let database_id = database.database_id().to_string();
    let reference_owned = reference.to_string();
    let result = database
        .read(Some(context), move |connection| {
            Ok(local_body_chunk(
                connection,
                &database_id,
                &reference_owned,
                &body,
                offset,
                limit,
            ))
        })
        .await
        .map_err(storage)??;
    validate_store_snapshot(store, context, selection, cancel).await?;
    Ok(result)
}

/// 一份 Root 活动正文；只由该会话的首个 holder 持久化。
/// headers/bodies 的每个元素是一个 metadata Text leaf，独立按需读取。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayActivityImportBundle {
    pub digest: String,
    pub source: NativeTurnSource,
    pub journal_identity: JournalIdentity,
    pub through_sequence: u64,
    pub first_observed_sequence: u64,
    pub prefix_complete: bool,
    pub headers: Vec<String>,
    pub bodies: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayActivityImportReceipt {
    pub format: String,
    pub message_digest: String,
    pub original_message_serde_sha256: String,
    pub source: NativeTurnSource,
    pub bundle_digest: String,
    pub bundle: Option<NativeDisplayActivityImportBundle>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ImportedActivityHeader {
    header: NativeDisplayActivityHeader,
    body_bytes: u64,
    body_sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ImportCursor {
    source: NativeTurnSource,
    bundle_digest: String,
    snapshot_sha256: String,
    message_id: String,
    header_after: Option<String>,
    next_position: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ImportedBodyToken {
    format: String,
    source: NativeTurnSource,
    snapshot_sha256: String,
    message_id: String,
    version_id: String,
    message_digest: String,
    bundle_digest: String,
    position: u64,
    content_ref: StoreHistoryContentRef,
    bytes: u64,
    sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ImportedBodyCursor {
    reference_sha256: String,
    physical_cursor: String,
    offset: u64,
}
const IMPORT_ROOT: &str = "/native_display_activity_import";
const BUNDLE_ROOT: &str = "/native_display_activity_import/bundle";
fn bundle_digest(bundle: &NativeDisplayActivityImportBundle) -> Result<String, ChatEventLogError> {
    Ok(sha(&encoded(&(
        &bundle.source,
        &bundle.journal_identity,
        bundle.through_sequence,
        bundle.first_observed_sequence,
        bundle.prefix_complete,
        &bundle.headers,
        &bundle.bodies,
    ))?))
}
fn imported_record_header(
    record: &NativePresentationRecord,
) -> Result<ImportedActivityHeader, ChatEventLogError> {
    let body = encoded(record)?;
    Ok(ImportedActivityHeader {
        header: header(record),
        body_bytes: u64::try_from(body.len()).map_err(storage)?,
        body_sha256: sha(&body),
    })
}
fn validate_record_source(
    record: &NativePresentationRecord,
    source: &NativeTurnSource,
    through: u64,
) -> Result<(), ChatEventLogError> {
    if record.scope.workspace_id != source.workspace_id
        || record.scope.conversation_id.as_deref() != Some(source.conversation_id.as_str())
        || record.scope.root_turn_id != source.root_turn_id
        || record.cursor.stream_id
            != stream_id(
                &source.workspace_id,
                Some(&source.conversation_id),
                &source.root_turn_id,
            )?
        || record.cursor.sequence == 0
        || record.cursor.sequence > through
        || record.event_id.is_empty()
        || record.content_hash.is_empty()
    {
        return Err(invalid(
            "imported native activity lost its original scope or source position",
        ));
    }
    match &record.payload {
        NativePresentationPayload::Subagent { event } => {
            let payload = ChatDriverEvent::Execution(event.clone());
            validate_driver_event(&payload)?;
            validate_event_stream_identity(
                &record.scope.workspace_id,
                record.scope.conversation_id.as_deref(),
                &record.scope.root_turn_id,
                &payload,
            )?;
            let (turn, message) = event_identity(&payload, &record.scope.root_turn_id);
            if turn != record.scope.turn_id || message != record.scope.message_id {
                return Err(invalid("imported activity execution coordinates disagree"));
            }
        }
        NativePresentationPayload::QuestionRequest { identity, .. }
        | NativePresentationPayload::QuestionReleased { identity, .. }
            if (identity
                .scope
                .workspace_id
                .as_deref()
                .is_some_and(|value| value != record.scope.workspace_id)
                || identity
                    .scope
                    .conversation_id
                    .as_deref()
                    .is_some_and(|value| {
                        Some(value) != record.scope.conversation_id.as_deref()
                    })
                || matches!(&record.payload,NativePresentationPayload::QuestionReleased{outcome:Some(outcome),..}if !outcome.matches_kind(identity.kind))) =>
        {
            return Err(invalid("imported question activity has foreign identity"));
        }
        _ => {}
    }
    Ok(())
}

/// 显式 full 消费者才重建全部 DTO；普通页面不调用此函数。
pub fn presentation_from_native_activity_import_bundle(
    bundle: &NativeDisplayActivityImportBundle,
) -> Result<NativePresentationSupplement, String> {
    let checked = || -> Result<NativePresentationSupplement, ChatEventLogError> {
        if bundle.headers.len() != bundle.bodies.len()
            || bundle.first_observed_sequence != 1
            || bundle.digest != bundle_digest(bundle)?
        {
            return Err(invalid("native activity import bundle identity is invalid"));
        }
        let mut records = Vec::new();
        let mut previous = 0;
        for (metadata, body) in bundle.headers.iter().zip(&bundle.bodies) {
            let expected: ImportedActivityHeader =
                serde_json::from_str(metadata).map_err(storage)?;
            if metadata.len() > MAX_HEADER_BYTES
                || expected.body_bytes != u64::try_from(body.len()).map_err(storage)?
                || expected.body_sha256 != sha(body.as_bytes())
            {
                return Err(invalid(
                    "native activity import record hash or length disagrees",
                ));
            }
            let record: NativePresentationRecord = serde_json::from_str(body).map_err(storage)?;
            validate_record_source(&record, &bundle.source, bundle.through_sequence)?;
            if record.cursor.sequence <= previous
                || encoded(&header(&record))? != encoded(&expected.header)?
            {
                return Err(invalid("native activity import order or header disagrees"));
            }
            previous = record.cursor.sequence;
            records.push(record);
        }
        Ok(NativePresentationSupplement {
            source: bundle.source.clone(),
            journal_identity: bundle.journal_identity.clone(),
            through_sequence: bundle.through_sequence,
            first_observed_sequence: bundle.first_observed_sequence,
            prefix_complete: bundle.prefix_complete,
            records,
        })
    };
    checked().map_err(|error| error.to_string())
}

pub fn verify_native_display_activity_import_receipt(
    message: &echo_agent::llm::types::Message,
    import: &NativeHistoryImport,
    receipt: &NativeDisplayActivityImportReceipt,
) -> Result<(), String> {
    crate::conversation_projection::verify_native_history_import(message, import)?;
    let view = crate::conversation_projection::project_native_history_publication(
        message,
        &import.source_workspace_id,
        &import.source_conversation_id,
        &import.events,
    )?
    .ok_or_else(|| "native activity import has no original publication".to_string())?;
    if receipt.format != FORMAT
        || receipt.message_digest != sha(&encoded(message).map_err(|error| error.to_string())?)
        || receipt.original_message_serde_sha256 != import.message_content_sha256
        || view.turn_source.as_ref() != Some(&receipt.source)
        || receipt.bundle_digest.len() != 64
        || receipt.bundle.as_ref().is_some_and(|bundle| {
            bundle.digest != receipt.bundle_digest || bundle.source != receipt.source
        })
    {
        return Err(
            "native activity import receipt differs from the original Message/source".into(),
        );
    }
    Ok(())
}

/// 同一次显式复制中，后继消息仅取得已核 bundle 的小 locator。
/// `first` 来自该复制 owner 已完整核验的首个 receipt；不读取或复制其 bundle。
/// 当前 Message 的原 import/publication 仍逐条核验，不由 source hint 授予资格。
pub fn build_native_display_activity_import_locator(
    message: &echo_agent::llm::types::Message,
    import: &NativeHistoryImport,
    first: &NativeDisplayActivityImportReceipt,
) -> Result<NativeDisplayActivityImportReceipt, String> {
    let receipt = NativeDisplayActivityImportReceipt {
        format: first.format.clone(),
        message_digest: sha(&encoded(message).map_err(|error| error.to_string())?),
        original_message_serde_sha256: import.message_content_sha256.clone(),
        source: first.source.clone(),
        bundle_digest: first.bundle_digest.clone(),
        bundle: None,
    };
    verify_native_display_activity_import_receipt(message, import, &receipt)?;
    Ok(receipt)
}

/// 在原完整 import/publication verifier 通过后颁发元索引。
/// relay 只复用已保存的 bundle；本地新 bundle 逐条核当前原活动的 body digest。
pub async fn build_native_display_activity_import_receipt(
    log: &ChatEventLog,
    message: &echo_agent::llm::types::Message,
    import: &NativeHistoryImport,
    presentation: &NativePresentationSupplement,
    existing: Option<&NativeDisplayActivityImportReceipt>,
    existing_bundle: Option<&NativeDisplayActivityImportBundle>,
) -> Result<NativeDisplayActivityImportReceipt, String> {
    crate::conversation_projection::verify_native_history_import(message, import)?;
    let view = crate::conversation_projection::project_native_history_publication(
        message,
        &import.source_workspace_id,
        &import.source_conversation_id,
        &import.events,
    )?
    .ok_or_else(|| "native activity import has no approved original source".to_string())?;
    if view.turn_source.as_ref() != Some(&presentation.source) {
        return Err("native presentation import is not the Message's original source".into());
    }
    let relay = existing_bundle.or_else(|| existing.and_then(|value| value.bundle.as_ref()));
    let (verified_bundle_digest, bundle) = if let Some(bundle) = relay {
        let restored = presentation_from_native_activity_import_bundle(bundle)?;
        let existing =
            existing.ok_or_else(|| "native activity relay has no original locator".to_string())?;
        if existing.format != FORMAT
            || existing.bundle_digest != bundle.digest
            || existing.source != presentation.source
            || restored.source != presentation.source
            || encoded(&restored).map_err(|error| error.to_string())?
                != encoded(presentation).map_err(|error| error.to_string())?
        {
            return Err("native activity relay differs from its original bundle".into());
        }
        (bundle.digest.clone(), None)
    } else {
        let mut headers = Vec::new();
        let mut bodies = Vec::new();
        let mut checks = Vec::new();
        let mut previous = 0;
        for record in &presentation.records {
            validate_record_source(record, &presentation.source, presentation.through_sequence)
                .map_err(|error| error.to_string())?;
            if record.cursor.sequence <= previous {
                return Err("native activity import order is not increasing".into());
            }
            previous = record.cursor.sequence;
            let header = imported_record_header(record).map_err(|error| error.to_string())?;
            let encoded_header =
                String::from_utf8(encoded(&header).map_err(|error| error.to_string())?)
                    .map_err(|error| error.to_string())?;
            if encoded_header.len() > MAX_HEADER_BYTES {
                return Err("native activity header exceeds its budget".into());
            }
            checks.push((record.cursor.sequence, header.body_sha256.clone()));
            headers.push(encoded_header);
            bodies.push(
                String::from_utf8(encoded(record).map_err(|error| error.to_string())?)
                    .map_err(|error| error.to_string())?,
            );
        }
        let database = log
            .store
            .get()
            .map_err(|error| error.to_string())?
            .database()
            .clone();
        let source = presentation.source.clone();
        let generation = presentation.journal_identity.clone();
        let through = presentation.through_sequence;
        database
            .read(None, move |connection| {
                Ok((|| -> Result<(), ChatEventLogError> {
                    super::native_display::verify_display_source_in_connection(
                        connection, &source,
                    )?;
                    let scope = chat_event_scope(&source.workspace_id, &source.conversation_id);
                    if read_chat_generation(connection, &scope)?.as_ref() != Some(&generation)
                        || current_chat_position(connection, &scope)? < through
                    {
                        return Err(ChatEventLogError::NativeHistoryReadChanged);
                    }
                    let retained_count:i64=connection.query_row(
                        "SELECT COUNT(*) FROM echo_product_chat_control WHERE workspace_id=?1 AND conversation_id=?2
                         AND control_kind=?3 AND status=?4 AND position<=?5",
                        params![source.workspace_id,source.conversation_id,KIND,partition(&source.root_turn_id),encode_sequence(through).as_slice()],
                        |row|row.get(0),
                    ).map_err(storage)?;
                    if u64::try_from(retained_count).map_err(storage)?!=u64::try_from(checks.len()).map_err(storage)? {
                        return Err(invalid("native activity import omitted an original current record"));
                    }
                    for (sequence, digest) in checks {
                        let id = format!(
                            "{PREFIX}{}:{sequence:016x}",
                            partition(&source.root_turn_id)
                        );
                        let row =
                            read_bounded_control(connection, &scope, &id)?.ok_or_else(|| {
                                storage("imported activity is absent from original current records")
                            })?;
                        let stored: StoredActivity =
                            serde_json::from_value(row.payload).map_err(storage)?;
                        if row.control_kind != KIND || stored.body_sha256 != digest {
                            return Err(invalid(
                                "imported activity was not the original projected record",
                            ));
                        }
                        validate_body_header(connection, &stored)?;
                    }
                    Ok(())
                })())
            })
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let mut bundle = NativeDisplayActivityImportBundle {
            digest: String::new(),
            source: presentation.source.clone(),
            journal_identity: presentation.journal_identity.clone(),
            through_sequence: presentation.through_sequence,
            first_observed_sequence: presentation.first_observed_sequence,
            prefix_complete: presentation.prefix_complete,
            headers,
            bodies,
        };
        bundle.digest = bundle_digest(&bundle).map_err(|error| error.to_string())?;
        (bundle.digest.clone(), Some(bundle))
    };
    let receipt = NativeDisplayActivityImportReceipt {
        format: FORMAT.into(),
        message_digest: sha(&encoded(message).map_err(|error| error.to_string())?),
        original_message_serde_sha256: import.message_content_sha256.clone(),
        source: presentation.source.clone(),
        bundle_digest: verified_bundle_digest,
        bundle,
    };
    verify_native_display_activity_import_receipt(message, import, &receipt)?;
    Ok(receipt)
}

#[derive(Debug, Clone)]
struct ImportContext {
    holder: String,
    source: NativeTurnSource,
    digest: String,
    generation: JournalIdentity,
    through: u64,
    first: u64,
    prefix: bool,
    headers_reference: String,
    record_count: u64,
}
async fn nodes(
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    conversation: &str,
    snapshot: &str,
    message: &str,
    paths: &[String],
    cancel: &CancellationToken,
) -> Result<BTreeMap<String, StoreHistoryMetadataNode>, ChatEventLogError> {
    if cancel.is_cancelled() {
        return Err(ChatEventLogError::NativeHistoryReadCancelled);
    }
    let result = store
        .get_history_metadata_nodes(
            context,
            StoreHistoryMetadataNodesRequest {
                conversation_id: conversation.into(),
                snapshot: snapshot.into(),
                selectors: paths
                    .iter()
                    .map(|path| StoreHistoryMetadataSelector {
                        message_id: message.into(),
                        path: path.clone(),
                    })
                    .collect(),
                byte_budget: MAX_PAGE_BYTES,
            },
        )
        .await
        .map_err(storage)?;
    if result.snapshot.snapshot_id != snapshot {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let mut values = BTreeMap::new();
    for row in result.items {
        if row.message_id != message {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        if let Some(node) = row.node {
            values.insert(row.path, node);
        }
    }
    Ok(values)
}
async fn scalar(
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    conversation: &str,
    snapshot: &str,
    node: &StoreHistoryMetadataNode,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, ChatEventLogError> {
    if cancel.is_cancelled() {
        return Err(ChatEventLogError::NativeHistoryReadCancelled);
    }
    match node.value.as_ref() {
        Some(StoreHistoryField::Loaded { value, .. }) => Ok(value.clone()),
        Some(StoreHistoryField::Deferred { reference }) => {
            if reference
                .bytes
                .is_none_or(|bytes| bytes > MAX_HEADER_BYTES as u64)
            {
                return Err(invalid("native activity metadata scalar exceeds its bound"));
            }
            let chunk = store
                .read_history_content(
                    context,
                    StoreHistoryContentRequest {
                        conversation_id: conversation.into(),
                        snapshot: snapshot.into(),
                        reference: reference.reference.clone(),
                        cursor: None,
                        limit: MAX_HEADER_BYTES,
                    },
                )
                .await
                .map_err(storage)?;
            if !chunk.complete || chunk.next_cursor.is_some() {
                return Err(invalid("native activity metadata scalar was incomplete"));
            }
            if node.kind == StoreHistoryMetadataKind::Text {
                Ok(serde_json::Value::String(chunk.content))
            } else {
                serde_json::from_str(&chunk.content).map_err(storage)
            }
        }
        _ => Err(invalid(
            "native activity metadata is not a loaded original scalar",
        )),
    }
}
fn source_paths(prefix: &str) -> Vec<String> {
    [
        "workspace_id",
        "conversation_id",
        "root_turn_id",
        "turn_id",
        "execution_id",
    ]
    .into_iter()
    .map(|field| format!("{prefix}/source/{field}"))
    .collect()
}
async fn source_from_nodes(
    store: &dyn ConversationStore,
    ctx: PersistenceCallContext,
    conversation: &str,
    snapshot: &str,
    prefix: &str,
    values: &BTreeMap<String, StoreHistoryMetadataNode>,
    cancel: &CancellationToken,
) -> Result<NativeTurnSource, ChatEventLogError> {
    let mut fields = Vec::new();
    for path in source_paths(prefix) {
        let node = values
            .get(&path)
            .ok_or_else(|| invalid("native activity import source is missing"))?;
        let value = scalar(store, ctx, conversation, snapshot, node, cancel).await?;
        fields.push(
            value
                .as_str()
                .ok_or_else(|| invalid("native activity source field is not text"))?
                .to_string(),
        );
    }
    let mut take = fields.into_iter();
    Ok(NativeTurnSource {
        workspace_id: take
            .next()
            .ok_or_else(|| invalid("source workspace missing"))?,
        conversation_id: take
            .next()
            .ok_or_else(|| invalid("source conversation missing"))?,
        root_turn_id: take.next().ok_or_else(|| invalid("source root missing"))?,
        turn_id: take.next().ok_or_else(|| invalid("source turn missing"))?,
        execution_id: take
            .next()
            .ok_or_else(|| invalid("source execution missing"))?,
    })
}
async fn import_context(
    store: &dyn ConversationStore,
    ctx: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    source: &NativeTurnSource,
    cancel: &CancellationToken,
) -> Result<ImportContext, ChatEventLogError> {
    let snapshot = &selection.scope.store_snapshot;
    let mut paths = source_paths(IMPORT_ROOT);
    paths.extend(
        [
            "format",
            "message_digest",
            "original_message_serde_sha256",
            "bundle_digest",
        ]
        .into_iter()
        .map(|field| format!("{IMPORT_ROOT}/{field}")),
    );
    let values = nodes(
        store,
        ctx,
        &snapshot.conversation_id,
        &snapshot.snapshot_id,
        &selection.selector.message_id,
        &paths,
        cancel,
    )
    .await?;
    let mut text = BTreeMap::new();
    for field in [
        "format",
        "message_digest",
        "original_message_serde_sha256",
        "bundle_digest",
    ] {
        let path = format!("{IMPORT_ROOT}/{field}");
        let node = values
            .get(&path)
            .ok_or_else(|| invalid("native activity import locator is missing"))?;
        let value = scalar(
            store,
            ctx,
            &snapshot.conversation_id,
            &snapshot.snapshot_id,
            node,
            cancel,
        )
        .await?;
        text.insert(
            field,
            value
                .as_str()
                .ok_or_else(|| invalid("native activity import locator is not text"))?
                .to_string(),
        );
    }
    let original = match &selection.selector.import {
        NativeProvenanceField::Present { header, .. } => match &header.message_content_sha256 {
            StoreHistoryField::Loaded { value, .. } => Some(value),
            _ => None,
        },
        _ => None,
    };
    if text.get("format").map(String::as_str) != Some(FORMAT)
        || text.get("message_digest") != Some(&selection.selector.manifest.message_digest)
        || text.get("original_message_serde_sha256") != original
        || &source_from_nodes(
            store,
            ctx,
            &snapshot.conversation_id,
            &snapshot.snapshot_id,
            IMPORT_ROOT,
            &values,
            cancel,
        )
        .await?
            != source
    {
        return Err(invalid(
            "native activity locator does not bind the original Message/source",
        ));
    }
    let digest = text
        .get("bundle_digest")
        .cloned()
        .ok_or_else(|| invalid("activity bundle digest missing"))?;
    resolve_import_context(
        store,
        ctx,
        &snapshot.conversation_id,
        &snapshot.snapshot_id,
        source,
        &digest,
        cancel,
    )
    .await
}
async fn resolve_import_context(
    store: &dyn ConversationStore,
    ctx: PersistenceCallContext,
    conversation: &str,
    snapshot: &str,
    source: &NativeTurnSource,
    digest: &str,
    cancel: &CancellationToken,
) -> Result<ImportContext, ChatEventLogError> {
    let holder = if let Some(compact) = crate::state::TranscriptStore::for_store(store) {
        compact
            .history_activity_bundle_holder(ctx, conversation, snapshot, digest)
            .await
    } else {
        let sqlite = store
            .transaction_participant()
            .and_then(|value| value.downcast_ref::<SqliteConversationStore>())
            .ok_or_else(|| {
                invalid("native activity import indexed lookup is unsupported by this Store")
            })?;
        sqlite
            .bounded_history_metadata_holder(
                ctx,
                conversation,
                snapshot,
                &format!("{BUNDLE_ROOT}/digest"),
                digest,
            )
            .await
    }
    .map_err(storage)?
    .ok_or_else(|| invalid("native activity import bundle holder is missing"))?;
    let mut paths = source_paths(BUNDLE_ROOT);
    paths.extend(
        [
            "digest",
            "journal_identity",
            "through_sequence",
            "first_observed_sequence",
            "prefix_complete",
            "headers",
            "bodies",
        ]
        .into_iter()
        .map(|field| format!("{BUNDLE_ROOT}/{field}")),
    );
    let values = nodes(store, ctx, conversation, snapshot, &holder, &paths, cancel).await?;
    if &source_from_nodes(
        store,
        ctx,
        conversation,
        snapshot,
        BUNDLE_ROOT,
        &values,
        cancel,
    )
    .await?
        != source
    {
        return Err(invalid("native activity bundle belongs to another source"));
    }
    let mut scalars = BTreeMap::new();
    for field in [
        "digest",
        "journal_identity",
        "through_sequence",
        "first_observed_sequence",
        "prefix_complete",
    ] {
        let path = format!("{BUNDLE_ROOT}/{field}");
        let node = values
            .get(&path)
            .ok_or_else(|| invalid("native activity bundle header is missing"))?;
        scalars.insert(
            field,
            scalar(store, ctx, conversation, snapshot, node, cancel).await?,
        );
    }
    if scalars.get("digest").and_then(serde_json::Value::as_str) != Some(digest) {
        return Err(invalid("native activity bundle digest locator disagrees"));
    }
    let generation = JournalIdentity::parse(
        scalars
            .get("journal_identity")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| invalid("activity import generation missing"))?,
    )
    .map_err(storage)?;
    let through = scalars
        .get("through_sequence")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| invalid("activity import through position missing"))?;
    let first = scalars
        .get("first_observed_sequence")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| invalid("activity import first position missing"))?;
    let prefix = scalars
        .get("prefix_complete")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| invalid("activity import prefix status missing"))?;
    let headers = values
        .get(&format!("{BUNDLE_ROOT}/headers"))
        .ok_or_else(|| invalid("activity headers index missing"))?;
    let bodies = values
        .get(&format!("{BUNDLE_ROOT}/bodies"))
        .ok_or_else(|| invalid("activity bodies index missing"))?;
    let count = headers
        .child_count
        .as_deref()
        .ok_or_else(|| invalid("activity headers count missing"))?
        .parse::<u64>()
        .map_err(storage)?;
    if headers.kind != StoreHistoryMetadataKind::Array
        || bodies.kind != StoreHistoryMetadataKind::Array
        || bodies.child_count.as_ref() != headers.child_count.as_ref()
        || first != 1
    {
        return Err(invalid("native activity bundle counts/coverage disagree"));
    }
    Ok(ImportContext {
        holder,
        source: source.clone(),
        digest: digest.into(),
        generation,
        through,
        first,
        prefix,
        headers_reference: headers.reference.clone(),
        record_count: count,
    })
}

fn physical_text_ref(
    node: &StoreHistoryMetadataNode,
) -> Result<StoreHistoryContentRef, ChatEventLogError> {
    match node.value.as_ref() {
        Some(StoreHistoryField::Loaded { reference, .. })
        | Some(StoreHistoryField::Deferred { reference })
            if node.kind == StoreHistoryMetadataKind::Text =>
        {
            Ok(reference.clone())
        }
        _ => Err(invalid(
            "native activity body is not its original Text leaf",
        )),
    }
}
async fn import_body_node(
    store: &dyn ConversationStore,
    ctx: PersistenceCallContext,
    conversation: &str,
    snapshot: &str,
    import: &ImportContext,
    position: u64,
    cancel: &CancellationToken,
) -> Result<StoreHistoryMetadataNode, ChatEventLogError> {
    if position >= import.record_count {
        return Err(invalid(
            "native activity import position is outside its bundle",
        ));
    }
    let path = format!("{BUNDLE_ROOT}/bodies/{position}");
    nodes(
        store,
        ctx,
        conversation,
        snapshot,
        &import.holder,
        std::slice::from_ref(&path),
        cancel,
    )
    .await?
    .remove(&path)
    .ok_or_else(|| invalid("native activity import body index has a gap"))
}
fn check_import_header(
    header: &ImportedActivityHeader,
    import: &ImportContext,
    reference: &StoreHistoryContentRef,
) -> Result<(), ChatEventLogError> {
    if header.header.scope.workspace_id != import.source.workspace_id
        || header.header.scope.conversation_id.as_deref()
            != Some(import.source.conversation_id.as_str())
        || header.header.scope.root_turn_id != import.source.root_turn_id
        || header.header.cursor.stream_id
            != stream_id(
                &import.source.workspace_id,
                Some(&import.source.conversation_id),
                &import.source.root_turn_id,
            )?
        || header.header.cursor.sequence == 0
        || header.header.cursor.sequence > import.through
        || reference.bytes != Some(header.body_bytes)
        || reference.sha256.as_ref() != Some(&header.body_sha256)
    {
        return Err(invalid("imported activity header/body reference changed"));
    }
    Ok(())
}
async fn imported_page(
    _log: &ChatEventLog,
    store: &dyn ConversationStore,
    ctx: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    source: &NativeTurnSource,
    request: NativeDisplayActivityRequest,
    cancel: &CancellationToken,
) -> Result<NativeDisplayActivityPage, ChatEventLogError> {
    let snapshot = &selection.scope.store_snapshot;
    let import = import_context(store, ctx, selection, source, cancel).await?;
    let mut cursor = match request.after.as_deref() {
        Some(value) => parse::<ImportCursor>("ndai1", value)?,
        None => ImportCursor {
            source: source.clone(),
            bundle_digest: import.digest.clone(),
            snapshot_sha256: sha(snapshot.snapshot_id.as_bytes()),
            message_id: selection.selector.message_id.clone(),
            header_after: None,
            next_position: 0,
        },
    };
    if cursor.source != *source
        || cursor.bundle_digest != import.digest
        || cursor.snapshot_sha256 != sha(snapshot.snapshot_id.as_bytes())
        || cursor.message_id != selection.selector.message_id
        || cursor.next_position > import.record_count
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let mut result = NativeDisplayActivityPage {
        source: source.clone(),
        journal_identity: import.generation.clone(),
        through_sequence: import.through,
        first_observed_sequence: import.first,
        prefix_complete: import.prefix,
        items: Vec::new(),
        has_more: cursor.next_position < import.record_count,
        next_after: None,
        complete: false,
        pending_detail_count: 0,
    };
    while result.items.len() < request.limit && cursor.next_position < import.record_count {
        let page = store
            .get_history_metadata_page(
                ctx,
                StoreHistoryMetadataPageRequest {
                    conversation_id: snapshot.conversation_id.clone(),
                    snapshot: snapshot.snapshot_id.clone(),
                    reference: import.headers_reference.clone(),
                    after: cursor.header_after.clone(),
                    limit: 1,
                    byte_budget: MAX_PAGE_BYTES,
                },
            )
            .await
            .map_err(storage)?;
        if page.message_id != import.holder
            || page.snapshot.snapshot_id != snapshot.snapshot_id
            || page.items.len() != 1
        {
            return Err(invalid(
                "native activity import header page lost its current holder",
            ));
        }
        let node = page
            .items
            .first()
            .ok_or_else(|| invalid("native activity header page empty"))?;
        if node.position.parse::<u64>().map_err(storage)? != cursor.next_position {
            return Err(invalid(
                "native activity header position skipped its original index",
            ));
        }
        let value = scalar(
            store,
            ctx,
            &snapshot.conversation_id,
            &snapshot.snapshot_id,
            node,
            cancel,
        )
        .await?;
        let expected_header: ImportedActivityHeader = serde_json::from_str(
            value
                .as_str()
                .ok_or_else(|| invalid("native activity header is not text"))?,
        )
        .map_err(storage)?;
        let body_node = import_body_node(
            store,
            ctx,
            &snapshot.conversation_id,
            &snapshot.snapshot_id,
            &import,
            cursor.next_position,
            cancel,
        )
        .await?;
        let reference = physical_text_ref(&body_node)?;
        check_import_header(&expected_header, &import, &reference)?;
        let body_token = ImportedBodyToken {
            format: FORMAT.into(),
            source: source.clone(),
            snapshot_sha256: sha(snapshot.snapshot_id.as_bytes()),
            message_id: selection.selector.message_id.clone(),
            version_id: selection.selector.manifest.version_id.clone(),
            message_digest: selection.selector.manifest.message_digest.clone(),
            bundle_digest: import.digest.clone(),
            position: cursor.next_position,
            content_ref: reference.clone(),
            bytes: expected_header.body_bytes,
            sha256: expected_header.body_sha256.clone(),
        };
        let item = if expected_header.body_bytes <= INLINE_BYTES as u64 {
            let content = store
                .read_history_content(
                    ctx,
                    StoreHistoryContentRequest {
                        conversation_id: snapshot.conversation_id.clone(),
                        snapshot: snapshot.snapshot_id.clone(),
                        reference: reference.reference.clone(),
                        cursor: None,
                        limit: INLINE_BYTES,
                    },
                )
                .await
                .map_err(storage)?;
            if !content.complete || sha(content.content.as_bytes()) != expected_header.body_sha256 {
                return Err(invalid(
                    "native activity inline import body is incomplete or corrupt",
                ));
            }
            let record: NativePresentationRecord =
                serde_json::from_str(&content.content).map_err(storage)?;
            validate_record_source(&record, source, import.through)?;
            if encoded(&header(&record))? != encoded(&expected_header.header)? {
                return Err(invalid("native activity inline import header changed"));
            }
            NativeDisplayActivityItem::Inline { record }
        } else {
            NativeDisplayActivityItem::Deferred {
                header: expected_header.header,
                body_ref: NativeDisplayActivityBodyRef {
                    reference: token("ndabi1", &body_token)?,
                    bytes: body_token.bytes,
                    sha256: body_token.sha256.clone(),
                    codec: "json".into(),
                },
            }
        };
        let deferred = matches!(item, NativeDisplayActivityItem::Deferred { .. });
        result.items.push(item);
        let reserve = token("ndai1", &cursor)?.len().saturating_add(64);
        if encoded(&result)?.len().saturating_add(reserve) > request.byte_budget {
            result.items.pop();
            if result.items.is_empty() {
                return Err(invalid(
                    "one native import activity identity exceeds its page budget",
                ));
            }
            break;
        }
        if deferred {
            result.pending_detail_count += 1;
        }
        cursor.next_position = cursor
            .next_position
            .checked_add(1)
            .ok_or_else(|| invalid("activity import position overflow"))?;
        cursor.header_after = page.next_after;
        if page.has_more != (cursor.next_position < import.record_count) {
            return Err(invalid(
                "native activity import count/continuation disagree",
            ));
        }
    }
    result.has_more = cursor.next_position < import.record_count;
    if result.has_more {
        result.next_after = Some(token("ndai1", &cursor)?);
    }
    result.complete = !result.has_more && result.pending_detail_count == 0;
    validate_store_snapshot(store, ctx, selection, cancel).await?;
    if encoded(&result)?.len() > request.byte_budget {
        return Err(invalid("activity import page exceeds its byte budget"));
    }
    Ok(result)
}

/// 显式复制/Fork 使用的全量 bundle 读取；普通 UI 小页不调用。
/// 此函数返回原元数据，不授予 publication；调用方随后必须调用原 import verifier/builder。
pub async fn read_native_activity_import_bundle_full(
    store: &dyn ConversationStore,
    ctx: PersistenceCallContext,
    conversation_id: &str,
    snapshot: &str,
    receipt: &NativeDisplayActivityImportReceipt,
    cancel: &CancellationToken,
) -> Result<NativeDisplayActivityImportBundle, ChatEventLogError> {
    if receipt.format != FORMAT {
        return Err(invalid("native activity import receipt format is invalid"));
    }
    let import = resolve_import_context(
        store,
        ctx,
        conversation_id,
        snapshot,
        &receipt.source,
        &receipt.bundle_digest,
        cancel,
    )
    .await?;
    let mut headers = Vec::new();
    let mut bodies = Vec::new();
    let mut after = None;
    for position in 0..import.record_count {
        let page = store
            .get_history_metadata_page(
                ctx,
                StoreHistoryMetadataPageRequest {
                    conversation_id: conversation_id.into(),
                    snapshot: snapshot.into(),
                    reference: import.headers_reference.clone(),
                    after,
                    limit: 1,
                    byte_budget: MAX_PAGE_BYTES,
                },
            )
            .await
            .map_err(storage)?;
        if page.message_id != import.holder || page.items.len() != 1 {
            return Err(invalid("native activity full import header gap"));
        }
        let node = page
            .items
            .first()
            .ok_or_else(|| invalid("native activity full header empty"))?;
        if node.position.parse::<u64>().map_err(storage)? != position {
            return Err(invalid("native activity full import position gap"));
        }
        let value = scalar(store, ctx, conversation_id, snapshot, node, cancel).await?;
        let text = value
            .as_str()
            .ok_or_else(|| invalid("native activity import header is not text"))?
            .to_string();
        let header: ImportedActivityHeader = serde_json::from_str(&text).map_err(storage)?;
        let body = import_body_node(
            store,
            ctx,
            conversation_id,
            snapshot,
            &import,
            position,
            cancel,
        )
        .await?;
        let reference = physical_text_ref(&body)?;
        check_import_header(&header, &import, &reference)?;
        let mut cursor = None;
        let mut content = String::new();
        loop {
            if cancel.is_cancelled() {
                return Err(ChatEventLogError::NativeHistoryReadCancelled);
            }
            let chunk = store
                .read_history_content(
                    ctx,
                    StoreHistoryContentRequest {
                        conversation_id: conversation_id.into(),
                        snapshot: snapshot.into(),
                        reference: reference.reference.clone(),
                        cursor,
                        limit: 65536,
                    },
                )
                .await
                .map_err(storage)?;
            let accumulated = u64::try_from(content.len())
                .map_err(storage)?
                .checked_add(u64::try_from(chunk.content.len()).map_err(storage)?)
                .ok_or_else(|| invalid("native activity full import size overflow"))?;
            if chunk.reference != reference.reference
                || chunk.bytes != header.body_bytes
                || accumulated > header.body_bytes
                || chunk.content.len() > 65536
                || chunk.complete != (accumulated == header.body_bytes)
                || (!chunk.complete && chunk.content.is_empty())
            {
                return Err(invalid(
                    "native activity full import body lost bounded progress/identity",
                ));
            }
            content.try_reserve(chunk.content.len()).map_err(storage)?;
            content.push_str(&chunk.content);
            if chunk.complete {
                if chunk.next_cursor.is_some() {
                    return Err(invalid("complete activity import body retained a cursor"));
                }
                break;
            }
            cursor = Some(
                chunk
                    .next_cursor
                    .ok_or_else(|| invalid("activity import body made no cursor progress"))?,
            );
        }
        if u64::try_from(content.len()).map_err(storage)? != header.body_bytes
            || sha(content.as_bytes()) != header.body_sha256
        {
            return Err(invalid("native activity full import body digest mismatch"));
        }
        headers.push(text);
        bodies.push(content);
        after = page.next_after;
    }
    let bundle = NativeDisplayActivityImportBundle {
        digest: import.digest,
        source: import.source,
        journal_identity: import.generation,
        through_sequence: import.through,
        first_observed_sequence: import.first,
        prefix_complete: import.prefix,
        headers,
        bodies,
    };
    presentation_from_native_activity_import_bundle(&bundle).map_err(storage)?;
    Ok(bundle)
}

#[expect(
    clippy::too_many_arguments,
    reason = "the imported reader uses the same approval and paging inputs as the ordinary reader"
)]
async fn imported_body_chunk(
    log: &ChatEventLog,
    store: &dyn ConversationStore,
    ctx: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    reference: &str,
    cursor: Option<String>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<StoreHistoryContentChunk, ChatEventLogError> {
    let body: ImportedBodyToken = parse("ndabi1", reference)?;
    if body.format != FORMAT
        || body.snapshot_sha256 != sha(selection.scope.store_snapshot.snapshot_id.as_bytes())
        || body.message_id != selection.selector.message_id
        || body.version_id != selection.selector.manifest.version_id
        || body.message_digest != selection.selector.manifest.message_digest
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    approve_source(log, store, ctx, selection, &body.source, cancel).await?;
    let import = import_context(store, ctx, selection, &body.source, cancel).await?;
    if import.digest != body.bundle_digest {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let snapshot = &selection.scope.store_snapshot;
    let node = import_body_node(
        store,
        ctx,
        &snapshot.conversation_id,
        &snapshot.snapshot_id,
        &import,
        body.position,
        cancel,
    )
    .await?;
    let expected = physical_text_ref(&node)?;
    if expected.reference != body.content_ref.reference
        || expected.bytes != Some(body.bytes)
        || expected.sha256.as_ref() != Some(&body.sha256)
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let (physical_cursor, offset) = match cursor {
        None => (None, 0),
        Some(value) => {
            let cursor: ImportedBodyCursor = parse("ndaci1", &value)?;
            if cursor.reference_sha256 != sha(reference.as_bytes()) || cursor.offset >= body.bytes {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            (Some(cursor.physical_cursor), cursor.offset)
        }
    };
    let result = store
        .read_history_content(
            ctx,
            StoreHistoryContentRequest {
                conversation_id: snapshot.conversation_id.clone(),
                snapshot: snapshot.snapshot_id.clone(),
                reference: expected.reference.clone(),
                cursor: physical_cursor,
                limit,
            },
        )
        .await
        .map_err(storage)?;
    let length = u64::try_from(result.content.len()).map_err(storage)?;
    let next = offset
        .checked_add(length)
        .ok_or_else(|| invalid("native imported activity body cursor overflow"))?;
    if result.reference != expected.reference
        || result.bytes != body.bytes
        || length > limit as u64
        || next > body.bytes
        || result.complete != (next == body.bytes)
        || result.complete != result.next_cursor.is_none()
        || (!result.complete && length == 0)
    {
        return Err(invalid(
            "native imported activity body chunk lost its bounded identity/progress",
        ));
    }
    let next_cursor = result
        .next_cursor
        .as_ref()
        .map(|physical_cursor| {
            token(
                "ndaci1",
                &ImportedBodyCursor {
                    reference_sha256: sha(reference.as_bytes()),
                    physical_cursor: physical_cursor.clone(),
                    offset: next,
                },
            )
        })
        .transpose()?;
    validate_store_snapshot(store, ctx, selection, cancel).await?;
    Ok(StoreHistoryContentChunk {
        reference: reference.into(),
        bytes: body.bytes,
        next_cursor,
        ..result
    })
}

#[cfg(test)]
#[path = "native_display_activity_tests.rs"]
mod tests;
