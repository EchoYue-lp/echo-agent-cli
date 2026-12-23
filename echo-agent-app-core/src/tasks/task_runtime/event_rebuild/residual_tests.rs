use super::*;
use RuntimeEventKind as Kind;
use serde_json::json;

fn event(seq: i64, event_type: Kind, payload: serde_json::Value) -> RuntimeTaskEvent {
    RuntimeTaskEvent {
        seq,
        run_id: "residual-run".into(),
        step_id: None,
        event_type,
        payload,
        timestamp: DateTime::<Utc>::UNIX_EPOCH,
    }
}

fn running_fold() -> EventFoldState {
    let mut fold = EventFoldState::default();
    fold.apply_committed_event(event(1, Kind::RunCreated, json!({
            "workspace_id":"ws", "conversation_id":"conversation", "root_message_id":"turn",
            "goal":"原始目标 🌱", "domain_profile":"general", "attended_mode":"attended", "route":"chat"
        })));
    fold.apply_committed_event(event(
        2,
        Kind::RunStatusChanged,
        json!({"from":"pending","to":"running"}),
    ));
    fold.apply_committed_event(event(
        3,
        Kind::RunContinuationConfigured,
        json!({"enabled":true,"token_budget":u64::MAX}),
    ));
    fold.apply_committed_event(event(
        4,
        Kind::RunTurnStarted,
        json!({"turn_id":"turn","origin":"user","ordinal":1}),
    ));
    fold
}

// 旧类型独立生成对照字节，同时验证新写旧读、旧读再写，不能只比较字段数。
fn round_trip(fold: &EventFoldState) -> anyhow::Result<EventFoldState> {
    let old = fold.clone().split_authority();
    let borrowed = fold.residual_ref();
    let bytes = serde_json::to_vec(&borrowed)?;
    assert_eq!(bytes, serde_json::to_vec(&old.residual)?);
    assert_eq!(
        echo_agent::utils::canonical_json::canonical_json_bytes(&borrowed)?,
        echo_agent::utils::canonical_json::canonical_json_bytes(&old.residual)?
    );
    let restored = EventFoldState::from_authority(EventFoldAuthorityParts {
        run: old.run,
        residual: serde_json::from_slice(&bytes)?,
    });
    assert_eq!(serde_json::to_vec(&restored)?, serde_json::to_vec(fold)?);
    assert_eq!(serde_json::to_vec(&restored.residual_ref())?, bytes);
    Ok(restored)
}

#[test]
fn residual_borrow_preserves_all_fields_and_active_state_bytes() -> anyhow::Result<()> {
    round_trip(&EventFoldState::default())?;
    let mut fold = running_fold();
    fold.apply_committed_event(event(
        5,
        Kind::RunSteerRecorded,
        json!({"turn_id":"turn","text":"保留原文\n🌱"}),
    ));
    fold.apply_committed_event(event(
        6,
        Kind::BackgroundCellStarted,
        json!({"cell_id":"cell","name":"one","command_hash":"hash"}),
    ));
    fold.apply_committed_event(event(
        7,
        Kind::ToolStarted,
        json!({"execution_id":"exec","call_id":"call","tool_name":"write"}),
    ));
    fold.apply_committed_event(event(
        8,
        Kind::RecoveryBlocked,
        json!({"execution_id":"exec","call_id":"call","reason":"unknown"}),
    ));
    fold.apply_committed_event(event(
        9,
        Kind::RecoveryResolved,
        json!({"physical_owner_intent":null}),
    ));
    let view = fold.residual_ref();
    assert_eq!(
        serde_json::to_value(&view)?.as_object().map(|o| o.len()),
        Some(19)
    );
    assert_eq!(view.active_tools.len(), 1);
    assert_eq!(view.background_cells.len(), 1);
    assert_eq!(view.recovery_blockers.len(), 1);
    assert_eq!(view.recent_constraints.len(), 1);
    assert!(view.physical_owner_intent_error.is_some());
    assert!(std::ptr::eq(
        view.accepted_user_inputs,
        &fold.accepted_user_inputs
    ));
    assert!(std::ptr::eq(
        view.physical_owner_intents,
        &fold.physical_owner_intents
    ));
    assert!(std::ptr::eq(view.project_binding, &fold.project_binding));
    assert!(std::ptr::eq(view.domain_binding, &fold.domain_binding));
    let restored = round_trip(&fold)?;
    assert_eq!(
        serde_json::to_vec(&restored.snapshot(9)?)?,
        serde_json::to_vec(&fold.snapshot(9)?)?
    );
    let mut unknown = serde_json::to_value(&view)?;
    unknown["extra"] = json!(true);
    assert!(serde_json::from_value::<EventFoldResidual>(unknown).is_err());
    let mut missing = serde_json::to_value(&view)?;
    missing
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("missing object"))?
        .remove("accounted_usage");
    assert!(serde_json::from_value::<EventFoldResidual>(missing).is_err());
    Ok(())
}

#[test]
fn restored_residual_preserves_early_usage_compaction_and_boot_finish() -> anyhow::Result<()> {
    let mut fold = running_fold();
    let usage = |seq, i| {
        event(
            seq,
            Kind::RunTurnUsageAccounted,
            json!({
                "event_id":format!("usage-{i}"),"turn_id":"turn",
                "input_tokens":2,"output_tokens":3,"elapsed_seconds":1
            }),
        )
    };
    for i in 0..1000_i64 {
        fold.apply_committed_event(usage(5 + i, i));
    }
    let compact = |seq| {
        event(
            seq,
            Kind::RunTurnCompacted,
            json!({"turn_id":"turn","event_id":"usage-0"}),
        )
    };
    fold.apply_committed_event(compact(1005));
    let mut restored = round_trip(&fold)?;
    restored.apply_committed_event(usage(1006, 0));
    restored.apply_committed_event(compact(1007));
    let facts = restored.dedup_ref();
    assert_eq!(facts.accounted_usage.len(), 1000);
    assert!(facts.accounted_usage.contains("usage-0"));
    assert_eq!(facts.accounted_compactions.len(), 1);
    assert!(facts.started_turns.contains("turn"));
    assert!(facts.seen_run_ids.contains("residual-run"));
    assert!(facts.finished_turns.is_empty());
    let snapshot = restored.snapshot(1007)?;
    let totals = snapshot
        .continuation
        .ok_or_else(|| anyhow::anyhow!("missing continuation"))?;
    assert_eq!(
        (
            totals.tokens_used,
            totals.time_used_seconds,
            totals.compaction_count
        ),
        (5000, 1000, 1)
    );
    let active = totals
        .active_turn
        .ok_or_else(|| anyhow::anyhow!("missing original turn"))?;
    assert_eq!(
        (
            active.input_tokens,
            active.output_tokens,
            active.compaction_count
        ),
        (2000, 3000, 1)
    );
    restored.apply_committed_event(event(1008, Kind::RunStatusChanged, json!({
            "from":"running","to":"interrupted","recovery":{"kind":"boot_recovery","active_turn":{"turn_id":"turn"}}
        })));
    let mut recovered = round_trip(&restored)?;
    assert!(recovered.dedup_ref().finished_turns.contains("turn"));
    assert_eq!(
        recovered.validate_current()?.status,
        TaskRunStatus::Interrupted
    );
    recovered.apply_committed_event(event(
        1009,
        Kind::RunTurnFinished,
        json!({"turn_id":"turn","status":"ended","elapsed_seconds":100}),
    ));
    let after = recovered
        .snapshot(1009)?
        .continuation
        .ok_or_else(|| anyhow::anyhow!("missing recovered continuation"))?;
    assert!(after.active_turn.is_none());
    assert_eq!(after.time_used_seconds, 1000);
    assert_eq!(
        after.last_turn.map(|turn| turn.status),
        Some(RunTurnStatus::Failed)
    );
    Ok(())
}

#[test]
fn validate_current_preserves_snapshot_error_precedence() -> anyhow::Result<()> {
    let check = |fold: &EventFoldState, expected: RebuildError| {
        assert_eq!(
            fold.validate_current().err().map(|e| e.to_string()),
            Some(expected.to_string())
        );
        assert_eq!(
            fold.snapshot(1).err().map(|e| e.to_string()),
            Some(expected.to_string())
        );
    };
    let mut empty = EventFoldState {
        invalid_execution: Some("invalid fold".into()),
        ..Default::default()
    };
    check(
        &empty,
        RebuildError::InvalidExecution("unsupported run current-state shape".into()),
    );
    empty.query_projection_schema = Some(6);
    check(
        &empty,
        RebuildError::InvalidExecution("invalid fold".into()),
    );
    empty.invalid_execution = None;
    check(&empty, RebuildError::NoRunCreated);
    let mut wrong = running_fold();
    let mut foreign = event(5, Kind::RunTurnCompacted, json!({"event_id":"foreign"}));
    foreign.run_id = "foreign".into();
    wrong.apply_committed_event(foreign);
    let restored = round_trip(&wrong)?;
    check(
        &restored,
        RebuildError::InvalidExecution("runtime event belongs to another original run".into()),
    );
    Ok(())
}
