impl ChatEventLog {
    /// Read one original input's current receipt without enumerating a provider
    /// inventory or materialising a stream/cache. Missing means this exact
    /// indexed row is absent; a malformed current row is never treated as new.
    #[cfg(any(feature = "channels", test))]
    pub(crate) async fn channel_input_by_id(
        self: &Arc<Self>,
        address: &ConversationInputAddress,
        input_id: &str,
    ) -> Result<Option<ConversationInputProjection>, ChatEventLogError> {
        if address.workspace_id.trim().is_empty()
            || address.conversation_id.trim().is_empty()
            || input_id.trim().is_empty()
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "current input lookup requires its complete original address and id".into(),
            ));
        }
        let log = self.clone();
        let address = address.clone();
        let input_id = input_id.to_string();
        channel_io(move || {
            let database = log.store.get()?.database();
            if database.workspace_id().is_some_and(|workspace| workspace != address.workspace_id) {
                return Err(ChatEventLogError::InvalidIdentity(
                    "current input lookup belongs to another original workspace database".into(),
                ));
            }
            read_business(database, |connection| {
                let scope = chat_event_scope(&address.workspace_id, &address.conversation_id);
                let Some(row) = read_control(connection, &scope, &input_id)? else {
                    return Ok(None);
                };
                if row.control_kind != CHAT_CONTROL_QUEUED_INPUT || row.revision == 0 {
                    return Err(ChatEventLogError::InvalidIdentity(
                        "selected current input row has another kind or invalid revision".into(),
                    ));
                }
                let pin: PersistedInputPin = serde_json::from_value(row.payload)
                    .map_err(|error| storage_error("decode selected original input", error))?;
                validate_input_pin_scope(&address.workspace_id, &address.conversation_id, &input_id, &pin)?;
                let receipt = &pin.projection.receipt;
                let target_invalid = pin.projection.task_target.as_ref().is_some_and(|target| {
                    target.run_id.trim().is_empty() || target.turn_id.trim().is_empty()
                        || target.identity != receipt.identity
                        || receipt.turn_id.as_ref().is_some_and(|turn| turn != &target.turn_id)
                });
                if input_current_status(receipt) != row.status || receipt.identity.revision == 0
                    || row.position != Some(pin.last_sequence) || pin.first_sequence == 0
                    || pin.first_sequence > pin.last_sequence
                    || receipt.attempt.is_some_and(|attempt| attempt == 0)
                    || receipt.attempt.is_some() != receipt.attempt_id.is_some()
                    || receipt.attempt.is_some() != receipt.turn_id.is_some()
                    || receipt.attempt_id.as_ref().is_some_and(|id| id.trim().is_empty())
                    || receipt.turn_id.as_ref().is_some_and(|id| id.trim().is_empty())
                    || row.turn_id.as_ref().is_some_and(|turn| receipt.turn_id.as_ref() != Some(turn))
                    || target_invalid
                {
                    return Err(ChatEventLogError::InvalidIdentity(
                        "selected input header/phase/attempt/target differs from its original current payload".into(),
                    ));
                }
                let payload = &pin.projection.payload;
                if payload.channel_binding.is_some() {
                    payload.validate_channel_digest(&address)
                        .map_err(|error| ChatEventLogError::InvalidIdentity(error.to_string()))?;
                } else {
                    let validated = ConversationInputPayload::new_with_mode(
                        payload.text.clone(), payload.attachments.clone(), payload.domain_plugin.clone(), payload.task_mode.clone(),
                    ).map_err(|error| ChatEventLogError::InvalidIdentity(error.to_string()))?;
                    if validated.payload_sha256 != payload.payload_sha256 {
                        return Err(ChatEventLogError::InvalidIdentity(
                            "selected original input payload digest is invalid".into(),
                        ));
                    }
                }
                let queue = read_control(connection, &scope, INPUT_QUEUE_CONTROL_ID)?
                    .ok_or_else(|| ChatEventLogError::Storage("current input has no original queue revision".into()))?;
                if queue.control_kind != CHAT_CONTROL_INPUT_QUEUE || queue.status != "current" || queue.revision == 0 {
                    return Err(ChatEventLogError::InvalidIdentity("selected input queue header has another identity".into()));
                }
                let queue: PersistedInputQueue = serde_json::from_value(queue.payload)
                    .map_err(|error| storage_error("decode original input queue revision", error))?;
                if queue.revision < pin.last_sequence {
                    return Err(ChatEventLogError::InvalidIdentity("original input queue revision precedes selected receipt".into()));
                }
                Ok(Some(normalized_conversation_input_projection(&pin.into_entry(), queue.revision)))
            })
        }).await.map_err(ChatEventLogError::Storage)?
    }

    fn current_channel_request(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        id: &str,
    ) -> Result<crate::channel_delivery::ChannelDeliveryFact, ChatEventLogError> {
        let row = self
            .store
            .get()?
            .conversation_control(workspace, conversation, id)?
            .ok_or_else(|| {
                ChatEventLogError::Storage("channel current request is missing".into())
            })?;
        if row.control_kind != CHAT_CONTROL_CHANNEL_DELIVERY {
            return Err(ChatEventLogError::InvalidIdentity(
                "channel request has another control kind".into(),
            ));
        }
        let stored: PersistedChannelDelivery =
            serde_json::from_value(row.payload).map_err(|error| {
                ChatEventLogError::Storage(format!("channel current request is invalid: {error}"))
            })?;
        if stored.root_turn_id != root || stored.fact.id() != id || stored.original_fact.id() != id
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "channel current request belongs to another owner".into(),
            ));
        }
        Ok(stored.original_fact)
    }

    #[cfg(all(test, feature = "channels"))]
    pub(crate) async fn observed_channel_input(
        self: &Arc<Self>,
        identity: ConversationInputIdentity,
    ) -> Result<ConversationInputProjection, ConversationInputError> {
        let log = self.clone();
        channel_io(move || {
            let stream = stream_id(
                &identity.address.workspace_id,
                Some(&identity.address.conversation_id),
                &identity.input_id,
            )?;
            let cached = log.stream_journal(&stream, false)?.ok_or_else(|| {
                ConversationInputError::StaleRevision {
                    input_id: identity.input_id.clone(),
                }
            })?;
            let mut guard = lock_cached_stream(&cached);
            let authority =
                guard
                    .as_mut()
                    .ok_or_else(|| ConversationInputError::StaleRevision {
                        input_id: identity.input_id.clone(),
                    })?;
            authority
                .pins
                .load_input_current(&authority.journal, &identity.input_id)?;
            let result = authority
                .pins
                .conversation_inputs
                .get(&identity.input_id)
                .filter(|entry| entry.projection.receipt.identity == identity)
                .map(|entry| {
                    normalized_conversation_input_projection(entry, authority.pins.queue_revision)
                })
                .ok_or_else(|| ConversationInputError::StaleRevision {
                    input_id: identity.input_id.clone(),
                });
            authority.pins.discard_terminal_inputs();
            result
        })
        .await
        .map_err(ConversationInputError::Validation)?
    }
    pub(crate) fn channel_delivery_is_next(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        id: &str,
        origin: Option<&ChannelEventOrigin>,
    ) -> Result<bool, ChatEventLogError> {
        use crate::channel_delivery::ChannelDeliveryPhase as Phase;
        let stream = stream_id(workspace, Some(conversation), root)?;
        let cached = match origin {
            Some(origin) => origin.0.cached.clone(),
            None => self
                .stream_journal(&stream, false)?
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?,
        };
        let mut guard = lock_cached_stream(&cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        authority.journal.refresh()?;
        if authority.pins.cursor != authority.journal.last_sequence() {
            authority.pins = RetentionPins::recover(&authority.journal)?;
        }

        if let Some(origin) = origin {
            origin.validate(authority)?;
        }
        let states = &authority.pins.channel_deliveries;
        let namespace = states
            .get(&format!("echo-projection:{root}"))
            .and_then(|state| state.namespace.as_ref());
        let same_namespace = |candidate: &crate::channel_delivery::ChannelDeliveryState| {
            states
                .get(&format!("echo-projection:{}", candidate.root))
                .and_then(|state| state.namespace.as_ref())
                == namespace
        };

        let open: HashSet<_> = states
            .values()
            .filter(|state| same_namespace(state))
            .filter(|state| {
                matches!(
                    state.phase,
                    Phase::Projecting | Phase::Prepared | Phase::Started
                )
            })
            .map(|state| state.root.as_str())
            .collect();
        let oldest = states
            .values()
            .filter(|state| open.contains(state.root.as_str()))
            .min_by_key(|state| state.sequence)
            .map(|state| state.root.as_str());
        let next = states
            .iter()
            .filter(|(_, state)| same_namespace(state))
            .filter(|(candidate_id, state)| {
                state.phase == Phase::Prepared
                    || (candidate_id.as_str() == id && state.phase == Phase::Started)
            })
            .filter(|(_, state)| state.is_hitl || Some(state.root.as_str()) == oldest)
            .min_by_key(|(_, state)| (!state.is_hitl, state.sequence));
        Ok(next.is_some_and(|(next, state)| next == id && state.root == root))
    }
    /// Explicit user Stop seals projection and withdraws only effects not yet started.
    pub(crate) fn suppress_pending_channel_output(
        &self,
        workspace: &str,
        conversation: &str,
        root: Option<&str>,
        origin: &ChannelEventOrigin,
    ) -> Result<(), ChatEventLogError> {
        use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase as Phase};
        let stream = stream_id(
            workspace,
            Some(conversation),
            root.unwrap_or("channel-stop"),
        )?;
        if stream != origin.0.stream {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let mut guard = lock_cached_stream(&origin.0.cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        origin.validate(authority)?;
        let facts: Vec<_> = authority
            .pins
            .channel_deliveries
            .iter()
            .filter(|(_, state)| root.is_none_or(|root| state.root == root))
            .filter_map(|(id, state)| match state.phase {
                Phase::Prepared => Some((
                    state.root.clone(),
                    Fact::Suppressed {
                        delivery_id: id.clone(),
                    },
                )),
                Phase::Projecting => Some((
                    state.root.clone(),
                    Fact::ProjectionSettled {
                        delivery_id: id.clone(),
                    },
                )),
                _ => None,
            })
            .collect();
        for (root, fact) in facts {
            self.append_locked(
                authority,
                &stream,
                workspace,
                Some(conversation),
                &root,
                root.clone(),
                root.clone(),
                ChatDriverEvent::ChannelDelivery(Box::new(fact)),
            )?;
        }
        authority
            .journal
            .sync_data()
            .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
        Ok(())
    }
    pub(crate) fn channel_output_owner_matches(
        &self,
        identity: &crate::conversation_input::ConversationInputIdentity,
        root: &str,
    ) -> Result<bool, ChatEventLogError> {
        let stream = stream_id(
            &identity.address.workspace_id,
            Some(&identity.address.conversation_id),
            root,
        )?;
        let Some(cached) = self.stream_journal(&stream, false)? else {
            return Ok(false);
        };
        let mut guard = lock_cached_stream(&cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        authority.journal.refresh()?;
        if authority.pins.cursor != authority.journal.last_sequence() {
            authority.pins = RetentionPins::recover(&authority.journal)?;
        }

        authority
            .pins
            .load_channel_current(&authority.journal, &format!("echo-projection:{root}"))?;
        let Some(state) = authority
            .pins
            .channel_deliveries
            .get(&format!("echo-projection:{root}"))
        else {
            return Ok(false);
        };
        let _ = state;
        let original = self.current_channel_request(
            &identity.address.workspace_id,
            &identity.address.conversation_id,
            root,
            &format!("echo-projection:{root}"),
        )?;
        let matches = matches!(original,crate::channel_delivery::ChannelDeliveryFact::ProjectionStarted{input_identity:Some(owner),..}if &owner==identity);
        authority.pins.discard_terminal_channels();
        Ok(matches)
    }

    pub(crate) fn channel_projection_after(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
    ) -> Result<Option<u64>, ChatEventLogError> {
        use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase as Phase};
        let stream = stream_id(workspace, Some(conversation), root)?;
        let Some(cached) = self.stream_journal(&stream, false)? else {
            return Ok(None);
        };
        let mut guard = lock_cached_stream(&cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        authority.journal.refresh()?;
        if authority.pins.cursor != authority.journal.last_sequence() {
            authority.pins = RetentionPins::recover(&authority.journal)?;
        }

        let id = format!("echo-projection:{root}");
        authority
            .pins
            .load_channel_current(&authority.journal, &id)?;
        let Some(state) = authority
            .pins
            .channel_deliveries
            .get(&id)
            .filter(|state| state.phase == Phase::Projecting)
        else {
            return Ok(None);
        };
        let _ = state;
        match self.current_channel_request(workspace, conversation, root, &id)? {
            Fact::ProjectionStarted { source_after, .. } => Ok(Some(source_after)),
            _ => Err(ChatEventLogError::InvalidEvent(
                "IM projection origin missing".into(),
            )),
        }
    }

    pub(crate) fn channel_delivery_debt(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
    ) -> Result<bool, ChatEventLogError> {
        let stream = stream_id(workspace, Some(conversation), root)?;
        let Some(cached) = self.stream_journal(&stream, false)? else {
            return Ok(false);
        };
        let guard = lock_cached_stream(&cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        Ok(authority.pins.channel_deliveries.values().any(|state| {
            state.root == root
                && matches!(
                    state.phase,
                    crate::channel_delivery::ChannelDeliveryPhase::Prepared
                        | crate::channel_delivery::ChannelDeliveryPhase::Started
                        | crate::channel_delivery::ChannelDeliveryPhase::Projecting
                )
        }))
    }

    #[cfg(test)]
    pub(crate) fn recover_channel_delivery_attempts(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
    ) -> Result<(), ChatEventLogError> {
        self.recover_channel_delivery_attempts_at(workspace, conversation, root, None)
    }
    pub(crate) fn recover_channel_delivery_attempts_at(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        origin: Option<&ChannelEventOrigin>,
    ) -> Result<(), ChatEventLogError> {
        use crate::channel_delivery::{ChannelDeliveryFact, ChannelDeliveryPhase};
        let stream = stream_id(workspace, Some(conversation), root)?;
        let cached = match origin {
            Some(origin) => origin.0.cached.clone(),
            None => match self.stream_journal(&stream, false)? {
                Some(cached) => cached,
                None => return Ok(()),
            },
        };
        let ids: Vec<_> = {
            let mut guard = lock_cached_stream(&cached);
            let authority = guard
                .as_mut()
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
            authority.journal.refresh()?;
            if authority.pins.cursor != authority.journal.last_sequence() {
                authority.pins = RetentionPins::recover(&authority.journal)?;
            }

            if let Some(origin) = origin {
                origin.validate(authority)?;
            }
            authority
                .pins
                .channel_deliveries
                .iter()
                .filter(|(_, state)| {
                    state.root == root && state.phase == ChannelDeliveryPhase::Started
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        for delivery_id in ids {
            self.record_channel_delivery_at(
                workspace,
                conversation,
                root,
                ChannelDeliveryFact::Unknown { delivery_id },
                origin,
            )?;
        }
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn next_channel_delivery(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
    ) -> Result<Option<crate::channel_delivery::ChannelDeliveryFact>, ChatEventLogError> {
        self.next_channel_delivery_at(workspace, conversation, root, None)
    }
    pub(crate) fn next_channel_delivery_at(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        origin: Option<&ChannelEventOrigin>,
    ) -> Result<Option<crate::channel_delivery::ChannelDeliveryFact>, ChatEventLogError> {
        let stream = stream_id(workspace, Some(conversation), root)?;
        let cached = match origin {
            Some(origin) => origin.0.cached.clone(),
            None => match self.stream_journal(&stream, false)? {
                Some(cached) => cached,
                None => return Ok(None),
            },
        };
        let mut guard = lock_cached_stream(&cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        authority.journal.refresh()?;
        if authority.pins.cursor != authority.journal.last_sequence() {
            authority.pins = RetentionPins::recover(&authority.journal)?;
        }

        if let Some(origin) = origin {
            origin.validate(authority)?;
            if origin.0.stream != stream || origin.0.root != root {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
        }
        let next = authority
            .pins
            .channel_deliveries
            .values()
            .filter(|state| {
                state.root == root
                    && state.phase == crate::channel_delivery::ChannelDeliveryPhase::Prepared
            })
            .min_by_key(|state| (!state.is_hitl, state.sequence));
        let Some(next) = next else {
            return Ok(None);
        };
        let id = authority
            .pins
            .channel_deliveries
            .iter()
            .find_map(|(id, state)| std::ptr::eq(state, next).then_some(id))
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let original = self.current_channel_request(workspace, conversation, root, id)?;
        if matches!(
            original,
            crate::channel_delivery::ChannelDeliveryFact::Prepared { .. }
        ) {
            Ok(Some(original))
        } else {
            Err(ChatEventLogError::InvalidEvent(
                "IM prepared current request is missing".into(),
            ))
        }
    }

    #[cfg(test)]
    pub(crate) fn channel_delivery_phase(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        id: &str,
    ) -> Result<Option<crate::channel_delivery::ChannelDeliveryPhase>, ChatEventLogError> {
        self.channel_delivery_phase_at(workspace, conversation, root, id, None)
    }
    pub(crate) fn channel_delivery_phase_at(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        id: &str,
        origin: Option<&ChannelEventOrigin>,
    ) -> Result<Option<crate::channel_delivery::ChannelDeliveryPhase>, ChatEventLogError> {
        let stream = stream_id(workspace, Some(conversation), root)?;
        let cached = match origin {
            Some(origin) => origin.0.cached.clone(),
            None => match self.stream_journal(&stream, false)? {
                Some(cached) => cached,
                None => return Ok(None),
            },
        };
        let mut guard = lock_cached_stream(&cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        authority.journal.refresh()?;
        if authority.pins.cursor != authority.journal.last_sequence() {
            authority.pins = RetentionPins::recover(&authority.journal)?;
        }

        if let Some(origin) = origin {
            origin.validate(authority)?;
            if origin.0.stream != stream || origin.0.root != root {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
        }
        authority
            .pins
            .load_channel_current(&authority.journal, id)?;
        let state = authority.pins.channel_deliveries.get(id);
        if state.is_some_and(|state| state.root != root) {
            return Err(ChatEventLogError::InvalidIdentity(
                "IM delivery belongs to another turn".into(),
            ));
        }
        let phase = state.map(|state| state.phase);
        authority.pins.discard_terminal_channels();
        Ok(phase)
    }

    #[cfg(test)]
    pub(crate) fn record_channel_delivery(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        fact: crate::channel_delivery::ChannelDeliveryFact,
    ) -> Result<(), ChatEventLogError> {
        self.record_channel_delivery_at(workspace, conversation, root, fact, None)
    }
    pub(crate) fn record_channel_delivery_at(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        fact: crate::channel_delivery::ChannelDeliveryFact,
        origin: Option<&ChannelEventOrigin>,
    ) -> Result<(), ChatEventLogError> {
        use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase as Phase};
        if fact.id().trim().is_empty() {
            return Err(ChatEventLogError::InvalidIdentity(
                "empty IM delivery identity".into(),
            ));
        }
        let stream = stream_id(workspace, Some(conversation), root)?;
        let write_gate = self.conversation_write_gate(&stream)?;
        let _write = write_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cached = match origin {
            Some(origin) => origin.0.cached.clone(),
            None => self
                .stream_journal(&stream, true)?
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?,
        };
        let mut guard = lock_cached_stream(&cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        if let Some(origin) = origin {
            origin.validate(authority)?;
            if origin.0.stream != stream || origin.0.root != root {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
        }
        self.recover_authority_pins(authority)?;
        authority
            .pins
            .load_channel_current(&authority.journal, fact.id())?;
        let result = (|| {
            let previous = authority.pins.channel_deliveries.get(fact.id()).cloned();
            if matches!(&fact, Fact::ProjectionSettled { .. })
                && previous
                    .as_ref()
                    .is_some_and(|state| state.phase == Phase::Projected)
            {
                return Ok(());
            }
            if previous.as_ref().is_some_and(|state| state.root != root) {
                return Err(ChatEventLogError::InvalidIdentity(
                    "IM delivery owner mismatch".into(),
                ));
            }
            if matches!(
                &fact,
                Fact::Prepared { .. } | Fact::ProjectionStarted { .. }
            ) && let Some(previous) = previous.as_ref()
            {
                let _ = previous;
                return if self.current_channel_request(workspace, conversation, root, fact.id())?
                    == fact
                {
                    Ok(())
                } else {
                    Err(ChatEventLogError::InvalidEvent(
                        "conflicting IM delivery payload".into(),
                    ))
                };
            }

            let valid = match &fact {
                Fact::ProjectionStarted { .. } => previous.is_none(),
                Fact::ProjectionSettled { .. } => previous
                    .as_ref()
                    .is_some_and(|state| state.phase == Phase::Projecting),
                Fact::Prepared {
                    text, destination, ..
                } => previous.is_none() && !text.is_empty() && !destination.is_empty(),
                Fact::Started { .. } | Fact::Suppressed { .. } => previous
                    .as_ref()
                    .is_some_and(|state| state.phase == Phase::Prepared),
                Fact::Accepted { .. }
                | Fact::Rejected { .. }
                | Fact::Unknown { .. }
                | Fact::SuppressedBeforeSend { .. }
                | Fact::DeferredBeforeSend { .. } => previous
                    .as_ref()
                    .is_some_and(|state| state.phase == Phase::Started),
            };
            if !valid {
                return Err(ChatEventLogError::InvalidEvent(
                    "invalid IM delivery transition".into(),
                ));
            }
            self.append_locked(
                authority,
                &stream,
                workspace,
                Some(conversation),
                root,
                root.into(),
                root.into(),
                ChatDriverEvent::ChannelDelivery(Box::new(fact)),
            )?;
            // 网络 admission 之前必须有原物理 barrier，不能把 degraded append 当作许可。
            authority
                .journal
                .sync_data()
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
            Ok(())
        })();
        authority.pins.discard_terminal_channels();
        result
    }
}

#[cfg(test)]
mod channel_input_point_tests {
    use super::*;
    use crate::conversation_input::{
        ChannelExecutionIntent, ChannelInputBinding, FrozenChannelContext,
    };

    fn input_address(workspace: &str, conversation: &str) -> ConversationInputAddress {
        ConversationInputAddress {
            workspace_id: workspace.into(),
            conversation_id: conversation.into(),
        }
    }

    fn channel_payload(
        address: &ConversationInputAddress,
    ) -> Result<ConversationInputPayload, ConversationInputError> {
        ConversationInputPayload::new_for_channel(
            address,
            "original provider text\n🙂".into(),
            Vec::new(),
            Some("original-domain".into()),
            ChannelInputBinding {
                version: 1,
                channel_id: "weixin".into(),
                account_id: "original-account".into(),
                credential_generation: "original-credentials".into(),
                peer_id: "original-peer".into(),
                provider_message_id: "original-message".into(),
                workspace_generation: "original-workspace-generation".into(),
                context: FrozenChannelContext::Absent,
                execution: ChannelExecutionIntent::Chat,
            },
        )
    }

    #[tokio::test]
    async fn point_input_reads_one_original_row_after_prune_and_cold_with_100k_unrelated_terminals()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let retention = ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 1,
            max_replay_events: 1,
        };
        let log = Arc::new(ChatEventLog::open(directory.path(), retention)?);
        let address = input_address("workspace", "conversation");
        let payload = channel_payload(&address)?;
        let admitted = log
            .submit_conversation_input(address.clone(), "original-input".into(), payload.clone())
            .await?;
        let terminal = log.cancel_conversation_input(admitted.identity).await?;
        for _ in 0..4 {
            log.append(
                "workspace",
                Some("conversation"),
                "noise",
                ChatDriverEvent::TurnStatus {
                    status: "running".into(),
                },
            )?;
        }
        let database = log.sqlite_database()?;
        write_business(&database, |connection| {
            let body = echo_agent::sqlite::put_json(
                connection,
                echo_agent::sqlite::CODEC_JSON,
                &serde_json::json!({"unrelated":"deliberately not a typed input"}),
            )?;
            let count=connection.execute("WITH RECURSIVE seq(n) AS(VALUES(0) UNION ALL SELECT n+1 FROM seq WHERE n+1<100000)
                INSERT INTO echo_agent_chat_control(workspace_id,conversation_id,control_id,turn_id,control_kind,status,revision,position,payload_content_id)
                SELECT 'workspace','conversation',printf('settled-input-%06d',n),NULL,'queued_input','turn_settled_drained',?1,NULL,?2 FROM seq",
                echo_agent::sqlite::rusqlite::params![echo_agent::sqlite::encode_sequence(1).to_vec(),body])
                .map_err(|error|storage_error("create unrelated settled input fixtures",error))?;
            assert_eq!(count, 100000);
            Ok(())
        })?;
        assert_eq!(
            log.replay("workspace", Some("conversation"), "noise", 0)?
                .events
                .len(),
            1
        );
        drop(database);
        drop(log);
        let cold = Arc::new(ChatEventLog::open(directory.path(), retention)?);
        assert!(cold.streams.is_empty());
        let current = cold
            .channel_input_by_id(&address, "original-input")
            .await?
            .expect("exact current terminal survives pruning");
        assert_eq!(current.receipt.identity, terminal.identity);
        assert_eq!(current.receipt.phase, ConversationInputPhase::Cancelled);
        assert_eq!(current.receipt.queue_revision, terminal.queue_revision);
        assert_eq!(
            serde_json::to_value(current.payload)?,
            serde_json::to_value(payload)?
        );
        assert!(
            cold.streams.is_empty(),
            "point lookup must not load active recovery authorities or parse unrelated terminals"
        );
        assert!(
            cold.channel_input_by_id(&address, "missing-input")
                .await?
                .is_none()
        );
        assert!(
            cold.channel_input_by_id(
                &input_address("foreign-workspace", "conversation"),
                "original-input"
            )
            .await?
            .is_none()
        );
        assert!(
            cold.channel_input_by_id(
                &input_address("workspace", "foreign-conversation"),
                "original-input"
            )
            .await?
            .is_none()
        );
        assert!(
            cold.channel_input_by_id(&address, "settled-input-000000")
                .await
                .is_err(),
            "a selected corrupt terminal cannot be treated as missing"
        );
        let before = cold
            .store
            .get()?
            .latest_change_position("workspace", "conversation")?;
        assert!(
            cold.channel_input_by_id(&input_address("absent", "absent"), "never-created")
                .await?
                .is_none()
        );
        assert!(!cold.store.get()?.scope_exists("absent", "absent")?);
        assert_eq!(
            cold.store
                .get()?
                .latest_change_position("workspace", "conversation")?,
            before
        );
        Ok(())
    }

    #[tokio::test]
    async fn point_input_keeps_attempt_target_and_rejects_foreign_identity_digest_and_headers()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(directory.path(), Default::default())?);
        let address = input_address("workspace", "conversation");
        let original = log
            .submit_conversation_input(
                address.clone(),
                "selected".into(),
                channel_payload(&address)?,
            )
            .await?;
        let started = log
            .start_selected_conversation_input(
                original.identity,
                original.queue_revision,
                "actual-turn".into(),
            )
            .await?;
        let attempt = conversation_input_attempt_from_receipt(&started.receipt)
            .expect("actual original attempt");
        log.append_conversation_input_fact(ConversationInputFact::TaskRunTargetBound {
            attempt: attempt.clone(),
            run_id: "original-task-run".into(),
            bound_at_ms: echo_agent::utils::time::now_millis(),
        })
        .await?;
        let current = log
            .channel_input_by_id(&address, "selected")
            .await?
            .expect("actual original current attempt");
        assert_eq!(current.receipt.identity, attempt.identity);
        assert_eq!(current.receipt.attempt, Some(attempt.attempt));
        assert_eq!(
            current.receipt.attempt_id.as_deref(),
            Some(attempt.attempt_id.as_str())
        );
        assert_eq!(current.receipt.turn_id.as_deref(), Some("actual-turn"));
        let target = current.task_target.expect("original TaskRun target");
        assert_eq!(target.run_id, "original-task-run");
        assert_eq!(target.turn_id, "actual-turn");
        assert_eq!(target.identity, attempt.identity);
        let store = log.store.get()?;
        let scope = chat_event_scope("workspace", "conversation");
        let original_row = store
            .conversation_control("workspace", "conversation", "selected")?
            .expect("source control");
        let queue = store
            .conversation_control("workspace", "conversation", INPUT_QUEUE_CONTROL_ID)?
            .expect("source queue");
        for mutation in [
            "scope", "id", "digest", "binding", "phase", "kind", "target", "attempt",
        ] {
            let mut payload = original_row.payload.clone();
            let mut kind = original_row.control_kind.as_str();
            match mutation {
                "scope" => {
                    payload["projection"]["receipt"]["identity"]["address"]["workspace_id"] =
                        serde_json::json!("foreign")
                }
                "id" => {
                    payload["projection"]["receipt"]["identity"]["input_id"] =
                        serde_json::json!("foreign-id")
                }
                "digest" => {
                    payload["projection"]["payload"]["text"] =
                        serde_json::json!("changed body with original SHA")
                }
                "binding" => {
                    payload["projection"]["payload"]["channel_binding"]["credential_generation"] =
                        serde_json::json!("foreign-credentials")
                }
                "phase" => {
                    payload["projection"]["receipt"]["phase"] = serde_json::json!("cancelled")
                }
                "kind" => kind = CHAT_CONTROL_HITL,
                "target" => {
                    payload["projection"]["task_target"]["identity"]["revision"] =
                        serde_json::json!(99)
                }
                "attempt" => {
                    payload["projection"]["receipt"]["attempt_id"] = serde_json::Value::Null
                }
                _ => unreachable!(),
            }
            store.set_control(
                &scope,
                ChatControlWrite {
                    control_id: "selected",
                    turn_id: original_row.turn_id.as_deref(),
                    control_kind: kind,
                    status: &original_row.status,
                    payload,
                    position: original_row.position,
                    expected_revision: None,
                },
            )?;
            assert!(
                log.channel_input_by_id(&address, "selected").await.is_err(),
                "selected corruption must be a real failure: {mutation}"
            );
        }
        store.set_control(
            &scope,
            ChatControlWrite {
                control_id: "selected",
                turn_id: original_row.turn_id.as_deref(),
                control_kind: &original_row.control_kind,
                status: &original_row.status,
                payload: original_row.payload,
                position: original_row.position,
                expected_revision: None,
            },
        )?;
        let mut bad_queue = queue.payload.clone();
        bad_queue["revision"] = serde_json::json!(0);
        store.set_control(
            &scope,
            ChatControlWrite {
                control_id: INPUT_QUEUE_CONTROL_ID,
                turn_id: None,
                control_kind: CHAT_CONTROL_INPUT_QUEUE,
                status: "current",
                payload: bad_queue,
                position: queue.position,
                expected_revision: None,
            },
        )?;
        assert!(
            log.channel_input_by_id(&address, "selected").await.is_err(),
            "queue revision corruption is not an empty projection"
        );
        Ok(())
    }
}

#[cfg(test)]
mod channel_delivery_tests {
    use super::*;
    use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase as Phase};

    #[test]
    fn current_channel_request_survives_prune_and_unknown_never_replays() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let retention = ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 1,
            max_replay_events: 2,
        };
        let log = ChatEventLog::open(temp.path(), retention)?;
        let request = prepared("retained-request", "原投递🙂", false);
        log.record_channel_delivery("workspace", "conversation", "root", request.clone())?;
        for _ in 0..12 {
            log.append(
                "workspace",
                Some("conversation"),
                "noise",
                ChatDriverEvent::TurnStatus {
                    status: "completed".into(),
                },
            )?;
        }
        assert!(
            log.store
                .get()?
                .earliest_change_position("workspace", "conversation")?
                .is_some_and(|floor| floor > 1)
        );
        drop(log);
        let log = ChatEventLog::open(temp.path(), retention)?;
        assert_eq!(
            log.next_channel_delivery("workspace", "conversation", "root")?,
            Some(request.clone())
        );
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Started {
                delivery_id: "retained-request".into(),
            },
        )?;
        log.recover_channel_delivery_attempts("workspace", "conversation", "root")?;
        assert_eq!(
            log.channel_delivery_phase("workspace", "conversation", "root", "retained-request")?,
            Some(Phase::Unknown)
        );
        log.record_channel_delivery("workspace", "conversation", "root", request)?;
        assert!(
            log.next_channel_delivery("workspace", "conversation", "root")?
                .is_none(),
            "same prepared identity after ACK loss cannot resend an unknown external effect"
        );
        Ok(())
    }

    #[test]
    fn live_and_cold_admission_preserve_original_fifo_and_hitl_class_through_started()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())?;
        for (id, hitl) in [("body", false), ("question", true), ("terminal", false)] {
            log.record_channel_delivery(
                "workspace",
                "conversation",
                "root",
                prepared(id, id, hitl),
            )?;
        }
        assert!(log.channel_delivery_is_next(
            "workspace",
            "conversation",
            "root",
            "question",
            None
        )?);
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Started {
                delivery_id: "question".into(),
            },
        )?;
        assert!(
            log.channel_delivery_is_next("workspace", "conversation", "root", "question", None)?,
            "starting HITL must retain its original priority at physical network admission"
        );
        let cold = ChatEventLog::from_database(log.store.get()?.database().clone())?;
        assert!(cold.channel_delivery_is_next(
            "workspace",
            "conversation",
            "root",
            "question",
            None
        )?);
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Accepted {
                delivery_id: "question".into(),
            },
        )?;
        assert!(log.channel_delivery_is_next("workspace", "conversation", "root", "body", None)?);
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Started {
                delivery_id: "body".into(),
            },
        )?;
        assert!(
            log.channel_delivery_is_next("workspace", "conversation", "root", "body", None)?,
            "the Started fact cannot move the already-selected body behind a later Prepared terminal"
        );
        assert!(cold.channel_delivery_is_next(
            "workspace",
            "conversation",
            "root",
            "body",
            None
        )?);
        let stream = stream_id("workspace", Some("conversation"), "root")?;
        for owner in [&log, &cold] {
            let cached = owner
                .stream_journal(&stream, false)?
                .ok_or_else(|| anyhow::anyhow!("scope missing"))?;
            let guard = lock_cached_stream(&cached);
            let state = guard
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("authority missing"))?
                .pins
                .channel_deliveries
                .get("body")
                .ok_or_else(|| anyhow::anyhow!("body missing"))?;
            assert_eq!(state.sequence, 1);
            assert!(!state.is_hitl);
        }
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Unknown {
                delivery_id: "body".into(),
            },
        )?;
        assert_eq!(
            cold.channel_delivery_phase("workspace", "conversation", "root", "body")?,
            Some(Phase::Unknown)
        );
        assert!(
            !cold.channel_delivery_is_next("workspace", "conversation", "root", "body", None)?,
            "unknown physical effect never becomes a new admissible send"
        );
        Ok(())
    }

    fn prepared(id: &str, text: &str, is_hitl: bool) -> Fact {
        Fact::Prepared {
            delivery_id: id.into(),
            text: text.into(),
            destination: "frozen-peer".into(),
            is_hitl,
        }
    }

    #[test]
    fn reopen_keeps_started_unknown_and_never_skips_earlier_body_for_hitl() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("journal");
        {
            let log = ChatEventLog::open(&path, ChatEventRetention::default())?;
            log.record_channel_delivery(
                "workspace",
                "conversation",
                "root",
                prepared("first", "first body", false),
            )?;
            log.record_channel_delivery(
                "workspace",
                "conversation",
                "root",
                prepared("second", "second body", false),
            )?;
            log.record_channel_delivery(
                "workspace",
                "conversation",
                "root",
                prepared("question", "ask user", true),
            )?;
            log.record_channel_delivery(
                "workspace",
                "conversation",
                "root",
                Fact::Started {
                    delivery_id: "second".into(),
                },
            )?;
        }
        let log = ChatEventLog::open(&path, ChatEventRetention::default())?;
        log.recover_channel_delivery_attempts("workspace", "conversation", "root")?;
        assert_eq!(
            log.channel_delivery_phase("workspace", "conversation", "root", "second")?,
            Some(Phase::Unknown)
        );
        assert_eq!(
            log.next_channel_delivery("workspace", "conversation", "root")?,
            Some(prepared("question", "ask user", true))
        );
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Suppressed {
                delivery_id: "question".into(),
            },
        )?;
        assert_eq!(
            log.next_channel_delivery("workspace", "conversation", "root")?,
            Some(prepared("first", "first body", false))
        );
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Started {
                delivery_id: "first".into(),
            },
        )?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Accepted {
                delivery_id: "first".into(),
            },
        )?;
        assert!(
            log.next_channel_delivery("workspace", "conversation", "root")?
                .is_none()
        );
        assert!(!log.channel_delivery_debt("workspace", "conversation", "root")?);
        Ok(())
    }

    #[test]
    fn prepared_identity_is_exact_and_backend_facts_cannot_bypass_owner() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())?;
        let first = prepared("stable", "原始正文🙂", false);
        log.record_channel_delivery("workspace", "conversation", "root", first.clone())?;
        log.record_channel_delivery("workspace", "conversation", "root", first.clone())?;
        assert!(
            log.record_channel_delivery(
                "workspace",
                "conversation",
                "root",
                prepared("stable", "changed", false)
            )
            .is_err()
        );
        assert!(
            log.record_channel_delivery("workspace", "conversation", "other-root", first)
                .is_err()
        );
        assert!(
            log.append(
                "workspace",
                Some("conversation"),
                "root",
                ChatDriverEvent::ChannelDelivery(Box::new(Fact::Accepted {
                    delivery_id: "stable".into()
                }))
            )
            .is_err()
        );
        assert_eq!(
            log.channel_delivery_phase("workspace", "conversation", "root", "stable")?,
            Some(Phase::Prepared)
        );
        assert!(
            log.record_channel_delivery(
                "workspace",
                "conversation",
                "root",
                Fact::Accepted {
                    delivery_id: "stable".into()
                }
            )
            .is_err()
        );
        Ok(())
    }
}

#[cfg(test)]
mod channel_delivery_boundary_tests {
    use super::*;
    use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase as Phase};
    fn marker(root: &str) -> Fact {
        Fact::ProjectionStarted {
            delivery_id: format!("echo-projection:{root}"),
            source_after: 0,
            input_identity: None,
            source_epoch: None,
        }
    }
    fn body(id: &str, hitl: bool) -> Fact {
        Fact::Prepared {
            delivery_id: id.into(),
            text: format!("public-{id}"),
            destination: "peer".into(),
            is_hitl: hitl,
        }
    }

    #[test]
    fn durable_order_survives_missing_ram_owner_and_hitl_preempts_unstarted_body()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(temp.path(), Default::default())?;
        log.record_channel_delivery("workspace", "conversation", "first", marker("first"))?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "first",
            body("first-body", false),
        )?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "first",
            Fact::ProjectionSettled {
                delivery_id: "echo-projection:first".into(),
            },
        )?;
        log.record_channel_delivery("workspace", "conversation", "second", marker("second"))?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "second",
            body("second-body", false),
        )?;
        assert!(!log.channel_delivery_is_next(
            "workspace",
            "conversation",
            "second",
            "second-body",
            None
        )?);
        assert!(log.channel_delivery_is_next(
            "workspace",
            "conversation",
            "first",
            "first-body",
            None
        )?);
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "first",
            Fact::Started {
                delivery_id: "first-body".into(),
            },
        )?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "second",
            body("question", true),
        )?;
        assert!(
            !log.channel_delivery_is_next(
                "workspace",
                "conversation",
                "first",
                "first-body",
                None
            )?,
            "selected body must yield before HTTP to a newly prepared question"
        );
        assert!(log.channel_delivery_is_next(
            "workspace",
            "conversation",
            "second",
            "question",
            None
        )?);
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "second",
            Fact::Started {
                delivery_id: "question".into(),
            },
        )?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "second",
            Fact::SuppressedBeforeSend {
                delivery_id: "question".into(),
            },
        )?;
        assert_eq!(
            log.channel_delivery_phase("workspace", "conversation", "second", "question")?,
            Some(Phase::Suppressed)
        );
        assert!(log.channel_delivery_is_next(
            "workspace",
            "conversation",
            "first",
            "first-body",
            None
        )?);
        Ok(())
    }

    #[test]
    fn deleted_origin_cannot_recreate_or_write_a_replacement_namespace() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(temp.path(), Default::default())?;
        let reader = log.channel_reader("workspace", Some("conversation"), "first")?;
        let origin = reader.origin()?;
        drop(reader);
        log.remove_conversation("workspace", "conversation")?;
        assert!(
            log.replay("workspace", Some("conversation"), "first", 0)?
                .events
                .is_empty(),
            "removed conversation still serves its change rows"
        );
        assert!(
            log.record_channel_delivery_at(
                "workspace",
                "conversation",
                "first",
                body("old", false),
                Some(&origin)
            )
            .is_err()
        );
        log.append(
            "workspace",
            Some("conversation"),
            "replacement",
            ChatDriverEvent::TurnStatus {
                status: "running".into(),
            },
        )?;
        assert!(
            log.record_channel_delivery_at(
                "workspace",
                "conversation",
                "first",
                body("old", false),
                Some(&origin)
            )
            .is_err()
        );
        assert!(
            log.next_channel_delivery("workspace", "conversation", "first")?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn explicit_stop_seals_projection_and_preserves_started_uncertainty_and_raw_facts()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(temp.path(), Default::default())?;
        log.record_channel_delivery("workspace", "conversation", "first", marker("first"))?;
        for id in ["inflight", "waiting"] {
            log.record_channel_delivery("workspace", "conversation", "first", body(id, false))?;
        }
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "first",
            Fact::Started {
                delivery_id: "inflight".into(),
            },
        )?;
        let origin = log.channel_existing_origin("workspace", "conversation", "first")?;
        log.suppress_pending_channel_output("workspace", "conversation", Some("first"), &origin)?;
        assert_eq!(
            log.channel_delivery_phase("workspace", "conversation", "first", "waiting")?,
            Some(Phase::Suppressed)
        );
        assert_eq!(
            log.channel_delivery_phase("workspace", "conversation", "first", "inflight")?,
            Some(Phase::Started)
        );
        assert!(
            log.channel_projection_after("workspace", "conversation", "first")?
                .is_none()
        );
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "first",
            Fact::Unknown {
                delivery_id: "inflight".into(),
            },
        )?;
        assert!(!log.channel_delivery_debt("workspace", "conversation", "first")?);
        let replay = log.replay("workspace", Some("conversation"), "first", 0)?;
        assert!(replay.events.iter().any(|event|matches!(&event.payload,ChatDriverEvent::ChannelDelivery(fact) if matches!(fact.as_ref(),Fact::Unknown {delivery_id} if delivery_id=="inflight"))));
        assert!(replay.events.iter().any(|event|matches!(&event.payload,ChatDriverEvent::ChannelDelivery(fact) if matches!(fact.as_ref(),Fact::Prepared {delivery_id,text,..} if delivery_id=="waiting" && text=="public-waiting"))));
        let cached = log
            .stream_journal(
                &stream_id("workspace", Some("conversation"), "first")?,
                false,
            )?
            .ok_or_else(|| anyhow::anyhow!("missing original journal"))?;
        assert!(
            lock_cached_stream(&cached)
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing authority"))?
                .pins
                .channel_deliveries
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn steer_receipt_with_same_root_cannot_borrow_the_parent_output_context() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(temp.path(), Default::default())?;
        let identity = ConversationInputIdentity {
            address: ConversationInputAddress {
                workspace_id: "workspace".into(),
                conversation_id: "conversation".into(),
            },
            input_id: "parent-input".into(),
            revision: 1,
            payload_sha256: "a".repeat(64),
        };
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::ProjectionStarted {
                delivery_id: "echo-projection:root".into(),
                source_after: 0,
                input_identity: Some(identity.clone()),
                source_epoch: None,
            },
        )?;
        assert!(log.channel_output_owner_matches(&identity, "root")?);
        let mut steer = identity.clone();
        steer.input_id = "steer-input".into();
        assert!(!log.channel_output_owner_matches(&steer, "root")?);
        let mut changed = identity;
        changed.payload_sha256 = "b".repeat(64);
        assert!(!log.channel_output_owner_matches(&changed, "root")?);
        Ok(())
    }
}

#[cfg(test)]
mod channel_projected_retention_recovery_tests {
    use super::*;
    use crate::channel_delivery::ChannelDeliveryFact as Fact;
    #[test]
    fn projected_pending_body_recovers_after_unrelated_old_prefix_was_pruned() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(
            temp.path(),
            ChatEventRetention {
                segment_rollover_bytes: 256,
                max_segments: 1,
                max_replay_events: 8,
            },
        )?;
        for _ in 0..40 {
            log.append(
                "workspace",
                Some("conversation"),
                "old",
                ChatDriverEvent::TurnStatus {
                    status: "running".into(),
                },
            )?;
        }
        log.append(
            "workspace",
            Some("conversation"),
            "old",
            ChatDriverEvent::TurnStatus {
                status: "completed".into(),
            },
        )?;
        let reader = log.channel_reader("workspace", Some("conversation"), "current")?;
        let after = reader.position();
        drop(reader);
        assert!(
            matches!(
                log.channel_reader_after("workspace", Some("conversation"), "current", 0),
                Err(ChatEventLogError::NativeHistoryGap { .. })
            ),
            "fixture did not actually prune old history"
        );
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "current",
            Fact::ProjectionStarted {
                delivery_id: "echo-projection:current".into(),
                source_after: after,
                input_identity: None,
                source_epoch: None,
            },
        )?;
        let prepared = Fact::Prepared {
            delivery_id: "retained-body".into(),
            text: "original pending body".into(),
            destination: "peer".into(),
            is_hitl: false,
        };
        log.record_channel_delivery("workspace", "conversation", "current", prepared.clone())?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "current",
            Fact::ProjectionSettled {
                delivery_id: "echo-projection:current".into(),
            },
        )?;
        assert!(
            log.channel_projection_after("workspace", "conversation", "current")?
                .is_none()
        );
        let origin = log.channel_existing_origin("workspace", "conversation", "current")?;
        log.recover_channel_delivery_attempts_at(
            "workspace",
            "conversation",
            "current",
            Some(&origin),
        )?;
        assert_eq!(
            log.next_channel_delivery_at("workspace", "conversation", "current", Some(&origin))?,
            Some(prepared)
        );
        Ok(())
    }
}

#[cfg(test)]
mod channel_namespace_recovery_tests {
    use super::*;
    use crate::channel_delivery::ChannelDeliveryFact as Fact;
    use crate::conversation_input::{
        ChannelExecutionIntent, ChannelInputBinding, ConversationInputService, FrozenChannelContext,
    };
    fn binding(id: &str, generation: &str) -> ChannelInputBinding {
        ChannelInputBinding {
            version: 1,
            channel_id: "weixin".into(),
            account_id: "account".into(),
            credential_generation: generation.into(),
            peer_id: "peer".into(),
            provider_message_id: id.into(),
            workspace_generation: "global".into(),
            context: FrozenChannelContext::Absent,
            execution: ChannelExecutionIntent::Chat,
        }
    }
    #[tokio::test]
    async fn old_credential_output_never_blocks_or_borrows_the_new_namespace() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(temp.path(), Default::default())?);
        let service = ConversationInputService::new(log.clone());
        let address = ConversationInputAddress {
            workspace_id: "global".into(),
            conversation_id: "conversation".into(),
        };
        for (root, generation, epoch) in [
            ("old", "old-generation", "old-process"),
            ("new", "new-generation", "new-process"),
            ("later", "new-generation", "third-process"),
        ] {
            let input = service
                .submit_channel(
                    address.clone(),
                    root.into(),
                    "input".into(),
                    Vec::new(),
                    None,
                    binding(root, generation),
                )
                .await?;
            log.record_channel_delivery(
                "global",
                "conversation",
                root,
                Fact::ProjectionStarted {
                    delivery_id: format!("echo-projection:{root}"),
                    source_after: 0,
                    input_identity: Some(input.identity),
                    source_epoch: Some(epoch.into()),
                },
            )?;
            log.record_channel_delivery(
                "global",
                "conversation",
                root,
                Fact::Prepared {
                    delivery_id: format!("{root}-body"),
                    text: "public".into(),
                    destination: "peer".into(),
                    is_hitl: false,
                },
            )?;
            log.record_channel_delivery(
                "global",
                "conversation",
                root,
                Fact::ProjectionSettled {
                    delivery_id: format!("echo-projection:{root}"),
                },
            )?;
        }
        assert!(log.channel_delivery_is_next("global", "conversation", "new", "new-body", None)?);
        assert!(!log.channel_delivery_is_next(
            "global",
            "conversation",
            "later",
            "later-body",
            None
        )?);
        assert!(
            log.channel_delivery_debt("global", "conversation", "old")?,
            "retired scope was falsely declared delivered"
        );
        Ok(())
    }
    #[tokio::test]
    async fn late_output_recovery_cannot_reopen_a_settled_business_input() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(temp.path(), Default::default())?);
        let service = ConversationInputService::new(log.clone());
        let address = ConversationInputAddress {
            workspace_id: "global".into(),
            conversation_id: "conversation".into(),
        };
        let input = service
            .submit_channel(
                address.clone(),
                "input".into(),
                "input".into(),
                Vec::new(),
                None,
                binding("provider", "generation"),
            )
            .await?;
        let claimed = service
            .dispatch_next(&address, "root".into())
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing actual input claim"))?;
        let attempt = claimed
            .active_attempt
            .ok_or_else(|| anyhow::anyhow!("missing original claim witness"))?;
        log.append_conversation_input_fact(ConversationInputFact::MailboxAccepted {
            attempt: attempt.clone(),
            accepted_at_ms: echo_agent::utils::time::now_millis(),
        })
        .await?;
        log.append_conversation_input_fact(ConversationInputFact::Drained {
            attempt: attempt.clone(),
            drained_at_ms: echo_agent::utils::time::now_millis(),
        })
        .await?;
        let terminal = log
            .append_conversation_input_fact(ConversationInputFact::TurnSettled {
                attempt,
                outcome: ConversationInputOutcome::Completed,
                drained: true,
                settled_at_ms: echo_agent::utils::time::now_millis(),
            })
            .await?;
        let before = log
            .replay("global", Some("conversation"), "root", 0)?
            .events
            .len();
        log.mark_channel_input_uncertain_checked(
            input.identity.clone(),
            None,
            "output context is unavailable".into(),
        )
        .await?;
        assert_eq!(
            log.replay("global", Some("conversation"), "root", 0)?
                .events
                .len(),
            before
        );
        let (items, complete) = log.channel_input_bindings().await?;
        assert!(complete);
        let current = items
            .into_iter()
            .find(|input| input.receipt.identity == terminal.identity)
            .ok_or_else(|| anyhow::anyhow!("original input missing"))?;
        assert_eq!(current.receipt.phase, ConversationInputPhase::TurnSettled);
        assert_eq!(
            current.receipt.outcome,
            Some(ConversationInputOutcome::Completed)
        );
        assert!(current.receipt.drained);
        // Replaying a historical late fact is defensive too; it is not a new Task result.
        log.append_conversation_input_fact(ConversationInputFact::RecoveryUncertain {
            identity: terminal.identity,
            reason: "late observation".into(),
            detected_at_ms: echo_agent::utils::time::now_millis(),
        })
        .await?;
        let (items, _) = log.channel_input_bindings().await?;
        assert!(items.iter().all(|input| input.receipt.phase
            == ConversationInputPhase::TurnSettled
            && input.receipt.outcome == Some(ConversationInputOutcome::Completed)));
        Ok(())
    }
}
