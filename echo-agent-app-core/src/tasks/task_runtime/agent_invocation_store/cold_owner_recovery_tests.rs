use super::super::{AttendedMode, DomainProfile, RuntimeEventKind};
use super::*;
use echo_agent::sqlite::{DatabaseKind, SqliteDatabase};

const SELECTOR: &str = "tasks::task_runtime::agent_invocation_store::cold_owner_recovery_tests::cold_process_recovery_preserves_real_epochs_and_blocks_unknown_reexecution";
const CHILD_ROLE: &str = "ECHO_CALL_OWNER_RECOVERY_TEST_ROLE";
const CHILD_ROOT: &str = "ECHO_CALL_OWNER_RECOVERY_TEST_ROOT";
const CHILD_NONCE: &str = "ECHO_CALL_OWNER_RECOVERY_TEST_NONCE";
const GENERATION: &str = "real-process-invocation-generation";

fn call(execution: &str, session: &str, status: AgentInvocationStatus) -> AgentInvocationInput {
    AgentInvocationInput {
        execution_id: execution.into(),
        session_id: session.into(),
        parent_run_id: "owner".into(),
        parent_execution_id: Some(format!("parent-{execution}")),
        turn_id: format!("turn-{execution}"),
        status,
        outcome: None,
        result: None,
    }
}
fn create_owner(runtime: &TaskRuntimeStore) -> Result<()> {
    runtime.create_run(
        "owner",
        "scope",
        "parent-conversation",
        "message",
        DomainProfile::General,
        "original recovery work",
        "chat",
        AttendedMode::Attended,
    )?;
    Ok(())
}
fn register(store: &AgentInvocationStore, session: &str) -> Result<()> {
    store.register_session(AgentSessionInput {
        session_id: session.into(),
        agent_id: format!("agent-{session}"),
        agent_role: "researcher".into(),
        conversation_id: format!("conversation-{session}"),
    })?;
    Ok(())
}

#[test]
fn live_epoch_same_process_handles_do_not_retire_active_calls_and_parent_links_are_exact()
-> Result<()> {
    let database =
        SqliteDatabase::open_in_memory_core(DatabaseKind::Workspace, GENERATION, Some("scope"))?;
    let first = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database.clone(),
        "scope",
    )?);
    create_owner(&first)?;
    first.create_run(
        "later-parent",
        "scope",
        "later-conversation",
        "later-message",
        DomainProfile::General,
        "later explicit work",
        "chat",
        AttendedMode::Attended,
    )?;
    let store = AgentInvocationStore::bind(first.clone(), "owner", GENERATION)?;
    register(&store, "first-session")?;
    store.record_call(
        call("live", "first-session", AgentInvocationStatus::Accepted),
        0,
    )?;
    store.record_call(
        call("live", "first-session", AgentInvocationStatus::Running),
        1,
    )?;
    let epoch = first.owner_process_epoch()?.to_string();
    let second = TaskRuntimeStore::open_for_workspace_sqlite(database, "scope")?;
    assert_eq!(second.owner_process_epoch()?, epoch);
    assert_eq!(AgentInvocationStore::recover_interrupted_calls(&second)?, 0);
    let active = AgentInvocationStore::read_execution(&second, "live")?
        .ok_or_else(|| anyhow::anyhow!("live original call missing"))?;
    assert_eq!(active.invocation.status, AgentInvocationStatus::Running);
    assert_eq!(active.invocation.producer_epoch, epoch);
    assert_eq!(
        AgentInvocationStore::read_parent_page(&second, "owner", None, 1)?
            .items
            .len(),
        1
    );
    assert!(
        AgentInvocationStore::read_parent_page(&second, "later-parent", None, 1)?
            .items
            .is_empty()
    );
    store.record_call(
        AgentInvocationInput {
            outcome: Some(AgentInvocationOutcome::Failed),
            status: AgentInvocationStatus::Settled,
            ..call("live", "first-session", AgentInvocationStatus::Accepted)
        },
        2,
    )?;
    let continued = AgentInvocationInput {
        parent_run_id: "later-parent".into(),
        ..call(
            "continued",
            "first-session",
            AgentInvocationStatus::Accepted,
        )
    };
    store.record_call(continued, 0)?;
    let parent = AgentInvocationStore::read_parent_page(&second, "later-parent", None, 1)?;
    assert_eq!(
        parent
            .items
            .first()
            .map(|call| call.owner.owner_run_id.as_str()),
        Some("owner")
    );
    assert_eq!(
        parent
            .items
            .first()
            .map(|call| call.invocation.parent_run_id.as_str()),
        Some("later-parent")
    );
    assert_eq!(AgentInvocationStore::recover_interrupted_calls(&second)?, 0);
    Ok(())
}

fn child(root: &std::path::Path, role: &str, nonce: &str) -> Result<()> {
    let root = root.canonicalize()?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("invocation.json"))?)?;
    ensure!(
        manifest.get("selector").and_then(serde_json::Value::as_str) == Some(SELECTOR)
            && manifest.get("nonce").and_then(serde_json::Value::as_str) == Some(nonce),
        "independent process has no original test invocation proof"
    );
    let parent_pid = manifest
        .get("parent_pid")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("original parent identity missing"))?;
    ensure!(
        parent_pid != u64::from(std::process::id()),
        "cold probe must be an independent process"
    );
    let database =
        SqliteDatabase::open_workspace_core(root.join("state.sqlite"), GENERATION, "scope")?;
    let runtime = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
        database, "scope",
    )?);
    if role == "seed" {
        create_owner(&runtime)?;
        let store = AgentInvocationStore::bind(runtime.clone(), "owner", GENERATION)?;
        for (session, status) in [
            ("accepted", AgentInvocationStatus::Accepted),
            ("running", AgentInvocationStatus::Running),
            ("paused", AgentInvocationStatus::Paused),
        ] {
            register(&store, session)?;
            store.record_call(call(session, session, AgentInvocationStatus::Accepted), 0)?;
            if status != AgentInvocationStatus::Accepted {
                store.record_call(call(session, session, AgentInvocationStatus::Running), 1)?;
            }
            if status == AgentInvocationStatus::Paused {
                store.record_call(call(session, session, AgentInvocationStatus::Paused), 2)?;
            }
        }
        register(&store, "unknown")?;
        store.record_call(
            call("unknown-effect", "unknown", AgentInvocationStatus::Accepted),
            0,
        )?;
        store.record_call(
            call("unknown-effect", "unknown", AgentInvocationStatus::Running),
            1,
        )?;
        store.record_call(
            AgentInvocationInput {
                outcome: Some(AgentInvocationOutcome::Unknown),
                status: AgentInvocationStatus::Settled,
                ..call("unknown-effect", "unknown", AgentInvocationStatus::Accepted)
            },
            2,
        )?;
        // 模拟原后台调用所引用的父Run已经结束；仍经原领域事件与事务，不写假SQL行。
        runtime.repository.append_event_batch(
            "owner",
            vec![
                super::super::business_tables::records::RuntimeJournalEvent::for_append(
                    "owner",
                    None,
                    RuntimeEventKind::RunStatusChanged,
                    serde_json::json!({"from":"pending","to":"running"}),
                ),
                super::super::business_tables::records::RuntimeJournalEvent::for_append(
                    "owner",
                    None,
                    RuntimeEventKind::RunStatusChanged,
                    serde_json::json!({"from":"running","to":"completed"}),
                ),
            ],
        )?;
        let report = serde_json::json!({"role":role,"nonce":nonce,"pid":std::process::id(),"producer_epoch":runtime.owner_process_epoch()?,"parent_run_status":runtime.get_run("owner")?.map(|run|run.status),"calls":AgentInvocationStore::read_page(&runtime,"owner",None,256)?});
        std::fs::write(root.join("seed.json"), serde_json::to_vec(&report)?)?;
        println!("cold-owner-seed={report}");
    } else if role == "recover" {
        let seed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("seed.json"))?)?;
        let old_epoch = seed
            .get("producer_epoch")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("original producer epoch missing"))?;
        let epoch = runtime.owner_process_epoch()?;
        ensure!(
            epoch != old_epoch,
            "cold process must obtain a new original producer epoch"
        );
        assert_eq!(
            runtime.get_run("owner")?.map(|run| run.status),
            Some(super::super::types::TaskRunStatus::Completed)
        );
        for (execution, status) in [
            ("accepted", AgentInvocationStatus::Accepted),
            ("running", AgentInvocationStatus::Running),
            ("paused", AgentInvocationStatus::Paused),
        ] {
            let original = AgentInvocationStore::read_execution(&runtime, execution)?
                .ok_or_else(|| anyhow::anyhow!("original call missing before explicit recovery"))?;
            assert_eq!(
                original.invocation.status, status,
                "readonly construction must not retire another producer"
            );
            assert_eq!(original.invocation.producer_epoch, old_epoch);
        }
        let recovered_parent_runs = runtime.recover_incomplete()?;
        assert_eq!(
            recovered_parent_runs, 0,
            "completed parent Run must not be re-executed during call recovery"
        );
        let mut recovered_calls = 0_usize;
        let store = AgentInvocationStore::bind(runtime.clone(), "owner", GENERATION)?;
        runtime.create_run(
            "new-parent",
            "scope",
            "parent-conversation",
            "new-message",
            DomainProfile::General,
            "continue from saved results",
            "chat",
            AttendedMode::Attended,
        )?;
        runtime.transition_run("new-parent", super::super::types::TaskRunStatus::Running)?;
        for execution in ["accepted", "running", "paused"] {
            let recovered = store
                .call(execution)?
                .ok_or_else(|| anyhow::anyhow!("recovered original call missing"))?;
            assert_eq!(
                recovered.invocation.producer_epoch, old_epoch,
                "recovery cannot re-sign the old producer"
            );
            assert_eq!(recovered.invocation.status, AgentInvocationStatus::Settled);
            assert_eq!(
                recovered.invocation.outcome,
                Some(AgentInvocationOutcome::Interrupted)
            );
            recovered_calls += 1;
            assert!(
                recovered.invocation.result.is_none(),
                "recovery cannot invent a result"
            );
            // The original execution cannot be replayed, but an explicit
            // later invocation may reuse the saved session with a fresh ID.
            assert!(
                store
                    .record_call(
                        call(execution, execution, AgentInvocationStatus::Accepted),
                        0
                    )
                    .is_err()
            );
            let mut new_input = call(
                &format!("new-{execution}"),
                execution,
                AgentInvocationStatus::Accepted,
            );
            new_input.parent_run_id = "new-parent".into();
            let new = store.record_call(new_input, 0)?;
            assert_eq!(new.invocation.producer_epoch, epoch);
            assert_ne!(
                new.invocation.execution_id,
                recovered.invocation.execution_id
            );
            assert_eq!(new.invocation.session_id, recovered.invocation.session_id);
            assert_eq!(
                store.call(execution)?.map(|call| call.invocation.outcome),
                Some(Some(AgentInvocationOutcome::Interrupted))
            );
        }
        let unknown_store = AgentInvocationStore::bind(runtime.clone(), "owner", GENERATION)?;
        let unknown = unknown_store
            .call("unknown-effect")?
            .ok_or_else(|| anyhow::anyhow!("unknown effect record disappeared"))?;
        assert_eq!(unknown.invocation.status, AgentInvocationStatus::Settled);
        assert_eq!(
            unknown.invocation.outcome,
            Some(AgentInvocationOutcome::Unknown)
        );
        assert!(unknown.invocation.result.is_none());
        assert!(
            unknown_store
                .record_call(
                    call("unknown-effect", "unknown", AgentInvocationStatus::Accepted),
                    0
                )
                .is_err(),
            "unknown execution ID cannot be replayed"
        );
        let mut continued_input = call(
            "new-after-unknown",
            "unknown",
            AgentInvocationStatus::Accepted,
        );
        continued_input.parent_run_id = "new-parent".into();
        let continued = unknown_store.record_call(continued_input, 0)?;
        assert_ne!(
            continued.invocation.execution_id,
            unknown.invocation.execution_id
        );
        assert_eq!(
            continued.invocation.session_id,
            unknown.invocation.session_id
        );
        assert_eq!(
            unknown_store
                .call("unknown-effect")?
                .map(|call| call.invocation.outcome),
            Some(Some(AgentInvocationOutcome::Unknown))
        );
        assert_eq!(
            AgentInvocationStore::recover_interrupted_calls(&runtime)?,
            0
        );
        assert_eq!(recovered_calls, 3);
        let report = serde_json::json!({"role":role,"nonce":nonce,"pid":std::process::id(),"producer_epoch":epoch,"original_epoch":old_epoch,"parent_run_status":runtime.get_run("owner")?.map(|run|run.status),"recovered":recovered_calls,"recovered_parent_runs":recovered_parent_runs,"calls":AgentInvocationStore::read_page(&runtime,"owner",None,256)?});
        std::fs::write(root.join("recover.json"), serde_json::to_vec(&report)?)?;
        println!("cold-owner-recovery={report}");
    } else {
        bail!("unsupported independent process recovery role");
    }
    Ok(())
}

#[test]
fn cold_process_recovery_preserves_real_epochs_and_blocks_unknown_reexecution() -> Result<()> {
    if let Ok(role) = std::env::var(CHILD_ROLE) {
        let root = std::path::PathBuf::from(std::env::var(CHILD_ROOT)?);
        return child(&root, &role, &std::env::var(CHILD_NONCE)?);
    }
    let root = tempfile::Builder::new()
        .prefix("echo-call-epoch-proof-")
        .tempdir()?;
    let nonce = uuid::Uuid::new_v4().to_string();
    std::fs::write(
        root.path().join("invocation.json"),
        serde_json::to_vec(
            &serde_json::json!({"parent_pid":std::process::id(),"selector":SELECTOR,"nonce":nonce}),
        )?,
    )?;
    let program = std::env::current_exe()?;
    for role in ["seed", "recover"] {
        let output = std::process::Command::new(&program)
            .arg(SELECTOR)
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_ROLE, role)
            .env(CHILD_ROOT, root.path())
            .env(CHILD_NONCE, &nonce)
            .output()?;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;
        println!(
            "cold-owner-child-role={role} exit={}\n{stdout}\n{stderr}",
            output.status
        );
        ensure!(
            output.status.success(),
            "independent recovery child {role} failed: {}",
            output.status
        );
        ensure!(
            stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "independent recovery child must run exactly the original nonzero selector"
        );
    }
    let seed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join("seed.json"))?)?;
    let recovered: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join("recover.json"))?)?;
    assert_eq!(seed.get("nonce"), Some(&serde_json::json!(nonce)));
    assert_eq!(recovered.get("nonce"), seed.get("nonce"));
    assert_ne!(seed.get("pid"), recovered.get("pid"));
    assert_ne!(seed.get("producer_epoch"), recovered.get("producer_epoch"));
    assert_eq!(recovered.get("original_epoch"), seed.get("producer_epoch"));
    assert_eq!(
        recovered
            .get("recovered")
            .and_then(serde_json::Value::as_u64),
        Some(3)
    );
    Ok(())
}
