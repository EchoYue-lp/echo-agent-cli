//! Original publication witnesses for bounded native display. No Message or
//! provider body is hydrated to approve a physical delta/reasoning reference.
use super::native_manifest::{
    NativeApprovedPartSelection, NativeHistoryManifestScope, NativeProvenanceField,
};
use super::*;
use crate::conversation_projection::{NativeFinalAnswerSource, NativeTurnSource};
use echo_agent::memory::{
    ConversationStore, PersistenceCallContext, StoreHistoryContentRef, StoreHistoryContentRequest,
    StoreHistoryExecutionCoordinates, StoreHistoryField, StoreHistoryMetadataNodesRequest,
    StoreHistoryMetadataSelector, StoreHistoryPartHeader,
};

const FORMAT: &str = "native-display-witness-v1";
const KIND: &str = "native_display_witness";
const PREFIX: &str = "display:";
const MAX_WITNESS_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct BodyDigest {
    sha256: String,
    bytes: u64,
}
fn text_digest(value: &str) -> BodyDigest {
    BodyDigest {
        sha256: format!("{:x}", Sha256::digest(value.as_bytes())),
        bytes: u64::try_from(value.len()).unwrap_or(u64::MAX),
    }
}
fn json_digest(value: &impl Serialize) -> Result<BodyDigest, ChatEventLogError> {
    let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(value)
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
    Ok(BodyDigest {
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlockWitness {
    publication_digest: String,
    request_id: String,
    block_id: String,
    phase: echo_agent::agent::AssistantPhase,
    sequence: u64,
    complete: bool,
    provider: Option<String>,
    provider_source: Option<BodyDigest>,
    delta: BodyDigest,
    reasoning: Option<BodyDigest>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WitnessPayload {
    Block(BlockWitness),
    Final {
        text: BodyDigest,
        nonempty: bool,
    },
    Status {
        coordinates: StoreHistoryExecutionCoordinates,
        adapter_generated: bool,
    },
    Product {
        status: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments_sha256: String,
    },
    ImportedToolDeclaration {
        call_id: String,
        name: String,
        arguments_sha256: String,
    },
    Scope,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PublicationWitness {
    event_id: String,
    event_digest: String,
    stream_id: String,
    sequence: u64,
    workspace_id: String,
    conversation_id: Option<String>,
    root_turn_id: String,
    turn_id: String,
    message_id: String,
    execution_id: Option<String>,
    agent_event_id: Option<String>,
    agent_sequence: Option<u64>,
    agent_stream_id: Option<String>,
    agent_run_id: Option<String>,
    coordinates_valid: bool,
    payload: WitnessPayload,
}
impl PublicationWitness {
    fn source(&self) -> Option<NativeTurnSource> {
        if !self.coordinates_valid {
            return None;
        }
        Some(NativeTurnSource {
            workspace_id: self.workspace_id.clone(),
            conversation_id: self.conversation_id.clone()?,
            root_turn_id: self.root_turn_id.clone(),
            turn_id: self.turn_id.clone(),
            execution_id: self.execution_id.clone()?,
        })
    }
    fn same_scope(&self, other: &Self) -> bool {
        self.workspace_id == other.workspace_id
            && self.conversation_id == other.conversation_id
            && self.root_turn_id == other.root_turn_id
            && self.turn_id == other.turn_id
            && self.message_id == other.message_id
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct WitnessSet {
    records: Vec<PublicationWitness>,
    ambiguous: bool,
}
fn event_witness(
    event: &ChatEventEnvelope,
    payload: WitnessPayload,
    prepared: Option<&native_anchor_refs::PreparedNativeEventDigests<'_>>,
) -> Result<PublicationWitness, ChatEventLogError> {
    let agent = match &event.payload {
        crate::chat_driver::ChatDriverEvent::Agent(agent) => Some(agent.as_ref()),
        _ => None,
    };
    let coordinates_valid = agent.is_some_and(|agent| {
        agent.execution_id.is_some()
            && agent.conversation_id.as_ref().map(|id| id.as_str())
                == event.conversation_id.as_deref()
            && agent.turn_id.as_str() == event.turn_id
            && agent.message_id.as_ref().map(|id| id.as_str()) == Some(event.message_id.as_str())
            && event.root_turn_id == event.message_id
    });
    Ok(PublicationWitness {
        event_id: event.event_id.clone(),
        event_digest: match prepared {
            Some(prepared) => prepared.event_sha256(event)?,
            None => json_digest(event)?.sha256,
        },
        stream_id: event.stream_id.clone(),
        sequence: event.sequence,
        workspace_id: event.workspace_id.clone(),
        conversation_id: event.conversation_id.clone(),
        root_turn_id: event.root_turn_id.clone(),
        turn_id: event.turn_id.clone(),
        message_id: event.message_id.clone(),
        execution_id: agent.and_then(|a| a.execution_id.as_ref().map(ToString::to_string)),
        agent_event_id: agent.map(|a| a.event_id.to_string()),
        agent_sequence: agent.map(|a| a.sequence),
        agent_stream_id: agent.map(|a| a.stream_id.to_string()),
        agent_run_id: agent.and_then(|a| a.run_id.as_ref().map(ToString::to_string)),
        coordinates_valid,
        payload,
    })
}
fn event_witnesses(
    event: &ChatEventEnvelope,
) -> Result<Vec<(String, PublicationWitness)>, ChatEventLogError> {
    event_witnesses_with_digests(event, None)
}
fn event_witnesses_with_digests(
    event: &ChatEventEnvelope,
    prepared: Option<&native_anchor_refs::PreparedNativeEventDigests<'_>>,
) -> Result<Vec<(String, PublicationWitness)>, ChatEventLogError> {
    use echo_agent::agent::{AgentEvent, ExecutionStatusKind};
    let mut result = Vec::new();
    if let ChatDriverEvent::Agent(agent) = &event.payload {
        if let Some(execution) = &agent.execution_id {
            result.push((
                native_publication_key("scope", &execution.as_str())?,
                event_witness(event, WitnessPayload::Scope, prepared)?,
            ));
        }
        let selected = match &agent.payload {
            AgentEvent::AssistantMessage { block } => {
                let (key, publication_digest) = match prepared {
                    Some(prepared) => {
                        let sha256 = prepared.block_sha256(event)?.ok_or_else(|| {
                            ChatEventLogError::InvalidIdentity(
                                "prepared native block digest is absent".into(),
                            )
                        })?;
                        (format!("block-sha256_{sha256}"), sha256)
                    }
                    None => (
                        native_publication_key("block", block)?,
                        json_digest(block)?.sha256,
                    ),
                };
                Some((
                    key,
                    WitnessPayload::Block(BlockWitness {
                        publication_digest,
                        request_id: block.request_id.clone(),
                        block_id: block.block_id.clone(),
                        phase: block.phase,
                        sequence: block.sequence,
                        complete: block.complete,
                        provider: block.provider.clone(),
                        provider_source: block
                            .provider_source
                            .as_ref()
                            .map(json_digest)
                            .transpose()?,
                        delta: text_digest(&block.delta),
                        reasoning: block.reasoning.as_ref().map(json_digest).transpose()?,
                    }),
                ))
            }
            AgentEvent::ToolCall {
                call_id,
                invocation,
            } => Some((
                native_publication_key("tool-call", call_id)?,
                WitnessPayload::ToolCall {
                    call_id: call_id.clone(),
                    name: invocation.requested_name.clone(),
                    arguments_sha256: json_digest(&invocation.requested_args)?.sha256,
                },
            )),
            AgentEvent::FinalAnswer(text) => agent
                .execution_id
                .as_ref()
                .map(|execution| -> Result<_, ChatEventLogError> {
                    Ok((
                        native_publication_key("final", &execution.as_str())?,
                        WitnessPayload::Final {
                            text: text_digest(text),
                            nonempty: !text.trim().is_empty(),
                        },
                    ))
                })
                .transpose()?,
            AgentEvent::ExecutionStatus(status)
                if matches!(
                    status.status,
                    ExecutionStatusKind::Settled
                        | ExecutionStatusKind::Failed
                        | ExecutionStatusKind::Cancelled
                ) =>
            {
                agent
                    .execution_id
                    .as_ref()
                    .map(|execution| -> Result<_, ChatEventLogError> {
                        Ok((
                            native_publication_key("terminal", &execution.as_str())?,
                            WitnessPayload::Status {
                                coordinates: StoreHistoryExecutionCoordinates::from(status),
                                adapter_generated: status.adapter_generated,
                            },
                        ))
                    })
                    .transpose()?
            }
            AgentEvent::ExecutionStatus(status)
                if status.status == ExecutionStatusKind::ToolPending =>
            {
                status
                    .request_id
                    .as_ref()
                    .map(|request| -> Result<_, ChatEventLogError> {
                        Ok((
                            native_publication_key("tool-request-v1", request)?,
                            WitnessPayload::Status {
                                coordinates: StoreHistoryExecutionCoordinates::from(status),
                                adapter_generated: status.adapter_generated,
                            },
                        ))
                    })
                    .transpose()?
            }
            _ => None,
        };
        if let Some((key, payload)) = selected {
            result.push((key, event_witness(event, payload, prepared)?));
        }
    } else if let ChatDriverEvent::TurnStatus { status } = &event.payload
        && matches!(status.as_str(), "completed" | "failed" | "cancelled")
    {
        result.push((
            native_product_key(event)?,
            event_witness(
                event,
                WitnessPayload::Product {
                    status: status.clone(),
                },
                prepared,
            )?,
        ));
    }
    Ok(result)
}
fn add_witness(set: &mut WitnessSet, key: &str, witness: PublicationWitness) -> bool {
    if key.starts_with("product-") {
        if set
            .records
            .first()
            .is_none_or(|previous| previous.sequence < witness.sequence)
        {
            set.records = vec![witness];
            return true;
        }
        return false;
    }
    if set.records.iter().any(|previous| {
        if key.starts_with("scope-") {
            previous.same_scope(&witness)
        } else {
            previous.event_digest == witness.event_digest
        }
    }) {
        return false;
    }
    if set.records.len() < 2 {
        set.records.push(witness);
        return true;
    }
    !std::mem::replace(&mut set.ambiguous, true)
}
/// Called by the same transaction that stores the original event and current controls.
pub(super) fn commit_display_witnesses(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    event: &ChatEventEnvelope,
    prepared: Option<&native_anchor_refs::PreparedNativeEventDigests<'_>>,
) -> Result<(), ChatEventLogError> {
    for (key, witness) in event_witnesses_with_digests(event, prepared)? {
        let id = format!("{PREFIX}{key}");
        let current = read_control(connection, scope, &id)?;
        let mut set = current
            .as_ref()
            .map(|row| serde_json::from_value::<WitnessSet>(row.payload.clone()))
            .transpose()
            .map_err(|error| {
                ChatEventLogError::Storage(format!("native display witness is corrupt: {error}"))
            })?
            .unwrap_or_default();
        if !add_witness(&mut set, &key, witness) {
            continue;
        }
        let value = serde_json::to_value(set)
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
        let metadata_bytes = echo_agent::utils::canonical_json::canonical_json_bytes(&value)
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?
            .len();
        if metadata_bytes > MAX_WITNESS_BYTES {
            return Err(ChatEventLogError::Storage(
                "native display witness metadata exceeds its bound".into(),
            ));
        }
        write_control(
            connection,
            scope,
            &ChatControlWrite {
                control_id: &id,
                turn_id: None,
                control_kind: KIND,
                status: "current",
                payload: value,
                position: Some(event.sequence),
                expected_revision: current.as_ref().map(|row| row.revision),
            },
        )?;
    }
    Ok(())
}

/// A receipt generated only after the original full import verifier succeeds.
/// It binds the same Message's canonical identity; the original serde SHA stays
/// separate and is checked again against the import carrier during bounded reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayImportReceipt {
    pub format: String,
    pub message_digest: String,
    pub original_message_serde_sha256: String,
    pub witnesses: BTreeMap<String, String>,
}
pub fn build_native_display_import_receipt(
    message: &echo_agent::llm::types::Message,
    import: &crate::conversation_projection::NativeHistoryImport,
) -> Result<NativeDisplayImportReceipt, String> {
    crate::conversation_projection::verify_native_history_import(message, import)?;
    // The original projection is evaluated before its bounded receipt is issued.
    crate::conversation_projection::project_native_history_publication(
        message,
        &import.source_workspace_id,
        &import.source_conversation_id,
        &import.events,
    )?;
    let mut sets: BTreeMap<String, WitnessSet> = BTreeMap::new();
    for event in &import.events {
        for (key, witness) in event_witnesses(event).map_err(|error| error.to_string())? {
            add_witness(sets.entry(key.clone()).or_default(), &key, witness);
        }
    }
    // The existing import contract can preserve only the real ToolPending
    // request and the exact original Message declarations. This is a read-only
    // declaration receipt, never fabricated proof of a ToolCall execution.
    let request_id = message
        .provider_response
        .as_ref()
        .and_then(|metadata| metadata.request_id.as_ref())
        .or_else(|| {
            message
                .execution_status
                .as_ref()
                .and_then(|status| status.request_id.as_ref())
        });
    if let Some(request_id) = request_id {
        let request_key = native_publication_key("tool-request-v1", request_id)
            .map_err(|error| error.to_string())?;
        let owner = sets
            .get(&request_key)
            .map(single)
            .transpose()
            .map_err(|error| error.to_string())?
            .flatten()
            .cloned();
        if let Some(owner)=owner.filter(|owner|owner.source().is_some()&&matches!(&owner.payload,WitnessPayload::Status{coordinates,adapter_generated:false}
            if coordinates.status==echo_agent::agent::ExecutionStatusKind::ToolPending&&coordinates.phase==echo_agent::agent::AgentPhase::Acting&&coordinates.request_id.as_ref()==Some(request_id))) {
            for call in message.tool_calls.as_deref().unwrap_or_default() {
                let key=native_publication_key("tool-call",&call.id).map_err(|error|error.to_string())?;
                if sets.contains_key(&key){continue;}
                let Ok(arguments)=serde_json::from_str::<serde_json::Value>(&call.function.arguments) else{continue;};
                let mut declaration=owner.clone();
                declaration.payload=WitnessPayload::ImportedToolDeclaration{call_id:call.id.clone(),name:call.function.name.clone(),arguments_sha256:json_digest(&arguments).map_err(|error|error.to_string())?.sha256};
                sets.insert(key,WitnessSet{records:vec![declaration],ambiguous:false});
            }
        }
    }
    Ok(NativeDisplayImportReceipt {
        format: FORMAT.into(),
        message_digest: json_digest(message)
            .map_err(|error| error.to_string())?
            .sha256,
        original_message_serde_sha256: import.message_content_sha256.clone(),
        witnesses: sets
            .into_iter()
            .map(|(key, set)| {
                Ok((
                    key,
                    serde_json::to_string(&set).map_err(|error| error.to_string())?,
                ))
            })
            .collect::<Result<_, String>>()?,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayApprovedPart {
    pub position: String,
    pub part: StoreHistoryPartHeader,
    pub source: NativeTurnSource,
    pub publication_event_id: String,
    pub journal_source: NativeJournalCursor,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayPageApproval {
    pub scope: NativeHistoryManifestScope,
    pub history_message_id: String,
    pub version_id: String,
    pub message_digest: String,
    pub parts: Vec<NativeDisplayApprovedPart>,
    pub approved_content: Option<StoreHistoryContentRef>,
    pub final_answer_confirmed: bool,
    pub final_answer_source: Option<NativeFinalAnswerSource>,
    pub turn_source: Option<NativeTurnSource>,
    pub has_more: bool,
    pub next_after: Option<String>,
    pub complete: bool,
    pub pending_detail_count: usize,
}
fn field<T>(value: &StoreHistoryField<T>) -> Option<&T> {
    if let StoreHistoryField::Loaded { value, .. } = value {
        Some(value)
    } else {
        None
    }
}
fn verify_import_source(
    selection: &NativeApprovedPartSelection,
    witness: &PublicationWitness,
) -> Result<(), ChatEventLogError> {
    let NativeProvenanceField::Present { header, .. } = &selection.selector.import else {
        return if matches!(
            selection.selector.import,
            NativeProvenanceField::Missing | NativeProvenanceField::Null { .. }
        ) {
            Ok(())
        } else {
            Err(ChatEventLogError::NativeHistoryReadChanged)
        };
    };
    let source = witness.source().ok_or_else(|| {
        ChatEventLogError::InvalidIdentity("imported native witness has no exact source".into())
    })?;
    if field(&header.source_workspace_id) != Some(&source.workspace_id)
        || field(&header.source_conversation_id) != Some(&source.conversation_id)
        || field(&header.source_root_turn_id) != Some(&source.root_turn_id)
        || field(&header.source_turn_id) != Some(&source.turn_id)
        || field(&header.source_message_id) != Some(&witness.message_id)
        || field(&header.execution_id) != Some(&source.execution_id)
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "imported native witness differs from original source header".into(),
        ));
    }
    Ok(())
}
fn matches_ref(expected: &BodyDigest, actual: &StoreHistoryContentRef) -> bool {
    actual.sha256.as_ref() == Some(&expected.sha256) && actual.bytes == Some(expected.bytes)
}
fn matches_optional_ref(
    expected: &Option<BodyDigest>,
    actual: &Option<StoreHistoryContentRef>,
) -> bool {
    match (expected, actual) {
        (None, None) => true,
        (Some(expected), Some(actual)) => matches_ref(expected, actual),
        _ => false,
    }
}
fn provider_matches(
    expected: &Option<BodyDigest>,
    actual: &StoreHistoryField<echo_agent::llm::types::ProviderOutputSource>,
) -> bool {
    match (expected, actual) {
        (None, StoreHistoryField::Absent) => true,
        (Some(expected), StoreHistoryField::Loaded { value, .. }) => {
            json_digest(value).is_ok_and(|value| &value == expected)
        }
        (Some(expected), StoreHistoryField::Deferred { reference }) => {
            matches_ref(expected, reference)
        }
        _ => false,
    }
}
fn single(set: &WitnessSet) -> Result<Option<&PublicationWitness>, ChatEventLogError> {
    if set.ambiguous || set.records.len() > 1 {
        return Err(ChatEventLogError::InvalidEvent(
            "native publication source is ambiguous".into(),
        ));
    }
    Ok(set.records.first())
}
fn block_matches(witness: &BlockWitness, part: &StoreHistoryPartHeader) -> bool {
    part.publication_digest.encoding == "assistant-block-canonical-v1"
        && part.publication_digest.algorithm == "sha256"
        && witness.publication_digest == part.publication_digest.hex
        && witness.request_id == part.request_id
        && witness.block_id == part.block_id
        && witness.phase == part.phase
        && witness.sequence.to_string() == part.sequence
        && witness.complete == part.complete
        && witness.provider == part.provider
        && witness.reasoning.is_some() == part.reasoning_present
        && matches_ref(&witness.delta, &part.delta)
        && matches_optional_ref(&witness.reasoning, &part.reasoning)
        && provider_matches(&witness.provider_source, &part.provider_source)
}
fn local_set(
    log: &ChatEventLog,
    workspace: &str,
    conversation: &str,
    key: &str,
) -> Result<WitnessSet, ChatEventLogError> {
    read_business(log.store.get()?.database(), |connection| {
        local_set_in_connection(connection, workspace, conversation, key)
    })
}
fn local_set_in_connection(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    workspace: &str,
    conversation: &str,
    key: &str,
) -> Result<WitnessSet, ChatEventLogError> {
    use echo_agent::sqlite::rusqlite::OptionalExtension as _;
    let id = format!("{PREFIX}{key}");
    let bytes:Option<i64>=connection.query_row("SELECT b.byte_length FROM echo_agent_chat_control c JOIN echo_agent_content_blob b ON b.content_id=c.payload_content_id WHERE c.workspace_id=?1 AND c.conversation_id=?2 AND c.control_id=?3",
        echo_agent::sqlite::rusqlite::params![workspace,conversation,id],|row|row.get(0)).optional().map_err(|error|ChatEventLogError::Storage(error.to_string()))?;
    if bytes.is_some_and(|bytes| bytes < 0 || bytes > MAX_WITNESS_BYTES as i64) {
        return Err(ChatEventLogError::Storage(
            "native display witness exceeds its bound".into(),
        ));
    }
    let Some(row) = read_control(connection, &chat_event_scope(workspace, conversation), &id)?
    else {
        return Ok(WitnessSet::default());
    };
    if row.control_kind != KIND {
        return Err(ChatEventLogError::Storage(
            "native display current row has another kind".into(),
        ));
    }
    serde_json::from_value(row.payload).map_err(|error| {
        ChatEventLogError::Storage(format!("native display witness is invalid: {error}"))
    })
}

/// Resolve an already committed local answer for a transcript row arriving
/// after settlement. Each witness still belongs to the original turn.
pub(crate) fn persisted_final_answer(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    workspace: &str,
    conversation: &str,
    status: &StoreHistoryExecutionCoordinates,
    text: &str,
) -> Result<Option<(NativeTurnSource, String, u64)>, ChatEventLogError> {
    let lookup = |kind| {
        let key = native_publication_key(kind, &status.execution_id.as_str())?;
        local_set_in_connection(connection, workspace, conversation, &key)
    };
    let scope = lookup("scope")?;
    let terminal = lookup("terminal")?;
    let answer = lookup("final")?;
    if [&scope, &terminal, &answer]
        .iter()
        .any(|set| set.ambiguous || set.records.len() != 1)
    {
        return Ok(None);
    }
    let (scope, terminal, answer) = (&scope.records[0], &terminal.records[0], &answer.records[0]);
    if !terminal.same_scope(scope)
        || !terminal.same_scope(answer)
        || answer.sequence >= terminal.sequence
        || !matches!(&terminal.payload, WitnessPayload::Status { coordinates, adapter_generated: false }
            if coordinates == status && coordinates.status == echo_agent::agent::ExecutionStatusKind::Settled)
        || !matches!(&answer.payload, WitnessPayload::Final { text: expected, nonempty: true }
            if expected == &text_digest(text))
    {
        return Ok(None);
    }
    let Some(source) = terminal.source() else {
        return Ok(None);
    };
    if scope.source().as_ref() != Some(&source) || answer.source().as_ref() != Some(&source) {
        return Ok(None);
    }
    let key = native_publication_key(
        "product",
        &(
            &terminal.workspace_id,
            &terminal.conversation_id,
            &terminal.root_turn_id,
            &terminal.turn_id,
            &terminal.message_id,
        ),
    )?;
    let product = local_set_in_connection(connection, workspace, conversation, &key)?;
    if product.ambiguous || product.records.len() != 1 {
        return Ok(None);
    }
    let product = &product.records[0];
    if product.sequence <= terminal.sequence
        || !product.same_scope(terminal)
        || !matches!(&product.payload, WitnessPayload::Product { status } if status == "completed")
    {
        return Ok(None);
    }
    Ok(answer
        .agent_stream_id
        .as_ref()
        .map(|id| (source, id.clone(), answer.sequence)))
}

/// The activity pager receives an already selected original source, and still
/// verifies it against the actual current publication owner before reading rows.
pub(super) fn verify_display_source_in_connection(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    source: &NativeTurnSource,
) -> Result<(), ChatEventLogError> {
    let key = native_publication_key("scope", &source.execution_id)?;
    let set = local_set_in_connection(
        connection,
        &source.workspace_id,
        &source.conversation_id,
        &key,
    )?;
    let witness = single(&set)?.ok_or_else(|| {
        ChatEventLogError::InvalidIdentity(
            "native display source has no original publication witness".into(),
        )
    })?;
    if witness.source().as_ref() != Some(source) {
        return Err(ChatEventLogError::InvalidIdentity(
            "native activity source differs from original publication".into(),
        ));
    }
    Ok(())
}

async fn imported_strings(
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    keys: &[String],
    cancel: &echo_agent::agent::CancellationToken,
) -> Result<BTreeMap<String, String>, ChatEventLogError> {
    let snapshot = &selection.scope.store_snapshot;
    let result = store
        .get_history_metadata_nodes(
            context,
            StoreHistoryMetadataNodesRequest {
                conversation_id: snapshot.conversation_id.clone(),
                snapshot: snapshot.snapshot_id.clone(),
                selectors: keys
                    .iter()
                    .map(|key| StoreHistoryMetadataSelector {
                        message_id: selection.selector.message_id.clone(),
                        path: key.clone(),
                    })
                    .collect(),
                byte_budget: 256 * 1024,
            },
        )
        .await
        .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
    let mut values = BTreeMap::new();
    for lookup in result.items {
        if cancel.is_cancelled() {
            return Err(ChatEventLogError::NativeHistoryReadCancelled);
        }
        if lookup.message_id != selection.selector.message_id
            || lookup.version_id != selection.selector.manifest.version_id
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let Some(node) = lookup.node else {
            continue;
        };
        let value = match node.value {
            Some(StoreHistoryField::Loaded { value, .. }) => value,
            Some(StoreHistoryField::Deferred { reference }) => {
                if reference
                    .bytes
                    .is_none_or(|bytes| bytes > MAX_WITNESS_BYTES as u64)
                {
                    continue;
                }
                let chunk = store
                    .read_history_content(
                        context,
                        StoreHistoryContentRequest {
                            conversation_id: snapshot.conversation_id.clone(),
                            snapshot: snapshot.snapshot_id.clone(),
                            reference: reference.reference,
                            cursor: None,
                            limit: MAX_WITNESS_BYTES,
                        },
                    )
                    .await
                    .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
                if !chunk.complete || chunk.next_cursor.is_some() {
                    return Err(ChatEventLogError::Storage(
                        "native import witness scalar is incomplete".into(),
                    ));
                }
                serde_json::Value::String(chunk.content)
            }
            _ => continue,
        };
        if let Some(value) = value.as_str() {
            values.insert(lookup.path, value.to_string());
        }
    }
    Ok(values)
}

/// 首屏只关联轮次。已有原工具请求凭据时无需再读取完整的流式分片。
/// 导入记录、普通进度和缺少请求凭据的消息仍按首个已批准分片核验。
pub async fn approve_dialogue_message(
    log: &ChatEventLog,
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    scope: &NativeHistoryManifestScope,
    selector: NativeHistoryManifestSelector,
    cancel: &echo_agent::agent::CancellationToken,
) -> Result<NativeDisplayPageApproval, ChatEventLogError> {
    let header = NativeApprovedPartSelection {
        scope: scope.clone(),
        selector,
        approved: None,
    };
    let selector = &header.selector;
    if !matches!(selector.execution_coordinates, StoreHistoryField::Absent)
        || selector.manifest.approved.is_none()
    {
        return approve_native_history_display_page(log, store, context, &header, cancel).await;
    }
    if matches!(selector.import, NativeProvenanceField::Missing)
        && matches!(selector.presentation_import, NativeProvenanceField::Missing)
        && selector
            .tool_calls
            .as_ref()
            .is_some_and(|calls| calls.count != "0")
        && field(&selector.provider_response_coordinates)
            .and_then(|value| value.request_id.as_deref())
            .is_some_and(|id| !id.trim().is_empty())
    {
        let approval =
            approve_native_history_display_page(log, store, context, &header, cancel).await?;
        if let Some(source) = &approval.turn_source {
            if source.workspace_id != scope.workspace_id
                || source.conversation_id != scope.store_snapshot.conversation_id
            {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            return Ok(approval);
        }
    }
    let part = read_native_history_approved_part_selectors(
        store,
        context,
        &NativeHistoryManifestSelection {
            scope: scope.clone(),
            selectors: vec![selector.clone()],
        },
        NativeApprovedPartRequest {
            message_id: selector.message_id.clone(),
            after: None,
            limit: 1,
            byte_budget: 16 * 1024,
        },
        cancel,
    )
    .await
    .unwrap_or(header);
    approve_native_history_display_page(log, store, context, &part, cancel).await
}

/// Approves only the original approved-view physical references. The caller may
/// read those refs in bounded chunks after this returns; raw/candidate refs never
/// acquire display authority by being present in a manifest.
pub async fn approve_native_history_display_page(
    log: &ChatEventLog,
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    cancel: &echo_agent::agent::CancellationToken,
) -> Result<NativeDisplayPageApproval, ChatEventLogError> {
    if cancel.is_cancelled() {
        return Err(ChatEventLogError::NativeHistoryReadCancelled);
    }
    let snapshot = &selection.scope.store_snapshot;
    let verified = store
        .validate_history_snapshot(context, &snapshot.conversation_id, &snapshot.snapshot_id)
        .await
        .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
    if !super::native_manifest::same_snapshot(snapshot, &verified) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    if let Some(page) = &selection.approved {
        let view = selection
            .selector
            .manifest
            .approved
            .as_ref()
            .ok_or_else(|| {
                ChatEventLogError::InvalidIdentity(
                    "approved display page has no approved original view".into(),
                )
            })?;
        if page.page.view_kind != "approved"
            || page.page.view_reference != view.reference
            || page.page.message_id != selection.selector.message_id
            || page.page.version_id != selection.selector.manifest.version_id
            || page.page.message_digest != selection.selector.manifest.message_digest
            || page.page.items.len() != page.publication_keys.len()
            || page.page.items.len() > 50
            || page
                .page
                .items
                .iter()
                .zip(&page.publication_keys)
                .any(|(part, key)| key != &format!("block-sha256_{}", part.publication_digest.hex))
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
    }
    let expected = field(&selection.selector.execution_coordinates);
    let progress_filter = if expected.is_none() {
        let mut phases = vec![
            (echo_agent::agent::AssistantPhase::Reasoning, true),
            (echo_agent::agent::AssistantPhase::Commentary, false),
            (echo_agent::agent::AssistantPhase::PartialAnswer, false),
        ];
        if selection
            .selector
            .tool_calls
            .as_ref()
            .is_some_and(|calls| calls.count != "0")
        {
            phases.push((echo_agent::agent::AssistantPhase::Unknown, false));
        }
        Some(phases)
    } else {
        None
    };
    let predecessor = if let Some(page) = &selection.approved {
        if let Some(first) = page.page.items.first() {
            let position = first
                .position
                .parse::<u64>()
                .map_err(|error| ChatEventLogError::InvalidIdentity(error.to_string()))?;
            if position == 0 {
                None
            } else {
                let request = echo_agent::memory::StoreHistoryPartPageRequest {
                    conversation_id: snapshot.conversation_id.clone(),
                    snapshot: snapshot.snapshot_id.clone(),
                    view_reference: page.page.view_reference.clone(),
                    after: None,
                    limit: 1,
                    byte_budget: 64 * 1024,
                };
                let predecessor = if let Some(compact) =
                    crate::state::transcript::TranscriptStore::for_store(store)
                {
                    compact
                        .history_part_predecessor(context, request, position, progress_filter)
                        .await
                } else {
                    let sqlite = store
                        .transaction_participant()
                        .and_then(|store| {
                            store.downcast_ref::<echo_agent::memory::SqliteConversationStore>()
                        })
                        .ok_or_else(|| {
                            ChatEventLogError::Storage(
                                "bounded native predecessor requires the injected SQLite adapter"
                                    .into(),
                            )
                        })?;
                    sqlite
                        .bounded_history_part_predecessor(
                            context,
                            request,
                            position,
                            progress_filter,
                        )
                        .await
                };
                predecessor.map_err(|error| ChatEventLogError::Storage(error.to_string()))?
            }
        } else {
            None
        }
    } else {
        None
    };
    let mut keys = selection
        .approved
        .as_ref()
        .map(|page| page.publication_keys.clone())
        .unwrap_or_default();
    if let Some(previous) = predecessor.as_ref() {
        keys.push(format!("block-sha256_{}", previous.publication_digest.hex));
    }

    let tool_request = if expected.is_none_or(|coordinates| {
        coordinates.status == echo_agent::agent::ExecutionStatusKind::ToolPending
    }) && selection
        .selector
        .tool_calls
        .as_ref()
        .is_some_and(|calls| calls.count != "0")
    {
        field(&selection.selector.provider_response_coordinates)
            .and_then(|coordinates| coordinates.request_id.as_ref())
            .or_else(|| expected.and_then(|coordinates| coordinates.request_id.as_ref()))
            .filter(|request| !request.trim().is_empty())
    } else {
        None
    };
    if let Some(request) = tool_request {
        keys.push(native_publication_key("tool-request-v1", request)?);
    }
    if let Some(status) = expected {
        keys.push(native_publication_key("scope", &status.execution_id)?);
        keys.push(native_publication_key("final", &status.execution_id)?);
        keys.push(native_publication_key("terminal", &status.execution_id)?);
    }
    let original_log_generation = log
        .store
        .get()?
        .current_generation(&selection.scope.workspace_id, &snapshot.conversation_id)?;
    let original_log_head = log
        .store
        .get()?
        .latest_change_position(&selection.scope.workspace_id, &snapshot.conversation_id)?;
    let mut sets = BTreeMap::new();
    let imported = matches!(
        selection.selector.import,
        NativeProvenanceField::Present { .. } | NativeProvenanceField::Unloaded { .. }
    );
    let mut import_ready = !imported;
    if imported {
        let mut paths = vec![
            "/native_display_import/format".to_string(),
            "/native_display_import/message_digest".into(),
            "/native_display_import/original_message_serde_sha256".into(),
        ];
        paths.extend(
            keys.iter()
                .map(|key| format!("/native_display_import/witnesses/{key}")),
        );
        let values = imported_strings(store, context, selection, &paths, cancel).await?;
        let original_sha = match &selection.selector.import {
            NativeProvenanceField::Present { header, .. } => field(&header.message_content_sha256),
            _ => None,
        };
        import_ready = values
            .get("/native_display_import/format")
            .is_some_and(|value| value == FORMAT)
            && values.get("/native_display_import/message_digest")
                == Some(&selection.selector.manifest.message_digest)
            && original_sha.is_some_and(|sha| {
                values.get("/native_display_import/original_message_serde_sha256") == Some(sha)
            });
        if import_ready {
            for key in &keys {
                if let Some(value) = values.get(&format!("/native_display_import/witnesses/{key}"))
                {
                    sets.insert(
                        key.clone(),
                        serde_json::from_str::<WitnessSet>(value)
                            .map_err(|error| ChatEventLogError::Storage(error.to_string()))?,
                    );
                }
            }
        }
    } else if !keys.is_empty() {
        sets = read_business(log.store.get()?.database(), |connection| {
            keys.iter()
                .map(|key| {
                    let witness = local_set_in_connection(
                        connection,
                        &selection.scope.workspace_id,
                        &snapshot.conversation_id,
                        key,
                    )?;
                    Ok((key.clone(), witness))
                })
                .collect()
        })?;
    }
    let mut result = NativeDisplayPageApproval {
        scope: selection.scope.clone(),
        history_message_id: selection.selector.message_id.clone(),
        version_id: selection.selector.manifest.version_id.clone(),
        message_digest: selection.selector.manifest.message_digest.clone(),
        parts: Vec::new(),
        approved_content: None,
        final_answer_confirmed: false,
        final_answer_source: None,
        turn_source: None,
        has_more: selection
            .approved
            .as_ref()
            .is_some_and(|page| page.page.has_more),
        next_after: selection
            .approved
            .as_ref()
            .and_then(|page| page.page.next_after.clone()),
        complete: true,
        pending_detail_count: 0,
    };
    if matches!(
        selection.selector.execution_coordinates,
        StoreHistoryField::Deferred { .. }
    ) {
        result.complete = false;
        result.pending_detail_count = 1;
        return Ok(result);
    }
    if !import_ready {
        result.complete = false;
        result.pending_detail_count = 1;
        return Ok(result);
    }
    let mut previous: Option<&PublicationWitness> = if let Some(part) = predecessor.as_ref() {
        let key = format!("block-sha256_{}", part.publication_digest.hex);
        let record = sets
            .get(&key)
            .map(single)
            .transpose()?
            .flatten()
            .ok_or_else(|| {
                ChatEventLogError::InvalidEvent(
                    "approved predecessor has no original publication".into(),
                )
            })?;
        if !matches!(&record.payload,WitnessPayload::Block(block)if block_matches(block,part)) {
            return Err(ChatEventLogError::InvalidEvent(
                "approved predecessor differs from original publication".into(),
            ));
        }
        Some(record)
    } else {
        None
    };
    let mut used = HashSet::new();
    if let Some(page) = &selection.approved {
        for (part, key) in page.page.items.iter().zip(&page.publication_keys) {
            let Some(set) = sets.get(key) else {
                result.pending_detail_count += 1;
                continue;
            };
            let Some(witness) = single(set)? else {
                result.pending_detail_count += 1;
                continue;
            };
            let WitnessPayload::Block(block) = &witness.payload else {
                return Err(ChatEventLogError::InvalidEvent(
                    "native part witness has another payload kind".into(),
                ));
            };
            let progress = expected.is_none();
            let has_calls = selection
                .selector
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.count != "0");
            let eligible = !progress
                || match block.phase {
                    echo_agent::agent::AssistantPhase::Reasoning => true,
                    echo_agent::agent::AssistantPhase::Commentary
                    | echo_agent::agent::AssistantPhase::PartialAnswer => block.reasoning.is_none(),
                    echo_agent::agent::AssistantPhase::Unknown => {
                        has_calls && block.reasoning.is_none()
                    }
                    _ => false,
                };
            if !eligible {
                continue;
            }
            if !block_matches(block, part) {
                return Err(ChatEventLogError::InvalidEvent(
                    "approved native part differs from its original publication".into(),
                ));
            }
            let source = witness.source().ok_or_else(|| {
                ChatEventLogError::InvalidIdentity("native publication coordinates conflict".into())
            })?;
            if imported {
                let NativeProvenanceField::Present { header, .. } = &selection.selector.import
                else {
                    return Err(ChatEventLogError::NativeHistoryReadChanged);
                };
                if field(&header.source_workspace_id) != Some(&source.workspace_id)
                    || field(&header.source_conversation_id) != Some(&source.conversation_id)
                    || field(&header.source_root_turn_id) != Some(&source.root_turn_id)
                    || field(&header.source_turn_id) != Some(&source.turn_id)
                    || field(&header.source_message_id) != Some(&witness.message_id)
                    || field(&header.execution_id) != Some(&source.execution_id)
                {
                    return Err(ChatEventLogError::InvalidIdentity(
                        "imported display witness differs from original source header".into(),
                    ));
                }
            }
            if !imported
                && (source.workspace_id != selection.scope.workspace_id
                    || source.conversation_id != snapshot.conversation_id)
            {
                return Err(ChatEventLogError::InvalidIdentity(
                    "native publication belongs to another conversation".into(),
                ));
            }
            if let Some(status) = expected
                && (source.execution_id != status.execution_id
                    || status.request_id.as_ref() != Some(&block.request_id))
            {
                result.pending_detail_count += 1;
                continue;
            }
            if let Some(previous) = previous
                && (!witness.same_scope(previous)
                    || witness.execution_id != previous.execution_id
                    || witness.agent_stream_id != previous.agent_stream_id
                    || witness.agent_run_id != previous.agent_run_id
                    || witness.sequence <= previous.sequence
                    || witness.agent_sequence <= previous.agent_sequence)
            {
                return Err(ChatEventLogError::InvalidEvent(
                    "approved native publications cross owner or order".into(),
                ));
            }
            if !used.insert(witness.agent_event_id.clone()) {
                return Err(ChatEventLogError::InvalidEvent(
                    "approved native parts reuse one publication identity".into(),
                ));
            }
            if result
                .turn_source
                .as_ref()
                .is_some_and(|previous| previous != &source)
            {
                return Err(ChatEventLogError::InvalidEvent(
                    "native display page has different original owners".into(),
                ));
            }
            result.turn_source = Some(source.clone());
            previous = Some(witness);
            result.parts.push(NativeDisplayApprovedPart {
                position: part.position.clone(),
                part: part.clone(),
                source,
                publication_event_id: witness.agent_event_id.clone().ok_or_else(|| {
                    ChatEventLogError::InvalidIdentity(
                        "native publication has no agent identity".into(),
                    )
                })?,
                journal_source: NativeJournalCursor {
                    stream_id: witness.stream_id.clone(),
                    sequence: witness.sequence,
                },
            });
        }
    }
    if result.turn_source.is_none()
        && let Some(request) = tool_request
    {
        let key = native_publication_key("tool-request-v1", request)?;
        if let Some(record) = sets.get(&key).map(single).transpose()?.flatten() {
            let valid = matches!(&record.payload,WitnessPayload::Status{coordinates,adapter_generated:false}
                if coordinates.status==echo_agent::agent::ExecutionStatusKind::ToolPending
                    && coordinates.phase==echo_agent::agent::AgentPhase::Acting
                    && coordinates.request_id.as_ref()==Some(request)
                    && record.execution_id.as_ref()==Some(&coordinates.execution_id));
            if !valid || record.source().is_none() {
                return Err(ChatEventLogError::InvalidIdentity(
                    "original tool request owner conflicts".into(),
                ));
            }
            result.turn_source = record.source();
        }
    }
    if let Some(status) = expected
        && matches!(
            status.status,
            echo_agent::agent::ExecutionStatusKind::Failed
                | echo_agent::agent::ExecutionStatusKind::Cancelled
        )
    {
        let terminal_key = native_publication_key("terminal", &status.execution_id)?;
        let scope_key = native_publication_key("scope", &status.execution_id)?;
        if let (Some(terminal), Some(scope)) = (
            sets.get(&terminal_key).map(single).transpose()?.flatten(),
            sets.get(&scope_key).map(single).transpose()?.flatten(),
        ) {
            if imported {
                verify_import_source(selection, terminal)?;
                verify_import_source(selection, scope)?;
            }
            if matches!(&terminal.payload, WitnessPayload::Status {
                coordinates,
                adapter_generated: false,
            } if coordinates == status)
                && terminal.same_scope(scope)
                && terminal.source() == scope.source()
                && let Some(source) = terminal.source()
            {
                if result
                    .turn_source
                    .as_ref()
                    .is_some_and(|existing| existing != &source)
                {
                    return Err(ChatEventLogError::InvalidEvent(
                        "terminal native publication crosses owner".into(),
                    ));
                }
                result.turn_source = Some(source);
            }
        }
    }
    // Final text is independently checked against the original final/status/product facts.
    if let Some(status) = expected {
        let terminal_key = native_publication_key("terminal", &status.execution_id)?;
        let final_key = native_publication_key("final", &status.execution_id)?;
        let scope_key = native_publication_key("scope", &status.execution_id)?;
        if let (Some(terminal), Some(final_event), Some(scope)) = (
            sets.get(&terminal_key).map(single).transpose()?.flatten(),
            sets.get(&final_key).map(single).transpose()?.flatten(),
            sets.get(&scope_key).map(single).transpose()?.flatten(),
        ) {
            if imported {
                verify_import_source(selection, terminal)?;
                verify_import_source(selection, final_event)?;
                verify_import_source(selection, scope)?;
            }
            let status_matches = matches!(&terminal.payload,WitnessPayload::Status{coordinates,adapter_generated:false} if coordinates==status && coordinates.status==echo_agent::agent::ExecutionStatusKind::Settled);
            if status_matches
                && terminal.same_scope(final_event)
                && terminal.same_scope(scope)
                && terminal.source().is_some()
                && final_event.sequence < terminal.sequence
            {
                let product_key = native_publication_key(
                    "product",
                    &(
                        &terminal.workspace_id,
                        &terminal.conversation_id,
                        &terminal.root_turn_id,
                        &terminal.turn_id,
                        &terminal.message_id,
                    ),
                )?;
                let product = if imported {
                    let path = format!("/native_display_import/witnesses/{product_key}");
                    let values = imported_strings(
                        store,
                        context,
                        selection,
                        std::slice::from_ref(&path),
                        cancel,
                    )
                    .await?;
                    values
                        .get(&path)
                        .map(|value| serde_json::from_str::<WitnessSet>(value))
                        .transpose()
                        .map_err(|error| ChatEventLogError::Storage(error.to_string()))?
                        .unwrap_or_default()
                } else {
                    local_set(
                        log,
                        &selection.scope.workspace_id,
                        &snapshot.conversation_id,
                        &product_key,
                    )?
                };
                if let (
                    WitnessPayload::Final {
                        text,
                        nonempty: true,
                    },
                    Some(content),
                    Some(product),
                ) = (
                    &final_event.payload,
                    selection.selector.manifest.candidate_content.as_ref(),
                    single(&product)?,
                ) && matches_ref(text, content)
                    && product.same_scope(terminal)
                    && product.sequence > terminal.sequence
                    && matches!(&product.payload,WitnessPayload::Product{status}if status=="completed")
                {
                    result.final_answer_confirmed = true;
                    result.approved_content = Some(content.clone());
                    result.turn_source = terminal.source();
                    result.final_answer_source = Some(NativeFinalAnswerSource {
                        execution_id: status.execution_id.clone(),
                        request_id: status.request_id.clone().unwrap_or_default(),
                        sequence: status.sequence.parse().map_err(
                            |error: std::num::ParseIntError| {
                                ChatEventLogError::InvalidIdentity(error.to_string())
                            },
                        )?,
                        blocks: result
                            .parts
                            .iter()
                            .filter(|part| {
                                part.part.request_id
                                    == status.request_id.as_deref().unwrap_or_default()
                                    && matches!(
                                        part.part.phase,
                                        echo_agent::agent::AssistantPhase::FinalAnswer
                                            | echo_agent::agent::AssistantPhase::Unknown
                                    )
                            })
                            .map(|part| {
                                Ok(crate::conversation_projection::NativeFinalAnswerBlock {
                                    request_id: part.part.request_id.clone(),
                                    block_id: part.part.block_id.clone(),
                                    sequence: part.part.sequence.parse::<u64>().map_err(
                                        |error| {
                                            ChatEventLogError::InvalidIdentity(error.to_string())
                                        },
                                    )?,
                                    publication_event_id: part.publication_event_id.clone(),
                                })
                            })
                            .collect::<Result<_, ChatEventLogError>>()?,
                    });
                }
            }
        }
    }
    result.complete = result.pending_detail_count == 0;
    if cancel.is_cancelled() {
        return Err(ChatEventLogError::NativeHistoryReadCancelled);
    }
    let verified = store
        .validate_history_snapshot(context, &snapshot.conversation_id, &snapshot.snapshot_id)
        .await
        .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
    if !super::native_manifest::same_snapshot(snapshot, &verified) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    if !imported
        && (original_log_generation
            != log
                .store
                .get()?
                .current_generation(&selection.scope.workspace_id, &snapshot.conversation_id)?
            || original_log_head
                != log.store.get()?.latest_change_position(
                    &selection.scope.workspace_id,
                    &snapshot.conversation_id,
                )?)
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    Ok(result)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NativeDisplayToolSourceKind {
    Invocation,
    ImportedDeclaration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayApprovedToolCall {
    pub source_kind: NativeDisplayToolSourceKind,
    pub header: echo_agent::memory::StoreHistoryToolCallHeader,
    pub source: NativeTurnSource,
    pub publication_event_id: String,
    pub journal_source: NativeJournalCursor,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDisplayToolCallApproval {
    pub scope: NativeHistoryManifestScope,
    pub history_message_id: String,
    pub version_id: String,
    pub message_digest: String,
    pub tool_calls: Vec<NativeDisplayApprovedToolCall>,
    pub has_more: bool,
    pub next_after: Option<String>,
    pub complete: bool,
    pub pending_detail_count: usize,
}
/// Read-only tool summaries require the original request owner and original
/// call name/argument identity. A call id from a typed header alone grants none.
pub async fn approve_native_history_tool_call_page(
    log: &ChatEventLog,
    store: &dyn ConversationStore,
    context: PersistenceCallContext,
    selection: &NativeApprovedPartSelection,
    request: echo_agent::memory::StoreHistoryToolCallPageRequest,
    cancel: &echo_agent::agent::CancellationToken,
) -> Result<NativeDisplayToolCallApproval, ChatEventLogError> {
    if cancel.is_cancelled() {
        return Err(ChatEventLogError::NativeHistoryReadCancelled);
    }
    let snapshot = &selection.scope.store_snapshot;
    let calls = selection.selector.tool_calls.as_ref().ok_or_else(|| {
        ChatEventLogError::InvalidIdentity("native message has no original tool-call view".into())
    })?;
    if request.conversation_id != snapshot.conversation_id
        || request.snapshot != snapshot.snapshot_id
        || request.reference != calls.reference
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let page = store
        .get_history_tool_call_page(context, request)
        .await
        .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
    let digests = page
        .items
        .iter()
        .map(|header| header.arguments_canonical_sha256.clone())
        .collect::<Vec<_>>();
    if page.message_id != selection.selector.message_id
        || page.version_id != selection.selector.manifest.version_id
        || page.message_digest != selection.selector.manifest.message_digest
        || page.items.len() != digests.len()
    {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    let mut result = NativeDisplayToolCallApproval {
        scope: selection.scope.clone(),
        history_message_id: page.message_id,
        version_id: page.version_id,
        message_digest: page.message_digest,
        tool_calls: Vec::new(),
        has_more: page.has_more,
        next_after: page.next_after,
        complete: true,
        pending_detail_count: 0,
    };
    let request_id = field(&selection.selector.provider_response_coordinates)
        .and_then(|value| value.request_id.as_ref())
        .or_else(|| {
            field(&selection.selector.execution_coordinates)
                .and_then(|value| value.request_id.as_ref())
        });
    let Some(request_id) = request_id else {
        result.complete = false;
        result.pending_detail_count = page.items.len();
        return Ok(result);
    };
    let request_key = native_publication_key("tool-request-v1", request_id)?;
    let mut sets = BTreeMap::new();
    let mut keys = vec![request_key.clone()];
    for header in &page.items {
        keys.push(native_publication_key("tool-call", &header.call_id)?);
    }
    let imported = matches!(
        selection.selector.import,
        NativeProvenanceField::Present { .. } | NativeProvenanceField::Unloaded { .. }
    );
    if imported {
        let mut paths = vec![
            "/native_display_import/format".into(),
            "/native_display_import/message_digest".into(),
            "/native_display_import/original_message_serde_sha256".into(),
        ];
        paths.extend(
            keys.iter()
                .map(|key| format!("/native_display_import/witnesses/{key}")),
        );
        let values = imported_strings(store, context, selection, &paths, cancel).await?;
        let original = match &selection.selector.import {
            NativeProvenanceField::Present { header, .. } => field(&header.message_content_sha256),
            _ => None,
        };
        let valid = values
            .get("/native_display_import/format")
            .is_some_and(|value| value == FORMAT)
            && values.get("/native_display_import/message_digest")
                == Some(&selection.selector.manifest.message_digest)
            && original.is_some_and(|value| {
                values.get("/native_display_import/original_message_serde_sha256") == Some(value)
            });
        if !valid {
            result.complete = false;
            result.pending_detail_count = page.items.len();
            return Ok(result);
        }
        for key in &keys {
            if let Some(value) = values.get(&format!("/native_display_import/witnesses/{key}")) {
                sets.insert(
                    key.clone(),
                    serde_json::from_str::<WitnessSet>(value)
                        .map_err(|error| ChatEventLogError::Storage(error.to_string()))?,
                );
            }
        }
    } else {
        for key in &keys {
            sets.insert(
                key.clone(),
                local_set(
                    log,
                    &selection.scope.workspace_id,
                    &snapshot.conversation_id,
                    key,
                )?,
            );
        }
    }
    let Some(owner) = sets.get(&request_key).map(single).transpose()?.flatten() else {
        result.complete = false;
        result.pending_detail_count = page.items.len();
        return Ok(result);
    };
    if !matches!(&owner.payload,WitnessPayload::Status{coordinates,adapter_generated:false}if coordinates.status==echo_agent::agent::ExecutionStatusKind::ToolPending&&coordinates.phase==echo_agent::agent::AgentPhase::Acting&&coordinates.request_id.as_ref()==Some(request_id))
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "original tool request status is not a real admitted owner".into(),
        ));
    }
    if imported {
        verify_import_source(selection, owner)?;
    }
    let source = owner.source().ok_or_else(|| {
        ChatEventLogError::InvalidIdentity("original tool request coordinates conflict".into())
    })?;
    for (header, digest) in page.items.into_iter().zip(digests) {
        let key = native_publication_key("tool-call", &header.call_id)?;
        let Some(record) = sets.get(&key).map(single).transpose()?.flatten() else {
            result.pending_detail_count += 1;
            continue;
        };
        if imported {
            verify_import_source(selection, record)?;
        }
        if header.arguments_canonical_sha256.as_ref() != digest.as_ref() {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let (source_kind, call_id, name, arguments_sha256) = match &record.payload {
            WitnessPayload::ToolCall {
                call_id,
                name,
                arguments_sha256,
            } => (
                NativeDisplayToolSourceKind::Invocation,
                call_id,
                name,
                arguments_sha256,
            ),
            WitnessPayload::ImportedToolDeclaration {
                call_id,
                name,
                arguments_sha256,
            } if imported => (
                NativeDisplayToolSourceKind::ImportedDeclaration,
                call_id,
                name,
                arguments_sha256,
            ),
            _ => {
                return Err(ChatEventLogError::InvalidIdentity(
                    "native tool declaration cannot acquire actual invocation authority".into(),
                ));
            }
        };
        if !record.same_scope(owner)
            || record.source().as_ref() != Some(&source)
            || call_id != &header.call_id
            || name != &header.function_name
            || Some(arguments_sha256) != digest.as_ref()
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "tool call header differs from the original invocation or owner".into(),
            ));
        }
        result.tool_calls.push(NativeDisplayApprovedToolCall {
            source_kind,
            header,
            source: source.clone(),
            publication_event_id: record.agent_event_id.clone().ok_or_else(|| {
                ChatEventLogError::InvalidIdentity(
                    "tool invocation has no original event identity".into(),
                )
            })?,
            journal_source: NativeJournalCursor {
                stream_id: record.stream_id.clone(),
                sequence: record.sequence,
            },
        });
    }
    result.complete = result.pending_detail_count == 0;
    let verified = store
        .validate_history_snapshot(context, &snapshot.conversation_id, &snapshot.snapshot_id)
        .await
        .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
    if !super::native_manifest::same_snapshot(snapshot, &verified) {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    if cancel.is_cancelled() {
        return Err(ChatEventLogError::NativeHistoryReadCancelled);
    }
    Ok(result)
}

#[cfg(test)]
mod prepared_digest_tests {
    use super::*;
    use echo_agent::agent::{
        AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
    };
    use echo_agent::llm::types::{ProviderOutputSource, ReasoningBlock};

    fn original(reasoning: Option<ReasoningBlock>) -> anyhow::Result<ChatEventEnvelope> {
        let identity = EventIdentity::for_chat(
            Some("conversation".into()),
            "turn",
            "root",
            Some("run".into()),
        )?
        .with_execution_id("execution")?;
        let native = EventEnvelope::new(
            &identity,
            1,
            None,
            AgentEvent::AssistantMessage {
                block: AssistantMessageBlock {
                    provider_source: Some(ProviderOutputSource {
                        protocol: echo_agent::llm::LlmApiProtocol::Responses,
                        request_id: "provider-coordinate-distinct-from-block-request".into(),
                        item_id: "native-item".into(),
                        output_index: u32::MAX,
                        content_index: Some(u32::MAX),
                        content_kind: Some("reasoning".into()),
                        phase: Some("analysis".into()),
                    }),
                    request_id: "native-request".into(),
                    block_id: "original-block".into(),
                    sequence: u64::MAX,
                    phase: AssistantPhase::Reasoning,
                    delta: "原文🙂\n\"signed\"".into(),
                    complete: false,
                    provider: Some("original-provider".into()),
                    reasoning,
                },
            },
        )?;
        Ok(ChatEventEnvelope {
            journal_generation: None,
            schema_version: CHAT_EVENT_SCHEMA_VERSION,
            event_id: "original-chat-event".into(),
            content_hash: "change-integrity-is-a-different-preimage".into(),
            sequence: 1,
            stream_id: "original-chat-stream".into(),
            workspace_id: "workspace".into(),
            conversation_id: Some("conversation".into()),
            root_turn_id: "root".into(),
            turn_id: "turn".into(),
            message_id: "root".into(),
            timestamp: native.timestamp,
            payload: ChatDriverEvent::Agent(Box::new(native)),
        })
    }

    #[test]
    fn prepared_witnesses_preserve_original_event_block_and_opaque_preimages() -> anyhow::Result<()>
    {
        for reasoning in [
            None,
            Some(ReasoningBlock::Signed {
                thinking: "思考原文🙂".into(),
                signature: "opaque-signature".into(),
            }),
            Some(ReasoningBlock::Redacted {
                data: "opaque-redacted".into(),
            }),
            Some(ReasoningBlock::Opaque {
                provider: "original-provider".into(),
                id: "opaque-item".into(),
                data: "opaque-encrypted-bytes".into(),
                summary: vec!["原摘要🙂".into()],
            }),
        ] {
            let event = original(reasoning)?;
            let prepared = native_anchor_refs::PreparedNativeEventDigests::new(&event);
            let expected = event_witnesses(&event)?;
            let actual = event_witnesses_with_digests(&event, Some(&prepared))?;
            assert_eq!(
                actual.len(),
                2,
                "original scope and block witnesses remain separate"
            );
            assert_eq!(
                serde_json::to_value(&actual)?,
                serde_json::to_value(&expected)?
            );
            assert_eq!(prepared.event_sha256(&event)?, json_digest(&event)?.sha256);
            assert_eq!(
                prepared.publication_fact_key(&event)?,
                native_publication_fact_key(&event)?
            );
            let ChatDriverEvent::Agent(agent) = &event.payload else {
                return Err(anyhow::anyhow!("fixture lost original native event"));
            };
            let AgentEvent::AssistantMessage { block } = &agent.payload else {
                return Err(anyhow::anyhow!("fixture lost original native block"));
            };
            assert_eq!(
                prepared.block_sha256(&event)?,
                Some(json_digest(block)?.sha256)
            );
            let value = serde_json::to_value(WitnessSet {
                records: actual.into_iter().map(|(_, witness)| witness).collect(),
                ambiguous: false,
            })?;
            let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(&value)?;
            assert_eq!(json_digest(&value)?.bytes, u64::try_from(bytes.len())?);
        }
        Ok(())
    }

    #[test]
    fn prepared_display_digests_reject_equal_or_foreign_event_rebinding() -> anyhow::Result<()> {
        let event = original(None)?;
        let prepared = native_anchor_refs::PreparedNativeEventDigests::new(&event);
        let equal = event.clone();
        assert!(matches!(
            event_witnesses_with_digests(&equal, Some(&prepared)),
            Err(ChatEventLogError::InvalidIdentity(_))
        ));
        assert!(matches!(
            prepared.publication_fact_key(&equal),
            Err(ChatEventLogError::InvalidIdentity(_))
        ));
        let mut foreign = event.clone();
        foreign.workspace_id = "foreign-workspace".into();
        assert!(matches!(
            event_witnesses_with_digests(&foreign, Some(&prepared)),
            Err(ChatEventLogError::InvalidIdentity(_))
        ));
        let independent = native_anchor_refs::PreparedNativeEventDigests::new(&equal);
        assert_eq!(
            serde_json::to_value(event_witnesses_with_digests(&equal, Some(&independent))?)?,
            serde_json::to_value(event_witnesses(&equal)?)?
        );
        Ok(())
    }
}
