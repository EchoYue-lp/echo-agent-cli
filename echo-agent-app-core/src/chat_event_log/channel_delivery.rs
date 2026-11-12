impl ChatEventLog {
    #[cfg(test)]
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
            let guard = lock_cached_stream(&cached);
            let authority =
                guard
                    .as_ref()
                    .ok_or_else(|| ConversationInputError::StaleRevision {
                        input_id: identity.input_id.clone(),
                    })?;
            authority
                .pins
                .conversation_inputs
                .get(&identity.input_id)
                .filter(|entry| entry.projection.receipt.identity == identity)
                .map(|entry| {
                    normalized_conversation_input_projection(entry, authority.pins.queue_revision)
                })
                .ok_or_else(|| ConversationInputError::StaleRevision {
                    input_id: identity.input_id.clone(),
                })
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
        let guard = lock_cached_stream(&cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        if let Some(origin) = origin {
            origin.validate(authority)?;
        }
        let states = &authority.pins.channel_deliveries;
        let namespace = states
            .get(&format!("eclip-projection:{root}"))
            .and_then(|state| state.namespace.as_ref());
        let same_namespace = |candidate: &crate::channel_delivery::ChannelDeliveryState| {
            states
                .get(&format!("eclip-projection:{}", candidate.root))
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
        let path = self.stream_dir(&stream);
        for (root, fact) in facts {
            self.append_locked(
                authority,
                &stream,
                &path,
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
            .map_err(|error| journal_error(&path, error))?;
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
        let guard = lock_cached_stream(&cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let Some(state) = authority
            .pins
            .channel_deliveries
            .get(&format!("eclip-projection:{root}"))
        else {
            return Ok(false);
        };
        let record = authority
            .journal
            .replay_after(state.sequence.saturating_sub(1), 1)
            .map_err(|error| journal_error(authority.journal.directory(), error))?
            .into_iter()
            .next()
            .filter(|record| record.sequence == state.sequence)
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        Ok(
            matches!(&record.event.payload, ChatDriverEvent::ChannelDelivery(fact)
            if matches!(fact.as_ref(), crate::channel_delivery::ChannelDeliveryFact::ProjectionStarted { input_identity: Some(owner), .. } if owner == identity)),
        )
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
        let guard = lock_cached_stream(&cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let id = format!("eclip-projection:{root}");
        let Some(state) = authority
            .pins
            .channel_deliveries
            .get(&id)
            .filter(|state| state.phase == Phase::Projecting)
        else {
            return Ok(None);
        };
        let record = authority
            .journal
            .replay_after(state.sequence.saturating_sub(1), 1)
            .map_err(|error| journal_error(authority.journal.directory(), error))?
            .into_iter()
            .next()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        match &record.event.payload {
            ChatDriverEvent::ChannelDelivery(fact) => match fact.as_ref() {
                Fact::ProjectionStarted { source_after, .. } => Ok(Some(*source_after)),
                _ => Err(ChatEventLogError::InvalidEvent(
                    "IM projection origin missing".into(),
                )),
            },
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
            let guard = lock_cached_stream(&cached);
            let authority = guard
                .as_ref()
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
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
        let guard = lock_cached_stream(&cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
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
        let record = authority
            .journal
            .replay_after(next.sequence.saturating_sub(1), 1)
            .map_err(|error| journal_error(authority.journal.directory(), error))?
            .into_iter()
            .next()
            .filter(|record| record.sequence == next.sequence)
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        match &record.event.payload {
            ChatDriverEvent::ChannelDelivery(fact) => Ok(Some(fact.as_ref().clone())),
            _ => Err(ChatEventLogError::InvalidEvent(
                "IM prepared payload is missing".into(),
            )),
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
        let guard = lock_cached_stream(&cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        if let Some(origin) = origin {
            origin.validate(authority)?;
            if origin.0.stream != stream || origin.0.root != root {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
        }
        let state = authority.pins.channel_deliveries.get(id);
        if state.is_some_and(|state| state.root != root) {
            return Err(ChatEventLogError::InvalidIdentity(
                "IM delivery belongs to another turn".into(),
            ));
        }
        Ok(state.map(|state| state.phase))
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
            let record = authority
                .journal
                .replay_after(previous.sequence.saturating_sub(1), 1)
                .map_err(|error| journal_error(authority.journal.directory(), error))?
                .into_iter()
                .next()
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
            return if matches!(&record.event.payload, ChatDriverEvent::ChannelDelivery(actual) if actual.as_ref() == &fact)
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
        let path = self.stream_dir(&stream);
        self.append_locked(
            authority,
            &stream,
            &path,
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
            .map_err(|error| journal_error(&path, error))?;
        Ok(())
    }
}

#[cfg(test)]
mod channel_delivery_tests {
    use super::*;
    use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase as Phase};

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
            delivery_id: format!("eclip-projection:{root}"),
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
                delivery_id: "eclip-projection:first".into(),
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
        let path = log.stream_dir(&stream_id("workspace", Some("conversation"), "first")?);
        log.remove_conversation("workspace", "conversation")?;
        assert!(!path.exists());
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
        assert!(!path.exists());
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
                delivery_id: "eclip-projection:root".into(),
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
                ..Default::default()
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
                delivery_id: "eclip-projection:current".into(),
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
                delivery_id: "eclip-projection:current".into(),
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
                    delivery_id: format!("eclip-projection:{root}"),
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
                    delivery_id: format!("eclip-projection:{root}"),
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
