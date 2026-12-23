use super::*;

const WORKSPACE: &str = "retention-workspace";
const CONVERSATION: &str = "retention-conversation";
const TURN: &str = "retention-turn";

fn append_status(log: &ChatEventLog) -> Result<(), String> {
    log.append(
        WORKSPACE,
        Some(CONVERSATION),
        TURN,
        ChatDriverEvent::TurnStatus {
            status: "running".to_string(),
        },
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn append_usage(
    log: &ChatEventLog,
    sequence: u64,
    call: &str,
    attempt: &str,
) -> Result<(), String> {
    use echo_agent::agent::{AgentEvent, EventEnvelope, EventIdentity};
    let payload = AgentEvent::LlmUsage {
        model: "fixture-model".into(),
        prompt_tokens: 10,
        completion_tokens: 5,
        total_tokens: 15,
        cached_prompt_tokens: 0,
        cache_creation_prompt_tokens: 0,
        usage_reported: true,
        observation: Some(echo_agent::agent::ModelCallObservation {
            call_id: call.into(),
            attempt_id: attempt.into(),
            outcome: echo_agent::agent::ModelCallOutcome::Completed,
            request_duration_ms: 1200,
            first_output_ms: Some(400),
            last_output_ms: Some(1200),
            output_samples: 2,
            timing_comparable: true,
        }),
    };
    let identity = EventIdentity::for_chat(Some(CONVERSATION.to_string()), TURN, TURN, None)
        .and_then(|identity| identity.with_execution_id("retention-execution"))
        .map_err(|error| error.to_string())?;
    let envelope = EventEnvelope::new(&identity, sequence, None, payload)
        .map_err(|error| error.to_string())?;
    log.append(
        WORKSPACE,
        Some(CONVERSATION),
        TURN,
        ChatDriverEvent::Agent(Box::new(envelope)),
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn table_count(store: &ChatEventStore, table: &str) -> Result<usize, String> {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    read_business(store.database(), |connection| {
        connection
            .query_row(&sql, [], |row| row.get::<_, i64>(0))
            .map_err(|error| storage_error("count retention test table", error))
    })
    .map(|count| usize::try_from(count).unwrap_or(0))
    .map_err(|error| error.to_string())
}

fn usage_row_count(store: &ChatEventStore) -> Result<usize, String> {
    table_count(store, "echo_product_chat_usage")
}

#[test]
fn prune_conversation_retention_is_one_transaction_and_returns_floor() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    for _ in 0..8 {
        append_status(&log)?;
    }
    let store = log.store.get().map_err(|error| error.to_string())?;
    let before_generation = store
        .current_generation(WORKSPACE, CONVERSATION)
        .map_err(|error| error.to_string())?;
    let before_head = store
        .latest_change_position(WORKSPACE, CONVERSATION)
        .map_err(|error| error.to_string())?;
    assert_eq!(before_head, 8);

    let prune = store
        .prune_conversation_retention(WORKSPACE, CONVERSATION, 3, 0)
        .map_err(|error| error.to_string())?;
    assert_eq!(prune.deleted_changes, 5);
    assert_eq!(prune.retained_changes, 3);
    assert_eq!(prune.retained_floor, Some(6));
    assert_eq!(prune.deleted_usage, 0);

    // Pruning neither advances the authoritative head nor rotates generation.
    assert_eq!(
        store
            .latest_change_position(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?,
        before_head
    );
    assert_eq!(
        store
            .current_generation(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?,
        before_generation
    );
    let events = store
        .read_changes(WORKSPACE, CONVERSATION, 0, 100)
        .map_err(|error| error.to_string())?;
    assert_eq!(
        events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![6, 7, 8]
    );

    // A second prune sees the truthful floor from the table, not a cached count.
    let again = store
        .prune_conversation_retention(WORKSPACE, CONVERSATION, 3, 0)
        .map_err(|error| error.to_string())?;
    assert_eq!(again.deleted_changes, 0);
    assert_eq!(again.retained_changes, 3);
    assert_eq!(again.retained_floor, Some(6));
    Ok(())
}

#[test]
fn retention_prune_failure_rolls_back_changes_and_usage_together() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    for _ in 0..6 {
        append_status(&log)?;
    }
    for index in 1..=4_u64 {
        append_usage(
            &log,
            index,
            &format!("retention-call-{index}"),
            &format!("retention-attempt-{index}"),
        )?;
    }
    let store = log.store.get().map_err(|error| error.to_string())?;
    let before_sequences = store
        .read_changes(WORKSPACE, CONVERSATION, 0, 100)
        .map_err(|error| error.to_string())?
        .iter()
        .map(|event| event.sequence)
        .collect::<Vec<_>>();
    let usage_before = usage_row_count(store)?;
    assert!(usage_before > 0, "fixture must write usage rows");

    let database = store.database().clone();
    database
            .transaction_blocking(None, |transaction| {
                transaction
                    .execute_batch(
                        "CREATE TRIGGER reject_chat_usage_prune BEFORE DELETE ON echo_product_chat_usage
                         BEGIN SELECT RAISE(ABORT, 'usage prune rejected'); END;",
                    )
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                Ok(())
            })
            .map_err(|error| error.to_string())?;

    // The change delete runs first inside the transaction; the usage delete
    // aborts it. Nothing may remain partially pruned.
    assert!(
        store
            .prune_conversation_retention(WORKSPACE, CONVERSATION, 2, 1)
            .is_err(),
        "the aborted usage delete must fail the whole prune"
    );
    let after_failure = store
        .read_changes(WORKSPACE, CONVERSATION, 0, 100)
        .map_err(|error| error.to_string())?
        .iter()
        .map(|event| event.sequence)
        .collect::<Vec<_>>();
    assert_eq!(after_failure, before_sequences);
    assert_eq!(usage_row_count(store)?, usage_before);
    assert_eq!(
        store
            .latest_change_position(WORKSPACE, CONVERSATION)
            .map_err(|error| error.to_string())?,
        before_sequences.len() as u64
    );

    database
        .transaction_blocking(None, |transaction| {
            transaction
                .execute_batch("DROP TRIGGER reject_chat_usage_prune")
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            Ok(())
        })
        .map_err(|error| error.to_string())?;

    let prune = store
        .prune_conversation_retention(WORKSPACE, CONVERSATION, 3, 1)
        .map_err(|error| error.to_string())?;
    assert_eq!(prune.retained_changes, 3);
    assert_eq!(prune.deleted_changes, before_sequences.len() - 3);
    assert_eq!(prune.retained_usage, 1);
    assert_eq!(prune.deleted_usage, usage_before - 1);
    assert_eq!(
        prune.retained_floor,
        Some(before_sequences[before_sequences.len() - 3])
    );
    Ok(())
}

#[test]
fn retention_prune_keeps_publication_control_and_turn_rows() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())
        .map_err(|error| error.to_string())?;
    for _ in 0..6 {
        append_status(&log)?;
    }
    let store = log.store.get().map_err(|error| error.to_string())?;
    let tables = [
        "echo_product_chat_projection",
        "echo_product_chat_control",
        "echo_product_chat_turn",
    ];
    let before = tables
        .iter()
        .map(|table| table_count(store, table))
        .collect::<Result<Vec<_>, _>>()?;
    assert!(
        before.iter().all(|count| *count > 0),
        "fixture must hold publication/control/turn rows: {before:?}"
    );
    store
        .prune_conversation_retention(WORKSPACE, CONVERSATION, 2, 0)
        .map_err(|error| error.to_string())?;
    let after = tables
        .iter()
        .map(|table| table_count(store, table))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        after, before,
        "retention only prunes chat_change/chat_usage; publication, control and turn stay"
    );
    assert!(
        store
            .publication(WORKSPACE, CONVERSATION, "coverage")
            .map_err(|error| error.to_string())?
            .is_some(),
        "the coverage position authority must survive retention"
    );
    Ok(())
}
