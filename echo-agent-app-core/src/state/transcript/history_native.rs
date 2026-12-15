//! On-demand native views of one immutable compact transcript row.

use echo_agent::{
    agent::{AssistantMessageBlock, ExecutionStatus},
    llm::types::{Message, ProviderOutputSource, ProviderResponseMetadata, ToolCall},
    memory::{
        CanonicalBlockPublicationDigest, StoreHistoryContentChunk, StoreHistoryContentRef,
        StoreHistoryContentRequest, StoreHistoryExecutionCoordinates, StoreHistoryField,
        StoreHistoryNativeManifest, StoreHistoryNativeView, StoreHistoryPartHeader,
        StoreHistoryPartPage, StoreHistoryPartPageRequest, StoreHistoryProviderResponseCoordinates,
        StoreHistoryProviderSourceCoordinates, StoreHistorySnapshot, StoreHistoryToolCallHeader,
        StoreHistoryToolCallManifest, StoreHistoryToolCallPage, StoreHistoryToolCallPageRequest,
    },
    utils::canonical_json::canonical_json_bytes,
};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};

use super::super::super::{MESSAGE_CODEC, PackedMessage, StoredEnvelope, read_payload};
use super::{
    Connection, ContentRange, HistorySnapshot, OptionalExtension, PersistenceCallContext,
    StorageResult, TranscriptStore, content_chunk, decode, digest, history_token, invalid,
    json_size, params, read_text_blob_range, serialization_error, snapshot, sql_error,
};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum View {
    Raw,
    Approved,
    ToolCalls,
    Message,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewRef {
    snapshot_digest: String,
    message_id: i64,
    message_digest: String,
    payload_digest: String,
    view: View,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewCursor {
    reference_digest: String,
    position: usize,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Field {
    Delta,
    Reasoning,
    ProviderSource,
    ProviderCoordinates,
    ToolArguments,
    ExecutionStatus,
    ExecutionCoordinates,
    ProviderResponse,
    ProviderResponseCoordinates,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FieldRef {
    native: ViewRef,
    position: usize,
    field: Field,
    bytes: u64,
    sha256: String,
}

type Manifest = (
    StoreHistoryNativeManifest,
    Option<StoreHistoryToolCallManifest>,
);

/// The message row carries bounded summaries. The complete original values
/// remain in the packed message and are resolved only by explicit field reads.
#[derive(Serialize, Deserialize)]
struct HeaderField<T> {
    bytes: u64,
    sha256: String,
    value: Option<T>,
}

impl<T: Serialize> HeaderField<T> {
    fn prepare(value: T) -> StorageResult<Self> {
        let physical = serde_json::to_string(&value).map_err(serialization_error)?;
        Ok(Self {
            bytes: physical.len() as u64,
            sha256: digest(physical.as_bytes()),
            value: (physical.len() <= 2048).then_some(value),
        })
    }

    fn into_field(self, owner: &ViewRef, field: Field) -> StorageResult<StoreHistoryField<T>> {
        let reference = owner.field_identity(0, field, self.bytes, self.sha256)?;
        if let Some(value) = self.value {
            let physical = serde_json::to_string(&value).map_err(serialization_error)?;
            if physical.len() > 2048
                || reference.bytes != Some(physical.len() as u64)
                || reference.sha256.as_deref() != Some(digest(physical.as_bytes()).as_str())
            {
                return Err(
                    invalid("compact history header disagrees with its field identity").into(),
                );
            }
            Ok(StoreHistoryField::Loaded { value, reference })
        } else {
            Ok(StoreHistoryField::Deferred { reference })
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct NativeHistoryHeader {
    execution_status: Option<HeaderField<ExecutionStatus>>,
    execution_coordinates: Option<HeaderField<StoreHistoryExecutionCoordinates>>,
    provider_response: Option<HeaderField<ProviderResponseMetadata>>,
    provider_response_coordinates: Option<HeaderField<StoreHistoryProviderResponseCoordinates>>,
}

pub(in super::super::super) fn prepare_native_history_header(
    message: &Message,
) -> StorageResult<String> {
    let status = message.execution_status.as_ref();
    let response = message.provider_response.as_ref();
    let header = NativeHistoryHeader {
        execution_status: status.cloned().map(HeaderField::prepare).transpose()?,
        execution_coordinates: status
            .map(StoreHistoryExecutionCoordinates::from)
            .map(HeaderField::prepare)
            .transpose()?,
        provider_response: response.cloned().map(HeaderField::prepare).transpose()?,
        provider_response_coordinates: response
            .map(StoreHistoryProviderResponseCoordinates::from)
            .map(HeaderField::prepare)
            .transpose()?,
    };
    serde_json::to_string(&header).map_err(|error| serialization_error(error).into())
}

impl NativeHistoryHeader {
    pub(super) fn fill(
        self,
        info: &mut echo_agent::memory::StoreHistoryMessageInfo,
        snapshot_digest: &str,
        message_id: i64,
        payload_digest: String,
        dialogue: bool,
    ) -> StorageResult<()> {
        let manifest = info
            .native_manifest
            .as_ref()
            .ok_or_else(|| invalid("compact history header has no native manifest"))?;
        let owner = ViewRef {
            snapshot_digest: snapshot_digest.to_owned(),
            message_id,
            message_digest: manifest.message_digest.clone(),
            payload_digest,
            view: View::Message,
        };
        info.execution_status = self
            .execution_status
            .map(|value| value.into_field(&owner, Field::ExecutionStatus))
            .transpose()?
            .unwrap_or(StoreHistoryField::Absent);
        info.execution_coordinates = self
            .execution_coordinates
            .map(|value| value.into_field(&owner, Field::ExecutionCoordinates))
            .transpose()?
            .unwrap_or(StoreHistoryField::Absent);
        if !dialogue {
            info.provider_response = self
                .provider_response
                .map(|value| value.into_field(&owner, Field::ProviderResponse))
                .transpose()?
                .unwrap_or(StoreHistoryField::Absent);
        }
        // 工具轮次只需要有界的请求坐标。完整响应和分片留到展开时读取。
        if !dialogue
            || info
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.count != "0")
        {
            info.provider_response_coordinates = self
                .provider_response_coordinates
                .map(|value| value.into_field(&owner, Field::ProviderResponseCoordinates))
                .transpose()?
                .unwrap_or(StoreHistoryField::Absent);
        }
        Ok(())
    }
}

pub(super) fn manifest(
    snapshot_digest: &str,
    message_id: i64,
    message_digest: String,
    payload_digest: String,
    raw_count: Option<u64>,
    approved_count: Option<u64>,
    tool_count: Option<u64>,
) -> StorageResult<Manifest> {
    let reference = |view| {
        history_token(&ViewRef {
            snapshot_digest: snapshot_digest.to_owned(),
            message_id,
            message_digest: message_digest.clone(),
            payload_digest: payload_digest.clone(),
            view,
        })
    };
    let native_view = |view, block_count| -> StorageResult<StoreHistoryNativeView> {
        Ok(StoreHistoryNativeView {
            reference: reference(view)?,
            block_count,
            sources: Vec::new(),
            sources_complete: block_count == 0,
        })
    };
    let raw = raw_count
        .map(|count| native_view(View::Raw, count))
        .transpose()?;
    let approved = approved_count
        .map(|count| native_view(View::Approved, count))
        .transpose()?;
    let tools = tool_count
        .map(|count| -> StorageResult<_> {
            Ok(StoreHistoryToolCallManifest {
                count: count.to_string(),
                reference: reference(View::ToolCalls)?,
            })
        })
        .transpose()?;
    Ok((
        StoreHistoryNativeManifest {
            version_id: version(&payload_digest),
            message_digest,
            candidate_content: None,
            raw,
            approved,
        },
        tools,
    ))
}

pub(super) fn version(message_digest: &str) -> String {
    format!("compact:{message_digest}")
}

fn require_ref(reference: &ViewRef, frozen: &StoreHistorySnapshot) -> StorageResult<()> {
    if reference.snapshot_digest != digest(&frozen.snapshot_id)
        || reference.message_id <= 0
        || reference.message_digest.len() != 64
        || reference.payload_digest.len() != 64
    {
        return Err(invalid("compact native reference does not match its snapshot").into());
    }
    Ok(())
}

fn decode_view(token: &str, frozen: &StoreHistorySnapshot) -> StorageResult<ViewRef> {
    let reference: ViewRef = decode(token)?;
    require_ref(&reference, frozen)?;
    if history_token(&reference)? != token {
        return Err(invalid("compact native view reference is not canonical").into());
    }
    Ok(reference)
}

fn load(
    connection: &Connection,
    frozen: &HistorySnapshot,
    reference: &ViewRef,
) -> StorageResult<PackedMessage> {
    let (mut message, _) = read_native_payload::<PackedMessage>(
        connection,
        frozen,
        reference.message_id,
        &reference.payload_digest,
        Some(&reference.message_digest),
    )?;
    message.restore_blocks(connection)?;
    Ok(message)
}

pub(super) fn read_native_payload<T: serde::de::DeserializeOwned>(
    connection: &Connection,
    frozen: &HistorySnapshot,
    message_id: i64,
    payload_digest: &str,
    message_digest: Option<&str>,
) -> StorageResult<(T, MetadataOverrides)> {
    let (inline, blob, stored_envelope) = connection
        .query_row(
            "SELECT inline_payload, content_id, stored_envelope
             FROM echo_agent_message
             WHERE id = ?1 AND conversation_id = ?2 AND epoch = ?3
               AND canonical_ordinal <= ?4 AND internal_display = 0
               AND native_payload_sha256 = ?5
               AND (?6 IS NULL OR native_message_sha256 = ?6)",
            params![
                message_id,
                frozen.conversation,
                frozen.epoch,
                frozen.head,
                payload_digest,
                message_digest,
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, bool>(2)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| invalid("compact native message is outside its frozen source"))?;
    let payload = read_payload(connection, inline, blob, MESSAGE_CODEC)?;
    if digest(&payload) != payload_digest {
        return Err(invalid("compact native message digest does not match its bytes").into());
    }
    if stored_envelope {
        let envelope: StoredEnvelope<T> =
            serde_json::from_slice(&payload).map_err(serialization_error)?;
        let message = envelope
            .native
            .ok_or_else(|| invalid("compact native message is absent"))?;
        Ok((
            message,
            MetadataOverrides {
                values: envelope.attachment_overrides,
                content_removed: envelope
                    .attachment_removals
                    .iter()
                    .any(|key| key == "content"),
            },
        ))
    } else {
        Ok((
            serde_json::from_slice(&payload).map_err(serialization_error)?,
            MetadataOverrides::default(),
        ))
    }
}

#[derive(Default)]
pub(super) struct MetadataOverrides {
    pub(super) values: serde_json::Map<String, serde_json::Value>,
    pub(super) content_removed: bool,
}

fn part_positions(message: &PackedMessage, view: View) -> StorageResult<&[usize]> {
    let positions = match view {
        View::Raw => message.raw.as_deref(),
        View::Approved => message.approved.as_deref(),
        View::ToolCalls | View::Message => None,
    };
    positions.ok_or_else(|| invalid("compact native part view is absent").into())
}

fn part_at(
    message: &PackedMessage,
    view: View,
    position: usize,
) -> StorageResult<&AssistantMessageBlock> {
    part_positions(message, view)?
        .get(position)
        .and_then(|index| message.parts.get(*index))
        .ok_or_else(|| invalid("compact native part position is absent").into())
}

fn tools(message: &PackedMessage) -> StorageResult<&[ToolCall]> {
    message
        .message
        .tool_calls
        .as_deref()
        .ok_or_else(|| invalid("compact native tool-call view is absent").into())
}

fn tool_at(message: &PackedMessage, position: usize) -> StorageResult<&ToolCall> {
    tools(message)?
        .get(position)
        .ok_or_else(|| invalid("compact native tool-call position is absent").into())
}

fn bounds(limit: usize, budget: usize) -> StorageResult<()> {
    if !(1..=50).contains(&limit) || !(1024..=8 * 1024 * 1024).contains(&budget) {
        return Err(invalid("invalid compact native page limits").into());
    }
    Ok(())
}

fn start_position(token: Option<&str>, reference: &str, count: usize) -> StorageResult<usize> {
    let Some(token) = token else {
        return Ok(0);
    };
    let cursor: ViewCursor = decode(token)?;
    if cursor.reference_digest != digest(reference)
        || cursor.position >= count
        || history_token(&cursor)? != token
    {
        return Err(invalid("compact native cursor does not match its view").into());
    }
    Ok(cursor.position + 1)
}

fn next_cursor(reference: &str, position: usize, count: usize) -> StorageResult<Option<String>> {
    (position + 1 < count)
        .then(|| {
            history_token(&ViewCursor {
                reference_digest: digest(reference),
                position,
            })
        })
        .transpose()
}

impl ViewRef {
    fn field_ref(
        &self,
        position: usize,
        field: Field,
        physical: &str,
    ) -> StorageResult<StoreHistoryContentRef> {
        let bytes = physical.len() as u64;
        let sha256 = digest(physical);
        self.field_identity(position, field, bytes, sha256)
    }

    fn field_identity(
        &self,
        position: usize,
        field: Field,
        bytes: u64,
        sha256: String,
    ) -> StorageResult<StoreHistoryContentRef> {
        let reference = history_token(&FieldRef {
            native: Self {
                snapshot_digest: self.snapshot_digest.clone(),
                message_id: self.message_id,
                message_digest: self.message_digest.clone(),
                payload_digest: self.payload_digest.clone(),
                view: self.view,
            },
            position,
            field,
            bytes,
            sha256: sha256.clone(),
        })?;
        Ok(StoreHistoryContentRef {
            reference,
            bytes: Some(bytes),
            sha256: Some(sha256),
        })
    }

    fn json_field<T: Serialize>(
        &self,
        position: usize,
        field: Field,
        value: Option<T>,
    ) -> StorageResult<StoreHistoryField<T>> {
        let Some(value) = value else {
            return Ok(StoreHistoryField::Absent);
        };
        let physical = serde_json::to_string(&value).map_err(serialization_error)?;
        let reference = self.field_ref(position, field, &physical)?;
        Ok(if physical.len() <= 2048 {
            StoreHistoryField::Loaded { value, reference }
        } else {
            StoreHistoryField::Deferred { reference }
        })
    }

    fn source_fields(
        &self,
        position: usize,
        value: Option<&ProviderOutputSource>,
    ) -> StorageResult<(
        StoreHistoryField<ProviderOutputSource>,
        StoreHistoryField<StoreHistoryProviderSourceCoordinates>,
    )> {
        Ok((
            self.json_field(position, Field::ProviderSource, value.cloned())?,
            self.json_field(
                position,
                Field::ProviderCoordinates,
                value.map(StoreHistoryProviderSourceCoordinates::from),
            )?,
        ))
    }

    fn part(
        &self,
        position: usize,
        part: &AssistantMessageBlock,
    ) -> StorageResult<StoreHistoryPartHeader> {
        let (provider_source, provider_coordinates) =
            self.source_fields(position, part.provider_source.as_ref())?;
        let reasoning = part
            .reasoning
            .as_ref()
            .map(|reasoning| {
                let physical = serde_json::to_string(reasoning).map_err(serialization_error)?;
                self.field_ref(position, Field::Reasoning, &physical)
            })
            .transpose()?;
        let original = canonical_json_bytes(part).map_err(serialization_error)?;
        let source_identity = serde_json::json!({
            "request_id": part.request_id,
            "block_id": part.block_id,
            "provider": part.provider,
            "native_source": part.provider_source,
        });
        let source = serde_json::to_vec(&source_identity).map_err(serialization_error)?;
        Ok(StoreHistoryPartHeader {
            provider_coordinates,
            position: position.to_string(),
            source_id: format!("source:{}", digest(&source)),
            request_id: part.request_id.clone(),
            block_id: part.block_id.clone(),
            provider: part.provider.clone(),
            provider_source,
            phase: part.phase,
            sequence: part.sequence.to_string(),
            complete: part.complete,
            reasoning_present: reasoning.is_some(),
            publication_digest: CanonicalBlockPublicationDigest {
                encoding: "assistant-block-canonical-v1".into(),
                algorithm: "sha256".into(),
                hex: digest(&original),
            },
            delta: self.field_ref(position, Field::Delta, &part.delta)?,
            reasoning,
        })
    }

    fn tool(
        &self,
        position: usize,
        call: &ToolCall,
        raw: &str,
    ) -> StorageResult<StoreHistoryToolCallHeader> {
        let (provider_source, provider_coordinates) =
            self.source_fields(position, call.provider_source.as_ref())?;
        let reference = self.field_ref(position, Field::ToolArguments, raw)?;
        let arguments = if raw.len() <= 2048 {
            StoreHistoryField::Loaded {
                value: raw.to_owned(),
                reference,
            }
        } else {
            StoreHistoryField::Deferred { reference }
        };
        let arguments_canonical_sha256 = serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .map(|json| {
                canonical_json_bytes(&json)
                    .map(digest)
                    .map_err(serialization_error)
            })
            .transpose()?;
        Ok(StoreHistoryToolCallHeader {
            arguments,
            arguments_canonical_sha256,
            provider_coordinates,
            position: position.to_string(),
            call_id: call.id.clone(),
            call_type: call.call_type.clone(),
            function_name: call.function.name.clone(),
            provider_source,
        })
    }
}

pub(in super::super) fn part_page(
    store: &TranscriptStore,
    context: PersistenceCallContext,
    request: StoreHistoryPartPageRequest,
) -> BoxFuture<'_, StorageResult<StoreHistoryPartPage>> {
    let db = store.0.clone();
    let owner = db.clone();
    Box::pin(async move {
        db.read(Some(context), move |connection| {
            let tx = connection.unchecked_transaction().map_err(sql_error)?;
            bounds(request.limit, request.byte_budget)?;
            let (frozen, public) = snapshot(
                &owner,
                &tx,
                &request.conversation_id,
                Some(&request.snapshot),
            )?;
            let reference = decode_view(&request.view_reference, &public)?;
            let kind = match reference.view {
                View::Raw => "raw",
                View::Approved => "approved",
                View::ToolCalls | View::Message => {
                    return Err(invalid("compact reference is not a part view").into());
                }
            };
            let message = load(&tx, &frozen, &reference)?;
            let count = part_positions(&message, reference.view)?.len();
            let start = start_position(request.after.as_deref(), &request.view_reference, count)?;
            let mut page = StoreHistoryPartPage {
                snapshot: public,
                message_id: reference.message_id.to_string(),
                version_id: version(&reference.payload_digest),
                message_digest: reference.message_digest.clone(),
                view_kind: kind.into(),
                view_reference: request.view_reference,
                block_count: count.to_string(),
                items: Vec::new(),
                has_more: false,
                next_after: None,
            };
            for position in start..count.min(start.saturating_add(request.limit)) {
                let after = next_cursor(&page.view_reference, position, count)?;
                page.items
                    .push(reference.part(position, part_at(&message, reference.view, position)?)?);
                let previous = std::mem::replace(&mut page.next_after, after);
                page.has_more = page.next_after.is_some();
                if json_size(&page)? > request.byte_budget {
                    page.items.pop();
                    page.next_after = previous;
                    page.has_more = page.next_after.is_some();
                    break;
                }
            }
            if (start < count && page.items.is_empty()) || json_size(&page)? > request.byte_budget {
                return Err(invalid("compact native part header exceeds its page budget").into());
            }
            Ok(page)
        })
        .await
    })
}

pub(in super::super) fn part_predecessor(
    store: &TranscriptStore,
    context: PersistenceCallContext,
    request: StoreHistoryPartPageRequest,
    position: u64,
    eligible: Option<Vec<(echo_agent::agent::AssistantPhase, bool)>>,
) -> BoxFuture<'_, StorageResult<Option<StoreHistoryPartHeader>>> {
    let database = store.0.clone();
    let owner = database.clone();
    Box::pin(async move {
        database
            .read(Some(context), move |connection| {
                let transaction = connection.unchecked_transaction().map_err(sql_error)?;
                let (frozen, public) = snapshot(
                    &owner,
                    &transaction,
                    &request.conversation_id,
                    Some(&request.snapshot),
                )?;
                let reference = decode_view(&request.view_reference, &public)?;
                if reference.view != View::Approved {
                    return Err(invalid("compact predecessor requires the approved view").into());
                }
                let message = load(&transaction, &frozen, &reference)?;
                let positions = part_positions(&message, View::Approved)?;
                let position = usize::try_from(position)
                    .ok()
                    .filter(|position| *position < positions.len())
                    .ok_or_else(|| invalid("compact predecessor position is outside its view"))?;
                for preceding in (0..position).rev() {
                    let part = part_at(&message, View::Approved, preceding)?;
                    if eligible.as_ref().is_none_or(|eligible| {
                        eligible.iter().any(|(phase, allow_reasoning)| {
                            *phase == part.phase && (*allow_reasoning || part.reasoning.is_none())
                        })
                    }) {
                        return reference.part(preceding, part).map(Some);
                    }
                }
                Ok(None)
            })
            .await
    })
}

pub(in super::super) fn tool_page(
    store: &TranscriptStore,
    context: PersistenceCallContext,
    request: StoreHistoryToolCallPageRequest,
) -> BoxFuture<'_, StorageResult<StoreHistoryToolCallPage>> {
    let db = store.0.clone();
    let owner = db.clone();
    Box::pin(async move {
        db.read(Some(context), move |connection| {
            let tx = connection.unchecked_transaction().map_err(sql_error)?;
            bounds(request.limit, request.byte_budget)?;
            let (frozen, public) = snapshot(
                &owner,
                &tx,
                &request.conversation_id,
                Some(&request.snapshot),
            )?;
            let reference = decode_view(&request.reference, &public)?;
            if reference.view != View::ToolCalls {
                return Err(invalid("compact reference is not a tool-call view").into());
            }
            let message = load(&tx, &frozen, &reference)?;
            let original = tools(&message)?;
            let count = original.len();
            let start = start_position(request.after.as_deref(), &request.reference, count)?;
            let mut page = StoreHistoryToolCallPage {
                snapshot: public,
                message_id: reference.message_id.to_string(),
                version_id: version(&reference.payload_digest),
                message_digest: reference.message_digest.clone(),
                reference: request.reference,
                count: count.to_string(),
                items: Vec::new(),
                has_more: false,
                next_after: None,
            };
            for (position, call) in original.iter().enumerate().skip(start).take(request.limit) {
                let after = next_cursor(&page.reference, position, count)?;
                let spilled = tool_argument_blob(&message, position)?
                    .map(|content_id| super::super::super::tool_arguments::read(&tx, content_id))
                    .transpose()?;
                let arguments = spilled.as_deref().unwrap_or(&call.function.arguments);
                page.items.push(reference.tool(position, call, arguments)?);
                let previous = std::mem::replace(&mut page.next_after, after);
                page.has_more = page.next_after.is_some();
                if json_size(&page)? > request.byte_budget {
                    page.items.pop();
                    page.next_after = previous;
                    page.has_more = page.next_after.is_some();
                    break;
                }
            }
            if (start < count && page.items.is_empty()) || json_size(&page)? > request.byte_budget {
                return Err(
                    invalid("compact native tool-call header exceeds its page budget").into(),
                );
            }
            Ok(page)
        })
        .await
    })
}

pub(super) fn read_field(
    connection: &Connection,
    frozen: &HistorySnapshot,
    public: &StoreHistorySnapshot,
    request: StoreHistoryContentRequest,
) -> StorageResult<StoreHistoryContentChunk> {
    use std::borrow::Cow;

    let reference: FieldRef = decode(&request.reference)?;
    require_ref(&reference.native, public)?;
    if history_token(&reference)? != request.reference {
        return Err(invalid("compact native field reference is not canonical").into());
    }
    let message = load(connection, frozen, &reference.native)?;
    if matches!(
        (reference.native.view, reference.field),
        (View::ToolCalls, Field::ToolArguments)
    ) && let Some(content_id) = tool_argument_blob(&message, reference.position)?
    {
        let valid: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM echo_agent_content_blob
             WHERE content_id = ?1 AND codec = ?2 AND byte_length = ?3 AND lower(hex(sha256)) = ?4)",
            params![
                content_id,
                echo_agent::sqlite::CODEC_TEXT,
                i64::try_from(reference.bytes).map_err(|_| invalid("tool argument length exceeds SQLite range"))?,
                reference.sha256,
            ],
            |row| row.get(0),
        ).map_err(sql_error)?;
        if !valid {
            return Err(invalid("tool argument content differs from its reference").into());
        }
        let range = ContentRange::new(&request, reference.bytes)?;
        let chunk = read_text_blob_range(connection, content_id, &range)?;
        return content_chunk(request.reference, range, chunk);
    }
    let source = |source: Option<&ProviderOutputSource>| -> StorageResult<Cow<'_, str>> {
        let value = source.ok_or_else(|| invalid("compact native provider source is absent"))?;
        let physical = match reference.field {
            Field::ProviderSource => serde_json::to_string(value),
            Field::ProviderCoordinates => {
                serde_json::to_string(&StoreHistoryProviderSourceCoordinates::from(value))
            }
            _ => {
                return Err(
                    invalid("compact native provider field does not match its view").into(),
                );
            }
        };
        Ok(Cow::Owned(physical.map_err(serialization_error)?))
    };
    let physical = match (reference.native.view, reference.field) {
        (View::Message, field) if reference.position == 0 => {
            let status = message.message.execution_status.as_ref();
            let response = message.message.provider_response.as_ref();
            let physical = match field {
                Field::ExecutionStatus => status.map(serde_json::to_string),
                Field::ExecutionCoordinates => status.map(|value| {
                    serde_json::to_string(&StoreHistoryExecutionCoordinates::from(value))
                }),
                Field::ProviderResponse => response.map(serde_json::to_string),
                Field::ProviderResponseCoordinates => response.map(|value| {
                    serde_json::to_string(&StoreHistoryProviderResponseCoordinates::from(value))
                }),
                _ => None,
            }
            .ok_or_else(|| invalid("compact native message field is absent"))?;
            Cow::Owned(physical.map_err(serialization_error)?)
        }
        (View::ToolCalls, Field::ToolArguments) => Cow::Borrowed(
            tool_at(&message, reference.position)?
                .function
                .arguments
                .as_str(),
        ),
        (View::ToolCalls, Field::ProviderSource | Field::ProviderCoordinates) => source(
            tool_at(&message, reference.position)?
                .provider_source
                .as_ref(),
        )?,
        (View::Raw | View::Approved, field) => {
            let part = part_at(&message, reference.native.view, reference.position)?;
            match field {
                Field::Delta => Cow::Borrowed(part.delta.as_str()),
                Field::Reasoning => {
                    let value = part
                        .reasoning
                        .as_ref()
                        .ok_or_else(|| invalid("compact native reasoning is absent"))?;
                    Cow::Owned(serde_json::to_string(value).map_err(serialization_error)?)
                }
                Field::ProviderSource | Field::ProviderCoordinates => {
                    source(part.provider_source.as_ref())?
                }
                _ => {
                    return Err(invalid("compact native field does not match its view").into());
                }
            }
        }
        (View::ToolCalls | View::Message, _) => {
            return Err(invalid("compact native field does not match its view").into());
        }
    };
    if physical.len() as u64 != reference.bytes || digest(physical.as_bytes()) != reference.sha256 {
        return Err(invalid("compact native field length or digest changed").into());
    }
    let range = ContentRange::new(&request, reference.bytes)?;
    let chunk = range.slice(&physical)?;
    content_chunk(request.reference, range, chunk)
}

fn tool_argument_blob(message: &PackedMessage, position: usize) -> StorageResult<Option<&str>> {
    if message.tool_argument_refs.is_empty() {
        return Ok(None);
    }
    let calls = tools(message)?;
    if calls.len() != message.tool_argument_refs.len() || position >= calls.len() {
        return Err(invalid("tool argument references disagree with call positions").into());
    }
    let reference = message.tool_argument_refs[position].as_deref();
    if reference.is_some() && !calls[position].function.arguments.is_empty() {
        return Err(invalid("tool argument has two storage locations").into());
    }
    Ok(reference)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::{Context, Result};
    use echo_agent::{
        agent::AssistantPhase,
        llm::types::{FunctionCall, Message, ReasoningBlock},
        memory::{ConversationStore, StoreHistoryPageRequest},
    };

    use super::*;

    #[tokio::test]
    async fn compact_native_history_preserves_message_level_coordinates_and_large_fields()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = TranscriptStore::open(
            &directory.path().join("state.sqlite"),
            "product",
            "workspace",
        )?;
        store.create_conversation("chat", 1)?;
        let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
        let status = ExecutionStatus {
            adapter_generated: false,
            execution_id: "execution".into(),
            request_id: Some("request".into()),
            sequence: u64::MAX,
            phase: echo_agent::agent::AgentPhase::Terminal,
            status: echo_agent::agent::ExecutionStatusKind::Failed,
            reason: Some("原始原因🧪".repeat(1000)),
        };
        let provider = ProviderResponseMetadata {
            replay: Default::default(),
            protocol: echo_agent::llm::LlmApiProtocol::Responses,
            provider: "test".into(),
            request_id: Some("request".into()),
            model: Some(serde_json::Value::Null),
            stop_reason: None,
            stop_sequence: None,
            status: None,
            incomplete_details: None,
            usage: Some(serde_json::json!({"count": u64::MAX, "large": "原始值".repeat(20000)})),
        };
        let mut message = Message::assistant("unconfirmed".into());
        message.execution_status = Some(status.clone());
        message.provider_response = Some(provider.clone());
        let id = store.append("chat", 1, "native", message)?;
        let request = StoreHistoryPageRequest {
            conversation_id: "chat".into(),
            snapshot: None,
            before: None,
            limit: 1,
            byte_budget: 8192,
        };
        let page = store.get_history_page(context, request.clone()).await?;
        let info = &page.message_info[&id.to_string()];
        assert!(page.messages[0].content.is_none());
        let StoreHistoryField::Loaded { value, .. } = &info.execution_coordinates else {
            anyhow::bail!("execution coordinates missing");
        };
        assert_eq!(value, &StoreHistoryExecutionCoordinates::from(&status));
        let StoreHistoryField::Loaded { value, .. } = &info.provider_response_coordinates else {
            anyhow::bail!("provider coordinates missing");
        };
        assert_eq!(
            value,
            &StoreHistoryProviderResponseCoordinates::from(&provider)
        );
        let StoreHistoryField::Deferred {
            reference: status_ref,
        } = &info.execution_status
        else {
            anyhow::bail!("large status was not deferred");
        };
        let StoreHistoryField::Deferred {
            reference: provider_ref,
        } = &info.provider_response
        else {
            anyhow::bail!("large provider response was not deferred");
        };
        for (reference, expected) in [
            (status_ref, serde_json::to_string(&status)?),
            (provider_ref, serde_json::to_string(&provider)?),
        ] {
            let mut restored = String::new();
            let mut cursor = None;
            loop {
                let chunk = store
                    .read_history_content(
                        context,
                        StoreHistoryContentRequest {
                            conversation_id: "chat".into(),
                            snapshot: page.snapshot.snapshot_id.clone(),
                            reference: reference.reference.clone(),
                            cursor,
                            limit: 4096,
                        },
                    )
                    .await?;
                restored.push_str(&chunk.content);
                if chunk.complete {
                    break;
                }
                cursor = chunk.next_cursor;
            }
            assert_eq!(restored, expected);
        }
        let dialogue = store
            .get_dialogue_history_page(context, request, false)
            .await?;
        let info = &dialogue.message_info[&id.to_string()];
        assert!(matches!(
            info.execution_coordinates,
            StoreHistoryField::Loaded { .. }
        ));
        assert!(matches!(info.provider_response, StoreHistoryField::Absent));
        Ok(())
    }

    #[tokio::test]
    async fn compact_native_history_preserves_order_scope_and_deferred_fields() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = TranscriptStore::open(
            &directory.path().join("state.sqlite"),
            "product",
            "workspace",
        )?;
        store.create_conversation("chat", 1)?;
        store.create_conversation("other", 1)?;
        let context = PersistenceCallContext::with_timeout(Duration::from_secs(10))?;
        let large = "你🧪".repeat(10_000);
        let reasoning = ReasoningBlock::Redacted { data: "raw".into() };
        let raw = AssistantMessageBlock {
            provider_source: None,
            block_id: "block".into(),
            request_id: "request".into(),
            sequence: u64::MAX,
            phase: AssistantPhase::Reasoning,
            delta: large.clone(),
            complete: true,
            provider: None,
            reasoning: Some(reasoning.clone()),
        };
        let approved = AssistantMessageBlock {
            phase: AssistantPhase::Commentary,
            delta: "approved".into(),
            reasoning: None,
            ..raw.clone()
        };
        let mut message = Message::assistant("unconfirmed final".into());
        message.assistant_blocks = Some(vec![raw.clone(), raw.clone()]);
        message.approved_assistant_blocks = Some(vec![approved.clone()]);
        let mut arguments = serde_json::json!({ "name": large }).to_string();
        arguments.insert(1, ' ');
        message.tool_calls = Some(vec![ToolCall {
            provider_source: None,
            id: "call".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "run".into(),
                arguments: arguments.clone(),
            },
        }]);
        let expected_digest = digest(canonical_json_bytes(&message)?);
        let id = store.append("chat", 1, "mixed", message)?;
        let page = store
            .get_history_page(
                context,
                StoreHistoryPageRequest {
                    conversation_id: "chat".into(),
                    snapshot: None,
                    before: None,
                    limit: 10,
                    byte_budget: 8192,
                },
            )
            .await?;
        assert_eq!(page.messages.len(), 1);
        assert!(page.messages[0].content.is_none());
        let info = &page.message_info[&id.to_string()];
        let native = info
            .native_manifest
            .as_ref()
            .context("native manifest missing")?;
        assert!(native.candidate_content.is_none());
        assert_eq!(native.message_digest, expected_digest);
        let raw_view = native.raw.as_ref().context("raw view missing")?;
        let approved_view = native.approved.as_ref().context("approved view missing")?;
        assert_eq!(raw_view.block_count, 2);
        assert_eq!(approved_view.block_count, 1);
        let raw_request = StoreHistoryPartPageRequest {
            conversation_id: "chat".into(),
            snapshot: page.snapshot.snapshot_id.clone(),
            view_reference: raw_view.reference.clone(),
            after: None,
            limit: 1,
            byte_budget: 8192,
        };
        let first = store
            .get_history_part_page(context, raw_request.clone())
            .await?;
        assert_eq!(first.items[0].position, "0");
        assert_eq!(first.items[0].sequence, u64::MAX.to_string());
        let second = store
            .get_history_part_page(
                context,
                StoreHistoryPartPageRequest {
                    after: first.next_after.clone(),
                    ..raw_request.clone()
                },
            )
            .await?;
        assert_eq!(second.items[0].position, "1");
        assert_eq!(
            second.items[0].publication_digest,
            first.items[0].publication_digest
        );
        assert!(!second.has_more);
        let approved_request = StoreHistoryPartPageRequest {
            view_reference: approved_view.reference.clone(),
            ..raw_request.clone()
        };
        assert!(
            store
                .get_history_part_page(
                    context,
                    StoreHistoryPartPageRequest {
                        after: first.next_after.clone(),
                        ..approved_request.clone()
                    }
                )
                .await
                .is_err()
        );
        let approved_page = store
            .get_history_part_page(context, approved_request)
            .await?;
        assert!(!approved_page.items[0].reasoning_present);
        assert_ne!(
            approved_page.items[0].publication_digest,
            first.items[0].publication_digest
        );
        assert!(
            store
                .get_history_part_page(
                    context,
                    StoreHistoryPartPageRequest {
                        conversation_id: "other".into(),
                        ..raw_request
                    }
                )
                .await
                .is_err()
        );

        let calls = store
            .get_history_tool_call_page(
                context,
                StoreHistoryToolCallPageRequest {
                    conversation_id: "chat".into(),
                    snapshot: page.snapshot.snapshot_id.clone(),
                    reference: info
                        .tool_calls
                        .as_ref()
                        .context("tool view missing")?
                        .reference
                        .clone(),
                    after: None,
                    limit: 2,
                    byte_budget: 8192,
                },
            )
            .await?;
        let StoreHistoryField::Deferred { reference: tool } = &calls.items[0].arguments else {
            anyhow::bail!("large tool arguments were not deferred");
        };
        let reasoning_ref = first.items[0]
            .reasoning
            .as_ref()
            .context("reasoning ref missing")?;
        for (reference, expected) in [
            (&first.items[0].delta, large),
            (reasoning_ref, serde_json::to_string(&reasoning)?),
            (tool, arguments),
        ] {
            let mut restored = String::new();
            let mut cursor = None;
            loop {
                let chunk = store
                    .read_history_content(
                        context,
                        StoreHistoryContentRequest {
                            conversation_id: "chat".into(),
                            snapshot: page.snapshot.snapshot_id.clone(),
                            reference: reference.reference.clone(),
                            cursor,
                            limit: 4096,
                        },
                    )
                    .await?;
                restored.push_str(&chunk.content);
                if chunk.complete {
                    break;
                }
                cursor = chunk.next_cursor;
            }
            assert_eq!(restored, expected);
        }
        store.retire_conversation("chat", 1)?;
        assert!(
            store
                .read_history_content(
                    context,
                    StoreHistoryContentRequest {
                        conversation_id: "chat".into(),
                        snapshot: page.snapshot.snapshot_id,
                        reference: tool.reference.clone(),
                        cursor: None,
                        limit: 4096,
                    }
                )
                .await
                .is_err()
        );
        Ok(())
    }
}
