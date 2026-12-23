use super::*;
use crate::chat_driver::{ChatDriverEvent, ChatSink};
use echo_agent::agent::{
    AgentEvent, AssistantMessageBlock, AssistantPhase, EventEnvelope, EventIdentity,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

fn original(sequence: u64, text: &str, complete: bool) -> ChatDriverEvent {
    let identity = EventIdentity::for_chat(Some("conversation".into()), "turn", "root", None)
        .expect("fixture event owner")
        .with_execution_id("execution")
        .expect("execution");
    ChatDriverEvent::Agent(Box::new(
        EventEnvelope::new(
            &identity,
            sequence,
            None,
            AgentEvent::AssistantMessage {
                block: AssistantMessageBlock {
                    provider_source: None,
                    block_id: "same-original-block".into(),
                    request_id: "request".into(),
                    sequence,
                    phase: AssistantPhase::Reasoning,
                    delta: text.into(),
                    complete,
                    provider: Some("original-provider".into()),
                    reasoning: None,
                },
            },
        )
        .expect("fixture envelope"),
    ))
}

#[derive(Default)]
struct Capture {
    groups: Mutex<Vec<Vec<ChatDriverEvent>>>,
    committed: tokio::sync::Notify,
    fail: AtomicBool,
}
impl ChatSink for Capture {
    fn on_event(&self, event: ChatDriverEvent) -> bool {
        self.on_events(vec![event])
    }
    fn on_events(&self, events: Vec<ChatDriverEvent>) -> bool {
        self.groups.lock().unwrap().push(events);
        self.committed.notify_one();
        !self.fail.load(Ordering::SeqCst)
    }
    fn rejection_failure(&self) -> Option<AgentFailure> {
        self.fail
            .load(Ordering::SeqCst)
            .then(|| AgentFailure::message("original_sql_error", "disk rejected commit"))
    }
}

#[tokio::test]
async fn count_batch_keeps_original_events_and_complete_is_a_flush_barrier() -> anyhow::Result<()> {
    let capture = Arc::new(Capture::default());
    // Isolate the count rule from scheduling/time. Production remains 16ms;
    // sparse_timer_flushes_without_a_later_event uses that actual default.
    let session = ChatJournalSession::new_with_delay(
        capture.clone(),
        vec![],
        CancellationToken::new(),
        Duration::from_secs(60),
    );
    let originals = (1..=66)
        .map(|sequence| {
            original(
                sequence,
                if sequence <= 64 {
                    "原文🙂"
                } else if sequence == 65 {
                    "last"
                } else {
                    ""
                },
                sequence == 66,
            )
        })
        .collect::<Vec<_>>();
    for event in &originals[..63] {
        session.on_event(event.clone()).await?;
    }
    assert!(
        capture.groups.lock().unwrap().is_empty(),
        "admission is not publication"
    );
    session.on_event(originals[63].clone()).await?;
    assert_eq!(
        capture
            .groups
            .lock()
            .unwrap()
            .iter()
            .map(Vec::len)
            .collect::<Vec<_>>(),
        [64]
    );
    session.on_event(originals[64].clone()).await?;
    session.on_event(originals[65].clone()).await?;
    session.close().await?;
    session.close().await?;
    let groups = capture.groups.lock().unwrap();
    assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), [64, 1, 1]);
    for (event, original) in groups.iter().flatten().zip(originals) {
        assert_eq!(
            serde_json::to_value(event)?,
            serde_json::to_value(original)?
        );
    }
    Ok(())
}

#[tokio::test]
async fn ordinary_arrivals_do_not_move_the_first_item_flush_deadline() -> anyhow::Result<()> {
    let capture = Arc::new(Capture::default());
    let session = ChatJournalSession::new(capture.clone(), vec![], CancellationToken::new());
    session.on_event(original(1, "first", false)).await?;
    let writing = session.clone();
    let producer = tokio::spawn(async move {
        // Fewer than 64 arrivals and fewer than 256KiB: the count/byte rule
        // cannot accidentally make a sliding-deadline implementation pass.
        for sequence in 2..=60 {
            tokio::time::sleep(Duration::from_millis(8)).await;
            writing
                .on_event(original(sequence, "continuing", false))
                .await?;
        }
        Ok::<(), ReactError>(())
    });
    let observed =
        tokio::time::timeout(Duration::from_millis(120), capture.committed.notified()).await;
    producer.abort();
    let _ = producer.await;
    session.close().await?;
    observed?;
    assert!(!capture.groups.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn sparse_timer_flushes_without_a_later_event_and_retains_original_failure()
-> anyhow::Result<()> {
    let capture = Arc::new(Capture::default());
    capture.fail.store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let session = ChatJournalSession::new(capture.clone(), vec![], cancel.clone());
    session.on_event(original(1, "sole event", false)).await?;
    tokio::time::timeout(Duration::from_secs(2), cancel.cancelled()).await?;
    let failure = session
        .failure()
        .expect("timer failure must be visible without another event");
    assert_eq!(failure.code, "original_sql_error");
    assert!(session.close().await.is_err());
    assert_eq!(capture.groups.lock().unwrap().len(), 1);
    assert_eq!(session.failure().unwrap(), failure);
    Ok(())
}

#[tokio::test]
async fn byte_limit_and_oversize_original_are_not_truncated() -> anyhow::Result<()> {
    let capture = Arc::new(Capture::default());
    let session = ChatJournalSession::new_with_delay(
        capture.clone(),
        vec![],
        CancellationToken::new(),
        Duration::from_millis(5),
    );
    let half = "x".repeat(MAX_BYTES / 2);
    let oversized = "signed-opaque-原样🙂".repeat(MAX_BYTES / 8);
    let originals = [half.as_str(), half.as_str(), oversized.as_str()]
        .into_iter()
        .enumerate()
        .map(|(index, text)| original(index as u64 + 1, text, false))
        .collect::<Vec<_>>();
    for event in &originals {
        session.on_event(event.clone()).await?;
    }
    session.close().await?;
    let groups = capture.groups.lock().unwrap();
    assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 1]);
    for (event, original) in groups.iter().flatten().zip(originals) {
        assert_eq!(
            serde_json::to_value(event)?,
            serde_json::to_value(original)?
        );
    }
    Ok(())
}

#[tokio::test]
async fn last_handle_eof_drains_and_resources_survive_dropped_close_until_real_io_finishes()
-> anyhow::Result<()> {
    struct Resource(Arc<AtomicUsize>);
    impl Drop for Resource {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    struct Held {
        entered: tokio::sync::Notify,
        gate: Mutex<std::sync::mpsc::Receiver<()>>,
        commits: Arc<AtomicUsize>,
    }
    impl ChatSink for Held {
        fn on_event(&self, _event: ChatDriverEvent) -> bool {
            unreachable!()
        }
        fn on_events(&self, events: Vec<ChatDriverEvent>) -> bool {
            self.entered.notify_one();
            self.gate
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            self.commits.fetch_add(events.len(), Ordering::SeqCst);
            true
        }
    }
    let drops = Arc::new(AtomicUsize::new(0));
    let commits = Arc::new(AtomicUsize::new(0));
    let (release, receiver) = std::sync::mpsc::channel();
    let sink = Arc::new(Held {
        entered: tokio::sync::Notify::new(),
        gate: Mutex::new(receiver),
        commits: commits.clone(),
    });
    let session = ChatJournalSession::new(
        sink.clone(),
        vec![InvocationResourceGuard::new(Resource(drops.clone()))],
        CancellationToken::new(),
    );
    session.on_event(original(1, "must drain", false)).await?;
    let clone = session.clone();
    let closing = tokio::spawn(async move { clone.close().await });
    tokio::time::timeout(Duration::from_secs(2), sink.entered.notified()).await?;
    closing.abort();
    let _ = closing.await;
    drop(session);
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "caller drop is not physical I/O settlement"
    );
    release.send(())?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while drops.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(commits.load(Ordering::SeqCst), 1);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn flush_racing_successful_close_uses_the_original_receipt_without_cancelling()
-> anyhow::Result<()> {
    struct Held {
        entered: tokio::sync::Notify,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        committed: Arc<AtomicUsize>,
    }
    impl ChatSink for Held {
        fn on_event(&self, event: ChatDriverEvent) -> bool {
            self.on_events(vec![event])
        }
        fn on_events(&self, events: Vec<ChatDriverEvent>) -> bool {
            self.entered.notify_one();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            self.committed.fetch_add(events.len(), Ordering::SeqCst);
            true
        }
    }
    let (release, released) = std::sync::mpsc::channel();
    let committed = Arc::new(AtomicUsize::new(0));
    let sink = Arc::new(Held {
        entered: tokio::sync::Notify::new(),
        release: Mutex::new(released),
        committed: committed.clone(),
    });
    let cancel = CancellationToken::new();
    let session = ChatJournalSession::new_with_delay(
        sink.clone(),
        vec![],
        cancel.clone(),
        Duration::from_secs(60),
    );
    session
        .on_event(original(1, "original pending observation", false))
        .await?;
    let receipt = session.completion_receipt();
    let closing_session = session.clone();
    let closing = tokio::spawn(async move { closing_session.close().await });
    tokio::time::timeout(Duration::from_secs(2), sink.entered.notified()).await?;
    assert!(
        session.handle.sender.is_closed(),
        "the original close has already stopped admission"
    );
    assert_eq!(committed.load(Ordering::SeqCst), 0);
    let flushing = session.flush();
    tokio::pin!(flushing);
    assert!(
        matches!(futures::poll!(&mut flushing), std::task::Poll::Pending),
        "send-after-close must await the same in-flight physical commit"
    );
    assert!(!cancel.is_cancelled());
    assert!(session.failure().is_none());
    release.send(())?;
    flushing.await?;
    closing.await??;
    session.flush().await?;
    session.flush().await?;
    assert_eq!(receipt.clone().await, Ok(()));
    assert_eq!(committed.load(Ordering::SeqCst), 1);
    assert!(
        !cancel.is_cancelled(),
        "a successful completion is not a durable-source rejection"
    );
    assert!(session.failure().is_none());
    assert!(
        session
            .on_event(original(2, "must not reopen", false))
            .await
            .is_err()
    );
    assert_eq!(
        committed.load(Ordering::SeqCst),
        1,
        "post-close event admission remains rejected"
    );
    assert_eq!(
        receipt.await,
        Ok(()),
        "the physical completion ticket is immutable"
    );
    Ok(())
}

#[tokio::test]
async fn closed_failure_receipt_and_flush_keep_the_first_real_commit_error() -> anyhow::Result<()> {
    let capture = Arc::new(Capture::default());
    capture.fail.store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let session = ChatJournalSession::new_with_delay(
        capture.clone(),
        vec![],
        cancel.clone(),
        Duration::from_secs(60),
    );
    let receipt = session.completion_receipt();
    session
        .on_event(original(1, "failing original commit", false))
        .await?;
    assert!(session.close().await.is_err());
    let failure = receipt
        .clone()
        .await
        .expect_err("the original flush failed");
    assert_eq!(failure.code, "original_sql_error");
    assert!(session.flush().await.is_err());
    assert!(session.flush().await.is_err());
    assert!(
        session
            .on_event(original(2, "cannot overwrite failure", true))
            .await
            .is_err()
    );
    assert_eq!(session.failure(), Some(failure.clone()));
    assert_eq!(receipt.await, Err(failure));
    assert_eq!(capture.groups.lock().unwrap().len(), 1);
    assert!(cancel.is_cancelled());
    Ok(())
}

#[tokio::test]
async fn completion_ticket_alone_observes_eof_drain_and_releases_original_io_guards()
-> anyhow::Result<()> {
    struct Resource(Arc<AtomicUsize>);
    impl Drop for Resource {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    struct Held {
        entered: tokio::sync::Notify,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        committed: Arc<AtomicUsize>,
    }
    impl ChatSink for Held {
        fn on_event(&self, event: ChatDriverEvent) -> bool {
            self.on_events(vec![event])
        }
        fn on_events(&self, events: Vec<ChatDriverEvent>) -> bool {
            self.entered.notify_one();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            self.committed.fetch_add(events.len(), Ordering::SeqCst);
            true
        }
    }
    let (release, released) = std::sync::mpsc::channel();
    let dropped = Arc::new(AtomicUsize::new(0));
    let committed = Arc::new(AtomicUsize::new(0));
    let sink = Arc::new(Held {
        entered: tokio::sync::Notify::new(),
        release: Mutex::new(released),
        committed: committed.clone(),
    });
    let cancel = CancellationToken::new();
    let session = ChatJournalSession::new_with_delay(
        sink.clone(),
        vec![InvocationResourceGuard::new(Resource(dropped.clone()))],
        cancel.clone(),
        Duration::from_secs(60),
    );
    session
        .on_event(original(1, "natural EOF must save this original", false))
        .await?;
    let receipt = session.completion_receipt();
    let retained_ticket = receipt.clone();
    let admission = Arc::downgrade(&session.handle);
    drop(session);
    assert!(
        admission.upgrade().is_none(),
        "a receipt does not retain the admission handle or sender"
    );
    tokio::time::timeout(Duration::from_secs(2), sink.entered.notified()).await?;
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        0,
        "physical I/O still owns its original resources"
    );
    assert_eq!(committed.load(Ordering::SeqCst), 0);
    release.send(())?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), receipt).await?,
        Ok(())
    );
    assert_eq!(committed.load(Ordering::SeqCst), 1);
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "retaining a successful completion ticket cannot pin I/O guards after EOF"
    );
    assert_eq!(retained_ticket.await, Ok(()));
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(!cancel.is_cancelled());
    Ok(())
}

fn batch_fixture() -> anyhow::Result<(tempfile::TempDir, Arc<ChatEventLog>, JournalIdentity)> {
    let temp = tempfile::tempdir()?;
    let log = Arc::new(ChatEventLog::open(
        temp.path(),
        ChatEventRetention::default(),
    )?);
    let generation = log.bind_stream_generation("workspace", Some("conversation"), "root")?;
    Ok((temp, log, generation))
}

#[cfg(feature = "channels")]
#[test]
fn compact_im_stream_batch_updates_each_body_once_and_seals_public_prefix() -> anyhow::Result<()> {
    use crate::channel_delivery::ChannelDeliveryFact;
    use crate::state::transcript::TranscriptStore;

    let temp = tempfile::tempdir()?;
    let transcript =
        TranscriptStore::open(&temp.path().join("state.sqlite"), "product", "workspace")?;
    let database = transcript.database();
    crate::state::sqlite::ensure_workspace_schema(database)?;
    transcript.create_conversation("conversation", 1)?;
    let log = ChatEventLog::from_database(database.clone())?;
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        ChannelDeliveryFact::ProjectionStarted {
            delivery_id: "echo-projection:root".into(),
            source_after: 0,
            input_identity: None,
            source_epoch: None,
        },
    )?;
    let generation = log.bind_stream_generation("workspace", Some("conversation"), "root")?;
    write_business(database, |connection| {
        connection
            .execute_batch(
                "CREATE TABLE im_pending_writes (writes INTEGER NOT NULL);
             INSERT INTO im_pending_writes VALUES (0);
             CREATE TRIGGER count_im_pending_insert AFTER INSERT ON echo_product_im_output
             WHEN NEW.body_key <> '' AND NEW.pending IS NOT NULL BEGIN
                 UPDATE im_pending_writes SET writes = writes + 1;
             END;
             CREATE TRIGGER count_im_pending_update AFTER UPDATE ON echo_product_im_output
             WHEN NEW.body_key <> '' AND NEW.pending IS NOT NULL BEGIN
                 UPDATE im_pending_writes SET writes = writes + 1;
             END;",
            )
            .map_err(|error| storage_error("count IM pending writes", error))
    })?;
    let identity = EventIdentity::for_chat(Some("conversation".into()), "turn", "root", None)?
        .with_execution_id("execution")?;
    let piece = |sequence, phase, text: &str| {
        EventEnvelope::new(
            &identity,
            sequence,
            None,
            AgentEvent::AssistantMessage {
                block: AssistantMessageBlock {
                    provider_source: None,
                    block_id: "stage".into(),
                    request_id: "request".into(),
                    sequence,
                    phase,
                    delta: text.into(),
                    complete: false,
                    provider: Some("original-provider".into()),
                    reasoning: None,
                },
            },
        )
        .map(|event| ChatDriverEvent::Agent(Box::new(event)))
    };
    log.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        vec![
            piece(1, AssistantPhase::Unknown, "前缀")?,
            piece(2, AssistantPhase::Commentary, "公开")?,
            piece(3, AssistantPhase::Commentary, "正文")?,
        ],
    )?;
    log.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        vec![
            piece(4, AssistantPhase::Commentary, "🙂")?,
            piece(5, AssistantPhase::Unknown, "私有")?,
            piece(6, AssistantPhase::Unknown, "尾部")?,
        ],
    )?;
    let writes = read_business(database, |connection| {
        connection
            .query_row("SELECT writes FROM im_pending_writes", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| storage_error("read IM pending writes", error))
    })?;
    assert_eq!(writes, 2);

    log.append(
        "workspace",
        Some("conversation"),
        "root",
        ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
            &identity,
            7,
            None,
            AgentEvent::Cancelled,
        )?)),
    )?;
    let sealed =
        read_business(database, |connection| {
            connection.query_row(
            "SELECT body FROM echo_product_im_output WHERE body_key <> '' AND pending IS NULL",
            [],
            |row| row.get::<_, String>(0),
        ).map_err(|error| storage_error("read sealed IM body", error))
        })?;
    assert_eq!(sealed, "前缀公开正文🙂");
    Ok(())
}

fn fixed_stream_changes(
    events: &[ChatDriverEvent],
    timestamp_offset: u32,
) -> Vec<ChatChangeWrite<'_>> {
    events
        .iter()
        .map(|event| ChatChangeWrite {
            workspace_id: "workspace",
            conversation_id: "conversation",
            root_turn_id: "root",
            turn_id: "turn",
            message_id: "root",
            timestamp: DateTime::<Utc>::from_timestamp(1700000000, timestamp_offset)
                .expect("fixed fixture timestamp"),
            change_kind: chat_driver_event_kind(event),
            payload: event.clone(),
        })
        .collect()
}

fn commit_fixed_single(
    store: &ChatEventStore,
    scope: &ChatEventScope,
    generation: &JournalIdentity,
    head: u64,
    change: ChatChangeWrite<'_>,
) -> Result<ChatEventEnvelope, ChatEventLogError> {
    let turn = ChatTurnWrite {
        turn_id: change.turn_id,
        root_turn_id: change.root_turn_id,
        status: "running",
        payload: serde_json::Value::Null,
        expected_revision: None,
    };
    store.append_change(
        scope,
        change,
        ChatChangeCommit {
            expected_head: Some(head),
            expected_generation: Some(generation.as_str().into()),
            turn_payload_from_change: true,
            turn: Some(turn),
            ..Default::default()
        },
    )
}

fn coverage_blob_count(
    database: &echo_agent::sqlite::SqliteDatabase,
) -> Result<i64, ChatEventLogError> {
    read_business(database, |connection| {
        connection.query_row("SELECT COUNT(*) FROM echo_agent_content_blob
        WHERE CASE WHEN json_valid(payload) THEN json_type(payload,'$.state.presentation') END='object'
          AND CASE WHEN json_valid(payload) THEN json_type(payload,'$.state.tool_requests') END='object'",
        [],|row|row.get(0)).map_err(|error|storage_error("count original current coverage bodies",error))
    })
}

fn stored_counts(
    database: &echo_agent::sqlite::SqliteDatabase,
) -> Result<Vec<i64>, ChatEventLogError> {
    read_business(database, |connection| {
        [
            "echo_product_chat_change",
            "echo_product_chat_turn",
            "echo_product_chat_control",
            "echo_product_chat_projection",
            "echo_product_chat_usage",
            "echo_agent_content_blob",
            "echo_agent_content_hash_window",
        ]
        .into_iter()
        .map(|table| {
            connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(|error| storage_error("count batch rollback authority rows", error))
        })
        .collect()
    })
}

#[test]
fn stream_batch_final_coverage_matches_single_events_and_revision_with_one_metadata_body()
-> anyhow::Result<()> {
    for prefix in [0_u64, 1] {
        for count in [1_usize, 64] {
            let (_a, single, generation) = batch_fixture()?;
            let (_b, batch, _) = batch_fixture()?;
            let a = single.store.get()?;
            let b = batch.store.get()?;
            let scope = chat_event_scope("workspace", "conversation");
            write_business(b.database(), |connection| {
                let current = read_control(connection, &scope, CHAT_SCOPE_GENERATION_CONTROL)?
                    .expect("fixture original generation");
                write_control(
                    connection,
                    &scope,
                    &ChatControlWrite {
                        control_id: CHAT_SCOPE_GENERATION_CONTROL,
                        turn_id: None,
                        control_kind: "scope_generation",
                        status: "current",
                        payload: serde_json::Value::String(generation.as_str().into()),
                        position: None,
                        expected_revision: Some(current.revision),
                    },
                )?;
                Ok(())
            })?;
            if prefix == 1 {
                let seed = vec![original(1, "seed", false)];
                commit_fixed_single(
                    a,
                    &scope,
                    &generation,
                    0,
                    fixed_stream_changes(&seed, 0).remove(0),
                )?;
                commit_fixed_single(
                    b,
                    &scope,
                    &generation,
                    0,
                    fixed_stream_changes(&seed, 0).remove(0),
                )?;
            }
            let events = (0..count)
                .map(|index| {
                    original(
                        prefix + index as u64 + 1,
                        if index % 2 == 0 {
                            ""
                        } else {
                            "原signed内容🙂"
                        },
                        false,
                    )
                })
                .collect::<Vec<_>>();
            let mut expected = Vec::new();
            for (index, change) in fixed_stream_changes(&events, 100).into_iter().enumerate() {
                expected.push(commit_fixed_single(
                    a,
                    &scope,
                    &generation,
                    prefix + index as u64,
                    change,
                )?);
            }
            let actual = b.append_stream_changes(
                &scope,
                &generation,
                prefix,
                fixed_stream_changes(&events, 100),
            )?;
            assert_eq!(
                serde_json::to_value(&actual)?,
                serde_json::to_value(&expected)?,
                "all original positions/IDs/SHA/timestamps/payloads stay equal"
            );
            let expected_coverage = a
                .publication("workspace", "conversation", "coverage")?
                .expect("single coverage");
            let actual_coverage = b
                .publication("workspace", "conversation", "coverage")?
                .expect("batch coverage");
            assert_eq!(actual_coverage.source, expected_coverage.source);
            assert_eq!(actual_coverage.revision, prefix + count as u64);
            assert_eq!(actual_coverage.revision, expected_coverage.revision);
            assert_eq!(actual_coverage.selection, expected_coverage.selection);
            assert_eq!(actual_coverage.turn_id, expected_coverage.turn_id);
            assert_eq!(
                coverage_blob_count(b.database())?,
                prefix as i64 + 1,
                "only the final batch coverage body is stored"
            );
            assert_eq!(
                coverage_blob_count(a.database())?,
                prefix as i64 + count as i64
            );
            let control_view =
                |store: &ChatEventStore| -> Result<Vec<serde_json::Value>, ChatEventLogError> {
                    store
                        .conversation_controls("workspace", "conversation")?
                        .into_iter()
                        .filter(|row| {
                            row.control_kind != "turn_original_source"
                                && row.control_kind != "scope_generation"
                        })
                        .map(|row| {
                            serde_json::to_value((
                                row.control_id,
                                row.turn_id,
                                row.control_kind,
                                row.status,
                                row.revision,
                                row.position,
                                row.payload,
                            ))
                            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))
                        })
                        .collect()
                };
            assert_eq!(
                control_view(a)?,
                control_view(b)?,
                "all per-event native anchor/witness/activity current rows remain equal"
            );
            for event in &actual {
                let ChatDriverEvent::Agent(agent) = &event.payload else {
                    unreachable!()
                };
                let AgentEvent::AssistantMessage { block } = &agent.payload else {
                    unreachable!()
                };
                let key = native_publication_key("block", block)?;
                let source = read_business(b.database(), |connection| {
                    native_anchor_refs::load_in_connection(connection, &scope, &key)
                })?
                .expect("original retained source");
                assert_eq!(source.state.records.len(), 1);
                assert_eq!(
                    serde_json::to_value(&source.state.records[0])?,
                    serde_json::to_value(event)?
                );
            }
            let turn_a = a.turn("turn")?.expect("original turn");
            let turn_b = b.turn("turn")?.expect("original turn");
            assert_eq!(
                (turn_a.status, turn_a.revision, turn_a.payload),
                (turn_b.status, turn_b.revision, turn_b.payload)
            );
            assert_eq!(
                serde_json::to_value(single.conversation_usage("workspace", "conversation")?)?,
                serde_json::to_value(batch.conversation_usage("workspace", "conversation")?)?
            );
        }
    }
    Ok(())
}

#[test]
fn final_batch_coverage_insert_or_update_failure_rolls_back_every_original_row_and_cache()
-> anyhow::Result<()> {
    for prefix in [false, true] {
        let (_directory, log, generation) = batch_fixture()?;
        if prefix {
            log.append_stream_batch(
                "workspace",
                Some("conversation"),
                "root",
                &generation,
                vec![original(1, "seed", false)],
            )?;
        }
        let store = log.store.get()?;
        let database = store.database();
        let before = stored_counts(database)?;
        let head = store.latest_change_position("workspace", "conversation")?;
        let before_coverage = store.publication("workspace", "conversation", "coverage")?;
        write_business(database, |connection| {
            connection.execute_batch(if prefix {
            "CREATE TRIGGER reject_final_coverage BEFORE UPDATE ON echo_product_chat_projection WHEN NEW.publication_key='coverage' BEGIN SELECT RAISE(ABORT,'original final coverage update rejected'); END;"
        } else {"CREATE TRIGGER reject_final_coverage BEFORE INSERT ON echo_product_chat_projection WHEN NEW.publication_key='coverage' BEGIN SELECT RAISE(ABORT,'original final coverage insert rejected'); END;"})
            .map_err(|error|storage_error("install final coverage rejection",error))
        })?;
        let rejected = log.append_stream_batch(
            "workspace",
            Some("conversation"),
            "root",
            &generation,
            (0..64)
                .map(|index| original(index + 2, "all source writes must roll back", false))
                .collect(),
        );
        assert!(matches!(rejected, Err(ChatEventLogError::Storage(_))));
        assert_eq!(
            stored_counts(database)?,
            before,
            "source/change/usage/control/blob/window writes roll back with final coverage"
        );
        assert_eq!(
            store.latest_change_position("workspace", "conversation")?,
            head
        );
        assert_eq!(
            store.publication("workspace", "conversation", "coverage")?,
            before_coverage
        );
        assert_eq!(*store.signal.latest.lock().unwrap(), head);
        let stream = stream_id("workspace", Some("conversation"), "root")?;
        let cached = log
            .streams
            .get(&stream)
            .expect("unchanged cached authority");
        let guard = lock_cached_stream(cached.value());
        let authority = guard.as_ref().expect("original cached authority");
        assert_eq!(authority.journal.last_sequence(), head);
        assert_eq!(authority.pins.cursor, head);
    }
    Ok(())
}

#[test]
fn batch_coverage_rejects_missing_bad_gap_stale_head_generation_and_overflow_without_history_repair()
-> anyhow::Result<()> {
    for mutation in [
        "missing",
        "bad",
        "generation",
        "gap",
        "head",
        "revision",
        "position_overflow",
    ] {
        let (_directory, log, generation) = batch_fixture()?;
        log.append_stream_batch(
            "workspace",
            Some("conversation"),
            "root",
            &generation,
            vec![original(1, "seed", false)],
        )?;
        let store = log.store.get()?;
        let database = store.database();
        let scope = chat_event_scope("workspace", "conversation");
        let mut expected_head = 1;
        write_business(database, |connection| {
            let row = read_publication(connection, &scope, "coverage")?.expect("fixture coverage");
            let mut payload = row.source.clone();
            match mutation {
                "missing" => {
                    connection.execute("DELETE FROM echo_product_chat_projection WHERE workspace_id='workspace' AND conversation_id='conversation' AND publication_key='coverage'",[]).map_err(|error|storage_error("remove coverage",error))?;
                    return Ok(());
                }
                "bad" => payload = serde_json::json!({"sequence":1,"state":"bad-original-current"}),
                "generation" => {
                    payload["journal_identity"] = serde_json::json!(JournalIdentity::new().as_str())
                }
                "gap" => {
                    payload["state"]["presentation"]["through_sequence"] = serde_json::json!(0)
                }
                "head" => expected_head = 0,
                "revision" => {
                    connection.execute("UPDATE echo_product_chat_projection SET revision=?1 WHERE workspace_id='workspace' AND conversation_id='conversation' AND publication_key='coverage'",
                    [echo_agent::sqlite::encode_sequence(u64::MAX).to_vec()]).map_err(|error|storage_error("overflow coverage revision",error))?;
                    return Ok(());
                }
                "position_overflow" => {
                    expected_head = u64::MAX;
                    payload["sequence"] = serde_json::json!(u64::MAX);
                    for kind in ["usage", "presentation", "tool_requests"] {
                        payload["state"][kind]["through_sequence"] = serde_json::json!(u64::MAX);
                    }
                }
                _ => unreachable!(),
            }
            let body =
                echo_agent::sqlite::put_json(connection, echo_agent::sqlite::CODEC_JSON, &payload)?;
            connection.execute("UPDATE echo_product_chat_projection SET source_content_id=?1 WHERE workspace_id='workspace' AND conversation_id='conversation' AND publication_key='coverage'",[body])
                .map_err(|error|storage_error("set bad current coverage",error))?;
            Ok(())
        })?;
        let before = stored_counts(database)?;
        let events = vec![original(2, "must not repair original current", false)];
        let result = store.append_stream_changes(
            &scope,
            &generation,
            expected_head,
            fixed_stream_changes(&events, 200),
        );
        match mutation {
            "head" => assert!(matches!(
                result,
                Err(ChatEventLogError::StaleRevision { .. })
            )),
            "revision" | "position_overflow" => {
                assert!(matches!(result, Err(ChatEventLogError::Storage(_))))
            }
            _ => assert!(matches!(result, Err(ChatEventLogError::Corrupt { .. }))),
        }
        assert_eq!(
            stored_counts(database)?,
            before,
            "invalid current coverage cannot be repaired by replay or partial writes: {mutation}"
        );
        assert_eq!(*store.signal.latest.lock().unwrap(), 1);
        let wrong = JournalIdentity::new();
        assert!(matches!(
            store.append_stream_changes(
                &scope,
                &wrong,
                expected_head,
                fixed_stream_changes(&events, 200)
            ),
            Err(ChatEventLogError::NativeHistoryReadChanged)
        ));
    }
    Ok(())
}

#[test]
fn batch_coverage_uses_current_head_without_replaying_100k_unrelated_historical_bodies()
-> anyhow::Result<()> {
    let (_directory, log, generation) = batch_fixture()?;
    log.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        vec![original(1, "seed", false)],
    )?;
    let store = log.store.get()?;
    let database = store.database();
    let scope = chat_event_scope("workspace", "conversation");
    write_business(database, |connection| {
        let body = echo_agent::sqlite::put_json(
            connection,
            echo_agent::sqlite::CODEC_JSON,
            &serde_json::json!({"historical":"not a valid chat envelope; current batch must not decode it"}),
        )?;
        let inserted=connection.execute("WITH RECURSIVE seq(n) AS(VALUES(0) UNION ALL SELECT n+1 FROM seq WHERE n+1<100000)
            INSERT INTO echo_product_chat_change(workspace_id,conversation_id,change_id,position,change_kind,payload_content_id,created_at)
            SELECT 'workspace','conversation',printf('historical-%06d',n),CAST(printf('%08d',n+10000000) AS BLOB),'agent',?1,'original-historical-time' FROM seq",
            [body]).map_err(|error|storage_error("insert unrelated historical source fixtures",error))?;
        assert_eq!(inserted, 100000);
        Ok(())
    })?;
    let before = stored_counts(database)?;
    let events = vec![
        original(2, "new current source", false),
        original(3, "next current source", false),
    ];
    let appended =
        store.append_stream_changes(&scope, &generation, 1, fixed_stream_changes(&events, 300))?;
    assert_eq!(
        appended
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    let coverage = store
        .publication("workspace", "conversation", "coverage")?
        .expect("authoritative final coverage");
    assert_eq!(coverage.revision, 3);
    assert_eq!(coverage.source["sequence"], serde_json::json!(3));
    let after = stored_counts(database)?;
    assert_eq!(
        after[0],
        before[0] + 2,
        "the batch must append only its two original changes"
    );
    // Removing the current coverage remains a hard error even though 100001
    // rows are present. Historical bodies cannot manufacture its original head.
    write_business(database, |connection| {
        connection.execute("DELETE FROM echo_product_chat_projection
        WHERE workspace_id='workspace' AND conversation_id='conversation' AND publication_key='coverage'",[])
        .map(|_|()).map_err(|error|storage_error("remove only authoritative current head",error))
    })?;
    let before = stored_counts(database)?;
    assert!(matches!(
        store.append_stream_changes(&scope, &generation, 3, fixed_stream_changes(&events, 300)),
        Err(ChatEventLogError::Corrupt { .. })
    ));
    assert_eq!(stored_counts(database)?, before);
    Ok(())
}

#[test]
fn final_batch_coverage_cas_rejects_revision_changed_inside_transaction_and_rolls_back()
-> anyhow::Result<()> {
    let (_directory, log, generation) = batch_fixture()?;
    log.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        vec![original(1, "seed", false)],
    )?;
    let store = log.store.get()?;
    let database = store.database();
    write_business(database, |connection| {
        connection.execute_batch("CREATE TRIGGER invalidate_original_coverage
        AFTER INSERT ON echo_product_chat_change WHEN NEW.position=X'0000000000000002'
        BEGIN UPDATE echo_product_chat_projection SET revision=X'0000000000000002'
        WHERE workspace_id=NEW.workspace_id AND conversation_id=NEW.conversation_id AND publication_key='coverage'; END;")
        .map_err(|error|storage_error("install unexpected same-transaction current mutation",error))
    })?;
    let before = stored_counts(database)?;
    let before_coverage = store.publication("workspace", "conversation", "coverage")?;
    let rejected = log.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        vec![
            original(2, "must not mask original CAS conflict", false),
            original(3, "also rollback", false),
        ],
    );
    assert!(matches!(
        rejected,
        Err(ChatEventLogError::StaleRevision {
            expected: 1,
            actual: 2,
            ..
        })
    ));
    assert_eq!(stored_counts(database)?, before);
    assert_eq!(
        store.publication("workspace", "conversation", "coverage")?,
        before_coverage
    );
    assert_eq!(*store.signal.latest.lock().unwrap(), 1);
    Ok(())
}

#[test]
fn final_batch_fences_original_generation_and_head_source_drift_without_revision_change()
-> anyhow::Result<()> {
    for mutation in ["generation", "head", "source"] {
        let (_directory, log, generation) = batch_fixture()?;
        log.append_stream_batch(
            "workspace",
            Some("conversation"),
            "root",
            &generation,
            vec![original(1, "seed", false)],
        )?;
        let store = log.store.get()?;
        let database = store.database();
        let coverage = store
            .publication("workspace", "conversation", "coverage")?
            .expect("original coverage");
        write_business(database, |connection| {
            let mut payload = coverage.source.clone();
            let (content, table, key_column, key) = if mutation == "generation" {
                let id = echo_agent::sqlite::put_json(
                    connection,
                    echo_agent::sqlite::CODEC_JSON,
                    &JournalIdentity::new().as_str(),
                )?;
                (
                    id,
                    "echo_product_chat_control",
                    "control_id",
                    CHAT_SCOPE_GENERATION_CONTROL,
                )
            } else {
                if mutation == "head" {
                    payload["sequence"] = serde_json::json!(999);
                } else {
                    payload["state"]["usage"]["turns"] = serde_json::json!(999);
                }
                let id = echo_agent::sqlite::put_json(
                    connection,
                    echo_agent::sqlite::CODEC_JSON,
                    &payload,
                )?;
                (
                    id,
                    "echo_product_chat_projection",
                    "publication_key",
                    "coverage",
                )
            };
            // Bind a pre-created immutable content ID through a SQL literal;
            // the trigger deliberately leaves the original revision unchanged.
            let field = if mutation == "generation" {
                "payload_content_id"
            } else {
                "source_content_id"
            };
            let sql=format!("CREATE TRIGGER drift_original_current AFTER INSERT ON echo_product_chat_change
                WHEN NEW.position=X'0000000000000002' BEGIN UPDATE {table} SET {field}='{}'
                WHERE workspace_id=NEW.workspace_id AND conversation_id=NEW.conversation_id AND {key_column}='{key}'; END;",
                content.replace('\'',"''"));
            connection.execute_batch(&sql).map_err(|error| {
                storage_error("install original generation/head/source drift", error)
            })
        })?;
        let before = stored_counts(database)?;
        let rejected = log.append_stream_batch(
            "workspace",
            Some("conversation"),
            "root",
            &generation,
            vec![
                original(2, "preserve exact original fence", false),
                original(3, "also rolled back", false),
            ],
        );
        match mutation {
            "generation" => assert!(matches!(
                rejected,
                Err(ChatEventLogError::NativeHistoryReadChanged)
            )),
            "head" => assert!(matches!(
                rejected,
                Err(ChatEventLogError::StaleRevision {
                    expected: 1,
                    actual: 999,
                    ..
                })
            )),
            "source" => assert!(matches!(rejected, Err(ChatEventLogError::Storage(_)))),
            _ => unreachable!(),
        }
        assert_eq!(
            stored_counts(database)?,
            before,
            "all original rows roll back on {mutation} fence rejection"
        );
        assert_eq!(
            store.publication("workspace", "conversation", "coverage")?,
            Some(coverage)
        );
        assert_eq!(
            store.current_generation("workspace", "conversation")?,
            Some(generation)
        );
        assert_eq!(*store.signal.latest.lock().unwrap(), 1);
        let stream = stream_id("workspace", Some("conversation"), "root")?;
        let cached = log.streams.get(&stream).expect("original stream cache");
        let guard = lock_cached_stream(cached.value());
        let authority = guard.as_ref().expect("unchanged original cache");
        assert_eq!(authority.journal.last_sequence(), 1);
        assert_eq!(authority.pins.cursor, 1);
    }
    Ok(())
}

#[test]
fn stream_batch_has_one_commit_preserves_source_hashes_and_all_current_publications()
-> anyhow::Result<()> {
    let (_temp, log, generation) = batch_fixture()?;
    COMMITTED_CHAT_TRANSACTIONS.with(|count| count.set(0));
    let originals = (1..=64)
        .map(|sequence| original(sequence, "原内容\n🙂", false))
        .collect::<Vec<_>>();
    let committed = log.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        originals.clone(),
    )?;
    assert_eq!(
        COMMITTED_CHAT_TRANSACTIONS.with(std::cell::Cell::get),
        1,
        "one physical FULL transaction covers the group"
    );
    let read = log.replay("workspace", Some("conversation"), "root", 0)?;
    assert_eq!(read.events.len(), 64);
    for (index, ((stored, written), original)) in read
        .events
        .iter()
        .zip(&committed)
        .zip(&originals)
        .enumerate()
    {
        assert_eq!(stored.sequence, index as u64 + 1);
        assert_eq!(stored.event_id, written.event_id);
        assert_eq!(
            serde_json::to_value(&stored.payload)?,
            serde_json::to_value(original)?
        );
        let persisted = PersistedChatEvent {
            schema_version: stored.schema_version,
            stream_id: stored.stream_id.clone(),
            workspace_id: stored.workspace_id.clone(),
            conversation_id: stored.conversation_id.clone(),
            root_turn_id: stored.root_turn_id.clone(),
            turn_id: stored.turn_id.clone(),
            message_id: stored.message_id.clone(),
            timestamp: stored.timestamp,
            payload: stored.payload.clone(),
        };
        assert_eq!(
            stored.content_hash,
            change_content_hash(stored.sequence, &persisted)?
        );
        assert_eq!(
            stored.event_id,
            stable_event_id(&stored.stream_id, stored.sequence, &stored.content_hash)
        );
    }
    let coverage = crate::chat_event_log::chat_event_store_tests::checkpoint_payload(
        &log,
        "workspace",
        "conversation",
        "coverage",
    )
    .map_err(anyhow::Error::msg)?
    .expect("current native coverage must commit with every source");
    let coverage: PersistedCheckpoint<NativePublicationCoverage> =
        serde_json::from_value(coverage)?;
    assert_eq!(coverage.sequence, 64);
    assert_eq!(coverage.journal_identity, generation.as_str());
    let stream = stream_id("workspace", Some("conversation"), "root")?;
    let cached = log
        .stream_journal(&stream, false)?
        .expect("committed authority");
    let guard = lock_cached_stream(&cached);
    let authority = guard.as_ref().expect("committed authority");
    for (expected, original) in committed.iter().zip(&originals) {
        let ChatDriverEvent::Agent(event) = original else {
            unreachable!()
        };
        let AgentEvent::AssistantMessage { block } = &event.payload else {
            unreachable!()
        };
        let key = native_publication_key("block", block)?;
        let source = read_native_publication_anchor(authority, &key, Some(64))?;
        assert_eq!(source.len(), 1);
        assert_eq!(
            serde_json::to_value(&source[0])?,
            serde_json::to_value(expected)?,
            "current full source proof must remain exactly the original committed envelope"
        );
    }
    drop(guard);
    let current = log
        .store
        .get()?
        .latest_change_position("workspace", "conversation")?;
    assert_eq!(current, 64);
    Ok(())
}

#[test]
fn rejected_middle_of_stream_batch_rolls_back_sources_current_rows_and_signal() -> anyhow::Result<()>
{
    let (_temp, log, generation) = batch_fixture()?;
    let database = log.store.get()?.database().clone();
    let floor = log
        .store
        .get()?
        .latest_change_position("workspace", "conversation")?;
    let before = read_business(&database, |connection| {
        connection
            .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| storage_error("count original contents", error))
    })?;
    write_business(&database, |connection| {
        connection.execute_batch("CREATE TRIGGER reject_second_stream BEFORE INSERT ON echo_product_chat_change WHEN NEW.position=X'0000000000000002' BEGIN SELECT RAISE(ABORT,'original middle failure'); END;")
            .map_err(|error| storage_error("install middle failure", error))
    })?;
    assert!(
        log.append_stream_batch(
            "workspace",
            Some("conversation"),
            "root",
            &generation,
            vec![
                original(1, "first", false),
                original(2, "second", false),
                original(3, "third", false)
            ]
        )
        .is_err()
    );
    assert_eq!(
        log.store
            .get()?
            .latest_change_position("workspace", "conversation")?,
        floor
    );
    assert_eq!(
        *log.store.get()?.signal.latest.lock().unwrap(),
        floor,
        "rolled-back positions must not notify readers"
    );
    let residual_current = read_business(&database, |connection| {
        connection.query_row("SELECT
            (SELECT COUNT(*) FROM echo_product_chat_turn) +
            (SELECT COUNT(*) FROM echo_product_chat_projection) +
            (SELECT COUNT(*) FROM echo_product_chat_control WHERE control_kind != 'scope_generation')",
            [], |row| row.get::<_, i64>(0))
            .map_err(|error| storage_error("count rolled back current rows", error))
    })?;
    assert_eq!(residual_current, 0);
    assert!(
        log.replay("workspace", Some("conversation"), "root", 0)?
            .events
            .is_empty()
    );
    let after = read_business(&database, |connection| {
        connection
            .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| storage_error("count rolled back contents", error))
    })?;
    assert_eq!(
        before, after,
        "source/current/blob references all share rollback"
    );
    write_business(&database, |connection| {
        connection
            .execute_batch("DROP TRIGGER reject_second_stream")
            .map_err(|error| storage_error("remove failure", error))
    })?;
    let retry = log.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        vec![
            original(1, "first", false),
            original(2, "second", false),
            original(3, "third", false),
        ],
    )?;
    assert_eq!(
        retry.iter().map(|event| event.sequence).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    Ok(())
}

#[test]
fn buffered_stream_generation_cannot_recreate_deleted_or_replacement_scope() -> anyhow::Result<()> {
    let (_temp, log, generation) = batch_fixture()?;
    log.remove_conversation("workspace", "conversation")?;
    assert!(matches!(
        log.append_stream_batch(
            "workspace",
            Some("conversation"),
            "root",
            &generation,
            vec![original(1, "late", false)]
        ),
        Err(ChatEventLogError::NativeHistoryReadChanged)
    ));
    assert!(!log.store.get()?.scope_exists("workspace", "conversation")?);
    let replacement = log.bind_stream_generation("workspace", Some("conversation"), "root")?;
    assert_ne!(generation, replacement);
    assert!(matches!(
        log.append_stream_batch(
            "workspace",
            Some("conversation"),
            "root",
            &generation,
            vec![original(1, "late", false)]
        ),
        Err(ChatEventLogError::NativeHistoryReadChanged)
    ));
    assert_eq!(
        log.store
            .get()?
            .latest_change_position("workspace", "conversation")?,
        0
    );
    Ok(())
}

#[test]
fn alternating_logs_keep_contiguous_batch_positions_and_bounded_subscription() -> anyhow::Result<()>
{
    let (_temp, log, generation) = batch_fixture()?;
    let second = ChatEventLog::from_database(log.store.get()?.database().clone())?;
    let first = log.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        vec![original(1, "a", false), original(2, "b", false)],
    )?;
    let middle = second.append(
        "workspace",
        Some("conversation"),
        "root",
        ChatDriverEvent::TurnStatus {
            status: "running".into(),
        },
    )?;
    let last = log.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        vec![original(3, "c", false), original(4, "d", false)],
    )?;
    let expected = first
        .into_iter()
        .chain(std::iter::once(middle))
        .chain(last)
        .collect::<Vec<_>>();
    let mut reader = second
        .store
        .get()?
        .subscribe(chat_event_scope("workspace", "conversation"), 2);
    let mut received = Vec::new();
    loop {
        let page = reader.read()?;
        assert!(page.len() <= 2);
        if page.is_empty() {
            break;
        }
        received.extend(page);
    }
    assert_eq!(
        received
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
    assert_eq!(
        serde_json::to_value(received)?,
        serde_json::to_value(expected)?
    );
    Ok(())
}

#[tokio::test]
async fn late_native_stream_after_waiting_keeps_exact_pending_hitl_and_turn_revision()
-> anyhow::Result<()> {
    use crate::hitl::{ChannelHumanLoopProvider, ChannelHumanLoopResolution, HitlRequestScope};
    use echo_agent::human_loop::{HumanLoopProvider, HumanLoopRequest, HumanLoopResponse};
    let (_temp, log, generation) = batch_fixture()?;
    let database = log.sqlite_database()?;
    let late = ChatEventLog::from_database(database.clone())?;
    assert!(late.sqlite_database()?.same_owner(&database));
    assert_eq!(
        late.bind_stream_generation("workspace", Some("conversation"), "root")?,
        generation
    );
    let scope = chat_event_scope("workspace", "conversation");
    let store = log.store.get()?;
    let provider = Arc::new(
        ChannelHumanLoopProvider::new()
            .with_scope(HitlRequestScope {
                workspace_id: Some("workspace".into()),
                host_generation: Some("original-host".into()),
                conversation_id: Some("conversation".into()),
                root_turn_id: Some("root".into()),
                turn_id: Some("turn".into()),
                ..Default::default()
            })
            .with_journal(log.clone()),
    );
    let mut prompts = provider.subscribe_prompts();
    let requesting = provider.clone();
    let waiting_response = tokio::spawn(async move {
        let mut request =
            HumanLoopRequest::input("original question with exact response ownership");
        request.request_id = Some("original-question".into());
        request.timeout = Some(Duration::from_secs(5));
        requesting.request(request).await
    });
    tokio::time::timeout(Duration::from_secs(2), prompts.recv()).await??;
    let active = log.active_hitl_requests("workspace", "conversation", None, 1)?;
    assert_eq!(active.requests.len(), 1);
    let current = active.requests[0].clone();
    let identity = current.receipt.identity.clone();
    assert!(log.hitl_request_is_pending(&current.receipt)?);
    let waiting = store
        .turn("turn")?
        .expect("actual provider must persist typed waiting state");
    let pending = store
        .controls(
            "workspace",
            "conversation",
            CHAT_CONTROL_HITL,
            Some("pending"),
        )?
        .into_iter()
        .next()
        .expect("actual producer current HITL row");
    let request = log.replay("workspace", Some("conversation"), "root", 0)?.events
        .into_iter().find(|event|matches!(&event.payload, ChatDriverEvent::InputRequest {identity:Some(actual),..} if actual==&identity))
        .expect("original canonical request event");
    assert_eq!(waiting.status, "waiting_input");
    assert_eq!(waiting.revision, 2);
    assert_eq!(pending.revision, current.revision);
    // The second log cached this scope before the wait. A late original event
    // and then a full native batch must not advance either waiting authority.
    let ordinary = original(1, "late original ordinary delta", false);
    let single = late.append("workspace", Some("conversation"), "root", ordinary.clone())?;
    let first = original(2, "", false);
    let mut second = original(3, "late signed reasoning原文", false);
    if let ChatDriverEvent::Agent(event) = &mut second
        && let AgentEvent::AssistantMessage { block } = &mut event.payload
    {
        block.reasoning = Some(echo_agent::llm::types::ReasoningBlock::Signed {
            thinking: "原推理，不改写为批准正文".into(),
            signature: "signed:18446744073709551615:{opaque}".into(),
        });
    }
    let batch = late.append_stream_batch(
        "workspace",
        Some("conversation"),
        "root",
        &generation,
        vec![first.clone(), second.clone()],
    )?;
    let completed_block = original(4, "original complete block", true);
    assert!(
        matches!(
            late.append_stream_batch(
                "workspace",
                Some("conversation"),
                "root",
                &generation,
                vec![completed_block.clone()]
            ),
            Err(ChatEventLogError::InvalidEvent(_))
        ),
        "block completion remains a semantic flush boundary"
    );
    let completed = late.append(
        "workspace",
        Some("conversation"),
        "root",
        completed_block.clone(),
    )?;
    let expected = [single, batch[0].clone(), batch[1].clone(), completed];
    let original_events = [ordinary, first, second, completed_block];

    // A valid envelope with foreign coordinates still cannot use the pending
    // execution, and the existing byte budget is not relaxed by a waiting turn.
    let foreign_identity =
        EventIdentity::for_chat(Some("foreign-conversation".into()), "turn", "root", None)?
            .with_execution_id("execution")?;
    let AgentEvent::AssistantMessage { block } = (match &original_events[0] {
        ChatDriverEvent::Agent(event) => event.payload.clone(),
        _ => unreachable!(),
    }) else {
        unreachable!()
    };
    let foreign = ChatDriverEvent::Agent(Box::new(EventEnvelope::new(
        &foreign_identity,
        5,
        None,
        AgentEvent::AssistantMessage { block },
    )?));
    assert!(matches!(
        late.append_stream_batch(
            "workspace",
            Some("conversation"),
            "root",
            &generation,
            vec![foreign]
        ),
        Err(ChatEventLogError::InvalidIdentity(_))
    ));
    let half = "x".repeat(MAX_BYTES / 2);
    assert!(matches!(
        late.append_stream_batch(
            "workspace",
            Some("conversation"),
            "root",
            &generation,
            vec![original(5, &half, false), original(6, &half, false)]
        ),
        Err(ChatEventLogError::InvalidEvent(_))
    ));

    assert_eq!(
        store.turn("turn")?,
        Some(waiting.clone()),
        "late native persistence must not reset waiting state, payload, revision or timestamps"
    );
    assert_eq!(
        late.store
            .get()?
            .conversation_control("workspace", "conversation", &pending.control_id)?,
        Some(pending.clone()),
        "late ordinary events must not change original pending HITL identity/revision"
    );
    assert!(
        matches!(
            late.store.get()?.advance_turn(
                &scope,
                ChatTurnWrite {
                    turn_id: "turn",
                    root_turn_id: "root",
                    status: "running",
                    payload: serde_json::Value::Null,
                    expected_revision: Some(waiting.revision - 1),
                }
            ),
            Err(ChatEventLogError::StaleRevision { .. })
        ),
        "another handle still needs the actual waiting revision"
    );
    assert!(
        matches!(
            late.store.get()?.put_control(
                &scope,
                ChatControlWrite {
                    control_id: &pending.control_id,
                    turn_id: Some("turn"),
                    control_kind: CHAT_CONTROL_HITL,
                    status: "answered",
                    payload: pending.payload.clone(),
                    position: None,
                    expected_revision: Some(pending.revision - 1),
                }
            ),
            Err(ChatEventLogError::StaleRevision { .. })
        ),
        "same-owner handles cannot replace pending HITL with stale CAS"
    );
    assert_eq!(store.turn("turn")?, Some(waiting));
    assert_eq!(
        store.conversation_control("workspace", "conversation", &pending.control_id)?,
        Some(pending.clone())
    );

    let replay = log.replay("workspace", Some("conversation"), "root", request.sequence)?;
    assert_eq!(replay.latest_cursor, request.sequence + 4);
    assert_eq!(replay.events.len(), 4);
    for (index, ((actual, expected), original)) in replay
        .events
        .iter()
        .zip(&expected)
        .zip(&original_events)
        .enumerate()
    {
        assert_eq!(actual.sequence, request.sequence + index as u64 + 1);
        assert_eq!(
            serde_json::to_value(actual)?,
            serde_json::to_value(expected)?
        );
        assert_eq!(
            serde_json::to_value(&actual.payload)?,
            serde_json::to_value(original)?
        );
        let persisted = PersistedChatEvent {
            schema_version: actual.schema_version,
            stream_id: actual.stream_id.clone(),
            workspace_id: actual.workspace_id.clone(),
            conversation_id: actual.conversation_id.clone(),
            root_turn_id: actual.root_turn_id.clone(),
            turn_id: actual.turn_id.clone(),
            message_id: actual.message_id.clone(),
            timestamp: actual.timestamp,
            payload: actual.payload.clone(),
        };
        assert_eq!(
            actual.content_hash,
            change_content_hash(actual.sequence, &persisted)?
        );
        assert_eq!(
            actual.event_id,
            stable_event_id(&actual.stream_id, actual.sequence, &actual.content_hash)
        );
    }
    assert_eq!(
        late.current_hitl_request(&identity)?
            .expect("actual current wait")
            .revision,
        current.revision
    );
    assert!(matches!(
        provider.try_resolve_message(&format!(
            "/reply {} original answer",
            identity.response_target
        )),
        ChannelHumanLoopResolution::Resolved(_)
    ));
    assert!(
        matches!(waiting_response.await??, HumanLoopResponse::Text(answer) if answer=="original answer")
    );
    assert_eq!(
        log.current_hitl_request(&identity)?
            .expect("original settlement")
            .status,
        crate::chat_event_log::HitlRequestStatus::Settled
    );
    Ok(())
}

#[tokio::test]
async fn batch_observer_runs_once_before_publish_and_failure_prevents_chat_commit()
-> anyhow::Result<()> {
    let capture = Arc::new(Capture::default());
    let observations = Arc::new(Mutex::new(Vec::new()));
    let retained = observations.clone();
    let captured = capture.clone();
    let observer: ChatJournalBatchObserver = Arc::new(move |events| {
        let retained = retained.clone();
        let captured = captured.clone();
        Box::pin(async move {
            assert!(captured.groups.lock().unwrap().is_empty());
            retained.lock().unwrap().push(events.len());
            Err(ReactError::Other("original Task Note commit failed".into()))
        })
    });
    let cancel = CancellationToken::new();
    let session = ChatJournalSession::new_internal(
        capture.clone(),
        vec![],
        cancel.clone(),
        Duration::from_secs(60),
        Some(observer),
    );
    session.on_event(original(1, "first", false)).await?;
    session.on_event(original(2, "second", false)).await?;
    assert!(session.flush().await.is_err());
    assert!(session.close().await.is_err());
    assert_eq!(*observations.lock().unwrap(), [2]);
    assert!(capture.groups.lock().unwrap().is_empty());
    assert!(cancel.is_cancelled());
    assert_eq!(session.failure().unwrap().code, "task_native_projection");
    Ok(())
}

#[test]
fn retaining_shares_live_registry_and_cache_without_leaking_a_request_guard() -> anyhow::Result<()>
{
    struct Resource(Arc<AtomicUsize>);
    impl Drop for Resource {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())?;
    let dropped = Arc::new(AtomicUsize::new(0));
    let retained = log.retaining(Resource(dropped.clone()));
    assert!(Arc::ptr_eq(&log.streams, &retained.streams));
    assert!(Arc::ptr_eq(&log.stream_access, &retained.stream_access));
    assert!(Arc::ptr_eq(&log.live_sinks, &retained.live_sinks));
    assert!(Arc::ptr_eq(
        &log.store.get()?.signal,
        &retained.store.get()?.signal
    ));
    retained.bind_stream_generation("workspace", Some("conversation"), "root")?;
    assert_eq!(
        log.streams.len(),
        1,
        "the original cache contains the first retained open"
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    drop(retained);
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "cached authorities must not keep an individual request's lifetime"
    );
    assert_eq!(log.streams.len(), 1);
    assert!(log.store.get()?.scope_exists("workspace", "conversation")?);
    Ok(())
}

#[tokio::test]
async fn cancelled_frontier_wait_keeps_retained_log_until_original_blocking_read_exits()
-> anyhow::Result<()> {
    struct Resource(Arc<AtomicUsize>);
    impl Drop for Resource {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let (_temp, log, _generation) = batch_fixture()?;
    let dropped = Arc::new(AtomicUsize::new(0));
    let retained = Arc::new(log.retaining(Resource(dropped.clone())));
    let stream = stream_id("workspace", Some("conversation"), "root")?;
    let cached = log
        .stream_journal(&stream, false)?
        .expect("original authority");
    let frozen_cached = cached.clone();
    let (entered, entry) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let freeze = std::thread::spawn(move || {
        let frozen = lock_cached_stream(&frozen_cached);
        let _ = entered.send(());
        let released = released.recv_timeout(Duration::from_secs(5));
        drop(frozen);
        released
    });
    tokio::time::timeout(Duration::from_secs(2), entry).await??;
    let owners = Arc::strong_count(&cached);
    let reading = tokio::spawn(async move {
        retained
            .conversation_input_frontier(&ConversationInputAddress {
                workspace_id: "workspace".into(),
                conversation_id: "conversation".into(),
            })
            .await
    });
    // The real spawn_blocking read clones this exact authority before waiting
    // for its mutex. Its increased strong count is an actual entry witness.
    tokio::time::timeout(Duration::from_secs(2), async {
        while Arc::strong_count(&cached) == owners {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    reading.abort();
    let _ = reading.await;
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        0,
        "cancelling the async waiter cannot release an in-flight read's original I/O receipt"
    );
    release.send(())?;
    tokio::task::spawn_blocking(move || freeze.join())
        .await?
        .map_err(|_| anyhow::anyhow!("frozen cache owner panicked"))??;
    tokio::time::timeout(Duration::from_secs(2), async {
        while dropped.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    Ok(())
}
