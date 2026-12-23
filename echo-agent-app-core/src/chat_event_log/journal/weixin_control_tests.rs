use super::*;
use echo_agent::state::delivery::DeliveryStore as _;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn original_control_is_not_executed_twice_while_active_or_after_completion() -> TestResult {
    let root = tempfile::tempdir()?;
    let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    let WeixinControlAdmission::Execute(lease) =
        log.claim_weixin_control("workspace", "account-peer", "control:1", "payload-hash")?
    else {
        return Err("first request did not own execution".into());
    };
    assert!(matches!(
        log.claim_weixin_control("workspace", "account-peer", "control:1", "payload-hash")?,
        WeixinControlAdmission::InFlight
    ));
    lease.complete()?;
    drop(lease);
    assert!(matches!(
        log.claim_weixin_control("workspace", "account-peer", "control:1", "payload-hash")?,
        WeixinControlAdmission::Handled
    ));
    assert!(
        log.claim_weixin_control(
            "workspace",
            "account-peer",
            "control:1",
            "different-payload"
        )
        .is_err()
    );
    drop(log);
    let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    assert!(matches!(
        reopened.claim_weixin_control("workspace", "account-peer", "control:1", "payload-hash")?,
        WeixinControlAdmission::Handled
    ));
    Ok(())
}

#[test]
fn original_no_admission_proof_survives_restart_and_retries_only_same_payload() -> TestResult {
    let root = tempfile::tempdir()?;
    let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    let WeixinControlAdmission::Execute(lease) = log.claim_weixin_control(
        "workspace",
        "account-peer",
        "control:deferred",
        "original-payload",
    )?
    else {
        return Err("first request did not own execution".into());
    };
    lease.defer("Original foreground owner reported Busy before admission".to_string())?;
    drop(lease);
    drop(log);
    let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    assert!(
        reopened
            .claim_weixin_control(
                "workspace",
                "account-peer",
                "control:deferred",
                "conflicting-payload",
            )
            .is_err()
    );
    let WeixinControlAdmission::Execute(retry) = reopened.claim_weixin_control(
        "workspace",
        "account-peer",
        "control:deferred",
        "original-payload",
    )?
    else {
        return Err("same original payload was not retryable after durable no-admission".into());
    };
    retry.complete()?;
    drop(retry);
    assert!(matches!(
        reopened.claim_weixin_control(
            "workspace",
            "account-peer",
            "control:deferred",
            "original-payload",
        )?,
        WeixinControlAdmission::Handled
    ));
    Ok(())
}

#[test]
fn original_unknown_result_is_durable_before_recovery_observation() -> TestResult {
    let root = tempfile::tempdir()?;
    let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    let WeixinControlAdmission::Execute(lease) = log.claim_weixin_control(
        "workspace",
        "account-peer",
        "control:unknown",
        "original-payload",
    )?
    else {
        return Err("first request did not own execution".into());
    };
    lease.recovery_required(
        "Original cancellation owner could not confirm settlement".to_string(),
    )?;
    // 表语义替代：控制事实的耐久权威是 `echo_product_notification_obligation` 当前行，
    // 不再写进 chat change 日志。
    let store = log.weixin_control_store("workspace", "account-peer")?;
    let record = store
        .record("control:unknown")?
        .ok_or("delivery row missing")?;
    assert_eq!(
        record.outcome,
        Some(echo_agent::state::delivery::DeliveryOutcome::OutcomeUnknown),
        "an unknown original result must be durable as its own current row"
    );
    assert!(
        record.terminal,
        "an unknown outcome is a settled recovery point, not a retryable effect"
    );
    let replay = log.replay("workspace", Some("account-peer"), "control:unknown", 0)?;
    assert!(
        !replay
            .events
            .iter()
            .any(|event| matches!(&event.payload, ChatDriverEvent::WeixinControlDelivery(_))),
        "control facts must never be replayed as chat events"
    );
    drop(lease);
    drop(log);
    let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    assert!(matches!(
        reopened.claim_weixin_control(
            "workspace",
            "account-peer",
            "control:unknown",
            "original-payload",
        )?,
        WeixinControlAdmission::RecoveryRequired
    ));
    Ok(())
}

#[test]
fn rejected_control_stays_rejected_on_provider_replay() -> TestResult {
    let root = tempfile::tempdir()?;
    let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    let WeixinControlAdmission::Execute(lease) = log.claim_weixin_control(
        "workspace",
        "account-peer",
        "control:rejected",
        "payload-hash",
    )?
    else {
        return Err("first request did not own execution".into());
    };
    lease.reject_with_reason("original provider rejected the control".to_string())?;
    drop(lease);
    drop(log);
    let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    assert!(matches!(
        reopened.claim_weixin_control(
            "workspace",
            "account-peer",
            "control:rejected",
            "payload-hash"
        )?,
        WeixinControlAdmission::TerminalRejected
    ));
    Ok(())
}

#[test]
fn dropped_effect_owner_requires_durable_recovery_without_replay() -> TestResult {
    let root = tempfile::tempdir()?;
    let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    let WeixinControlAdmission::Execute(lease) =
        log.claim_weixin_control("workspace", "account-peer", "control:2", "payload-hash")?
    else {
        return Err("first request did not own execution".into());
    };
    // Simulate cancellation after effect start / before the completion append.
    drop(lease);
    drop(log);
    let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    assert!(matches!(
        reopened.claim_weixin_control("workspace", "account-peer", "control:2", "payload-hash")?,
        WeixinControlAdmission::RecoveryRequired
    ));
    let store = reopened.weixin_control_store("workspace", "account-peer")?;
    let record = store.record("control:2")?.ok_or("delivery row missing")?;
    assert_eq!(
        record.outcome,
        Some(echo_agent::state::delivery::DeliveryOutcome::OutcomeUnknown),
        "a dropped effect owner must leave its unknown result durable"
    );
    let replay = reopened.replay("workspace", Some("account-peer"), "control:2", 0)?;
    assert!(
        !replay
            .events
            .iter()
            .any(|event| matches!(&event.payload, ChatDriverEvent::WeixinControlDelivery(_))),
        "control facts are delivery rows, never replayed chat events"
    );
    assert!(matches!(
        reopened.claim_weixin_control("workspace", "account-peer", "control:2", "payload-hash")?,
        WeixinControlAdmission::RecoveryRequired
    ));
    Ok(())
}

#[tokio::test]
async fn mixed_data_prefix_and_control_roots_keep_the_same_physical_authority() -> TestResult {
    use crate::conversation_input::{
        ChannelExecutionIntent, ChannelInputBinding, FrozenChannelContext,
    };
    let root = tempfile::tempdir()?;
    let log = Arc::new(ChatEventLog::open(
        root.path(),
        ChatEventRetention::default(),
    )?);
    let address = ConversationInputAddress {
        workspace_id: "global".to_string(),
        conversation_id: "account-peer".to_string(),
    };
    for ordinal in 0..40 {
        let input = format!("input-{ordinal}");
        let payload = ConversationInputPayload::new_for_channel(
            &address,
            format!("原输入 {ordinal}"),
            Vec::new(),
            None,
            ChannelInputBinding {
                version: 1,
                channel_id: "weixin".to_string(),
                account_id: "account".to_string(),
                credential_generation: "original-generation".to_string(),
                peer_id: "peer".to_string(),
                provider_message_id: format!("provider-{ordinal}"),
                workspace_generation: "global".to_string(),
                context: FrozenChannelContext::Absent,
                execution: ChannelExecutionIntent::Chat,
            },
        )?;
        log.submit_conversation_input(address.clone(), input, payload)
            .await?;
    }
    let physical = stream_id("global", Some("account-peer"), "control:first")?;
    assert_eq!(
        physical,
        stream_id("global", Some("account-peer"), "input-0")?
    );
    let WeixinControlAdmission::Execute(first) =
        log.claim_weixin_control("global", "account-peer", "control:first", "digest:first")?
    else {
        return Err("首个控制没有实际 claim".into());
    };
    // 同一物理 stream 在控制效果后仍可能写普通 turn，不能制造 reducer sequence gap。
    log.append(
        "global",
        Some("account-peer"),
        "ordinary-turn",
        ChatDriverEvent::TurnStatus {
            status: "completed".to_string(),
        },
    )?;
    first.complete()?;
    drop(first);
    let WeixinControlAdmission::Execute(second) =
        log.claim_weixin_control("global", "account-peer", "control:second", "digest:second")?
    else {
        return Err("第二控制被其它 root 的记录遮蔽".into());
    };
    second.reject_with_reason("原控制明确拒绝".to_string())?;
    drop(second);
    assert_eq!(
        log.conversation_input_frontier(&address).await?.items.len(),
        40
    );
    drop(log);

    let reopened = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    assert!(matches!(
        reopened.claim_weixin_control("global", "account-peer", "control:first", "digest:first")?,
        WeixinControlAdmission::Handled
    ));
    assert!(matches!(
        reopened.claim_weixin_control(
            "global",
            "account-peer",
            "control:second",
            "digest:second"
        )?,
        WeixinControlAdmission::TerminalRejected
    ));
    assert!(
        reopened
            .claim_weixin_control("global", "account-peer", "control:first", "changed-digest")
            .is_err()
    );
    let history = reopened.replay("global", Some("account-peer"), "control:first", 0)?;
    assert_eq!(
        history
            .events
            .iter()
            .filter(|event| matches!(&event.payload, ChatDriverEvent::InputLifecycle(_)))
            .count(),
        40
    );
    assert!(
        history
            .events
            .iter()
            .any(|event| event.root_turn_id == "ordinary-turn")
    );
    Ok(())
}

/// 表语义替代：原来要求“同一 control root 的其它事件种类必须让 claim 失败”，
/// 因为控制事实和 chat 事件曾共用一个 journal。现在控制事实只在
/// `echo_product_notification_obligation`，两者是不同命名空间：claim 不得读取/改写 chat 历史，
/// 控制事实也不得以 chat 事件身份出现。
#[test]
fn same_root_chat_event_never_becomes_or_blocks_a_control_fact() -> TestResult {
    let root = tempfile::tempdir()?;
    let log = ChatEventLog::open(root.path(), ChatEventRetention::default())?;
    log.append(
        "workspace",
        Some("account-peer"),
        "control:collision",
        ChatDriverEvent::TurnStatus {
            status: "completed".to_string(),
        },
    )?;
    let before = log.replay("workspace", Some("account-peer"), "control:collision", 0)?;
    let WeixinControlAdmission::Execute(lease) =
        log.claim_weixin_control("workspace", "account-peer", "control:collision", "digest")?
    else {
        return Err("a chat event at the same root must not be read as control history".into());
    };
    lease.complete()?;
    drop(lease);
    let after = log.replay("workspace", Some("account-peer"), "control:collision", 0)?;
    assert_eq!(
        before.events.len(),
        after.events.len(),
        "claiming a control must not append chat changes"
    );
    assert!(
        !after
            .events
            .iter()
            .any(|event| matches!(&event.payload, ChatDriverEvent::WeixinControlDelivery(_)))
    );
    let store = log.weixin_control_store("workspace", "account-peer")?;
    assert!(
        store.record("control:collision")?.is_some(),
        "the control fact lives in the delivery row"
    );
    Ok(())
}
