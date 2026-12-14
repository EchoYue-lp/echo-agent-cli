/// Active read positions belong to the database conversation, not a cached
/// ChatEventLog instance. Readers/origins retain this owner across cache eviction.
#[derive(Default)]
struct SharedChannelReaderPins(Mutex<HashMap<String, u64>>);
impl SharedChannelReaderPins {
    fn insert(&self, id: String, after: u64) {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, after);
    }
    fn remove(&self, id: &str) {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id);
    }
    fn contains_key(&self, id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(id)
    }
    fn earliest(&self) -> Option<u64> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .copied()
            .min()
    }
}
fn shared_channel_reader_pins(
    store: &ChatEventStore,
    stream: &str,
    generation: &JournalIdentity,
) -> Arc<SharedChannelReaderPins> {
    type PinKey = (PathBuf, String, String, String);
    type PinRegistry = Mutex<HashMap<PinKey, Weak<SharedChannelReaderPins>>>;
    static PINS: OnceLock<PinRegistry> = OnceLock::new();
    let db = store.database();
    let key = (
        db.path().to_path_buf(),
        db.database_id().to_string(),
        stream.to_string(),
        generation.as_str().to_string(),
    );
    let mut registry = PINS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    registry.retain(|_, pins| pins.strong_count() > 0);
    if let Some(pins) = registry.get(&key).and_then(Weak::upgrade) {
        return pins;
    }
    let pins = Arc::new(SharedChannelReaderPins::default());
    registry.insert(key, Arc::downgrade(&pins));
    pins
}

/// 连续读取者持有原缓存槽和裁剪位置；不同于面向界面的最近事件窗口。
pub(crate) struct ChannelEventReader {
    cached: CachedStreamJournal,
    stream: String,
    root: String,
    reader_id: String,
    after: u64,
    through: Option<u64>,
    generation: JournalIdentity,
}

#[cfg(test)]
mod continuous_channel_read_tests {
    use super::*;
    #[test]
    fn pinned_prefix_defers_retention_projection_until_pruning_is_possible() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(
            temp.path(),
            ChatEventRetention {
                segment_rollover_bytes: 1,
                max_segments: 1,
                max_replay_events: 4,
            },
        )?;
        let reader = log.channel_reader("workspace", Some("conversation"), "root")?;
        for _ in 0..20 {
            log.append(
                "workspace",
                Some("conversation"),
                "root",
                ChatDriverEvent::TurnStatus {
                    status: "completed".into(),
                },
            )?;
        }
        let checkpoints = log
            .store
            .get()?
            .conversation_controls("workspace", "conversation")?
            .into_iter()
            .filter(|control| control.control_kind == CHAT_CONTROL_NATIVE_CHECKPOINT)
            .count();
        assert_eq!(
            checkpoints, 0,
            "unprunable streaming prefix was synchronously checkpointed"
        );
        assert_eq!(
            log.replay("workspace", Some("conversation"), "root", 0)?
                .retained_earliest_cursor,
            Some(1)
        );
        drop(reader);
        log.append(
            "workspace",
            Some("conversation"),
            "root",
            ChatDriverEvent::TurnStatus {
                status: "completed".into(),
            },
        )?;
        assert!(
            log.replay("workspace", Some("conversation"), "root", 0)?
                .retained_earliest_cursor
                .is_some_and(|floor| floor > 1),
            "released prefix did not resume safe retention"
        );
        Ok(())
    }
    #[test]
    fn cross_log_reader_and_origin_keep_prefix_through_lru_eviction() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let retention = ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 1,
            max_replay_events: 4,
        };
        let first = ChatEventLog::open(temp.path(), retention)?;
        let second = ChatEventLog::from_database_with_retention(
            first.store.get()?.database().clone(),
            retention,
        )?;
        let mut reader = first.channel_reader("workspace", Some("pinned-conversation"), "root")?;
        let origin = reader.origin()?;
        for index in 0..MAX_CACHED_STREAMS.saturating_add(2) {
            first.append(
                "workspace",
                Some(&format!("unrelated-{index}")),
                &format!("noise-{index}"),
                ChatDriverEvent::TurnStatus {
                    status: "running".into(),
                },
            )?;
        }
        let stream = stream_id("workspace", Some("pinned-conversation"), "root")?;
        assert!(
            !first.streams.contains_key(&stream),
            "the original reader's cache slot must really be evicted"
        );
        for _ in 0..20 {
            second.append(
                "workspace",
                Some("pinned-conversation"),
                "root",
                ChatDriverEvent::TurnStatus {
                    status: "completed".into(),
                },
            )?;
        }
        assert_eq!(
            second
                .store
                .get()?
                .earliest_change_position("workspace", "pinned-conversation")?,
            Some(1),
            "another log cannot prune the exact active reader/origin prefix"
        );
        let events = reader.read_batch()?;
        assert_eq!(events.len(), 20);
        assert_eq!(events.first().map(|event| event.sequence), Some(1));
        assert_eq!(events.last().map(|event| event.sequence), Some(20));
        drop(reader);
        second.append(
            "workspace",
            Some("pinned-conversation"),
            "root",
            ChatDriverEvent::TurnStatus {
                status: "completed".into(),
            },
        )?;
        assert_eq!(
            second
                .store
                .get()?
                .earliest_change_position("workspace", "pinned-conversation")?,
            Some(1),
            "origin keeps its fixed prefix after the reader advances and closes"
        );
        drop(origin);
        second.append(
            "workspace",
            Some("pinned-conversation"),
            "root",
            ChatDriverEvent::TurnStatus {
                status: "completed".into(),
            },
        )?;
        assert!(
            second
                .store
                .get()?
                .earliest_change_position("workspace", "pinned-conversation")?
                .is_some_and(|floor| floor > 1),
            "retention resumes after the final exact owner releases its pin"
        );
        Ok(())
    }

    #[test]
    fn cross_log_delete_recreate_same_head_retires_original_reader_and_origin() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let first = ChatEventLog::open(temp.path(), ChatEventRetention::default())?;
        let second = ChatEventLog::from_database(first.store.get()?.database().clone())?;
        first.append(
            "workspace",
            Some("conversation"),
            "root",
            ChatDriverEvent::TurnStatus {
                status: "running".into(),
            },
        )?;
        let mut reader =
            first.channel_reader_after("workspace", Some("conversation"), "root", 0)?;
        let origin = reader.origin()?;
        let old_generation = origin.0.generation.clone();
        second.remove_conversation("workspace", "conversation")?;
        second.append(
            "workspace",
            Some("conversation"),
            "replacement",
            ChatDriverEvent::TurnStatus {
                status: "running".into(),
            },
        )?;
        assert_eq!(
            second
                .store
                .get()?
                .latest_change_position("workspace", "conversation")?,
            1,
            "replacement deliberately reproduces the original head for the ABA negative control"
        );
        assert_ne!(
            second
                .store
                .get()?
                .current_generation("workspace", "conversation")?,
            Some(old_generation.clone())
        );
        assert!(matches!(
            reader.read_batch(),
            Err(ChatEventLogError::NativeHistoryReadChanged)
        ));
        assert!(
            matches!(
                first.record_channel_delivery_at(
                    "workspace",
                    "conversation",
                    "root",
                    crate::channel_delivery::ChannelDeliveryFact::Prepared {
                        delivery_id: "old-request".into(),
                        text: "old body".into(),
                        destination: "peer".into(),
                        is_hitl: false
                    },
                    Some(&origin)
                ),
                Err(ChatEventLogError::NativeHistoryReadChanged)
            ),
            "an origin from the deleted generation must not write into the replacement"
        );
        drop(first);
        drop(second);
        let reopened = ChatEventLog::open(temp.path(), ChatEventRetention::default())?;
        assert_ne!(
            reopened
                .store
                .get()?
                .current_generation("workspace", "conversation")?,
            Some(old_generation)
        );
        assert_eq!(
            reopened
                .store
                .get()?
                .latest_change_position("workspace", "conversation")?,
            1
        );
        Ok(())
    }

    #[test]
    fn recovered_snapshot_does_not_chase_new_turns_or_its_own_output() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())?;
        for _ in 0..5 {
            log.append(
                "workspace",
                Some("conversation"),
                "root",
                ChatDriverEvent::TurnStatus {
                    status: "running".into(),
                },
            )?;
        }
        let mut read = log.channel_reader_after("workspace", Some("conversation"), "root", 0)?;
        for _ in 0..20 {
            log.append(
                "workspace",
                Some("conversation"),
                "new-root",
                ChatDriverEvent::TurnStatus {
                    status: "running".into(),
                },
            )?;
        }
        let first = read.read_batch()?;
        assert_eq!(
            first.iter().map(|event| event.sequence).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert_eq!(read.position(), 5);
        assert!(read.read_batch()?.is_empty());
        Ok(())
    }
}

impl Drop for ChannelEventReader {
    fn drop(&mut self) {
        if let Some(authority) = lock_cached_stream(&self.cached).as_mut() {
            authority.channel_readers.remove(&self.reader_id);
        }
    }
}

impl ChannelEventReader {
    pub(crate) fn read_batch_through(
        &mut self,
        target: u64,
    ) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
        let frozen = self.through;
        self.through = Some(frozen.map_or(target, |through| through.min(target)));
        let result = self.read_batch();
        self.through = frozen;
        result
    }
    pub(crate) fn read_batch(&mut self) -> Result<Vec<ChatEventEnvelope>, ChatEventLogError> {
        let mut guard = lock_cached_stream(&self.cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        authority.journal.refresh()?;
        if authority.journal.journal_identity() != &self.generation
            || !authority.channel_readers.contains_key(&self.reader_id)
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        if self.through.is_some_and(|through| self.after >= through) {
            return Ok(Vec::new());
        }
        let floor = authority.journal.retained_floor();
        if self.after.saturating_add(1) < floor {
            return Err(ChatEventLogError::NativeHistoryGap {
                retained_floor: floor,
                key: self.reader_id.clone(),
            });
        }
        let path = authority.journal.directory();
        let records = authority
            .journal
            .replay_after(
                self.after,
                self.through.map_or(128, |through| {
                    usize::try_from(through.saturating_sub(self.after).min(128)).unwrap_or(128)
                }),
            )
            .map_err(|error| journal_error(path, error))?;
        if records.is_empty() && self.through.is_some_and(|through| self.after < through) {
            return Err(corrupt(
                path,
                "channel snapshot ended before its frozen head",
            ));
        }
        let mut events = Vec::new();
        for record in records {
            if record.sequence != self.after.saturating_add(1) {
                return Err(corrupt(path, "non-contiguous channel read"));
            }
            self.after = record.sequence;
            let event = envelope_from_record(record, path, &self.stream)?;
            if event.root_turn_id == self.root {
                events.push(event);
            }
        }
        authority
            .channel_readers
            .insert(self.reader_id.clone(), self.after);
        Ok(events)
    }

    pub(crate) fn position(&self) -> u64 {
        self.after
    }
}

impl ChatEventLog {
    pub(crate) fn channel_existing_origin(
        &self,
        workspace: &str,
        conversation: &str,
        root: &str,
    ) -> Result<ChannelEventOrigin, ChatEventLogError> {
        self.channel_reader_in(workspace, Some(conversation), root, false)?
            .origin()
    }
    pub(crate) fn channel_reader_after(
        &self,
        workspace: &str,
        conversation: Option<&str>,
        root: &str,
        after: u64,
    ) -> Result<ChannelEventReader, ChatEventLogError> {
        let stream = stream_id(workspace, conversation, root)?;
        let write_gate = self.conversation_write_gate(&stream)?;
        let _write = write_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut reader = self.channel_reader_in_locked(workspace, conversation, root, false)?;
        {
            let mut guard = lock_cached_stream(&reader.cached);
            let authority = guard
                .as_mut()
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
            let floor = authority.journal.retained_floor();
            if after.saturating_add(1) < floor || after > authority.journal.last_sequence() {
                return Err(ChatEventLogError::NativeHistoryGap {
                    retained_floor: floor,
                    key: root.into(),
                });
            }
            reader.after = after;
            reader.through = Some(authority.journal.last_sequence());
            authority
                .channel_readers
                .insert(reader.reader_id.clone(), after);
        }
        Ok(reader)
    }
    pub(crate) fn channel_reader(
        &self,
        workspace: &str,
        conversation: Option<&str>,
        root: &str,
    ) -> Result<ChannelEventReader, ChatEventLogError> {
        self.channel_reader_in(workspace, conversation, root, true)
    }
    fn channel_reader_in(
        &self,
        workspace: &str,
        conversation: Option<&str>,
        root: &str,
        create: bool,
    ) -> Result<ChannelEventReader, ChatEventLogError> {
        let stream = stream_id(workspace, conversation, root)?;
        let write_gate = self.conversation_write_gate(&stream)?;
        let _write = write_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.channel_reader_in_locked(workspace, conversation, root, create)
    }
    fn channel_reader_in_locked(
        &self,
        workspace: &str,
        conversation: Option<&str>,
        root: &str,
        create: bool,
    ) -> Result<ChannelEventReader, ChatEventLogError> {
        let stream = stream_id(workspace, conversation, root)?;
        let cached = self
            .stream_journal(&stream, create)?
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let reader_id = uuid::Uuid::new_v4().to_string();
        let (after, generation) = {
            let mut guard = lock_cached_stream(&cached);
            let authority = guard
                .as_mut()
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
            let after = authority.journal.last_sequence();
            authority.channel_readers.insert(reader_id.clone(), after);
            (after, authority.journal.journal_identity().clone())
        };
        Ok(ChannelEventReader {
            cached,
            stream,
            root: root.into(),
            reader_id,
            after,
            through: None,
            generation,
        })
    }
}

/// A capability for the exact physical journal, with a fixed prefix retention pin.
#[derive(Clone)]
pub(crate) struct ChannelEventOrigin(Arc<ChannelOriginPin>);
struct ChannelOriginPin {
    cached: CachedStreamJournal,
    stream: String,
    root: String,
    #[cfg(feature = "channels")]
    after: u64,
    generation: JournalIdentity,
    id: String,
}
impl Drop for ChannelOriginPin {
    fn drop(&mut self) {
        if let Some(authority) = lock_cached_stream(&self.cached).as_mut()
            && authority.journal.journal_identity() == &self.generation
        {
            authority.channel_readers.remove(&self.id);
        }
    }
}
impl ChannelEventOrigin {
    #[cfg(feature = "channels")]
    pub(crate) fn snapshot_reader(&self) -> Result<ChannelEventReader, ChatEventLogError> {
        let through = {
            let guard = lock_cached_stream(&self.0.cached);
            let authority = guard
                .as_ref()
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
            self.validate(authority)?;
            authority.journal.last_sequence()
        };
        self.reader_through(through)
    }
    fn validate(&self, authority: &StreamAuthority) -> Result<(), ChatEventLogError> {
        if authority
            .journal
            .store
            .current_generation(&authority.workspace_id, &authority.conversation_id)?
            .as_ref()
            != Some(&self.0.generation)
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        if authority.journal.journal_identity() != &self.0.generation
            || !authority.channel_readers.contains_key(&self.0.id)
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        Ok(())
    }
    #[cfg(feature = "channels")]
    pub(crate) fn reader_through(
        &self,
        through: u64,
    ) -> Result<ChannelEventReader, ChatEventLogError> {
        let mut guard = lock_cached_stream(&self.0.cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        self.validate(authority)?;
        if through < self.0.after || through > authority.journal.last_sequence() {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let id = uuid::Uuid::new_v4().to_string();
        authority.channel_readers.insert(id.clone(), self.0.after);
        Ok(ChannelEventReader {
            cached: self.0.cached.clone(),
            stream: self.0.stream.clone(),
            root: self.0.root.clone(),
            reader_id: id,
            after: self.0.after,
            through: Some(through),
            generation: self.0.generation.clone(),
        })
    }
}
impl ChannelEventReader {
    pub(crate) fn origin(&self) -> Result<ChannelEventOrigin, ChatEventLogError> {
        let mut guard = lock_cached_stream(&self.cached);
        let authority = guard
            .as_mut()
            .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        if authority.journal.journal_identity() != &self.generation
            || !authority.channel_readers.contains_key(&self.reader_id)
        {
            return Err(ChatEventLogError::NativeHistoryReadChanged);
        }
        let id = uuid::Uuid::new_v4().to_string();
        authority.channel_readers.insert(id.clone(), self.after);
        Ok(ChannelEventOrigin(Arc::new(ChannelOriginPin {
            cached: self.cached.clone(),
            stream: self.stream.clone(),
            root: self.root.clone(),
            #[cfg(feature = "channels")]
            after: self.after,
            generation: self.generation.clone(),
            id,
        })))
    }
}

/// Share the original process-wide blocking IO admission; no unbounded blocking queue.
#[cfg(any(feature = "channels", test))]
pub(crate) async fn channel_io<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let permit = PROCESS_CHAT_EVENT_IO
        .clone()
        .acquire_owned()
        .await
        .map_err(|error| error.to_string())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|error| error.to_string())
}

#[cfg(feature = "channels")]
pub(crate) fn channel_body_key(
    event: &echo_agent::agent::EventEnvelope,
    block: &echo_agent::agent::AssistantMessageBlock,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&(
        event.stream_id.as_str(),
        event.turn_id.as_str(),
        event.execution_id.as_ref().map(|id| id.as_str()),
        &block.request_id,
        &block.block_id,
    ))
}
#[cfg(feature = "channels")]
#[derive(Clone)]
pub(crate) struct ChannelBodySelection {
    pub key: String,
    pub through: u64,
    pub event_id: String,
    pub content_hash: String,
}

#[cfg(feature = "channels")]
mod compact_im;
#[cfg(feature = "channels")]
pub(crate) use compact_im::{CompactImOutput, commit_compact_im_output, im_final_body_key};

/// Accumulate only the text a channel can publish after a block is qualified.
/// Unknown text is included only when the block is classified as commentary.
#[cfg(feature = "channels")]
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct ChannelBody {
    all: String,
    public: String,
    all_omitted: bool,
    public_omitted: bool,
    previous: Option<u64>,
    regressed: bool,
}

#[cfg(feature = "channels")]
pub(crate) const CHANNEL_PUBLIC_MESSAGE_BYTES: usize = 512 * 1024;

#[cfg(feature = "channels")]
pub(crate) const CHANNEL_OVERSIZE_MESSAGE: &str =
    "这条消息较长，未通过 IM 展开；请在应用中查看对应任务或会话。";

#[cfg(feature = "channels")]
impl ChannelBody {
    pub(crate) fn observe(
        &mut self,
        block: &echo_agent::agent::AssistantMessageBlock,
        limit: usize,
    ) {
        use echo_agent::agent::AssistantPhase;
        if self
            .previous
            .is_some_and(|previous| block.sequence < previous)
        {
            self.regressed = true;
            return;
        }
        if self.previous == Some(block.sequence) {
            return;
        }
        self.previous = Some(block.sequence);
        fn push(text: &mut String, omitted: &mut bool, delta: &str, limit: usize) {
            if *omitted {
                return;
            }
            if delta.len() > limit.saturating_sub(text.len()) {
                *text = String::new();
                *omitted = true;
            } else {
                text.push_str(delta);
            }
        }
        push(&mut self.all, &mut self.all_omitted, &block.delta, limit);
        if block.phase != AssistantPhase::Unknown {
            push(
                &mut self.public,
                &mut self.public_omitted,
                &block.delta,
                limit,
            );
        }
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.all.capacity() + self.public.capacity()
    }

    pub(crate) fn finish(self, phase: echo_agent::agent::AssistantPhase) -> Result<String, String> {
        use echo_agent::agent::AssistantPhase;
        if self.regressed {
            return Err("original IM block sequence regressed".into());
        }
        let (text, omitted) = match phase {
            AssistantPhase::Commentary => (self.all, self.all_omitted),
            AssistantPhase::PartialAnswer => (self.public, self.public_omitted),
            _ => return Err("original IM body qualification is missing".into()),
        };
        Ok(if omitted {
            "这条消息较长，完整内容保存在原会话记录中。".into()
        } else {
            text
        })
    }
}

#[cfg(feature = "channels")]
impl ChannelEventOrigin {
    pub(crate) async fn ensure_current_for_delivery(&self) -> Result<(), String> {
        let origin = self.clone();
        channel_io(move || {
            let guard = lock_cached_stream(&origin.0.cached);
            let authority = guard
                .as_ref()
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
            origin.validate(authority)
        })
        .await?
        .map_err(|error| error.to_string())
    }

    pub(crate) async fn public_body(
        &self,
        selected: ChannelBodySelection,
        limit: usize,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<String, String> {
        use echo_agent::agent::{AgentEvent, AssistantPhase};
        let origin = self.clone();
        let through = selected.through;
        let mut reader = channel_io(move || origin.reader_through(through))
            .await?
            .map_err(|error| error.to_string())?;
        let mut body = ChannelBody::default();
        let mut qualification = None;
        loop {
            if cancel.as_ref().is_some_and(|cancel| cancel.is_cancelled()) {
                return Err("IM projection cancelled before body selection".into());
            }
            let before = reader.position();
            let (next, batch) = channel_io(move || {
                let batch = reader.read_batch();
                (reader, batch)
            })
            .await?;
            reader = next;
            for envelope in batch.map_err(|error| error.to_string())? {
                let ChatDriverEvent::Agent(event) = &envelope.payload else {
                    continue;
                };
                let AgentEvent::AssistantMessage { block } = &event.payload else {
                    continue;
                };
                if channel_body_key(event, block).map_err(|error| error.to_string())?
                    != selected.key
                {
                    continue;
                }
                if envelope.sequence == selected.through {
                    if envelope.event_id != selected.event_id
                        || envelope.content_hash != selected.content_hash
                        || !matches!(
                            block.phase,
                            AssistantPhase::Commentary | AssistantPhase::PartialAnswer
                        )
                    {
                        return Err("IM body qualification changed".into());
                    }
                    qualification = Some(block.phase);
                }
                if !matches!(
                    block.phase,
                    AssistantPhase::Unknown
                        | AssistantPhase::Commentary
                        | AssistantPhase::PartialAnswer
                ) {
                    continue;
                }
                body.observe(block, limit);
            }
            if reader.position() == before {
                break;
            }
            tokio::task::yield_now().await;
        }
        body.finish(qualification.ok_or("original IM body qualification is missing")?)
    }
}

#[cfg(all(test, feature = "channels"))]
mod channel_body_origin_tests {
    use super::*;
    use echo_agent::agent::{
        AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
    };
    #[tokio::test]
    async fn origin_qualifies_only_original_public_body_and_keeps_zero_sequence()
    -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(temp.path(), Default::default())?;
        let reader = log.channel_reader("workspace", Some("conversation"), "root")?;
        let origin = reader.origin()?;
        drop(reader);
        let identity =
            EventIdentity::new("stream", "root")?.with_conversation_id("conversation")?;
        let make = |outer,
                    sequence,
                    phase,
                    text: &str,
                    complete,
                    block_id: &str|
         -> anyhow::Result<ChatDriverEvent> {
            Ok(ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
                &identity,
                outer,
                None,
                AgentEvent::AssistantMessage {
                    block: AssistantMessageBlock {
                        provider_source: None,
                        block_id: block_id.into(),
                        request_id: "request".into(),
                        sequence,
                        phase,
                        delta: text.into(),
                        complete,
                        provider: None,
                        reasoning: None,
                    },
                },
            )?)))
        };
        log.append(
            "workspace",
            Some("conversation"),
            "root",
            make(
                1,
                0,
                AssistantPhase::Unknown,
                "original-prefix🙂",
                false,
                "body",
            )?,
        )?;
        log.append(
            "workspace",
            Some("conversation"),
            "root",
            make(
                2,
                0,
                AssistantPhase::Unknown,
                "private-candidate",
                false,
                "candidate",
            )?,
        )?;
        let partial = log.append(
            "workspace",
            Some("conversation"),
            "root",
            make(3, 1, AssistantPhase::PartialAnswer, "", true, "candidate")?,
        )?;
        let selection = |event: &ChatEventEnvelope| -> anyhow::Result<ChannelBodySelection> {
            let ChatDriverEvent::Agent(agent) = &event.payload else {
                return Err(anyhow::anyhow!("missing original envelope"));
            };
            let AgentEvent::AssistantMessage { block } = &agent.payload else {
                return Err(anyhow::anyhow!("missing original block"));
            };
            Ok(ChannelBodySelection {
                key: channel_body_key(agent, block)?,
                through: event.sequence,
                event_id: event.event_id.clone(),
                content_hash: event.content_hash.clone(),
            })
        };
        assert_eq!(
            origin
                .public_body(selection(&partial)?, 1024, None)
                .await
                .map_err(anyhow::Error::msg)?,
            ""
        );
        let commentary = log.append(
            "workspace",
            Some("conversation"),
            "root",
            make(
                4,
                1,
                AssistantPhase::Commentary,
                "public-tail",
                true,
                "body",
            )?,
        )?;
        let selected = selection(&commentary)?;
        let expected = "original-prefix🙂public-tail";
        assert_eq!(
            origin
                .public_body(selected.clone(), 1024, None)
                .await
                .map_err(anyhow::Error::msg)?,
            expected
        );
        log.append(
            "workspace",
            Some("conversation"),
            "later-root",
            ChatDriverEvent::TurnStatus {
                status: "running".into(),
            },
        )?;
        assert_eq!(
            origin
                .public_body(selected.clone(), 1024, None)
                .await
                .map_err(anyhow::Error::msg)?,
            expected
        );
        let mut forged = selected;
        forged.content_hash = "changed".into();
        assert!(origin.public_body(forged, 1024, None).await.is_err());
        Ok(())
    }
}

#[cfg(test)]
mod channel_publish_head_tests {
    use super::*;
    #[test]
    fn live_reader_does_not_cross_the_published_callback_head() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let log = ChatEventLog::open(temp.path(), Default::default())?;
        let mut read = log.channel_reader("workspace", Some("conversation"), "root")?;
        for _ in 0..5 {
            log.append(
                "workspace",
                Some("conversation"),
                "root",
                ChatDriverEvent::TurnStatus {
                    status: "running".into(),
                },
            )?;
        }
        assert_eq!(read.read_batch_through(1)?.len(), 1);
        assert_eq!(read.position(), 1);
        assert!(read.read_batch_through(1)?.is_empty());
        assert_eq!(read.position(), 1);
        assert_eq!(read.read_batch_through(3)?.len(), 2);
        assert_eq!(read.position(), 3);
        assert_eq!(read.read_batch_through(5)?.len(), 2);
        assert_eq!(read.position(), 5);
        Ok(())
    }
}
