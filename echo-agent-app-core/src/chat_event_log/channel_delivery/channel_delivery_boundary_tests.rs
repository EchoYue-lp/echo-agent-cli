use super::*;
use crate::channel_delivery::{ChannelDeliveryFact as Fact, ChannelDeliveryPhase as Phase};
fn marker(root: &str) -> Fact {
    Fact::ProjectionStarted {
        delivery_id: format!("echo-projection:{root}"),
        source_after: 0,
        input_identity: None,
        source_epoch: None,
    }
}
fn body(id: &str, hitl: bool) -> Fact {
    Fact::Prepared {
        delivery_id: id.into(),
        text: format!("public-{id}"),
        destination: "peer".into(),
        is_hitl: hitl,
    }
}

#[test]
fn durable_order_survives_missing_ram_owner_and_hitl_preempts_unstarted_body() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(temp.path(), Default::default())?;
    log.record_channel_delivery("workspace", "conversation", "first", marker("first"))?;
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "first",
        body("first-body", false),
    )?;
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "first",
        Fact::ProjectionSettled {
            delivery_id: "echo-projection:first".into(),
        },
    )?;
    log.record_channel_delivery("workspace", "conversation", "second", marker("second"))?;
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "second",
        body("second-body", false),
    )?;
    assert!(!log.channel_delivery_is_next(
        "workspace",
        "conversation",
        "second",
        "second-body",
        None
    )?);
    assert!(log.channel_delivery_is_next(
        "workspace",
        "conversation",
        "first",
        "first-body",
        None
    )?);
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "first",
        Fact::Started {
            delivery_id: "first-body".into(),
        },
    )?;
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "second",
        body("question", true),
    )?;
    assert!(
        !log.channel_delivery_is_next("workspace", "conversation", "first", "first-body", None)?,
        "selected body must yield before HTTP to a newly prepared question"
    );
    assert!(log.channel_delivery_is_next(
        "workspace",
        "conversation",
        "second",
        "question",
        None
    )?);
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "second",
        Fact::Started {
            delivery_id: "question".into(),
        },
    )?;
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "second",
        Fact::SuppressedBeforeSend {
            delivery_id: "question".into(),
        },
    )?;
    assert_eq!(
        log.channel_delivery_phase("workspace", "conversation", "second", "question")?,
        Some(Phase::Suppressed)
    );
    assert!(log.channel_delivery_is_next(
        "workspace",
        "conversation",
        "first",
        "first-body",
        None
    )?);
    Ok(())
}

#[test]
fn deleted_origin_cannot_recreate_or_write_a_replacement_namespace() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(temp.path(), Default::default())?;
    let reader = log.channel_reader("workspace", Some("conversation"), "first")?;
    let origin = reader.origin()?;
    drop(reader);
    log.remove_conversation("workspace", "conversation")?;
    assert!(
        log.replay("workspace", Some("conversation"), "first", 0)?
            .events
            .is_empty(),
        "removed conversation still serves its change rows"
    );
    assert!(
        log.record_channel_delivery_at(
            "workspace",
            "conversation",
            "first",
            body("old", false),
            Some(&origin)
        )
        .is_err()
    );
    log.append(
        "workspace",
        Some("conversation"),
        "replacement",
        ChatDriverEvent::TurnStatus {
            status: "running".into(),
        },
    )?;
    assert!(
        log.record_channel_delivery_at(
            "workspace",
            "conversation",
            "first",
            body("old", false),
            Some(&origin)
        )
        .is_err()
    );
    assert!(
        log.next_channel_delivery("workspace", "conversation", "first")?
            .is_none()
    );
    Ok(())
}

#[test]
fn explicit_stop_seals_projection_and_preserves_started_uncertainty_and_raw_facts()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(temp.path(), Default::default())?;
    log.record_channel_delivery("workspace", "conversation", "first", marker("first"))?;
    for id in ["inflight", "waiting"] {
        log.record_channel_delivery("workspace", "conversation", "first", body(id, false))?;
    }
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "first",
        Fact::Started {
            delivery_id: "inflight".into(),
        },
    )?;
    let origin = log.channel_existing_origin("workspace", "conversation", "first")?;
    log.suppress_pending_channel_output("workspace", "conversation", Some("first"), &origin)?;
    assert_eq!(
        log.channel_delivery_phase("workspace", "conversation", "first", "waiting")?,
        Some(Phase::Suppressed)
    );
    assert_eq!(
        log.channel_delivery_phase("workspace", "conversation", "first", "inflight")?,
        Some(Phase::Started)
    );
    assert!(
        log.channel_projection_after("workspace", "conversation", "first")?
            .is_none()
    );
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "first",
        Fact::Unknown {
            delivery_id: "inflight".into(),
        },
    )?;
    assert!(!log.channel_delivery_debt("workspace", "conversation", "first")?);
    let replay = log.replay("workspace", Some("conversation"), "first", 0)?;
    assert!(replay.events.iter().any(|event|matches!(&event.payload,ChatDriverEvent::ChannelDelivery(fact) if matches!(fact.as_ref(),Fact::Unknown {delivery_id} if delivery_id=="inflight"))));
    assert!(replay.events.iter().any(|event|matches!(&event.payload,ChatDriverEvent::ChannelDelivery(fact) if matches!(fact.as_ref(),Fact::Prepared {delivery_id,text,..} if delivery_id=="waiting" && text=="public-waiting"))));
    let cached = log
        .stream_journal(
            &stream_id("workspace", Some("conversation"), "first")?,
            false,
        )?
        .ok_or_else(|| anyhow::anyhow!("missing original journal"))?;
    assert!(
        lock_cached_stream(&cached)
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing authority"))?
            .pins
            .channel_deliveries
            .is_empty()
    );
    Ok(())
}

#[test]
fn steer_receipt_with_same_root_cannot_borrow_the_parent_output_context() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(temp.path(), Default::default())?;
    let identity = ConversationInputIdentity {
        address: ConversationInputAddress {
            workspace_id: "workspace".into(),
            conversation_id: "conversation".into(),
        },
        input_id: "parent-input".into(),
        revision: 1,
        payload_sha256: "a".repeat(64),
    };
    log.record_channel_delivery(
        "workspace",
        "conversation",
        "root",
        Fact::ProjectionStarted {
            delivery_id: "echo-projection:root".into(),
            source_after: 0,
            input_identity: Some(identity.clone()),
            source_epoch: None,
        },
    )?;
    assert!(log.channel_output_owner_matches(&identity, "root")?);
    let mut steer = identity.clone();
    steer.input_id = "steer-input".into();
    assert!(!log.channel_output_owner_matches(&steer, "root")?);
    let mut changed = identity;
    changed.payload_sha256 = "b".repeat(64);
    assert!(!log.channel_output_owner_matches(&changed, "root")?);
    Ok(())
}
