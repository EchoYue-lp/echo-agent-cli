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
async fn old_credential_output_never_blocks_or_borrows_the_new_namespace() -> anyhow::Result<()> {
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
                delivery_id: format!("echo-projection:{root}"),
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
                delivery_id: format!("echo-projection:{root}"),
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
    assert!(items.iter().all(
        |input| input.receipt.phase == ConversationInputPhase::TurnSettled
            && input.receipt.outcome == Some(ConversationInputOutcome::Completed)
    ));
    Ok(())
}
