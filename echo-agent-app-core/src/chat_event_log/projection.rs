// 查询/追平只读一个固定原journal batch；调用者可用Pending中的cursor续接，
// 不能把tail4096或尚未追平的投影冒充完整history。
const NATIVE_HISTORY_PROJECTION_BATCH: usize = REPLAY_BATCH_SIZE;
const NATIVE_TOOL_REQUEST_VERSION: u32 = 1;

fn native_history_message_requires_publications(message: &echo_agent::llm::types::Message) -> bool {
    message.role == echo_agent::llm::types::Role::Assistant
        && (message
            .approved_assistant_blocks
            .as_ref()
            .is_some_and(|blocks| !blocks.is_empty())
            || message.execution_status.is_some()
            || crate::conversation_projection::tool_only_request_id(message).is_some())
}

fn native_tool_request_key(event: &ChatEventEnvelope) -> Result<Option<String>, ChatEventLogError> {
    let ChatDriverEvent::Agent(agent) = &event.payload else {
        return Ok(None);
    };
    let echo_agent::agent::AgentEvent::ExecutionStatus(status) = &agent.payload else {
        return Ok(None);
    };
    if status.status != echo_agent::agent::ExecutionStatusKind::ToolPending
        || status.adapter_generated
    {
        return Ok(None);
    }
    status
        .request_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .map(|id| native_publication_key("tool-request-v1", &id))
        .transpose()
}

fn native_publication_key<T: Serialize>(
    kind: &str,
    value: &T,
) -> Result<String, ChatEventLogError> {
    let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(value)
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
    Ok(format!("{kind}-{}", digest(&bytes)))
}

fn native_product_key(event: &ChatEventEnvelope) -> Result<String, ChatEventLogError> {
    native_publication_key(
        "product",
        &(
            &event.workspace_id,
            &event.conversation_id,
            &event.root_turn_id,
            &event.turn_id,
            &event.message_id,
        ),
    )
}

fn native_publication_fact_key(
    event: &ChatEventEnvelope,
) -> Result<Option<String>, ChatEventLogError> {
    use echo_agent::agent::{AgentEvent, ExecutionStatusKind};
    match &event.payload {
        ChatDriverEvent::Agent(agent) => match &agent.payload {
            AgentEvent::AssistantMessage { block } => {
                native_publication_key("block", block).map(Some)
            }
            AgentEvent::FinalAnswer(_) => agent
                .execution_id
                .as_ref()
                .map(|execution| native_publication_key("final", &execution.as_str()))
                .transpose(),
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
                    .map(|execution| native_publication_key("terminal", &execution.as_str()))
                    .transpose()
            }
            _ => Ok(None),
        },
        ChatDriverEvent::TurnStatus { status }
            if matches!(status.as_str(), "completed" | "failed" | "cancelled") =>
        {
            native_product_key(event).map(Some)
        }
        _ => Ok(None),
    }
}

fn native_execution_scope_key(
    event: &ChatEventEnvelope,
) -> Result<Option<String>, ChatEventLogError> {
    match &event.payload {
        ChatDriverEvent::Agent(agent) => agent
            .execution_id
            .as_ref()
            .map(|execution| native_publication_key("scope", &execution.as_str()))
            .transpose(),
        _ => Ok(None),
    }
}

/// A checkpoint state row as stored in `chat_control`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedCheckpoint<S> {
    journal_identity: String,
    sequence: u64,
    state: S,
}

/// One loaded checkpoint of a derived projection.
struct ChatCheckpointFrame<S> {
    journal_identity: JournalIdentity,
    sequence: u64,
    state: S,
}

/// The current native state is owned by publication rows. Both normal reads
/// and the append transaction use the same reducers through this storage view.
trait NativeProjectionAuthority {
    fn journal(&self) -> &ChatChangeAuthority;
    fn expected_stream_id(&self) -> &str;
    fn publication_fact_key(
        &self,
        event: &ChatEventEnvelope,
    ) -> Result<Option<String>, ChatEventLogError> {
        native_publication_fact_key(event)
    }
    fn load_native_state(&self, key: &str) -> Result<Option<serde_json::Value>, ChatEventLogError>;
    fn save_native_state(
        &self,
        key: &str,
        payload: serde_json::Value,
    ) -> Result<(), ChatEventLogError>;
    fn load_anchor(
        &self,
        key: &str,
    ) -> Result<Option<ChatCheckpointFrame<NativePublicationAnchor>>, ChatEventLogError>;
    fn preserve_anchor(
        &self,
        event: &ChatEventEnvelope,
        key: &str,
        confirmed: u64,
    ) -> Result<(), ChatEventLogError>;
}

impl NativeProjectionAuthority for StreamAuthority {
    fn journal(&self) -> &ChatChangeAuthority {
        &self.journal
    }
    fn expected_stream_id(&self) -> &str {
        &self.expected_stream_id
    }
    fn load_native_state(&self, key: &str) -> Result<Option<serde_json::Value>, ChatEventLogError> {
        if key.starts_with("presentation-") {
            return read_business(self.journal.store.database(), |connection| {
                native_display_activity::load_native_display_activity_checkpoint(
                    connection,
                    &self.workspace_id,
                    &self.conversation_id,
                    key,
                    self.journal.journal_identity(),
                    self.journal.last_sequence(),
                )
            });
        }
        self.journal
            .store
            .publication(&self.workspace_id, &self.conversation_id, key)
            .map(|row| row.map(|row| row.source))
    }
    fn save_native_state(
        &self,
        key: &str,
        payload: serde_json::Value,
    ) -> Result<(), ChatEventLogError> {
        write_business(self.journal.store.database(), |connection| {
            write_native_state(
                connection,
                &chat_event_scope(&self.workspace_id, &self.conversation_id),
                key,
                payload,
            )
        })
    }
    fn load_anchor(
        &self,
        key: &str,
    ) -> Result<Option<ChatCheckpointFrame<NativePublicationAnchor>>, ChatEventLogError> {
        read_business(self.journal.store.database(), |connection| {
            native_anchor_refs::load_in_connection(
                connection,
                &chat_event_scope(&self.workspace_id, &self.conversation_id),
                key,
            )
        })
    }
    fn preserve_anchor(
        &self,
        event: &ChatEventEnvelope,
        key: &str,
        confirmed: u64,
    ) -> Result<(), ChatEventLogError> {
        write_business(self.journal.store.database(), |connection| {
            native_anchor_refs::preserve_in_connection(
                connection,
                &chat_event_scope(&self.workspace_id, &self.conversation_id),
                self.journal.journal_identity(),
                event,
                key,
                confirmed,
            )
        })
    }
}

/// This view does no independent commits or database-owner calls: all original
/// facts, usage, acceptance and presentation rows use the append's transaction.
struct NativeAppendTransaction<'a> {
    connection: &'a echo_agent::sqlite::rusqlite::Connection,
    prepared: Option<&'a native_anchor_refs::PreparedNativeEventDigests<'a>>,
    journal: ChatChangeAuthority,
    stream: String,
}
impl NativeProjectionAuthority for NativeAppendTransaction<'_> {
    fn journal(&self) -> &ChatChangeAuthority {
        &self.journal
    }
    fn expected_stream_id(&self) -> &str {
        &self.stream
    }
    fn publication_fact_key(
        &self,
        event: &ChatEventEnvelope,
    ) -> Result<Option<String>, ChatEventLogError> {
        match self.prepared {
            Some(prepared) => prepared.publication_fact_key(event),
            None => native_publication_fact_key(event),
        }
    }
    fn load_native_state(&self, key: &str) -> Result<Option<serde_json::Value>, ChatEventLogError> {
        if key.starts_with("presentation-") {
            return native_display_activity::load_native_display_activity_checkpoint(
                self.connection,
                &self.journal.workspace_id,
                &self.journal.conversation_id,
                key,
                self.journal.journal_identity(),
                self.journal.last_sequence(),
            );
        }
        read_publication(
            self.connection,
            &chat_event_scope(&self.journal.workspace_id, &self.journal.conversation_id),
            key,
        )
        .map(|row| row.map(|row| row.source))
    }
    fn save_native_state(
        &self,
        key: &str,
        payload: serde_json::Value,
    ) -> Result<(), ChatEventLogError> {
        write_native_state(
            self.connection,
            &chat_event_scope(&self.journal.workspace_id, &self.journal.conversation_id),
            key,
            payload,
        )
    }
    fn load_anchor(
        &self,
        key: &str,
    ) -> Result<Option<ChatCheckpointFrame<NativePublicationAnchor>>, ChatEventLogError> {
        native_anchor_refs::load_in_connection(
            self.connection,
            &chat_event_scope(&self.journal.workspace_id, &self.journal.conversation_id),
            key,
        )
    }
    fn preserve_anchor(
        &self,
        event: &ChatEventEnvelope,
        key: &str,
        confirmed: u64,
    ) -> Result<(), ChatEventLogError> {
        native_anchor_refs::preserve_in_connection_with_digests(
            self.connection,
            &chat_event_scope(&self.journal.workspace_id, &self.journal.conversation_id),
            self.journal.journal_identity(),
            event,
            key,
            confirmed,
            self.prepared,
        )
    }
}

fn write_native_state(
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    key: &str,
    payload: serde_json::Value,
) -> Result<(), ChatEventLogError> {
    let current = read_publication(connection, scope, key)?;
    if let Some(current) = current.as_ref() {
        let before = current
            .source
            .get("sequence")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                ChatEventLogError::Storage("native current row has no valid position".into())
            })?;
        let next = payload
            .get("sequence")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                ChatEventLogError::Storage("native current write has no valid position".into())
            })?;
        if next < before {
            return Err(ChatEventLogError::StaleRevision {
                identity: key.into(),
                expected: next,
                actual: before,
            });
        }
        if next == before {
            return if current.source == payload {
                Ok(())
            } else {
                Err(ChatEventLogError::Storage(format!(
                    "native current row {key} conflicts at position {next}"
                )))
            };
        }
    }
    write_publication(
        connection,
        scope,
        &ChatPublicationWrite {
            publication_key: key,
            turn_id: None,
            source: payload,
            selection: ChatPublicationSelection::Absent,
            expected_revision: current.as_ref().map(|row| row.revision),
        },
    )?;
    Ok(())
}

struct NativeCurrentCheckpoint<'a, S> {
    authority: &'a dyn NativeProjectionAuthority,
    name: String,
    _state: std::marker::PhantomData<fn() -> S>,
}
impl<S> NativeCurrentCheckpoint<'_, S>
where
    S: Serialize + serde::de::DeserializeOwned + Clone,
{
    fn load(&self) -> Result<Option<ChatCheckpointFrame<S>>, ChatEventLogError> {
        let Some(payload) = self.authority.load_native_state(&self.name)? else {
            return Ok(None);
        };
        let stored: PersistedCheckpoint<S> = serde_json::from_value(payload).map_err(|error| {
            corrupt(
                self.authority.journal().directory(),
                format!("native current row is invalid: {error}"),
            )
        })?;
        let identity = JournalIdentity::parse(&stored.journal_identity).map_err(|error| {
            corrupt(
                self.authority.journal().directory(),
                format!("native current generation is invalid: {error}"),
            )
        })?;
        Ok(Some(ChatCheckpointFrame {
            journal_identity: identity,
            sequence: stored.sequence,
            state: stored.state,
        }))
    }
    fn save(
        &self,
        identity: &JournalIdentity,
        state: &S,
        through: u64,
    ) -> Result<(), ChatEventLogError> {
        let payload = serde_json::to_value(PersistedCheckpoint {
            journal_identity: identity.as_str().to_string(),
            sequence: through,
            state: state.clone(),
        })
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
        self.authority.save_native_state(&self.name, payload)
    }
}
fn native_history_checkpoint<'a, S>(
    authority: &'a dyn NativeProjectionAuthority,
    name: &str,
) -> NativeCurrentCheckpoint<'a, S> {
    NativeCurrentCheckpoint {
        authority,
        name: name.into(),
        _state: std::marker::PhantomData,
    }
}

fn validate_native_anchor(
    authority: &dyn NativeProjectionAuthority,
    expected_key: &str,
    frame: &ChatCheckpointFrame<NativePublicationAnchor>,
) -> Result<(), ChatEventLogError> {
    let path = authority.journal().directory();
    if &frame.journal_identity != authority.journal().journal_identity()
        || frame.sequence > authority.journal().last_sequence()
        || frame.state.key != expected_key
        || frame.state.records.len() > 2
    {
        return Err(corrupt(
            path,
            "native publication checkpoint identity/key/coverage mismatch",
        ));
    }
    for event in &frame.state.records {
        if event.stream_id != authority.expected_stream_id()
            || event.sequence > frame.sequence
            || (native_publication_fact_key(event)?.as_deref() != Some(expected_key)
                && native_execution_scope_key(event)?.as_deref() != Some(expected_key)
                && native_tool_request_key(event)?.as_deref() != Some(expected_key)
                && !usage_anchor_keys(event)?
                    .iter()
                    .any(|key| key == expected_key))
        {
            return Err(corrupt(
                path,
                "native publication checkpoint contains a foreign original record",
            ));
        }
        validate_driver_event(&event.payload)?;
        validate_event_stream_identity(
            &event.workspace_id,
            event.conversation_id.as_deref(),
            &event.root_turn_id,
            &event.payload,
        )?;
    }
    Ok(())
}

fn preserve_native_publication(
    authority: &dyn NativeProjectionAuthority,
    event: &ChatEventEnvelope,
    confirmed_through: u64,
) -> Result<(), ChatEventLogError> {
    // 原statusful validator检查同execution全部Agent事件的outer scope。
    // 每个不同scope保原record见证，不能丢掉Token/ToolCall中的跨owner拒绝依据。
    let mut keys = Vec::new();
    if let Some(key) = authority.publication_fact_key(event)? {
        keys.push(key);
    }
    if let Some(key) = native_execution_scope_key(event)? {
        keys.push(key);
    }
    for key in keys {
        preserve_native_publication_key(authority, event, &key, confirmed_through)?;
    }
    Ok(())
}

fn preserve_native_publication_key(
    authority: &dyn NativeProjectionAuthority,
    event: &ChatEventEnvelope,
    key: &str,
    confirmed_through: u64,
) -> Result<(), ChatEventLogError> {
    authority.preserve_anchor(event, key, confirmed_through)
}

// 同一 mutex/head 下复用刚校验并确认 barrier 的 coverage，不再次加载派生文件。
fn advance_native_publication_projection_with_coverage(
    authority: &dyn NativeProjectionAuthority,
    frozen_head: u64,
) -> Result<(u64, u64, NativePublicationCoverage), ChatEventLogError> {
    let head = authority.journal().last_sequence();
    if frozen_head != head {
        return Err(ChatEventLogError::NativeHistorySnapshotAdvanced {
            frozen_head,
            latest_sequence: head,
        });
    }
    #[cfg(feature = "test-utils")]
    native_history_perf_io_event(authority, "coverage_load", "attempt");
    let loaded =
        native_history_checkpoint::<NativePublicationCoverage>(authority, "coverage").load();
    #[cfg(feature = "test-utils")]
    native_history_perf_io_event(
        authority,
        "coverage_load",
        if loaded.is_ok() { "success" } else { "failure" },
    );
    let Some(frame) = loaded? else {
        if head == 0 {
            return Ok((0, 0, empty_native_coverage()));
        }
        return Err(corrupt(
            authority.journal().directory(),
            "native current coverage is missing; change history is not a recovery authority",
        ));
    };
    if &frame.journal_identity == authority.journal().journal_identity() && frame.sequence > head {
        return Err(ChatEventLogError::NativeHistorySnapshotAdvanced {
            frozen_head,
            latest_sequence: frame.sequence,
        });
    }
    if &frame.journal_identity != authority.journal().journal_identity()
        || frame.sequence != head
        || frame.state.first_observed_sequence != 1
    {
        return Err(corrupt(
            authority.journal().directory(),
            "native current coverage identity or position is invalid",
        ));
    }
    // Publication, presentation and billing have separate consumers. Missing
    // presentation coverage must not erase a valid original publication witness;
    // its own reader reports that precise gap instead of replaying history.
    Ok((head, head, frame.state))
}

fn empty_native_coverage() -> NativePublicationCoverage {
    NativePublicationCoverage {
        first_observed_sequence: 1,
        usage: Some(ConversationUsageProjection {
            first_observed_sequence: 1,
            turns_known: true,
            ..ConversationUsageProjection::default()
        }),
        presentation: Some(NativePresentationCoverage {
            projection_version: NATIVE_PRESENTATION_VERSION,
            first_observed_sequence: 1,
            through_sequence: 0,
        }),
        tool_requests: Some(NativeToolRequestCoverage {
            projection_version: NATIVE_TOOL_REQUEST_VERSION,
            first_observed_sequence: 1,
            through_sequence: 0,
        }),
    }
}

fn commit_native_current_state(
    store: &ChatEventStore,
    connection: &echo_agent::sqlite::rusqlite::Connection,
    scope: &ChatEventScope,
    event: &ChatEventEnvelope,
    prepared: Option<&native_anchor_refs::PreparedNativeEventDigests<'_>>,
) -> Result<(), ChatEventLogError> {
    let identity = ensure_chat_generation(connection, scope)?;
    let context = NativeAppendTransaction {
        connection,
        prepared,
        stream: event.stream_id.clone(),
        journal: ChatChangeAuthority {
            store: store.clone(),
            workspace_id: scope.workspace_id().into(),
            conversation_id: scope.conversation_id().into(),
            identity,
            head: event.sequence,
            retained_floor: 1,
            label: conversation_label(scope.workspace_id(), scope.conversation_id()),
        },
    };
    let checkpoint = native_history_checkpoint::<NativePublicationCoverage>(&context, "coverage");
    let mut coverage = match checkpoint.load()? {
        Some(frame) => {
            if &frame.journal_identity != context.journal().journal_identity()
                || frame.sequence != event.sequence.saturating_sub(1)
            {
                return Err(corrupt(
                    context.journal().directory(),
                    "native current coverage does not precede the next change",
                ));
            }
            frame.state
        }
        None if event.sequence == 1 => empty_native_coverage(),
        None => {
            return Err(corrupt(
                context.journal().directory(),
                "native current coverage is missing before append",
            ));
        }
    };
    fold_native_current_state(&context, &mut coverage, event)?;
    checkpoint.save(
        context.journal().journal_identity(),
        &coverage,
        event.sequence,
    )
}

/// The per-event reducer is shared by single and batched commits. Its original
/// source/anchor/usage ordering stays unchanged; only checkpoint I/O is deferred.
fn fold_native_current_state(
    context: &NativeAppendTransaction<'_>,
    coverage: &mut NativePublicationCoverage,
    event: &ChatEventEnvelope,
) -> Result<(), ChatEventLogError> {
    let previous = event.sequence.saturating_sub(1);
    preserve_native_publication(context, event, previous)?;
    let usage = coverage.usage.as_mut().ok_or_else(|| {
        corrupt(
            context.journal().directory(),
            "native current usage is missing",
        )
    })?;
    fold_usage_event(context, usage, event)?;
    let presentation = coverage.presentation.as_mut().ok_or_else(|| {
        corrupt(
            context.journal().directory(),
            "native current presentation is missing",
        )
    })?;
    presentation.through_sequence = event.sequence;
    let tool_requests = coverage.tool_requests.as_mut().ok_or_else(|| {
        corrupt(
            context.journal().directory(),
            "native current tool coverage is missing",
        )
    })?;
    if let Some(key) = native_tool_request_key(event)? {
        preserve_native_publication_key(context, event, &key, previous)?;
    }
    tool_requests.through_sequence = event.sequence;
    Ok(())
}

/// Function-local state for one already-open SQL transaction. It is discarded
/// on rollback and never escapes to a process cache or changes authority.
struct NativeStreamBatch {
    generation: JournalIdentity,
    initial_head: u64,
    through: u64,
    observed_revision: Option<u64>,
    observed_source: Option<String>,
    final_revision: u64,
    count: u64,
    coverage: NativePublicationCoverage,
}

impl NativeStreamBatch {
    fn load(
        connection: &echo_agent::sqlite::rusqlite::Connection,
        scope: &ChatEventScope,
        generation: &JournalIdentity,
        expected_head: u64,
        count: usize,
    ) -> Result<Self, ChatEventLogError> {
        generation
            .require_current(read_chat_generation(connection, scope)?.as_ref())
            .map_err(|_| ChatEventLogError::NativeHistoryReadChanged)?;
        let label = conversation_label(scope.workspace_id(), scope.conversation_id());
        let current = read_publication(connection, scope, "coverage")?;
        let (coverage, observed_revision, observed_source) = if let Some(current) = current {
            let frame: PersistedCheckpoint<NativePublicationCoverage> =
                serde_json::from_value(current.source).map_err(|error| {
                    corrupt(&label, format!("native current row is invalid: {error}"))
                })?;
            if frame.sequence != expected_head {
                return Err(ChatEventLogError::StaleRevision {
                    identity: stream_id(
                        scope.workspace_id(),
                        Some(scope.conversation_id()),
                        scope.conversation_id(),
                    )?,
                    expected: expected_head,
                    actual: frame.sequence,
                });
            }
            if frame.journal_identity != generation.as_str()
                || current.revision == 0
                || current.turn_id.is_some()
                || current.selection != ChatPublicationSelection::Absent
            {
                return Err(corrupt(
                    &label,
                    "native stream batch current identity/revision is invalid",
                ));
            }
            (
                frame.state,
                Some(current.revision),
                Some(current.source_content_id),
            )
        } else {
            let history_exists = read_position(connection,
                "SELECT position FROM echo_product_chat_change WHERE workspace_id=?1 AND conversation_id=?2 ORDER BY position DESC LIMIT 1",
                scope.workspace_id(), scope.conversation_id())?.is_some();
            if history_exists || expected_head != 0 {
                return Err(corrupt(
                    &label,
                    "native current coverage is missing before batch append",
                ));
            }
            (empty_native_coverage(), None, None)
        };
        if coverage
            .usage
            .as_ref()
            .is_none_or(|usage| usage.through_sequence != expected_head)
            || coverage
                .presentation
                .as_ref()
                .is_none_or(|presentation| presentation.through_sequence != expected_head)
            || coverage
                .tool_requests
                .as_ref()
                .is_none_or(|tools| tools.through_sequence != expected_head)
        {
            return Err(corrupt(
                &label,
                "native stream batch current coverage has a gap",
            ));
        }
        let count = u64::try_from(count)
            .map_err(|error| storage_error("stream batch event count", error))?;
        replay_kernel::advance(expected_head, count).map_err(stream_position_error)?;
        let final_revision = observed_revision
            .unwrap_or(0)
            .checked_add(count)
            .filter(|revision| *revision > 0)
            .ok_or_else(|| {
                ChatEventLogError::Storage("chat publication revision overflowed u64".into())
            })?;
        Ok(Self {
            generation: generation.clone(),
            initial_head: expected_head,
            through: expected_head,
            observed_revision,
            observed_source,
            final_revision,
            count,
            coverage,
        })
    }

    fn next_position(&self) -> Result<u64, ChatEventLogError> {
        replay_kernel::advance(self.through, 1).map_err(stream_position_error)
    }

    fn fold(
        &mut self,
        store: &ChatEventStore,
        connection: &echo_agent::sqlite::rusqlite::Connection,
        scope: &ChatEventScope,
        event: &ChatEventEnvelope,
        prepared: Option<&native_anchor_refs::PreparedNativeEventDigests<'_>>,
    ) -> Result<(), ChatEventLogError> {
        if event.sequence != self.next_position()? {
            return Err(ChatEventLogError::Storage(
                "native stream batch event is not contiguous".into(),
            ));
        }
        let context = NativeAppendTransaction {
            connection,
            prepared,
            stream: event.stream_id.clone(),
            journal: ChatChangeAuthority {
                store: store.clone(),
                workspace_id: scope.workspace_id().into(),
                conversation_id: scope.conversation_id().into(),
                identity: self.generation.clone(),
                head: event.sequence,
                retained_floor: 1,
                label: conversation_label(scope.workspace_id(), scope.conversation_id()),
            },
        };
        fold_native_current_state(&context, &mut self.coverage, event)?;
        self.through = event.sequence;
        Ok(())
    }

    fn save(
        self,
        connection: &echo_agent::sqlite::rusqlite::Connection,
        scope: &ChatEventScope,
    ) -> Result<(), ChatEventLogError> {
        if replay_kernel::advance(self.initial_head, self.count).map_err(stream_position_error)?
            != self.through
            || self
                .generation
                .require_current(read_chat_generation(connection, scope)?.as_ref())
                .is_err()
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let payload = PersistedCheckpoint {
            journal_identity: self.generation.as_str().to_string(),
            sequence: self.through,
            state: self.coverage,
        };
        let content =
            echo_agent::sqlite::put_json(connection, echo_agent::sqlite::CODEC_JSON, &payload)?;
        if let Some(observed) = self.observed_revision {
            let affected = connection.execute("UPDATE echo_product_chat_projection SET turn_id=NULL,source_content_id=?3,
                selection_present=0,selection_content_id=NULL,revision=?4
                WHERE workspace_id=?1 AND conversation_id=?2 AND publication_key='coverage' AND revision=?5 AND source_content_id=?6",
                echo_agent::sqlite::rusqlite::params![scope.workspace_id(),scope.conversation_id(),content,
                    echo_agent::sqlite::encode_sequence(self.final_revision).to_vec(),echo_agent::sqlite::encode_sequence(observed).to_vec(),self.observed_source])
                .map_err(|error| storage_error("commit final stream coverage", error))?;
            if affected != 1 {
                let current = read_publication(connection, scope, "coverage")?;
                let actual = current.as_ref().map_or(0, |row| row.revision);
                if actual != observed {
                    return Err(ChatEventLogError::StaleRevision {
                        identity: "coverage".into(),
                        expected: observed,
                        actual,
                    });
                }
                let actual_head = current
                    .as_ref()
                    .and_then(|row| row.source.get("sequence"))
                    .and_then(serde_json::Value::as_u64);
                if let Some(actual) = actual_head
                    && actual != self.initial_head
                {
                    return Err(ChatEventLogError::StaleRevision {
                        identity: "coverage head".into(),
                        expected: self.initial_head,
                        actual,
                    });
                }
                return Err(ChatEventLogError::Storage(
                    "original coverage source changed within the stream transaction".into(),
                ));
            }
        } else {
            connection.execute("INSERT INTO echo_product_chat_projection(workspace_id,conversation_id,publication_key,
                turn_id,source_content_id,selection_present,selection_content_id,revision)
                VALUES(?1,?2,'coverage',NULL,?3,0,NULL,?4)",
                echo_agent::sqlite::rusqlite::params![scope.workspace_id(),scope.conversation_id(),content,
                    echo_agent::sqlite::encode_sequence(self.final_revision).to_vec()])
                .map_err(|error| storage_error("commit first stream coverage", error))?;
        }
        Ok(())
    }
}

fn read_native_publication_anchor(
    authority: &dyn NativeProjectionAuthority,
    key: &str,
    frozen_head: Option<u64>,
) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
    #[cfg(feature = "test-utils")]
    native_history_perf_io_event(authority, "anchor_load", "attempt");
    let loaded = authority.load_anchor(key);
    #[cfg(feature = "test-utils")]
    native_history_perf_io_event(
        authority,
        "anchor_load",
        if loaded.is_ok() { "success" } else { "failure" },
    );
    let loaded = loaded?;
    let Some(frame) = loaded else {
        // 完整coverage下未出现的事实是权威缺席；例如Candidate不保证真的发过Settled。
        // 原前缀缺coverage已由advance明确Gap，不能按当前floor误判为事实丢失。
        return Ok(Vec::new());
    };
    validate_native_anchor(authority, key, &frame)?;
    if let Some(head) = frozen_head
        && (frame
            .state
            .records
            .iter()
            .any(|event| event.sequence > head)
            || (frame.state.ambiguous && frame.sequence > head))
    {
        // product最后状态等投影已越过冻结读点，不能拼接不同head的事实。
        return Err(ChatEventLogError::NativeHistorySnapshotAdvanced {
            frozen_head: head,
            latest_sequence: authority.journal().last_sequence(),
        });
    }
    if frame.state.ambiguous {
        return Err(corrupt(
            authority.journal().directory(),
            "native publication has more than one original source",
        ));
    }
    Ok(frame.state.records)
}

fn native_publications_for_message(
    authority: &dyn NativeProjectionAuthority,
    message: &echo_agent::llm::types::Message,
    frozen_head: Option<u64>,
    tool_request_prefix_complete: bool,
) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
    if !tool_request_prefix_complete
        && crate::conversation_projection::tool_only_request_id(message).is_some()
    {
        return Err(ChatEventLogError::NativeHistoryGap {
            retained_floor: authority.journal().retained_floor(),
            key: "tool-request-current-coverage".into(),
        });
    }
    let mut keys = Vec::new();
    if tool_request_prefix_complete
        && let Some(request) = crate::conversation_projection::tool_only_request_id(message)
    {
        keys.push(native_publication_key("tool-request-v1", &request)?);
    }
    for block in message
        .approved_assistant_blocks
        .as_deref()
        .unwrap_or_default()
    {
        keys.push(native_publication_key("block", block)?);
    }
    if let Some(status) = message.execution_status.as_ref() {
        keys.push(native_publication_key("final", &status.execution_id)?);
        keys.push(native_publication_key("terminal", &status.execution_id)?);
        keys.push(native_publication_key("scope", &status.execution_id)?);
    }
    keys.sort();
    keys.dedup();
    let mut events = Vec::new();
    let mut scope_missing = false;
    for key in keys {
        let records = read_native_publication_anchor(authority, &key, frozen_head)?;
        if key.starts_with("scope-") && records.is_empty() {
            scope_missing = true;
        }
        events.extend(records);
    }
    if let Some(status) = message.execution_status.as_ref()
        && scope_missing
        && events.iter().any(|event| {
            matches!(&event.payload, ChatDriverEvent::Agent(agent)
            if agent.execution_id.as_ref().is_some_and(|id| id.as_str() == status.execution_id))
        })
    {
        // 已有同exec原事实却没scope见证，不能过滤掉跨消息拒绝依据后授权成功。
        return Err(ChatEventLogError::NativeHistoryGap {
            retained_floor: authority.journal().retention_metadata().retained_floor,
            key: "required-execution-scope".into(),
        });
    }
    // product terminal按原outer scope读，绝不用Message/Candidate推断它是否存在。
    if message.execution_status.is_some() {
        let products = events
            .iter()
            .filter(|event| {
                matches!(&event.payload, ChatDriverEvent::Agent(agent)
                if matches!(&agent.payload, echo_agent::agent::AgentEvent::FinalAnswer(_)
                    | echo_agent::agent::AgentEvent::ExecutionStatus(_)))
            })
            .map(native_product_key)
            .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
        for key in products {
            events.extend(read_native_publication_anchor(
                authority,
                &key,
                frozen_head,
            )?);
        }
    }
    events.sort_by_key(|event| event.sequence);
    let mut seen = HashSet::new();
    let mut original = Vec::new();
    for event in events {
        let encoded = echo_agent::utils::canonical_json::canonical_json_bytes(&event)
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
        if seen.insert(encoded) {
            original.push(event);
        }
    }
    Ok(original)
}

struct EnumeratedStream {
    stream_id: String,
    workspace_id: String,
    conversation_id: String,
}

#[cfg(any(feature = "channels", test))]
use echo_agent::state::journal::JournalRecord;
use std::path::Path;

/// Local view of the retained floor of one conversation's change log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChatRetentionMetadata {
    retained_floor: u64,
}

/// Bounded, table-backed view of one conversation's `chat_change` rows.
///
/// This replaces the segmented file journal. The only durable facts are the
/// business rows, so a read is a bounded position query and the generation token
/// is derived from the database/conversation identity instead of a file header.
/// The method names intentionally mirror the former journal so the bounded
/// derived projections (native publication history, usage, presentations) keep
/// operating on ordered records instead of raw rows.
struct ChatChangeAuthority {
    store: ChatEventStore,
    workspace_id: String,
    conversation_id: String,
    identity: JournalIdentity,
    head: u64,
    retained_floor: u64,
    label: PathBuf,
}

impl ChatChangeAuthority {
    fn open(
        store: ChatEventStore,
        workspace_id: &str,
        conversation_id: &str,
        may_create_generation: bool,
    ) -> Result<Self, ChatEventLogError> {
        // One read snapshot for head/floor/generation. A read-only caller
        // (`may_create_generation == false`) must not repair a missing scope
        // generation by writing a fresh identity row: that would turn
        // corruption into a silent re-generation.
        let snapshot = match store.change_snapshot(workspace_id, conversation_id) {
            Err(ChatEventLogError::NativeHistoryReadChanged) if may_create_generation => {
                // 仅无旧代次约束的原写入口能建控制行。已有覆盖仍须核原代次，不能重标旧事件。
                store.ensure_generation(workspace_id, conversation_id)?;
                store.change_snapshot(workspace_id, conversation_id)?
            }
            result => result?,
        };
        let head = snapshot.head;
        let retained_floor = snapshot
            .retained_floor
            .unwrap_or_else(|| head.saturating_add(1));
        let identity = match snapshot.identity {
            Some(identity) => identity,
            None if may_create_generation => {
                store.ensure_generation(workspace_id, conversation_id)?
            }
            None => return Err(ChatEventLogError::NativeHistoryReadChanged),
        };
        Ok(Self {
            store,
            workspace_id: workspace_id.to_string(),
            conversation_id: conversation_id.to_string(),
            identity,
            head,
            retained_floor,
            label: conversation_label(workspace_id, conversation_id),
        })
    }

    fn journal_identity(&self) -> &JournalIdentity {
        &self.identity
    }

    fn last_sequence(&self) -> u64 {
        self.head
    }

    fn retained_floor(&self) -> u64 {
        self.retained_floor
    }

    fn retention_metadata(&self) -> ChatRetentionMetadata {
        ChatRetentionMetadata {
            retained_floor: self.retained_floor,
        }
    }

    fn directory(&self) -> &Path {
        &self.label
    }

    #[cfg(any(feature = "channels", test))]
    fn sync_data(&self) -> Result<(), ChatEventLogError> {
        // A committed SQLite transaction is already the durability barrier for
        // every fact this authority serves; there is no file tail to flush.
        Ok(())
    }

    /// Re-read the head/floor after a write outside this cached authority.
    fn refresh(&mut self) -> Result<(), ChatEventLogError> {
        let snapshot = self
            .store
            .change_snapshot(&self.workspace_id, &self.conversation_id)?;
        self.identity
            .require_current(snapshot.identity.as_ref())
            .map_err(|_| ChatEventLogError::NativeHistoryReadChanged)?;
        self.head = snapshot.head;
        self.retained_floor = snapshot
            .retained_floor
            .unwrap_or_else(|| self.head.saturating_add(1));
        Ok(())
    }

    fn set_head(&mut self, head: u64) {
        self.head = self.head.max(head);
    }

    fn set_retained_floor(&mut self, floor: u64) {
        self.retained_floor = floor;
    }

    /// Bounded read of the changes strictly after `after`, in position order.
    #[cfg(any(feature = "channels", test))]
    fn replay_after(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<echo_agent::state::journal::JournalRecord<PersistedChatEvent>>, ChatEventLogError>
    {
        let events =
            self.store
                .changes_for_generation(
                    &self.workspace_id,
                    &self.conversation_id,
                    after,
                    limit,
                    &self.identity,
                )?;
        Ok(events
            .into_iter()
            .map(|envelope| {
                echo_agent::state::journal::JournalRecord::from_parts(
                    envelope.event_id.clone(),
                    envelope.sequence,
                    persisted_event_from_envelope(&envelope),
                )
            })
            .collect())
    }
}

/// Conversation epoch used for the chat change/control scope.
///
/// `chat_change` has no epoch column: the change log of a conversation is
/// addressed by `(workspace_id, conversation_id)` and its retention floor, while
/// per-turn epochs are stored on `chat_turn`. The chat lane therefore writes the
/// first generation (1) and never re-encodes a retired epoch.
const CHAT_CONVERSATION_EPOCH: u64 = 1;

fn chat_event_scope(workspace_id: &str, conversation_id: &str) -> ChatEventScope {
    ChatEventScope::new(workspace_id, conversation_id, CHAT_CONVERSATION_EPOCH)
}

/// Stable error label for one conversation (the file path is gone).
fn conversation_label(workspace_id: &str, conversation_id: &str) -> PathBuf {
    PathBuf::from(format!("chat://{workspace_id}/{conversation_id}"))
}

fn persisted_event_from_envelope(envelope: &ChatEventEnvelope) -> PersistedChatEvent {
    PersistedChatEvent {
        schema_version: envelope.schema_version,
        stream_id: envelope.stream_id.clone(),
        workspace_id: envelope.workspace_id.clone(),
        conversation_id: envelope.conversation_id.clone(),
        root_turn_id: envelope.root_turn_id.clone(),
        turn_id: envelope.turn_id.clone(),
        message_id: envelope.message_id.clone(),
        timestamp: envelope.timestamp,
        payload: envelope.payload.clone(),
    }
}

/// One current control row derived from a persisted chat event.
#[derive(Debug, Clone)]
struct OwnedControlWrite {
    control_id: String,
    control_kind: &'static str,
    status: String,
    turn_id: Option<String>,
    position: Option<u64>,
    payload: serde_json::Value,
}

impl OwnedControlWrite {
    fn as_write(&self) -> ChatControlWrite<'_> {
        ChatControlWrite {
            control_id: &self.control_id,
            turn_id: self.turn_id.as_deref(),
            control_kind: self.control_kind,
            status: &self.status,
            payload: self.payload.clone(),
            position: self.position,
            expected_revision: None,
        }
    }
}

const INPUT_QUEUE_CONTROL_ID: &str = "input-queue";

/// Stored form of one folded conversation input (`chat_control` row payload).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedInputPin {
    projection: ConversationInputProjection,
    first_sequence: u64,
    last_sequence: u64,
    terminal_fact_self_contained: bool,
    ever_claimed: bool,
}

impl PersistedInputPin {
    fn into_entry(self) -> FoldedConversationInput {
        FoldedConversationInput {
            projection: self.projection,
            first_sequence: self.first_sequence,
            last_sequence: self.last_sequence,
            terminal_fact_self_contained: self.terminal_fact_self_contained,
            ever_claimed: self.ever_claimed,
        }
    }
}

impl From<&FoldedConversationInput> for PersistedInputPin {
    fn from(entry: &FoldedConversationInput) -> Self {
        Self {
            projection: entry.projection.clone(),
            first_sequence: entry.first_sequence,
            last_sequence: entry.last_sequence,
            terminal_fact_self_contained: entry.terminal_fact_self_contained,
            ever_claimed: entry.ever_claimed,
        }
    }
}

/// Stored queue order/revision of one conversation's chat input queue.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedInputQueue {
    order: Vec<String>,
    revision: u64,
}

/// Stored form of one command-cell watch fact (`chat_control` row payload).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum PersistedCommandWatch {
    Ready {
        result: Box<crate::tasks::task_runtime::command_cells::CommandCellWatchResult>,
    },
    Started {
        acknowledgement: crate::tasks::task_runtime::command_cells::CommandCellWatchAcknowledgement,
    },
    Acknowledged {
        acknowledgement: crate::tasks::task_runtime::command_cells::CommandCellWatchAcknowledgement,
    },
}

/// Stored original command-cell fact of one `chat_control` row.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedCommandCell {
    root_turn_id: String,
    cell: crate::tasks::task_runtime::types::BackgroundCellState,
}

/// Stored original channel-delivery fact of one `chat_control` row.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedChannelDelivery {
    root_turn_id: String,
    fact: crate::channel_delivery::ChannelDeliveryFact,
    /// Immutable admitted request, retained after phase transitions and history pruning.
    original_fact: crate::channel_delivery::ChannelDeliveryFact,
    /// Stable FIFO position of the first admitted request, not its later phase fact.
    original_position: u64,
    /// Namespace the projection started in. Persisted on every transition so a
    /// recovered settled row still fences its scope (the originating
    /// `ProjectionStarted` fact was replaced by the newer current row).
    #[cfg(any(feature = "channels", test))]
    #[serde(default)]
    namespace: Option<crate::channel_delivery::ChannelDeliveryNamespace>,
}

fn conversation_input_fact_input_id(fact: &ConversationInputFact) -> String {
    match fact {
        ConversationInputFact::Persisted { identity, .. }
        | ConversationInputFact::RecoveryUncertain { identity, .. }
        | ConversationInputFact::Cancelled { identity, .. } => identity.input_id.clone(),
        ConversationInputFact::AttemptStarted { attempt, .. }
        | ConversationInputFact::TaskRunTargetBound { attempt, .. }
        | ConversationInputFact::MailboxAccepted { attempt, .. }
        | ConversationInputFact::Drained { attempt, .. }
        | ConversationInputFact::DriverAccepted { attempt, .. }
        | ConversationInputFact::TurnSettled { attempt, .. }
        | ConversationInputFact::Deferred { attempt, .. }
        | ConversationInputFact::RecoveryRequired { attempt, .. } => {
            attempt.identity.input_id.clone()
        }
        ConversationInputFact::Reordered { .. } => INPUT_QUEUE_CONTROL_ID.to_string(),
    }
}

fn conversation_input_phase_name(phase: ConversationInputPhase) -> String {
    serde_json::to_value(phase)
        .ok()
        .and_then(|value| value.as_str().map(ToString::to_string))
        .unwrap_or_else(|| format!("{phase:?}").to_lowercase())
}

fn channel_delivery_phase_name(
    phase: crate::channel_delivery::ChannelDeliveryPhase,
) -> &'static str {
    use crate::channel_delivery::ChannelDeliveryPhase as Phase;
    match phase {
        Phase::Projecting => "projecting",
        Phase::Projected => "projected",
        Phase::Prepared => "prepared",
        Phase::Started => "started",
        Phase::Accepted => "accepted",
        Phase::Rejected => "rejected",
        Phase::Unknown => "unknown",
        Phase::Suppressed => "suppressed",
    }
}

/// Fold one stored channel-delivery fact into its current state.
fn folded_channel_delivery_state(
    pins: &RetentionPins,
    sequence: u64,
    root: &str,
    fact: &crate::channel_delivery::ChannelDeliveryFact,
) -> crate::channel_delivery::ChannelDeliveryState {
    use crate::channel_delivery::ChannelDeliveryPhase as Phase;
    let phase = match fact {
        crate::channel_delivery::ChannelDeliveryFact::ProjectionStarted { .. } => Phase::Projecting,
        crate::channel_delivery::ChannelDeliveryFact::ProjectionSettled { .. } => Phase::Projected,
        crate::channel_delivery::ChannelDeliveryFact::Prepared { .. }
        | crate::channel_delivery::ChannelDeliveryFact::DeferredBeforeSend { .. } => {
            Phase::Prepared
        }
        crate::channel_delivery::ChannelDeliveryFact::Started { .. } => Phase::Started,
        crate::channel_delivery::ChannelDeliveryFact::Accepted { .. } => Phase::Accepted,
        crate::channel_delivery::ChannelDeliveryFact::Rejected { .. } => Phase::Rejected,
        crate::channel_delivery::ChannelDeliveryFact::Unknown { .. } => Phase::Unknown,
        crate::channel_delivery::ChannelDeliveryFact::Suppressed { .. }
        | crate::channel_delivery::ChannelDeliveryFact::SuppressedBeforeSend { .. } => {
            Phase::Suppressed
        }
    };
    #[cfg(not(any(feature = "channels", test)))]
    let _ = (pins, root);
    #[cfg(any(feature = "channels", test))]
    let namespace = match fact {
        crate::channel_delivery::ChannelDeliveryFact::ProjectionStarted {
            input_identity,
            source_epoch,
            ..
        } => input_identity
            .as_ref()
            .and_then(|owner| {
                pins.conversation_inputs
                    .get(&owner.input_id)
                    .filter(|input| input.projection.receipt.identity == *owner)
            })
            .and_then(|input| input.projection.payload.channel_binding.as_ref())
            .map(crate::channel_delivery::ChannelDeliveryNamespace::binding)
            .or_else(|| {
                source_epoch.as_ref().map(|epoch| {
                    crate::channel_delivery::ChannelDeliveryNamespace::Session(epoch.clone())
                })
            }),
        #[cfg(any(feature = "channels", test))]
        _ => {
            // A later fact of the same delivery keeps the namespace its
            // projection started in; otherwise a settled projection would lose
            // the scope that fences it.
            pins.channel_deliveries
                .get(fact.id())
                .and_then(|state| state.namespace.clone())
        }
        #[cfg(not(any(feature = "channels", test)))]
        _ => None,
    };
    crate::channel_delivery::ChannelDeliveryState {
        sequence: pins
            .channel_deliveries
            .get(fact.id())
            .map_or(sequence, |state| state.sequence),
        #[cfg(any(feature = "channels", test))]
        root: root.to_string(),
        phase,
        #[cfg(any(feature = "channels", test))]
        is_hitl: matches!(
            fact,
            crate::channel_delivery::ChannelDeliveryFact::Prepared { is_hitl: true, .. }
        ) || pins
            .channel_deliveries
            .get(fact.id())
            .is_some_and(|state| state.is_hitl),
        #[cfg(any(feature = "channels", test))]
        namespace,
    }
}

impl RetentionPins {
    /// Rebuild the live fold from the current `chat_control` rows.
    ///
    /// Recovery reads only indexed active current rows. Settled receipts remain
    /// durable for exact-identity lookup; their bodies are never parsed merely
    /// because another handle advanced the conversation head.
    fn recover(journal: &ChatChangeAuthority) -> Result<Self, ChatEventLogError> {
        let mut pins = Self::default();
        let controls = journal
            .store
            .recovery_controls(&journal.workspace_id, &journal.conversation_id)?;
        #[cfg(test)]
        let recovered = controls.len();
        let floor = journal.retained_floor();
        let mut queue_order: Option<Vec<String>> = None;
        let mut queue_revision = 0_u64;
        for control in controls {
            pins.control_revisions
                .insert(control.control_id.clone(), control.revision);
            let position = control.position.unwrap_or(0);
            // A control row still carries the identity of the original fact that
            // established it. Restoration therefore re-derives the same fact key a
            // live append would record, so replaying that fact through another
            // handle returns the committed receipt instead of writing a second
            // change row. A pruned position cannot be verified against
            // `chat_change`, so it is not claimed.
            let verifiable = position >= floor && position <= journal.last_sequence();
            match control.control_kind.as_str() {
                CHAT_CONTROL_QUEUED_INPUT => {
                    let entry: PersistedInputPin = serde_json::from_value(control.payload)
                        .map_err(|error| {
                            ChatEventLogError::Storage(format!(
                                "chat input control {} is not a stored input: {error}",
                                control.control_id
                            ))
                        })?;
                    validate_input_pin_scope(
                        &journal.workspace_id,
                        &journal.conversation_id,
                        &control.control_id,
                        &entry,
                    )?;
                    if input_current_status(&entry.projection.receipt) != control.status {
                        return Err(ChatEventLogError::Storage(
                            "active input status differs from its current typed receipt".into(),
                        ));
                    }
                    pins.conversation_inputs
                        .insert(control.control_id.clone(), entry.into_entry());
                }
                CHAT_CONTROL_INPUT_QUEUE => {
                    let stored: PersistedInputQueue = serde_json::from_value(control.payload)
                        .map_err(|error| {
                            ChatEventLogError::Storage(format!(
                                "chat input queue row is not a stored queue: {error}"
                            ))
                        })?;
                    queue_revision = stored.revision;
                    queue_order = Some(stored.order);
                }
                CHAT_CONTROL_COMMAND_WATCH => {
                    let stored: PersistedCommandWatch = serde_json::from_value(control.payload)
                        .map_err(|error| {
                            ChatEventLogError::Storage(format!(
                                "chat command watch {} is not a stored fact: {error}",
                                control.control_id
                            ))
                        })?;
                    let fact_key = match &stored {
                        PersistedCommandWatch::Ready { .. } => {
                            format!("ready:{}", control.control_id)
                        }
                        PersistedCommandWatch::Started { .. } => {
                            format!("started:{}", control.control_id)
                        }
                        PersistedCommandWatch::Acknowledged { .. } => {
                            format!("acknowledged:{}", control.control_id)
                        }
                    };
                    if verifiable {
                        pins.command_cell_watch_facts.insert(fact_key, position);
                    }
                    match stored {
                        PersistedCommandWatch::Ready { .. } => {
                            pins.pending_command_cell_watches
                                .insert(control.control_id.clone(), position);
                        }
                        PersistedCommandWatch::Started { acknowledgement } => {
                            pins.started_command_cell_watches
                                .insert(control.control_id.clone(), (position, acknowledgement));
                        }
                        PersistedCommandWatch::Acknowledged { .. } => {}
                    }
                }
                CHAT_CONTROL_COMMAND_CELL => {
                    if control.status == "active" {
                        pins.active_cells
                            .insert(control.control_id.clone(), position);
                    }
                    if verifiable {
                        let fact_key = if control.status == "active" {
                            format!("cell_started:{}", control.control_id)
                        } else {
                            format!("cell_settled:{}", control.control_id)
                        };
                        pins.command_cell_watch_facts.insert(fact_key, position);
                    }
                }
                CHAT_CONTROL_CHANNEL_DELIVERY => {
                    let stored: PersistedChannelDelivery = serde_json::from_value(control.payload)
                        .map_err(|error| {
                            ChatEventLogError::Storage(format!(
                                "chat channel delivery {} is not a stored state: {error}",
                                control.control_id
                            ))
                        })?;
                    if stored.fact.id() != control.control_id
                        || stored.original_fact.id() != control.control_id
                        || stored.root_turn_id.is_empty()
                        || stored.original_position == 0
                    {
                        return Err(ChatEventLogError::InvalidIdentity(
                            "active delivery payload differs from its original indexed identity"
                                .into(),
                        ));
                    }
                    let mut state = folded_channel_delivery_state(
                        &pins,
                        stored.original_position,
                        &stored.root_turn_id,
                        &stored.fact,
                    );
                    state.sequence = stored.original_position;
                    #[cfg(any(feature = "channels", test))]
                    {
                        state.is_hitl = matches!(
                            &stored.original_fact,
                            crate::channel_delivery::ChannelDeliveryFact::Prepared {
                                is_hitl: true,
                                ..
                            }
                        );
                        if stored.namespace.is_some() {
                            state.namespace = stored.namespace;
                        }
                    }
                    pins.channel_deliveries
                        .insert(control.control_id.clone(), state);
                }
                _ => {}
            }
        }
        // A pending delivery still needs its original projection namespace,
        // even if that projection is already settled. Point-read only roots
        // referenced by these active rows, never the settled delivery history.
        #[cfg(any(feature = "channels", test))]
        {
            let roots = pins
                .channel_deliveries
                .values()
                .map(|state| state.root.clone())
                .collect::<HashSet<_>>();
            for root in roots {
                let id = format!("echo-projection:{root}");
                if !pins.channel_deliveries.contains_key(&id) {
                    pins.load_channel_current(journal, &id)?;
                }
            }
        }
        pins.queue_revision = queue_revision;
        if let Some(order) = queue_order {
            pins.queue_order = order
                .into_iter()
                .filter(|input_id| pins.conversation_inputs.contains_key(input_id))
                .collect();
        } else {
            pins.queue_order = pins.conversation_inputs.keys().cloned().collect();
        }
        pins.cursor = journal.last_sequence();
        pins.refresh_earliest();
        #[cfg(test)]
        {
            pins.recovered_records = recovered;
        }
        Ok(pins)
    }

    fn load_input_current(
        &mut self,
        journal: &ChatChangeAuthority,
        id: &str,
    ) -> Result<(), ChatEventLogError> {
        if self.conversation_inputs.contains_key(id) {
            return Ok(());
        }
        let Some(row) = journal.store.conversation_control(
            &journal.workspace_id,
            &journal.conversation_id,
            id,
        )?
        else {
            return Ok(());
        };
        if row.control_kind != CHAT_CONTROL_QUEUED_INPUT {
            return Err(ChatEventLogError::InvalidIdentity(
                "selected input is another control kind".into(),
            ));
        }
        let stored: PersistedInputPin = serde_json::from_value(row.payload).map_err(|error| {
            ChatEventLogError::Storage(format!("selected current input is invalid: {error}"))
        })?;
        validate_input_pin_scope(&journal.workspace_id, &journal.conversation_id, id, &stored)?;
        if input_current_status(&stored.projection.receipt) != row.status {
            return Err(ChatEventLogError::Storage(
                "selected input status differs from its current receipt".into(),
            ));
        }
        self.control_revisions.insert(id.into(), row.revision);
        self.conversation_inputs
            .insert(id.into(), stored.into_entry());
        Ok(())
    }
    #[cfg(any(feature = "channels", test))]
    fn load_channel_current(
        &mut self,
        journal: &ChatChangeAuthority,
        id: &str,
    ) -> Result<(), ChatEventLogError> {
        if self.channel_deliveries.contains_key(id) {
            return Ok(());
        }
        let Some(row) = journal.store.conversation_control(
            &journal.workspace_id,
            &journal.conversation_id,
            id,
        )?
        else {
            return Ok(());
        };
        if row.control_kind != CHAT_CONTROL_CHANNEL_DELIVERY {
            return Err(ChatEventLogError::InvalidIdentity(
                "selected delivery is another control kind".into(),
            ));
        }
        let stored: PersistedChannelDelivery =
            serde_json::from_value(row.payload).map_err(|error| {
                ChatEventLogError::Storage(format!("selected current delivery is invalid: {error}"))
            })?;
        if stored.fact.id() != id || stored.original_fact.id() != id {
            return Err(ChatEventLogError::InvalidIdentity(
                "selected delivery identity differs from its original request".into(),
            ));
        }
        let mut state = folded_channel_delivery_state(
            self,
            stored.original_position,
            &stored.root_turn_id,
            &stored.fact,
        );
        #[cfg(any(feature = "channels", test))]
        {
            state.sequence = stored.original_position;
            state.namespace = stored.namespace;
            state.is_hitl = matches!(
                stored.original_fact,
                crate::channel_delivery::ChannelDeliveryFact::Prepared { is_hitl: true, .. }
            );
        }
        self.control_revisions.insert(id.into(), row.revision);
        self.channel_deliveries.insert(id.into(), state);
        Ok(())
    }
    fn discard_terminal_inputs(&mut self) {
        self.conversation_inputs
            .retain(|_, entry| !input_is_terminal(&entry.projection.receipt));
        self.queue_order
            .retain(|id| self.conversation_inputs.contains_key(id));
        self.control_revisions.retain(|id, _| {
            self.conversation_inputs.contains_key(id)
                || id == INPUT_QUEUE_CONTROL_ID
                || self.active_cells.contains_key(id)
                || self.pending_command_cell_watches.contains_key(id)
                || self.started_command_cell_watches.contains_key(id)
                || self.channel_deliveries.contains_key(id)
        });
        self.refresh_earliest();
    }
    #[cfg(any(feature = "channels", test))]
    fn discard_terminal_channels(&mut self) {
        use crate::channel_delivery::ChannelDeliveryPhase as Phase;
        let active_roots = self
            .channel_deliveries
            .values()
            .filter(|state| {
                matches!(
                    state.phase,
                    Phase::Projecting | Phase::Prepared | Phase::Started | Phase::Unknown
                )
            })
            .map(|state| state.root.clone())
            .collect::<HashSet<_>>();
        self.channel_deliveries.retain(|_, state| {
            matches!(
                state.phase,
                Phase::Projecting | Phase::Prepared | Phase::Started | Phase::Unknown
            ) || (state.phase == Phase::Projected && active_roots.contains(&state.root))
        });
        self.control_revisions.retain(|id, _| {
            self.conversation_inputs.contains_key(id)
                || id == INPUT_QUEUE_CONTROL_ID
                || self.active_cells.contains_key(id)
                || self.pending_command_cell_watches.contains_key(id)
                || self.started_command_cell_watches.contains_key(id)
                || self.channel_deliveries.contains_key(id)
        });
    }

    /// Current control rows that make the fold recoverable without history.
    fn control_writes(
        &self,
        event: &ChatDriverEvent,
        root_turn_id: &str,
        position: u64,
    ) -> Vec<OwnedControlWrite> {
        let mut writes = Vec::new();
        match event {
            ChatDriverEvent::CommandCellStarted { cell } => {
                writes.push(OwnedControlWrite {
                    control_id: cell.cell_id.clone(),
                    control_kind: CHAT_CONTROL_COMMAND_CELL,
                    status: "active".to_string(),
                    turn_id: None,
                    position: Some(position),
                    payload: serde_json::json!({
                        "root_turn_id": root_turn_id,
                        "cell": cell,
                    }),
                });
            }
            ChatDriverEvent::CommandCellSettled { cell } => {
                writes.push(OwnedControlWrite {
                    control_id: cell.cell_id.clone(),
                    control_kind: CHAT_CONTROL_COMMAND_CELL,
                    status: "settled".to_string(),
                    turn_id: None,
                    position: Some(position),
                    payload: serde_json::json!({
                        "root_turn_id": root_turn_id,
                        "cell": cell,
                    }),
                });
            }
            ChatDriverEvent::CommandCellWatchReady { result } => {
                let key = command_cell_watch_receipt_key(&result.receipt);
                writes.push(OwnedControlWrite {
                    control_id: key,
                    control_kind: CHAT_CONTROL_COMMAND_WATCH,
                    status: "ready".to_string(),
                    turn_id: None,
                    position: Some(position),
                    payload: serde_json::to_value(PersistedCommandWatch::Ready {
                        result: result.clone(),
                    })
                    .unwrap_or(serde_json::Value::Null),
                });
            }
            ChatDriverEvent::CommandCellWatchDeliveryStarted { acknowledgement } => {
                let key = command_cell_watch_ack_key(acknowledgement);
                writes.push(OwnedControlWrite {
                    control_id: key,
                    control_kind: CHAT_CONTROL_COMMAND_WATCH,
                    status: "started".to_string(),
                    turn_id: None,
                    position: Some(position),
                    payload: serde_json::to_value(PersistedCommandWatch::Started {
                        acknowledgement: acknowledgement.clone(),
                    })
                    .unwrap_or(serde_json::Value::Null),
                });
            }
            ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement } => {
                let key = command_cell_watch_ack_key(acknowledgement);
                writes.push(OwnedControlWrite {
                    control_id: key,
                    control_kind: CHAT_CONTROL_COMMAND_WATCH,
                    status: "acknowledged".to_string(),
                    turn_id: None,
                    position: Some(position),
                    payload: serde_json::to_value(PersistedCommandWatch::Acknowledged {
                        acknowledgement: acknowledgement.clone(),
                    })
                    .unwrap_or(serde_json::Value::Null),
                });
            }
            ChatDriverEvent::ChannelDelivery(fact) => {
                let id = fact.id().to_string();
                writes.push(OwnedControlWrite {
                    control_id: id,
                    control_kind: CHAT_CONTROL_CHANNEL_DELIVERY,
                    status: channel_delivery_phase_name(
                        folded_channel_delivery_state(self, position, root_turn_id, fact).phase,
                    )
                    .into(),
                    turn_id: None,
                    position: Some(position),
                    payload: serde_json::to_value(PersistedChannelDelivery {
                        root_turn_id: root_turn_id.to_string(),
                        fact: fact.as_ref().clone(),
                        original_fact: fact.as_ref().clone(),
                        original_position: self
                            .channel_deliveries
                            .get(fact.id())
                            .map_or(position, |state| state.sequence),
                        #[cfg(any(feature = "channels", test))]
                        namespace: self
                            .channel_deliveries
                            .get(fact.id())
                            .and_then(|state| state.namespace.clone()),
                    })
                    .unwrap_or(serde_json::Value::Null),
                });
            }
            ChatDriverEvent::InputLifecycle(fact) => {
                let input_id = conversation_input_fact_input_id(fact);
                if let Some(entry) = self.conversation_inputs.get(&input_id) {
                    writes.push(OwnedControlWrite {
                        control_id: input_id.clone(),
                        control_kind: CHAT_CONTROL_QUEUED_INPUT,
                        status: input_current_status(&entry.projection.receipt),
                        turn_id: entry.projection.receipt.turn_id.clone(),
                        position: Some(position),
                        payload: serde_json::to_value(PersistedInputPin::from(entry))
                            .unwrap_or(serde_json::Value::Null),
                    });
                }
                writes.push(OwnedControlWrite {
                    control_id: INPUT_QUEUE_CONTROL_ID.to_string(),
                    control_kind: CHAT_CONTROL_INPUT_QUEUE,
                    status: "current".to_string(),
                    turn_id: None,
                    position: None,
                    payload: serde_json::to_value(PersistedInputQueue {
                        order: self.queue_order.clone(),
                        revision: self.queue_revision,
                    })
                    .unwrap_or(serde_json::Value::Null),
                });
            }
            _ => {}
        }
        writes
    }

    fn apply(&mut self, sequence: u64, event: &PersistedChatEvent) {
        self.cursor = sequence;
        if let Some(fact_key) = command_cell_watch_fact_key(&event.payload) {
            self.command_cell_watch_facts
                .entry(fact_key)
                .or_insert(sequence);
        }
        match &event.payload {
            ChatDriverEvent::CommandCellStarted { cell } => {
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    self.active_cells.entry(cell.cell_id.clone())
                {
                    entry.insert(sequence);
                    self.earliest = Some(self.earliest.map_or(sequence, |old| old.min(sequence)));
                }
            }
            ChatDriverEvent::CommandCellSettled { cell } => {
                let removed = self.active_cells.remove(&cell.cell_id);
                self.refresh_earliest_if_removed(removed);
            }
            ChatDriverEvent::CommandCellWatchReady { result } => {
                let key = command_cell_watch_receipt_key(&result.receipt);
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    self.pending_command_cell_watches.entry(key)
                {
                    entry.insert(sequence);
                    self.earliest = Some(self.earliest.map_or(sequence, |old| old.min(sequence)));
                }
            }
            ChatDriverEvent::CommandCellWatchDeliveryStarted { acknowledgement } => {
                let key = command_cell_watch_ack_key(acknowledgement);
                let removed = self.pending_command_cell_watches.remove(&key);
                self.started_command_cell_watches
                    .entry(key)
                    .or_insert_with(|| (sequence, acknowledgement.clone()));
                self.refresh_earliest_if_removed(removed);
                self.earliest = Some(self.earliest.map_or(sequence, |old| old.min(sequence)));
            }
            ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement } => {
                let key = command_cell_watch_ack_key(acknowledgement);
                let pending = self.pending_command_cell_watches.remove(&key);
                let started = self
                    .started_command_cell_watches
                    .remove(&key)
                    .map(|(sequence, _)| sequence);
                self.refresh_earliest_if_removed(pending.or(started));
            }
            ChatDriverEvent::ChannelDelivery(fact) => {
                let state = folded_channel_delivery_state(
                    self,
                    sequence,
                    &event.root_turn_id,
                    fact.as_ref(),
                );
                self.channel_deliveries.insert(fact.id().to_string(), state);
                #[cfg(any(feature = "channels", test))]
                {
                    // The channel-delivery phase enum lives in its own domain
                    // module; this cfg-only block still folds it under the short
                    // `Phase` alias used by the other channel readers.
                    use crate::channel_delivery::ChannelDeliveryPhase as Phase;
                    let root = &event.root_turn_id;
                    let projected = self
                        .channel_deliveries
                        .values()
                        .any(|state| state.root == *root && state.phase == Phase::Projected);
                    let pending = self.channel_deliveries.values().any(|state| {
                        state.root == *root
                            && matches!(
                                state.phase,
                                Phase::Prepared | Phase::Started | Phase::Projecting
                            )
                    });
                    if projected && !pending {
                        self.channel_deliveries
                            .retain(|_, state| state.root != *root);
                    }
                }
                self.refresh_earliest();
            }
            ChatDriverEvent::InputLifecycle(fact) => {
                self.apply_conversation_input_fact(sequence, fact, true);
            }
            _ => {}
        }
    }

    fn discard_before(&mut self, retained_floor: u64) {
        // The floor governs optional history only. Pending inputs, watches and
        // cells remain current authority even after their original change is gone.
        self.command_cell_watch_facts
            .retain(|_, sequence| *sequence >= retained_floor);
    }

    fn refresh_earliest_if_removed(&mut self, removed: Option<u64>) {
        if removed.is_some_and(|sequence| self.earliest == Some(sequence)) {
            self.refresh_earliest();
        }
    }

    fn refresh_earliest(&mut self) {
        let delivery_first = self
            .channel_deliveries
            .values()
            .map(|state| state.sequence)
            .min();
        let conversation_input_earliest = self
            .conversation_inputs
            .values()
            .map(conversation_input_pin_sequence)
            .min();
        self.earliest = self
            .pending_command_cell_watches
            .values()
            .chain(
                self.started_command_cell_watches
                    .values()
                    .map(|(sequence, _)| sequence),
            )
            .chain(self.active_cells.values())
            .chain(conversation_input_earliest.iter())
            .chain(delivery_first.iter())
            .copied()
            .min();
    }

    fn apply_conversation_input_fact(
        &mut self,
        sequence: u64,
        fact: &ConversationInputFact,
        terminal_fact_self_contained: bool,
    ) {
        self.queue_revision = self.queue_revision.max(sequence);
        match fact {
            ConversationInputFact::Persisted { identity, payload } => {
                let previous_position = self
                    .queue_order
                    .iter()
                    .position(|queued| queued == &identity.input_id);
                let previous_first_sequence = self
                    .conversation_inputs
                    .get(&identity.input_id)
                    .map(|entry| entry.first_sequence);
                let receipt = ConversationInputReceipt {
                    identity: identity.clone(),
                    phase: ConversationInputPhase::Persisted,
                    attempt: None,
                    attempt_id: None,
                    turn_id: None,
                    outcome: None,
                    drained: false,
                    reason: None,
                    duplicate: false,
                    queue_revision: self.queue_revision,
                };
                self.conversation_inputs.insert(
                    identity.input_id.clone(),
                    FoldedConversationInput {
                        projection: ConversationInputProjection {
                            receipt,
                            payload: payload.as_ref().clone(),
                            task_target: self
                                .conversation_inputs
                                .get(&identity.input_id)
                                .and_then(|entry| entry.projection.task_target.clone()),
                            claimed_before_current: self
                                .conversation_inputs
                                .get(&identity.input_id)
                                .is_some_and(|entry| entry.ever_claimed),
                            active_attempt: None,
                        },
                        first_sequence: previous_first_sequence.unwrap_or(sequence),
                        last_sequence: sequence,
                        terminal_fact_self_contained: false,
                        ever_claimed: self
                            .conversation_inputs
                            .get(&identity.input_id)
                            .is_some_and(|entry| entry.ever_claimed),
                    },
                );
                self.queue_order
                    .retain(|queued| queued != &identity.input_id);
                if let Some(position) = previous_position {
                    self.queue_order.insert(
                        position.min(self.queue_order.len()),
                        identity.input_id.clone(),
                    );
                } else {
                    self.queue_order.push(identity.input_id.clone());
                }
            }
            ConversationInputFact::AttemptStarted { attempt, .. } => {
                if let Some(entry) = self.conversation_inputs.get_mut(&attempt.identity.input_id) {
                    entry.projection.claimed_before_current = entry.ever_claimed;
                    entry.ever_claimed = true;
                    entry.projection.receipt.phase = ConversationInputPhase::AttemptStarted;
                    entry.projection.receipt.attempt = Some(attempt.attempt);
                    entry.projection.receipt.attempt_id = Some(attempt.attempt_id.clone());
                    entry.projection.receipt.turn_id = Some(attempt.turn_id.clone());
                    entry.projection.receipt.outcome = None;
                    entry.projection.receipt.drained = false;
                    entry.projection.receipt.reason = None;
                    entry.projection.receipt.duplicate = false;
                    entry.last_sequence = sequence;
                    entry.projection.active_attempt = Some(attempt.clone());
                }
                self.queue_order
                    .retain(|queued| queued != &attempt.identity.input_id);
                self.queue_order
                    .insert(0, attempt.identity.input_id.clone());
            }
            ConversationInputFact::TaskRunTargetBound {
                attempt, run_id, ..
            } => {
                if let Some(entry) = self.conversation_inputs.get_mut(&attempt.identity.input_id) {
                    let receipt = &entry.projection.receipt;
                    let exact = receipt.phase == ConversationInputPhase::AttemptStarted
                        && receipt.identity == attempt.identity
                        && receipt.attempt == Some(attempt.attempt)
                        && receipt.attempt_id.as_deref() == Some(attempt.attempt_id.as_str())
                        && receipt.turn_id.as_deref() == Some(attempt.turn_id.as_str())
                        && !entry.projection.task_target.as_ref().is_some_and(|target| {
                            target.run_id != *run_id
                                || target.turn_id != attempt.turn_id
                                || target.identity != attempt.identity
                        });
                    if exact {
                        entry.projection.task_target =
                            Some(crate::conversation_input::ConversationInputTaskTarget {
                                run_id: run_id.clone(),
                                turn_id: attempt.turn_id.clone(),
                                identity: attempt.identity.clone(),
                            });
                    } else {
                        entry.projection.receipt.phase = ConversationInputPhase::RecoveryRequired;
                        entry.projection.receipt.reason =
                            Some("原输入任务归属事实与原attempt冲突，禁止重投".to_string());
                    }
                    entry.last_sequence = sequence;
                }
            }
            ConversationInputFact::MailboxAccepted { attempt, .. } => {
                self.update_attempt_receipt(
                    sequence,
                    attempt,
                    ConversationInputPhase::MailboxAccepted,
                    None,
                    false,
                    None,
                );
            }
            ConversationInputFact::Drained { attempt, .. }
            | ConversationInputFact::DriverAccepted { attempt, .. } => {
                self.ensure_terminal_tombstone(
                    sequence,
                    &attempt.identity,
                    terminal_fact_self_contained,
                );
                self.update_attempt_receipt(
                    sequence,
                    attempt,
                    ConversationInputPhase::Drained,
                    None,
                    true,
                    None,
                );
                self.queue_order
                    .retain(|queued| queued != &attempt.identity.input_id);
                if let Some(entry) = self.conversation_inputs.get_mut(&attempt.identity.input_id) {
                    entry.terminal_fact_self_contained = terminal_fact_self_contained;
                }
            }
            ConversationInputFact::TurnSettled {
                attempt,
                outcome,
                drained,
                ..
            } => {
                if *drained {
                    self.ensure_terminal_tombstone(
                        sequence,
                        &attempt.identity,
                        terminal_fact_self_contained,
                    );
                }
                self.update_attempt_receipt(
                    sequence,
                    attempt,
                    ConversationInputPhase::TurnSettled,
                    Some(*outcome),
                    *drained,
                    None,
                );
                if *drained {
                    self.queue_order
                        .retain(|queued| queued != &attempt.identity.input_id);
                    if let Some(entry) =
                        self.conversation_inputs.get_mut(&attempt.identity.input_id)
                    {
                        entry.terminal_fact_self_contained = terminal_fact_self_contained;
                    }
                } else if !self.queue_order.contains(&attempt.identity.input_id) {
                    self.queue_order.push(attempt.identity.input_id.clone());
                }
            }
            ConversationInputFact::Deferred {
                attempt, reason, ..
            } => {
                self.update_attempt_receipt(
                    sequence,
                    attempt,
                    ConversationInputPhase::Deferred,
                    None,
                    false,
                    Some(reason.clone()),
                );
            }
            ConversationInputFact::RecoveryRequired {
                attempt,
                reason,
                drained,
                ..
            } => {
                self.update_attempt_receipt(
                    sequence,
                    attempt,
                    ConversationInputPhase::RecoveryRequired,
                    None,
                    *drained,
                    Some(reason.clone()),
                );
            }
            ConversationInputFact::RecoveryUncertain {
                identity, reason, ..
            } => {
                if let Some(entry) = self.conversation_inputs.get_mut(&identity.input_id)
                    // A terminal cancellation is authoritative: a delayed
                    // uncertainty fact from an older owner cannot turn it back
                    // into a blocking recovery item.
                    && entry.projection.receipt.phase != ConversationInputPhase::Cancelled
                    && !(entry.projection.receipt.phase==ConversationInputPhase::TurnSettled && entry.projection.receipt.drained && entry.projection.receipt.outcome.is_some())
                {
                    entry.projection.receipt.phase = ConversationInputPhase::RecoveryRequired;
                    entry.projection.receipt.reason = Some(reason.clone());
                    entry.projection.receipt.duplicate = false;
                    entry.last_sequence = sequence;
                }
            }
            ConversationInputFact::Cancelled {
                identity,
                attempt,
                drained,
                reason,
                ..
            } => {
                self.ensure_terminal_tombstone(sequence, identity, terminal_fact_self_contained);
                if let Some(entry) = self.conversation_inputs.get_mut(&identity.input_id) {
                    entry.projection.receipt.phase = ConversationInputPhase::Cancelled;
                    entry.projection.receipt.outcome = Some(ConversationInputOutcome::Cancelled);
                    entry.projection.receipt.reason = reason.clone();
                    entry.projection.receipt.duplicate = false;
                    entry.projection.receipt.drained = *drained;
                    if let Some(attempt) = attempt {
                        entry.projection.receipt.attempt = Some(attempt.attempt);
                        entry.projection.receipt.attempt_id = Some(attempt.attempt_id.clone());
                        entry.projection.receipt.turn_id = Some(attempt.turn_id.clone());
                    }
                    entry.last_sequence = sequence;
                    entry.terminal_fact_self_contained = terminal_fact_self_contained;
                }
                self.queue_order
                    .retain(|queued| queued != &identity.input_id);
            }
            ConversationInputFact::Reordered { input_ids, .. } => {
                let mut next = Vec::with_capacity(self.queue_order.len());
                for input_id in input_ids {
                    if self.conversation_inputs.get(input_id).is_some_and(|entry| {
                        conversation_input_is_frontier(&entry.projection.receipt)
                    }) && !next.contains(input_id)
                    {
                        next.push(input_id.clone());
                    }
                }
                for input_id in &self.queue_order {
                    if self.conversation_inputs.get(input_id).is_some_and(|entry| {
                        conversation_input_is_frontier(&entry.projection.receipt)
                    }) && !next.contains(input_id)
                    {
                        next.push(input_id.clone());
                    }
                }
                self.queue_order = next;
            }
        }
        self.refresh_earliest();
    }

    fn update_attempt_receipt(
        &mut self,
        sequence: u64,
        attempt: &ConversationInputAttempt,
        phase: ConversationInputPhase,
        outcome: Option<ConversationInputOutcome>,
        drained: bool,
        reason: Option<String>,
    ) {
        if let Some(entry) = self.conversation_inputs.get_mut(&attempt.identity.input_id) {
            entry.ever_claimed = true;
            entry.projection.receipt.phase = phase;
            entry.projection.receipt.attempt = Some(attempt.attempt);
            entry.projection.receipt.attempt_id = Some(attempt.attempt_id.clone());
            entry.projection.receipt.turn_id = Some(attempt.turn_id.clone());
            entry.projection.receipt.outcome = outcome;
            entry.projection.receipt.drained = drained;
            entry.projection.receipt.reason = reason;
            entry.projection.receipt.duplicate = false;
            entry.last_sequence = sequence;
        }
    }

    fn ensure_terminal_tombstone(
        &mut self,
        sequence: u64,
        identity: &ConversationInputIdentity,
        terminal_fact_self_contained: bool,
    ) {
        self.conversation_inputs
            .entry(identity.input_id.clone())
            .or_insert_with(|| FoldedConversationInput {
                projection: ConversationInputProjection {
                    receipt: ConversationInputReceipt {
                        identity: identity.clone(),
                        phase: ConversationInputPhase::RecoveryRequired,
                        attempt: None,
                        attempt_id: None,
                        turn_id: None,
                        outcome: None,
                        drained: false,
                        reason: Some("recovered terminal tombstone".to_string()),
                        duplicate: false,
                        queue_revision: self.queue_revision,
                    },
                    payload: ConversationInputPayload {
                        channel_binding: None,
                        task_mode: None,
                        domain_plugin: None,
                        text: String::new(),
                        attachments: Vec::new(),
                        submitted_at_ms: 0,
                        payload_sha256: identity.payload_sha256.clone(),
                    },
                    task_target: None,
                    claimed_before_current: true,
                    active_attempt: None,
                },
                first_sequence: sequence,
                last_sequence: sequence,
                terminal_fact_self_contained,
                ever_claimed: true,
            });
    }
}

fn validate_input_pin_scope(
    workspace: &str,
    conversation: &str,
    id: &str,
    pin: &PersistedInputPin,
) -> Result<(), ChatEventLogError> {
    let identity = &pin.projection.receipt.identity;
    if identity.input_id != id
        || identity.address.workspace_id != workspace
        || identity.address.conversation_id != conversation
        || identity.payload_sha256 != pin.projection.payload.payload_sha256
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "current input payload differs from its original indexed identity/scope".into(),
        ));
    }
    Ok(())
}
fn input_is_terminal(receipt: &ConversationInputReceipt) -> bool {
    receipt.phase == ConversationInputPhase::Cancelled
        || (receipt.phase == ConversationInputPhase::TurnSettled && receipt.drained)
}
fn input_current_status(receipt: &ConversationInputReceipt) -> String {
    if receipt.phase == ConversationInputPhase::TurnSettled && receipt.drained {
        "turn_settled_drained".into()
    } else {
        conversation_input_phase_name(receipt.phase)
    }
}

fn conversation_input_is_frontier(receipt: &ConversationInputReceipt) -> bool {
    !matches!(
        receipt.phase,
        ConversationInputPhase::Drained | ConversationInputPhase::Cancelled
    ) && !(receipt.phase == ConversationInputPhase::TurnSettled && receipt.drained)
}

fn conversation_input_pin_sequence(entry: &FoldedConversationInput) -> u64 {
    // A provider may replay after ACK loss. Preserve the original binding AND
    // its complete lifecycle; a pruned tombstone is not a never-claimed proof.
    if entry.projection.payload.channel_binding.is_some()
        || conversation_input_is_frontier(&entry.projection.receipt)
    {
        entry.first_sequence
    } else if entry.terminal_fact_self_contained {
        entry.last_sequence
    } else {
        entry.first_sequence
    }
}

fn conversation_input_order_from_authority(authority: &StreamAuthority) -> Vec<String> {
    authority
        .pins
        .queue_order
        .iter()
        .filter(|input_id| {
            authority
                .pins
                .conversation_inputs
                .get(*input_id)
                .is_some_and(|entry| conversation_input_is_frontier(&entry.projection.receipt))
        })
        .cloned()
        .collect()
}

fn normalized_conversation_input_projection(
    entry: &FoldedConversationInput,
    queue_revision: u64,
) -> ConversationInputProjection {
    let mut projection = entry.projection.clone();
    projection.receipt.queue_revision = queue_revision;
    projection
}

fn normalized_conversation_input_receipt(
    entry: &FoldedConversationInput,
    queue_revision: u64,
) -> ConversationInputReceipt {
    normalized_conversation_input_projection(entry, queue_revision).receipt
}

fn conversation_input_attempt_from_receipt(
    receipt: &ConversationInputReceipt,
) -> Option<ConversationInputAttempt> {
    Some(ConversationInputAttempt {
        identity: receipt.identity.clone(),
        attempt: receipt.attempt?,
        attempt_id: receipt.attempt_id.clone()?,
        turn_id: receipt.turn_id.clone()?,
        observation: Default::default(),
    })
}

fn conversation_input_fact_is_duplicate(
    current: &ConversationInputProjection,
    fact: &ConversationInputFact,
) -> bool {
    let receipt = &current.receipt;
    let exact_attempt = |attempt: &ConversationInputAttempt| {
        receipt.identity == attempt.identity
            && receipt.attempt == Some(attempt.attempt)
            && receipt.attempt_id.as_deref() == Some(attempt.attempt_id.as_str())
            && receipt.turn_id.as_deref() == Some(attempt.turn_id.as_str())
    };
    match fact {
        ConversationInputFact::Persisted { identity, payload } => {
            receipt.identity == *identity
                && current.payload.payload_sha256 == payload.payload_sha256
        }
        ConversationInputFact::AttemptStarted { attempt, .. } => {
            exact_attempt(attempt)
                && matches!(
                    receipt.phase,
                    ConversationInputPhase::AttemptStarted
                        | ConversationInputPhase::MailboxAccepted
                        | ConversationInputPhase::Drained
                        | ConversationInputPhase::TurnSettled
                        | ConversationInputPhase::RecoveryRequired
                )
        }
        ConversationInputFact::TaskRunTargetBound {
            attempt, run_id, ..
        } => {
            receipt.phase == ConversationInputPhase::AttemptStarted
                && exact_attempt(attempt)
                && current.task_target.as_ref().is_some_and(|target| {
                    target.run_id == *run_id
                        && target.turn_id == attempt.turn_id
                        && target.identity == attempt.identity
                })
        }
        ConversationInputFact::MailboxAccepted { attempt, .. } => {
            exact_attempt(attempt)
                && matches!(
                    receipt.phase,
                    ConversationInputPhase::MailboxAccepted
                        | ConversationInputPhase::Drained
                        | ConversationInputPhase::TurnSettled
                )
        }
        ConversationInputFact::Drained { attempt, .. }
        | ConversationInputFact::DriverAccepted { attempt, .. } => {
            exact_attempt(attempt) && receipt.drained
        }
        ConversationInputFact::TurnSettled {
            attempt,
            outcome,
            drained,
            ..
        } => {
            exact_attempt(attempt)
                && receipt.phase == ConversationInputPhase::TurnSettled
                && receipt.outcome == Some(*outcome)
                && receipt.drained == *drained
        }
        ConversationInputFact::Deferred {
            attempt, reason, ..
        } => {
            exact_attempt(attempt)
                && receipt.phase == ConversationInputPhase::Deferred
                && receipt.reason.as_deref() == Some(reason.as_str())
        }
        ConversationInputFact::RecoveryRequired {
            attempt,
            reason,
            drained,
            ..
        } => {
            exact_attempt(attempt)
                && receipt.phase == ConversationInputPhase::RecoveryRequired
                && receipt.reason.as_deref() == Some(reason.as_str())
                && receipt.drained == *drained
        }
        ConversationInputFact::RecoveryUncertain {
            identity, reason, ..
        } => {
            receipt.identity == *identity
                && receipt.phase == ConversationInputPhase::RecoveryRequired
                && receipt.reason.as_deref() == Some(reason.as_str())
        }
        ConversationInputFact::Cancelled {
            identity,
            attempt,
            drained,
            reason,
            ..
        } => {
            receipt.identity == *identity
                && receipt.phase == ConversationInputPhase::Cancelled
                && attempt.as_ref() == conversation_input_attempt_from_receipt(receipt).as_ref()
                && receipt.drained == *drained
                && receipt.reason == *reason
        }
        ConversationInputFact::Reordered { input_ids, .. } => {
            conversation_input_order_from_projection(current).as_slice() == input_ids.as_slice()
        }
    }
}

fn conversation_input_order_from_projection(current: &ConversationInputProjection) -> Vec<String> {
    vec![current.receipt.identity.input_id.clone()]
}

#[cfg(any(feature = "channels", test))]
fn validate_persisted_record(
    record: &JournalRecord<PersistedChatEvent>,
    path: &Path,
    expected_stream_id: Option<&str>,
) -> Result<(), ChatEventLogError> {
    let persisted = record.event.as_ref();
    if persisted.schema_version != CHAT_EVENT_SCHEMA_VERSION {
        return Err(corrupt(
            path,
            format!("unsupported schema version {}", persisted.schema_version),
        ));
    }
    validate_driver_event(&persisted.payload).map_err(|error| corrupt(path, error.to_string()))?;
    validate_event_stream_identity(
        &persisted.workspace_id,
        persisted.conversation_id.as_deref(),
        &persisted.root_turn_id,
        &persisted.payload,
    )
    .map_err(|error| corrupt(path, error.to_string()))?;
    let derived_stream = stream_id(
        &persisted.workspace_id,
        persisted.conversation_id.as_deref(),
        &persisted.root_turn_id,
    )
    .map_err(|error| corrupt(path, error.to_string()))?;
    let (expected_turn_id, expected_message_id) =
        event_identity(&persisted.payload, &persisted.root_turn_id);
    if persisted.stream_id != derived_stream
        || expected_stream_id.is_some_and(|expected| persisted.stream_id != expected)
        || persisted.turn_id != expected_turn_id
        || persisted.message_id != expected_message_id
        || persisted.message_id != persisted.root_turn_id
    {
        return Err(corrupt(
            path,
            "persisted chat identity does not match its payload, directory, or stream",
        ));
    }
    Ok(())
}

#[cfg(any(feature = "channels", test))]
fn envelope_from_validated_record(
    record: JournalRecord<PersistedChatEvent>,
    path: &Path,
) -> Result<ChatEventEnvelope, ChatEventLogError> {
    let sequence = record.sequence;
    let persisted = Arc::try_unwrap(record.event).map_err(|_| {
        corrupt(
            path,
            "framework journal record payload was unexpectedly shared during projection",
        )
    })?;
    let content_hash = envelope_content_hash(EnvelopeIntegrity {
        schema_version: CHAT_EVENT_SCHEMA_VERSION,
        sequence,
        stream_id: &persisted.stream_id,
        workspace_id: &persisted.workspace_id,
        conversation_id: persisted.conversation_id.as_deref(),
        root_turn_id: &persisted.root_turn_id,
        turn_id: &persisted.turn_id,
        message_id: &persisted.message_id,
        timestamp: persisted.timestamp,
        payload: &persisted.payload,
    })?;
    Ok(ChatEventEnvelope {
        journal_generation: None,
        schema_version: CHAT_EVENT_SCHEMA_VERSION,
        event_id: stable_event_id(&persisted.stream_id, sequence, &content_hash),
        content_hash,
        sequence,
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

/// Stored status label of one turn row.
fn turn_status_label(event: &ChatDriverEvent) -> &str {
    match event {
        ChatDriverEvent::TurnStatus { status } if !status.trim().is_empty() => status,
        _ => "running",
    }
}

/// Status advance committed with the change, when the fact carries one.
fn turn_status_write(event: &ChatDriverEvent) -> Option<&str> {
    match event {
        ChatDriverEvent::TurnStatus { status } if !status.trim().is_empty() => Some(status),
        _ => None,
    }
}

/// Conversation-scoped error label (the stream directory no longer exists).
fn corrupt(path: &Path, message: impl Into<String>) -> ChatEventLogError {
    ChatEventLogError::Corrupt {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

fn journal_error(path: &Path, error: impl std::fmt::Display) -> ChatEventLogError {
    corrupt(path, error.to_string())
}

fn lock_cached_stream(stream: &CachedStreamJournal) -> MutexGuard<'_, Option<StreamAuthority>> {
    stream.lock().unwrap_or_else(|poisoned| {
        tracing::warn!("chat event stream lock was poisoned; recovering authority");
        poisoned.into_inner()
    })
}

#[cfg(any(feature = "channels", test))]
fn envelope_from_record(
    record: JournalRecord<PersistedChatEvent>,
    path: &Path,
    expected_stream_id: &str,
) -> Result<ChatEventEnvelope, ChatEventLogError> {
    validate_persisted_record(&record, path, Some(expected_stream_id))?;
    envelope_from_validated_record(record, path)
}

fn stream_id(
    workspace_id: &str,
    conversation_id: Option<&str>,
    root_turn_id: &str,
) -> Result<String, ChatEventLogError> {
    if root_turn_id.trim().is_empty() {
        return Err(ChatEventLogError::InvalidIdentity(
            "root_turn_id must not be empty".into(),
        ));
    }
    StreamAddress::new(
        workspace_id,
        conversation_address(conversation_id, root_turn_id),
    )
    .and_then(StreamAddress::encode)
    .map_err(|error| ChatEventLogError::InvalidIdentity(error.to_string()))
}

fn event_identity(event: &ChatDriverEvent, root_turn_id: &str) -> (String, String) {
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
        }
        | ChatDriverEvent::HitlRequestReleased { identity, .. } => (
            identity
                .scope
                .turn_id
                .clone()
                .unwrap_or_else(|| root_turn_id.to_string()),
            root_turn_id.to_string(),
        ),
        ChatDriverEvent::Agent(envelope) => (
            envelope.turn_id.as_str().to_string(),
            envelope
                .message_id
                .as_ref()
                .map(|message_id| message_id.as_str().to_string())
                .unwrap_or_else(|| root_turn_id.to_string()),
        ),
        ChatDriverEvent::Execution(event) => event
            .framework_event
            .as_ref()
            .map(|metadata| {
                (
                    metadata.turn_id.clone(),
                    metadata
                        .message_id
                        .clone()
                        .unwrap_or_else(|| root_turn_id.to_string()),
                )
            })
            .unwrap_or_else(|| (root_turn_id.to_string(), root_turn_id.to_string())),
        _ => (root_turn_id.to_string(), root_turn_id.to_string()),
    }
}

fn command_cell_watch_receipt_key(
    receipt: &crate::tasks::task_runtime::command_cells::CommandCellWatchReceipt,
) -> String {
    format!("{}:{}", receipt.execution_id, receipt.watch_generation)
}

fn command_cell_watch_ack_key(
    acknowledgement: &crate::tasks::task_runtime::command_cells::CommandCellWatchAcknowledgement,
) -> String {
    format!(
        "{}:{}",
        acknowledgement.execution_id, acknowledgement.watch_generation
    )
}

fn command_cell_watch_fact_key(event: &ChatDriverEvent) -> Option<String> {
    match event {
        ChatDriverEvent::CommandCellStarted { cell } => {
            Some(format!("cell_started:{}", cell.cell_id))
        }
        ChatDriverEvent::CommandCellSettled { cell } => {
            Some(format!("cell_settled:{}", cell.cell_id))
        }
        ChatDriverEvent::CommandCellWatchReady { result } => Some(format!(
            "ready:{}",
            command_cell_watch_receipt_key(&result.receipt)
        )),
        ChatDriverEvent::CommandCellWatchDeliveryStarted { acknowledgement } => Some(format!(
            "started:{}",
            command_cell_watch_ack_key(acknowledgement)
        )),
        ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement } => Some(format!(
            "ack:{}",
            command_cell_watch_ack_key(acknowledgement)
        )),
        _ => None,
    }
}

fn validate_event_stream_identity(
    workspace_id: &str,
    conversation_id: Option<&str>,
    root_turn_id: &str,
    event: &ChatDriverEvent,
) -> Result<(), ChatEventLogError> {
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
        }
        | ChatDriverEvent::HitlRequestReleased { identity, .. } => {
            if let ChatDriverEvent::HitlRequestReleased {
                outcome: Some(outcome),
                ..
            } = event
                && !outcome.matches_kind(identity.kind)
            {
                return Err(ChatEventLogError::InvalidIdentity(
                    "HITL outcome does not match its request kind".into(),
                ));
            }
            let request_matches = match event {
                ChatDriverEvent::ApprovalRequest { request_id, .. } => {
                    request_id == &identity.request_id
                        && identity.kind == crate::hitl::HitlRequestKind::Approval
                }
                ChatDriverEvent::InputRequest { request_id, .. } => {
                    request_id == &identity.request_id
                        && identity.kind == crate::hitl::HitlRequestKind::Input
                }
                ChatDriverEvent::SelectionRequest { request_id, .. } => {
                    request_id == &identity.request_id
                        && identity.kind == crate::hitl::HitlRequestKind::Selection
                }
                ChatDriverEvent::HitlRequestReleased { .. } => true,
                _ => false,
            };
            if !request_matches
                || identity.request_id.trim().is_empty()
                || identity.scope.workspace_id.as_deref() != Some(workspace_id)
                || identity.scope.conversation_id.as_deref() != conversation_id
                || identity.scope.root_turn_id.as_deref() != Some(root_turn_id)
                || identity
                    .scope
                    .turn_id
                    .as_deref()
                    .is_none_or(|turn| turn.trim().is_empty())
                || identity.response_target.trim().is_empty()
            {
                return Err(ChatEventLogError::InvalidIdentity(
                    "HITL identity does not match the original journal owner".to_string(),
                ));
            }
        }
        ChatDriverEvent::Agent(envelope) => {
            let event_conversation_id = envelope
                .conversation_id
                .as_ref()
                .map(|identity| identity.as_str());
            if event_conversation_id != conversation_id {
                return Err(ChatEventLogError::InvalidIdentity(format!(
                    "framework envelope conversation {event_conversation_id:?} does not match journal stream {conversation_id:?}"
                )));
            }
        }
        ChatDriverEvent::Execution(execution) => {
            validate_invocation_metadata(execution)?;
            if execution.workspace_id != workspace_id
                || Some(execution.conversation_id.as_str()) != conversation_id
            {
                return Err(ChatEventLogError::InvalidIdentity(
                    "execution event address does not match journal stream".to_string(),
                ));
            }
            if let Some(metadata) = execution.framework_event.as_ref()
                && (metadata
                    .message_id
                    .as_deref()
                    .is_some_and(|id| id != root_turn_id)
                    || execution.execution_id.as_deref() != Some(metadata.execution_id.as_str())
                    || execution.agent.as_deref() != Some(metadata.agent_name.as_str()))
            {
                return Err(ChatEventLogError::InvalidIdentity(
                    "framework Subagent metadata does not match its EKO execution event"
                        .to_string(),
                ));
            }
        }
        ChatDriverEvent::InputLifecycle(fact)
            if fact.identity().address.workspace_id != workspace_id
                || Some(fact.identity().address.conversation_id.as_str()) != conversation_id =>
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "conversation input fact address does not match journal stream".to_string(),
            ));
        }
        ChatDriverEvent::CommandCellWatchReady { result }
            if result.receipt.workspace_id != workspace_id
                || Some(result.receipt.conversation_id.as_str()) != conversation_id
                || result.receipt.root_turn_id != root_turn_id =>
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "command-cell-watch Ready address does not match journal stream".to_string(),
            ));
        }
        ChatDriverEvent::CommandCellWatchDeliveryStarted { acknowledgement }
        | ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement }
            if acknowledgement.workspace_id != workspace_id
                || Some(acknowledgement.conversation_id.as_str()) != conversation_id
                || acknowledgement.root_turn_id != root_turn_id =>
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "command-cell-watch acknowledgement address does not match journal stream"
                    .to_string(),
            ));
        }
        _ => {}
    }
    Ok(())
}

/// ExecEvent仅保存原Framework见证和可展示payload。完整原envelope由原投影
/// producer验证；这里不从有损payload重造content_hash，也不按焦点补身份。
fn validate_invocation_metadata(
    execution: &crate::tasks::task_runtime::executor::ExecEvent,
) -> Result<(), ChatEventLogError> {
    use crate::tasks::task_runtime::executor::ExecEventScope;
    let Some(metadata) = execution.framework_event.as_ref() else {
        return Ok(());
    };
    let nonempty = |value: &str| !value.trim().is_empty();
    if execution.scope != ExecEventScope::Subagent
        || execution.execution_id.as_deref() != Some(metadata.execution_id.as_str())
        || execution.agent.as_deref() != Some(metadata.agent_name.as_str())
        || metadata.schema_version != echo_agent::agent::AGENT_EVENT_SCHEMA_VERSION
        || metadata.sequence == 0
        || ![
            &metadata.event_id,
            &metadata.stream_id,
            &metadata.turn_id,
            &metadata.execution_id,
            &metadata.parent_agent,
            &metadata.agent_name,
        ]
        .into_iter()
        .all(|value| nonempty(value))
        || metadata
            .content_hash
            .strip_prefix("sha256:")
            .is_none_or(|digest| {
                digest.len() != 64 || !digest.chars().all(|value| value.is_ascii_hexdigit())
            })
        || chrono::DateTime::parse_from_rfc3339(&metadata.timestamp).is_err()
        || [
            &metadata.agent_session_id,
            &metadata.child_conversation_id,
            &metadata.child_turn_id,
            &metadata.child_message_id,
        ]
        .into_iter()
        .any(|value| value.as_deref().is_none_or(|value| !nonempty(value)))
        || metadata
            .parent_execution_id
            .as_deref()
            .is_some_and(|value| !nonempty(value) || value == metadata.execution_id)
        || metadata
            .parent_event_id
            .as_deref()
            .is_some_and(|value| !nonempty(value) || value == metadata.event_id)
        || metadata
            .agent_path
            .as_deref()
            .is_some_and(|value| !nonempty(value))
        || metadata
            .message_id
            .as_deref()
            .is_some_and(|value| !nonempty(value))
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "ordinary Agent event metadata lost its original invocation/source identity".into(),
        ));
    }
    // 原事件实际携带的坐标必须和同一metadata匹配；不把缺省字段补成新来源。
    for (field, expected) in [
        ("parent", Some(metadata.parent_agent.as_str())),
        ("agent", Some(metadata.agent_name.as_str())),
        ("execution_id", Some(metadata.execution_id.as_str())),
        ("conversation_id", Some(execution.conversation_id.as_str())),
        ("message_id", metadata.message_id.as_deref()),
    ] {
        if let Some(value) = execution.payload.get(field)
            && !value.is_null()
            && value.as_str() != expected
        {
            return Err(ChatEventLogError::InvalidIdentity(format!(
                "ordinary Agent event {field} differs from its original source witness"
            )));
        }
    }
    if execution
        .payload
        .get("run_id")
        .is_some_and(|value| !value.is_null() && value.as_str() != Some(execution.run_id.as_str()))
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "ordinary Agent source belongs to another Run".into(),
        ));
    }
    Ok(())
}

fn validate_driver_event(event: &ChatDriverEvent) -> Result<(), ChatEventLogError> {
    if let ChatDriverEvent::Agent(envelope) = event {
        if envelope.schema_version != echo_agent::agent::AGENT_EVENT_SCHEMA_VERSION {
            return Err(ChatEventLogError::InvalidEvent(format!(
                "unsupported framework event schema version {}",
                envelope.schema_version
            )));
        }
        if envelope.sequence == 0
            || envelope.event_id.as_str().trim().is_empty()
            || envelope.content_hash.trim().is_empty()
            || envelope.stream_id.as_str().trim().is_empty()
            || envelope.turn_id.as_str().trim().is_empty()
        {
            return Err(ChatEventLogError::InvalidEvent(
                "framework event identity, hash, and sequence must be populated".to_string(),
            ));
        }
    }
    if let ChatDriverEvent::TurnStatus { status } = event
        && !matches!(
            status.as_str(),
            "idle"
                | "running"
                | "thinking"
                | "using_tool"
                | "waiting_approval"
                | "waiting_input"
                | "completed"
                | "failed"
                | "cancelled"
        )
    {
        return Err(ChatEventLogError::InvalidEvent(format!(
            "unknown turn status {status:?} for chat event schema {CHAT_EVENT_SCHEMA_VERSION}"
        )));
    }
    if let ChatDriverEvent::Execution(execution) = event {
        validate_invocation_metadata(execution)?;
    }
    if let ChatDriverEvent::InputLifecycle(fact) = event {
        validate_conversation_input_event(fact)?;
    }
    match event {
        ChatDriverEvent::CommandCellStarted { cell }
            if cell.cell_id.trim().is_empty() || !cell.is_active() =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "command-cell Started fact must have an active typed state".to_string(),
            ))
        }
        ChatDriverEvent::CommandCellSettled { cell }
            if cell.cell_id.trim().is_empty() || cell.is_active() || cell.finished_at.is_none() =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "command-cell terminal fact must have a settled typed state".to_string(),
            ))
        }
        ChatDriverEvent::CommandCellWatchReady { result }
            if result.receipt.execution_id.trim().is_empty()
                || result.receipt.watch_generation == 0
                || !matches!(
                    result.receipt.state,
                    crate::tasks::task_runtime::command_cells::CommandCellWatchState::Settled
                        | crate::tasks::task_runtime::command_cells::CommandCellWatchState::Cancelled
                )
                || result.receipt.settled_at.is_none()
                || result.receipt.cell_id != result.cell.cell_id
                || result.cell.is_active() =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "CommandCellWatch Ready fact requires exact receipt identity and terminal cell truth"
                    .to_string(),
            ))
        }
        ChatDriverEvent::CommandCellWatchDeliveryStarted { acknowledgement }
        | ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement }
            if acknowledgement.execution_id.trim().is_empty()
                || acknowledgement.watch_generation == 0
                || acknowledgement.workspace_id.trim().is_empty()
                || acknowledgement.conversation_id.trim().is_empty()
                || acknowledgement.root_turn_id.trim().is_empty()
                || acknowledgement.acknowledged_turn_id.trim().is_empty() =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "CommandCellWatch acknowledgement identity is incomplete".to_string(),
            ))
        }
        ChatDriverEvent::ExtensionReceipt(receipt)
            if receipt.meta().request_id.trim().is_empty()
                || receipt.meta().operation_id.trim().is_empty() =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "Extension receipt identity is incomplete".to_string(),
            ))
        }
        _ => Ok(()),
    }
}

fn validate_conversation_input_event(
    fact: &ConversationInputFact,
) -> Result<(), ChatEventLogError> {
    let identity = fact.identity();
    if identity.address.workspace_id.trim().is_empty()
        || identity.address.conversation_id.trim().is_empty()
        || identity.input_id.trim().is_empty()
        || identity.revision == 0
    {
        return Err(ChatEventLogError::InvalidEvent(
            "conversation input fact identity is incomplete".to_string(),
        ));
    }
    if let ConversationInputFact::Persisted { payload, .. } = fact {
        payload
            .validate_channel_digest(&identity.address)
            .map_err(|error| ChatEventLogError::InvalidEvent(error.to_string()))?;
    }
    match fact {
        ConversationInputFact::Persisted { payload, .. }
            if (payload.text.trim().is_empty() && payload.attachments.is_empty())
                || payload.payload_sha256.trim().is_empty() =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "persisted conversation input payload is incomplete".to_string(),
            ))
        }
        ConversationInputFact::AttemptStarted { attempt, .. }
        | ConversationInputFact::TaskRunTargetBound { attempt, .. }
        | ConversationInputFact::DriverAccepted { attempt, .. }
        | ConversationInputFact::MailboxAccepted { attempt, .. }
        | ConversationInputFact::Drained { attempt, .. }
        | ConversationInputFact::TurnSettled { attempt, .. }
        | ConversationInputFact::Deferred { attempt, .. }
        | ConversationInputFact::RecoveryRequired { attempt, .. }
            if attempt.attempt == 0
                || attempt.attempt_id.trim().is_empty()
                || attempt.turn_id.trim().is_empty() =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "conversation input attempt identity is incomplete".to_string(),
            ))
        }
        ConversationInputFact::TaskRunTargetBound { run_id, .. } if run_id.trim().is_empty() => {
            Err(ChatEventLogError::InvalidEvent(
                "原输入任务去向为空".to_string(),
            ))
        }
        ConversationInputFact::Deferred { reason, .. }
        | ConversationInputFact::RecoveryRequired { reason, .. }
        | ConversationInputFact::RecoveryUncertain { reason, .. }
            if reason.trim().is_empty() =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "conversation input lifecycle reason must not be empty".to_string(),
            ))
        }
        ConversationInputFact::Reordered { input_ids, .. }
            if input_ids.is_empty()
                || input_ids.iter().any(|input_id| input_id.trim().is_empty())
                || has_duplicate_ids(input_ids) =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "typed conversation input reorder is invalid".to_string(),
            ))
        }
        ConversationInputFact::Cancelled {
            attempt: Some(attempt),
            ..
        } if attempt.attempt == 0
            || attempt.attempt_id.trim().is_empty()
            || attempt.turn_id.trim().is_empty() =>
        {
            Err(ChatEventLogError::InvalidEvent(
                "cancelled conversation input attempt identity is incomplete".to_string(),
            ))
        }
        _ => Ok(()),
    }
}

fn has_duplicate_ids(input_ids: &[String]) -> bool {
    let mut seen = HashSet::with_capacity(input_ids.len());
    input_ids.iter().any(|input_id| !seen.insert(input_id))
}

fn stable_event_id(stream_id: &str, sequence: u64, content_hash: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CHAT_EVENT_SCHEMA_VERSION.to_be_bytes());
    hasher.update(stream_id.as_bytes());
    hasher.update(sequence.to_be_bytes());
    hasher.update(content_hash.as_bytes());
    format!("chat_evt_{:x}", hasher.finalize())
}

fn digest(value: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value);
    format!("sha256_{:x}", hasher.finalize())
}

#[derive(Serialize)]
struct EnvelopeIntegrity<'a> {
    schema_version: u16,
    sequence: u64,
    stream_id: &'a str,
    workspace_id: &'a str,
    conversation_id: Option<&'a str>,
    root_turn_id: &'a str,
    turn_id: &'a str,
    message_id: &'a str,
    timestamp: DateTime<Utc>,
    payload: &'a ChatDriverEvent,
}

fn envelope_content_hash(integrity: EnvelopeIntegrity<'_>) -> Result<String, ChatEventLogError> {
    let encoded = echo_agent::utils::canonical_json::canonical_json_bytes(&integrity)
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
    Ok(digest(&encoded))
}

fn validate_unclaimed_channel_input(
    authority: &StreamAuthority,
    current: &ConversationInputProjection,
) -> Result<(), ConversationInputError> {
    let receipt = &current.receipt;
    let entry = authority
        .pins
        .conversation_inputs
        .get(&receipt.identity.input_id)
        .ok_or_else(|| ConversationInputError::StaleRevision {
            input_id: receipt.identity.input_id.clone(),
        })?;
    let retention = authority.journal.retention_metadata();
    if retention.retained_floor > entry.first_sequence
        || entry.ever_claimed
        || receipt.phase != ConversationInputPhase::Persisted
        || receipt.attempt.is_some()
        || receipt.attempt_id.is_some()
        || receipt.turn_id.is_some()
        || receipt.drained
        || current.active_attempt.is_some()
        || current.payload.channel_binding.is_none()
        || receipt.identity.payload_sha256 != current.payload.payload_sha256
    {
        return Err(ConversationInputError::Validation(
            "channel input has no complete, confirmed never-claimed history".to_string(),
        ));
    }
    if let Some(crate::conversation_input::ChannelInputBinding {
        execution: crate::conversation_input::ChannelExecutionIntent::Resume { expected, .. },
        ..
    }) = current.payload.channel_binding.as_ref()
    {
        // A thin address conversion must be lossless for BOTH original resume
        // drivers. Actual TaskRun revision/policy validation stays with them.
        if expected.workspace_id != receipt.identity.address.workspace_id
            || expected.conversation_id != receipt.identity.address.conversation_id
        {
            return Err(ConversationInputError::Validation(
                "saved Resume intent does not match its original input address".to_string(),
            ));
        }
    }
    current
        .payload
        .validate_channel_digest(&receipt.identity.address)
}

// test-utils私有观测，产品默认构建不编译；跨blocking线程由原tracing dispatcher收集。
// 记录调用尝试及Result结算，不把它解释为OS syscall、物理I/O字节或优化收益。
#[cfg(feature = "test-utils")]
fn native_history_perf_io_event(
    authority: &dyn NativeProjectionAuthority,
    operation: &'static str,
    stage: &'static str,
) {
    tracing::trace!(target: "eko::native_history::perf_io", path = %authority.journal().directory().display(), operation, stage);
    #[cfg(test)]
    native_history_perf_io::record(
        authority.journal().store.database().path(),
        operation,
        stage,
    );
}

#[cfg(all(test, feature = "test-utils"))]
mod native_history_perf_io {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    #[derive(Clone, Copy, Debug, Default, serde::Serialize)]
    pub(super) struct Count {
        pub(super) attempted: u64,
        pub(super) succeeded: u64,
        pub(super) failed: u64,
    }
    pub(super) type Counts = BTreeMap<&'static str, Count>;
    static ACTIVE: Mutex<Option<(PathBuf, Counts)>> = Mutex::new(None);

    pub(super) fn record(path: &Path, operation: &'static str, stage: &'static str) {
        let mut active = ACTIVE.lock().unwrap_or_else(|error| error.into_inner());
        let Some((root, counts)) = active.as_mut() else {
            return;
        };
        if !path.starts_with(root) {
            return;
        }
        let count = counts.entry(operation).or_default();
        match stage {
            "attempt" => count.attempted = count.attempted.saturating_add(1),
            "success" => count.succeeded = count.succeeded.saturating_add(1),
            "failure" => count.failed = count.failed.saturating_add(1),
            _ => {}
        }
    }

    pub(super) struct Observation {
        root: PathBuf,
        active: bool,
    }
    impl Observation {
        pub(super) fn begin(root: PathBuf) -> Result<Self, String> {
            let root = std::fs::canonicalize(&root).map_err(|error| {
                format!(
                    "native I/O observation root {} is unavailable: {error}",
                    root.display()
                )
            })?;
            let mut active = ACTIVE.lock().unwrap_or_else(|error| error.into_inner());
            if active.is_some() {
                return Err("native I/O observation already owned".into());
            }
            *active = Some((root.clone(), Counts::new()));
            Ok(Self { root, active: true })
        }
        pub(super) fn finish(mut self) -> Result<Counts, String> {
            let mut active = ACTIVE.lock().unwrap_or_else(|error| error.into_inner());
            if active.as_ref().is_none_or(|(root, _)| *root != self.root) {
                return Err("native I/O observation owner changed".into());
            }
            let (_, counts) = active.take().ok_or("I/O observation disappeared")?;
            self.active = false;
            Ok(counts)
        }
    }
    impl Drop for Observation {
        fn drop(&mut self) {
            if self.active {
                let mut active = ACTIVE.lock().unwrap_or_else(|error| error.into_inner());
                if active.as_ref().is_some_and(|(root, _)| *root == self.root) {
                    *active = None;
                }
            }
        }
    }
}
