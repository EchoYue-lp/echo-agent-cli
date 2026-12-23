use super::*;

const WORKSPACE: &str = "snapshot-workspace";
const CONVERSATION: &str = "snapshot-conversation";
const TURN: &str = "snapshot-turn";

fn append_status(log: &ChatEventLog) -> Result<ChatEventEnvelope, String> {
    log.append(
        WORKSPACE,
        Some(CONVERSATION),
        TURN,
        ChatDriverEvent::TurnStatus {
            status: "running".to_string(),
        },
    )
    .map_err(|error| error.to_string())
}

#[test]
fn replay_window_reports_frozen_head_and_uses_it_as_upper_bound() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    for _ in 0..5 {
        append_status(&log)?;
    }
    let store = log.store.get().map_err(|error| error.to_string())?;
    let window = store
        .replay_window(WORKSPACE, CONVERSATION, 0, 2)
        .map_err(|error| error.to_string())?;
    assert_eq!(window.latest_cursor, 5);
    assert_eq!(window.retained_earliest_cursor, Some(1));
    assert_eq!(window.returned_earliest_cursor, Some(4));
    assert!(window.truncated, "the read is capped at the replay budget");
    assert!(
        window
            .events
            .iter()
            .all(|event| event.sequence <= window.latest_cursor),
        "a replay snapshot must never serve an event past its reported head"
    );
    assert_eq!(
        window
            .events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![4, 5]
    );
    assert!(
        window.journal_identity.is_some(),
        "the window carries the scope generation it was read under"
    );

    // An absent scope reports an empty window without inventing a generation.
    let empty = store
        .replay_window(WORKSPACE, "snapshot-absent", 0, 10)
        .map_err(|error| error.to_string())?;
    assert_eq!(empty.latest_cursor, 0);
    assert!(empty.events.is_empty());
    assert!(!empty.truncated);
    assert!(empty.journal_identity.is_none());
    Ok(())
}

#[test]
fn change_snapshot_matches_head_floor_and_generation_after_prune() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    for _ in 0..5 {
        append_status(&log)?;
    }
    let store = log.store.get().map_err(|error| error.to_string())?;
    let snapshot = store
        .change_snapshot(WORKSPACE, CONVERSATION)
        .map_err(|error| error.to_string())?;
    assert_eq!(snapshot.head, 5);
    assert_eq!(snapshot.retained_floor, Some(1));
    assert_eq!(
        snapshot.head,
        store
            .latest_change_position(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?
    );
    assert_eq!(
        snapshot.retained_floor,
        store
            .earliest_change_position(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?
    );
    let identity = snapshot
        .identity
        .clone()
        .ok_or("snapshot identity missing")?;

    store
        .prune_conversation_retention(WORKSPACE, CONVERSATION, 2, 0)
        .map_err(|error| error.to_string())?;
    let pruned = store
        .change_snapshot(WORKSPACE, CONVERSATION)
        .map_err(|error| error.to_string())?;
    assert_eq!(pruned.head, 5, "pruning must not move the coverage head");
    assert_eq!(pruned.retained_floor, Some(4));
    assert_eq!(pruned.identity, Some(identity));
    let window = store
        .replay_window(WORKSPACE, CONVERSATION, 0, 10)
        .map_err(|error| error.to_string())?;
    assert_eq!(window.retained_earliest_cursor, Some(4));
    assert_eq!(window.returned_earliest_cursor, Some(4));
    assert_eq!(window.latest_cursor, 5);
    assert!(
        window.truncated,
        "reading from cursor 0 crosses the new floor"
    );
    Ok(())
}

#[test]
fn bounded_change_read_never_crosses_through_position() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    for _ in 0..5 {
        append_status(&log)?;
    }
    let database = log
        .store
        .get()
        .map_err(|error| error.to_string())?
        .database()
        .clone();
    let seqs = read_business(&database, |connection| {
        let generation =
            read_chat_generation(connection, &chat_event_scope(WORKSPACE, CONVERSATION))?
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let events = read_changes_in_range(
            connection,
            WORKSPACE,
            CONVERSATION,
            0,
            Some(3),
            10,
            Some(&generation),
        )?;
        assert!(
            events
                .iter()
                .all(|event| event.journal_generation.as_deref() == Some(generation.as_str()))
        );
        Ok(events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>())
    })
    .map_err(|error| error.to_string())?;
    assert_eq!(seqs, vec![1, 2, 3], "through bound bounds the SQL range");
    let none = read_business(&database, |connection| {
        let generation =
            read_chat_generation(connection, &chat_event_scope(WORKSPACE, CONVERSATION))?
                .ok_or(ChatEventLogError::NativeHistoryReadChanged)?;
        let events = read_changes_in_range(
            connection,
            WORKSPACE,
            CONVERSATION,
            3,
            Some(3),
            10,
            Some(&generation),
        )?;
        Ok(events.len())
    })
    .map_err(|error| error.to_string())?;
    assert_eq!(none, 0);
    // The legacy unbounded helper keeps its old behaviour.
    let store = log.store.get().map_err(|error| error.to_string())?;
    assert_eq!(
        store
            .read_changes(WORKSPACE, CONVERSATION, 0, 10)
            .map_err(|error| error.to_string())?
            .len(),
        5
    );
    Ok(())
}

#[test]
fn replay_cursor_does_not_bind_generation_after_delete_recreate() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    for _ in 0..2 {
        append_status(&log)?;
    }
    let store = log.store.get().map_err(|error| error.to_string())?;
    let first = store
        .replay_window(WORKSPACE, CONVERSATION, 0, 10)
        .map_err(|error| error.to_string())?;
    let first_identity = first
        .journal_identity
        .clone()
        .ok_or("first identity missing")?;
    log.remove_conversation(WORKSPACE, CONVERSATION)
        .map_err(|error| error.to_string())?;
    for _ in 0..2 {
        append_status(&log)?;
    }
    let second = store
        .replay_window(WORKSPACE, CONVERSATION, 0, 10)
        .map_err(|error| error.to_string())?;
    let second_identity = second
        .journal_identity
        .clone()
        .ok_or("second identity missing")?;
    assert_ne!(
        first_identity, second_identity,
        "delete + recreate starts a new chat scope generation"
    );
    assert_eq!(second.latest_cursor, 2, "positions restart at 1");
    let rebound = log
        .replay_for_generation(
            WORKSPACE,
            Some(CONVERSATION),
            TURN,
            2,
            Some(first_identity.as_str()),
        )
        .map_err(|error| error.to_string())?;
    assert!(rebound.cursor_reset);
    assert_eq!(
        rebound
            .events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(
        rebound.journal_generation.as_deref(),
        Some(second_identity.as_str())
    );
    assert!(
        rebound
            .events
            .iter()
            .all(|event| event.journal_generation == rebound.journal_generation)
    );
    let same = log
        .replay_for_generation(
            WORKSPACE,
            Some(CONVERSATION),
            TURN,
            1,
            Some(second_identity.as_str()),
        )
        .map_err(|error| error.to_string())?;
    assert!(!same.cursor_reset);
    assert_eq!(same.events.len(), 1);

    // The old numeric cursor (1) is indistinguishable from a cursor of the
    // new generation: replay reads the replacement event at position 2.
    let replay = log
        .replay(WORKSPACE, Some(CONVERSATION), TURN, 1)
        .map_err(|error| error.to_string())?;
    assert_eq!(
        replay
            .events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![2]
    );
    Ok(())
}

#[test]
fn replay_rejects_change_rows_beyond_the_authoritative_head() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    for _ in 0..2 {
        append_status(&log)?;
    }
    let store = log.store.get().map_err(|error| error.to_string())?;
    let database = store.database().clone();
    // Move the last row to a position past the coverage head. A bounded
    // replay would skip this row entirely (the old unbounded replay decoded
    // it), so the head/tail consistency guard must reject it.
    write_business(&database, |transaction| {
        let changed = transaction
            .execute(
                "UPDATE echo_product_chat_change SET position = ?1
                     WHERE workspace_id = ?2 AND conversation_id = ?3 AND position = ?4",
                echo_agent::sqlite::rusqlite::params![
                    echo_agent::sqlite::encode_sequence(3).to_vec(),
                    WORKSPACE,
                    CONVERSATION,
                    echo_agent::sqlite::encode_sequence(2).to_vec(),
                ],
            )
            .map_err(|error| storage_error("move a chat change row past its head", error))?;
        assert_eq!(changed, 1);
        Ok(())
    })
    .map_err(|error| error.to_string())?;
    let replay = log.replay(WORKSPACE, Some(CONVERSATION), TURN, 0);
    assert!(
        matches!(&replay, Err(ChatEventLogError::Storage(_))),
        "a change row beyond the authoritative head must be rejected, not skipped"
    );
    let window = store.replay_window(WORKSPACE, CONVERSATION, 0, 10);
    assert!(
        window.is_err(),
        "the window read must reject the same inconsistent tail"
    );
    Ok(())
}
