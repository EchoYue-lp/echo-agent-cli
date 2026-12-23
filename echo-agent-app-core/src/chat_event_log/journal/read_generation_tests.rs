use super::*;

const WORKSPACE: &str = "read-generation-workspace";
const CONVERSATION: &str = "read-generation-conversation";

fn generation_row_count(database: &echo_agent::sqlite::SqliteDatabase) -> Result<usize, String> {
    read_business(database, |connection| {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM echo_product_chat_control WHERE control_kind = 'scope_generation'",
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
                "DELETE FROM echo_product_chat_control WHERE control_kind = 'scope_generation'",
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
    let retained = store
        .read_changes(WORKSPACE, CONVERSATION, 0, 10)
        .map_err(|error| error.to_string())?;
    assert_eq!(
        retained.len(),
        1,
        "the rejected append must not add a change row"
    );
    assert_eq!(
        retained
            .first()
            .and_then(|item| item.journal_generation.as_deref()),
        old_generation.as_ref().map(JournalIdentity::as_str),
        "a rejected write must not relabel the retained event"
    );
    assert!(matches!(
        reader.replay(WORKSPACE, Some(CONVERSATION), "root", 0),
        Err(ChatEventLogError::Corrupt { .. })
    ));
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
    // `echo_product_chat_turn.turn_id` is a global PRIMARY KEY (not part of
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
