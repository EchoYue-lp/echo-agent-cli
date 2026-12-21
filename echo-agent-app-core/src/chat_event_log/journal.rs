impl ChatEventLog {
    pub async fn append_async(
        self: &Arc<Self>,
        workspace_id: String,
        conversation_id: Option<String>,
        root_turn_id: String,
        event: ChatDriverEvent,
    ) -> Result<ChatEventEnvelope, ChatEventLogError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.append(
                &workspace_id,
                conversation_id.as_deref(),
                &root_turn_id,
                event,
            )
        })
        .await
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?
    }

    pub async fn settle_all_started_command_cell_watch_deliveries_async(
        self: &Arc<Self>,
    ) -> Result<usize, ChatEventLogError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let recoveries = log.all_started_command_cell_watch_deliveries()?;
            let mut settled = 0_usize;
            for (workspace_id, conversation_id, root_turn_id, acknowledgement) in recoveries {
                log.append(
                    &workspace_id,
                    conversation_id.as_deref(),
                    &root_turn_id,
                    ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement },
                )?;
                settled = settled.saturating_add(1);
            }
            Ok(settled)
        })
        .await
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?
    }

    pub async fn pending_command_cell_watches_for_conversation_async(
        self: &Arc<Self>,
        workspace_id: String,
        conversation_id: String,
    ) -> Result<
        Vec<crate::tasks::task_runtime::command_cells::CommandCellWatchResult>,
        ChatEventLogError,
    > {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.pending_command_cell_watches_for_conversation(&workspace_id, &conversation_id)
        })
        .await
        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?
    }

    pub fn default_root() -> PathBuf {
        crate::data_root::user_data_path("chat-events")
    }

    /// Transitional default-root constructor.
    ///
    /// Production injects its workspace database through
    /// [`ChatEventLog::from_database`]; this shim only keeps composition roots
    /// that have not been switched over yet on a single SQLite authority at
    /// `<default root>/state.sqlite`. It never opens a JSONL journal.
    pub fn at_default_root() -> Self {
        match Self::open(Self::default_root(), ChatEventRetention::default()) {
            Ok(log) => log,
            Err(error) => {
                tracing::error!(%error, "chat event default-root database is unavailable");
                Self::unavailable(error)
            }
        }
    }

    /// A log that reports the storage failure on every operation.
    ///
    /// No durable owner could be opened, so there is nothing to serve; keeping
    /// the process alive and failing explicitly is safer than panicking or
    /// silently writing to another authority.
    fn unavailable(error: ChatEventLogError) -> Self {
        let mut log = Self::from_store_handle(
            ChatStoreHandle::Unavailable(error.to_string()),
            ChatEventRetention::default(),
        );
        log.retention = ChatEventRetention::default();
        log
    }

    /// Build the chat log on an injected SQLite business database.
    ///
    /// This is the production constructor: callers pass the same database owner
    /// used for conversations, tasks and deliveries, so chat rows commit in the
    /// same transaction boundary as the rest of the product state.
    pub fn from_database(
        database: echo_agent::sqlite::SqliteDatabase,
    ) -> Result<Self, ChatEventLogError> {
        Self::from_database_with_retention(database, ChatEventRetention::default())
    }

    /// Bind a cold read to an already initialized Chat/Delivery authority.
    /// Missing or incompatible domain tables are errors, never empty state that
    /// this constructor can repair. The caller has checked Core format/owner.
    #[cfg(any(feature = "channels", test, feature = "test-utils"))]
    pub(crate) fn from_existing_database(
        database: echo_agent::sqlite::SqliteDatabase,
    ) -> Result<Self, ChatEventLogError> {
        let store = ChatEventStore::new(database);
        store.verify_existing_schema()?;
        Ok(Self::from_store(store, ChatEventRetention::default()))
    }

    /// Injected-database constructor with an explicit retention policy.
    pub fn from_database_with_retention(
        database: echo_agent::sqlite::SqliteDatabase,
        retention: ChatEventRetention,
    ) -> Result<Self, ChatEventLogError> {
        validate_retention(retention)?;
        let store = ChatEventStore::new(database);
        store.ensure_schema()?;
        Ok(Self::from_store(store, retention))
    }

    fn from_store(store: ChatEventStore, retention: ChatEventRetention) -> Self {
        Self::from_store_handle(ChatStoreHandle::Ready(store), retention)
    }

    fn from_store_handle(store: ChatStoreHandle, retention: ChatEventRetention) -> Self {
        Self {
            cache_store: store.clone(),
            store,
            retention,
            streams: Arc::new(DashMap::new()),
            stream_access: Arc::new(Mutex::new(VecDeque::new())),
            live_sinks: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            native_history_read_test_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            orphan_recovery_pause: None,
        }
    }

    /// Keep the exact caller's I/O lifetime through blocking work without
    /// reopening the database or copying caches/live consumer registrations.
    pub fn retaining<R: Send + Sync + 'static>(&self, retention: R) -> Self {
        let store = match &self.store {
            ChatStoreHandle::Ready(store) => ChatStoreHandle::Ready(ChatEventStore {
                database: store.database.clone().retaining(retention),
                signal: store.signal.clone(),
            }),
            ChatStoreHandle::Unavailable(error) => ChatStoreHandle::Unavailable(error.clone()),
        };
        Self {
            store,
            cache_store: self.cache_store.clone(),
            retention: self.retention,
            streams: self.streams.clone(),
            stream_access: self.stream_access.clone(),
            live_sinks: self.live_sinks.clone(),
            #[cfg(test)]
            native_history_read_test_barrier: self.native_history_read_test_barrier.clone(),
            #[cfg(test)]
            orphan_recovery_pause: self.orphan_recovery_pause.clone(),
        }
    }

    /// Clone the already opened physical owner, including this call's resources.
    pub(crate) fn sqlite_database(
        &self,
    ) -> Result<echo_agent::sqlite::SqliteDatabase, ChatEventLogError> {
        Ok(self.store.get()?.database().clone())
    }

    /// Open (or create) the chat database below `root`.
    ///
    /// Kept for callers that own a directory instead of a database handle. The
    /// file is the same SQLite owner used everywhere else (`<root>/state.sqlite`);
    /// no second file authority is created.
    pub fn open(
        root: impl Into<PathBuf>,
        retention: ChatEventRetention,
    ) -> Result<Self, ChatEventLogError> {
        validate_retention(retention)?;
        let root = root.into();
        std::fs::create_dir_all(&root).map_err(|source| ChatEventLogError::Io {
            path: root.clone(),
            source,
        })?;
        let path = root.join("state.sqlite");
        let database =
            echo_agent::sqlite::SqliteDatabase::open_user_core(&path, CHAT_EVENT_GENERATION)
                .map_err(|error| ChatEventLogError::Storage(error.to_string()))?;
        Self::from_database_with_retention(database, retention)
    }

    pub fn append(
        &self,
        workspace_id: &str,
        conversation_id: Option<&str>,
        root_turn_id: &str,
        event: ChatDriverEvent,
    ) -> Result<ChatEventEnvelope, ChatEventLogError> {
        if matches!(
            &event,
            ChatDriverEvent::InputLifecycle(_)
                | ChatDriverEvent::WeixinControlDelivery(_)
                | ChatDriverEvent::ChannelDelivery(_)
        ) {
            return Err(ChatEventLogError::InvalidEvent(
                "durable ingress/control writes must use their original owner".to_string(),
            ));
        }
        self.append_internal(workspace_id, conversation_id, root_turn_id, event, None)
    }

    fn append_internal(
        &self,
        workspace_id: &str,
        conversation_id: Option<&str>,
        root_turn_id: &str,
        event: ChatDriverEvent,
        expected_generation: Option<&JournalIdentity>,
    ) -> Result<ChatEventEnvelope, ChatEventLogError> {
        validate_event_stream_identity(workspace_id, conversation_id, root_turn_id, &event)?;
        validate_driver_event(&event)?;
        if let ChatDriverEvent::InputLifecycle(fact) = &event
            && fact.identity().input_id != root_turn_id
        {
            return Err(ChatEventLogError::InvalidIdentity(
                "conversation input lifecycle identity does not match the journal root".to_string(),
            ));
        }
        let selected_stream_id = stream_id(workspace_id, conversation_id, root_turn_id)?;
        let (turn_id, message_id) = event_identity(&event, root_turn_id);
        if message_id != root_turn_id {
            return Err(ChatEventLogError::InvalidIdentity(
                "event root message does not match the selected journal turn".to_string(),
            ));
        }
        let write_gate = self.conversation_write_gate(&selected_stream_id)?;
        let _write = write_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(expected) = expected_generation
            && self
                .store
                .get()?
                .current_generation(
                    workspace_id,
                    conversation_address(conversation_id, root_turn_id),
                )?
                .as_ref()
                != Some(expected)
        {
            // A captured recovery may only enter its original scope. Check before
            // opening the authority, whose create path would materialize a deleted scope.
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let cached = self
            .stream_journal(&selected_stream_id, true)?
            .ok_or_else(|| {
                corrupt(
                    &conversation_label(
                        workspace_id,
                        conversation_address(conversation_id, root_turn_id),
                    ),
                    "chat conversation authority was not created",
                )
            })?;
        let envelope = {
            let mut guard = lock_cached_stream(&cached);
            let authority = guard.as_mut().ok_or_else(|| {
                corrupt(
                    &conversation_label(
                        workspace_id,
                        conversation_address(conversation_id, root_turn_id),
                    ),
                    "chat conversation authority was removed",
                )
            })?;
            if expected_generation
                .is_some_and(|expected| authority.journal.journal_identity() != expected)
            {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            self.append_locked(
                authority,
                &selected_stream_id,
                workspace_id,
                conversation_id,
                root_turn_id,
                turn_id,
                message_id,
                event,
            )
        };
        self.evict_inactive_streams(None);
        envelope
    }

    /// Pin a producer to the current conversation before accepting buffered data.
    fn bind_stream_generation(
        &self,
        workspace_id: &str,
        conversation_id: Option<&str>,
        root_turn_id: &str,
    ) -> Result<JournalIdentity, ChatEventLogError> {
        let stream = stream_id(workspace_id, conversation_id, root_turn_id)?;
        let gate = self.conversation_write_gate(&stream)?;
        let _write = gate.lock().unwrap_or_else(|error| error.into_inner());
        let cached = self.stream_journal(&stream, true)?.ok_or_else(|| {
            ChatEventLogError::Storage("chat stream admission has no authority".into())
        })?;
        let guard = lock_cached_stream(&cached);
        let authority = guard
            .as_ref()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        Ok(authority.journal.journal_identity().clone())
    }

    /// Commit a bounded group of unchanged ordinary stream observations atomically.
    /// Semantic boundaries use their original single-event owner after flushing.
    pub fn append_stream_batch(
        &self,
        workspace_id: &str,
        conversation_id: Option<&str>,
        root_turn_id: &str,
        expected_generation: &JournalIdentity,
        events: Vec<ChatDriverEvent>,
    ) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let encoded_bytes = events.iter().try_fold(0usize, |total, event| {
            let bytes = session::encoded_bytes(event)
                .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
            total.checked_add(bytes).ok_or_else(|| {
                ChatEventLogError::InvalidEvent("stream batch byte count overflow".into())
            })
        })?;
        if events.len() > session::MAX_EVENTS
            || (events.len() > 1 && encoded_bytes > session::MAX_BYTES)
        {
            return Err(ChatEventLogError::InvalidEvent(
                "stream batch exceeds its count or byte bound".into(),
            ));
        }
        let selected_stream_id = stream_id(workspace_id, conversation_id, root_turn_id)?;
        let mut prepared = Vec::with_capacity(events.len());
        for event in events {
            validate_event_stream_identity(workspace_id, conversation_id, root_turn_id, &event)?;
            validate_driver_event(&event)?;
            if !is_batchable_stream_event(&event) {
                return Err(ChatEventLogError::InvalidEvent(
                    "stream batch contains a semantic flush boundary".into(),
                ));
            }
            let (turn_id, message_id) = event_identity(&event, root_turn_id);
            if message_id != root_turn_id {
                return Err(ChatEventLogError::InvalidIdentity(
                    "stream event root differs from its producer".into(),
                ));
            }
            prepared.push((turn_id, message_id, Utc::now(), event));
        }
        let gate = self.conversation_write_gate(&selected_stream_id)?;
        let _write = gate.lock().unwrap_or_else(|error| error.into_inner());
        let store = self.store.get()?;
        let address = conversation_address(conversation_id, root_turn_id);
        if store.current_generation(workspace_id, address)?.as_ref() != Some(expected_generation) {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let cached = self
            .stream_journal(&selected_stream_id, false)?
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let mut guard = lock_cached_stream(&cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        if authority.journal.journal_identity() != expected_generation {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let head = authority.journal.last_sequence();
        let changes = prepared
            .iter()
            .map(|(turn, message, timestamp, event)| ChatChangeWrite {
                workspace_id,
                conversation_id: address,
                root_turn_id,
                turn_id: turn,
                message_id: message,
                timestamp: *timestamp,
                change_kind: chat_driver_event_kind(event),
                payload: event.clone(),
            })
            .collect();
        let envelopes = store.append_stream_changes(
            &chat_event_scope(workspace_id, address),
            expected_generation,
            head,
            changes,
        )?;
        // Stream-only events change the fold cursor, not control state. Publish
        // that cache update only after the entire SQL transaction has committed.
        for envelope in &envelopes {
            authority.pins.apply(
                envelope.sequence,
                &PersistedChatEvent {
                    schema_version: envelope.schema_version,
                    stream_id: envelope.stream_id.clone(),
                    workspace_id: envelope.workspace_id.clone(),
                    conversation_id: envelope.conversation_id.clone(),
                    root_turn_id: envelope.root_turn_id.clone(),
                    turn_id: envelope.turn_id.clone(),
                    message_id: envelope.message_id.clone(),
                    timestamp: envelope.timestamp,
                    payload: envelope.payload.clone(),
                },
            );
            authority.journal.set_head(envelope.sequence);
        }
        self.maintain_retention(authority, &selected_stream_id);
        drop(guard);
        self.evict_inactive_streams(None);
        Ok(envelopes)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_locked(
        &self,
        authority: &mut StreamAuthority,
        selected_stream_id: &str,
        workspace_id: &str,
        conversation_id: Option<&str>,
        root_turn_id: &str,
        turn_id: String,
        message_id: String,
        event: ChatDriverEvent,
    ) -> Result<ChatEventEnvelope, ChatEventLogError> {
        let label = conversation_label(&authority.workspace_id, &authority.conversation_id);
        if let Some(mut original) = hitl_current::existing_request(
            self.store.get()?,
            authority.journal.journal_identity(),
            &event,
        )? {
            // 原代次在持有 authority 时绑定，迟到传输不能采用后继代次。
            original.journal_generation =
                Some(authority.journal.journal_identity().as_str().to_owned());
            return Ok(original);
        }
        // A provider may replay a control fact after ACK loss. The stored fact is
        // the current control row, so the same fact returns its committed
        // envelope and a conflicting one is rejected before any write.
        if let Some(fact_key) = command_cell_watch_fact_key(&event) {
            let receipt_key = format!("fact:{fact_key}");
            if let Some(current) = self.store.get()?.conversation_control(
                workspace_id,
                &authority.conversation_id,
                &receipt_key,
            )? {
                if current.control_kind != CHAT_CONTROL_FACT_RECEIPT {
                    return Err(corrupt(
                        &label,
                        "command fact receipt has another control kind",
                    ));
                }
                let mut original: ChatEventEnvelope = serde_json::from_value(current.payload)
                    .map_err(|error| {
                        corrupt(&label, format!("command fact receipt is invalid: {error}"))
                    })?;
                let expected = echo_agent::utils::canonical_json::canonical_json_bytes(&event)
                    .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
                let actual =
                    echo_agent::utils::canonical_json::canonical_json_bytes(&original.payload)
                        .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
                if expected != actual || original.stream_id != selected_stream_id {
                    return Err(ChatEventLogError::InvalidEvent(format!(
                        "conflicting durable fact for {fact_key}"
                    )));
                }
                original.journal_generation =
                    Some(authority.journal.journal_identity().as_str().to_owned());
                return Ok(original);
            }
        }

        let timestamp = Utc::now();
        let expected_position = authority.journal.last_sequence().saturating_add(1);
        let persisted = PersistedChatEvent {
            schema_version: CHAT_EVENT_SCHEMA_VERSION,
            stream_id: selected_stream_id.to_string(),
            workspace_id: workspace_id.to_string(),
            conversation_id: conversation_id.map(ToString::to_string),
            root_turn_id: root_turn_id.to_string(),
            turn_id: turn_id.clone(),
            message_id: message_id.clone(),
            timestamp,
            payload: event.clone(),
        };
        // Fold first: the current control rows are derived from the frozen state
        // this fact establishes. A failed commit rebuilds the fold from the rows.
        authority.pins.apply(expected_position, &persisted);
        let controls = authority
            .pins
            .control_writes(&event, root_turn_id, expected_position);
        let control_writes = controls
            .iter()
            .map(|control| {
                let mut write = control.as_write();
                write.expected_revision = authority
                    .pins
                    .control_revisions
                    .get(&control.control_id)
                    .copied();
                write
            })
            .collect();
        let provisional = ChatEventEnvelope {
            journal_generation: None,
            schema_version: CHAT_EVENT_SCHEMA_VERSION,
            event_id: String::new(),
            content_hash: String::new(),
            sequence: expected_position,
            stream_id: selected_stream_id.to_string(),
            workspace_id: workspace_id.to_string(),
            conversation_id: conversation_id.map(ToString::to_string),
            root_turn_id: root_turn_id.to_string(),
            turn_id: turn_id.clone(),
            message_id: message_id.clone(),
            timestamp,
            payload: event.clone(),
        };
        let scope = chat_event_scope(workspace_id, &authority.conversation_id);
        let turn_status = turn_status_label(&event).to_string();
        let turn_status_advance = turn_status_write(&event).map(ToString::to_string);
        let commit = ChatChangeCommit {
            expected_head: Some(expected_position.saturating_sub(1)),
            expected_generation: Some(authority.journal.journal_identity().as_str().to_string()),
            turn_payload_from_change: true,
            turn: Some(ChatTurnWrite {
                turn_id: &turn_id,
                root_turn_id,
                status: &turn_status,
                payload: serde_json::to_value(&event).unwrap_or(serde_json::Value::Null),
                expected_revision: None,
            }),
            turn_status: turn_status_advance.as_deref(),
            usage: usage_commit_for_event(&provisional),
            controls: control_writes,
            enqueue_controls: false,
        };
        let change_kind = chat_driver_event_kind(&event);
        let change = ChatChangeWrite {
            workspace_id,
            conversation_id: &authority.conversation_id,
            root_turn_id,
            turn_id: &turn_id,
            message_id: &message_id,
            timestamp,
            change_kind,
            payload: event,
        };
        match self.store.get()?.append_change(&scope, change, commit) {
            Ok(envelope) => {
                for control in &controls {
                    let revision = authority
                        .pins
                        .control_revisions
                        .get(&control.control_id)
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(1);
                    authority
                        .pins
                        .control_revisions
                        .insert(control.control_id.clone(), revision);
                }
                authority.journal.set_head(envelope.sequence);
                if envelope.sequence != expected_position {
                    // Another writer interleaved: rebuild the fold from the
                    // current rows instead of trusting the pre-commit position.
                    self.recover_authority_pins(authority)?;
                }
                self.maintain_retention(authority, selected_stream_id);
                Ok(envelope)
            }
            Err(error) => {
                self.recover_authority_pins(authority)?;
                Err(error)
            }
        }
    }

    fn recover_authority_pins(
        &self,
        authority: &mut StreamAuthority,
    ) -> Result<(), ChatEventLogError> {
        authority.journal.refresh()?;
        authority.pins = RetentionPins::recover(&authority.journal)?;
        Ok(())
    }

    pub fn replay(
        &self,
        workspace_id: &str,
        conversation_id: Option<&str>,
        turn_id: &str,
        after_cursor: u64,
    ) -> Result<ChatEventReplay, ChatEventLogError> {
        self.replay_internal(
            workspace_id,
            conversation_id,
            turn_id,
            after_cursor,
            None,
            false,
        )
    }

    /// 只有原持久代次匹配时才使用客户端游标。代次改变时从当前保留边界重读。
    pub fn replay_for_generation(
        &self,
        workspace_id: &str,
        conversation_id: Option<&str>,
        turn_id: &str,
        after_cursor: u64,
        expected_generation: Option<&str>,
    ) -> Result<ChatEventReplay, ChatEventLogError> {
        self.replay_internal(
            workspace_id,
            conversation_id,
            turn_id,
            after_cursor,
            expected_generation,
            true,
        )
    }

    fn replay_internal(
        &self,
        workspace_id: &str,
        conversation_id: Option<&str>,
        turn_id: &str,
        after_cursor: u64,
        expected_generation: Option<&str>,
        require_generation: bool,
    ) -> Result<ChatEventReplay, ChatEventLogError> {
        let address = conversation_address(conversation_id, turn_id);
        let window = self.store.get()?.replay_window_bound(
            workspace_id,
            address,
            after_cursor,
            self.retention.max_replay_events,
            expected_generation,
            require_generation,
        )?;
        let journal_generation = window
            .journal_identity
            .as_ref()
            .map(|identity| identity.as_str().to_owned());
        Ok(ChatEventReplay {
            stream_id: stream_id(workspace_id, conversation_id, turn_id)?,
            cursor_reset: require_generation
                && journal_generation.as_deref() != expected_generation,
            journal_generation,
            retained_earliest_cursor: window.retained_earliest_cursor,
            returned_earliest_cursor: window.returned_earliest_cursor,
            latest_cursor: window.latest_cursor,
            truncated: window.truncated,
            events: window.events,
        })
    }

    /// 按当前canonical消息的已批准块/原execution坐标查询原publication子集。
    /// Message只提供查询键，不授予正文或成功；原selector/verifier仍检查全部原事实。
    /// 每次最多推进一个原journal batch；未追平或旧物理前缀缺口明确返回错误。
    pub fn native_history_publications(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        message: &echo_agent::llm::types::Message,
    ) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
        if !native_history_message_requires_publications(message) {
            return Ok(Vec::new());
        }
        let selected_stream_id = stream_id(workspace_id, Some(conversation_id), conversation_id)?;
        let Some(cached) = self.stream_journal(&selected_stream_id, false)? else {
            return Ok(Vec::new());
        };
        let mut guard = lock_cached_stream(&cached);
        let Some(authority) = guard.as_mut() else {
            return Ok(Vec::new());
        };
        let (through, head, coverage) = advance_native_publication_projection_with_coverage(
            authority,
            authority.journal.last_sequence(),
        )?;
        if through < head {
            return Err(ChatEventLogError::NativeHistoryPending {
                through_sequence: through,
                latest_sequence: head,
            });
        }
        let complete = coverage
            .tool_requests
            .as_ref()
            .is_some_and(|coverage| coverage.first_observed_sequence == 1);
        let events = native_publications_for_message(authority, message, None, complete)?;
        drop(guard);
        drop(cached);
        self.evict_inactive_streams(None);
        Ok(events)
    }

    /// 同一次GUI冷载/Fork自动续完原读点；每批只读固定条数并复用原I/O配额。
    /// 没有模型循环/后台owner：取消或drop调用者后不再排新批，当前blocking批保原槽完成。
    pub async fn native_history_publications_async(
        self: &Arc<Self>,
        workspace_id: &str,
        conversation_id: &str,
        message: &echo_agent::llm::types::Message,
        cancel: &echo_agent::agent::CancellationToken,
    ) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
        self.native_history_publications_batch_async(
            workspace_id,
            conversation_id,
            std::slice::from_ref(message),
            cancel,
        )
        .await
        .map(|rows| rows.into_iter().next().unwrap_or_default())
    }

    /// 同一历史读取共享原generation/冻结head与一次batch推进，避免每条消息重复fsync。
    /// 只批量读取原publication见证；不缓存正文权威、不绕过身份/裁剪/取消验证。
    pub async fn native_history_publications_batch_async(
        self: &Arc<Self>,
        workspace_id: &str,
        conversation_id: &str,
        messages: &[echo_agent::llm::types::Message],
        cancel: &echo_agent::agent::CancellationToken,
    ) -> Result<Vec<Vec<ChatEventEnvelope>>, ChatEventLogError> {
        if cancel.is_cancelled() {
            return Err(ChatEventLogError::NativeHistoryReadCancelled);
        }
        if !messages
            .iter()
            .any(native_history_message_requires_publications)
        {
            return Ok(vec![Vec::new(); messages.len()]);
        }
        let workspace_id = workspace_id.to_string();
        let conversation_id = conversation_id.to_string();
        let messages = Arc::new(messages.to_vec());
        let mut cursor = None;
        loop {
            if cancel.is_cancelled() {
                return Err(ChatEventLogError::NativeHistoryReadCancelled);
            }
            let permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ChatEventLogError::NativeHistoryReadCancelled),
                permit = PROCESS_CHAT_EVENT_IO.clone().acquire_owned() =>
                    permit.map_err(|error| ChatEventLogError::Serialization(error.to_string()))?,
            };
            let log = Arc::clone(self);
            let workspace = workspace_id.clone();
            let conversation = conversation_id.clone();
            let canonical = Arc::clone(&messages);
            let previous = cursor.take();
            let read_cancel = cancel.clone();
            // 不在Tokio线程持有std mutex/同步文件I/O；一个批真实结束后才看取消/下一批。
            let step = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                log.native_history_publication_read_step(
                    &workspace,
                    &conversation,
                    canonical.as_ref(),
                    previous,
                    &read_cancel,
                )
            })
            .await
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))??;
            if cancel.is_cancelled() {
                return Err(ChatEventLogError::NativeHistoryReadCancelled);
            }
            match step {
                NativeHistoryReadStep::Ready(events) => return Ok(events),
                NativeHistoryReadStep::Pending(next) => {
                    cursor = Some(next);
                    #[cfg(test)]
                    {
                        let barrier = self
                            .native_history_read_test_barrier
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .take();
                        if let Some(barrier) = barrier {
                            barrier.entered.notify_one();
                            barrier.release.notified().await;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            }
        }
    }

    fn native_history_publication_read_step(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        messages: &[echo_agent::llm::types::Message],
        cursor: Option<NativeHistoryReadCursor>,
        cancel: &echo_agent::agent::CancellationToken,
    ) -> Result<NativeHistoryReadStep, ChatEventLogError> {
        let stream = stream_id(workspace_id, Some(conversation_id), conversation_id)?;
        let mut cursor = if let Some(cursor) = cursor {
            if cursor.stream_id != stream {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            cursor
        } else {
            let Some(cached) = self.stream_journal(&stream, false)? else {
                return Ok(NativeHistoryReadStep::Ready(vec![
                    Vec::new();
                    messages.len()
                ]));
            };
            let (identity, head) = {
                let guard = lock_cached_stream(&cached);
                let Some(authority) = guard.as_ref() else {
                    return Err(ChatEventLogError::NativeHistoryReadChanged);
                };
                (
                    authority.journal.journal_identity().clone(),
                    authority.journal.last_sequence(),
                )
            };
            NativeHistoryReadCursor {
                stream_id: stream.clone(),
                cached,
                journal_identity: identity,
                head,
            }
        };
        let mut guard = lock_cached_stream(&cursor.cached);
        let Some(authority) = guard.as_mut() else {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        };
        authority.journal.refresh()?;
        if authority.journal.journal_identity() != &cursor.journal_identity {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let (through, _, coverage) =
            match advance_native_publication_projection_with_coverage(authority, cursor.head) {
                Ok(progress) => progress,
                Err(ChatEventLogError::NativeHistorySnapshotAdvanced { .. }) => {
                    // 其它读者/retention已推进原覆盖：整批重定同generation的读点。
                    authority.journal.refresh()?;
                    cursor.head = authority.journal.last_sequence();
                    drop(guard);
                    return Ok(NativeHistoryReadStep::Pending(cursor));
                }
                Err(error) => return Err(error),
            };
        if through < cursor.head {
            drop(guard);
            return Ok(NativeHistoryReadStep::Pending(cursor));
        }
        let mut events = Vec::with_capacity(messages.len());
        for message in messages {
            if cancel.is_cancelled() {
                return Err(ChatEventLogError::NativeHistoryReadCancelled);
            }
            if !native_history_message_requires_publications(message) {
                events.push(Vec::new());
                continue;
            }
            let complete = coverage
                .tool_requests
                .as_ref()
                .is_some_and(|coverage| coverage.first_observed_sequence == 1);
            match native_publications_for_message(authority, message, Some(cursor.head), complete) {
                Ok(originals) => events.push(originals),
                Err(ChatEventLogError::NativeHistorySnapshotAdvanced { .. }) => {
                    // 任一消息越过原读点时整批重取同generation，不能混合前后head。
                    authority.journal.refresh()?;
                    cursor.head = authority.journal.last_sequence();
                    drop(guard);
                    return Ok(NativeHistoryReadStep::Pending(cursor));
                }
                Err(error) => return Err(error),
            }
        }
        drop(guard);
        self.evict_inactive_streams(None);
        Ok(NativeHistoryReadStep::Ready(events))
    }

    /// Close ordinary-Chat command cells whose process owner disappeared.
    ///
    /// TaskRun cells are recovered by `TaskRuntimeStore`. Ordinary Chat uses
    /// active current controls plus exact original terminal receipts; optional
    /// retained history never decides whether a cell is already settled.
    pub fn recover_orphan_command_cells(&self) -> Result<usize, ChatEventLogError> {
        struct Recovery {
            workspace_id: String,
            conversation_id: String,
            root_turn_id: String,
            generation: JournalIdentity,
            cell: crate::tasks::task_runtime::types::BackgroundCellState,
        }

        let store = self.store.get()?.clone();
        let mut recoveries = Vec::new();
        for stream in self.enumerate_active_streams()? {
            let Some(generation) =
                store.current_generation(&stream.workspace_id, &stream.conversation_id)?
            else {
                continue;
            };
            let controls = match store.controls(
                &stream.workspace_id,
                &stream.conversation_id,
                CHAT_CONTROL_COMMAND_CELL,
                Some("active"),
            ) {
                Ok(controls) => controls,
                Err(error) => {
                    tracing::warn!(conversation_id = %stream.conversation_id, %error, "orphan command cell recovery isolated an unavailable conversation");
                    continue;
                }
            };
            for control in controls {
                let Ok(stored) = serde_json::from_value::<PersistedCommandCell>(control.payload)
                else {
                    tracing::warn!(cell_id = %control.control_id, "active command cell row is not a stored cell");
                    continue;
                };
                let mut cell = stored.cell;
                cell.phase = crate::tasks::task_runtime::types::BackgroundCellPhase::Failed;
                cell.terminal_cause = Some(
                    crate::tasks::task_runtime::types::BackgroundCellTerminalCause::Interrupted,
                );
                cell.terminal_message =
                    Some("command cell was interrupted by process restart".to_string());
                cell.exit_code = None;
                if cell.artifact_status
                    == crate::tasks::task_runtime::types::BackgroundCellArtifactStatus::Writing
                {
                    cell.artifact_status =
                        crate::tasks::task_runtime::types::BackgroundCellArtifactStatus::Failed;
                    cell.artifact_message = Some(
                        "artifact finalization was interrupted by process restart".to_string(),
                    );
                }
                cell.finished_at = Some(Utc::now());
                recoveries.push(Recovery {
                    workspace_id: stream.workspace_id.clone(),
                    conversation_id: stream.conversation_id.clone(),
                    root_turn_id: stored.root_turn_id,
                    generation: generation.clone(),
                    cell,
                });
            }
        }

        let mut recovered = 0_usize;
        #[cfg(test)]
        if let Some(pause) = &self.orphan_recovery_pause {
            pause.0.wait();
            pause.1.wait();
        }
        for recovery in recoveries {
            let cell_id = recovery.cell.cell_id.clone();
            let expected_cell = recovery.cell.clone();
            let appended = self.append_internal(
                &recovery.workspace_id,
                Some(&recovery.conversation_id),
                &recovery.root_turn_id,
                ChatDriverEvent::CommandCellSettled {
                    cell: Box::new(recovery.cell),
                },
                Some(&recovery.generation),
            );
            match appended {
                Ok(_) => recovered = recovered.saturating_add(1),
                Err(ChatEventLogError::InvalidEvent(_)) => {
                    let terminal_exists = self.current_command_cell_terminal(
                        &recovery.workspace_id,
                        &recovery.conversation_id,
                        &recovery.root_turn_id,
                        &recovery.generation,
                        &expected_cell,
                    )?;
                    if !terminal_exists {
                        return Err(ChatEventLogError::InvalidEvent(format!(
                            "orphan command cell {cell_id} conflicted without a terminal fact"
                        )));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(recovered)
    }

    fn current_command_cell_terminal(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        generation: &JournalIdentity,
        expected: &crate::tasks::task_runtime::types::BackgroundCellState,
    ) -> Result<bool, ChatEventLogError> {
        read_business(self.store.get()?.database(), |connection| {
            let scope = chat_event_scope(workspace, conversation);
            if read_chat_generation(connection, &scope)?.as_ref() != Some(generation) {
                return Err(ChatEventLogError::NativeHistoryReadChanged);
            }
            let Some(current) = read_control(connection, &scope, &expected.cell_id)? else {
                return Ok(false);
            };
            if current.control_kind != CHAT_CONTROL_COMMAND_CELL || current.status != "settled" {
                return Ok(false);
            }
            let stored: PersistedCommandCell =
                serde_json::from_value(current.payload).map_err(|error| {
                    ChatEventLogError::Storage(format!(
                        "terminal command cell current state is invalid: {error}"
                    ))
                })?;
            if stored.root_turn_id != root
                || stored.cell.cell_id != expected.cell_id
                || stored.cell.is_active()
                || stored.cell.command_hash != expected.command_hash
                || stored.cell.started_at != expected.started_at
                || stored.cell.turn_id != expected.turn_id
                || stored.cell.execution_id != expected.execution_id
                || stored.cell.call_id != expected.call_id
            {
                return Ok(false);
            }
            let Some(receipt) = read_control(
                connection,
                &scope,
                &format!("fact:cell_settled:{}", expected.cell_id),
            )?
            else {
                return Ok(false);
            };
            if receipt.control_kind != CHAT_CONTROL_FACT_RECEIPT || receipt.status != "committed" {
                return Err(ChatEventLogError::Storage(
                    "terminal command cell receipt has another kind or status".into(),
                ));
            }
            let envelope: ChatEventEnvelope =
                serde_json::from_value(receipt.payload).map_err(|error| {
                    ChatEventLogError::Storage(format!(
                        "terminal command cell original receipt is invalid: {error}"
                    ))
                })?;
            validate_driver_event(&envelope.payload)?;
            let persisted = persisted_event_from_envelope(&envelope);
            let content_hash = change_content_hash(envelope.sequence, &persisted)?;
            if envelope.workspace_id != workspace
                || envelope.conversation_id.as_deref() != Some(conversation)
                || envelope.root_turn_id != root
                || envelope.turn_id != root
                || envelope.message_id != root
                || envelope.stream_id != stream_id(workspace, Some(conversation), root)?
                || envelope.content_hash != content_hash
                || envelope.event_id
                    != stable_event_id(&envelope.stream_id, envelope.sequence, &content_hash)
                || receipt.position != Some(envelope.sequence)
                || current.position != receipt.position
            {
                return Err(ChatEventLogError::InvalidIdentity(
                    "terminal command cell receipt does not match its original scope/position"
                        .into(),
                ));
            }
            Ok(
                matches!(&envelope.payload,ChatDriverEvent::CommandCellSettled{cell}if cell.as_ref()==&stored.cell),
            )
        })
    }

    /// Full original stream discovery, not the 128-stream cache or a bounded
    /// transcript replay. Corrupt streams are isolated by the original query.
    #[cfg(any(test, feature = "channels"))]
    pub(crate) async fn channel_input_bindings(
        self: &Arc<Self>,
    ) -> Result<(Vec<ConversationInputProjection>, bool), ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let (streams, complete) = log.enumerate_streams_isolated_with_status()?;
            Ok::<_, ConversationInputError>(
                log.channel_input_bindings_from_streams(streams, complete),
            )
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    /// Startup inventory reads active inputs and only terminal inputs that own
    /// unfinished output. The explicit full inventory above remains available
    /// for provider deduplication and operator history; it is not boot replay.
    #[cfg(any(test, feature = "channels"))]
    pub(crate) async fn channel_recovery_input_bindings(
        self: &Arc<Self>,
    ) -> Result<(Vec<ConversationInputProjection>, bool), ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move||{
            let _permit=permit;let streams=log.enumerate_active_streams()?;let mut complete=true;
            let store=log.store.get()?;let mut inputs=Vec::new();
            for stream in streams{
                let active=match store.recovery_controls(&stream.workspace_id,&stream.conversation_id){Ok(rows)=>rows,Err(error)=>{complete=false;tracing::warn!(%error,"channel recovery isolated unavailable current scope");continue;}};
                let mut selected=BTreeMap::new();let mut roots=HashSet::new();let mut queue_revision=0;
                for row in active{
                    match row.control_kind.as_str(){
                        CHAT_CONTROL_INPUT_QUEUE=>{match serde_json::from_value::<PersistedInputQueue>(row.payload){Ok(queue)=>queue_revision=queue.revision,Err(_)=>complete=false}},
                        CHAT_CONTROL_QUEUED_INPUT=>{match serde_json::from_value::<PersistedInputPin>(row.payload){Ok(input)=>{validate_input_pin_scope(&stream.workspace_id,&stream.conversation_id,&row.control_id,&input)?;selected.insert(row.control_id,input);},Err(_)=>complete=false}},
                        CHAT_CONTROL_CHANNEL_DELIVERY=>{match serde_json::from_value::<PersistedChannelDelivery>(row.payload){Ok(delivery)=>{roots.insert(delivery.root_turn_id);},Err(_)=>complete=false}},_=>{}
                    }
                }
                for root in roots{
                    let Some(projection)=store.conversation_control(&stream.workspace_id,&stream.conversation_id,&format!("echo-projection:{root}"))?else{continue;};
                    let original:PersistedChannelDelivery=serde_json::from_value(projection.payload).map_err(|error|ChatEventLogError::Storage(format!("channel recovery projection is invalid: {error}")))?;
                    if projection.control_kind!=CHAT_CONTROL_CHANNEL_DELIVERY||original.root_turn_id!=root||original.fact.id()!=format!("echo-projection:{root}")||original.original_fact.id()!=original.fact.id(){return Err(ChatEventLogError::InvalidIdentity("channel recovery projection source differs from indexed scope".into()));}
                    if let crate::channel_delivery::ChannelDeliveryFact::ProjectionStarted{input_identity:Some(identity),..}=original.original_fact{
                        if identity.address.workspace_id!=stream.workspace_id||identity.address.conversation_id!=stream.conversation_id{return Err(ChatEventLogError::InvalidIdentity("channel recovery input source is foreign".into()));}
                        if !selected.contains_key(&identity.input_id)&&let Some(row)=store.conversation_control(&stream.workspace_id,&stream.conversation_id,&identity.input_id)?{
                            let input:PersistedInputPin=serde_json::from_value(row.payload).map_err(|error|ChatEventLogError::Storage(format!("channel recovery selected terminal is invalid: {error}")))?;
                            if row.control_kind!=CHAT_CONTROL_QUEUED_INPUT||input.projection.receipt.identity!=identity{return Err(ChatEventLogError::InvalidIdentity("channel output terminal input identity differs".into()));}
                            selected.insert(identity.input_id,input);
                        }
                    }
                }
                inputs.extend(selected.into_values().map(PersistedInputPin::into_entry).filter(|input|input.projection.payload.channel_binding.is_some())
                    .map(|input|normalized_conversation_input_projection(&input,queue_revision)));
            }
            Ok::<_,ChatEventLogError>((inputs,complete))
        }).await.map_err(|error|ConversationInputError::Validation(error.to_string()))?.map_err(Into::into)
    }

    #[cfg(any(test, feature = "channels"))]
    fn channel_input_bindings_from_streams(
        &self,
        streams: Vec<EnumeratedStream>,
        mut complete: bool,
    ) -> (Vec<ConversationInputProjection>, bool) {
        let mut inputs = Vec::new();
        let Ok(store) = self.store.get() else {
            return (inputs, false);
        };
        for stream in streams {
            // Discovery is not an absence proof per conversation: keep the good
            // conversations and mark the whole scan incomplete.
            let controls = match store.controls(
                &stream.workspace_id,
                &stream.conversation_id,
                CHAT_CONTROL_QUEUED_INPUT,
                None,
            ) {
                Ok(controls) => controls,
                Err(error) => {
                    complete = false;
                    tracing::warn!(conversation_id = %stream.conversation_id, %error, "channel input discovery isolated an unavailable conversation");
                    continue;
                }
            };
            if controls.is_empty() {
                // Discovery is a snapshot of current rows: a scope that no longer
                // exists lost its source authority between the two reads, so the
                // scan cannot claim the provider input is absent.
                match store.scope_exists(&stream.workspace_id, &stream.conversation_id) {
                    Ok(true) => {}
                    Ok(false) => complete = false,
                    Err(error) => {
                        complete = false;
                        tracing::warn!(
                            conversation_id = %stream.conversation_id,
                            %error,
                            "channel input discovery could not re-check the scope"
                        );
                    }
                }
                continue;
            }
            let queue_revision = store
                .conversation_control(
                    &stream.workspace_id,
                    &stream.conversation_id,
                    INPUT_QUEUE_CONTROL_ID,
                )
                .ok()
                .flatten()
                .and_then(|control| {
                    serde_json::from_value::<PersistedInputQueue>(control.payload).ok()
                })
                .map(|queue| queue.revision)
                .unwrap_or(0);
            for control in controls {
                let Ok(pin) = serde_json::from_value::<PersistedInputPin>(control.payload) else {
                    complete = false;
                    continue;
                };
                let entry = pin.into_entry();
                if entry.projection.payload.channel_binding.is_some() {
                    inputs.push(normalized_conversation_input_projection(
                        &entry,
                        queue_revision,
                    ));
                }
            }
        }
        (inputs, complete)
    }

    #[cfg(any(test, feature = "channels"))]
    pub(crate) async fn prove_unclaimed_channel_input(
        self: &Arc<Self>,
        identity: ConversationInputIdentity,
    ) -> Result<ConversationInputProjection, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.with_conversation_input_authority(
                &identity.address,
                false,
                Some(&identity.input_id),
                |authority, _| {
                    let current = authority
                        .pins
                        .conversation_inputs
                        .get(&identity.input_id)
                        .map(|entry| {
                            normalized_conversation_input_projection(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .filter(|current| current.receipt.identity == identity)
                        .ok_or_else(|| ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        })?;
                    validate_unclaimed_channel_input(authority, &current)?;
                    Ok(current)
                },
            )
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    #[cfg(feature = "channels")]
    pub(crate) async fn mark_channel_input_uncertain(
        self: &Arc<Self>,
        identity: ConversationInputIdentity,
        reason: String,
    ) -> Result<(), ConversationInputError> {
        self.mark_channel_input_uncertain_checked(identity, None, reason)
            .await
    }

    #[cfg(any(test, feature = "channels"))]
    pub(crate) async fn mark_channel_input_uncertain_checked(
        self: &Arc<Self>,
        identity: ConversationInputIdentity,
        expected_queue_revision: Option<u64>,
        reason: String,
    ) -> Result<(), ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.with_conversation_input_authority(
                &identity.address,
                false,
                Some(&identity.input_id),
                |authority, stream_id| {
                    if expected_queue_revision
                        .is_some_and(|expected| authority.pins.queue_revision != expected)
                    {
                        // A live original claimant may have advanced since the
                        // recovery snapshot. Never overwrite that owner's fact.
                        return Ok(());
                    }
                    let current = authority
                        .pins
                        .conversation_inputs
                        .get(&identity.input_id)
                        .ok_or_else(|| ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        })?;
                    if current.projection.receipt.identity != identity {
                        return Err(ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    if current.projection.receipt.phase == ConversationInputPhase::Cancelled
                        || (current.projection.receipt.phase == ConversationInputPhase::TurnSettled
                            && current.projection.receipt.drained
                            && current.projection.receipt.outcome.is_some())
                    {
                        // A late recovery observation belongs to an older
                        // owner; it must never resurrect a user-abandoned
                        // input, even when it carries no expected revision.
                        return Ok(());
                    }
                    log.append_conversation_input_event_locked(
                        authority,
                        stream_id,
                        &identity.address,
                        &identity.input_id,
                        ChatDriverEvent::InputLifecycle(Box::new(
                            ConversationInputFact::RecoveryUncertain {
                                identity: identity.clone(),
                                reason,
                                detected_at_ms: echo_agent::utils::time::now_millis(),
                            },
                        )),
                    )
                },
            )
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    pub fn reconcile_conversation_inputs_at_boot(&self) -> Result<usize, ChatEventLogError> {
        let mut recovered = 0_usize;
        let store = self.store.get()?.clone();
        for stream in self.enumerate_active_streams()? {
            let address = ConversationInputAddress {
                workspace_id: stream.workspace_id.clone(),
                conversation_id: stream.conversation_id.clone(),
            };
            // The current control rows are the recovery source; the change log is
            // never replayed to find an unfinished input.
            let controls = match store
                .recovery_controls(&stream.workspace_id, &stream.conversation_id)
            {
                Ok(controls) => controls,
                Err(error) => {
                    tracing::warn!(conversation_id = %stream.conversation_id, %error, "conversation input boot recovery skipped an unavailable conversation");
                    continue;
                }
            };
            let Ok(cached) = self.stream_journal(&stream.stream_id, false) else {
                continue;
            };
            let Some(cached) = cached else {
                continue;
            };
            let mut guard = lock_cached_stream(&cached);
            let Some(authority) = guard.as_mut() else {
                continue;
            };
            let candidates = controls
                .into_iter()
                .filter(|control| control.control_kind == CHAT_CONTROL_QUEUED_INPUT)
                .filter_map(|control| {
                    serde_json::from_value::<PersistedInputPin>(control.payload)
                        .ok()
                        .map(PersistedInputPin::into_entry)
                })
                .filter(|entry| {
                    matches!(
                        entry.projection.receipt.phase,
                        ConversationInputPhase::AttemptStarted
                            | ConversationInputPhase::MailboxAccepted
                            | ConversationInputPhase::Drained
                            | ConversationInputPhase::RecoveryRequired
                    )
                })
                .map(|entry| entry.projection)
                .collect::<Vec<_>>();
            for projection in candidates {
                let Some(attempt) = conversation_input_attempt_from_receipt(&projection.receipt)
                else {
                    continue;
                };
                let fact = if projection.payload.channel_binding.is_some() {
                    ConversationInputFact::RecoveryUncertain {
                        identity: projection.receipt.identity.clone(),
                        reason: "previous channel execution owner is unavailable after restart"
                            .to_string(),
                        detected_at_ms: echo_agent::utils::time::now_millis(),
                    }
                } else if projection.receipt.drained {
                    ConversationInputFact::TurnSettled {
                        attempt,
                        outcome: ConversationInputOutcome::Dropped,
                        drained: true,
                        settled_at_ms: echo_agent::utils::time::now_millis(),
                    }
                } else {
                    let reason =
                        "foreground input owner was lost during application restart".to_string();
                    ConversationInputFact::Cancelled {
                        identity: attempt.identity.clone(),
                        attempt: Some(attempt),
                        drained: projection.receipt.drained,
                        reason: Some(reason),
                        cancelled_at_ms: echo_agent::utils::time::now_millis(),
                    }
                };
                let input_id = fact.identity().input_id.clone();
                let stream_id = stream.stream_id.clone();
                if let Err(error) = self.append_conversation_input_event_locked(
                    authority,
                    &stream_id,
                    &address,
                    &input_id,
                    ChatDriverEvent::InputLifecycle(Box::new(fact)),
                ) {
                    tracing::warn!(stream_id = %stream_id, input_id = %input_id, %error, "conversation input boot recovery isolated a failed terminal append");
                    continue;
                }
                recovered = recovered.saturating_add(1);
            }
        }
        Ok(recovered)
    }

    pub fn pending_command_cell_watches(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        root_turn_id: &str,
    ) -> Result<
        Vec<crate::tasks::task_runtime::command_cells::CommandCellWatchResult>,
        ChatEventLogError,
    > {
        let store = self.store.get()?;
        let controls = store.controls(
            workspace_id,
            conversation_id,
            CHAT_CONTROL_COMMAND_WATCH,
            Some("ready"),
        )?;
        let mut results = Vec::with_capacity(controls.len());
        for control in controls {
            let persisted: PersistedCommandWatch = serde_json::from_value(control.payload)
                .map_err(|error| {
                    ChatEventLogError::Storage(format!(
                        "pending CommandCellWatch {} is not a stored fact: {error}",
                        control.control_id
                    ))
                })?;
            let PersistedCommandWatch::Ready { result } = persisted else {
                return Err(ChatEventLogError::Storage(format!(
                    "pending CommandCellWatch {} does not point to a Ready fact",
                    control.control_id
                )));
            };
            if command_cell_watch_receipt_key(&result.receipt) != control.control_id {
                return Err(ChatEventLogError::Storage(format!(
                    "pending CommandCellWatch {} points to a different receipt",
                    control.control_id
                )));
            }
            if result.receipt.root_turn_id != root_turn_id {
                continue;
            }
            results.push(*result);
        }
        Ok(results)
    }

    pub fn pending_command_cell_watches_for_conversation(
        &self,
        workspace_id: &str,
        conversation_id: &str,
    ) -> Result<
        Vec<crate::tasks::task_runtime::command_cells::CommandCellWatchResult>,
        ChatEventLogError,
    > {
        let store = self.store.get()?;
        let controls = store.controls(
            workspace_id,
            conversation_id,
            CHAT_CONTROL_COMMAND_WATCH,
            Some("ready"),
        )?;
        let mut pending = Vec::with_capacity(controls.len());
        for control in controls {
            let persisted: PersistedCommandWatch = serde_json::from_value(control.payload)
                .map_err(|error| {
                    ChatEventLogError::Storage(format!(
                        "pending CommandCellWatch {} is not a stored fact: {error}",
                        control.control_id
                    ))
                })?;
            if let PersistedCommandWatch::Ready { result } = persisted {
                pending.push(*result);
            }
        }
        pending.sort_by(|left, right| {
            left.receipt
                .started_at
                .cmp(&right.receipt.started_at)
                .then_with(|| left.receipt.execution_id.cmp(&right.receipt.execution_id))
        });
        Ok(pending)
    }

    fn all_started_command_cell_watch_deliveries(
        &self,
    ) -> Result<Vec<StartedCommandCellWatchDelivery>, ChatEventLogError> {
        let store = self.store.get()?.clone();
        let mut started = Vec::new();
        // Boot recovery stays per conversation: one unavailable conversation may
        // not strand every other conversation's started CommandCellWatch.
        for stream in self.enumerate_active_streams()? {
            let controls = match store.controls(
                &stream.workspace_id,
                &stream.conversation_id,
                CHAT_CONTROL_COMMAND_WATCH,
                Some("started"),
            ) {
                Ok(controls) => controls,
                Err(error) => {
                    tracing::warn!(conversation_id = %stream.conversation_id, %error, "started command watch recovery isolated an unavailable conversation");
                    continue;
                }
            };
            for control in controls {
                let Ok(PersistedCommandWatch::Started { acknowledgement }) =
                    serde_json::from_value::<PersistedCommandWatch>(control.payload)
                else {
                    continue;
                };
                started.push((
                    stream.workspace_id.clone(),
                    Some(stream.conversation_id.clone()),
                    acknowledgement.root_turn_id.clone(),
                    acknowledgement,
                ));
            }
        }
        Ok(started)
    }

    fn with_conversation_input_authority<T>(
        &self,
        address: &ConversationInputAddress,
        create: bool,
        selected_input: Option<&str>,
        operation: impl FnOnce(&mut StreamAuthority, &str) -> Result<T, ConversationInputError>,
    ) -> Result<T, ConversationInputError> {
        let selected_stream_id = stream_id(
            &address.workspace_id,
            Some(&address.conversation_id),
            &address.conversation_id,
        )?;
        let write_gate = self.conversation_write_gate(&selected_stream_id)?;
        let _write = write_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(cached) = self.stream_journal(&selected_stream_id, create)? else {
            return Err(ConversationInputError::Validation(
                "conversation input authority is unavailable".to_string(),
            ));
        };
        let mut guard = lock_cached_stream(&cached);
        let label = conversation_label(&address.workspace_id, &address.conversation_id);
        let authority = guard
            .as_mut()
            .ok_or_else(|| corrupt(&label, "conversation input authority was removed"))?;
        if let Some(id) = selected_input {
            authority.pins.load_input_current(&authority.journal, id)?;
        }
        let result = operation(authority, &selected_stream_id);
        authority.pins.discard_terminal_inputs();
        drop(guard);
        drop(cached);
        self.evict_inactive_streams(None);
        result
    }

    fn append_conversation_input_event_locked(
        &self,
        authority: &mut StreamAuthority,
        selected_stream_id: &str,
        address: &ConversationInputAddress,
        input_id: &str,
        event: ChatDriverEvent,
    ) -> Result<(), ConversationInputError> {
        let root_turn_id = input_id;
        validate_event_stream_identity(
            &address.workspace_id,
            Some(&address.conversation_id),
            root_turn_id,
            &event,
        )?;
        validate_driver_event(&event)?;
        let message_id = root_turn_id.to_string();
        self.append_locked(
            authority,
            selected_stream_id,
            &address.workspace_id,
            Some(&address.conversation_id),
            root_turn_id,
            message_id,
            root_turn_id.to_string(),
            event,
        )?;
        Ok(())
    }

    /// Idempotently persist one revisioned conversation input through the
    /// existing conversation stream and reducer.
    pub async fn submit_conversation_input(
        self: &Arc<Self>,
        address: ConversationInputAddress,
        input_id: String,
        payload: ConversationInputPayload,
    ) -> Result<ConversationInputReceipt, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.with_conversation_input_authority(
                &address,
                true,
                Some(&input_id),
                |authority, stream_id| {
                    payload.validate_channel_digest(&address)?;
                    if let Some(existing) =
                        authority
                            .pins
                            .conversation_inputs
                            .get(&input_id)
                            .map(|entry| {
                                normalized_conversation_input_projection(
                                    entry,
                                    authority.pins.queue_revision,
                                )
                            })
                    {
                        if existing.payload.payload_sha256 == payload.payload_sha256 {
                            let mut receipt = existing.receipt;
                            receipt.duplicate = true;
                            return Ok(receipt);
                        }
                        return Err(ConversationInputError::IdCollision {
                            input_id: input_id.clone(),
                        });
                    }
                    let identity = ConversationInputIdentity {
                        address: address.clone(),
                        input_id: input_id.clone(),
                        revision: 1,
                        payload_sha256: payload.payload_sha256.clone(),
                    };
                    log.append_conversation_input_event_locked(
                        authority,
                        stream_id,
                        &address,
                        &input_id,
                        ChatDriverEvent::InputLifecycle(Box::new(
                            ConversationInputFact::Persisted {
                                identity,
                                payload: Box::new(payload),
                            },
                        )),
                    )?;
                    authority
                        .pins
                        .conversation_inputs
                        .get(&input_id)
                        .map(|entry| {
                            normalized_conversation_input_receipt(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .ok_or_else(|| {
                            ConversationInputError::Validation(
                                "persisted conversation input was not folded".to_string(),
                            )
                        })
                },
            )
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    pub async fn conversation_input_frontier(
        self: &Arc<Self>,
        address: &ConversationInputAddress,
    ) -> Result<ConversationInputFrontier, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        let address = address.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.conversation_input_frontier_sync(&address)
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    pub async fn start_next_conversation_input(
        self: &Arc<Self>,
        address: &ConversationInputAddress,
        turn_id: String,
    ) -> Result<Option<ConversationInputProjection>, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        let address = address.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let selected_stream_id = stream_id(
                &address.workspace_id,
                Some(&address.conversation_id),
                &address.conversation_id,
            )?;
            if log.stream_journal(&selected_stream_id, false)?.is_none() {
                return Ok(None);
            }
            log.with_conversation_input_authority(&address, false, None, |authority, stream_id| {
                if authority.pins.conversation_inputs.values().any(|entry| {
                    conversation_input_is_frontier(&entry.projection.receipt)
                        && entry.projection.receipt.blocks_replay()
                }) {
                    return Ok(None);
                }
                let next = authority
                    .pins
                    .queue_order
                    .iter()
                    .filter_map(|input_id| authority.pins.conversation_inputs.get(input_id))
                    .next()
                    .map(|entry| {
                        normalized_conversation_input_projection(
                            entry,
                            authority.pins.queue_revision,
                        )
                    });
                let Some(next) = next else {
                    return Ok(None);
                };
                if !next.receipt.is_dispatchable() {
                    return Ok(None);
                }
                if next.task_target.as_ref().is_some_and(|target| {
                    target.turn_id != turn_id || target.identity != next.receipt.identity
                }) {
                    return Err(ConversationInputError::Validation(
                        "原输入已绑定准确任务；新轮次或编辑版本不能自动改绑".to_string(),
                    ));
                }
                let attempt = next
                    .receipt
                    .attempt
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or_else(|| {
                        ConversationInputError::Validation(
                            "conversation input attempt exhausted".to_string(),
                        )
                    })?;
                let attempt_identity = ConversationInputAttempt {
                    identity: next.receipt.identity.clone(),
                    attempt,
                    attempt_id: uuid::Uuid::new_v4().to_string(),
                    turn_id,
                    observation: Default::default(),
                };
                let input_id = attempt_identity.identity.input_id.clone();
                log.append_conversation_input_event_locked(
                    authority,
                    stream_id,
                    &address,
                    &input_id,
                    ChatDriverEvent::InputLifecycle(Box::new(
                        ConversationInputFact::AttemptStarted {
                            attempt: attempt_identity,
                            started_at_ms: echo_agent::utils::time::now_millis(),
                        },
                    )),
                )?;
                Ok(authority
                    .pins
                    .conversation_inputs
                    .get(&input_id)
                    .map(|entry| {
                        normalized_conversation_input_projection(
                            entry,
                            authority.pins.queue_revision,
                        )
                    }))
            })
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    pub async fn start_selected_conversation_input(
        self: &Arc<Self>,
        identity: ConversationInputIdentity,
        expected_queue_revision: u64,
        turn_id: String,
    ) -> Result<ConversationInputProjection, ConversationInputError> {
        self.start_selected_conversation_input_checked(
            identity,
            expected_queue_revision,
            turn_id,
            false,
            None,
        )
        .await
    }

    pub(crate) async fn start_selected_conversation_input_checked(
        self: &Arc<Self>,
        identity: ConversationInputIdentity,
        expected_queue_revision: u64,
        turn_id: String,
        recovered_channel: bool,
        service_cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<ConversationInputProjection, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.with_conversation_input_authority(
                &identity.address,
                false,
                Some(&identity.input_id),
                |authority, stream_id| {
                    if service_cancel
                        .as_ref()
                        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
                    {
                        return Err(ConversationInputError::Validation(
                            "channel service closed before original atomic claim".to_string(),
                        ));
                    }
                    if authority.pins.queue_revision != expected_queue_revision {
                        return Err(ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    if authority.pins.conversation_inputs.values().any(|entry| {
                        conversation_input_is_frontier(&entry.projection.receipt)
                            && entry.projection.receipt.blocks_replay()
                    }) {
                        return Err(ConversationInputError::NotDispatchable {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    let current = authority
                        .pins
                        .conversation_inputs
                        .get(&identity.input_id)
                        .map(|entry| {
                            normalized_conversation_input_projection(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .ok_or_else(|| ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        })?;
                    if current.receipt.identity != identity
                        || !authority.pins.queue_order.contains(&identity.input_id)
                    {
                        return Err(ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    if !conversation_input_is_frontier(&current.receipt)
                        || !current.receipt.is_dispatchable()
                    {
                        return Err(ConversationInputError::NotDispatchable {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    if recovered_channel {
                        validate_unclaimed_channel_input(authority, &current)?;
                    }
                    if current.task_target.as_ref().is_some_and(|target| {
                        target.turn_id != turn_id || target.identity != current.receipt.identity
                    }) {
                        return Err(ConversationInputError::Validation(
                            "原输入已绑定准确任务；新轮次或编辑版本不能自动改绑".to_string(),
                        ));
                    }
                    let attempt = current
                        .receipt
                        .attempt
                        .unwrap_or(0)
                        .checked_add(1)
                        .ok_or_else(|| {
                            ConversationInputError::Validation(
                                "conversation input attempt exhausted".to_string(),
                            )
                        })?;
                    let attempt_identity = ConversationInputAttempt {
                        identity: identity.clone(),
                        attempt,
                        attempt_id: uuid::Uuid::new_v4().to_string(),
                        turn_id,
                        observation: Default::default(),
                    };
                    log.append_conversation_input_event_locked(
                        authority,
                        stream_id,
                        &identity.address,
                        &identity.input_id,
                        ChatDriverEvent::InputLifecycle(Box::new(
                            ConversationInputFact::AttemptStarted {
                                attempt: attempt_identity,
                                started_at_ms: echo_agent::utils::time::now_millis(),
                            },
                        )),
                    )?;
                    authority
                        .pins
                        .conversation_inputs
                        .get(&identity.input_id)
                        .map(|entry| {
                            normalized_conversation_input_projection(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .ok_or_else(|| ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        })
                },
            )
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    pub async fn settle_conversation_input_turn(
        self: &Arc<Self>,
        address: &ConversationInputAddress,
        turn_id: &str,
        outcome: ConversationInputOutcome,
    ) -> Result<Vec<ConversationInputReceipt>, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        let address = address.clone();
        let turn_id = turn_id.to_string();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let selected_stream_id = stream_id(
                &address.workspace_id,
                Some(&address.conversation_id),
                &address.conversation_id,
            )?;
            if log.stream_journal(&selected_stream_id, false)?.is_none() {
                return Ok(Vec::new());
            }
            log.with_conversation_input_authority(&address, false, None, |authority, stream_id| {
                let mut candidates = authority
                    .pins
                    .conversation_inputs
                    .values()
                    .filter(|entry| {
                        entry.projection.receipt.turn_id.as_deref() == Some(turn_id.as_str())
                            && matches!(
                                entry.projection.receipt.phase,
                                ConversationInputPhase::AttemptStarted
                                    | ConversationInputPhase::MailboxAccepted
                                    | ConversationInputPhase::Drained
                                    | ConversationInputPhase::RecoveryRequired
                            )
                    })
                    .map(|entry| entry.projection.clone())
                    .collect::<Vec<_>>();
                candidates.sort_by(|left, right| {
                    left.receipt
                        .identity
                        .input_id
                        .cmp(&right.receipt.identity.input_id)
                });
                let mut settled_ids = Vec::with_capacity(candidates.len());
                for current in candidates {
                    let attempt = conversation_input_attempt_from_receipt(&current.receipt)
                        .ok_or_else(|| ConversationInputError::StaleAttempt {
                            input_id: current.receipt.identity.input_id.clone(),
                        })?;
                    let terminal_drained = current.receipt.drained;
                    let fact = if current.receipt.phase == ConversationInputPhase::RecoveryRequired
                        || attempt.observation.failed()
                    {
                        ConversationInputFact::Cancelled {
                            identity: current.receipt.identity.clone(),
                            attempt: Some(attempt),
                            drained: terminal_drained,
                            reason: current.receipt.reason.clone(),
                            cancelled_at_ms: echo_agent::utils::time::now_millis(),
                        }
                    } else {
                        ConversationInputFact::TurnSettled {
                            attempt,
                            outcome,
                            drained: terminal_drained,
                            settled_at_ms: echo_agent::utils::time::now_millis(),
                        }
                    };
                    let mut validation_current = current.clone();
                    validation_current.receipt.drained = terminal_drained;
                    log.validate_conversation_input_fact(&validation_current, &fact)?;
                    let input_id = current.receipt.identity.input_id.clone();
                    log.append_conversation_input_event_locked(
                        authority,
                        stream_id,
                        &address,
                        &input_id,
                        ChatDriverEvent::InputLifecycle(Box::new(fact)),
                    )?;
                    settled_ids.push(input_id);
                }
                let queue_revision = authority.pins.queue_revision;
                Ok(settled_ids
                    .into_iter()
                    .filter_map(|input_id| {
                        authority
                            .pins
                            .conversation_inputs
                            .get(&input_id)
                            .map(|entry| {
                                normalized_conversation_input_receipt(entry, queue_revision)
                            })
                    })
                    .collect())
            })
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    pub async fn settle_conversation_input_attempt(
        self: &Arc<Self>,
        attempt: &ConversationInputAttempt,
        outcome: ConversationInputOutcome,
        drained: bool,
    ) -> Result<ConversationInputReceipt, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        let attempt = attempt.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.with_conversation_input_authority(
                &attempt.identity.address,
                false,
                Some(&attempt.identity.input_id),
                |authority, stream_id| {
                    let current = authority
                        .pins
                        .conversation_inputs
                        .get(&attempt.identity.input_id)
                        .map(|entry| {
                            normalized_conversation_input_projection(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .ok_or_else(|| ConversationInputError::StaleAttempt {
                            input_id: attempt.identity.input_id.clone(),
                        })?;
                    if current.receipt.identity != attempt.identity
                        || current.receipt.attempt != Some(attempt.attempt)
                        || current.receipt.attempt_id.as_deref()
                            != Some(attempt.attempt_id.as_str())
                        || current.receipt.turn_id.as_deref() != Some(attempt.turn_id.as_str())
                    {
                        return Err(ConversationInputError::StaleAttempt {
                            input_id: attempt.identity.input_id.clone(),
                        });
                    }
                    let effective_drained =
                        drained || current.receipt.drained || attempt.observation.drained();
                    let fact = if current.receipt.phase == ConversationInputPhase::RecoveryRequired
                        || attempt.observation.failed()
                    {
                        ConversationInputFact::Cancelled {
                            identity: attempt.identity.clone(),
                            attempt: Some(attempt.clone()),
                            drained: effective_drained,
                            reason: current.receipt.reason.clone().or_else(|| {
                                attempt.observation.failed().then(|| {
                                    "input receipt persistence failed before terminal projection"
                                        .to_string()
                                })
                            }),
                            cancelled_at_ms: echo_agent::utils::time::now_millis(),
                        }
                    } else {
                        ConversationInputFact::TurnSettled {
                            attempt: attempt.clone(),
                            outcome,
                            drained: effective_drained,
                            settled_at_ms: echo_agent::utils::time::now_millis(),
                        }
                    };
                    if conversation_input_fact_is_duplicate(&current, &fact) {
                        let mut receipt = current.receipt;
                        receipt.duplicate = true;
                        return Ok(receipt);
                    }
                    log.validate_conversation_input_fact(&current, &fact)?;
                    log.append_conversation_input_event_locked(
                        authority,
                        stream_id,
                        &attempt.identity.address,
                        &attempt.identity.input_id,
                        ChatDriverEvent::InputLifecycle(Box::new(fact)),
                    )?;
                    authority
                        .pins
                        .conversation_inputs
                        .get(&attempt.identity.input_id)
                        .map(|entry| {
                            normalized_conversation_input_receipt(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .ok_or_else(|| ConversationInputError::StaleAttempt {
                            input_id: attempt.identity.input_id.clone(),
                        })
                },
            )
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    pub async fn append_conversation_input_fact(
        self: &Arc<Self>,
        fact: ConversationInputFact,
    ) -> Result<ConversationInputReceipt, ConversationInputError> {
        self.append_conversation_input_fact_inner(fact, None).await
    }

    pub async fn append_conversation_input_fact_expected_queue_revision(
        self: &Arc<Self>,
        fact: ConversationInputFact,
        expected_queue_revision: u64,
    ) -> Result<ConversationInputReceipt, ConversationInputError> {
        self.append_conversation_input_fact_inner(fact, Some(expected_queue_revision))
            .await
    }

    async fn append_conversation_input_fact_inner(
        self: &Arc<Self>,
        fact: ConversationInputFact,
        expected_queue_revision: Option<u64>,
    ) -> Result<ConversationInputReceipt, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let identity = fact.identity().clone();
            log.with_conversation_input_authority(
                &identity.address,
                false,
                Some(&identity.input_id),
                |authority, stream_id| {
                    let current = authority
                        .pins
                        .conversation_inputs
                        .get(&identity.input_id)
                        .map(|entry| {
                            normalized_conversation_input_projection(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .ok_or_else(|| ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        })?;
                    if expected_queue_revision
                        .is_some_and(|expected| authority.pins.queue_revision != expected)
                    {
                        return Err(ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    if conversation_input_fact_is_duplicate(&current, &fact) {
                        let mut receipt = current.receipt;
                        receipt.duplicate = true;
                        return Ok(receipt);
                    }
                    log.validate_conversation_input_fact(&current, &fact)?;
                    log.append_conversation_input_event_locked(
                        authority,
                        stream_id,
                        &identity.address,
                        &identity.input_id,
                        ChatDriverEvent::InputLifecycle(Box::new(fact)),
                    )?;
                    authority
                        .pins
                        .conversation_inputs
                        .get(&identity.input_id)
                        .map(|entry| {
                            normalized_conversation_input_receipt(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .ok_or_else(|| ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        })
                },
            )
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    pub async fn cancel_conversation_input(
        self: &Arc<Self>,
        identity: ConversationInputIdentity,
    ) -> Result<ConversationInputReceipt, ConversationInputError> {
        self.cancel_conversation_input_checked(identity, None, None)
            .await
    }

    /// 用户明确放弃一条待恢复的原渠道输入。
    ///
    /// 队列 revision、身份与当前 phase 只能在同一 authority 锁内判定；调用方
    /// 事先观察到的版本只用于拒绝陈旧界面动作，不能替代这里的事实检查。
    #[cfg(any(test, feature = "channels"))]
    pub(crate) async fn cancel_recovery_conversation_input(
        self: &Arc<Self>,
        identity: ConversationInputIdentity,
        expected_queue_revision: u64,
    ) -> Result<ConversationInputReceipt, ConversationInputError> {
        self.cancel_conversation_input_checked(
            identity,
            Some(expected_queue_revision),
            Some(ConversationInputPhase::RecoveryRequired),
        )
        .await
    }

    async fn cancel_conversation_input_checked(
        self: &Arc<Self>,
        identity: ConversationInputIdentity,
        expected_queue_revision: Option<u64>,
        required_phase: Option<ConversationInputPhase>,
    ) -> Result<ConversationInputReceipt, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.with_conversation_input_authority(
                &identity.address,
                false,
                Some(&identity.input_id),
                |authority, stream_id| {
                    let current = authority
                        .pins
                        .conversation_inputs
                        .get(&identity.input_id)
                        .map(|entry| {
                            normalized_conversation_input_projection(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .ok_or_else(|| ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        })?;
                    if current.receipt.identity != identity {
                        return Err(ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    if expected_queue_revision
                        .is_some_and(|expected| authority.pins.queue_revision != expected)
                    {
                        // The queue advanced since the operator looked at it;
                        // refuse instead of cancelling a different frontier.
                        return Err(ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    if current.receipt.phase == ConversationInputPhase::Cancelled {
                        // A repeated operator action with the current revision
                        // is idempotent; the original terminal fact stands.
                        let mut receipt = current.receipt;
                        receipt.duplicate = true;
                        return Ok(receipt);
                    }
                    if required_phase.is_some_and(|required| current.receipt.phase != required) {
                        return Err(ConversationInputError::NotDispatchable {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    if !current.receipt.is_dispatchable()
                        && current.receipt.phase != ConversationInputPhase::RecoveryRequired
                    {
                        return Err(ConversationInputError::NotDispatchable {
                            input_id: identity.input_id.clone(),
                        });
                    }
                    let attempt = conversation_input_attempt_from_receipt(&current.receipt);
                    log.append_conversation_input_event_locked(
                        authority,
                        stream_id,
                        &identity.address,
                        &identity.input_id,
                        ChatDriverEvent::InputLifecycle(Box::new(
                            ConversationInputFact::Cancelled {
                                identity: identity.clone(),
                                attempt,
                                drained: current.receipt.drained,
                                reason: current.receipt.reason.clone(),
                                cancelled_at_ms: echo_agent::utils::time::now_millis(),
                            },
                        )),
                    )?;
                    authority
                        .pins
                        .conversation_inputs
                        .get(&identity.input_id)
                        .map(|entry| {
                            normalized_conversation_input_receipt(
                                entry,
                                authority.pins.queue_revision,
                            )
                        })
                        .ok_or_else(|| ConversationInputError::StaleRevision {
                            input_id: identity.input_id.clone(),
                        })
                },
            )
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    pub async fn reorder_conversation_inputs(
        self: &Arc<Self>,
        address: &ConversationInputAddress,
        expected_queue_revision: u64,
        input_ids: Vec<String>,
    ) -> Result<u64, ConversationInputError> {
        let permit = PROCESS_CHAT_EVENT_IO
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| ConversationInputError::Validation(error.to_string()))?;
        let log = Arc::clone(self);
        let address = address.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            log.with_conversation_input_authority(&address, false, None, |authority, stream_id| {
                let current_ids = conversation_input_order_from_authority(authority);
                if authority.pins.queue_revision != expected_queue_revision {
                    return Err(ConversationInputError::StaleRevision {
                        input_id: "queue-order".to_string(),
                    });
                }
                if has_duplicate_ids(&input_ids)
                    || input_ids.len() != current_ids.len()
                    || input_ids
                        .iter()
                        .any(|input_id| !current_ids.contains(input_id))
                {
                    return Err(ConversationInputError::Validation(
                        "reorder must contain every frontier input exactly once".to_string(),
                    ));
                }
                let anchor_id = input_ids.first().ok_or_else(|| {
                    ConversationInputError::Validation(
                        "reorder requires an input anchor".to_string(),
                    )
                })?;
                let anchor = authority
                    .pins
                    .conversation_inputs
                    .get(anchor_id)
                    .map(|entry| entry.projection.receipt.identity.clone())
                    .ok_or_else(|| ConversationInputError::StaleRevision {
                        input_id: "queue-order".to_string(),
                    })?;
                let root_turn_id = format!("queue-order:{}", uuid::Uuid::new_v4());
                log.append_conversation_input_event_locked(
                    authority,
                    stream_id,
                    &address,
                    &root_turn_id,
                    ChatDriverEvent::InputLifecycle(Box::new(ConversationInputFact::Reordered {
                        anchor,
                        input_ids,
                        reordered_at_ms: echo_agent::utils::time::now_millis(),
                    })),
                )?;
                Ok(authority.pins.queue_revision)
            })
        })
        .await
        .map_err(|error| ConversationInputError::Validation(error.to_string()))?
    }

    fn conversation_input_frontier_sync(
        &self,
        address: &ConversationInputAddress,
    ) -> Result<ConversationInputFrontier, ConversationInputError> {
        let selected_stream_id = stream_id(
            &address.workspace_id,
            Some(&address.conversation_id),
            &address.conversation_id,
        )?;
        let Some(cached) = self.stream_journal(&selected_stream_id, false)? else {
            return Ok(ConversationInputFrontier {
                queue_revision: 0,
                items: Vec::new(),
            });
        };
        let guard = lock_cached_stream(&cached);
        let Some(authority) = guard.as_ref() else {
            return Ok(ConversationInputFrontier {
                queue_revision: 0,
                items: Vec::new(),
            });
        };
        let items = authority
            .pins
            .queue_order
            .iter()
            .filter_map(|input_id| authority.pins.conversation_inputs.get(input_id))
            .filter(|entry| conversation_input_is_frontier(&entry.projection.receipt))
            .map(|entry| {
                normalized_conversation_input_projection(entry, authority.pins.queue_revision)
            })
            .collect();
        Ok(ConversationInputFrontier {
            queue_revision: authority.pins.queue_revision,
            items,
        })
    }

    fn validate_conversation_input_fact(
        &self,
        current: &ConversationInputProjection,
        fact: &ConversationInputFact,
    ) -> Result<(), ConversationInputError> {
        let identity = fact.identity();
        if let ConversationInputFact::Persisted {
            identity: next,
            payload,
        } = fact
            && next.input_id == current.receipt.identity.input_id
                && next.address == current.receipt.identity.address
                && next.revision == current.receipt.identity.revision.saturating_add(1)
                && next.payload_sha256 == payload.payload_sha256
                && next.payload_sha256 != current.payload.payload_sha256
                // Channel payloads carry the original account, context and
                // recovery intent. A GUI edit cannot erase that routing data.
                && current.payload.channel_binding.is_none()
                && payload.channel_binding.is_none()
                && current.receipt.is_dispatchable()
                && current.active_attempt.is_none()
        {
            return Ok(());
        }
        if current.receipt.identity != *identity {
            return Err(ConversationInputError::StaleRevision {
                input_id: identity.input_id.clone(),
            });
        }
        if let ConversationInputFact::Cancelled {
            attempt, drained, ..
        } = fact
        {
            if attempt.as_ref()
                != conversation_input_attempt_from_receipt(&current.receipt).as_ref()
            {
                return Err(ConversationInputError::StaleAttempt {
                    input_id: identity.input_id.clone(),
                });
            }
            if *drained != current.receipt.drained
                && current.receipt.phase != ConversationInputPhase::RecoveryRequired
            {
                return Err(ConversationInputError::StaleAttempt {
                    input_id: identity.input_id.clone(),
                });
            }
            if current.receipt.is_dispatchable()
                || matches!(
                    current.receipt.phase,
                    ConversationInputPhase::AttemptStarted
                        | ConversationInputPhase::MailboxAccepted
                        | ConversationInputPhase::Drained
                        | ConversationInputPhase::RecoveryRequired
                )
            {
                return Ok(());
            }
            return Err(ConversationInputError::NotDispatchable {
                input_id: identity.input_id.clone(),
            });
        }
        if let ConversationInputFact::Reordered { input_ids, .. } = fact {
            if has_duplicate_ids(input_ids) || input_ids.is_empty() {
                return Err(ConversationInputError::Validation(
                    "typed reorder must contain unique inputs".to_string(),
                ));
            }
            return Ok(());
        }
        let attempt = match fact {
            ConversationInputFact::AttemptStarted { attempt, .. }
            | ConversationInputFact::TaskRunTargetBound { attempt, .. }
            | ConversationInputFact::DriverAccepted { attempt, .. }
            | ConversationInputFact::MailboxAccepted { attempt, .. }
            | ConversationInputFact::Drained { attempt, .. }
            | ConversationInputFact::TurnSettled { attempt, .. }
            | ConversationInputFact::Deferred { attempt, .. }
            | ConversationInputFact::RecoveryRequired { attempt, .. } => attempt,
            ConversationInputFact::Persisted { .. }
            | ConversationInputFact::Reordered { .. }
            | ConversationInputFact::RecoveryUncertain { .. }
            | ConversationInputFact::Cancelled { .. } => {
                return Ok(());
            }
        };
        if current.receipt.attempt != Some(attempt.attempt)
            || current.receipt.attempt_id.as_deref() != Some(attempt.attempt_id.as_str())
            || current.receipt.turn_id.as_deref() != Some(attempt.turn_id.as_str())
        {
            return Err(ConversationInputError::StaleAttempt {
                input_id: identity.input_id.clone(),
            });
        }
        if let ConversationInputFact::TaskRunTargetBound { run_id, .. } = fact {
            if current.claimed_before_current && current.task_target.is_none() {
                return Err(ConversationInputError::Validation(
                    "旧输入已有claim而任务去向未知，保留待恢复，禁止改绑".to_string(),
                ));
            }
            if current.task_target.as_ref().is_some_and(|target| {
                target.run_id != *run_id
                    || target.turn_id != attempt.turn_id
                    || target.identity != attempt.identity
            }) {
                return Err(ConversationInputError::Validation(
                    "原输入已绑定其它任务、轮次或源版本，保留待恢复".to_string(),
                ));
            }
            if run_id.trim().is_empty() {
                return Err(ConversationInputError::Validation(
                    "原输入任务去向为空".to_string(),
                ));
            }
        }
        let valid = match fact {
            ConversationInputFact::TaskRunTargetBound { .. } => {
                current.receipt.phase == ConversationInputPhase::AttemptStarted
            }
            ConversationInputFact::DriverAccepted { .. }
            | ConversationInputFact::MailboxAccepted { .. } => {
                current.receipt.phase == ConversationInputPhase::AttemptStarted
            }
            ConversationInputFact::Drained { .. } => {
                current.receipt.phase == ConversationInputPhase::MailboxAccepted
            }
            ConversationInputFact::TurnSettled { drained, .. } => {
                ((*drained
                    && matches!(
                        current.receipt.phase,
                        ConversationInputPhase::MailboxAccepted
                            | ConversationInputPhase::Drained
                            | ConversationInputPhase::RecoveryRequired
                    ))
                    || (!*drained
                        && matches!(
                            current.receipt.phase,
                            ConversationInputPhase::AttemptStarted
                                | ConversationInputPhase::MailboxAccepted
                        )))
                    && *drained == current.receipt.drained
            }
            ConversationInputFact::Deferred { .. } => {
                current.receipt.phase == ConversationInputPhase::AttemptStarted
            }
            ConversationInputFact::RecoveryRequired { drained, .. } => {
                matches!(
                    current.receipt.phase,
                    ConversationInputPhase::AttemptStarted
                        | ConversationInputPhase::MailboxAccepted
                        | ConversationInputPhase::Drained
                ) && (!current.receipt.drained || *drained)
            }
            ConversationInputFact::AttemptStarted { .. } => current.receipt.is_dispatchable(),
            ConversationInputFact::Persisted { .. }
            | ConversationInputFact::Reordered { .. }
            | ConversationInputFact::RecoveryUncertain { .. }
            | ConversationInputFact::Cancelled { .. } => true,
        };
        if valid {
            Ok(())
        } else {
            Err(ConversationInputError::StaleAttempt {
                input_id: identity.input_id.clone(),
            })
        }
    }

    fn touch_stream(&self, stream_id: &str) {
        let mut access = self
            .stream_access
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        access.retain(|cached| cached != stream_id);
        access.push_back(stream_id.to_string());
    }

    fn evict_inactive_streams(&self, protected_stream: Option<&str>) {
        let mut access = self
            .stream_access
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut attempts = access.len();
        while access.len() > MAX_CACHED_STREAMS && attempts > 0 {
            attempts = attempts.saturating_sub(1);
            let Some(candidate) = access.pop_front() else {
                break;
            };
            if protected_stream == Some(candidate.as_str()) {
                access.push_back(candidate);
                continue;
            }
            let Some(cached) = self.streams.get(&candidate) else {
                continue;
            };
            let can_evict = cached.value().try_lock().is_ok();
            drop(cached);
            if can_evict {
                self.streams.remove(&candidate);
            } else {
                access.push_back(candidate);
            }
        }
    }

    fn forget_stream(&self, stream_id: &str) {
        // Deletion must invalidate every holder of this conversation: an origin,
        // reader or read cursor keeps the cell alive, and a stale authority would
        // otherwise recreate rows that were just deleted.
        if let Some((_, cached)) = self.streams.remove(stream_id) {
            *lock_cached_stream(&cached) = None;
        }
        self.stream_access
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|cached| cached != stream_id);
    }

    #[cfg(test)]
    fn with_orphan_recovery_pause(
        mut self,
        pause: Arc<(std::sync::Barrier, std::sync::Barrier)>,
    ) -> Self {
        self.orphan_recovery_pause = Some(pause);
        self
    }

    fn conversation_write_gate(&self, stream: &str) -> Result<Arc<Mutex<()>>, ChatEventLogError> {
        type GateKey = (PathBuf, String, String);
        type GateRegistry = Mutex<HashMap<GateKey, Weak<Mutex<()>>>>;
        static GATES: OnceLock<GateRegistry> = OnceLock::new();
        let database = self.store.get()?.database();
        let key = (
            database.path().to_path_buf(),
            database.database_id().to_string(),
            stream.to_string(),
        );
        let mut registry = GATES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = registry.get(&key).and_then(Weak::upgrade) {
            return Ok(gate);
        }
        let gate = Arc::new(Mutex::new(()));
        registry.insert(key, Arc::downgrade(&gate));
        Ok(gate)
    }

    /// Open (or reuse) the cached authority of one conversation.
    ///
    /// `create` only decides whether an unknown conversation is materialised; a
    /// read of an unknown conversation returns `None` instead of writing.
    fn stream_journal(
        &self,
        stream_id: &str,
        create: bool,
    ) -> Result<Option<CachedStreamJournal>, ChatEventLogError> {
        let (workspace_id, conversation_id) = address_from_stream_id(stream_id)?;
        let Ok(store) = self.cache_store.get().cloned() else {
            return Ok(None);
        };
        if let Some(existing) = self.streams.get(stream_id) {
            let cached = Arc::clone(existing.value());
            drop(existing);
            let mut guard = lock_cached_stream(&cached);
            if let Some(authority) = guard.as_ref()
                && store
                    .current_generation(&workspace_id, &conversation_id)?
                    .as_ref()
                    != Some(authority.journal.journal_identity())
            {
                *guard = None;
            }
            match guard.as_mut() {
                Some(authority) => {
                    authority.journal.refresh()?;
                    // Native read cursors can refresh metadata independently.
                    // Compare the fold's own position, not the previous head.
                    if authority.pins.cursor != authority.journal.last_sequence() {
                        authority.pins = RetentionPins::recover(&authority.journal)?;
                    }
                }
                None => {
                    *guard = Some(open_stream_authority(
                        &store,
                        stream_id,
                        &workspace_id,
                        &conversation_id,
                        self.retention,
                        create,
                    )?);
                }
            }
            drop(guard);
            self.touch_stream(stream_id);
            self.evict_inactive_streams(Some(stream_id));
            return Ok(Some(cached));
        }
        if !create && !store.scope_exists(&workspace_id, &conversation_id)? {
            return Ok(None);
        }
        let cached = Arc::new(Mutex::new(Some(open_stream_authority(
            &store,
            stream_id,
            &workspace_id,
            &conversation_id,
            self.retention,
            create,
        )?)));
        self.streams
            .insert(stream_id.to_string(), Arc::clone(&cached));
        self.touch_stream(stream_id);
        self.evict_inactive_streams(Some(stream_id));
        Ok(Some(cached))
    }

    fn enumerate_active_streams(&self) -> Result<Vec<EnumeratedStream>, ChatEventLogError> {
        self.store
            .get()?
            .active_control_scopes()?
            .into_iter()
            .map(|scope| {
                Ok(EnumeratedStream {
                    stream_id: stream_id(
                        &scope.workspace_id,
                        Some(&scope.conversation_id),
                        &scope.conversation_id,
                    )?,
                    workspace_id: scope.workspace_id,
                    conversation_id: scope.conversation_id,
                })
            })
            .collect()
    }

    /// Enumerate every retained conversation address of this database.
    ///
    /// Discovery reads the current business rows (`chat_change`, `chat_control`,
    /// `chat_turn`, `chat_publication`) instead of walking journal directories, so
    /// an unreadable conversation is reported through its own row read and never
    /// hides the others.
    #[cfg(any(feature = "channels", test))]
    fn enumerate_streams_isolated_with_status(
        &self,
    ) -> Result<(Vec<EnumeratedStream>, bool), ChatEventLogError> {
        let store = self.store.get()?;
        let scopes = match store.enumerate_scopes() {
            Ok(scopes) => scopes,
            Err(error) => {
                tracing::warn!(%error, "chat conversation discovery failed");
                return Ok((Vec::new(), false));
            }
        };
        let mut streams = Vec::with_capacity(scopes.len());
        for scope in scopes {
            let Ok(stream_id) = stream_id(
                &scope.workspace_id,
                Some(&scope.conversation_id),
                &scope.conversation_id,
            ) else {
                continue;
            };
            streams.push(EnumeratedStream {
                stream_id,
                workspace_id: scope.workspace_id,
                conversation_id: scope.conversation_id,
            });
        }
        Ok((streams, true))
    }
}

/// Decode the workspace/conversation address a stream id was built from.
/// Materialise the authority of one conversation from the business tables.
///
/// This is the SQLite replacement for the removed file-journal constructor:
/// the change rows come from `chat_change`, the retained pins are recovered
/// from `chat_control` current rows, and no directory is created or read.
fn open_stream_authority(
    store: &ChatEventStore,
    stream_id: &str,
    workspace_id: &str,
    conversation_id: &str,
    _retention: ChatEventRetention,
    may_create_generation: bool,
) -> Result<StreamAuthority, ChatEventLogError> {
    let journal = ChatChangeAuthority::open(
        store.clone(),
        workspace_id,
        conversation_id,
        may_create_generation,
    )?;
    let pins = RetentionPins::recover(&journal)?;
    #[cfg(any(test, feature = "channels"))]
    let channel_readers = shared_channel_reader_pins(store, stream_id, journal.journal_identity());
    Ok(StreamAuthority {
        expected_stream_id: stream_id.to_string(),
        workspace_id: workspace_id.to_string(),
        conversation_id: conversation_id.to_string(),
        journal,
        pins,
        #[cfg(any(test, feature = "channels"))]
        channel_readers,
        #[cfg(any(test, feature = "channels"))]
        weixin_control_active: false,
    })
}

/// Decode the workspace/conversation address a stream id was built from.
fn address_from_stream_id(stream_id: &str) -> Result<(String, String), ChatEventLogError> {
    serde_json::from_str::<(String, String)>(stream_id).map_err(|error| {
        ChatEventLogError::InvalidIdentity(format!(
            "chat stream id {stream_id} is not a conversation address: {error}"
        ))
    })
}

/// `conversation_id` when the turn belongs to a product conversation.
///
/// A turn without a conversation is addressed by its root turn id, which is the
/// same key the former `(workspace, root_turn)` stream used.
fn conversation_address<'a>(conversation_id: Option<&'a str>, root_turn_id: &'a str) -> &'a str {
    conversation_id.unwrap_or(root_turn_id)
}

// Weixin control admissions are ordinary delivery rows: the business state is
// the `echo_agent_delivery` row set, so a restart reconciles from those rows and
// never replays a control journal.
#[cfg(any(test, feature = "channels"))]
type WeixinControlClaim = echo_agent::delivery::DeliveryClaim<String, String>;

#[cfg(any(test, feature = "channels"))]
pub(crate) enum WeixinControlAdmission {
    Execute(Box<WeixinControlLease>),
    Handled,
    TerminalRejected,
    RecoveryRequired,
    InFlight,
}

#[cfg(any(test, feature = "channels"))]
pub(crate) struct WeixinControlLease {
    cached: CachedStreamJournal,
    store: Arc<echo_agent::delivery::SqliteDeliveryStore<String, String>>,
    root: String,
    claim: WeixinControlClaim,
}

#[cfg(any(test, feature = "channels"))]
impl Drop for WeixinControlLease {
    fn drop(&mut self) {
        if let Some(authority) = lock_cached_stream(&self.cached).as_mut() {
            authority.weixin_control_active = false;
        }
    }
}

#[cfg(any(test, feature = "channels"))]
fn control_error(error: impl std::fmt::Display) -> ChatEventLogError {
    ChatEventLogError::InvalidEvent(format!("Weixin control delivery: {error}"))
}

impl ChatEventLog {
    #[cfg(any(test, feature = "channels"))]
    fn weixin_control_store(
        &self,
        workspace: &str,
        conversation: &str,
    ) -> Result<Arc<echo_agent::delivery::SqliteDeliveryStore<String, String>>, ChatEventLogError>
    {
        let database = self.store.get()?.database().clone();
        Ok(Arc::new(echo_agent::delivery::SqliteDeliveryStore::<
            String,
            String,
        >::new(
            database,
            workspace,
            conversation.to_string(),
            conversation.to_string(),
        )))
    }

    /// Admit one provider control message exactly once.
    ///
    /// The claim is a conditional update on the current delivery row: an attempt
    /// whose effect already started is never re-executed, and a terminal outcome
    /// is reported back instead of being retried.
    #[cfg(any(test, feature = "channels"))]
    pub(crate) fn claim_weixin_control(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
        payload_hash: &str,
    ) -> Result<WeixinControlAdmission, ChatEventLogError> {
        use echo_agent::delivery::{
            DeliveryClaim, DeliveryEnvelope, DeliveryOutcome, DeliverySettlement, DeliveryStore,
            DeliveryTransition,
        };
        let selected_stream_id = stream_id(workspace, Some(conversation), root)?;
        let Some(cached) = self.stream_journal(&selected_stream_id, true)? else {
            return Err(control_error("missing conversation authority"));
        };
        {
            let mut guard = lock_cached_stream(&cached);
            let authority = guard
                .as_mut()
                .ok_or_else(|| control_error("removed conversation authority"))?;
            if authority.weixin_control_active {
                return Ok(WeixinControlAdmission::InFlight);
            }
            authority.weixin_control_active = true;
        }
        let store = self.weixin_control_store(workspace, conversation)?;
        let admission = (|| -> Result<WeixinControlAdmission, ChatEventLogError> {
            let existing = store.record(root).map_err(control_error)?;
            if let Some(record) = existing {
                if record.route != conversation || record.payload != payload_hash {
                    return Err(control_error(
                        "provider message identity reused with a different control payload",
                    ));
                }
                match record.outcome {
                    Some(DeliveryOutcome::Completed) => return Ok(WeixinControlAdmission::Handled),
                    Some(DeliveryOutcome::Dropped) => {
                        return Ok(WeixinControlAdmission::TerminalRejected);
                    }
                    Some(DeliveryOutcome::OutcomeUnknown) => {
                        return Ok(WeixinControlAdmission::RecoveryRequired);
                    }
                    _ => {}
                }
                if let Some(started_at) = record.effect_started_at {
                    let claim = DeliveryClaim {
                        message_id: record.message_id,
                        route: record.route,
                        payload: record.payload,
                        attempt_id: record
                            .attempt_id
                            .ok_or_else(|| control_error("effect has no attempt"))?,
                        attempt: record.attempt,
                        claimed_at: record.claimed_at.unwrap_or(started_at),
                    };
                    store
                        .transition(
                            &claim,
                            DeliveryTransition::settled(DeliverySettlement::terminal(
                                Some(root.to_string()),
                                DeliveryOutcome::OutcomeUnknown,
                                None,
                                Some(
                                    "Original control owner ended without a durable result; explicit recovery is required"
                                        .to_string(),
                                ),
                                None,
                            )),
                            Utc::now(),
                        )
                        .map_err(control_error)?;
                    return Ok(WeixinControlAdmission::RecoveryRequired);
                }
            } else {
                store
                    .enqueue(
                        DeliveryEnvelope::new(
                            root.to_string(),
                            conversation.to_string(),
                            payload_hash.to_string(),
                        ),
                        Utc::now(),
                    )
                    .map_err(control_error)?;
            }
            let claim = store
                .claim_next(Utc::now())
                .map_err(control_error)?
                .ok_or_else(|| control_error("control cannot be claimed"))?;
            store
                .transition(
                    &claim,
                    DeliveryTransition::effect_started(root.to_string()),
                    Utc::now(),
                )
                .map_err(control_error)?;
            Ok(WeixinControlAdmission::Execute(Box::new(
                WeixinControlLease {
                    cached: Arc::clone(&cached),
                    store: Arc::clone(&store),
                    root: root.to_string(),
                    claim,
                },
            )))
        })();
        if !matches!(admission, Ok(WeixinControlAdmission::Execute(_)))
            && let Some(authority) = lock_cached_stream(&cached).as_mut()
        {
            authority.weixin_control_active = false;
        }
        admission
    }
}

#[cfg(any(test, feature = "channels"))]
impl WeixinControlLease {
    pub(crate) fn complete(&self) -> Result<(), ChatEventLogError> {
        self.finish(echo_agent::delivery::DeliveryOutcome::Completed, None)
    }

    pub(crate) fn reject_with_reason(&self, reason: String) -> Result<(), ChatEventLogError> {
        self.finish(echo_agent::delivery::DeliveryOutcome::Dropped, Some(reason))
    }

    pub(crate) fn recovery_required(&self, reason: String) -> Result<(), ChatEventLogError> {
        self.finish(
            echo_agent::delivery::DeliveryOutcome::OutcomeUnknown,
            Some(reason),
        )
    }

    /// Only the original effect owner may prove that no business operation was
    /// admitted. Deferring clears the conservative effect marker and permits the
    /// SAME message/payload retry.
    pub(crate) fn defer(&self, reason: String) -> Result<(), ChatEventLogError> {
        use echo_agent::delivery::{DeliveryStore, DeliveryTransition};
        self.store
            .transition(
                &self.claim,
                DeliveryTransition::deferred(reason, Utc::now()),
                Utc::now(),
            )
            .map_err(control_error)?;
        Ok(())
    }

    fn finish(
        &self,
        outcome: echo_agent::delivery::DeliveryOutcome,
        reason: Option<String>,
    ) -> Result<(), ChatEventLogError> {
        use echo_agent::delivery::{DeliverySettlement, DeliveryStore, DeliveryTransition};
        self.store
            .transition(
                &self.claim,
                DeliveryTransition::settled(DeliverySettlement::terminal(
                    Some(self.root.clone()),
                    outcome,
                    None,
                    reason,
                    None,
                )),
                Utc::now(),
            )
            .map_err(control_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod weixin_control_tests {
    use super::*;
    use echo_agent::state::delivery::DeliveryStore as _;
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn original_control_is_not_executed_twice_while_active_or_after_completion() -> TestResult {
        let root = tempfile::tempdir()?;
        let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        let WeixinControlAdmission::Execute(lease) =
            log.claim_weixin_control("workspace", "account-peer", "control:1", "payload-hash")?
        else {
            return Err("first request did not own execution".into());
        };
        assert!(matches!(
            log.claim_weixin_control("workspace", "account-peer", "control:1", "payload-hash")?,
            WeixinControlAdmission::InFlight
        ));
        lease.complete()?;
        drop(lease);
        assert!(matches!(
            log.claim_weixin_control("workspace", "account-peer", "control:1", "payload-hash")?,
            WeixinControlAdmission::Handled
        ));
        assert!(
            log.claim_weixin_control(
                "workspace",
                "account-peer",
                "control:1",
                "different-payload"
            )
            .is_err()
        );
        drop(log);
        let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        assert!(matches!(
            reopened.claim_weixin_control(
                "workspace",
                "account-peer",
                "control:1",
                "payload-hash"
            )?,
            WeixinControlAdmission::Handled
        ));
        Ok(())
    }

    #[test]
    fn original_no_admission_proof_survives_restart_and_retries_only_same_payload() -> TestResult {
        let root = tempfile::tempdir()?;
        let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        let WeixinControlAdmission::Execute(lease) = log.claim_weixin_control(
            "workspace",
            "account-peer",
            "control:deferred",
            "original-payload",
        )?
        else {
            return Err("first request did not own execution".into());
        };
        lease.defer("Original foreground owner reported Busy before admission".to_string())?;
        drop(lease);
        drop(log);
        let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        assert!(
            reopened
                .claim_weixin_control(
                    "workspace",
                    "account-peer",
                    "control:deferred",
                    "conflicting-payload",
                )
                .is_err()
        );
        let WeixinControlAdmission::Execute(retry) = reopened.claim_weixin_control(
            "workspace",
            "account-peer",
            "control:deferred",
            "original-payload",
        )?
        else {
            return Err(
                "same original payload was not retryable after durable no-admission".into(),
            );
        };
        retry.complete()?;
        drop(retry);
        assert!(matches!(
            reopened.claim_weixin_control(
                "workspace",
                "account-peer",
                "control:deferred",
                "original-payload",
            )?,
            WeixinControlAdmission::Handled
        ));
        Ok(())
    }

    #[test]
    fn original_unknown_result_is_durable_before_recovery_observation() -> TestResult {
        let root = tempfile::tempdir()?;
        let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        let WeixinControlAdmission::Execute(lease) = log.claim_weixin_control(
            "workspace",
            "account-peer",
            "control:unknown",
            "original-payload",
        )?
        else {
            return Err("first request did not own execution".into());
        };
        lease.recovery_required(
            "Original cancellation owner could not confirm settlement".to_string(),
        )?;
        // 表语义替代：控制事实的耐久权威是 `echo_agent_delivery` 当前行，
        // 不再写进 chat change 日志。
        let store = log.weixin_control_store("workspace", "account-peer")?;
        let record = store
            .record("control:unknown")?
            .ok_or("delivery row missing")?;
        assert_eq!(
            record.outcome,
            Some(echo_agent::state::delivery::DeliveryOutcome::OutcomeUnknown),
            "an unknown original result must be durable as its own current row"
        );
        assert!(
            record.terminal,
            "an unknown outcome is a settled recovery point, not a retryable effect"
        );
        let replay = log.replay("workspace", Some("account-peer"), "control:unknown", 0)?;
        assert!(
            !replay
                .events
                .iter()
                .any(|event| matches!(&event.payload, ChatDriverEvent::WeixinControlDelivery(_))),
            "control facts must never be replayed as chat events"
        );
        drop(lease);
        drop(log);
        let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        assert!(matches!(
            reopened.claim_weixin_control(
                "workspace",
                "account-peer",
                "control:unknown",
                "original-payload",
            )?,
            WeixinControlAdmission::RecoveryRequired
        ));
        Ok(())
    }

    #[test]
    fn rejected_control_stays_rejected_on_provider_replay() -> TestResult {
        let root = tempfile::tempdir()?;
        let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        let WeixinControlAdmission::Execute(lease) = log.claim_weixin_control(
            "workspace",
            "account-peer",
            "control:rejected",
            "payload-hash",
        )?
        else {
            return Err("first request did not own execution".into());
        };
        lease.reject_with_reason("original provider rejected the control".to_string())?;
        drop(lease);
        drop(log);
        let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        assert!(matches!(
            reopened.claim_weixin_control(
                "workspace",
                "account-peer",
                "control:rejected",
                "payload-hash"
            )?,
            WeixinControlAdmission::TerminalRejected
        ));
        Ok(())
    }

    #[test]
    fn dropped_effect_owner_requires_durable_recovery_without_replay() -> TestResult {
        let root = tempfile::tempdir()?;
        let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        let WeixinControlAdmission::Execute(lease) =
            log.claim_weixin_control("workspace", "account-peer", "control:2", "payload-hash")?
        else {
            return Err("first request did not own execution".into());
        };
        // Simulate cancellation after effect start / before the completion append.
        drop(lease);
        drop(log);
        let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        assert!(matches!(
            reopened.claim_weixin_control(
                "workspace",
                "account-peer",
                "control:2",
                "payload-hash"
            )?,
            WeixinControlAdmission::RecoveryRequired
        ));
        let store = reopened.weixin_control_store("workspace", "account-peer")?;
        let record = store.record("control:2")?.ok_or("delivery row missing")?;
        assert_eq!(
            record.outcome,
            Some(echo_agent::state::delivery::DeliveryOutcome::OutcomeUnknown),
            "a dropped effect owner must leave its unknown result durable"
        );
        let replay = reopened.replay("workspace", Some("account-peer"), "control:2", 0)?;
        assert!(
            !replay
                .events
                .iter()
                .any(|event| matches!(&event.payload, ChatDriverEvent::WeixinControlDelivery(_))),
            "control facts are delivery rows, never replayed chat events"
        );
        assert!(matches!(
            reopened.claim_weixin_control(
                "workspace",
                "account-peer",
                "control:2",
                "payload-hash"
            )?,
            WeixinControlAdmission::RecoveryRequired
        ));
        Ok(())
    }

    #[tokio::test]
    async fn mixed_data_prefix_and_control_roots_keep_the_same_physical_authority() -> TestResult {
        use crate::conversation_input::{
            ChannelExecutionIntent, ChannelInputBinding, FrozenChannelContext,
        };
        let root = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention::default(),
        )?);
        let address = ConversationInputAddress {
            workspace_id: "global".to_string(),
            conversation_id: "account-peer".to_string(),
        };
        for ordinal in 0..40 {
            let input = format!("input-{ordinal}");
            let payload = ConversationInputPayload::new_for_channel(
                &address,
                format!("原输入 {ordinal}"),
                Vec::new(),
                None,
                ChannelInputBinding {
                    version: 1,
                    channel_id: "weixin".to_string(),
                    account_id: "account".to_string(),
                    credential_generation: "original-generation".to_string(),
                    peer_id: "peer".to_string(),
                    provider_message_id: format!("provider-{ordinal}"),
                    workspace_generation: "global".to_string(),
                    context: FrozenChannelContext::Absent,
                    execution: ChannelExecutionIntent::Chat,
                },
            )?;
            log.submit_conversation_input(address.clone(), input, payload)
                .await?;
        }
        let physical = stream_id("global", Some("account-peer"), "control:first")?;
        assert_eq!(
            physical,
            stream_id("global", Some("account-peer"), "input-0")?
        );
        let WeixinControlAdmission::Execute(first) =
            log.claim_weixin_control("global", "account-peer", "control:first", "digest:first")?
        else {
            return Err("首个控制没有实际 claim".into());
        };
        // 同一物理 stream 在控制效果后仍可能写普通 turn，不能制造 reducer sequence gap。
        log.append(
            "global",
            Some("account-peer"),
            "ordinary-turn",
            ChatDriverEvent::TurnStatus {
                status: "completed".to_string(),
            },
        )?;
        first.complete()?;
        drop(first);
        let WeixinControlAdmission::Execute(second) =
            log.claim_weixin_control("global", "account-peer", "control:second", "digest:second")?
        else {
            return Err("第二控制被其它 root 的记录遮蔽".into());
        };
        second.reject_with_reason("原控制明确拒绝".to_string())?;
        drop(second);
        assert_eq!(
            log.conversation_input_frontier(&address).await?.items.len(),
            40
        );
        drop(log);

        let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        assert!(matches!(
            reopened.claim_weixin_control(
                "global",
                "account-peer",
                "control:first",
                "digest:first"
            )?,
            WeixinControlAdmission::Handled
        ));
        assert!(matches!(
            reopened.claim_weixin_control(
                "global",
                "account-peer",
                "control:second",
                "digest:second"
            )?,
            WeixinControlAdmission::TerminalRejected
        ));
        assert!(
            reopened
                .claim_weixin_control("global", "account-peer", "control:first", "changed-digest")
                .is_err()
        );
        let history = reopened.replay("global", Some("account-peer"), "control:first", 0)?;
        assert_eq!(
            history
                .events
                .iter()
                .filter(|event| matches!(&event.payload, ChatDriverEvent::InputLifecycle(_)))
                .count(),
            40
        );
        assert!(
            history
                .events
                .iter()
                .any(|event| event.root_turn_id == "ordinary-turn")
        );
        Ok(())
    }

    /// 表语义替代：原来要求“同一 control root 的其它事件种类必须让 claim 失败”，
    /// 因为控制事实和 chat 事件曾共用一个 journal。现在控制事实只在
    /// `echo_agent_delivery`，两者是不同命名空间：claim 不得读取/改写 chat 历史，
    /// 控制事实也不得以 chat 事件身份出现。
    #[test]
    fn same_root_chat_event_never_becomes_or_blocks_a_control_fact() -> TestResult {
        let root = tempfile::tempdir()?;
        let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
        log.append(
            "workspace",
            Some("account-peer"),
            "control:collision",
            ChatDriverEvent::TurnStatus {
                status: "completed".to_string(),
            },
        )?;
        let before = log.replay("workspace", Some("account-peer"), "control:collision", 0)?;
        let WeixinControlAdmission::Execute(lease) =
            log.claim_weixin_control("workspace", "account-peer", "control:collision", "digest")?
        else {
            return Err("a chat event at the same root must not be read as control history".into());
        };
        lease.complete()?;
        drop(lease);
        let after = log.replay("workspace", Some("account-peer"), "control:collision", 0)?;
        assert_eq!(
            before.events.len(),
            after.events.len(),
            "claiming a control must not append chat changes"
        );
        assert!(
            !after
                .events
                .iter()
                .any(|event| matches!(&event.payload, ChatDriverEvent::WeixinControlDelivery(_)))
        );
        let store = log.weixin_control_store("workspace", "account-peer")?;
        assert!(
            store.record("control:collision")?.is_some(),
            "the control fact lives in the delivery row"
        );
        Ok(())
    }
}

#[cfg(test)]
mod channel_recovery_tests {
    use super::*;
    use crate::conversation_input::{
        ChannelExecutionIntent, ChannelInputBinding, FrozenChannelContext,
    };

    fn address(conversation: &str) -> ConversationInputAddress {
        ConversationInputAddress {
            workspace_id: "global".into(),
            conversation_id: conversation.into(),
        }
    }
    fn payload(
        address: &ConversationInputAddress,
        provider: &str,
    ) -> Result<ConversationInputPayload, ConversationInputError> {
        ConversationInputPayload::new_for_channel(
            address,
            "原输入🙂".into(),
            Vec::new(),
            None,
            ChannelInputBinding {
                version: 1,
                channel_id: "weixin".into(),
                account_id: "account".into(),
                credential_generation: "generation".into(),
                peer_id: "peer".into(),
                provider_message_id: provider.into(),
                workspace_generation: "global".into(),
                context: FrozenChannelContext::Absent,
                execution: ChannelExecutionIntent::Chat,
            },
        )
    }

    #[tokio::test]
    async fn native_cursor_metadata_refresh_does_not_hide_new_current_inputs()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let first = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention::default(),
        )?);
        let second = Arc::new(ChatEventLog::from_database(
            first.store.get()?.database().clone(),
        )?);
        let target = address("native-cursor-and-input-cache");
        first
            .submit_conversation_input(
                target.clone(),
                "input-a".into(),
                payload(&target, "provider-a")?,
            )
            .await?;
        let stream = stream_id(
            &target.workspace_id,
            Some(&target.conversation_id),
            &target.conversation_id,
        )?;
        let cached = first
            .stream_journal(&stream, false)?
            .ok_or("cached authority missing")?;
        let identity = {
            let guard = lock_cached_stream(&cached);
            guard
                .as_ref()
                .ok_or("authority missing")?
                .journal
                .journal_identity()
                .clone()
        };
        let cursor = NativeHistoryReadCursor {
            stream_id: stream,
            cached,
            journal_identity: identity,
            head: 1,
        };
        second
            .submit_conversation_input(
                target.clone(),
                "input-b".into(),
                payload(&target, "provider-b")?,
            )
            .await?;
        let cancel = echo_agent::agent::CancellationToken::new();
        let NativeHistoryReadStep::Pending(cursor) = first.native_history_publication_read_step(
            &target.workspace_id,
            &target.conversation_id,
            &[],
            Some(cursor),
            &cancel,
        )?
        else {
            return Err("old current read did not rebase".into());
        };
        assert!(matches!(
            first.native_history_publication_read_step(
                &target.workspace_id,
                &target.conversation_id,
                &[],
                Some(cursor),
                &cancel
            )?,
            NativeHistoryReadStep::Ready(_)
        ));
        assert_eq!(
            first
                .conversation_input_frontier(&target)
                .await?
                .items
                .len(),
            2,
            "a metadata-only native refresh must not make the older input fold appear current"
        );
        Ok(())
    }

    #[tokio::test]
    async fn pruning_change_history_keeps_live_input_dispatchable()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention {
                segment_rollover_bytes: 1,
                max_segments: 1,
                max_replay_events: 1,
            },
        )?);
        let target = address("current-input-survives-retention");
        log.submit_conversation_input(
            target.clone(),
            "original-input".into(),
            payload(&target, "original-provider")?,
        )
        .await?;
        for _ in 0..5 {
            log.append(
                &target.workspace_id,
                Some(&target.conversation_id),
                "another-turn",
                ChatDriverEvent::TurnStatus {
                    status: "running".into(),
                },
            )?;
        }
        assert!(
            log.store
                .get()?
                .earliest_change_position(&target.workspace_id, &target.conversation_id)?
                .is_some_and(|floor| floor > 1)
        );
        let started = log
            .start_next_conversation_input(&target, "original-turn".into())
            .await?
            .ok_or("pending current input vanished after history pruning")?;
        assert_eq!(started.receipt.identity.input_id, "original-input");
        Ok(())
    }

    #[tokio::test]
    async fn shared_owner_logs_refresh_input_queue_and_started_attempts()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let first = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention::default(),
        )?);
        let database = first.store.get()?.database().clone();
        let second = Arc::new(ChatEventLog::from_database(database)?);
        let target = address("shared-owner-conversation");
        first
            .submit_conversation_input(
                target.clone(),
                "input-a".into(),
                payload(&target, "provider-a")?,
            )
            .await?;
        assert_eq!(
            second
                .conversation_input_frontier(&target)
                .await?
                .items
                .len(),
            1
        );
        first
            .submit_conversation_input(
                target.clone(),
                "input-b".into(),
                payload(&target, "provider-b")?,
            )
            .await?;
        assert_eq!(
            second
                .conversation_input_frontier(&target)
                .await?
                .items
                .len(),
            2,
            "a cached log must reload current controls after another log commits"
        );
        second
            .submit_conversation_input(
                target.clone(),
                "input-c".into(),
                payload(&target, "provider-c")?,
            )
            .await?;
        let frontier = first.conversation_input_frontier(&target).await?;
        assert_eq!(
            frontier
                .items
                .iter()
                .map(|item| item.receipt.identity.input_id.as_str())
                .collect::<Vec<_>>(),
            vec!["input-a", "input-b", "input-c"]
        );
        let started = second
            .start_next_conversation_input(&target, "turn-a".into())
            .await?
            .ok_or("the first input must start")?;
        assert_eq!(started.receipt.identity.input_id, "input-a");
        assert!(
            first
                .start_next_conversation_input(&target, "duplicate-turn".into())
                .await?
                .is_none(),
            "another log's started attempt must fence the queue"
        );
        let attempt = conversation_input_attempt_from_receipt(&started.receipt)
            .ok_or("started attempt identity missing")?;
        first
            .append_conversation_input_fact(ConversationInputFact::MailboxAccepted {
                attempt: attempt.clone(),
                accepted_at_ms: echo_agent::utils::time::now_millis(),
            })
            .await?;
        first
            .append_conversation_input_fact(ConversationInputFact::Drained {
                attempt,
                drained_at_ms: echo_agent::utils::time::now_millis(),
            })
            .await?;
        first
            .settle_conversation_input_turn(&target, "turn-a", ConversationInputOutcome::Dropped)
            .await?;
        let next = second
            .start_next_conversation_input(&target, "turn-b".into())
            .await?
            .ok_or("settlement must release the next input")?;
        assert_eq!(next.receipt.identity.input_id, "input-b");
        Ok(())
    }

    #[tokio::test]
    async fn stream_removed_after_discovery_is_not_a_complete_negative_lookup()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention::default(),
        )?);
        let good = address("surviving");
        let gone = address("removed");
        let saved = log
            .submit_conversation_input(
                good.clone(),
                "good".into(),
                payload(&good, "provider-good")?,
            )
            .await?;
        log.submit_conversation_input(
            gone.clone(),
            "gone".into(),
            payload(&gone, "provider-gone")?,
        )
        .await?;
        let (streams, complete) = log.enumerate_streams_isolated_with_status()?;
        assert!(complete);
        log.remove_conversation(&gone.workspace_id, &gone.conversation_id)?;
        let (items, complete) = log.channel_input_bindings_from_streams(streams, complete);
        assert!(
            !complete,
            "lost source authority cannot prove provider input absence"
        );
        assert_eq!(items.len(), 1);
        assert_eq!(
            items.first().map(|input| &input.receipt.identity),
            Some(&saved.identity)
        );
        log.prove_unclaimed_channel_input(saved.identity).await?;
        Ok(())
    }

    #[tokio::test]
    async fn clean_original_persisted_input_reopens_and_claims_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let target = address("conversation");
        let identity = {
            let log = Arc::new(ChatEventLog::open(
                root.path(),
                ChatEventRetention::default(),
            )?);
            log.submit_conversation_input(
                target.clone(),
                "original-input".into(),
                payload(&target, "provider")?,
            )
            .await?
            .identity
        };
        let log = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention::default(),
        )?);
        let proven = log.prove_unclaimed_channel_input(identity.clone()).await?;
        assert_eq!(proven.receipt.phase, ConversationInputPhase::Persisted);
        let claimed = log
            .start_selected_conversation_input_checked(
                identity.clone(),
                proven.receipt.queue_revision,
                "real-original-turn".into(),
                true,
                None,
            )
            .await?;
        assert_eq!(claimed.receipt.attempt, Some(1));
        assert!(
            log.prove_unclaimed_channel_input(identity.clone())
                .await
                .is_err()
        );
        assert!(
            log.start_selected_conversation_input_checked(
                identity,
                proven.receipt.queue_revision,
                "duplicate-turn".into(),
                true,
                None
            )
            .await
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn live_original_deferred_retry_is_distinct_from_lost_route_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention::default(),
        )?);
        let service = crate::conversation_input::ConversationInputService::new(log.clone());
        let target = address("same-live-owner");
        let saved = log
            .submit_conversation_input(
                target.clone(),
                "input".into(),
                payload(&target, "provider")?,
            )
            .await?;
        let first = log
            .start_selected_conversation_input_checked(
                saved.identity.clone(),
                saved.queue_revision,
                "first-admission".into(),
                false,
                None,
            )
            .await?;
        let deferred = service
            .deferred(
                first.active_attempt.ok_or("original attempt missing")?,
                "original live mailbox confirmed pre-effect deferral".into(),
            )
            .await?;
        assert!(
            log.start_selected_conversation_input_checked(
                saved.identity.clone(),
                deferred.queue_revision,
                "forbidden-recovered-retry".into(),
                true,
                None
            )
            .await
            .is_err()
        );
        let live = log
            .start_selected_conversation_input_checked(
                saved.identity,
                deferred.queue_revision,
                "same-original-owner-retry".into(),
                false,
                None,
            )
            .await?;
        assert_eq!(live.receipt.attempt, Some(2));
        Ok(())
    }

    #[tokio::test]
    async fn deferred_after_actual_claim_is_not_never_started_on_reopen()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let target = address("deferred");
        let identity = {
            let log = Arc::new(ChatEventLog::open(
                root.path(),
                ChatEventRetention::default(),
            )?);
            let service = crate::conversation_input::ConversationInputService::new(log.clone());
            let saved = log
                .submit_conversation_input(
                    target.clone(),
                    "input".into(),
                    payload(&target, "provider")?,
                )
                .await?;
            let claimed = service
                .dispatch_selected(
                    saved.identity.clone(),
                    saved.queue_revision,
                    "original-turn".into(),
                )
                .await?;
            let attempt = claimed.active_attempt.ok_or("original attempt missing")?;
            service
                .deferred(attempt, "actual previous admission was attempted".into())
                .await?;
            saved.identity
        };
        let log = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention::default(),
        )?);
        assert!(log.prove_unclaimed_channel_input(identity).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn stale_boot_observation_does_not_overwrite_a_new_live_claim()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention::default(),
        )?);
        let target = address("boot-live-race");
        let saved = log
            .submit_conversation_input(
                target.clone(),
                "input".into(),
                payload(&target, "provider")?,
            )
            .await?;
        let claimed = log
            .start_selected_conversation_input_checked(
                saved.identity.clone(),
                saved.queue_revision,
                "current-owner".into(),
                true,
                None,
            )
            .await?;
        log.mark_channel_input_uncertain_checked(
            saved.identity.clone(),
            Some(saved.queue_revision),
            "stale boot snapshot".into(),
        )
        .await?;
        let (items, complete) = log.channel_input_bindings().await?;
        assert!(complete);
        let current = items
            .iter()
            .find(|input| input.receipt.identity == saved.identity)
            .ok_or("current input missing")?;
        assert_eq!(
            current.receipt.phase,
            ConversationInputPhase::AttemptStarted
        );
        assert_eq!(current.receipt.attempt_id, claimed.receipt.attempt_id);
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_service_cannot_acquire_original_atomic_claim()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let log = Arc::new(ChatEventLog::open(
            root.path(),
            ChatEventRetention::default(),
        )?);
        let target = address("cancelled");
        let saved = log
            .submit_conversation_input(
                target.clone(),
                "input".into(),
                payload(&target, "provider")?,
            )
            .await?;
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        assert!(
            log.start_selected_conversation_input_checked(
                saved.identity.clone(),
                saved.queue_revision,
                "must-not-start".into(),
                true,
                Some(cancel)
            )
            .await
            .is_err()
        );
        assert_eq!(
            log.prove_unclaimed_channel_input(saved.identity)
                .await?
                .receipt
                .attempt,
            None
        );
        Ok(())
    }
}

#[cfg(test)]
mod read_generation_tests {
    use super::*;

    const WORKSPACE: &str = "read-generation-workspace";
    const CONVERSATION: &str = "read-generation-conversation";

    fn generation_row_count(
        database: &echo_agent::sqlite::SqliteDatabase,
    ) -> Result<usize, String> {
        read_business(database, |connection| {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_agent_chat_control WHERE control_kind = 'scope_generation'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|error| storage_error("count scope generation rows", error))
        })
        .map(|count| usize::try_from(count).unwrap_or(0))
        .map_err(|error| error.to_string())
    }

    #[test]
    fn read_only_authority_open_does_not_create_a_missing_scope_generation() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let first = ChatEventLog::open(temp.path(), ChatEventRetention::default())
            .map_err(|error| error.to_string())?;
        first
            .append(
                WORKSPACE,
                Some(CONVERSATION),
                "root",
                ChatDriverEvent::TurnStatus {
                    status: "running".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        let database = first
            .store
            .get()
            .map_err(|error| error.to_string())?
            .database()
            .clone();
        let old_generation = first
            .store
            .get()
            .map_err(|error| error.to_string())?
            .current_generation(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?;
        assert!(old_generation.is_some());
        assert_eq!(generation_row_count(&database)?, 1);

        // Simulate an incomplete scope: the generation row is gone while the
        // committed change/control rows remain.
        write_business(&database, |transaction| {
            let deleted = transaction
                .execute(
                    "DELETE FROM echo_agent_chat_control WHERE control_kind = 'scope_generation'",
                    [],
                )
                .map_err(|error| storage_error("remove scope generation row", error))?;
            assert_eq!(deleted, 1);
            Ok(())
        })
        .map_err(|error| error.to_string())?;
        assert_eq!(generation_row_count(&database)?, 0);

        let reader = ChatEventLog::from_database(database.clone()).map_err(|e| e.to_string())?;
        let result = reader.channel_existing_origin(WORKSPACE, CONVERSATION, "root");
        assert!(
            matches!(&result, Err(ChatEventLogError::NativeHistoryReadChanged)),
            "a read-only authority open must reject a missing scope generation"
        );
        assert_eq!(
            generation_row_count(&database)?,
            0,
            "the read path must not write a new generation row"
        );

        // A write attempt against this incomplete state may materialise a fresh
        // generation, but the retained coverage publication still names the old
        // generation. The append must therefore reject the inconsistent witness
        // instead of silently re-basing it; the original change row stays.
        let write = reader.append(
            WORKSPACE,
            Some(CONVERSATION),
            "root",
            ChatDriverEvent::TurnStatus {
                status: "running".to_string(),
            },
        );
        assert!(
            write.is_err(),
            "coverage from another generation must not authorise an append"
        );
        assert_eq!(
            generation_row_count(&database)?,
            1,
            "the write path materialises a generation before the coverage check"
        );
        let new_generation = reader
            .store
            .get()
            .map_err(|error| error.to_string())?
            .current_generation(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?;
        assert!(new_generation.is_some());
        assert_ne!(new_generation, old_generation);
        let store = reader.store.get().map_err(|error| error.to_string())?;
        assert_eq!(
            store
                .read_changes(WORKSPACE, CONVERSATION, 0, 10)
                .map_err(|error| error.to_string())?
                .len(),
            1,
            "the rejected append must not add a change row"
        );
        assert_eq!(
            store
                .latest_change_position(WORKSPACE, CONVERSATION)
                .map_err(|error| error.to_string())?,
            1,
            "the rejected append must not advance the coverage head"
        );

        // A clean, empty scope still lets the normal write path create its
        // generation and append from position 1 (the first append in this test
        // already proved this for the original generation).
        // `echo_agent_chat_turn.turn_id` is a global PRIMARY KEY (not part of
        // the workspace/conversation key), so the fresh scope needs its own
        // root turn id; reusing "root" would collide with the original turn
        // row and is correctly rejected as another scope's turn.
        let fresh_workspace = "read-generation-fresh-workspace";
        reader
            .append(
                fresh_workspace,
                Some("fresh-conversation"),
                "fresh-root",
                ChatDriverEvent::TurnStatus {
                    status: "running".to_string(),
                },
            )
            .map_err(|error| error.to_string())?;
        assert!(
            reader
                .store
                .get()
                .map_err(|error| error.to_string())?
                .current_generation(fresh_workspace, "fresh-conversation")
                .map_err(|error| error.to_string())?
                .is_some(),
            "a fresh scope still creates its generation on the write path"
        );
        Ok(())
    }
}
