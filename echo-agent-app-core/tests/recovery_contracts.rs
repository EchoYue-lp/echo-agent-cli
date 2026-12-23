//! 失主、孤儿命令和真实工具回执的恢复合同。
#[path = "support/runtime_fixture.rs"]
mod runtime_fixture;
use echo_agent::agent::ToolInvocation;
use echo_agent::tools::ToolResult;
use echo_agent_app_core::api::{
    tasks::task_runtime::{
        AttendedMode, BackgroundCellPhase, BackgroundCellTerminalCause, DomainProfile,
        RunTurnOrigin, RunTurnStatus, TaskRunExecutionProfile, TaskRunResumeIdentity,
        TaskRunStatus, TurnVisibility, store::RunTurnCompletion,
    },
    tool_execution::{ToolExecutionOwner, ToolExecutionRepository, ToolExecutionStatus},
};
use runtime_fixture::{RuntimeRoot, fresh};

#[test]
fn boot_recovery_settles_planless_conversation_turn_without_deadlock() -> Result<(), String> {
    let store = std::sync::Arc::new(fresh().map_err(|error| error.to_string())?);
    store
        .create_run_with_profile(
            "taskrun:conversation-before-restart",
            &store.active_workspace_id(),
            "conversation-before-restart",
            "conversation-before-restart",
            DomainProfile::General,
            "answer the user",
            "agent_task_plan",
            AttendedMode::Attended,
            TaskRunExecutionProfile::conversation_turn(),
        )
        .map_err(|error| error.to_string())?;
    store
        .configure_run_continuation(
            "taskrun:conversation-before-restart",
            true,
            false,
            None,
            None,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run(
            "taskrun:conversation-before-restart",
            TaskRunStatus::Running,
        )
        .map_err(|error| error.to_string())?;
    store
        .claim_run_turn(
            "taskrun:conversation-before-restart",
            "conversation-before-restart",
            RunTurnOrigin::User,
            TurnVisibility::Visible,
        )
        .map_err(|error| error.to_string())?;
    store
        .record_background_cell_started(
            "taskrun:conversation-before-restart",
            "conversation-cell",
            "long-running command",
            "command-hash",
            Some("conversation-before-restart"),
            None,
            Some("conversation-call"),
        )
        .map_err(|error| error.to_string())?;

    let recovery_store = store.clone();
    let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
    let recovery = std::thread::spawn(move || {
        let _sent = result_tx.send(recovery_store.recover_incomplete());
    });
    let recovered = result_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .map_err(|error| format!("planless conversation recovery did not settle: {error}"))?
        .map_err(|error| error.to_string())?;
    recovery
        .join()
        .map_err(|_| "recovery thread failed".to_string())?;
    assert_eq!(recovered, 1);
    let snapshot = store
        .get_run_state("taskrun:conversation-before-restart")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "recovered conversation run disappeared".to_string())?;
    assert_eq!(snapshot.run.status, TaskRunStatus::Interrupted);
    assert!(
        snapshot
            .continuation
            .as_ref()
            .is_some_and(|continuation| continuation.active_turn.is_none())
    );
    let cell = snapshot
        .background_cells
        .first()
        .ok_or_else(|| "recovered conversation cell disappeared".to_string())?;
    assert_eq!(cell.phase, BackgroundCellPhase::Failed);
    assert_eq!(
        cell.terminal_cause,
        Some(BackgroundCellTerminalCause::Interrupted)
    );
    Ok(())
}

#[test]
fn cold_ownerless_run_is_interrupted_and_requires_new_run() -> Result<(), String> {
    let directory = RuntimeRoot::new().map_err(|error| error.to_string())?;
    let store = directory.open().map_err(|error| error.to_string())?;
    store
        .create_run_with_profile(
            "direct-run-before-restart",
            &store.active_workspace_id(),
            "background:direct-before-restart",
            "",
            DomainProfile::General,
            "complete direct read-only work",
            "agent_autonomous",
            AttendedMode::Unattended,
            TaskRunExecutionProfile::long_running(),
        )
        .map_err(|error| error.to_string())?;
    store
        .configure_run_continuation("direct-run-before-restart", true, true, None, None)
        .map_err(|error| error.to_string())?;
    store
        .transition_run("direct-run-before-restart", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;

    drop(store);
    let store = directory.open().map_err(|error| error.to_string())?;
    let recovery_store = store.clone();
    let (result_tx, result_rx) = std::sync::mpsc::sync_channel(1);
    let recovery = std::thread::spawn(move || {
        let _sent = result_tx.send(recovery_store.recover_incomplete());
    });
    let recovered = result_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .map_err(|error| format!("planless orchestrated recovery did not settle: {error}"))?
        .map_err(|error| error.to_string())?;
    recovery
        .join()
        .map_err(|_| "recovery thread failed".to_string())?;
    assert_eq!(recovered, 1);
    let snapshot = store
        .get_run_state("direct-run-before-restart")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "recovered orchestrated run disappeared".to_string())?;
    assert_eq!(snapshot.run.status, TaskRunStatus::Interrupted);
    let identity = TaskRunResumeIdentity::capture(&snapshot);
    assert!(store.resume_task_run_expected(&identity).is_err());
    assert!(
        store
            .resume_and_claim_run_turn_expected(
                &identity,
                "unexpected-turn",
                RunTurnOrigin::Resume,
                TurnVisibility::Visible,
            )
            .is_err()
    );
    assert_eq!(
        store
            .get_run_state("direct-run-before-restart")
            .map_err(|error| error.to_string())?
            .as_ref()
            .map(TaskRunResumeIdentity::capture),
        Some(identity)
    );
    assert_eq!(
        store
            .recover_incomplete()
            .map_err(|error| error.to_string())?,
        0
    );
    let next = store
        .create_run_with_profile(
            "direct-run-after-restart",
            &store.active_workspace_id(),
            "background:direct-before-restart",
            "",
            DomainProfile::General,
            "continue using the original evidence",
            "agent_autonomous",
            AttendedMode::Unattended,
            TaskRunExecutionProfile::long_running(),
        )
        .map_err(|error| error.to_string())?;
    assert_ne!(next.run_id, snapshot.run.run_id);
    assert_eq!(next.status, TaskRunStatus::Pending);
    assert_eq!(
        store
            .get_run(&snapshot.run.run_id)
            .map_err(|error| error.to_string())?
            .map(|run| run.status),
        Some(TaskRunStatus::Interrupted)
    );
    Ok(())
}

#[test]
fn boot_recovery_rejects_finished_metadata_without_original_result() -> Result<(), String> {
    let store = fresh().map_err(|error| error.to_string())?;
    store
        .create_run_with_profile(
            "taskrun:finished-before-settlement",
            &store.active_workspace_id(),
            "finished-before-settlement",
            "finished-before-settlement",
            DomainProfile::General,
            "answer the user",
            "agent_task_plan",
            AttendedMode::Attended,
            TaskRunExecutionProfile::conversation_turn(),
        )
        .map_err(|error| error.to_string())?;
    store
        .configure_run_continuation(
            "taskrun:finished-before-settlement",
            true,
            false,
            None,
            None,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run("taskrun:finished-before-settlement", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    store
        .claim_run_turn(
            "taskrun:finished-before-settlement",
            "finished-before-settlement",
            RunTurnOrigin::User,
            TurnVisibility::Visible,
        )
        .map_err(|error| error.to_string())?;
    store
        .finish_run_turn(
            "taskrun:finished-before-settlement",
            RunTurnCompletion {
                turn_id: "finished-before-settlement",
                status: RunTurnStatus::Ended,
                elapsed_seconds: 1,
                final_message_id: Some("answer-1"),
                error_fingerprint: None,
            },
        )
        .map_err(|error| error.to_string())?;

    assert_eq!(
        store
            .recover_incomplete()
            .map_err(|error| error.to_string())?,
        1
    );
    let snapshot = store
        .get_run_state("taskrun:finished-before-settlement")
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "settlement-debt run disappeared".to_string())?;
    assert_eq!(snapshot.run.status, TaskRunStatus::Interrupted);
    assert!(
        snapshot
            .continuation
            .is_some_and(|continuation| continuation.active_turn.is_none())
    );
    assert!(
        store
            .direct_run_result("taskrun:finished-before-settlement")
            .map_err(|error| error.to_string())?
            .is_none(),
        "RunTurn结束元数据不能补造原Driver结果"
    );
    assert!(
        store
            .transition_run(
                "taskrun:finished-before-settlement",
                TaskRunStatus::Completed
            )
            .is_err(),
        "恢复不得绕过真实结果门禁"
    );
    Ok(())
}

#[test]
fn restart_marks_running_execution_interrupted_and_terminal_replay_corrects_it()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let owner = ToolExecutionOwner::Chat {
        message_id: "message-1".into(),
    };
    let detail_ref = {
        let repository = ToolExecutionRepository::open(temp.path())?;
        repository
            .project_start(
                "workspace-1",
                owner.clone(),
                Some("conversation-1"),
                Some("run-1"),
                "call-1",
                &ToolInvocation {
                    requested_name: "shell".into(),
                    requested_args: serde_json::json!({"command":"true"}),
                    name: "shell".into(),
                    args: serde_json::json!({"command":"true"}),
                    rewrites: Vec::new(),
                },
            )?
            .summary
            .detail_ref
    };
    let reopened = ToolExecutionRepository::open(temp.path())?;
    assert_eq!(
        reopened.detail_manifest("workspace-1", &detail_ref)?.status,
        ToolExecutionStatus::Interrupted
    );
    let result = ToolResult::success("done");
    let corrected = reopened.project_finish("workspace-1", &owner, "call-1", &result)?;
    assert_eq!(corrected.summary.status, ToolExecutionStatus::Succeeded);
    assert_eq!(corrected.summary.detail_ref, detail_ref);
    Ok(())
}

#[cfg(feature = "channels")]
mod notification {
    use super::*;
    use echo_agent::{channels::weixin::WeixinSendOutcome, delivery::DeliveryOutcome};
    use echo_agent_app_core::api::tasks::task_runtime::{
        OccurrenceIdentity, OccurrenceRunRequest, RuntimeEventKind,
        weixin_delivery::{WeixinCronDelivery, WeixinDeliveryTarget},
    };
    use futures::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        sync::Notify,
        time::{Duration, timeout},
    };

    // 仅模拟外部发送者。接纳、领取、效果开始、重开和结算都走生产 SQLite。
    struct Sender {
        drop_receipt: bool,
        calls: AtomicUsize,
        entered: Notify,
        target: WeixinDeliveryTarget,
    }

    impl WeixinCronDelivery for Sender {
        fn freeze_target<'a>(
            &'a self,
            _invocation: &'a echo_agent::scheduler::SchedulerInvocation,
            _workspace_id: &'a str,
        ) -> BoxFuture<'a, Result<Option<WeixinDeliveryTarget>, String>> {
            Box::pin(async { Err("unexpected request to replace the original destination".into()) })
        }

        fn send<'a>(
            &'a self,
            target: &'a WeixinDeliveryTarget,
            message_id: &'a str,
            text: &'a str,
        ) -> BoxFuture<'a, Result<WeixinSendOutcome, String>> {
            Box::pin(async move {
                assert_eq!(target, &self.target);
                assert!(text.contains("定时任务执行失败"));
                assert!(!message_id.is_empty());
                assert_eq!(
                    self.calls.fetch_add(1, Ordering::SeqCst),
                    0,
                    "a second external effect was attempted"
                );
                self.entered.notify_one();
                if self.drop_receipt {
                    std::future::pending().await
                } else {
                    Ok(WeixinSendOutcome::Accepted {
                        client_id: message_id.into(),
                        message_id: Some("local-receipt".into()),
                    })
                }
            })
        }
    }

    #[tokio::test]
    async fn failed_notification_preserves_started_and_completed_attempts_across_reopen()
    -> anyhow::Result<()> {
        for drop_receipt in [true, false] {
            let directory = RuntimeRoot::new()?;
            let request = OccurrenceRunRequest {
                identity: OccurrenceIdentity {
                    workspace_id: "test".into(),
                    occurrence_id: "slot".into(),
                    scheduler_task_id: "daily".into(),
                    scheduled_at: chrono::Utc::now(),
                },
                conversation_id: "scheduled-conversation".into(),
                root_message_id: String::new(),
                domain_profile: DomainProfile::General,
                goal: "collect a report".into(),
                route: "cron".into(),
                attended_mode: AttendedMode::Unattended,
                execution_profile: TaskRunExecutionProfile::long_running(),
            };
            let run = request.run_id();
            let sender = Sender {
                drop_receipt,
                calls: AtomicUsize::new(0),
                entered: Notify::new(),
                target: WeixinDeliveryTarget {
                    source_im: None,
                    wecom: None,
                    account_id: "test-account".into(),
                    credential_generation: "test-generation".into(),
                    peer_id: "test-peer".into(),
                    context_ref: "test-reference".into(),
                    workspace_id: "test".into(),
                    channel_conversation: "test-route".into(),
                    definition_id: "test-definition".into(),
                },
            };
            {
                let owner = directory.open()?;
                assert!(
                    owner
                        .get_or_create_occurrence_run_with_weixin(&request, Some(&sender.target))?
                        .1
                );
                owner.transition_run(&run, TaskRunStatus::Running)?;
                owner.transition_run(&run, TaskRunStatus::Failed)?;
                assert!(owner.weixin_notification_status(&run)?.is_none());
            }
            let original = {
                let owner = directory.open()?;
                assert_eq!(
                    owner.frozen_weixin_notification(&run)?.as_ref(),
                    Some(&sender.target)
                );
                if drop_receipt {
                    // 已持久化效果开始，并已进入外部发送。此刻放弃观察，不能补写发送结果。
                    timeout(Duration::from_secs(10), async {
                        tokio::select! {
                            result = owner.deliver_weixin_completion(&request.identity,&sender) => {
                                anyhow::bail!("delivery ended before lost receipt: {result:?}")
                            },
                            () = sender.entered.notified() => Ok::<_,anyhow::Error>(())
                        }
                    })
                    .await??;
                } else {
                    owner
                        .deliver_weixin_completion(&request.identity, &sender)
                        .await?;
                }
                let row = owner
                    .weixin_notification_status(&run)?
                    .ok_or_else(|| anyhow::anyhow!("missing notification attempt"))?;
                assert_eq!(row.terminal, !drop_receipt);
                assert!(row.effect_started_at.is_some());
                assert!(row.attempt_id.is_some());
                assert_eq!(row.attempt, 1);
                assert_eq!(sender.calls.load(Ordering::SeqCst), 1);
                row
            };
            for _ in 0..2 {
                let reopened = directory.open()?;
                reopened
                    .deliver_weixin_completion(&request.identity, &sender)
                    .await?;
                let saved = reopened
                    .weixin_notification_status(&run)?
                    .ok_or_else(|| anyhow::anyhow!("missing recovered notification"))?;
                assert!(saved.terminal);
                assert_eq!(
                    saved.outcome,
                    Some(if drop_receipt {
                        DeliveryOutcome::OutcomeUnknown
                    } else {
                        DeliveryOutcome::Completed
                    })
                );
                assert!(saved.next_attempt_at.is_none());
                assert_eq!(saved.message_id, original.message_id);
                assert_eq!(saved.attempt_id, original.attempt_id);
                assert_eq!(saved.payload, original.payload);
                assert_eq!(saved.route, sender.target);
                assert_eq!(saved.attempt, 1);
                assert_eq!(sender.calls.load(Ordering::SeqCst), 1);
                assert_eq!(
                    reopened.get_run(&run)?.map(|run| run.status),
                    Some(TaskRunStatus::Failed)
                );
                let events = reopened.list_events(&run, 0)?;
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| event.event_type == RuntimeEventKind::RunCreated)
                        .count(),
                    1
                );
                assert!(
                    !events
                        .iter()
                        .any(|event| event.event_type == RuntimeEventKind::WeixinDeliveryRecorded)
                );
            }
        }
        Ok(())
    }
}

/// 原进程在产生流式输出后正常退出，未提交工具结果。用真实进程代次验证两种
/// 启动顺序，避免把同进程的逻辑调用重开误判成已发生的外部效果。
#[test]
fn previous_process_tool_effect_stays_unknown_in_both_recovery_orders() -> anyhow::Result<()> {
    use echo_agent::{
        execution::{ExecutionStatus, ExecutionStore, TerminalStatus, process_epoch},
        sqlite::SqliteExecutionStore,
    };
    use echo_agent_app_core::api::{
        tasks::task_runtime::TaskRuntimeStore, tool_execution::ToolExecutionDetailChannel,
    };

    const ROLE: &str = "ECHO_TOOL_CONTRACT_CHILD_NONCE";
    const CASE: &str = "previous_process_tool_effect_stays_unknown_in_both_recovery_orders";
    let owner = ToolExecutionOwner::Chat {
        message_id: "message".into(),
    };
    let invocation = ToolInvocation {
        requested_name: "shell".into(),
        name: "shell".into(),
        requested_args: serde_json::json!({"command":"write once"}),
        args: serde_json::json!({"command":"write once"}),
        rewrites: Vec::new(),
    };
    let start = |repository: &ToolExecutionRepository| {
        repository.project_start(
            "workspace",
            owner.clone(),
            Some("conversation"),
            None,
            "original-call",
            &invocation,
        )
    };
    if let Some(nonce) = std::env::var_os(ROLE) {
        anyhow::ensure!(uuid::Uuid::parse_str(&nonce.to_string_lossy()).is_ok());
        assert_eq!(
            std::fs::read_to_string("child.nonce")?,
            nonce.to_string_lossy().as_ref()
        );
        let runtime = TaskRuntimeStore::open_for_workspace(
            std::env::current_dir()?.join("product"),
            "workspace",
        )?;
        let database = runtime
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("missing child database"))?;
        let repository = ToolExecutionRepository::from_database(database.clone())?;
        let first = start(&repository)?;
        assert!(first.changed);
        repository.project_stream(
            "workspace",
            &owner,
            "original-call",
            ToolExecutionDetailChannel::Stdout,
            "before EOF",
        )?;
        let page = repository.read_output("workspace", &first.summary.detail_ref, None, 64)?;
        assert!(!page.complete);
        let receipt = SqliteExecutionStore::new(database)
            .receipt(&first.summary.detail_ref)?
            .ok_or_else(|| anyhow::anyhow!("missing running receipt"))?;
        assert_eq!(receipt.status, ExecutionStatus::Running);
        assert_eq!(receipt.producer_epoch, process_epoch());
        std::fs::write("execution.id", receipt.execution_id)?;
        return Ok(());
    }
    for runtime_first in [true, false] {
        let directory = tempfile::tempdir()?;
        let nonce = uuid::Uuid::new_v4().to_string();
        std::fs::write(directory.path().join("child.nonce"), &nonce)?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .current_dir(directory.path())
            .env(ROLE, &nonce)
            .env("EKO_DATA_DIR", directory.path().join("user"))
            .args(["--exact", CASE, "--nocapture", "--test-threads=1"])
            .output()?;
        let output = String::from_utf8_lossy(&child.stdout);
        anyhow::ensure!(
            child.status.success()
                && output.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "original producer did not finish its exact case: {output} {}",
            String::from_utf8_lossy(&child.stderr)
        );
        let id = std::fs::read_to_string(directory.path().join("execution.id"))?;
        let runtime =
            TaskRuntimeStore::open_for_workspace(directory.path().join("product"), "workspace")?;
        let database = runtime
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("missing parent database"))?;
        let kernel = SqliteExecutionStore::new(database.clone());
        let before = kernel
            .receipt(&id)?
            .ok_or_else(|| anyhow::anyhow!("missing producer receipt"))?;
        assert_eq!(before.status, ExecutionStatus::Running);
        assert_ne!(before.producer_epoch, process_epoch());
        let repository = ToolExecutionRepository::from_database(database)?;
        if runtime_first {
            assert_eq!(runtime.recover_incomplete()?, 0);
        }
        let previous = start(&repository)?;
        assert!(!previous.changed);
        assert_eq!(previous.summary.detail_ref, id);
        assert_eq!(previous.summary.status, ToolExecutionStatus::Unknown);
        assert_eq!(runtime.recover_incomplete()?, 0);
        let after = kernel
            .receipt(&id)?
            .ok_or_else(|| anyhow::anyhow!("missing recovery receipt"))?;
        assert_eq!(after.producer_epoch, before.producer_epoch);
        assert_eq!(
            after.status,
            ExecutionStatus::Terminal(TerminalStatus::Unknown)
        );
        assert_eq!(after.terminal_reason.as_deref(), Some("owner_lost"));
        assert_eq!(
            after.revision,
            before
                .revision
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("revision overflow"))?
        );
        let page = repository.read_output("workspace", &id, None, 64)?;
        assert!(page.complete && page.next_cursor.is_none());
        assert_eq!(
            page.chunks
                .iter()
                .map(|chunk| chunk.text.as_str())
                .collect::<String>(),
            "before EOF"
        );
        assert!(
            repository
                .detail_manifest("workspace", &id)?
                .result
                .is_none()
        );
        assert!(
            repository
                .project_finish(
                    "workspace",
                    &owner,
                    "original-call",
                    &ToolResult::success("late")
                )
                .is_err()
        );
        assert_eq!(kernel.receipt(&id)?, Some(after));
    }
    Ok(())
}

/// 只保存应用启动记录和框架物理回执，模拟两者之间的产品提交丢失。
/// 子进程退出前当前执行者仍有效。重开后既不调用 shell，也不凭 Run 结果推断命令结果。
#[test]
fn command_reconciliation_reuses_exact_terminal_and_preserves_unknown_after_owner_loss()
-> anyhow::Result<()> {
    use echo_agent::{
        execution::{
            CommandCellCompletion, CommandCellPersistence, ExecutionStatus, ExecutionStore,
            TerminalStatus,
        },
        sqlite::SqliteExecutionStore,
        tools::cell::{
            CommandCellArtifactStatus, CommandCellPhase, CommandCellSnapshot,
            CommandCellTerminalCause,
        },
    };
    use echo_agent_app_core::api::{
        chat_driver::ChatDriverEvent,
        chat_event_log::ChatEventLog,
        tasks::task_runtime::{
            BackgroundCellArtifactStatus, BackgroundCellState, TaskRuntimeStore,
        },
    };
    const CHILD: &str = "ECHO_R04_CELL_CHILD";
    const CASE: &str =
        "command_reconciliation_reuses_exact_terminal_and_preserves_unknown_after_owner_loss";
    let open = |directory: &std::path::Path| -> anyhow::Result<_> {
        let store = TaskRuntimeStore::open_for_workspace(directory, "work")?;
        let db = store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("no runtime database"))?;
        let log = ChatEventLog::from_database(db.clone())?;
        Ok((store, log, SqliteExecutionStore::new(db)))
    };
    if let Some(nonce) = std::env::var_os(CHILD) {
        let root = std::env::current_dir()?;
        anyhow::ensure!(uuid::Uuid::parse_str(&nonce.to_string_lossy()).is_ok());
        assert_eq!(
            std::fs::read_to_string(root.join("child.nonce"))?,
            nonce.to_string_lossy()
        );
        let (store, log, kernel) = open(&root.join("product"))?;
        store.create_run(
            "run",
            "work",
            "conversation",
            "root",
            DomainProfile::General,
            "check",
            "chat",
            AttendedMode::Attended,
        )?;
        store.transition_run("run", TaskRunStatus::Running)?;
        for id in ["finished", "live", "queued"] {
            let lease = kernel.prepare_cell(id, Some("parent"))?;
            store.record_background_cell_started(
                "run",
                id,
                "retained",
                "digest",
                Some("turn"),
                Some("parent"),
                Some(id),
            )?;
            let cell = BackgroundCellState {
                cell_id: id.into(),
                name: "retained".into(),
                command_hash: "digest".into(),
                turn_id: Some("turn".into()),
                execution_id: Some("parent".into()),
                call_id: Some(id.into()),
                phase: BackgroundCellPhase::Prepared,
                terminal_cause: None,
                terminal_message: None,
                exit_code: None,
                artifact_status: BackgroundCellArtifactStatus::NotRequested,
                artifact_message: None,
                total_output_bytes: 0,
                output_truncated: false,
                output_excerpt: None,
                artifact_path: None,
                artifact_sha256: None,
                started_at: chrono::Utc::now(),
                finished_at: None,
            };
            log.append(
                "work",
                Some("conversation"),
                "turn",
                ChatDriverEvent::CommandCellStarted {
                    cell: Box::new(cell),
                },
            )?;
            if id != "queued" {
                kernel.start_cell(&lease)?;
            }
            if id == "finished" {
                kernel.finish_observed(
                    &lease,
                    &CommandCellCompletion {
                        snapshot: CommandCellSnapshot {
                            cell_id: id.into(),
                            name: "retained".into(),
                            phase: CommandCellPhase::Failed,
                            terminal_cause: Some(CommandCellTerminalCause::Exited),
                            terminal_message: None,
                            exit_code: Some(7),
                            total_output_bytes: 6,
                            output_truncated: false,
                            artifact_status: CommandCellArtifactStatus::NotRequested,
                            artifact_message: None,
                            output_artifact: None,
                        },
                        output_excerpt: "回执".into(),
                        signal: None,
                    },
                )?;
            }
        }
        assert!(kernel.reconcile_cell("finished", Some("foreign")).is_err());
        assert_eq!(store.recover_incomplete()?, 0);
        assert_eq!(
            store.get_run("run")?.map(|v| v.status),
            Some(TaskRunStatus::Running)
        );
        assert!(
            kernel
                .reconcile_after_restart(kernel.scope_id())?
                .is_empty()
        );
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let nonce = uuid::Uuid::new_v4().to_string();
    std::fs::write(root.path().join("child.nonce"), &nonce)?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .current_dir(root.path())
        .env(CHILD, &nonce)
        .args(["--exact", CASE, "--nocapture", "--test-threads=1"])
        .output()?;
    let output = String::from_utf8_lossy(&child.stdout);
    anyhow::ensure!(
        child.status.success() && output.contains("1 passed; 0 failed"),
        "child failed: {output} {}",
        String::from_utf8_lossy(&child.stderr)
    );
    let (store, log, kernel) = open(&root.path().join("product"))?;
    assert_eq!(log.recover_orphan_command_cells()?, 3);
    assert_eq!(store.recover_incomplete()?, 1);
    assert_eq!(log.recover_orphan_command_cells()?, 0);
    assert_eq!(store.recover_incomplete()?, 0);
    let chat = log.replay("work", Some("conversation"), "turn", 0)?;
    let run = store.list_background_cells("run")?;
    assert_eq!(run.len(), 3);
    for (id, status, phase) in [
        (
            "finished",
            TerminalStatus::Settled,
            BackgroundCellPhase::Failed,
        ),
        (
            "live",
            TerminalStatus::Unknown,
            BackgroundCellPhase::Unknown,
        ),
        (
            "queued",
            TerminalStatus::Cancelled,
            BackgroundCellPhase::Cancelled,
        ),
    ] {
        let cell = run
            .iter()
            .find(|cell| cell.cell_id == id)
            .ok_or_else(|| anyhow::anyhow!("lost Run cell"))?;
        let projected = chat
            .events
            .iter()
            .filter_map(|event| match &event.payload {
                ChatDriverEvent::CommandCellSettled { cell } if cell.cell_id == id => {
                    Some(cell.as_ref())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(projected.len(), 1);
        let chat_cell = projected
            .first()
            .ok_or_else(|| anyhow::anyhow!("lost Chat cell"))?;
        assert_eq!(
            kernel.receipt(id)?.map(|r| r.status),
            Some(ExecutionStatus::Terminal(status))
        );
        for item in [cell, *chat_cell] {
            assert_eq!(item.phase, phase);
            if id == "finished" {
                assert_eq!(
                    item.terminal_cause,
                    Some(BackgroundCellTerminalCause::Exited)
                );
                assert_eq!(item.exit_code, Some(7));
                assert_eq!(item.output_excerpt.as_deref(), Some("回执"));
                assert_eq!(item.total_output_bytes, 6);
            } else {
                assert_eq!(
                    item.terminal_cause,
                    Some(BackgroundCellTerminalCause::Interrupted)
                );
                assert_eq!(item.exit_code, None);
            }
        }
    }
    Ok(())
}

/// 同一进程重开时，尚未启动的逻辑调用可由原结果更正。进程退出后，应按原接纳回执
/// 取消并修复投影。显式中断的终态与原生产者仍在的情况不受这次修复影响。
#[test]
fn interrupted_logical_tool_converges_after_process_exit_in_both_recovery_orders()
-> anyhow::Result<()> {
    use echo_agent::{
        execution::{ExecutionStatus, ExecutionStore, TerminalStatus, process_epoch},
        sqlite::SqliteExecutionStore,
    };
    use echo_agent_app_core::api::{
        application_backup::inspect_application_snapshot, state::TranscriptStore,
        tasks::task_runtime::TaskRuntimeStore,
    };
    const ROLE: &str = "ECHO_LOGICAL_TOOL_RECOVERY_NONCE";
    let owner = ToolExecutionOwner::Chat {
        message_id: "original-message".into(),
    };
    let invocation = ToolInvocation {
        requested_name: "read_file".into(),
        name: "read_file".into(),
        requested_args: serde_json::json!({"path":"never-open"}),
        args: serde_json::json!({"path":"never-open"}),
        rewrites: Vec::new(),
    };
    let start = |repository: &ToolExecutionRepository, call: &str| {
        repository.project_start(
            "workspace",
            owner.clone(),
            Some("conversation"),
            None,
            call,
            &invocation,
        )
    };
    if let Some(nonce) = std::env::var_os(ROLE) {
        anyhow::ensure!(uuid::Uuid::parse_str(&nonce.to_string_lossy()).is_ok());
        assert_eq!(
            std::fs::read_to_string("child.nonce")?,
            nonce.to_string_lossy().as_ref()
        );
        let transcript = TranscriptStore::open(
            &std::env::current_dir()?.join("product.sqlite"),
            "recovery",
            "workspace",
        )?;
        let db = transcript.database();
        let kernel = SqliteExecutionStore::new(db.clone());
        let first = ToolExecutionRepository::from_database(db.clone())?;
        let logical = start(&first, "logical")?;
        let explicit = start(&first, "explicit")?;
        assert!(logical.changed && explicit.changed);
        first.terminate_orphan(
            "workspace",
            &owner,
            "explicit",
            ToolExecutionStatus::Interrupted,
        )?;
        let id = logical.summary.detail_ref;
        let before = kernel
            .receipt(&id)?
            .ok_or_else(|| anyhow::anyhow!("missing logical admission"))?;
        assert_eq!(before.status, ExecutionStatus::Admitted);
        assert_eq!(before.producer_epoch, process_epoch());
        drop(first);
        let second = ToolExecutionRepository::from_database(db.clone())?;
        let observed = start(&second, "logical")?;
        assert!(!observed.changed);
        assert_eq!(observed.summary.status, ToolExecutionStatus::Interrupted);
        assert_eq!(observed.summary.detail_ref, id);
        assert_eq!(kernel.receipt(&id)?, Some(before));
        std::fs::write("logical.id", id)?;
        return Ok(());
    }
    for runtime_first in [true, false] {
        let directory = tempfile::tempdir()?;
        let nonce = uuid::Uuid::new_v4().to_string();
        std::fs::write(directory.path().join("child.nonce"), &nonce)?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .current_dir(directory.path())
            .env(ROLE, &nonce)
            .env("EKO_DATA_DIR", directory.path().join("user"))
            .args([
                "--exact",
                "interrupted_logical_tool_converges_after_process_exit_in_both_recovery_orders",
                "--nocapture",
                "--test-threads=1",
            ])
            .output()?;
        anyhow::ensure!(
            child.status.success()
                && String::from_utf8_lossy(&child.stdout)
                    .contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "producer did not run the original case: {} {}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        let id = std::fs::read_to_string(directory.path().join("logical.id"))?;
        let transcript = TranscriptStore::open(
            &directory.path().join("product.sqlite"),
            "recovery",
            "workspace",
        )?;
        let db = transcript.database();
        let runtime = TaskRuntimeStore::open_for_workspace_sqlite(db.clone(), "workspace")?;
        let kernel = SqliteExecutionStore::new(db.clone());
        let before = kernel
            .receipt(&id)?
            .ok_or_else(|| anyhow::anyhow!("missing old admission"))?;
        assert_eq!(before.status, ExecutionStatus::Admitted);
        assert_ne!(before.producer_epoch, process_epoch());
        if runtime_first {
            assert_eq!(runtime.recover_incomplete()?, 0);
        }
        let repository = ToolExecutionRepository::from_database(db.clone())?;
        let original = start(&repository, "logical")?;
        assert!(!original.changed);
        assert_eq!(original.summary.detail_ref, id);
        assert_eq!(original.summary.status, ToolExecutionStatus::Cancelled);
        assert_eq!(runtime.recover_incomplete()?, 0);
        let after = kernel
            .receipt(&id)?
            .ok_or_else(|| anyhow::anyhow!("missing recovered admission"))?;
        assert_eq!(
            after.status,
            ExecutionStatus::Terminal(TerminalStatus::Cancelled)
        );
        assert_eq!(after.terminal_reason.as_deref(), Some("owner_lost"));
        assert_eq!(after.producer_epoch, before.producer_epoch);
        assert_eq!(after.revision, before.revision + 1);
        assert!(
            repository
                .detail_manifest("workspace", &id)?
                .result
                .is_none()
        );
        assert!(
            repository
                .project_finish("workspace", &owner, "logical", &ToolResult::success("late"))
                .is_err()
        );
        assert_eq!(
            start(&repository, "explicit")?.summary.status,
            ToolExecutionStatus::Interrupted
        );
        assert_eq!(kernel.receipt(&id)?, Some(after));
        let snapshot = directory.path().join("verified.sqlite");
        db.backup_to(&snapshot)?;
        inspect_application_snapshot(&snapshot)?;
    }
    Ok(())
}
