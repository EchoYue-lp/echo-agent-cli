use super::*;
use crate::hitl::{ChannelHumanLoopProvider, ChannelHumanLoopResolution, HitlRequestScope};
use echo_agent::human_loop::{HumanLoopProvider, HumanLoopResponse};
use std::time::Duration;

fn fixture(
    retention: ChatEventRetention,
) -> anyhow::Result<(tempfile::TempDir, Arc<ChatEventLog>)> {
    let directory = tempfile::tempdir()?;
    let log = Arc::new(ChatEventLog::open(directory.path(), retention)?);
    Ok((directory, log))
}

fn identity(target: &str, kind: HitlRequestKind) -> HitlRequestIdentity {
    HitlRequestIdentity {
        request_id: "reused-correlation".into(),
        response_target: target.into(),
        kind,
        scope: HitlRequestScope {
            workspace_id: Some("workspace".into()),
            conversation_id: Some("conversation".into()),
            root_turn_id: Some("root".into()),
            turn_id: Some("turn".into()),
            host_generation: Some("original-host".into()),
            ..Default::default()
        },
    }
}

fn input() -> HumanLoopRequest {
    let mut request = HumanLoopRequest::input("original question");
    request.request_id = Some("reused-correlation".into());
    request
}

fn footprint(log: &ChatEventLog) -> anyhow::Result<Vec<i64>> {
    let database = log.sqlite_database()?;
    Ok(read_business(&database, |connection| {
        [
            "echo_product_chat_change",
            "echo_product_chat_control",
            "echo_product_chat_turn",
            "echo_product_chat_projection",
            "echo_agent_content_blob",
            "echo_agent_content_hash_window",
        ]
        .into_iter()
        .map(|table| {
            connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(|error| storage_error("measure original admission rows", error))
        })
        .collect()
    })?)
}

#[test]
fn same_pending_pair_returns_original_source_without_advancing_cache_or_subscription()
-> anyhow::Result<()> {
    let (_directory, log) = fixture(ChatEventRetention::default())?;
    let identity = identity("shared-target", HitlRequestKind::Approval);
    let large = "PAIR_ARGUMENT_BODY_NO_ALIAS_COPY".repeat(8192);
    let mut request =
        HumanLoopRequest::approval("shell", serde_json::json!({"raw":large,"n":u64::MAX}));
    request.request_id = Some(identity.request_id.clone());
    let first = log.admit_hitl_request(&identity, &request)?;
    log.append(
        "workspace",
        Some("conversation"),
        "root",
        ChatDriverEvent::TurnStatus {
            status: "running".into(),
        },
    )?;
    let before = footprint(&log)?;
    let current = log
        .current_hitl_request(&identity)?
        .expect("original pending row");
    let turn = log.store.get()?.turn("turn")?;
    let head = log
        .store
        .get()?
        .latest_change_position("workspace", "conversation")?;
    assert!(
        head > first.envelope.sequence,
        "fixture must advance beyond the original source"
    );
    let mut subscriber = log
        .store
        .get()?
        .subscribe(chat_event_scope("workspace", "conversation"), 16);
    assert_eq!(subscriber.read()?.len(), 2);
    let second = log.admit_hitl_request(&identity, &request)?;
    assert_eq!(
        serde_json::to_value(&second.envelope)?,
        serde_json::to_value(&first.envelope)?
    );
    assert_eq!(second.receipt, first.receipt);
    assert_eq!(
        serde_json::to_value(log.hitl_request_source(&second.receipt)?)?,
        serde_json::to_value(&second.envelope)?
    );
    assert_eq!(
        footprint(&log)?,
        before,
        "duplicate source observations do not append change/ref/activity/body rows"
    );
    assert_eq!(
        log.current_hitl_request(&identity)?
            .expect("same current row")
            .revision,
        current.revision
    );
    assert_eq!(log.store.get()?.turn("turn")?, turn);
    assert_eq!(
        log.store
            .get()?
            .latest_change_position("workspace", "conversation")?,
        head
    );
    assert_eq!(*log.store.get()?.signal.latest.lock().unwrap(), head);
    assert!(
        subscriber.read()?.is_empty(),
        "a reused receipt is not a newly committed event"
    );
    let stream = stream_id("workspace", Some("conversation"), "root")?;
    let cached = log
        .stream_journal(&stream, false)?
        .expect("original authority");
    let cached = lock_cached_stream(&cached);
    let authority = cached.as_ref().expect("cached original authority");
    assert_eq!(
        authority.journal.last_sequence(),
        head,
        "returning old proof must not rewind the cached head"
    );
    assert_eq!(authority.pins.cursor, head);
    drop(cached);
    let mut conflicting = request.clone();
    conflicting.args = Some(serde_json::json!({"raw":"different original arguments"}));
    assert!(matches!(
        log.admit_hitl_request(&identity, &conflicting),
        Err(ChatEventLogError::InvalidEvent(_))
    ));
    assert_eq!(footprint(&log)?, before);
    let copies = read_business(log.store.get()?.database(), |connection| {
        connection.query_row(
        "SELECT COUNT(*) FROM echo_agent_content_blob WHERE instr(CAST(payload AS TEXT),'PAIR_ARGUMENT_BODY_NO_ALIAS_COPY')>0",
        [],|row|row.get::<_,i64>(0)).map_err(|error|storage_error("count original paired body",error))
    })?;
    assert_eq!(copies, 1);
    log.observe_hitl_outcome(&first.receipt, Some(HitlRequestOutcome::Approved))?;
    let settled = footprint(&log)?;
    assert!(matches!(
        log.admit_hitl_request(&identity, &request),
        Err(ChatEventLogError::InvalidEvent(_))
    ));
    assert_eq!(
        footprint(&log)?,
        settled,
        "same pair cannot reopen a terminal request"
    );
    Ok(())
}

#[test]
fn two_same_owner_handles_admit_one_original_pair_and_one_large_body_for_each_kind()
-> anyhow::Result<()> {
    for kind in [
        HitlRequestKind::Approval,
        HitlRequestKind::Input,
        HitlRequestKind::Selection,
    ] {
        let (_directory, first) = fixture(ChatEventRetention::default())?;
        let second = Arc::new(ChatEventLog::from_database(first.sqlite_database()?)?);
        assert!(
            first
                .sqlite_database()?
                .same_owner(&second.sqlite_database()?)
        );
        let identity = identity("two-observers-one-target", kind);
        let large = "PAIR_SOURCE_BIG_VALUE_".repeat(8192);
        let mut request = match kind {
            HitlRequestKind::Approval => {
                HumanLoopRequest::approval("shell", serde_json::json!({"original":large}))
            }
            HitlRequestKind::Input => HumanLoopRequest::input(large.clone()),
            HitlRequestKind::Selection => {
                HumanLoopRequest::selection("task", "select", vec![large.clone(), "second".into()])
            }
        };
        request.request_id = Some(identity.request_id.clone());
        let ready = Arc::new(std::sync::Barrier::new(3));
        let start = Arc::new(std::sync::Barrier::new(3));
        let spawn = |log: Arc<ChatEventLog>| {
            let ready = ready.clone();
            let start = start.clone();
            let identity = identity.clone();
            let request = request.clone();
            std::thread::spawn(move || {
                ready.wait();
                start.wait();
                log.admit_hitl_request(&identity, &request)
            })
        };
        let a = spawn(first.clone());
        let b = spawn(second.clone());
        ready.wait();
        start.wait();
        let a = a
            .join()
            .map_err(|_| anyhow::anyhow!("first paired observer panicked"))??;
        let b = b
            .join()
            .map_err(|_| anyhow::anyhow!("second paired observer panicked"))??;
        assert_eq!(
            serde_json::to_value(&a.envelope)?,
            serde_json::to_value(&b.envelope)?
        );
        assert_eq!(a.receipt, b.receipt);
        assert_eq!(a.envelope.sequence, 1);
        assert_eq!(
            first
                .store
                .get()?
                .latest_change_position("workspace", "conversation")?,
            1
        );
        let counts = read_business(first.store.get()?.database(), |connection| {
            connection.query_row("SELECT
            (SELECT COUNT(*) FROM echo_product_chat_change),
            (SELECT COUNT(*) FROM echo_product_chat_control WHERE control_kind='hitl'),
            (SELECT COUNT(*) FROM echo_product_chat_control WHERE control_kind='hitl_source'),
            (SELECT COUNT(*) FROM echo_product_chat_control WHERE control_kind='native_display_activity'),
            (SELECT COUNT(*) FROM echo_agent_content_blob WHERE instr(CAST(payload AS TEXT),?1)>0)",
            [&large],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,row.get::<_,i64>(3)?,row.get::<_,i64>(4)?)))
            .map_err(|error|storage_error("count concurrent paired source rows",error))
        })?;
        assert_eq!(counts, (1, 1, 1, 1, 1));
        assert_eq!(
            first
                .current_hitl_request(&identity)?
                .expect("one current request")
                .revision,
            1
        );
        assert_eq!(
            serde_json::to_value(first.hitl_request_source(&a.receipt)?)?,
            serde_json::to_value(&a.envelope)?
        );
        let conflict = match kind {
            HitlRequestKind::Approval => {
                let mut changed = request.clone();
                changed.args = Some(serde_json::json!({"original":"changed"}));
                changed
            }
            HitlRequestKind::Input => {
                let mut changed = request.clone();
                changed.prompt = "changed".into();
                changed
            }
            HitlRequestKind::Selection => {
                let mut changed = request.clone();
                changed.options = Some(vec!["changed".into()]);
                changed
            }
        };
        let before = footprint(&first)?;
        assert!(matches!(
            second.admit_hitl_request(&identity, &conflict),
            Err(ChatEventLogError::InvalidEvent(_))
        ));
        assert_eq!(footprint(&first)?, before);
    }
    Ok(())
}

#[test]
fn real_admission_keeps_three_kinds_and_original_large_source_in_one_fk_blob() -> anyhow::Result<()>
{
    let (_directory, log) = fixture(ChatEventRetention::default())?;
    let large = "ORIGINAL_TOOL_ARGUMENTS_NO_CURRENT_COPY".repeat(8192);
    let mut approval = HumanLoopRequest::approval(
        "shell",
        serde_json::json!({"raw":large,"large_integer":u64::MAX}),
    );
    approval.request_id = Some("reused-correlation".into());
    let mut selection = HumanLoopRequest::selection(
        "task",
        "select original option",
        vec!["first".into(), "second".into()],
    );
    selection.request_id = Some("reused-correlation".into());
    let admissions = [
        log.admit_hitl_request(&identity("approval", HitlRequestKind::Approval), &approval)?,
        log.admit_hitl_request(&identity("input", HitlRequestKind::Input), &input())?,
        log.admit_hitl_request(
            &identity("selection", HitlRequestKind::Selection),
            &selection,
        )?,
    ];
    let database = log.sqlite_database()?;
    for admission in &admissions {
        assert!(log.hitl_request_is_pending(&admission.receipt)?);
        let current = log
            .current_hitl_request(&admission.receipt.identity)?
            .expect("actual current producer row");
        assert_eq!(current.status, HitlRequestStatus::Pending);
        assert_eq!(current.revision, 1);
        assert_eq!(current.receipt, admission.receipt);
        assert_eq!(
            serde_json::to_value(log.hitl_request_source(&admission.receipt)?)?,
            serde_json::to_value(&admission.envelope)?
        );
        read_business(&database, |connection| {
            let pinned:String=connection.query_row("SELECT payload_content_id FROM echo_product_chat_control WHERE workspace_id='workspace' AND conversation_id='conversation' AND control_id=?1",
                [source_key(&admission.receipt.identity)?],|row|row.get(0)).map_err(|error|storage_error("read actual source pin",error))?;
            let original:String=connection.query_row("SELECT payload_content_id FROM echo_product_chat_change WHERE workspace_id='workspace' AND conversation_id='conversation' AND change_id=?1",
                [&admission.envelope.event_id],|row|row.get(0)).map_err(|error|storage_error("read original request content",error))?;
            assert_eq!(pinned, original);
            assert_eq!(pinned, admission.receipt.source.content_id);
            Ok(())
        })?;
    }
    let body_copies = read_business(&database, |connection| {
        connection.query_row(
        "SELECT COUNT(*) FROM echo_agent_content_blob WHERE instr(CAST(payload AS TEXT),'ORIGINAL_TOOL_ARGUMENTS_NO_CURRENT_COPY')>0",
        [],|row|row.get::<_,i64>(0)).map_err(|error|storage_error("count original large argument body",error))
    })?;
    assert_eq!(
        body_copies, 1,
        "current HITL rows must reference the same original source rather than copy its args"
    );
    let mut after = None;
    let mut found = Vec::new();
    loop {
        let page = log.active_hitl_requests("workspace", "conversation", after.as_deref(), 1)?;
        assert!(page.requests.len() <= 1);
        found.extend(
            page.requests
                .into_iter()
                .map(|current| current.receipt.identity.response_target),
        );
        if !page.has_more {
            break;
        }
        after = page.next_after;
        assert!(after.is_some());
    }
    found.sort();
    assert_eq!(found, ["approval", "input", "selection"]);
    Ok(())
}

#[test]
fn cleanup_is_not_a_decision_and_first_original_some_outcome_wins() -> anyhow::Result<()> {
    let (_directory, log) = fixture(ChatEventRetention::default())?;
    let admitted = log.admit_hitl_request(&identity("target", HitlRequestKind::Input), &input())?;
    let original = log
        .current_hitl_request(&admitted.receipt.identity)?
        .expect("pending original");
    log.observe_hitl_outcome(&admitted.receipt, None)?;
    let cleanup = log
        .current_hitl_request(&admitted.receipt.identity)?
        .expect("cleanup keeps original");
    assert_eq!(cleanup.status, HitlRequestStatus::Pending);
    assert_eq!(cleanup.revision, original.revision);
    assert_eq!(cleanup.outcome, None);
    assert!(log.hitl_request_is_pending(&admitted.receipt)?);
    log.observe_hitl_outcome(&admitted.receipt, Some(HitlRequestOutcome::Answered))?;
    let settled = log
        .current_hitl_request(&admitted.receipt.identity)?
        .expect("settled original");
    assert_eq!(settled.status, HitlRequestStatus::Settled);
    assert_eq!(settled.outcome, Some(HitlRequestOutcome::Answered));
    assert!(!log.hitl_request_is_pending(&admitted.receipt)?);
    log.observe_hitl_outcome(&admitted.receipt, None)?;
    log.observe_hitl_outcome(&admitted.receipt, Some(HitlRequestOutcome::Answered))?;
    assert_eq!(
        log.current_hitl_request(&admitted.receipt.identity)?
            .expect("same settlement")
            .revision,
        settled.revision
    );
    let head = log
        .store
        .get()?
        .latest_change_position("workspace", "conversation")?;
    assert!(matches!(
        log.observe_hitl_outcome(&admitted.receipt, Some(HitlRequestOutcome::Cancelled)),
        Err(ChatEventLogError::InvalidEvent(_))
    ));
    assert_eq!(
        log.store
            .get()?
            .latest_change_position("workspace", "conversation")?,
        head
    );
    assert_eq!(
        log.current_hitl_request(&admitted.receipt.identity)?
            .expect("first outcome")
            .outcome,
        Some(HitlRequestOutcome::Answered)
    );
    Ok(())
}

#[test]
fn request_sql_rejection_leaves_no_change_wait_source_pin_or_activity() -> anyhow::Result<()> {
    let (_directory, log) = fixture(ChatEventRetention::default())?;
    let database = log.sqlite_database()?;
    write_business(&database, |connection| {
        connection.execute_batch("CREATE TRIGGER reject_hitl_current BEFORE INSERT ON echo_product_chat_control WHEN NEW.control_kind='hitl' BEGIN SELECT RAISE(ABORT,'original current request rejected'); END;")
        .map_err(|error|storage_error("reject real current admission",error))
    })?;
    assert!(
        log.admit_hitl_request(&identity("rejected", HitlRequestKind::Input), &input())
            .is_err()
    );
    let counts = read_business(&database, |connection| {
        connection.query_row("SELECT
        (SELECT COUNT(*) FROM echo_product_chat_change),
        (SELECT COUNT(*) FROM echo_product_chat_turn),
        (SELECT COUNT(*) FROM echo_product_chat_control WHERE control_kind IN ('hitl','hitl_source','native_display_activity'))",
        [],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?)))
        .map_err(|error|storage_error("count rejected original request",error))
    })?;
    assert_eq!(counts, (0, 0, 0));
    assert!(
        log.active_hitl_requests("workspace", "conversation", None, 1)?
            .requests
            .is_empty()
    );
    Ok(())
}

#[test]
fn unreadable_approval_source_rolls_back_original_admission() -> anyhow::Result<()> {
    let (_directory, log) = fixture(ChatEventRetention::default())?;
    let arguments = |depth| -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::from_str(&format!(
            "{}0{}",
            "[".repeat(depth),
            "]".repeat(depth),
        ))?)
    };

    let readable_identity = identity("readable", HitlRequestKind::Approval);
    let readable_args = arguments(120)?;
    let admitted = log.admit_hitl_request(
        &readable_identity,
        &HumanLoopRequest::approval("shell", readable_args.clone()),
    )?;
    assert!(matches!(
        log.hitl_request_source(&admitted.receipt)?.payload,
        ChatDriverEvent::ApprovalRequest { args, .. } if args == readable_args
    ));
    let before = footprint(&log)?;

    // The arguments parse on their own. The persisted envelope adds nesting.
    let rejected_identity = identity("rejected", HitlRequestKind::Approval);
    let rejected = log
        .admit_hitl_request(
            &rejected_identity,
            &HumanLoopRequest::approval("shell", arguments(124)?),
        )
        .expect_err("unreadable approval source was admitted");
    assert!(rejected.to_string().contains("recursion limit exceeded"));
    assert_eq!(footprint(&log)?, before);
    assert!(log.current_hitl_request(&rejected_identity)?.is_none());
    assert!(log.hitl_request_is_pending(&admitted.receipt)?);
    Ok(())
}

#[tokio::test]
async fn selected_response_survives_original_outcome_sql_failure_without_fake_settlement()
-> anyhow::Result<()> {
    let (_directory, log) = fixture(ChatEventRetention::default())?;
    let provider = Arc::new(
        ChannelHumanLoopProvider::new()
            .with_scope(identity("unused", HitlRequestKind::Input).scope)
            .with_journal(log.clone()),
    );
    let mut prompts = provider.subscribe_prompts();
    let requesting = provider.clone();
    let waiting = tokio::spawn(async move {
        let mut request = input();
        request.timeout = Some(Duration::from_secs(5));
        requesting.request(request).await
    });
    tokio::time::timeout(Duration::from_secs(2), prompts.recv()).await??;
    let page = log.active_hitl_requests("workspace", "conversation", None, 1)?;
    assert_eq!(page.requests.len(), 1);
    let current = page.requests[0].clone();
    let database = log.sqlite_database()?;
    write_business(&database, |connection| {
        connection.execute_batch("CREATE TRIGGER reject_hitl_outcome BEFORE UPDATE ON echo_product_chat_control WHEN NEW.control_kind='hitl' AND NEW.status='settled' BEGIN SELECT RAISE(ABORT,'original outcome commit failed'); END;")
        .map_err(|error|storage_error("reject original outcome",error))
    })?;
    assert!(matches!(
        provider.try_resolve_message(&format!(
            "/reply {} ORIGINAL_RESPONSE_PRIVATE",
            current.receipt.identity.response_target
        )),
        ChannelHumanLoopResolution::Resolved(_)
    ));
    assert!(
        matches!(waiting.await??,HumanLoopResponse::Text(answer) if answer=="ORIGINAL_RESPONSE_PRIVATE")
    );
    let after = log
        .current_hitl_request(&current.receipt.identity)?
        .expect("unconfirmed original outcome");
    assert_eq!(after.status, HitlRequestStatus::Pending);
    assert_eq!(after.revision, current.revision);
    assert_eq!(
        after.outcome, None,
        "failed observation cannot fabricate a durable answer"
    );
    assert!(log.mark_hitl_request_unknown(&after.receipt, after.revision)?);
    assert_eq!(
        log.current_hitl_request(&after.receipt.identity)?
            .expect("explicit recovery")
            .status,
        HitlRequestStatus::Unknown
    );
    let copies = read_business(&database, |connection| {
        connection.query_row("SELECT COUNT(*) FROM echo_agent_content_blob WHERE instr(CAST(payload AS TEXT),'ORIGINAL_RESPONSE_PRIVATE')>0",[],|row|row.get::<_,i64>(0))
        .map_err(|error|storage_error("check private answer absence",error))
    })?;
    assert_eq!(
        copies, 0,
        "current outcomes do not persist the selected answer body"
    );
    Ok(())
}

#[test]
fn cold_current_recovery_survives_pruned_history_and_never_auto_settles_live_handles()
-> anyhow::Result<()> {
    let retention = ChatEventRetention {
        segment_rollover_bytes: 1,
        max_segments: 1,
        max_replay_events: 1,
    };
    let (directory, log) = fixture(retention)?;
    let admitted =
        log.admit_hitl_request(&identity("retained", HitlRequestKind::Input), &input())?;
    for _ in 0..4 {
        log.append(
            "workspace",
            Some("conversation"),
            "root",
            ChatDriverEvent::TurnStatus {
                status: "running".into(),
            },
        )?;
    }
    let tail = log.replay("workspace", Some("conversation"), "root", 0)?;
    assert_eq!(tail.events.len(), 1);
    assert!(
        tail.retained_earliest_cursor
            .is_some_and(|position| position > admitted.envelope.sequence)
    );
    let other = ChatEventLog::from_database(log.sqlite_database()?)?;
    assert!(
        other.hitl_request_is_pending(&admitted.receipt)?,
        "a cold handle is not authority to interrupt an existing waiter"
    );
    drop(other);
    drop(log);
    let cold = ChatEventLog::open(directory.path(), retention)?;
    assert_eq!(
        serde_json::to_value(cold.hitl_request_source(&admitted.receipt)?)?,
        serde_json::to_value(&admitted.envelope)?
    );
    let scopes = cold.active_hitl_scopes("workspace", None, 1)?;
    assert_eq!(scopes.conversations, ["conversation"]);
    let current = cold
        .active_hitl_requests("workspace", "conversation", None, 1)?
        .requests
        .pop()
        .expect("current wait without history replay");
    let head = cold
        .store
        .get()?
        .latest_change_position("workspace", "conversation")?;
    assert!(cold.mark_hitl_request_unknown(&current.receipt, current.revision)?);
    assert!(!cold.hitl_request_is_pending(&current.receipt)?);
    let unknown = cold
        .current_hitl_request(&current.receipt.identity)?
        .expect("unknown current wait");
    assert_eq!(unknown.status, HitlRequestStatus::Unknown);
    assert_eq!(unknown.outcome, None);
    assert_eq!(
        cold.store
            .get()?
            .latest_change_position("workspace", "conversation")?,
        head,
        "recovery must not invent a release/decision event"
    );
    assert!(!cold.mark_hitl_request_unknown(&unknown.receipt, unknown.revision)?);
    Ok(())
}

#[test]
fn original_receipt_rejects_scope_aba_foreign_database_and_changed_source_pin() -> anyhow::Result<()>
{
    let (_directory, log) = fixture(ChatEventRetention::default())?;
    let original_identity = identity("same-target", HitlRequestKind::Input);
    let admitted = log.admit_hitl_request(&original_identity, &input())?;
    let (_other_directory, other) = fixture(ChatEventRetention::default())?;
    assert!(matches!(
        other.hitl_request_is_pending(&admitted.receipt),
        Err(ChatEventLogError::InvalidIdentity(_))
    ));
    let another = log.admit_hitl_request(
        &identity("another-target", HitlRequestKind::Input),
        &input(),
    )?;
    let database = log.sqlite_database()?;
    write_business(&database, |connection| {
        connection.execute("UPDATE echo_product_chat_control SET payload_content_id=?1 WHERE workspace_id='workspace' AND conversation_id='conversation' AND control_id=?2",
        params![another.receipt.source.content_id,source_key(&original_identity)?])
        .map(|_|()).map_err(|error|storage_error("corrupt source pin",error))
    })?;
    assert!(matches!(
        log.hitl_request_is_pending(&admitted.receipt),
        Err(ChatEventLogError::Storage(_))
    ));
    let corrupt_head = log
        .store
        .get()?
        .latest_change_position("workspace", "conversation")?;
    assert!(
        matches!(
            log.admit_hitl_request(&original_identity, &input()),
            Err(ChatEventLogError::Storage(_))
        ),
        "duplicate admission cannot replace a corrupt source with a newly written alias"
    );
    assert_eq!(
        log.store
            .get()?
            .latest_change_position("workspace", "conversation")?,
        corrupt_head
    );
    write_business(&database, |connection| {
        connection.execute("UPDATE echo_product_chat_control SET payload_content_id=?1 WHERE workspace_id='workspace' AND conversation_id='conversation' AND control_id=?2",
        params![admitted.receipt.source.content_id,source_key(&original_identity)?])
        .map(|_|()).map_err(|error|storage_error("restore source pin",error))
    })?;
    log.remove_conversation("workspace", "conversation")?;
    assert!(matches!(
        log.observe_hitl_outcome(&admitted.receipt, Some(HitlRequestOutcome::Answered)),
        Err(ChatEventLogError::NativeHistoryReadChanged)
    ));
    assert!(!log.store.get()?.scope_exists("workspace", "conversation")?);
    let replacement = log.admit_hitl_request(&original_identity, &input())?;
    assert_ne!(admitted.receipt.generation, replacement.receipt.generation);
    assert!(matches!(
        log.observe_hitl_outcome(&admitted.receipt, Some(HitlRequestOutcome::Answered)),
        Err(ChatEventLogError::NativeHistoryReadChanged)
    ));
    assert!(log.hitl_request_is_pending(&replacement.receipt)?);
    Ok(())
}

#[test]
fn active_pages_decode_fixed_waits_without_100k_settled_historical_payloads() -> anyhow::Result<()>
{
    let (_directory, log) = fixture(ChatEventRetention::default())?;
    let one = log.admit_hitl_request(&identity("active-one", HitlRequestKind::Input), &input())?;
    let two = log.admit_hitl_request(&identity("active-two", HitlRequestKind::Input), &input())?;
    let second = log
        .current_hitl_request(&two.receipt.identity)?
        .expect("second original current wait");
    log.mark_hitl_request_unknown(&two.receipt, second.revision)?;
    let database = log.sqlite_database()?;
    write_business(&database, |connection| {
        let body = echo_agent::sqlite::put_json(
            connection,
            echo_agent::sqlite::CODEC_JSON,
            &serde_json::json!({"settled_fixture":"must never decode as CurrentWait"}),
        )?;
        connection.execute("WITH RECURSIVE seq(n) AS(VALUES(0) UNION ALL SELECT n+1 FROM seq WHERE n+1<100000)
            INSERT INTO echo_product_chat_control(workspace_id,conversation_id,control_id,turn_id,control_kind,status,revision,position,payload_content_id)
            SELECT 'workspace','conversation',printf('historical-hitl-%06d',n),NULL,'hitl','settled',?1,NULL,?2 FROM seq",
            params![echo_agent::sqlite::encode_sequence(1).to_vec(),body]).map_err(|error|storage_error("create inactive HITL history",error))?;
        Ok(())
    })?;
    let cold = ChatEventLog::from_database(database)?;
    let first = cold.active_hitl_requests("workspace", "conversation", None, 1)?;
    assert_eq!(first.requests.len(), 1);
    assert!(first.has_more);
    let last =
        cold.active_hitl_requests("workspace", "conversation", first.next_after.as_deref(), 1)?;
    assert_eq!(last.requests.len(), 1);
    assert!(!last.has_more);
    let mut targets = [
        first.requests[0].receipt.identity.response_target.clone(),
        last.requests[0].receipt.identity.response_target.clone(),
    ];
    targets.sort();
    assert_eq!(targets, ["active-one", "active-two"]);
    assert!(cold.hitl_request_is_pending(&one.receipt)?);
    assert!(!cold.hitl_request_is_pending(&two.receipt)?);
    assert_eq!(
        cold.active_hitl_scopes("workspace", None, 1)?.conversations,
        ["conversation"]
    );
    assert!(
        cold.active_hitl_requests("another-workspace", "conversation", None, 1)?
            .requests
            .is_empty()
    );
    Ok(())
}
