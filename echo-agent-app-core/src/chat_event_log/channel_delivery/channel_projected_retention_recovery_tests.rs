use super::*;
use crate::channel_delivery::ChannelDeliveryFact as Fact;
#[test]
fn projected_pending_body_recovers_after_unrelated_old_prefix_was_pruned() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(
        temp.path(),
        ChatEventRetention {
            segment_rollover_bytes: 256,
            max_segments: 1,
            max_replay_events: 8,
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
            delivery_id: "echo-projection:current".into(),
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
            delivery_id: "echo-projection:current".into(),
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
