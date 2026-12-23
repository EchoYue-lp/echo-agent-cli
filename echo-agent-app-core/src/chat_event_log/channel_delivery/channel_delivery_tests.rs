use super::*;
use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase as Phase};

#[test]
fn current_channel_request_survives_prune_and_unknown_never_replays() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let retention = ChatEventRetention {
        segment_rollover_bytes: 1,
        max_segments: 1,
        max_replay_events: 2,
    };
    let log = ChatEventLog::open(temp.path(), retention)?;
    let request = prepared("retained-request", "原投递🙂", false);
    log.record_channel_delivery("workspace", "conversation", "root", request.clone())?;
    for _ in 0..12 {
        log.append(
            "workspace",
            Some("conversation"),
            "noise",
            ChatDriverEvent::TurnStatus {
                status: "completed".into(),
            },
        )?;
    }
    assert!(
        log.store
            .get()?
            .earliest_change_position("workspace", "conversation")?
            .is_some_and(|floor| floor > 1)
    );
    drop(log);
    let log = ChatEventLog::open(temp.path(), retention)?;
    assert_eq!(
        log.next_channel_delivery("workspace", "conversation", "root")?,
        Some(request.clone())
    );
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        Fact::Started {
            delivery_id: "retained-request".into(),
        },
    )?;
    log.recover_channel_delivery_attempts("workspace", "conversation", "root")?;
    assert_eq!(
        log.channel_delivery_phase("workspace", "conversation", "root", "retained-request")?,
        Some(Phase::Unknown)
    );
    log.record_channel_delivery("workspace", "conversation", "root", request)?;
    assert!(
        log.next_channel_delivery("workspace", "conversation", "root")?
            .is_none(),
        "same prepared identity after ACK loss cannot resend an unknown external effect"
    );
    Ok(())
}

#[test]
fn live_and_cold_admission_preserve_original_fifo_and_hitl_class_through_started()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())?;
    for (id, hitl) in [("body", false), ("question", true), ("terminal", false)] {
        log.record_channel_delivery("workspace", "conversation", "root", prepared(id, id, hitl))?;
    }
    assert!(log.channel_delivery_is_next("workspace", "conversation", "root", "question", None)?);
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        Fact::Started {
            delivery_id: "question".into(),
        },
    )?;
    assert!(
        log.channel_delivery_is_next("workspace", "conversation", "root", "question", None)?,
        "starting HITL must retain its original priority at physical network admission"
    );
    let cold = ChatEventLog::from_database(log.store.get()?.database().clone())?;
    assert!(cold.channel_delivery_is_next(
        "workspace",
        "conversation",
        "root",
        "question",
        None
    )?);
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        Fact::Accepted {
            delivery_id: "question".into(),
        },
    )?;
    assert!(log.channel_delivery_is_next("workspace", "conversation", "root", "body", None)?);
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        Fact::Started {
            delivery_id: "body".into(),
        },
    )?;
    assert!(
        log.channel_delivery_is_next("workspace", "conversation", "root", "body", None)?,
        "the Started fact cannot move the already-selected body behind a later Prepared terminal"
    );
    assert!(cold.channel_delivery_is_next("workspace", "conversation", "root", "body", None)?);
    let stream = stream_id("workspace", Some("conversation"), "root")?;
    for owner in [&log, &cold] {
        let cached = owner
            .stream_journal(&stream, false)?
            .ok_or_else(|| anyhow::anyhow!("scope missing"))?;
        let guard = lock_cached_stream(&cached);
        let state = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("authority missing"))?
            .pins
            .channel_deliveries
            .get("body")
            .ok_or_else(|| anyhow::anyhow!("body missing"))?;
        assert_eq!(state.sequence, 1);
        assert!(!state.is_hitl);
    }
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        Fact::Unknown {
            delivery_id: "body".into(),
        },
    )?;
    assert_eq!(
        cold.channel_delivery_phase("workspace", "conversation", "root", "body")?,
        Some(Phase::Unknown)
    );
    assert!(
        !cold.channel_delivery_is_next("workspace", "conversation", "root", "body", None)?,
        "unknown physical effect never becomes a new admissible send"
    );
    Ok(())
}

fn prepared(id: &str, text: &str, is_hitl: bool) -> Fact {
    Fact::Prepared {
        delivery_id: id.into(),
        text: text.into(),
        destination: "frozen-peer".into(),
        is_hitl,
    }
}

#[test]
fn reopen_keeps_started_unknown_and_never_skips_earlier_body_for_hitl() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("journal");
    {
        let log = ChatEventLog::open(&path, ChatEventRetention::default())?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            prepared("first", "first body", false),
        )?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            prepared("second", "second body", false),
        )?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            prepared("question", "ask user", true),
        )?;
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Started {
                delivery_id: "second".into(),
            },
        )?;
    }
    let log = ChatEventLog::open(&path, ChatEventRetention::default())?;
    log.recover_channel_delivery_attempts("workspace", "conversation", "root")?;
    assert_eq!(
        log.channel_delivery_phase("workspace", "conversation", "root", "second")?,
        Some(Phase::Unknown)
    );
    assert_eq!(
        log.next_channel_delivery("workspace", "conversation", "root")?,
        Some(prepared("question", "ask user", true))
    );
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        Fact::Suppressed {
            delivery_id: "question".into(),
        },
    )?;
    assert_eq!(
        log.next_channel_delivery("workspace", "conversation", "root")?,
        Some(prepared("first", "first body", false))
    );
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        Fact::Started {
            delivery_id: "first".into(),
        },
    )?;
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        Fact::Accepted {
            delivery_id: "first".into(),
        },
    )?;
    assert!(
        log.next_channel_delivery("workspace", "conversation", "root")?
            .is_none()
    );
    assert!(!log.channel_delivery_debt("workspace", "conversation", "root")?);
    Ok(())
}

#[test]
fn prepared_identity_is_exact_and_backend_facts_cannot_bypass_owner() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(temp.path(), ChatEventRetention::default())?;
    let first = prepared("stable", "原始正文🙂", false);
    log.record_channel_delivery("workspace", "conversation", "root", first.clone())?;
    log.record_channel_delivery("workspace", "conversation", "root", first.clone())?;
    assert!(
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            prepared("stable", "changed", false)
        )
        .is_err()
    );
    assert!(
        log.record_channel_delivery("workspace", "conversation", "other-root", first)
            .is_err()
    );
    assert!(
        log.append(
            "workspace",
            Some("conversation"),
            "root",
            ChatDriverEvent::ChannelDelivery(Box::new(Fact::Accepted {
                delivery_id: "stable".into()
            }))
        )
        .is_err()
    );
    assert_eq!(
        log.channel_delivery_phase("workspace", "conversation", "root", "stable")?,
        Some(Phase::Prepared)
    );
    assert!(
        log.record_channel_delivery(
            "workspace",
            "conversation",
            "root",
            Fact::Accepted {
                delivery_id: "stable".into()
            }
        )
        .is_err()
    );
    Ok(())
}
