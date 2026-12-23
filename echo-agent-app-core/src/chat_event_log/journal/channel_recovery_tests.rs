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
