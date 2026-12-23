//! 此独立测试二进制拥有进程级限额。每个用例从生产构造器取得两组工作区，
//! 用运行中的真实命令占用唯一 shell 槽，检查排队、撤回和释放顺序。
#[path = "support/execution_fixture.rs"]
mod execution_fixture;

use echo_agent::{
    execution::{ExecutionStatus, ExecutionStore, TerminalStatus},
    sqlite::SqliteExecutionStore,
    tools::cell::{
        CommandCellAdmission, CommandCellError, CommandCellOwner, CommandCellPhase,
        CommandCellRequest, CommandCellTerminalCause,
    },
};
use echo_agent_app_core::api::tasks::task_runtime::{
    AttendedMode, DomainProfile, EkoExecutionLimits, TaskRunStatus,
    process_execution_resource_snapshot,
};
use execution_fixture::{ExecutionFixture, SHELL};
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

fn assert_shell_usage(held: usize) {
    let limits = EkoExecutionLimits::default();
    assert_eq!(limits.max_concurrent_subagents, 5);
    assert_eq!(limits.max_concurrent_writes, 4);
    assert_eq!(limits.max_concurrent_shells, 1);
    assert_eq!(limits.max_parallel_llm_calls, 4);
    let resources = process_execution_resource_snapshot();
    assert!(resources.within_limits());
    assert_eq!(resources.subagent_limit, limits.max_concurrent_subagents);
    assert_eq!(resources.write_limit, limits.max_concurrent_writes);
    assert_eq!(resources.shell_limit, limits.max_concurrent_shells);
    assert_eq!(resources.llm_limit, limits.max_parallel_llm_calls);
    assert_eq!(resources.shell_active, held);
}

fn request(command: &str, call_id: &str) -> CommandCellRequest {
    CommandCellRequest {
        command: command.into(),
        owner: CommandCellOwner {
            conversation_id: Some("conversation".into()),
            message_id: Some("root".into()),
            turn_id: Some("turn".into()),
            execution_id: Some("execution".into()),
            call_id: Some(call_id.into()),
            run_id: None,
        },
        ..Default::default()
    }
}

async fn hold_shell(fixture: &ExecutionFixture) -> anyhow::Result<String> {
    assert_shell_usage(0);
    let held = fixture
        .registry
        .launch(request("printf 'ready\\n'; exec sleep 30", "hold"))
        .await?;
    fixture
        .wait_for(&held.cell_id, CommandCellPhase::Running)
        .await?;
    assert_shell_usage(1);
    Ok(held.cell_id)
}

#[tokio::test]
async fn occupied_product_slot_returns_recoverable_receipts_for_chat_and_run() -> anyhow::Result<()>
{
    let _shell = SHELL.lock().await;
    for run_owned in [false, true] {
        let temp = tempfile::tempdir()?;
        let holder = ExecutionFixture::open(&temp.path().join("workspace-a"), "workspace-a")?;
        let queued = ExecutionFixture::open(&temp.path().join("workspace-b"), "global")?;
        let held = hold_shell(&holder).await?;
        if run_owned {
            queued.store.create_run(
                "receipt-run",
                "global",
                "conversation",
                "root",
                DomainProfile::AiCoding,
                "receipt",
                "task",
                AttendedMode::Attended,
            )?;
            queued
                .store
                .transition_run("receipt-run", TaskRunStatus::Running)?;
        }
        let cancel = Arc::new(CancellationToken::new());
        let mut first = request("exit 101", "call");
        first.admission = CommandCellAdmission {
            cancel: Some(cancel.clone()),
            deadline: None,
        };
        first.owner.run_id = run_owned.then(|| "receipt-run".to_owned());
        let registry = &queued.registry;
        let receipt = timeout(Duration::from_secs(2), registry.launch(first.clone())).await??;
        assert_eq!(
            registry.wait(&receipt.cell_id, 0, 0).await?.snapshot.phase,
            CommandCellPhase::Queued
        );
        cancel.cancel();
        let recovered = registry.launch(first.clone()).await?;
        assert_eq!(receipt, recovered);
        let mut wrong = first.clone();
        wrong.command = "printf wrong".into();
        assert!(matches!(
            registry.launch(wrong).await,
            Err(CommandCellError::Validation { .. })
        ));
        let mut intentional = first;
        intentional.owner.call_id = Some("new-call".into());
        intentional.admission = Default::default();
        let second = registry.launch(intentional).await?;
        assert_ne!(second.cell_id, receipt.cell_id);
        assert_shell_usage(1);
        assert!(!registry.stop(&held));
        assert!(holder.registry.stop(&held));
        holder.wait_for(&held, CommandCellPhase::Cancelled).await?;
        for id in [&receipt.cell_id, &second.cell_id] {
            let terminal = queued.wait_for(id, CommandCellPhase::Failed).await?;
            assert_eq!(terminal.snapshot.exit_code, Some(101));
            assert_eq!(
                terminal.snapshot.terminal_cause,
                Some(CommandCellTerminalCause::Exited)
            );
        }
        queued.shutdown().await?;
        holder.shutdown().await?;
        assert_shell_usage(0);
    }
    Ok(())
}

#[tokio::test]
async fn queued_cancellation_and_timeout_cannot_start_or_release_another_workspace()
-> anyhow::Result<()> {
    let _shell = SHELL.lock().await;
    let temp = tempfile::tempdir()?;
    let holder = ExecutionFixture::open(&temp.path().join("a"), "a")?;
    let peer = ExecutionFixture::open(&temp.path().join("b"), "b")?;
    let held = hold_shell(&holder).await?;
    let kernel = SqliteExecutionStore::new(
        peer.store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("missing peer database"))?,
    );
    for cancel in [true, false] {
        let marker = if cancel { "cancelled" } else { "expired" };
        let mut input = request(&format!("touch {marker}"), marker);
        input.working_dir = Some(temp.path().to_string_lossy().into_owned());
        input.timeout_secs = Some(if cancel { 30 } else { 1 });
        let id = peer.registry.launch(input).await?.cell_id;
        assert_eq!(
            peer.registry.wait(&id, 0, 0).await?.snapshot.phase,
            CommandCellPhase::Queued
        );
        assert_eq!(
            kernel.receipt(&id)?.map(|receipt| receipt.status),
            Some(ExecutionStatus::Admitted)
        );
        let (phase, cause, expected) = if cancel {
            assert!(peer.registry.stop(&id));
            (
                CommandCellPhase::Cancelled,
                CommandCellTerminalCause::Cancelled,
                TerminalStatus::Cancelled,
            )
        } else {
            (
                CommandCellPhase::Failed,
                CommandCellTerminalCause::TimedOut,
                TerminalStatus::Settled,
            )
        };
        let terminal = peer.wait_for(&id, phase).await?;
        assert_eq!(terminal.snapshot.terminal_cause, Some(cause));
        assert_eq!(terminal.snapshot.total_output_bytes, 0);
        let receipt = kernel
            .receipt(&id)?
            .ok_or_else(|| anyhow::anyhow!("missing terminal execution receipt"))?;
        assert_eq!(receipt.status, ExecutionStatus::Terminal(expected));
        assert_eq!(receipt.terminal_reason.as_deref(), Some(cause.as_str()));
        assert_eq!(receipt.cancel_requested, cancel);
        assert!(!temp.path().join(marker).exists());
        assert_shell_usage(1);
        assert_eq!(
            holder.registry.wait(&held, 0, 0).await?.snapshot.phase,
            CommandCellPhase::Running
        );
    }
    assert!(holder.registry.stop(&held));
    holder.wait_for(&held, CommandCellPhase::Cancelled).await?;
    holder.shutdown().await?;
    peer.shutdown().await?;
    assert_shell_usage(0);
    assert!(!temp.path().join("cancelled").exists());
    assert!(!temp.path().join("expired").exists());
    Ok(())
}
