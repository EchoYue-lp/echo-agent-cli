use super::*;
use echo_agent::sqlite::rusqlite::{
    Connection as ImConnection, OptionalExtension as _, params as im_params,
};
use std::collections::BTreeMap;

struct ImRoot<'a> {
    workspace: &'a str,
    conversation: &'a str,
    epoch: i64,
    root: &'a str,
    generation: &'a str,
}

impl ImRoot<'_> {
    fn params(&self) -> [(&str, &dyn echo_agent::sqlite::rusqlite::ToSql); 5] {
        [
            (":workspace", &self.workspace),
            (":conversation", &self.conversation),
            (":epoch", &self.epoch),
            (":root", &self.root),
            (":generation", &self.generation),
        ]
    }
}

const IM_OWNER: &str = "workspace_id = :workspace AND conversation_id = :conversation
    AND epoch = :epoch AND root_turn_id = :root AND generation = :generation";

fn im_epoch(
    connection: &ImConnection,
    conversation: &str,
) -> Result<Option<i64>, ChatEventLogError> {
    connection
        .query_row(
            "SELECT epoch FROM echo_agent_conversation WHERE conversation_id = ?1 AND deleted = 0",
            [conversation],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| storage_error("read IM conversation epoch", error))
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingImBody {
    body: ChannelBody,
    before_private_suffix: Option<ChannelBody>,
    public_phase: Option<echo_agent::agent::AssistantPhase>,
    public_position: Option<u64>,
}

impl PendingImBody {
    fn observe(&mut self, block: &echo_agent::agent::AssistantMessageBlock, position: u64) {
        use echo_agent::agent::AssistantPhase;
        if block.phase == AssistantPhase::Unknown {
            if self.public_phase.is_some() && self.before_private_suffix.is_none() {
                self.before_private_suffix = Some(self.body.clone());
            }
        } else {
            self.before_private_suffix = None;
            self.public_position.get_or_insert(position);
            self.public_phase = Some(block.phase);
        }
        self.body.observe(block, CHANNEL_PUBLIC_MESSAGE_BYTES);
    }
}

fn im_output_storage_error(error: impl std::fmt::Display) -> ChatEventLogError {
    storage_error("compact IM output", error)
}

fn mutate_im_root(
    connection: &ImConnection,
    scope: &ChatEventScope,
    generation: &JournalIdentity,
    root: &str,
    settling: bool,
    operation: impl FnOnce(&ImRoot<'_>, &PersistedChannelDelivery) -> Result<(), ChatEventLogError>,
) -> Result<(), ChatEventLogError> {
    use crate::channel_delivery::ChannelDeliveryFact;
    let projection_id = format!("echo-projection:{root}");
    let Some(row) = read_control(connection, scope, &projection_id)? else {
        return Ok(());
    };
    if row.control_kind != CHAT_CONTROL_CHANNEL_DELIVERY {
        return Err(ChatEventLogError::InvalidIdentity(
            "IM projection has another control kind".into(),
        ));
    }
    let projection: PersistedChannelDelivery =
        serde_json::from_value(row.payload).map_err(im_output_storage_error)?;
    if projection.root_turn_id != root
        || projection.fact.id() != projection_id
        || !matches!(&projection.original_fact,
            ChannelDeliveryFact::ProjectionStarted { delivery_id, .. } if delivery_id == &projection_id)
    {
        return Err(ChatEventLogError::InvalidIdentity(
            "IM projection has another root".into(),
        ));
    }
    if matches!(
        &projection.fact,
        ChannelDeliveryFact::ProjectionSettled { .. }
    ) != settling
    {
        return Ok(());
    }
    let epoch = match im_epoch(connection, scope.conversation_id())? {
        Some(epoch) => epoch,
        None if settling => {
            // A projection can settle before the first transcript message is
            // created. It still owns the marker admitted at first epoch.
            connection
                .execute(
                    "DELETE FROM echo_agent_im_output WHERE workspace_id = ?1
                 AND conversation_id = ?2 AND root_turn_id = ?3 AND generation = ?4",
                    im_params![
                        scope.workspace_id(),
                        scope.conversation_id(),
                        root,
                        generation.as_str()
                    ],
                )
                .map_err(im_output_storage_error)?;
            return Ok(());
        }
        None => return Ok(()),
    };
    let marker_present: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM echo_agent_im_output WHERE workspace_id = ?1
         AND conversation_id = ?2 AND epoch = ?3 AND root_turn_id = ?4
         AND generation = ?5 AND body_key = '')",
            im_params![
                scope.workspace_id(),
                scope.conversation_id(),
                epoch,
                root,
                generation.as_str()
            ],
            |row| row.get(0),
        )
        .map_err(im_output_storage_error)?;
    if !marker_present {
        return Err(ChatEventLogError::NativeHistoryReadChanged);
    }
    operation(
        &ImRoot {
            workspace: scope.workspace_id(),
            conversation: scope.conversation_id(),
            epoch,
            root,
            generation: generation.as_str(),
        },
        &projection,
    )
}

fn discard_pending_im(
    connection: &ImConnection,
    owner: &ImRoot<'_>,
    ready_too: bool,
) -> Result<(), ChatEventLogError> {
    let predicate = if ready_too {
        ""
    } else {
        " AND pending IS NOT NULL AND body_key <> ''"
    };
    connection
        .execute(
            &format!("DELETE FROM echo_agent_im_output WHERE {IM_OWNER}{predicate}"),
            &owner.params(),
        )
        .map_err(im_output_storage_error)?;
    Ok(())
}

fn save_im_output(
    connection: &ImConnection,
    owner: &ImRoot<'_>,
    key: &str,
    pending: Option<&PendingImBody>,
    sealed: Option<(u64, u64, bool, &str)>,
) -> Result<(), ChatEventLogError> {
    let (position, order, confirmed, body) = match sealed {
        Some((position, order, confirmed, body)) => (
            Some(echo_agent::sqlite::encode_sequence(position)),
            Some(echo_agent::sqlite::encode_sequence(order)),
            confirmed,
            Some(body),
        ),
        None => (None, None, false, None),
    };
    let qualification = pending
        .and_then(|body| body.public_position)
        .map(echo_agent::sqlite::encode_sequence);
    let pending = pending
        .map(serde_json::to_string)
        .transpose()
        .map_err(im_output_storage_error)?;
    let qualification = qualification.as_ref().map(|bytes| bytes.as_slice());
    let position = position.as_ref().map(|bytes| bytes.as_slice());
    let order = order.as_ref().map(|bytes| bytes.as_slice());
    let mut params = owner.params().to_vec();
    params.extend_from_slice(&[
        (":key", &key),
        (":qualification", &qualification),
        (":position", &position),
        (":order", &order),
        (":confirmed", &confirmed),
        (":pending", &pending),
        (":body", &body),
    ]);
    connection.execute(
        "INSERT INTO echo_agent_im_output (
            workspace_id, conversation_id, epoch, root_turn_id, generation, body_key,
            qualification, sealed_position, seal_order, confirmed, pending, body
         ) VALUES (
            :workspace, :conversation, :epoch, :root, :generation, :key,
            :qualification, :position, :order, :confirmed, :pending, :body
         ) ON CONFLICT (workspace_id, conversation_id, epoch, root_turn_id, generation, body_key)
         DO UPDATE SET qualification = excluded.qualification, sealed_position = excluded.sealed_position,
             seal_order = excluded.seal_order, confirmed = excluded.confirmed,
             pending = excluded.pending, body = excluded.body
         WHERE echo_agent_im_output.sealed_position IS NULL",
        params.as_slice(),
    ).map_err(im_output_storage_error)?;
    Ok(())
}

fn read_im_pending(
    connection: &ImConnection,
    owner: &ImRoot<'_>,
    key: &str,
) -> Result<Option<PendingImBody>, ChatEventLogError> {
    let mut params = owner.params().to_vec();
    params.push((":key", &key));
    let previous: Option<Option<String>> = connection
        .query_row(
            &format!(
                "SELECT pending FROM echo_agent_im_output WHERE {IM_OWNER} AND body_key = :key"
            ),
            params.as_slice(),
            |row| row.get(0),
        )
        .optional()
        .map_err(im_output_storage_error)?;
    match previous {
        Some(None) => Ok(None),
        Some(Some(payload)) => serde_json::from_str(&payload)
            .map(Some)
            .map_err(im_output_storage_error),
        None => Ok(Some(PendingImBody::default())),
    }
}

fn observe_im_stage(
    connection: &ImConnection,
    owner: &ImRoot<'_>,
    event: &echo_agent::agent::EventEnvelope,
    block: &echo_agent::agent::AssistantMessageBlock,
    position: u64,
) -> Result<(), ChatEventLogError> {
    use echo_agent::agent::AssistantPhase;
    let key = channel_body_key(event, block).map_err(im_output_storage_error)?;
    let Some(mut pending) = read_im_pending(connection, owner, &key)? else {
        return Ok(());
    };
    pending.observe(block, position);
    if block.complete && block.phase != AssistantPhase::Unknown {
        return seal_im_stage(connection, owner, &key, pending, position);
    }
    save_im_output(connection, owner, &key, Some(&pending), None)
}

/// A stream batch contains no semantic boundaries. Fold each pending body
/// in source order and save it once in the original chat transaction.
pub(super) fn commit_compact_im_stream_batch(
    connection: &ImConnection,
    scope: &ChatEventScope,
    generation: &JournalIdentity,
    envelopes: &[ChatEventEnvelope],
) -> Result<(), ChatEventLogError> {
    use echo_agent::agent::{AgentEvent, AssistantPhase};
    let mut roots = BTreeMap::<_, Vec<_>>::new();
    for envelope in envelopes {
        if let ChatDriverEvent::Agent(event) = &envelope.payload
            && let AgentEvent::AssistantMessage { block } = &event.payload
            && matches!(
                block.phase,
                AssistantPhase::Unknown
                    | AssistantPhase::Commentary
                    | AssistantPhase::PartialAnswer
            )
        {
            roots
                .entry(envelope.root_turn_id.as_str())
                .or_default()
                .push((event, block, envelope.sequence));
        }
    }
    for (root, events) in roots {
        mutate_im_root(connection, scope, generation, root, false, |owner, _| {
            let mut bodies = BTreeMap::<_, Vec<_>>::new();
            for (event, block, position) in events {
                let key = channel_body_key(event, block).map_err(im_output_storage_error)?;
                bodies.entry(key).or_default().push((block, position));
            }
            for (key, pieces) in bodies {
                if let Some(mut pending) = read_im_pending(connection, owner, &key)? {
                    for (block, position) in pieces {
                        pending.observe(block, position);
                    }
                    save_im_output(connection, owner, &key, Some(&pending), None)?;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn seal_im_stage(
    connection: &ImConnection,
    owner: &ImRoot<'_>,
    key: &str,
    pending: PendingImBody,
    position: u64,
) -> Result<(), ChatEventLogError> {
    let (Some(phase), Some(order)) = (pending.public_phase, pending.public_position) else {
        return Ok(());
    };
    let text = pending
        .before_private_suffix
        .unwrap_or(pending.body)
        .finish(phase)
        .map_err(im_output_storage_error)?;
    // Seal empty qualifications too, so a repeated block cannot resurrect
    // the same key before the original projection has settled.
    save_im_output(
        connection,
        owner,
        key,
        None,
        Some((position, order, false, &text)),
    )
}

fn seal_pending_im(
    connection: &ImConnection,
    owner: &ImRoot<'_>,
    position: u64,
) -> Result<(), ChatEventLogError> {
    // Read one bounded body at a time. Sealing moves it out of this query.
    let mut statement = connection
        .prepare_cached(&format!(
            "SELECT body_key, pending FROM echo_agent_im_output
                  WHERE {IM_OWNER} AND pending IS NOT NULL AND qualification IS NOT NULL
                  ORDER BY qualification, body_key LIMIT 1"
        ))
        .map_err(im_output_storage_error)?;
    while let Some((key, payload)) = statement
        .query_row(&owner.params(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(im_output_storage_error)?
    {
        let body: PendingImBody =
            serde_json::from_str(&payload).map_err(im_output_storage_error)?;
        if body.public_phase.is_none() || body.public_position.is_none() {
            return Err(ChatEventLogError::Storage(
                "IM qualification is incomplete".into(),
            ));
        }
        seal_im_stage(connection, owner, &key, body, position)?;
    }
    discard_pending_im(connection, owner, false)
}

/// Called by the original chat writer in the same source event transaction.
pub(crate) fn commit_compact_im_output(
    connection: &ImConnection,
    scope: &ChatEventScope,
    generation: &JournalIdentity,
    envelope: &ChatEventEnvelope,
) -> Result<(), ChatEventLogError> {
    use crate::channel_delivery::ChannelDeliveryFact;
    use echo_agent::agent::{AgentEvent, AssistantPhase};
    if let ChatDriverEvent::ChannelDelivery(fact) = &envelope.payload
        && let ChannelDeliveryFact::ProjectionStarted { delivery_id, .. } = fact.as_ref()
    {
        if delivery_id != &format!("echo-projection:{}", envelope.root_turn_id) {
            return Err(ChatEventLogError::InvalidIdentity(
                "IM projection does not belong to its original turn".into(),
            ));
        }
        // Admission runs before the first model turn, which can create the
        // transcript row. In that case this owner is its initial epoch.
        let epoch = im_epoch(connection, scope.conversation_id())?;
        let epoch = match epoch {
            Some(epoch) => epoch,
            None => {
                let retired: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM echo_agent_conversation WHERE conversation_id = ?1)",
                    [scope.conversation_id()], |row| row.get(0),
                ).map_err(im_output_storage_error)?;
                if retired {
                    return Err(ChatEventLogError::NativeHistoryReadChanged);
                }
                1
            }
        };
        connection
            .execute(
                "INSERT INTO echo_agent_im_output (
                workspace_id, conversation_id, epoch, root_turn_id, generation, body_key,
                confirmed, pending
             ) VALUES (?1, ?2, ?3, ?4, ?5, '', 0, 'null')",
                im_params![
                    scope.workspace_id(),
                    scope.conversation_id(),
                    epoch,
                    envelope.root_turn_id,
                    generation.as_str()
                ],
            )
            .map_err(im_output_storage_error)?;
        return Ok(());
    }
    let root = match &envelope.payload {
        ChatDriverEvent::Agent(agent)
            if matches!(&agent.payload,
            AgentEvent::AssistantMessage { block } if matches!(
                block.phase, AssistantPhase::Unknown | AssistantPhase::Commentary | AssistantPhase::PartialAnswer
            )) || matches!(
                &agent.payload,
                AgentEvent::FinalAnswer(_) | AgentEvent::Cancelled | AgentEvent::Error { .. }
            ) =>
        {
            envelope.root_turn_id.as_str()
        }
        ChatDriverEvent::TurnStatus { status } if turn_status_is_terminal(status) => {
            &envelope.root_turn_id
        }
        ChatDriverEvent::InputLifecycle(fact) => match fact.as_ref() {
            ConversationInputFact::TurnSettled {
                attempt, outcome, ..
            } if !matches!(outcome, ConversationInputOutcome::Dropped) => &attempt.turn_id,
            _ => return Ok(()),
        },
        ChatDriverEvent::ChannelDelivery(fact)
            if matches!(fact.as_ref(), ChannelDeliveryFact::ProjectionSettled { .. }) =>
        {
            &envelope.root_turn_id
        }
        _ => return Ok(()),
    };
    let settling = matches!(&envelope.payload, ChatDriverEvent::ChannelDelivery(_));
    mutate_im_root(
        connection,
        scope,
        generation,
        root,
        settling,
        |owner, projection| {
            match &envelope.payload {
                ChatDriverEvent::Agent(event) => match &event.payload {
                    AgentEvent::AssistantMessage { block } => {
                        observe_im_stage(connection, owner, event, block, envelope.sequence)
                    }
                    AgentEvent::FinalAnswer(answer) if !answer.trim().is_empty() => {
                        seal_pending_im(connection, owner, envelope.sequence)?;
                        let key = im_final_body_key(event).map_err(im_output_storage_error)?;
                        // Keep the existing transport policy for oversized final text.
                        let body = if answer.len() <= CHANNEL_PUBLIC_MESSAGE_BYTES {
                            answer.as_str()
                        } else {
                            CHANNEL_OVERSIZE_MESSAGE
                        };
                        save_im_output(
                            connection,
                            owner,
                            &key,
                            None,
                            Some((envelope.sequence, envelope.sequence, true, body)),
                        )
                    }
                    AgentEvent::Cancelled | AgentEvent::Error { .. } => {
                        seal_pending_im(connection, owner, envelope.sequence)
                    }
                    _ => Ok(()),
                },
                ChatDriverEvent::TurnStatus { .. } => {
                    seal_pending_im(connection, owner, envelope.sequence)
                }
                ChatDriverEvent::InputLifecycle(fact) => {
                    match (fact.as_ref(), &projection.original_fact) {
                        (
                            ConversationInputFact::TurnSettled { attempt, .. },
                            ChannelDeliveryFact::ProjectionStarted {
                                input_identity: Some(input),
                                ..
                            },
                        ) if &attempt.identity == input => {
                            seal_pending_im(connection, owner, envelope.sequence)
                        }
                        _ => Ok(()),
                    }
                }
                ChatDriverEvent::ChannelDelivery(_) => discard_pending_im(connection, owner, true),
                _ => Ok(()),
            }
        },
    )
}

pub(crate) fn im_final_body_key(
    event: &echo_agent::agent::EventEnvelope,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&(
        "final",
        event.stream_id.as_str(),
        event.turn_id.as_str(),
        event.execution_id.as_ref().map(|id| id.as_str()),
    ))
}

type CompactOutputPage = ((u64, u64), CompactImOutput);

pub(crate) struct CompactImOutput {
    key: String,
    text: String,
    confirmed: bool,
}

impl CompactImOutput {
    pub(crate) fn into_parts(self) -> (String, String, bool) {
        (self.key, self.text, self.confirmed)
    }
}

impl ChannelEventOrigin {
    pub(crate) fn uses_compact_im_output(&self) -> Result<bool, ChatEventLogError> {
        let guard = lock_cached_stream(&self.0.cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        self.validate(authority)?;
        Ok(authority
            .journal
            .store
            .database()
            .uses_application_schema(&crate::state::transcript::TRANSCRIPT_FORMAT))
    }

    pub(crate) fn compact_im_after(&self) -> u64 {
        self.0.after
    }

    pub(crate) fn read_compact_im_output(
        &self,
        after: (u64, u64),
        through: u64,
    ) -> Result<Option<CompactOutputPage>, ChatEventLogError> {
        let guard = lock_cached_stream(&self.0.cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        self.validate(authority)?;
        let scope = chat_event_scope(&authority.workspace_id, &authority.conversation_id);
        read_business(authority.journal.store.database(), |connection| {
            if read_chat_generation(connection, &scope)?.as_ref() != Some(&self.0.generation) {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            let Some(epoch) = im_epoch(connection, scope.conversation_id())? else {
                return Ok(None);
            };
            let marker_present: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM echo_agent_im_output WHERE workspace_id = ?1
                 AND conversation_id = ?2 AND epoch = ?3 AND root_turn_id = ?4 AND generation = ?5 AND body_key = '')",
                im_params![scope.workspace_id(), scope.conversation_id(), epoch,
                    self.0.root, self.0.generation.as_str()],
                |row| row.get(0),
            ).map_err(im_output_storage_error)?;
            if !marker_present {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            let owner = ImRoot {
                workspace: scope.workspace_id(),
                conversation: scope.conversation_id(),
                epoch,
                root: &self.0.root,
                generation: self.0.generation.as_str(),
            };
            let position = echo_agent::sqlite::encode_sequence(after.0);
            let order = echo_agent::sqlite::encode_sequence(after.1);
            let through = echo_agent::sqlite::encode_sequence(through);
            let mut params = owner.params().to_vec();
            let position = position.as_slice();
            let order = order.as_slice();
            let through = through.as_slice();
            params.extend_from_slice(&[
                (":position", &position),
                (":order", &order),
                (":through", &through),
            ]);
            let selected = connection
                .query_row(
                    &format!(
                        "SELECT sealed_position, seal_order, body_key, body, confirmed
                    FROM echo_agent_im_output WHERE {IM_OWNER}
                    AND (sealed_position, seal_order) > (:position, :order)
                    AND sealed_position <= :through AND body <> ''
                    ORDER BY sealed_position, seal_order LIMIT 1"
                    ),
                    params.as_slice(),
                    |row| {
                        Ok((
                            row.get::<_, Vec<u8>>(0)?,
                            row.get::<_, Vec<u8>>(1)?,
                            CompactImOutput {
                                key: row.get(2)?,
                                text: row.get(3)?,
                                confirmed: row.get(4)?,
                            },
                        ))
                    },
                )
                .optional()
                .map_err(im_output_storage_error)?;
            selected
                .map(|(position, order, output)| {
                    Ok((
                        (
                            decode_sequence_bytes(&position)?,
                            decode_sequence_bytes(&order)?,
                        ),
                        output,
                    ))
                })
                .transpose()
        })
    }

    /// A real foreground receipt can arrive after the source watch drains.
    /// Use its original epoch and generation to seal any public partial body
    /// before selecting the final delivery batch.
    pub(crate) fn compact_im_head(&self) -> Result<u64, ChatEventLogError> {
        let guard = lock_cached_stream(&self.0.cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        self.validate(authority)?;
        authority
            .journal
            .store
            .latest_change_position(&authority.workspace_id, &authority.conversation_id)
    }

    pub(crate) fn seal_compact_im_terminal(&self) -> Result<u64, ChatEventLogError> {
        let guard = lock_cached_stream(&self.0.cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        self.validate(authority)?;
        let scope = chat_event_scope(&authority.workspace_id, &authority.conversation_id);
        write_business(authority.journal.store.database(), |connection| {
            if read_chat_generation(connection, &scope)?.as_ref() != Some(&self.0.generation) {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            let through = current_chat_position(connection, &scope)?;
            mutate_im_root(
                connection,
                &scope,
                &self.0.generation,
                &self.0.root,
                false,
                |owner, _| seal_pending_im(connection, owner, through),
            )?;
            Ok(through)
        })
    }
}
