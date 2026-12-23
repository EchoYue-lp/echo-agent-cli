//! Current HITL waits are projections of the original request/outcome facts.
//! Live transports keep only their sender/deadline and this immutable receipt.
use super::*;
use crate::hitl::{HitlRequestIdentity, HitlRequestKind, HitlRequestOutcome};
use echo_agent::human_loop::{HumanLoopKind, HumanLoopRequest};
use echo_agent::sqlite::rusqlite::{Connection, OptionalExtension, params};

const FORMAT: &str = "echo-hitl-current-v1";
const SOURCE_KIND: &str = "hitl_source";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitlRequestStatus {
    Pending,
    Settled,
    Unknown,
}

#[cfg(test)]
#[path = "hitl_current_tests.rs"]
mod tests;

impl HitlRequestStatus {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Settled => "settled",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestSource {
    event_id: String,
    content_hash: String,
    sequence: u64,
    content_id: String,
    payload_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentWait {
    format: String,
    identity: HitlRequestIdentity,
    generation: String,
    source: RequestSource,
    status: HitlRequestStatus,
    outcome: Option<HitlRequestOutcome>,
    through_sequence: u64,
}

/// A value-only locator minted from a committed original request. It retains no
/// database, execution lease, transport, answer, prompt or tool arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitlRequestReceipt {
    pub identity: HitlRequestIdentity,
    database_path: PathBuf,
    database_id: String,
    generation: String,
    source: RequestSource,
}

#[derive(Debug, Clone)]
pub struct HitlRequestAdmission {
    pub envelope: ChatEventEnvelope,
    pub receipt: HitlRequestReceipt,
}

#[derive(Debug, Clone)]
pub struct HitlRequestSnapshot {
    pub receipt: HitlRequestReceipt,
    pub status: HitlRequestStatus,
    pub outcome: Option<HitlRequestOutcome>,
    pub revision: u64,
}

#[derive(Debug, Clone)]
pub struct HitlRequestPage {
    pub requests: Vec<HitlRequestSnapshot>,
    pub next_after: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Clone)]
pub struct HitlScopePage {
    pub conversations: Vec<String>,
    pub next_after: Option<String>,
    pub has_more: bool,
}

fn required(value: Option<&str>) -> Result<&str, ChatEventLogError> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ChatEventLogError::InvalidIdentity("HITL lacks its original scope".into()))
}

fn address(identity: &HitlRequestIdentity) -> Result<(&str, &str, &str, &str), ChatEventLogError> {
    if identity.request_id.trim().is_empty() || identity.response_target.trim().is_empty() {
        return Err(ChatEventLogError::InvalidIdentity(
            "HITL lacks its exact request/response pair".into(),
        ));
    }
    Ok((
        required(identity.scope.workspace_id.as_deref())?,
        required(identity.scope.conversation_id.as_deref())?,
        required(identity.scope.root_turn_id.as_deref())?,
        required(identity.scope.turn_id.as_deref())?,
    ))
}

fn key(identity: &HitlRequestIdentity) -> Result<String, ChatEventLogError> {
    let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(identity)
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
    Ok(format!("hitl:{}", digest(&bytes)))
}

fn source_key(identity: &HitlRequestIdentity) -> Result<String, ChatEventLogError> {
    Ok(format!("{}:source", key(identity)?))
}

fn payload_hash(event: &ChatDriverEvent) -> Result<String, ChatEventLogError> {
    echo_agent::utils::canonical_json::canonical_json_bytes(event)
        .map(|bytes| digest(&bytes))
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))
}

fn current_generation(
    connection: &Connection,
    scope: &ChatEventScope,
) -> Result<Option<JournalIdentity>, ChatEventLogError> {
    let generation = read_chat_generation(connection, scope)?;
    if generation.is_none() {
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM echo_product_chat_control
            WHERE workspace_id=?1 AND conversation_id=?2 AND control_kind='hitl')",
                params![scope.workspace_id(), scope.conversation_id()],
                |row| row.get(0),
            )
            .map_err(|error| storage_error("check current HITL generation gap", error))?;
        if exists {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
    }
    Ok(generation)
}

fn request_identity(event: &ChatDriverEvent) -> Option<&HitlRequestIdentity> {
    match event {
        ChatDriverEvent::ApprovalRequest {
            identity: Some(identity),
            ..
        }
        | ChatDriverEvent::InputRequest {
            identity: Some(identity),
            ..
        }
        | ChatDriverEvent::SelectionRequest {
            identity: Some(identity),
            ..
        } => Some(identity),
        _ => None,
    }
}

fn validate_source_pin(
    connection: &Connection,
    scope: &ChatEventScope,
    record: &CurrentWait,
) -> Result<(), ChatEventLogError> {
    type SourcePinRow = (String, String, Vec<u8>, String, Option<String>, i64, i64);
    let pin: Option<SourcePinRow> = connection.query_row(
        "SELECT p.control_kind,p.status,p.position,p.payload_content_id,p.turn_id,b.byte_length,length(b.payload)
         FROM echo_product_chat_control p JOIN echo_agent_content_blob b ON b.content_id=p.payload_content_id
         WHERE p.workspace_id=?1 AND p.conversation_id=?2 AND p.control_id=?3",
        params![scope.workspace_id(),scope.conversation_id(),source_key(&record.identity)?],
        |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?)))
        .optional().map_err(|error|storage_error("read exact HITL source pin",error))?;
    let (_, _, root, turn) = address(&record.identity)?;
    let expected_id = stable_event_id(
        &stream_id(scope.workspace_id(), Some(scope.conversation_id()), root)?,
        record.source.sequence,
        &record.source.content_hash,
    );
    let valid = pin.is_some_and(
        |(kind, event, position, content, pin_turn, bytes, actual)| {
            kind == SOURCE_KIND
                && event == record.source.event_id
                && content == record.source.content_id
                && decode_sequence_bytes(&position).ok() == Some(record.source.sequence)
                && pin_turn.as_deref() == Some(turn)
                && bytes > 0
                && bytes == actual
        },
    );
    if !valid || record.source.sequence == 0 || expected_id != record.source.event_id {
        return Err(ChatEventLogError::Storage(
            "HITL current request differs from its retained original source".into(),
        ));
    }
    Ok(())
}

fn load(
    connection: &Connection,
    scope: &ChatEventScope,
    identity: &HitlRequestIdentity,
    generation: &JournalIdentity,
) -> Result<Option<(ChatControlSnapshot, CurrentWait)>, ChatEventLogError> {
    let Some(row) = read_control(connection, scope, &key(identity)?)? else {
        return Ok(None);
    };
    let record: CurrentWait = serde_json::from_value(row.payload.clone())
        .map_err(|error| storage_error("decode current HITL request", error))?;
    let (workspace, conversation, _, turn) = address(identity)?;
    if record.format != FORMAT
        || record.identity != *identity
        || workspace != scope.workspace_id()
        || conversation != scope.conversation_id()
        || row.control_kind != CHAT_CONTROL_HITL
        || row.revision == 0
        || row.turn_id.as_deref() != Some(turn)
        || row.status != record.status.name()
        || row.position != Some(record.through_sequence)
        || record.through_sequence < record.source.sequence
        || (record.status == HitlRequestStatus::Settled) != record.outcome.is_some()
        || record
            .outcome
            .is_some_and(|outcome| !outcome.matches_kind(identity.kind))
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "current HITL metadata has foreign or inconsistent identity".into(),
        ));
    }
    if record.generation != generation.as_str() {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    validate_source_pin(connection, scope, &record)?;
    Ok(Some((row, record)))
}

fn write(
    connection: &Connection,
    scope: &ChatEventScope,
    record: &CurrentWait,
    revision: Option<u64>,
) -> Result<ChatControlSnapshot, ChatEventLogError> {
    let (_, _, _, turn) = address(&record.identity)?;
    write_control(
        connection,
        scope,
        &ChatControlWrite {
            control_id: &key(&record.identity)?,
            turn_id: Some(turn),
            control_kind: CHAT_CONTROL_HITL,
            status: record.status.name(),
            payload: serde_json::to_value(record)
                .map_err(|error| storage_error("encode current HITL", error))?,
            position: Some(record.through_sequence),
            expected_revision: revision,
        },
    )
}

/// Fold only actual original app request/outcome events in their existing SQL transaction.
pub(super) fn commit(
    connection: &Connection,
    scope: &ChatEventScope,
    event: &ChatEventEnvelope,
    source_content_id: &str,
) -> Result<(), ChatEventLogError> {
    if let Some(identity) = request_identity(&event.payload) {
        let generation = read_chat_generation(connection, scope)?
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let hash = payload_hash(&event.payload)?;
        if let Some((_, current)) = load(connection, scope, identity, &generation)? {
            if current.source.payload_sha256 != hash || current.status != HitlRequestStatus::Pending
            {
                return Err(ChatEventLogError::InvalidEvent(
                    "HITL pair already has another request or settlement".into(),
                ));
            }
            return Ok(());
        }
        let (_, _, _, turn) = address(identity)?;
        let record = CurrentWait {
            format: FORMAT.into(),
            identity: identity.clone(),
            generation: generation.as_str().into(),
            source: RequestSource {
                event_id: event.event_id.clone(),
                content_hash: event.content_hash.clone(),
                sequence: event.sequence,
                content_id: source_content_id.into(),
                payload_sha256: hash,
            },
            status: HitlRequestStatus::Pending,
            outcome: None,
            through_sequence: event.sequence,
        };
        connection.execute("INSERT INTO echo_product_chat_control(workspace_id,conversation_id,control_id,turn_id,control_kind,status,revision,position,payload_content_id)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![scope.workspace_id(),scope.conversation_id(),source_key(identity)?,turn,SOURCE_KIND,
                event.event_id,echo_agent::sqlite::encode_sequence(1).to_vec(),echo_agent::sqlite::encode_sequence(event.sequence).to_vec(),source_content_id])
            .map_err(|error|storage_error("retain original HITL request source",error))?;
        write(connection, scope, &record, None)?;
        let status = match identity.kind {
            HitlRequestKind::Approval => "waiting_approval",
            _ => "waiting_input",
        };
        apply_turn_status(connection, scope, turn, status)?;
    } else if let ChatDriverEvent::HitlRequestReleased {
        identity,
        outcome: Some(outcome),
    } = &event.payload
    {
        let generation = read_chat_generation(connection, scope)?
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        // A legacy/display-only release without a proven request does not mint
        // an operational wait or decision. It keeps its original activity fact.
        let Some((row, mut record)) = load(connection, scope, identity, &generation)? else {
            return Ok(());
        };
        if let Some(previous) = record.outcome {
            return if previous == *outcome {
                Ok(())
            } else {
                Err(ChatEventLogError::InvalidEvent(
                    "conflicting original HITL outcomes".into(),
                ))
            };
        }
        record.status = HitlRequestStatus::Settled;
        record.outcome = Some(*outcome);
        record.through_sequence = event.sequence;
        write(connection, scope, &record, Some(row.revision))?;
        let (_, _, _, turn) = address(identity)?;
        let others: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM echo_product_chat_control
            WHERE workspace_id=?1 AND conversation_id=?2 AND control_kind='hitl'
            AND status IN ('pending','unknown') AND turn_id=?3)",
                params![scope.workspace_id(), scope.conversation_id(), turn],
                |row| row.get(0),
            )
            .map_err(|error| storage_error("read other original HITL waits", error))?;
        if !others {
            apply_turn_status(connection, scope, turn, "running")?;
        }
    }
    // outcome=None is provider cleanup, never a canonical decision.
    Ok(())
}

fn snapshot(
    database: &echo_agent::sqlite::SqliteDatabase,
    row: ChatControlSnapshot,
    record: CurrentWait,
) -> HitlRequestSnapshot {
    HitlRequestSnapshot {
        receipt: HitlRequestReceipt {
            identity: record.identity,
            database_path: database.path().into(),
            database_id: database.database_id().into(),
            generation: record.generation,
            source: record.source,
        },
        status: record.status,
        outcome: record.outcome,
        revision: row.revision,
    }
}

fn checked(
    connection: &Connection,
    database: &echo_agent::sqlite::SqliteDatabase,
    receipt: &HitlRequestReceipt,
) -> Result<(ChatEventScope, ChatControlSnapshot, CurrentWait), ChatEventLogError> {
    if receipt.database_path != database.path() || receipt.database_id != database.database_id() {
        return Err(ChatEventLogError::InvalidIdentity(
            "HITL receipt belongs to another original database".into(),
        ));
    }
    let (workspace, conversation, _, _) = address(&receipt.identity)?;
    let scope = chat_event_scope(workspace, conversation);
    let generation = read_chat_generation(connection, &scope)?
        .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
    if generation.as_str() != receipt.generation {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let (row, record) = load(connection, &scope, &receipt.identity, &generation)?
        .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
    if record.source != receipt.source {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    Ok((scope, row, record))
}

fn original_source(
    connection: &Connection,
    scope: &ChatEventScope,
    record: &CurrentWait,
) -> Result<ChatEventEnvelope, ChatEventLogError> {
    let kind = match record.identity.kind {
        HitlRequestKind::Approval => "approval_request",
        HitlRequestKind::Input => "input_request",
        HitlRequestKind::Selection => "selection_request",
    };
    let bytes = native_source_refs::read_source(connection, &record.source.content_id)?;
    let mut envelope = decode_change(
        &record.source.event_id,
        record.source.sequence,
        kind,
        &bytes,
        scope.workspace_id(),
        scope.conversation_id(),
    )?;
    if request_identity(&envelope.payload) != Some(&record.identity)
        || envelope.content_hash != record.source.content_hash
        || payload_hash(&envelope.payload)? != record.source.payload_sha256
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "HITL source does not prove its original request receipt".into(),
        ));
    }
    envelope.journal_generation = Some(record.generation.clone());
    Ok(envelope)
}

/// Called under the original conversation write gate, before any new sequence,
/// cache fold, activity or source write. All log handles share that gate.
pub(super) fn existing_request(
    store: &ChatEventStore,
    generation: &JournalIdentity,
    event: &ChatDriverEvent,
) -> Result<Option<ChatEventEnvelope>, ChatEventLogError> {
    let Some(identity) = request_identity(event) else {
        return Ok(None);
    };
    let (workspace, conversation, _, _) = address(identity)?;
    let scope = chat_event_scope(workspace, conversation);
    let expected_hash = payload_hash(event)?;
    read_business(store.database(), |connection| {
        if read_chat_generation(connection, &scope)?.as_ref() != Some(generation) {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let Some((_, record)) = load(connection, &scope, identity, generation)? else {
            return Ok(None);
        };
        if record.source.payload_sha256 != expected_hash
            || record.status != HitlRequestStatus::Pending
        {
            return Err(ChatEventLogError::InvalidEvent(
                "HITL pair already has another request or settlement".into(),
            ));
        }
        original_source(connection, &scope, &record).map(Some)
    })
}

impl ChatEventLog {
    /// Discover indexed active scopes only; cold-open never runs reconciliation.
    pub fn active_hitl_scopes(
        &self,
        workspace: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<HitlScopePage, ChatEventLogError> {
        if !(1..=512).contains(&limit) || workspace.trim().is_empty() {
            return Err(ChatEventLogError::InvalidIdentity(
                "invalid HITL scope page".into(),
            ));
        }
        let read_limit = i64::try_from(limit + 1)
            .map_err(|error| storage_error("checked HITL scope page limit", error))?;
        let database = self.store.get()?.database();
        if database
            .workspace_id()
            .is_some_and(|original| original != workspace)
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "HITL discovery belongs to another original workspace".into(),
            ));
        }
        read_business(database, |connection| {
            let mut statement=connection.prepare("SELECT conversation_id FROM echo_product_chat_control INDEXED BY idx_chat_control_active_scope
                WHERE control_kind='hitl' AND status='pending' AND workspace_id=?1 AND conversation_id>?2
                UNION SELECT conversation_id FROM echo_product_chat_control INDEXED BY idx_chat_control_active_scope
                WHERE control_kind='hitl' AND status='unknown' AND workspace_id=?1 AND conversation_id>?2
                ORDER BY conversation_id LIMIT ?3").map_err(|error|storage_error("prepare active HITL scopes",error))?;
            let mut conversations = statement
                .query_map(params![workspace, after.unwrap_or(""), read_limit], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|error| storage_error("query active HITL scopes", error))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| storage_error("read active HITL scope", error))?;
            let has_more = conversations.len() > limit;
            conversations.truncate(limit);
            let next_after = if has_more {
                conversations.last().cloned()
            } else {
                None
            };
            Ok(HitlScopePage {
                conversations,
                next_after,
                has_more,
            })
        })
    }
    pub fn admit_hitl_request(
        &self,
        identity: &HitlRequestIdentity,
        request: &HumanLoopRequest,
    ) -> Result<HitlRequestAdmission, ChatEventLogError> {
        let (workspace, conversation, root, _) = address(identity)?;
        if identity.kind != HitlRequestKind::from(&request.kind)
            || request
                .request_id
                .as_ref()
                .is_some_and(|id| id != &identity.request_id)
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "HITL request differs from its original pair".into(),
            ));
        }
        let event = match request.kind {
            HumanLoopKind::Approval => ChatDriverEvent::ApprovalRequest {
                request_id: identity.request_id.clone(),
                identity: Some(identity.clone()),
                tool_name: request.tool_name.clone().unwrap_or_default(),
                args: request.args.clone().unwrap_or(serde_json::Value::Null),
                prompt: request.prompt.clone(),
            },
            HumanLoopKind::Input => ChatDriverEvent::InputRequest {
                request_id: identity.request_id.clone(),
                identity: Some(identity.clone()),
                prompt: request.prompt.clone(),
            },
            HumanLoopKind::Selection => ChatDriverEvent::SelectionRequest {
                request_id: identity.request_id.clone(),
                identity: Some(identity.clone()),
                prompt: request.prompt.clone(),
                options: request.options.clone().unwrap_or_default(),
                task_id: request.task_id.clone(),
                context: request.context.clone(),
                phase: request.phase.clone(),
            },
        };
        let generation = self.bind_stream_generation(workspace, Some(conversation), root)?;
        let envelope = self.append_internal(
            workspace,
            Some(conversation),
            root,
            event,
            Some(&generation),
        )?;
        let current = self
            .current_hitl_request(identity)?
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        if current.receipt.generation != generation.as_str()
            || current.status != HitlRequestStatus::Pending
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        // Mint only after checking the actual same-FK source bytes as well as
        // the transaction's small current receipt. Later active pages stay small.
        self.hitl_request_source(&current.receipt)?;
        Ok(HitlRequestAdmission {
            envelope,
            receipt: current.receipt,
        })
    }

    pub fn current_hitl_request(
        &self,
        identity: &HitlRequestIdentity,
    ) -> Result<Option<HitlRequestSnapshot>, ChatEventLogError> {
        let (workspace, conversation, _, _) = address(identity)?;
        let database = self.store.get()?.database();
        let scope = chat_event_scope(workspace, conversation);
        read_business(database, |connection| {
            let Some(generation) = current_generation(connection, &scope)? else {
                return Ok(None);
            };
            Ok(load(connection, &scope, identity, &generation)?
                .map(|(row, record)| snapshot(database, row, record)))
        })
    }

    pub fn hitl_request_is_pending(
        &self,
        receipt: &HitlRequestReceipt,
    ) -> Result<bool, ChatEventLogError> {
        let database = self.store.get()?.database();
        read_business(database, |connection| {
            checked(connection, database, receipt)
                .map(|(_, _, record)| record.status == HitlRequestStatus::Pending)
        })
    }

    /// Explicit full request source read. Current eligibility/pages use only the
    /// checked small locator; original prompt/args/options are never copied into it.
    pub fn hitl_request_source(
        &self,
        receipt: &HitlRequestReceipt,
    ) -> Result<ChatEventEnvelope, ChatEventLogError> {
        let database = self.store.get()?.database();
        read_business(database, |connection| {
            let (scope, _, record) = checked(connection, database, receipt)?;
            original_source(connection, &scope, &record)
        })
    }

    pub fn observe_hitl_outcome(
        &self,
        receipt: &HitlRequestReceipt,
        outcome: Option<HitlRequestOutcome>,
    ) -> Result<ChatEventEnvelope, ChatEventLogError> {
        let (workspace, conversation, root, turn) = address(&receipt.identity)?;
        let event = ChatDriverEvent::HitlRequestReleased {
            identity: receipt.identity.clone(),
            outcome,
        };
        validate_event_stream_identity(workspace, Some(conversation), root, &event)?;
        validate_driver_event(&event)?;
        let stream = stream_id(workspace, Some(conversation), root)?;
        let gate = self.conversation_write_gate(&stream)?;
        let _write = gate.lock().unwrap_or_else(|error| error.into_inner());
        let store = self.store.get()?;
        // Check the captured source before opening any cache: deleted scopes
        // cannot be materialised by a late outcome, even after head/generation ABA.
        read_business(store.database(), |connection| {
            checked(connection, store.database(), receipt).map(|_| ())
        })?;
        let cached = self
            .stream_journal(&stream, false)?
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let mut guard = lock_cached_stream(&cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let head = authority.journal.last_sequence();
        let generation = authority.journal.journal_identity().clone();
        let change = ChatChangeWrite {
            workspace_id: workspace,
            conversation_id: conversation,
            root_turn_id: root,
            turn_id: turn,
            message_id: root,
            timestamp: Utc::now(),
            change_kind: chat_driver_event_kind(&event),
            payload: event,
        };
        let commit = ChatChangeCommit {
            expected_head: Some(head),
            expected_generation: Some(generation.as_str().into()),
            turn_payload_from_change: true,
            turn: Some(ChatTurnWrite {
                turn_id: turn,
                root_turn_id: root,
                status: "running",
                payload: serde_json::Value::Null,
                expected_revision: None,
            }),
            ..Default::default()
        };
        #[cfg(feature = "test-utils")]
        let measurement = {
            let bytes = stream_write_metrics::encoded_bytes(std::iter::once(&change.payload));
            (std::time::Instant::now(), bytes)
        };
        let outcome = write_business(store.database(), |connection| {
            checked(connection, store.database(), receipt)?;
            store.append_change_in_transaction(
                connection,
                &chat_event_scope(workspace, conversation),
                change,
                commit,
            )
        });
        #[cfg(feature = "test-utils")]
        stream_write_metrics::record(
            store.database(),
            false,
            1,
            measurement.1,
            measurement.0.elapsed(),
            outcome.is_ok(),
        );
        let envelope = outcome?;
        store.signal.publish(envelope.sequence);
        authority.journal.set_head(envelope.sequence);
        authority.pins.cursor = envelope.sequence;
        self.maintain_retention(authority, &stream);
        Ok(envelope)
    }

    /// Explicit scope recovery only. Cold constructors do not mutate a live wait.
    pub fn mark_hitl_request_unknown(
        &self,
        receipt: &HitlRequestReceipt,
        expected_revision: u64,
    ) -> Result<bool, ChatEventLogError> {
        let (workspace, conversation, root, _) = address(&receipt.identity)?;
        let gate =
            self.conversation_write_gate(&stream_id(workspace, Some(conversation), root)?)?;
        let _write = gate.lock().unwrap_or_else(|error| error.into_inner());
        let database = self.store.get()?.database();
        write_business(database, |connection| {
            let (scope, row, mut record) = checked(connection, database, receipt)?;
            if record.status != HitlRequestStatus::Pending {
                return Ok(false);
            }
            if row.revision != expected_revision {
                return Err(ChatEventLogError::StaleRevision {
                    identity: row.control_id,
                    expected: expected_revision,
                    actual: row.revision,
                });
            }
            record.status = HitlRequestStatus::Unknown;
            write(connection, &scope, &record, Some(row.revision))?;
            Ok(true)
        })
    }

    pub fn active_hitl_requests(
        &self,
        workspace: &str,
        conversation: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<HitlRequestPage, ChatEventLogError> {
        if !(1..=512).contains(&limit) {
            return Err(ChatEventLogError::InvalidIdentity(
                "HITL active page limit must be 1..=512".into(),
            ));
        }
        let read_limit = i64::try_from(limit + 1)
            .map_err(|error| storage_error("checked HITL request page limit", error))?;
        let database = self.store.get()?.database();
        let scope = chat_event_scope(workspace, conversation);
        read_business(database, |connection| {
            let Some(generation) = current_generation(connection, &scope)? else {
                return Ok(HitlRequestPage {
                    requests: Vec::new(),
                    next_after: None,
                    has_more: false,
                });
            };
            let mut statement=connection.prepare("SELECT control_id FROM echo_product_chat_control INDEXED BY idx_chat_control_active_scope
                WHERE workspace_id=?1 AND conversation_id=?2 AND control_kind='hitl' AND status='pending' AND control_id>?3
                UNION ALL SELECT control_id FROM echo_product_chat_control INDEXED BY idx_chat_control_active_scope
                WHERE workspace_id=?1 AND conversation_id=?2 AND control_kind='hitl' AND status='unknown' AND control_id>?3
                ORDER BY control_id LIMIT ?4").map_err(|error|storage_error("prepare active HITL page",error))?;
            let ids = statement
                .query_map(
                    params![workspace, conversation, after.unwrap_or(""), read_limit],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|error| storage_error("query active HITL page", error))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| storage_error("read active HITL key", error))?;
            let has_more = ids.len() > limit;
            let selected = ids.into_iter().take(limit).collect::<Vec<_>>();
            let next_after = has_more.then(|| selected.last().cloned()).flatten();
            let mut requests = Vec::with_capacity(selected.len());
            for id in selected {
                let row = read_control(connection, &scope, &id)?
                    .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
                let header: CurrentWait = serde_json::from_value(row.payload)
                    .map_err(|error| storage_error("decode active HITL header", error))?;
                if key(&header.identity)? != id {
                    return Err(ChatEventLogError::InvalidIdentity(
                        "HITL active key differs from original pair".into(),
                    ));
                }
                let (row, record) = load(connection, &scope, &header.identity, &generation)?
                    .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
                requests.push(snapshot(database, row, record));
            }
            Ok(HitlRequestPage {
                requests,
                next_after,
                has_more,
            })
        })
    }
}
