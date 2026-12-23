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
fn cross_log_delete_recreate_same_head_retires_original_reader_and_origin() -> anyhow::Result<()> {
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
    let mut reader = first.channel_reader_after("workspace", Some("conversation"), "root", 0)?;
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
