use super::*;
use echo_agent::runtime::{TurnOutcome, TurnReceipt};
use echo_agent::sqlite::{SqliteDatabase, rusqlite::params};
use std::sync::Arc;

fn open(path: &std::path::Path) -> anyhow::Result<(SqliteDatabase, Arc<TaskRuntimeStore>)> {
    let database = SqliteDatabase::open_workspace_core(
        path.join("state.sqlite"),
        "light-terminal-test",
        "test",
    )?;
    let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "test",
    )?);
    Ok((database, store))
}

fn admit(store: &Arc<TaskRuntimeStore>, run: &str) -> anyhow::Result<()> {
    store.create_run_for_active_workspace_with_profile(
        run,
        "conversation",
        "message",
        DomainProfile::General,
        "original goal",
        "task",
        AttendedMode::Unattended,
        TaskRunExecutionProfile::long_running(),
    )?;
    store.configure_run_continuation(run, true, false, None, None)?;
    store.transition_run(run, TaskRunStatus::Running)?;
    let claim = store.claim_run_turn(run, "turn", RunTurnOrigin::User, TurnVisibility::Visible)?;
    anyhow::ensure!(
        matches!(claim, store::RunTurnClaimOutcome::Started(_)),
        "original turn was not admitted"
    );
    let identity = echo_agent::agent::EventIdentity::new("same-original-native-stream", "turn")?
        .with_conversation_id("conversation")?
        .with_run_id(run)?
        .with_message_id("message")?;
    store.bind_native_primary_source(run, &identity)?;
    Ok(())
}

fn admit_conversation(store: &Arc<TaskRuntimeStore>) -> anyhow::Result<()> {
    store.create_run_for_active_workspace_with_profile(
        "run",
        "conversation",
        "message",
        DomainProfile::General,
        "original goal",
        "task",
        AttendedMode::Attended,
        TaskRunExecutionProfile::conversation_turn(),
    )?;
    store.configure_run_continuation("run", true, false, None, None)?;
    store.transition_run("run", TaskRunStatus::Running)?;
    anyhow::ensure!(matches!(
        store.claim_run_turn("run", "turn", RunTurnOrigin::User, TurnVisibility::Visible)?,
        store::RunTurnClaimOutcome::Started(_)
    ));
    let identity = echo_agent::agent::EventIdentity::new("same-original-native-stream", "turn")?
        .with_conversation_id("conversation")?
        .with_run_id("run")?
        .with_message_id("message")?;
    store.bind_native_primary_source("run", &identity)?;
    Ok(())
}

fn assert_no_graph(database: &SqliteDatabase) -> anyhow::Result<()> {
    crate::state::validate_run_component(database)?;
    database.read_blocking(None,|connection|{
        let count:i64=connection.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('echo_agent_plan_task','echo_agent_task_dependency','echo_agent_subagent_run')",[],|row|row.get(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))?;
        assert_eq!(count,0);Ok(())
    })?;
    Ok(())
}
fn receipt(answer: Option<String>) -> anyhow::Result<TurnReceipt> {
    let mut receipt = TurnReceipt::cancelled("turn")?;
    receipt.outcome = TurnOutcome::Completed;
    receipt.final_answer = answer;
    Ok(receipt)
}

fn prune(database: &SqliteDatabase) -> anyhow::Result<()> {
    database.transaction_blocking(None, |tx| {
        tx.execute(
            "DELETE FROM echo_product_task_record WHERE record_kind='event'",
            [],
        )
        .map(|_| ())
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    Ok(())
}

#[tokio::test]
async fn light_receipt_result_and_terminal_are_current_without_a_plan() -> anyhow::Result<()> {
    for answer in [None, Some(String::new()), Some("完整中文🌱".repeat(2_000))] {
        let root = tempfile::tempdir()?;
        let (database, store) = open(root.path())?;
        admit_conversation(&store)?;
        let receipt = receipt(answer.clone())?;
        turn_lifecycle::persist_run_turn_terminal(
            &executor::TaskRuntimeOperation::new(store.clone()),
            "run",
            &receipt,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        assert_eq!(
            store
                .get_run("run")?
                .ok_or_else(|| anyhow::anyhow!("missing run"))?
                .status,
            TaskRunStatus::Completed
        );
        assert_no_graph(&database)?;
        assert_eq!(
            store
                .direct_run_result("run")?
                .ok_or_else(|| anyhow::anyhow!("missing result"))?
                .final_answer,
            answer
        );
        prune(&database)?;
        drop(store);
        drop(database);
        let (database, store) = open(root.path())?;
        assert_eq!(
            store
                .direct_run_result("run")?
                .ok_or_else(|| anyhow::anyhow!("cold result missing"))?
                .final_answer,
            answer
        );
        assert_eq!(store.recover_incomplete()?, 0);
        assert_no_graph(&database)?;
    }
    Ok(())
}

#[tokio::test]
async fn light_result_sql_refusal_rolls_back_turn_and_run_terminal() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (database, store) = open(root.path())?;
    admit(&store, "run")?;
    assert_no_graph(&database)?;
    database.transaction_blocking(None,|tx|tx.execute_batch("CREATE TRIGGER refuse_direct BEFORE INSERT ON echo_product_task_record WHEN NEW.record_kind='direct_result' BEGIN SELECT RAISE(ABORT,'original result refusal'); END;")
        .map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    let receipt = receipt(Some("original result".into()))?;
    assert!(
        turn_lifecycle::persist_run_turn_terminal(
            &executor::TaskRuntimeOperation::new(store.clone()),
            "run",
            &receipt
        )
        .await
        .is_err()
    );
    let state = store
        .get_run_state("run")?
        .ok_or_else(|| anyhow::anyhow!("missing run"))?;
    assert_eq!(state.run.status, TaskRunStatus::Running);
    assert!(
        state
            .continuation
            .and_then(|state| state.active_turn)
            .is_some()
    );
    assert!(store.direct_run_result("run")?.is_none());
    database.transaction_blocking(None, |tx| {
        tx.execute_batch("DROP TRIGGER refuse_direct")
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
    })?;
    turn_lifecycle::persist_run_turn_terminal(
        &executor::TaskRuntimeOperation::new(store.clone()),
        "run",
        &receipt,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let mut different = receipt.clone();
    different.final_answer = Some("different late answer".into());
    assert!(
        turn_lifecycle::persist_run_turn_terminal(
            &executor::TaskRuntimeOperation::new(store.clone()),
            "run",
            &different
        )
        .await
        .is_err()
    );
    Ok(())
}

fn record_primary_native(
    store: &TaskRuntimeStore,
    run: &str,
    payload: serde_json::Value,
) -> std::result::Result<(), store::StoreError> {
    store.record_native_agent_event_for(
        run,
        &types::NativeAgentSource::Primary {
            turn_id: "turn".into(),
            driver_execution_id: None,
        },
        payload,
    )
}
fn record_child_native(
    store: &TaskRuntimeStore,
    run: &str,
    execution: &str,
    payload: serde_json::Value,
) -> std::result::Result<(), store::StoreError> {
    store.record_native_agent_event_for(
        run,
        &types::NativeAgentSource::Invocation {
            session_id: format!("session-{execution}"),
            execution_id: execution.into(),
        },
        payload,
    )
}

fn native(run: &str, text: &str) -> anyhow::Result<serde_json::Value> {
    let identity = echo_agent::agent::EventIdentity::new("same-original-native-stream", "turn")?
        .with_conversation_id("conversation")?
        .with_message_id("message")?
        .with_run_id(run)?;
    let event = echo_agent::agent::EventEnvelope::new(
        &identity,
        1,
        None,
        echo_agent::agent::AgentEvent::FinalAnswer(text.into()),
    )?;
    Ok(
        serde_json::json!({"kind":"native_agent_event","execution_id":null,"agent":null,"agent_envelope":event}),
    )
}

#[test]
fn native_fact_point_identity_survives_concurrent_handles_and_history_pruning() -> anyhow::Result<()>
{
    let root = tempfile::tempdir()?;
    let (database, first) = open(root.path())?;
    admit(&first, "run")?;
    let second = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "test",
    )?);
    let original = native("run", "original")?;
    let id = original
        .pointer("/agent_envelope/event_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("source id missing"))?
        .to_string();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let threads = [first.clone(), second.clone()]
        .into_iter()
        .map(|store| {
            let barrier = barrier.clone();
            let payload = original.clone();
            std::thread::spawn(move || {
                barrier.wait();
                record_primary_native(&store, "run", payload)
            })
        })
        .collect::<Vec<_>>();
    for thread in threads {
        thread
            .join()
            .map_err(|_| anyhow::anyhow!("original producer panicked"))??;
    }
    let seq = first
        .repository
        .current_native_fact("run", &id)?
        .ok_or_else(|| anyhow::anyhow!("current native fact missing"))?
        .seq;
    prune(&database)?;
    drop(first);
    drop(second);
    drop(database);
    let (database, store) = open(root.path())?;
    record_primary_native(&store, "run", original.clone())?;
    assert!(store.list_events("run", 0)?.is_empty());
    assert_eq!(
        store
            .repository
            .current_native_fact("run", &id)?
            .ok_or_else(|| anyhow::anyhow!("native fact missing after reopen"))?
            .seq,
        seq
    );
    let conflict = native("run", "conflicting valid original")?;
    assert_eq!(
        conflict.pointer("/agent_envelope/event_id"),
        original.pointer("/agent_envelope/event_id")
    );
    assert!(record_primary_native(&store, "run", conflict).is_err());
    let count=database.read_blocking(None,|tx|tx.query_row("SELECT count(*) FROM echo_product_task_record WHERE run_id=?1 AND record_kind='native_fact'",params!["run"],|row|row.get::<_,i64>(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    assert_eq!(count, 1);
    Ok(())
}

#[tokio::test]
async fn direct_result_reuses_native_fact_content_after_history_pruning() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (database, store) = open(root.path())?;
    admit(&store, "run")?;
    assert_no_graph(&database)?;
    record_primary_native(&store, "run", native("run", "原生完整结果")?)?;
    let original: echo_agent::agent::EventEnvelope = serde_json::from_value(
        native("run", "原生完整结果")?
            .get("agent_envelope")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("original source missing"))?,
    )?;
    let identity = echo_agent::agent::EventIdentity::new(original.stream_id.as_str(), "turn")?
        .with_conversation_id("conversation")?
        .with_message_id("message")?
        .with_run_id("run")?;
    let late = echo_agent::agent::EventEnvelope::new(
        &identity,
        2,
        Some(original.event_id),
        echo_agent::agent::AgentEvent::FinalAnswer("different late answer".into()),
    )?;
    record_primary_native(
        &store,
        "run",
        serde_json::json!({"kind":"native_agent_event","execution_id":null,"agent":null,"agent_envelope":late}),
    )?;

    let mut receipt = receipt(Some("原生完整结果".into()))?;
    receipt.final_message_id = Some(serde_json::from_value(serde_json::json!("message"))?);
    turn_lifecycle::persist_run_turn_terminal(
        &executor::TaskRuntimeOperation::new(store.clone()),
        "run",
        &receipt,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let stored = store
        .repository
        .current_direct_result("run", "turn")?
        .ok_or_else(|| anyhow::anyhow!("direct current missing"))?;
    assert_eq!(
        stored
            .payload
            .pointer("/direct_result/source")
            .and_then(serde_json::Value::as_str),
        Some("native")
    );
    assert!(
        stored
            .payload
            .pointer("/direct_result/final_answer")
            .is_none(),
        "terminal metadata must not duplicate native answer text"
    );
    prune(&database)?;
    assert_eq!(
        store
            .direct_run_result("run")?
            .ok_or_else(|| anyhow::anyhow!("result missing"))?
            .final_answer,
        Some("原生完整结果".into())
    );
    assert_no_graph(&database)?;
    Ok(())
}

#[test]
fn turn_receipt_without_direct_result_stays_nonterminal_after_history_pruning() -> anyhow::Result<()>
{
    let mut audits = Vec::new();
    for trimmed in [false, true] {
        let root = tempfile::tempdir()?;
        let (database, store) = open(root.path())?;
        admit(&store, "run")?;
        let expected_progress = Some(("run:no-progress".to_string(), false));
        assert_eq!(store.repository.current_progress("run")?, expected_progress);
        let (database, store) = if trimmed {
            prune(&database)?;
            drop(store);
            drop(database);
            open(root.path())?
        } else {
            (database, store)
        };
        if trimmed {
            assert!(store.list_events("run", 0)?.is_empty());
        }
        assert_eq!(store.repository.current_progress("run")?, expected_progress);
        let current = store.finish_run_turn(
            "run",
            store::RunTurnCompletion {
                turn_id: "turn",
                status: RunTurnStatus::Ended,
                elapsed_seconds: 1,
                final_message_id: None,
                error_fingerprint: None,
            },
        )?;
        assert_eq!(
            current.blocker_audit,
            Some(BlockerAudit {
                fingerprint: "stalled:run:no-progress".into(),
                consecutive_turns: 1,
            }),
            "admission and producer binding are not business progress"
        );
        assert!(current.active_turn.is_none());
        assert_eq!(
            current
                .last_turn
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("finished turn missing"))?
                .status,
            RunTurnStatus::Ended
        );
        assert_eq!(
            store
                .get_run("run")?
                .ok_or_else(|| anyhow::anyhow!("run missing"))?
                .status,
            TaskRunStatus::Running
        );
        assert!(store.direct_run_result("run")?.is_none());
        assert_no_graph(&database)?;
        audits.push(current.blocker_audit);
    }
    assert_eq!(
        audits[0], audits[1],
        "history pruning changed the original no-progress audit"
    );
    Ok(())
}

#[test]
fn real_artifact_progress_clears_stall_after_history_pruning() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};

    for trimmed in [false, true] {
        let root = tempfile::tempdir()?;
        let (database, store) = open(root.path())?;
        admit(&store, "run")?;
        let stalled = store.finish_run_turn(
            "run",
            store::RunTurnCompletion {
                turn_id: "turn",
                status: RunTurnStatus::Ended,
                elapsed_seconds: 1,
                final_message_id: None,
                error_fingerprint: None,
            },
        )?;
        assert_eq!(
            stalled.blocker_audit,
            Some(BlockerAudit {
                fingerprint: "stalled:run:no-progress".into(),
                consecutive_turns: 1,
            })
        );
        assert!(matches!(
            store.claim_run_turn(
                "run",
                "turn-with-progress",
                RunTurnOrigin::Continuation,
                TurnVisibility::Internal
            )?,
            store::RunTurnClaimOutcome::Started(_)
        ));
        assert_eq!(
            store.repository.current_progress("run")?,
            Some(("run:no-progress".into(), false))
        );

        // Produce a real local file, then record that output through the same
        // ArtifactProduced API used by ordinary application work.
        let artifact_path = root.path().join("actual-report.txt");
        let body = "实际业务产物，不能把接纳或producer绑定算作进展。\n";
        std::fs::write(&artifact_path, body.as_bytes())?;
        let produced_bytes = std::fs::read(&artifact_path)?;
        assert_eq!(produced_bytes, body.as_bytes());
        let artifact = Artifact {
            execution_id: None,
            id: "actual-report".into(),
            run_id: "run".into(),
            kind: ArtifactKind::File,
            title: "actual local file".into(),
            path: Some(
                artifact_path
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("artifact path is not UTF-8"))?
                    .to_string(),
            ),
            metadata: serde_json::json!({
                "bytes":u64::try_from(produced_bytes.len())?,
                "sha256":hex::encode(Sha256::digest(&produced_bytes)),
            }),
        };
        store.add_artifact(&artifact)?;
        let actual_progress = store
            .repository
            .current_progress("run")?
            .ok_or_else(|| anyhow::anyhow!("actual progress authority missing"))?;
        assert!(actual_progress.1);
        assert!(
            actual_progress
                .0
                .starts_with(&format!("{}:", RuntimeEventKind::ArtifactProduced.as_str()))
        );
        let (database, store) = if trimmed {
            prune(&database)?;
            drop(store);
            drop(database);
            open(root.path())?
        } else {
            (database, store)
        };
        if trimmed {
            assert!(store.list_events("run", 0)?.is_empty());
        }
        assert_eq!(
            store.repository.current_progress("run")?,
            Some(actual_progress.clone())
        );
        let artifacts = store.list_artifacts("run")?;
        assert_eq!(artifacts.len(), 1);
        assert_eq!(
            serde_json::to_value(&artifacts[0])?,
            serde_json::to_value(&artifact)?
        );
        assert_eq!(std::fs::read(&artifact_path)?, produced_bytes);
        let progressed = store.finish_run_turn(
            "run",
            store::RunTurnCompletion {
                turn_id: "turn-with-progress",
                status: RunTurnStatus::Ended,
                elapsed_seconds: 1,
                final_message_id: None,
                error_fingerprint: None,
            },
        )?;
        assert!(
            progressed.blocker_audit.is_none(),
            "real business progress must clear the stalled-turn count"
        );
        assert!(progressed.active_turn.is_none());
        assert_eq!(
            progressed
                .last_turn
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("progress turn missing"))?
                .status,
            RunTurnStatus::Ended
        );
        assert_eq!(
            store
                .get_run("run")?
                .ok_or_else(|| anyhow::anyhow!("run missing"))?
                .status,
            TaskRunStatus::Running
        );
        assert!(store.direct_run_result("run")?.is_none());

        assert!(matches!(
            store.claim_run_turn(
                "run",
                "stalled-after-progress",
                RunTurnOrigin::Continuation,
                TurnVisibility::Internal
            )?,
            store::RunTurnClaimOutcome::Started(_)
        ));
        assert_eq!(
            store.repository.current_progress("run")?,
            Some((actual_progress.0.clone(), false))
        );
        let restarted = store.finish_run_turn(
            "run",
            store::RunTurnCompletion {
                turn_id: "stalled-after-progress",
                status: RunTurnStatus::Ended,
                elapsed_seconds: 1,
                final_message_id: None,
                error_fingerprint: None,
            },
        )?;
        assert_eq!(
            restarted.blocker_audit,
            Some(BlockerAudit {
                fingerprint: format!("stalled:{}", actual_progress.0),
                consecutive_turns: 1,
            }),
            "a new stalled turn must restart from one after real progress"
        );
        assert_eq!(
            store
                .get_run("run")?
                .ok_or_else(|| anyhow::anyhow!("run missing"))?
                .status,
            TaskRunStatus::Running
        );
        assert!(store.direct_run_result("run")?.is_none());
        assert_no_graph(&database)?;
        database.read_blocking(None, |connection| {
            let broken: i64 = connection
                .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                    row.get(0)
                })
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
            assert_eq!(broken, 0, "progress/pruning left a dangling data reference");
            Ok(())
        })?;
    }
    Ok(())
}

#[tokio::test]
async fn unattended_missing_or_empty_answer_retains_result_without_settlement() -> anyhow::Result<()>
{
    for answer in [None, Some(String::new())] {
        let root = tempfile::tempdir()?;
        let (database, store) = open(root.path())?;
        admit(&store, "run")?;
        assert_no_graph(&database)?;
        turn_lifecycle::persist_run_turn_terminal(
            &executor::TaskRuntimeOperation::new(store.clone()),
            "run",
            &receipt(answer.clone())?,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        assert_eq!(
            store
                .get_run("run")?
                .ok_or_else(|| anyhow::anyhow!("run missing"))?
                .status,
            TaskRunStatus::Running
        );
        assert_eq!(
            store
                .direct_run_result("run")?
                .ok_or_else(|| anyhow::anyhow!("result missing"))?
                .final_answer,
            answer
        );
    }
    Ok(())
}

#[tokio::test]
async fn original_direct_text_is_shared_without_hidden_note_or_terminal_copies()
-> anyhow::Result<()> {
    for with_native in [false, true] {
        let root = tempfile::tempdir()?;
        let (database, store) = open(root.path())?;
        admit(&store, "run")?;
        assert_no_graph(&database)?;
        let answer = "uniqueEchoOriginalText🌿".repeat(1000);
        // The common content pool can already own this body (for example the
        // original Chat publication); Task must reuse it instead of embedding it.
        database.transaction_blocking(None, |tx| {
            echo_agent::sqlite::put_text(tx, &answer).map(|_| ())
        })?;
        let mut terminal = receipt(Some(answer.clone()))?;
        if with_native {
            record_primary_native(&store, "run", native("run", &answer)?)?;
            terminal.final_message_id = Some(serde_json::from_value(serde_json::json!("message"))?);
        }
        turn_lifecycle::persist_run_turn_terminal(
            &executor::TaskRuntimeOperation::new(store.clone()),
            "run",
            &terminal,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let count = database.read_blocking(None, |tx| {
            tx.query_row(
                "SELECT count(*) FROM echo_agent_content_blob WHERE instr(payload,?1)>0",
                [answer.as_bytes()],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        assert_eq!(
            count, 1,
            "original direct answer must have one physical text body"
        );
        prune(&database)?;
        assert_eq!(
            store
                .direct_run_result("run")?
                .ok_or_else(|| anyhow::anyhow!("direct result missing"))?
                .final_answer,
            Some(answer)
        );
        database.transaction_blocking(None,|tx|{
            let foreign=echo_agent::sqlite::put_text(tx,"valid unrelated replacement")?;
            tx.execute("UPDATE echo_product_task_record SET payload_content_id=?1 WHERE run_id='run' AND record_kind IN ('native_body','direct_body')",[foreign]).map(|_|()).map_err(|error|echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        assert!(
            store.direct_run_result("run").is_err(),
            "a valid hash/FK to a foreign body must fail the original reference binding"
        );
    }
    Ok(())
}

use super::agent_invocation_store::{
    AgentInvocationInput, AgentInvocationOutcome, AgentInvocationResultInput,
    AgentInvocationStatus, AgentInvocationStore, AgentSessionInput,
};

fn ordinary_input(run: &str, execution: &str, session: &str) -> AgentInvocationInput {
    AgentInvocationInput {
        execution_id: execution.into(),
        session_id: session.into(),
        parent_run_id: run.into(),
        parent_execution_id: Some(format!("parent-execution-{execution}")),
        turn_id: format!("child-turn-{execution}"),
        status: AgentInvocationStatus::Accepted,
        outcome: None,
        result: None,
    }
}
fn admit_ordinary(
    store: &Arc<TaskRuntimeStore>,
    run: &str,
    execution: &str,
    running: bool,
) -> anyhow::Result<AgentInvocationStore> {
    let database = store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("original SQLite owner missing"))?;
    let original =
        AgentInvocationStore::bind(store.clone(), run, database.product_data_generation())?;
    let session = format!("session-{execution}");
    original.register_session(AgentSessionInput {
        session_id: session.clone(),
        agent_id: format!("agent-{execution}"),
        agent_role: "general".into(),
        conversation_id: format!("child-conversation-{execution}"),
    })?;
    original.record_call(ordinary_input(run, execution, &session), 0)?;
    if running {
        original.record_call(
            AgentInvocationInput {
                status: AgentInvocationStatus::Running,
                ..ordinary_input(run, execution, &session)
            },
            1,
        )?;
    }
    Ok(original)
}
fn child_native(
    run: &str,
    execution: &str,
    sequence: u64,
    text: &str,
    stream: &str,
) -> anyhow::Result<serde_json::Value> {
    let identity =
        echo_agent::agent::EventIdentity::new(stream, format!("child-turn-{execution}"))?
            .with_conversation_id(format!("child-conversation-{execution}"))?
            .with_run_id(run)?
            .with_message_id("message")?
            .with_execution_id(execution)?;
    let frame = echo_agent::agent::EventEnvelope::new(
        &identity,
        sequence,
        None,
        echo_agent::agent::AgentEvent::AssistantMessage {
            block: echo_agent::agent::AssistantMessageBlock {
                provider_source: None,
                block_id: "original-block".into(),
                request_id: "original-request".into(),
                sequence: 1,
                phase: echo_agent::agent::AssistantPhase::Commentary,
                delta: text.into(),
                complete: false,
                provider: None,
                reasoning: None,
            },
        },
    )?;
    Ok(
        serde_json::json!({"kind":"native_agent_event","execution_id":execution,"agent":"general","agent_envelope":frame}),
    )
}
fn call_state(database: &SqliteDatabase, run: &str, execution: &str) -> anyhow::Result<String> {
    Ok(database.read_blocking(None,|tx|tx.query_row("SELECT hex(r.revision)||quote(r.payload_content_id)||quote(a.status)||hex(a.position)||quote(a.payload_content_id)||(SELECT payload_content_id FROM echo_product_task_record WHERE run_id=r.run_id AND record_kind='authority' AND record_id='current')||(SELECT count(*) FROM echo_product_task_record WHERE run_id=r.run_id)||(SELECT count(*) FROM echo_product_task_operation_receipt WHERE run_id=r.run_id)||(SELECT count(*) FROM echo_agent_content_blob) FROM echo_product_task_run r JOIN echo_product_task_record a ON a.run_id=r.run_id AND a.record_kind='agent_invocation' WHERE r.run_id=?1 AND a.record_id=?2",params![run,execution],|row|row.get::<_,String>(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?)
}

#[test]
fn ordinary_call_current_source_reuses_native_and_result_references_after_pruning()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (database, store) = open(root.path())?;
    admit(&store, "run")?;
    let native_text = "original native snapshot delta🌱".repeat(1000);
    let output = "original physical release output🌿".repeat(1000);
    let mut expected: Vec<(String, serde_json::Value)> = Vec::new();
    let mut event_ids = Vec::new();
    for (execution, text) in [
        ("execution-a", native_text.as_str()),
        ("execution-b", "valid foreign attempt body"),
    ] {
        let calls = admit_ordinary(&store, "run", execution, true)?;
        let payload = child_native(
            "run",
            execution,
            1,
            text,
            &format!("snapshot-stream-{execution}"),
        )?;
        let event_id = payload
            .pointer("/agent_envelope/event_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("actual native source identity missing"))?
            .to_string();
        record_child_native(&store, "run", execution, payload)?;
        let native = store
            .repository
            .current_native_fact("run", &event_id)?
            .ok_or_else(|| anyhow::anyhow!("actual current native source missing"))?;
        assert_eq!(native.step_id.as_deref(), Some(execution));
        assert_eq!(
            native
                .payload
                .pointer("/agent_envelope/payload/data/block/delta")
                .and_then(serde_json::Value::as_str),
            Some(text)
        );
        let call = calls
            .call(execution)?
            .ok_or_else(|| anyhow::anyhow!("original ordinary call missing"))?;
        expected.push((execution.to_string(), serde_json::to_value(&call)?));
        event_ids.push(event_id);
    }
    {
        let body = &native_text;
        let copies: i64 = database.read_blocking(None, |tx| {
            tx.query_row(
                "SELECT count(*) FROM echo_agent_content_blob WHERE instr(payload,?1)>0",
                [body.as_bytes()],
                |row| row.get(0),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        assert_eq!(
            copies, 1,
            "ordinary current references cannot hide another original native/result body"
        );
    }
    let aliased:bool=database.read_blocking(None,|tx|tx.query_row("SELECT s.payload_content_id=e.payload_content_id FROM echo_product_task_record s JOIN echo_product_task_record e ON e.run_id=s.run_id AND e.record_kind='event' AND e.position=s.position WHERE s.run_id='run' AND s.record_kind='native_fact' AND s.record_id=?1",[&event_ids[0]],|row|row.get(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    assert!(
        aliased,
        "native current pins the same already encoded original event"
    );
    prune(&database)?;
    drop(store);
    drop(database);
    let (database, store) = open(root.path())?;
    for (execution, value) in &expected {
        assert_eq!(
            serde_json::to_value(
                AgentInvocationStore::read_execution(&store, execution)?
                    .ok_or_else(|| anyhow::anyhow!("cold original call missing"))?
            )?,
            *value
        );
        let original_status=database.read_blocking(None,|tx|tx.query_row("SELECT status FROM echo_product_task_record WHERE run_id='run' AND record_kind='agent_invocation' AND record_id=?1",[execution],|row|row.get::<_,String>(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
        for invalid in [
            None::<String>,
            Some(if original_status == "settled" {
                "running".into()
            } else {
                "settled".into()
            }),
            Some("completed".into()),
            Some("not-a-status".into()),
            Some("overflow:18446744073709551616".into()),
        ] {
            database.transaction_blocking(None,|tx|tx.execute("UPDATE echo_product_task_record SET status=?1 WHERE run_id='run' AND record_kind='agent_invocation' AND record_id=?2",params![invalid,execution]).map(|_|()).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
            assert!(
                AgentInvocationStore::read_execution(&store, execution).is_err(),
                "valid typed body cannot authorize a mismatched current state tag"
            );
            let before = call_state(&database, "run", execution)?;
            assert!(
                record_child_native(
                    &store,
                    "run",
                    execution,
                    child_native(
                        "run",
                        execution,
                        1,
                        "fresh observation cannot heal original current metadata",
                        "rejected-corrupt-source"
                    )?
                )
                .is_err()
            );
            assert_eq!(
                call_state(&database, "run", execution)?,
                before,
                "refusal cannot advance head, current rows, receipts or content"
            );
        }
        database.transaction_blocking(None,|tx|tx.execute("UPDATE echo_product_task_record SET status=?1 WHERE run_id='run' AND record_kind='agent_invocation' AND record_id=?2",params![original_status,execution]).map(|_|()).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    }
    let original_position:Vec<u8>=database.read_blocking(None,|tx|tx.query_row("SELECT position FROM echo_product_task_record WHERE run_id='run' AND record_kind='agent_invocation' AND record_id='execution-a'",[],|row|row.get(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    let wrong_revision = echo_agent::sqlite::decode_sequence(&original_position)?
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("original entity revision overflow"))?;
    database.transaction_blocking(None,|tx|tx.execute("UPDATE echo_product_task_record SET position=?1 WHERE run_id='run' AND record_kind='agent_invocation' AND record_id='execution-a'",[echo_agent::sqlite::encode_sequence(wrong_revision).to_vec()]).map(|_|()).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    assert!(
        AgentInvocationStore::read_execution(&store, "execution-a").is_err(),
        "a valid u64 revision for a different current value cannot replace the original source revision"
    );
    let before = call_state(&database, "run", "execution-a")?;
    assert!(
        record_child_native(
            &store,
            "run",
            "execution-a",
            child_native(
                "run",
                "execution-a",
                1,
                "fresh observation cannot heal original entity revision",
                "bad-revision-source"
            )?
        )
        .is_err()
    );
    assert_eq!(call_state(&database, "run", "execution-a")?, before);
    database.transaction_blocking(None,|tx|tx.execute("UPDATE echo_product_task_record SET position=?1 WHERE run_id='run' AND record_kind='agent_invocation' AND record_id='execution-a'",[original_position]).map(|_|()).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    let original_reference=database.read_blocking(None,|tx|tx.query_row("SELECT payload_content_id FROM echo_product_task_record WHERE run_id='run' AND record_kind='agent_invocation' AND record_id='execution-a'",[],|row|row.get::<_,String>(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    database.transaction_blocking(None,|tx|tx.execute("UPDATE echo_product_task_record SET payload_content_id=(SELECT payload_content_id FROM echo_product_task_record WHERE run_id='run' AND record_kind='agent_invocation' AND record_id='execution-b') WHERE run_id='run' AND record_kind='agent_invocation' AND record_id='execution-a'",[]).map(|_|()).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    assert!(
        AgentInvocationStore::read_execution(&store, "execution-a").is_err(),
        "valid canonical foreign source must not replace original execution"
    );
    let before = call_state(&database, "run", "execution-a")?;
    assert!(
        record_child_native(
            &store,
            "run",
            "execution-a",
            child_native(
                "run",
                "execution-a",
                1,
                "late original cannot repair a foreign canonical source",
                "foreign-canonical-refusal"
            )?
        )
        .is_err()
    );
    assert_eq!(call_state(&database, "run", "execution-a")?, before);
    database.transaction_blocking(None,|tx|tx.execute("UPDATE echo_product_task_record SET payload_content_id=?1 WHERE run_id='run' AND record_kind='agent_invocation' AND record_id='execution-a'",[original_reference]).map(|_|()).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
    let calls =
        AgentInvocationStore::bind(store.clone(), "run", database.product_data_generation())?;
    for (execution, outcome) in [
        ("execution-a", AgentInvocationOutcome::Completed),
        ("execution-b", AgentInvocationOutcome::Failed),
    ] {
        let original = calls
            .call(execution)?
            .ok_or_else(|| anyhow::anyhow!("original running call missing"))?;
        assert_eq!(original.invocation.status, AgentInvocationStatus::Running);
        let result = if execution == "execution-a" {
            Some(AgentInvocationResultInput {
                source_execution_id: execution.into(),
                source_event_id: event_ids.first().cloned(),
                value: serde_json::json!({"full_output":output,"sequence":u64::MAX}),
            })
        } else {
            None
        };
        calls.record_call(
            AgentInvocationInput {
                status: AgentInvocationStatus::Settled,
                outcome: Some(outcome),
                result,
                ..ordinary_input("run", execution, &format!("session-{execution}"))
            },
            original.revision,
        )?;
    }
    let settled: Vec<(String, serde_json::Value)> = expected
        .iter()
        .map(|(execution, _)| {
            Ok((
                execution.clone(),
                serde_json::to_value(
                    calls
                        .call(execution)?
                        .ok_or_else(|| anyhow::anyhow!("settled call missing"))?,
                )?,
            ))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    for body in [&native_text, &output] {
        let copies: i64 = database.read_blocking(None, |tx| {
            tx.query_row(
                "SELECT count(*) FROM echo_agent_content_blob WHERE instr(payload,?1)>0",
                [body.as_bytes()],
                |row| row.get(0),
            )
            .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        })?;
        assert_eq!(
            copies, 1,
            "native and result current facts cannot hide another body"
        );
    }
    prune(&database)?;
    drop(calls);
    drop(store);
    drop(database);
    let (database, store) = open(root.path())?;
    for (execution, original) in settled {
        assert_eq!(
            serde_json::to_value(
                AgentInvocationStore::read_execution(&store, &execution)?
                    .ok_or_else(|| anyhow::anyhow!("settled original call lost after pruning"))?
            )?,
            original
        );
    }
    let result = AgentInvocationStore::read_execution_result(&store, "execution-a")?
        .ok_or_else(|| anyhow::anyhow!("original full output missing after cold reopen"))?
        .1
        .ok_or_else(|| anyhow::anyhow!("original call result missing"))?;
    assert_eq!(
        result
            .get("full_output")
            .and_then(serde_json::Value::as_str),
        Some(output.as_str())
    );
    assert_eq!(
        result.get("sequence").and_then(serde_json::Value::as_u64),
        Some(u64::MAX)
    );
    let before = call_state(&database, "run", "execution-a")?;
    assert!(
        record_child_native(
            &store,
            "run",
            "execution-a",
            child_native(
                "run",
                "execution-a",
                1,
                "a known settled producer cannot emit a new original fact",
                "settled-producer-source"
            )?
        )
        .is_err()
    );
    assert_eq!(call_state(&database, "run", "execution-a")?, before);
    Ok(())
}

#[test]
fn unadmitted_native_source_cannot_gain_current_invocation_identity_from_observation()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (database, store) = open(root.path())?;
    admit(&store, "run")?;
    let before = owner_probe_state(&database, "run")?;
    assert!(
        record_child_native(
            &store,
            "run",
            "unadmitted-execution",
            child_native(
                "run",
                "unadmitted-execution",
                1,
                "an observation cannot create its owner",
                "unadmitted-source"
            )?
        )
        .is_err()
    );
    assert!(AgentInvocationStore::read_execution(&store, "unadmitted-execution")?.is_none());
    assert_eq!(owner_probe_state(&database, "run")?, before);
    prune(&database)?;
    drop(store);
    drop(database);
    let (database, store) = open(root.path())?;
    assert!(AgentInvocationStore::read_execution(&store, "unadmitted-execution")?.is_none());
    let before = owner_probe_state(&database, "run")?;
    assert!(
        record_child_native(
            &store,
            "run",
            "unadmitted-execution",
            child_native(
                "run",
                "unadmitted-execution",
                2,
                "cold observation cannot recreate its owner",
                "unadmitted-cold-source"
            )?
        )
        .is_err()
    );
    assert_eq!(owner_probe_state(&database, "run")?, before);
    Ok(())
}

#[test]
fn admitted_call_missing_both_current_metadata_rows_cannot_reinitialize_after_pruning()
-> anyhow::Result<()> {
    for running in [true, false] {
        let root = tempfile::tempdir()?;
        let (database, store) = open(root.path())?;
        admit(&store, "run")?;
        let calls = admit_ordinary(&store, "run", "physical-execution", running)?;
        let original = calls
            .call("physical-execution")?
            .ok_or_else(|| anyhow::anyhow!("original call missing"))?;
        prune(&database)?;
        database.transaction_blocking(None,|tx|tx.execute("DELETE FROM echo_product_task_record WHERE run_id='run' AND ((record_kind='session_active_invocation' AND record_id='session-physical-execution') OR (record_kind='agent_invocation_link' AND record_id='physical-execution'))",[]).map(|_|()).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
        let before = call_state(&database, "run", "physical-execution")?;
        assert!(calls.call("physical-execution").is_err());
        assert!(
            record_child_native(
                &store,
                "run",
                "physical-execution",
                child_native(
                    "run",
                    "physical-execution",
                    1,
                    "fresh source cannot rebuild lost admission",
                    "lost-admission-source"
                )?
            )
            .is_err()
        );
        assert!(
            calls
                .record_call(
                    ordinary_input("run", "physical-execution", "session-physical-execution"),
                    0
                )
                .is_err()
        );
        assert_eq!(call_state(&database, "run", "physical-execution")?, before);
        assert_eq!(
            original.invocation.status,
            if running {
                AgentInvocationStatus::Running
            } else {
                AgentInvocationStatus::Accepted
            }
        );
        drop(calls);
        drop(store);
        drop(database);
        let (database, store) = open(root.path())?;
        assert!(AgentInvocationStore::read_execution(&store, "physical-execution").is_err());
        assert!(
            record_child_native(
                &store,
                "run",
                "physical-execution",
                child_native(
                    "run",
                    "physical-execution",
                    2,
                    "cold source cannot rebuild lost admission",
                    "cold-lost-admission-source"
                )?
            )
            .is_err()
        );
        assert_eq!(call_state(&database, "run", "physical-execution")?, before);
        let missing:i64=database.read_blocking(None,|tx|tx.query_row("SELECT count(*) FROM echo_product_task_record WHERE run_id='run' AND ((record_kind='session_active_invocation' AND record_id='session-physical-execution') OR (record_kind='agent_invocation_link' AND record_id='physical-execution'))",[],|row|row.get(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?;
        assert_eq!(
            missing, 0,
            "refused late producer must not reinitialize either missing metadata row"
        );
    }
    Ok(())
}

#[test]
fn physical_invocation_primary_key_cannot_be_reparented_to_another_run() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (database, store) = open(root.path())?;
    admit(&store, "original-run")?;
    admit(&store, "other-run")?;
    let original = admit_ordinary(&store, "original-run", "first-physical", true)?;
    let other = admit_ordinary(&store, "other-run", "second-physical", true)?;
    let before = call_state(&database, "original-run", "first-physical")?;
    let other_before = call_state(&database, "other-run", "second-physical")?;
    assert!(
        other
            .record_call(
                ordinary_input("other-run", "first-physical", "session-second-physical"),
                0
            )
            .is_err()
    );
    assert_eq!(
        call_state(&database, "original-run", "first-physical")?,
        before
    );
    assert_eq!(
        call_state(&database, "other-run", "second-physical")?,
        other_before
    );
    assert_eq!(
        original
            .call("first-physical")?
            .ok_or_else(|| anyhow::anyhow!("original physical call lost"))?
            .owner
            .owner_run_id,
        "original-run"
    );
    Ok(())
}

fn owner_probe_state(database: &SqliteDatabase, run_id: &str) -> anyhow::Result<String> {
    Ok(database.read_blocking(None,|tx|tx.query_row("SELECT hex(revision)||quote(payload_content_id)||(SELECT payload_content_id FROM echo_product_task_record WHERE run_id=r.run_id AND record_kind='authority' AND record_id='current')||(SELECT payload_content_id FROM echo_product_task_record WHERE run_id=r.run_id AND record_kind='fold_residual' AND record_id='current')||(SELECT count(*) FROM echo_product_task_record WHERE run_id=r.run_id)||(SELECT count(*) FROM echo_product_task_operation_receipt WHERE run_id=r.run_id) FROM echo_product_task_run r WHERE run_id=?1",[run_id],|row|row.get::<_,String>(0)).map_err(|error|echo_agent::error::ReactError::Other(error.to_string())))?)
}

#[tokio::test]
async fn current_process_owner_probe_protects_a_real_driver_through_another_store_handle()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (database, first) = open(root.path())?;
    let _resources = first.test_resource_scope();
    admit_conversation(&first)?;
    let second = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "test",
    )?);
    let cancel = echo_agent::agent::CancellationToken::new();
    let admission = first.reserve_run_driver_admission("run".into(), cancel)?;
    let registration = first.register_observed_run_driver::<()>(
        admission,
        first.lease_active_workspace_generation()?,
    )?;
    let (entered, saw_driver) = tokio::sync::oneshot::channel();
    let (release, hold) = tokio::sync::oneshot::channel();
    let original = first.clone();
    let settled = registration.start(move |owner| async move {
        let _original_owner = owner;
        let _ = entered.send(());
        hold.await.map_err(|_| {
            store::RunDriverFailure::from("held original driver lost release".to_string())
        })?;
        let terminal = receipt(Some("original owner physically finished".into()))
            .map_err(|error| store::RunDriverFailure::from(error.to_string()))?;
        turn_lifecycle::persist_run_turn_terminal(
            &executor::TaskRuntimeOperation::new(original),
            "run",
            &terminal,
        )
        .await
        .map_err(store::RunDriverFailure::from)?;
        Ok::<_, store::RunDriverFailure>(())
    });
    saw_driver.await?;
    assert!(first.is_run_active("run"));
    assert!(
        !second.is_run_active("run"),
        "the old bool is deliberately handle-local"
    );
    let before = owner_probe_state(&database, "run")?;
    assert!(first.has_current_process_unsettled_owner("run")?);
    assert!(
        second.has_current_process_unsettled_owner("run")?,
        "same current intent must protect the original driver even through another Store"
    );
    assert_eq!(
        owner_probe_state(&database, "run")?,
        before,
        "liveness protection must not ACK or change intent/head"
    );
    release
        .send(())
        .map_err(|_| anyhow::anyhow!("original driver release disappeared"))?;
    settled.await??;
    first.wait_for_run_driver_idle("run").await;
    assert!(!first.has_current_process_unsettled_owner("run")?);
    assert!(!second.has_current_process_unsettled_owner("run")?);
    Ok(())
}

#[test]
fn current_process_owner_probe_rejects_unknown_or_damaged_source_and_keeps_namespaces()
-> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let (database, store) = open(root.path())?;
    assert!(
        store
            .has_current_process_unsettled_owner("missing")
            .is_err()
    );
    let current = store.repository.owner_process_epoch()?;
    let previous = uuid::Uuid::new_v4().to_string();
    assert_ne!(current, previous);
    for (run, epoch, workspace, expect_error, expected) in [
        ("foreign", Some(previous.as_str()), "test", false, false),
        ("same-unacked", Some(current), "test", false, true),
        ("missing-epoch", None, "test", true, false),
        (
            "invalid-epoch",
            Some("not-a-process-epoch"),
            "test",
            true,
            false,
        ),
        (
            "wrong-namespace",
            Some(current),
            "other-workspace",
            true,
            false,
        ),
    ] {
        store.create_run(
            run,
            "test",
            "conversation",
            "message",
            DomainProfile::General,
            "owner probe",
            "task",
            AttendedMode::Attended,
        )?;
        store.repository.append_event_line_with_receipt(run,None,RuntimeEventKind::RecoveryBlocked,serde_json::json!({"physical_owner_intent":{"run_id":run,"owner_id":format!("original-{run}"),"execution_id":null,"workspace_id":workspace,"process_epoch":epoch,"physical_terminal_observed":run=="same-unacked"}}))?;
        let before = owner_probe_state(&database, run)?;
        let result = store.has_current_process_unsettled_owner(run);
        if expect_error {
            assert!(
                result.is_err(),
                "unknown/damaged owner must not look absent: {run}"
            );
        } else {
            assert_eq!(result?, expected);
        }
        assert_eq!(
            owner_probe_state(&database, run)?,
            before,
            "owner query must not retire a fence: {run}"
        );
    }
    store.create_run(
        "damaged",
        "test",
        "conversation",
        "message",
        DomainProfile::General,
        "damaged original intent",
        "task",
        AttendedMode::Attended,
    )?;
    store.repository.append_event_line_with_receipt("damaged",None,RuntimeEventKind::RecoveryBlocked,serde_json::json!({"physical_owner_intent":{"run_id":"damaged","owner_id":"","workspace_id":"test","process_epoch":current}}))?;
    assert!(
        store
            .has_current_process_unsettled_owner("damaged")
            .is_err()
    );
    let other = TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), "other-workspace")?;
    assert!(
        other
            .has_current_process_unsettled_owner("foreign")
            .is_err(),
        "another logical namespace cannot inspect this run"
    );
    store.create_run(
        "quiet",
        "test",
        "conversation",
        "message",
        DomainProfile::General,
        "no owner",
        "task",
        AttendedMode::Attended,
    )?;
    assert!(!store.has_current_process_unsettled_owner("quiet")?);
    Ok(())
}

#[tokio::test]
async fn shutdown_cancelled_or_failed_direct_turn_keeps_receipt_and_boot_pause()
-> anyhow::Result<()> {
    for failed in [false, true] {
        let root = tempfile::tempdir()?;
        let (database, store) = open(root.path())?;
        admit(&store, "run")?;
        assert_no_graph(&database)?;
        store
            .begin_run_driver_shutdown()
            .map_err(anyhow::Error::msg)?;
        assert!(!store.is_run_driver_admission_open());
        let mut terminal = if failed {
            TurnReceipt::failed(
                "turn",
                echo_agent::error::AgentFailure::message(
                    "original_nonretry_failure",
                    "original direct task failed",
                ),
            )?
        } else {
            TurnReceipt::cancelled("turn")?
        };
        // Partial/empty result presence remains original data even when the
        // finite turn cannot supply Task/Goal completion during shutdown.
        terminal.final_answer = if failed {
            Some("original partial failed answer".into())
        } else {
            Some(String::new())
        };
        let blocking = executor::TaskRuntimeOperation::new(store.clone());
        let persisted = turn_lifecycle::persist_run_turn_terminal(&blocking, "run", &terminal)
            .await
            .map_err(anyhow::Error::msg)?;
        assert_eq!(
            store
                .get_run("run")?
                .ok_or_else(|| anyhow::anyhow!("run missing"))?
                .status,
            TaskRunStatus::Running,
            "closed driver admission must win before a direct Cancelled/Failed Goal transition"
        );
        let result = store
            .direct_run_result("run")?
            .ok_or_else(|| anyhow::anyhow!("original direct result missing"))?;
        assert_eq!(
            result.status,
            if failed {
                RunTurnStatus::Failed
            } else {
                RunTurnStatus::Cancelled
            }
        );
        assert_eq!(result.final_answer, terminal.final_answer);
        let decision = turn_lifecycle::decide_after_persisted_run_turn(
            &blocking, &store, "run", &terminal, persisted, None,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        assert_eq!(decision, turn_lifecycle::RunTurnDecision::Stop);
        let state = store
            .get_run_state("run")?
            .ok_or_else(|| anyhow::anyhow!("paused state missing"))?;
        assert_eq!(state.run.status, TaskRunStatus::Paused);
        assert_eq!(
            state
                .continuation
                .and_then(|continuation| continuation.pause)
                .map(|pause| pause.reason),
            Some(RunPauseReason::BootRecovery)
        );
        assert_no_graph(&database)?;
        let event = store
            .repository
            .current_direct_result("run", "turn")?
            .ok_or_else(|| anyhow::anyhow!("original terminal fact missing"))?;
        if failed {
            assert_eq!(
                event
                    .payload
                    .pointer("/agent_failure/code")
                    .and_then(serde_json::Value::as_str),
                Some("original_nonretry_failure")
            );
        }
        prune(&database)?;
        let before = owner_probe_state(&database, "run")?;
        drop(blocking);
        drop(store);
        drop(database);
        let (database, store) = open(root.path())?;
        assert_no_graph(&database)?;
        assert_eq!(
            store
                .get_run("run")?
                .ok_or_else(|| anyhow::anyhow!("cold paused state missing"))?
                .status,
            TaskRunStatus::Paused
        );
        assert_eq!(
            store
                .direct_run_result("run")?
                .ok_or_else(|| anyhow::anyhow!("cold original result missing"))?,
            result
        );
        assert_eq!(store.recover_incomplete()?, 0);
        assert_no_graph(&database)?;
        assert_eq!(
            owner_probe_state(&database, "run")?,
            before,
            "completed finite turn must not be replayed by cold recovery"
        );
    }
    Ok(())
}

#[tokio::test]
async fn open_cancel_or_failure_stays_terminal_and_completed_run_survives_shutdown()
-> anyhow::Result<()> {
    for failed in [false, true] {
        let root = tempfile::tempdir()?;
        let (database, store) = open(root.path())?;
        admit(&store, "run")?;
        assert_no_graph(&database)?;
        assert!(store.is_run_driver_admission_open());
        let terminal = if failed {
            TurnReceipt::failed(
                "turn",
                echo_agent::error::AgentFailure::message(
                    "original_failure",
                    "original failed turn",
                ),
            )?
        } else {
            TurnReceipt::cancelled("turn")?
        };
        let expected = if failed {
            TaskRunStatus::Failed
        } else {
            TaskRunStatus::Cancelled
        };
        turn_lifecycle::finalize_run_turn(
            &executor::TaskRuntimeOperation::new(store.clone()),
            &store,
            "run",
            &terminal,
            None,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        assert_eq!(
            store
                .get_run("run")?
                .ok_or_else(|| anyhow::anyhow!("terminal run missing"))?
                .status,
            expected
        );
        let result = store
            .direct_run_result("run")?
            .ok_or_else(|| anyhow::anyhow!("terminal result missing"))?;
        prune(&database)?;
        drop(store);
        drop(database);
        let (database, store) = open(root.path())?;
        assert_no_graph(&database)?;
        assert_eq!(
            store
                .get_run("run")?
                .ok_or_else(|| anyhow::anyhow!("cold run missing"))?
                .status,
            expected
        );
        assert_eq!(
            store
                .direct_run_result("run")?
                .ok_or_else(|| anyhow::anyhow!("cold result missing"))?,
            result
        );
    }
    let root = tempfile::tempdir()?;
    let (database, store) = open(root.path())?;
    admit(&store, "run")?;
    assert_no_graph(&database)?;
    let terminal = receipt(Some("already committed original completion".into()))?;
    let blocking = executor::TaskRuntimeOperation::new(store.clone());
    let persisted = turn_lifecycle::persist_run_turn_terminal(&blocking, "run", &terminal)
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(
        store
            .get_run("run")?
            .ok_or_else(|| anyhow::anyhow!("completed run missing"))?
            .status,
        TaskRunStatus::Completed
    );
    store
        .begin_run_driver_shutdown()
        .map_err(anyhow::Error::msg)?;
    turn_lifecycle::decide_after_persisted_run_turn(
        &blocking, &store, "run", &terminal, persisted, None,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    assert_eq!(
        store
            .get_run("run")?
            .ok_or_else(|| anyhow::anyhow!("completed run lost"))?
            .status,
        TaskRunStatus::Completed,
        "shutdown cannot rewrite an already committed completion"
    );
    Ok(())
}
