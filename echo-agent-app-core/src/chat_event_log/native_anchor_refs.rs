//! Explicit full-history anchors retain references to the original change blob.
//! The runtime updates only this small index; full envelopes are hydrated solely
//! by callers of the explicit full-history API.
use super::*;
use echo_agent::sqlite::rusqlite::{Connection, OptionalExtension, params};

const KIND: &str = "native_anchor_index";
const PREFIX: &str = "anchor-index:";

/// Same-event serialization work only, not publication or source approval.
/// This stack-local value borrows one immutable event and cannot be persisted,
/// cloned into a store, or rebound to another event, even an equal clone.
pub(super) struct PreparedNativeEventDigests<'event> {
    event: &'event ChatEventEnvelope,
    event_sha256: std::cell::RefCell<Option<String>>,
    block_sha256: std::cell::RefCell<Option<String>>,
}

impl<'event> PreparedNativeEventDigests<'event> {
    pub(super) fn new(event: &'event ChatEventEnvelope) -> Self {
        Self {
            event,
            event_sha256: std::cell::RefCell::new(None),
            block_sha256: std::cell::RefCell::new(None),
        }
    }

    fn require_event(&self, event: &ChatEventEnvelope) -> Result<(), ChatEventLogError> {
        if !std::ptr::eq(self.event, event) {
            return Err(ChatEventLogError::InvalidIdentity(
                "prepared native digests belong to another immutable event".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn event_sha256(
        &self,
        event: &ChatEventEnvelope,
    ) -> Result<String, ChatEventLogError> {
        self.require_event(event)?;
        let mut prepared = self.event_sha256.borrow_mut();
        if prepared.is_none() {
            // Lazy preparation preserves the original first-consumer order:
            // no SQL read/check is moved behind a new eager serialization.
            *prepared = Some(event_digest(event)?);
        }
        prepared.as_ref().cloned().ok_or_else(|| {
            ChatEventLogError::Serialization("native event digest was not prepared".into())
        })
    }

    pub(super) fn block_sha256(
        &self,
        event: &ChatEventEnvelope,
    ) -> Result<Option<String>, ChatEventLogError> {
        self.require_event(event)?;
        let ChatDriverEvent::Agent(agent) = &event.payload else {
            return Ok(None);
        };
        let echo_agent::agent::AgentEvent::AssistantMessage { block } = &agent.payload else {
            return Ok(None);
        };
        let mut prepared = self.block_sha256.borrow_mut();
        if prepared.is_none() {
            let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(block)
                .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
            *prepared = Some(format!("{:x}", Sha256::digest(bytes)));
        }
        Ok(prepared.clone())
    }

    pub(super) fn publication_fact_key(
        &self,
        event: &ChatEventEnvelope,
    ) -> Result<Option<String>, ChatEventLogError> {
        self.require_event(event)?;
        if let Some(sha256) = self.block_sha256(event)? {
            return Ok(Some(format!("block-sha256_{sha256}")));
        }
        native_publication_fact_key(event)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceSlot {
    change_id: String,
    change_kind: String,
    sequence: u64,
    event_sha256: String,
    workspace_id: String,
    conversation_id: Option<String>,
    root_turn_id: String,
    turn_id: String,
    message_id: String,
    usage_sha256: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AnchorIndex {
    key: String,
    journal_identity: String,
    sequence: u64,
    slots: Vec<SourceSlot>,
    ambiguous: bool,
}
fn slot_key(key: &str, index: usize) -> String {
    format!("anchor-source:{key}:{index}")
}
fn control_key(key: &str) -> String {
    format!("{PREFIX}{key}")
}
fn event_digest(event: &ChatEventEnvelope) -> Result<String, ChatEventLogError> {
    let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(event)
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
fn source_slot(event: &ChatEventEnvelope) -> Result<SourceSlot, ChatEventLogError> {
    source_slot_with_digests(event, None)
}
fn source_slot_with_digests(
    event: &ChatEventEnvelope,
    prepared: Option<&PreparedNativeEventDigests<'_>>,
) -> Result<SourceSlot, ChatEventLogError> {
    Ok(SourceSlot {
        change_id: event.event_id.clone(),
        change_kind: chat_driver_event_kind(&event.payload).into(),
        sequence: event.sequence,
        event_sha256: match prepared {
            Some(prepared) => prepared.event_sha256(event)?,
            None => event_digest(event)?,
        },
        workspace_id: event.workspace_id.clone(),
        conversation_id: event.conversation_id.clone(),
        root_turn_id: event.root_turn_id.clone(),
        turn_id: event.turn_id.clone(),
        message_id: event.message_id.clone(),
        usage_sha256: usage_fact(event)?
            .map(|fact| {
                echo_agent::utils::canonical_json::canonical_json_bytes(&fact.usage)
                    .map(|bytes| format!("{:x}", Sha256::digest(bytes)))
            })
            .transpose()
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?,
    })
}
fn read_index(
    connection: &Connection,
    scope: &ChatEventScope,
    key: &str,
) -> Result<Option<AnchorIndex>, ChatEventLogError> {
    let Some(row) = read_control(connection, scope, &control_key(key))? else {
        return Ok(None);
    };
    if row.control_kind != KIND {
        return Err(ChatEventLogError::Storage(
            "native anchor current row has another kind".into(),
        ));
    }
    let index: AnchorIndex = serde_json::from_value(row.payload).map_err(|error| {
        ChatEventLogError::Storage(format!("native anchor index is corrupt: {error}"))
    })?;
    if index.key != key || index.slots.len() > 2 {
        return Err(ChatEventLogError::Storage(
            "native anchor index key/slot count mismatch".into(),
        ));
    }
    Ok(Some(index))
}
fn put_reference(
    connection: &Connection,
    scope: &ChatEventScope,
    key: &str,
    index: usize,
    content: &str,
) -> Result<(), ChatEventLogError> {
    let key = slot_key(key, index);
    let revision:Option<Vec<u8>>=connection.query_row("SELECT revision FROM echo_product_chat_projection WHERE workspace_id=?1 AND conversation_id=?2 AND publication_key=?3",params![scope.workspace_id(),scope.conversation_id(),key],|row|row.get(0)).optional().map_err(|error|storage_error("read anchor ref revision",error))?;
    let revision = revision
        .map(|revision| decode_sequence_bytes(&revision))
        .transpose()?
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| ChatEventLogError::Storage("native anchor ref revision overflow".into()))?;
    connection.execute("INSERT INTO echo_product_chat_projection(publication_key,workspace_id,conversation_id,turn_id,source_content_id,selection_present,selection_content_id,revision) VALUES(?1,?2,?3,NULL,?4,0,NULL,?5) ON CONFLICT(workspace_id,conversation_id,publication_key) DO UPDATE SET source_content_id=excluded.source_content_id,revision=excluded.revision",
        params![key,scope.workspace_id(),scope.conversation_id(),content,echo_agent::sqlite::encode_sequence(revision).to_vec()]).map_err(|error|storage_error("retain original native source blob",error))?;
    Ok(())
}
fn write_index(
    connection: &Connection,
    scope: &ChatEventScope,
    expected_key: &str,
    index: &AnchorIndex,
) -> Result<(), ChatEventLogError> {
    let key = control_key(expected_key);
    let current = read_control(connection, scope, &key)?;
    write_control(
        connection,
        scope,
        &ChatControlWrite {
            control_id: &key,
            turn_id: None,
            control_kind: KIND,
            status: "current",
            payload: serde_json::to_value(index)
                .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?,
            position: Some(index.sequence),
            expected_revision: current.map(|row| row.revision),
        },
    )?;
    Ok(())
}
pub(super) fn preserve_in_connection(
    connection: &Connection,
    scope: &ChatEventScope,
    generation: &JournalIdentity,
    event: &ChatEventEnvelope,
    key: &str,
    confirmed: u64,
) -> Result<(), ChatEventLogError> {
    preserve_in_connection_with_digests(connection, scope, generation, event, key, confirmed, None)
}
pub(super) fn preserve_in_connection_with_digests(
    connection: &Connection,
    scope: &ChatEventScope,
    generation: &JournalIdentity,
    event: &ChatEventEnvelope,
    key: &str,
    confirmed: u64,
    prepared: Option<&PreparedNativeEventDigests<'_>>,
) -> Result<(), ChatEventLogError> {
    let loaded = read_index(connection, scope, key)?;
    let mut index = loaded.clone().unwrap_or_else(|| AnchorIndex {
        key: key.into(),
        journal_identity: generation.as_str().into(),
        sequence: event.sequence,
        slots: Vec::new(),
        ambiguous: false,
    });
    if index.journal_identity != generation.as_str() || index.sequence > event.sequence {
        return Err(ChatEventLogError::Storage(
            "native anchor generation/position mismatch".into(),
        ));
    }
    let slot = match prepared {
        Some(prepared) => source_slot_with_digests(event, Some(prepared))?,
        None => source_slot(event)?,
    };
    let identical = index.slots.iter().any(|previous| {
        if key.starts_with("scope-") {
            previous.workspace_id == slot.workspace_id
                && previous.conversation_id == slot.conversation_id
                && previous.root_turn_id == slot.root_turn_id
                && previous.turn_id == slot.turn_id
                && previous.message_id == slot.message_id
        } else if key.starts_with("usage-turn-")
            || key.starts_with("usage-call-")
            || key.starts_with("usage-start-")
        {
            true
        } else if key.starts_with("usage-") {
            previous.usage_sha256.is_some() && previous.usage_sha256 == slot.usage_sha256
        } else {
            previous.event_sha256 == slot.event_sha256
        }
    });
    if identical && loaded.is_some_and(|index| index.sequence <= confirmed) {
        return Ok(());
    }
    if !identical {
        let destination = if key.starts_with("product-") {
            if index
                .slots
                .first()
                .is_none_or(|previous| previous.sequence < slot.sequence)
            {
                index.slots.clear();
                Some(0)
            } else {
                None
            }
        } else if index.slots.len() < 2 {
            Some(index.slots.len())
        } else {
            index.ambiguous = true;
            None
        };
        if let Some(destination) = destination {
            let content:String=connection.query_row("SELECT payload_content_id FROM echo_product_chat_change WHERE workspace_id=?1 AND conversation_id=?2 AND change_id=?3 AND position=?4",params![scope.workspace_id(),scope.conversation_id(),event.event_id,echo_agent::sqlite::encode_sequence(event.sequence).to_vec()],|row|row.get(0)).map_err(|error|storage_error("original native change is missing before retaining its reference",error))?;
            put_reference(connection, scope, key, destination, &content)?;
            index.slots.push(slot);
        }
    }
    index.sequence = index.sequence.max(event.sequence);
    write_index(connection, scope, key, &index)
}
pub(super) fn load_in_connection(
    connection: &Connection,
    scope: &ChatEventScope,
    key: &str,
) -> Result<Option<ChatCheckpointFrame<NativePublicationAnchor>>, ChatEventLogError> {
    let Some(index) = read_index(connection, scope, key)? else {
        return Ok(None);
    };
    let generation = JournalIdentity::parse(&index.journal_identity).map_err(|error| {
        ChatEventLogError::Storage(format!("native anchor generation is invalid: {error}"))
    })?;
    let mut records = Vec::with_capacity(index.slots.len());
    for (position, slot) in index.slots.iter().enumerate() {
        let content:String=connection.query_row("SELECT source_content_id FROM echo_product_chat_projection WHERE workspace_id=?1 AND conversation_id=?2 AND publication_key=?3",params![scope.workspace_id(),scope.conversation_id(),slot_key(key,position)],|row|row.get(0)).map_err(|error|storage_error("native anchor source reference is missing",error))?;
        let bytes = native_source_refs::read_source(connection, &content)?;
        let event = decode_change(
            &slot.change_id,
            slot.sequence,
            &slot.change_kind,
            &bytes,
            scope.workspace_id(),
            scope.conversation_id(),
        )?;
        if event_digest(&event)? != slot.event_sha256 {
            return Err(ChatEventLogError::Storage(
                "native source differs from its retained original digest".into(),
            ));
        }
        records.push(event);
    }
    Ok(Some(ChatCheckpointFrame {
        journal_identity: generation,
        sequence: index.sequence,
        state: NativePublicationAnchor {
            key: key.into(),
            records,
            ambiguous: index.ambiguous,
        },
    }))
}

#[cfg(any(test, feature = "test-utils"))]
pub(super) fn test_payload(
    connection: &Connection,
    scope: &ChatEventScope,
    key: &str,
) -> Result<Option<serde_json::Value>, ChatEventLogError> {
    let Some(frame) = load_in_connection(connection, scope, key)? else {
        return Ok(None);
    };
    Ok(Some(
        serde_json::to_value(PersistedCheckpoint {
            journal_identity: frame.journal_identity.as_str().into(),
            sequence: frame.sequence,
            state: frame.state,
        })
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?,
    ))
}
#[cfg(any(test, feature = "test-utils"))]
pub(super) fn test_put_payload(
    connection: &Connection,
    scope: &ChatEventScope,
    key: &str,
    value: serde_json::Value,
) -> Result<(), ChatEventLogError> {
    if let Ok(frame) =
        serde_json::from_value::<PersistedCheckpoint<NativePublicationAnchor>>(value.clone())
    {
        let mut index = AnchorIndex {
            key: frame.state.key,
            journal_identity: frame.journal_identity,
            sequence: frame.sequence,
            slots: Vec::new(),
            ambiguous: frame.state.ambiguous,
        };
        for (position, event) in frame.state.records.iter().enumerate() {
            let content = native_source_refs::put_source(
                connection,
                scope,
                event,
                &PersistedChatChange {
                    schema_version: CHAT_EVENT_SCHEMA_VERSION,
                    content_hash: event.content_hash.clone(),
                    event: persisted_event_from_envelope(event),
                },
            )?;
            put_reference(connection, scope, key, position, &content)?;
            index.slots.push(source_slot(event)?);
        }
        write_index(connection, scope, key, &index)
    } else {
        let id = control_key(key);
        let current = read_control(connection, scope, &id)?;
        write_control(
            connection,
            scope,
            &ChatControlWrite {
                control_id: &id,
                turn_id: None,
                control_kind: KIND,
                status: "current",
                payload: value,
                position: None,
                expected_revision: current.map(|row| row.revision),
            },
        )?;
        Ok(())
    }
}
#[cfg(any(test, feature = "test-utils"))]
pub(super) fn test_remove(
    connection: &Connection,
    scope: &ChatEventScope,
    key: &str,
) -> Result<(), ChatEventLogError> {
    connection.execute("DELETE FROM echo_product_chat_control WHERE workspace_id=?1 AND conversation_id=?2 AND control_id=?3",params![scope.workspace_id(),scope.conversation_id(),control_key(key)]).map_err(|error|storage_error("remove current native anchor index",error))?;
    Ok(())
}

#[cfg(test)]
mod prepared_digest_tests {
    use super::*;

    #[test]
    fn prepared_source_slot_matches_fresh_digest_and_rejects_equal_event_rebinding()
    -> anyhow::Result<()> {
        let event = ChatEventEnvelope {
            journal_generation: None,
            schema_version: CHAT_EVENT_SCHEMA_VERSION,
            event_id: "original-event".into(),
            content_hash: "original-change-integrity-remains-separate".into(),
            sequence: 1,
            stream_id: "original-stream".into(),
            workspace_id: "workspace".into(),
            conversation_id: Some("conversation".into()),
            root_turn_id: "root".into(),
            turn_id: "turn".into(),
            message_id: "root".into(),
            timestamp: Utc::now(),
            payload: ChatDriverEvent::TurnStatus {
                status: "running".into(),
            },
        };
        let prepared = PreparedNativeEventDigests::new(&event);
        assert!(prepared.event_sha256.borrow().is_none());
        assert!(prepared.block_sha256.borrow().is_none());
        let original = source_slot(&event)?;
        let shared = source_slot_with_digests(&event, Some(&prepared))?;
        assert_eq!(
            serde_json::to_value(&original)?,
            serde_json::to_value(&shared)?
        );
        assert_eq!(prepared.event_sha256(&event)?, event_digest(&event)?);
        assert_eq!(prepared.block_sha256(&event)?, None);
        let equal_event = event.clone();
        assert!(matches!(
            prepared.event_sha256(&equal_event),
            Err(ChatEventLogError::InvalidIdentity(_))
        ));
        assert!(matches!(
            source_slot_with_digests(&equal_event, Some(&prepared)),
            Err(ChatEventLogError::InvalidIdentity(_))
        ));
        // Equal bytes in a distinct event still start with an independent,
        // empty local preparation; nothing survives the previous event.
        let next = PreparedNativeEventDigests::new(&equal_event);
        assert!(next.event_sha256.borrow().is_none());
        assert_eq!(
            next.event_sha256(&equal_event)?,
            event_digest(&equal_event)?
        );
        Ok(())
    }
}
