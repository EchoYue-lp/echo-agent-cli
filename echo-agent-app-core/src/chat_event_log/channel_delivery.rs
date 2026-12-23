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
#[path = "channel_delivery/channel_input_point_tests.rs"]
mod channel_input_point_tests;

#[cfg(test)]
#[path = "channel_delivery/channel_delivery_tests.rs"]
mod channel_delivery_tests;

#[cfg(test)]
#[path = "channel_delivery/channel_delivery_boundary_tests.rs"]
mod channel_delivery_boundary_tests;

#[cfg(test)]
#[path = "channel_delivery/channel_projected_retention_recovery_tests.rs"]
mod channel_projected_retention_recovery_tests;

#[cfg(test)]
#[path = "channel_delivery/channel_namespace_recovery_tests.rs"]
mod channel_namespace_recovery_tests;
