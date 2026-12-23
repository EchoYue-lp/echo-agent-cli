//! 用真实本地进程核对框架执行与原工作区的 Run 和会话投影。
#[path = "support/execution_fixture.rs"]
mod execution_fixture;

use echo_agent::{
    execution::{ExecutionStatus, ExecutionStore, TerminalStatus},
    sqlite::SqliteExecutionStore,
    tools::cell::{CommandCellError, CommandCellOwner, CommandCellPhase, CommandCellRequest},
};
use echo_agent_app_core::api::{
    chat_driver::ChatDriverEvent,
    chat_event_log::ChatEventEnvelope,
    tasks::task_runtime::{
        AttendedMode, BackgroundCellArtifactStatus, BackgroundCellPhase, BackgroundCellState,
        BackgroundCellTerminalCause, DomainProfile, RuntimeEventKind, TaskRunStatus,
        TaskRuntimeOperation, TaskRuntimeStore, compact_context::build_runtime_recovery_capsule,
    },
    workspace::{WorkspaceExecutionScope, WorkspaceId},
};
use execution_fixture::{ExecutionFixture, SHELL};
use std::{sync::Arc, time::Duration};

fn settled_cell<'a>(events: &'a [ChatEventEnvelope], id: &str) -> Option<&'a BackgroundCellState> {
    events.iter().find_map(|event| match &event.payload {
        ChatDriverEvent::CommandCellSettled { cell } if cell.cell_id == id => Some(cell.as_ref()),
        _ => None,
    })
}

#[tokio::test]
async fn task_runtime_store_fallback_records_one_start_and_one_finish() -> Result<(), String> {
    let _shell = SHELL.lock().await;
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let fixture = ExecutionFixture::open(temp.path(), "workspace").map_err(|e| e.to_string())?;
    let store = fixture.store.clone();
    store
        .create_run(
            "cell-run",
            "workspace",
            "conversation",
            "message",
            DomainProfile::AiCoding,
            "run a background check",
            "task",
            AttendedMode::Attended,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run("cell-run", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    let service = fixture.service.clone();
    let registry = fixture.registry.clone();
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "sleep 0.2; echo projected-cell-result".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                run_id: Some("cell-run".to_string()),
                turn_id: Some("turn-1".to_string()),
                message_id: Some("message".to_string()),
                execution_id: Some("execution-1".to_string()),
                call_id: Some("call-1".to_string()),
            },
            ..Default::default()
        })
        .await
        .map(|receipt| receipt.cell_id)
        .map_err(|error| error.to_string())?;
    if store.active_operation_count() == 0 {
        return Err(
            "command-cell observer did not retain TaskRuntime operation ownership".to_string(),
        );
    }
    store.begin_operation_shutdown()?;
    let rejected = TaskRuntimeOperation::new(store.clone())
        .run_owned("late command-cell operation", || Ok(()))
        .await;
    if !rejected.is_err_and(|error| error.to_string().contains("admission is closed")) {
        return Err("command-cell phase-one fixture accepted a late operation".to_string());
    }

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let cells = store.list_background_cells("cell-run").unwrap_or_default();
            if cells
                .iter()
                .any(|cell| cell.cell_id == cell_id && !cell.is_active())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "cell projection did not reach terminal state, diagnostics = {:?}",
            service.projection_diagnostics()
        )
    })?;

    let events = store
        .list_events("cell-run", 0)
        .map_err(|error| error.to_string())?;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == RuntimeEventKind::BackgroundCellStarted)
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == RuntimeEventKind::BackgroundCellFinished)
            .count(),
        1
    );
    let capsule = build_runtime_recovery_capsule(&store, "cell-run")
        .ok_or_else(|| "cell result missing from recovery capsule".to_string())?;
    assert!(capsule.contains("projected-cell-result"));
    assert!(capsule.contains(&cell_id));
    store.shutdown_operations().await?;
    let database = store
        .sqlite_database()
        .ok_or("missing execution database")?;
    let execution = echo_agent::sqlite::SqliteExecutionStore::new(database);
    let receipt = execution
        .receipt(&cell_id)
        .map_err(|error| error.to_string())?
        .ok_or("missing durable command receipt")?;
    assert_eq!(
        receipt.status,
        ExecutionStatus::Terminal(TerminalStatus::Settled)
    );
    assert_eq!(receipt.terminal_reason.as_deref(), Some("exited"));
    assert_eq!(receipt.scope_id, "workspace");
    assert!(!receipt.cancel_requested);
    fixture
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tokio::test]
async fn ordinary_chat_cell_uses_exact_conversation_and_root_message_journal() -> Result<(), String>
{
    let _shell = SHELL.lock().await;
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let fixture = ExecutionFixture::open(temp.path(), "global").map_err(|e| e.to_string())?;
    let service = fixture.service.clone();
    let registry = fixture.registry.clone();
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "printf ordinary-chat-result".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation-a".to_string()),
                turn_id: Some("turn-a".to_string()),
                message_id: Some("root-message-a".to_string()),
                call_id: Some("call-a".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .map(|receipt| receipt.cell_id)
        .map_err(|error| error.to_string())?;

    let settled = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let replay = service
                .chat_events()
                .replay("global", Some("conversation-a"), "root-message-a", 0)
                .map_err(|error| error.to_string())?;
            if let Some(cell) = settled_cell(&replay.events, &cell_id) {
                return Ok::<BackgroundCellState, String>(cell.clone());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "ordinary Chat cell did not settle in its journal".to_string())??;
    assert_eq!(settled.phase, BackgroundCellPhase::Succeeded);
    assert_eq!(
        settled.terminal_cause,
        Some(BackgroundCellTerminalCause::Exited)
    );
    assert_eq!(
        settled.artifact_status,
        BackgroundCellArtifactStatus::NotRequested
    );
    assert!(
        settled
            .output_excerpt
            .as_deref()
            .is_some_and(|output| output.contains("ordinary-chat-result"))
    );
    let wrong_conversation = service
        .chat_events()
        .replay("global", Some("conversation-b"), "root-message-a", 0)
        .map_err(|error| error.to_string())?;
    assert!(wrong_conversation.events.is_empty());
    fixture
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tokio::test]
async fn ordinary_chat_rejects_missing_owner_identity_before_process_start() -> Result<(), String> {
    let _shell = SHELL.lock().await;
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let fixture = ExecutionFixture::open(temp.path(), "workspace").map_err(|e| e.to_string())?;
    let registry = fixture.registry.clone();
    for (label, owner) in [
        (
            "conversation",
            CommandCellOwner {
                message_id: Some("root-message".to_string()),
                ..Default::default()
            },
        ),
        (
            "root message",
            CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                ..Default::default()
            },
        ),
    ] {
        let side_effect = temp
            .path()
            .join(format!("missing-{}", label.replace(' ', "-")));
        let result = registry
            .launch(CommandCellRequest {
                command: format!("touch missing-{}", label.replace(' ', "-")),
                working_dir: Some(temp.path().to_string_lossy().into_owned()),
                owner,
                ..Default::default()
            })
            .await;
        assert!(matches!(
            result,
            Err(CommandCellError::Validation { message })
                if message.contains(label)
        ));
        assert!(!side_effect.exists());
    }
    fixture
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tokio::test]
async fn phase_one_cancels_long_cell_before_operation_join() -> Result<(), String> {
    let _shell = SHELL.lock().await;
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let fixture = ExecutionFixture::open(temp.path(), "global").map_err(|e| e.to_string())?;
    let store = fixture.store.clone();
    let service = fixture.service.clone();
    let registry = fixture.registry.clone();
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "printf 'ready\\n'; exec sleep 30".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                message_id: Some("root-message".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .map(|receipt| receipt.cell_id)
        .map_err(|error| error.to_string())?;

    fixture
        .wait_for(&cell_id, CommandCellPhase::Running)
        .await
        .map_err(|e| e.to_string())?;
    store.begin_operation_shutdown()?;
    service.begin_shutdown()?;
    // 沿用原关闭预算，命令完整退出必须有取消回执。
    tokio::time::timeout(Duration::from_secs(30), store.shutdown_operations())
        .await
        .map_err(|_| "operation join waited for the uncancelled long command".to_string())??;
    tokio::time::timeout(Duration::from_secs(30), service.shutdown())
        .await
        .map_err(|_| "command-cell shutdown exceeded its total deadline".to_string())??;
    let replay = service
        .chat_events()
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    let terminal = settled_cell(&replay.events, &cell_id)
        .ok_or_else(|| "phase-one cancellation did not persist terminal cell truth".to_string())?;
    assert!(!terminal.is_active());
    assert_eq!(terminal.phase, BackgroundCellPhase::Cancelled);
    assert_eq!(
        terminal.terminal_cause,
        Some(BackgroundCellTerminalCause::Cancelled)
    );
    fixture
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tokio::test]
async fn concurrent_shutdown_callers_share_one_stable_framework_settlement() -> Result<(), String> {
    let _shell = SHELL.lock().await;
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let fixture = ExecutionFixture::open(temp.path(), "global").map_err(|e| e.to_string())?;
    let service = fixture.service.clone();
    let first = service.clone();
    let second = service.clone();
    let (first_begin, second_begin) = tokio::join!(
        tokio::spawn(async move { first.begin_shutdown() }),
        tokio::spawn(async move { second.begin_shutdown() }),
    );
    first_begin.map_err(|error| format!("first shutdown broadcast failed to join: {error}"))??;
    second_begin
        .map_err(|error| format!("second shutdown broadcast failed to join: {error}"))??;

    let first = service.clone();
    let second = service.clone();
    let (first_settlement, second_settlement) = tokio::join!(first.shutdown(), second.shutdown());
    assert_eq!(first_settlement, second_settlement);
    assert!(first_settlement.is_ok());
    fixture
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tokio::test]
async fn duplicate_run_ids_in_two_workspaces_cannot_cross_write() -> Result<(), String> {
    let _shell = SHELL.lock().await;
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let fixture = ExecutionFixture::open(temp.path(), "workspace-a").map_err(|e| e.to_string())?;
    let store_a = fixture.store.clone();
    let registry_a = fixture.registry.clone();
    let service = fixture.service.clone();
    let store_b = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks-b"), "workspace-b")
            .map_err(|error| error.to_string())?,
    );
    for (store, workspace, conversation) in [
        (&store_a, "workspace-a", "conversation-a"),
        (&store_b, "workspace-b", "conversation-b"),
    ] {
        store
            .create_run(
                "duplicate-run",
                workspace,
                conversation,
                "root-message",
                DomainProfile::AiCoding,
                "verify exact scope",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("duplicate-run", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
    }
    let workspace_b = WorkspaceId::from_name("workspace-b");
    let registry_b = service.scoped(
        WorkspaceExecutionScope::workspace(&workspace_b, temp.path()),
        Some(store_b.clone()),
    );
    let cell_id = registry_a
        .launch(CommandCellRequest {
            command: "printf workspace-a-only".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation-a".to_string()),
                run_id: Some("duplicate-run".to_string()),
                message_id: Some("root-message".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .map(|receipt| receipt.cell_id)
        .map_err(|error| error.to_string())?;
    assert!(matches!(
        registry_b.wait(&cell_id, 0, 0).await,
        Err(CommandCellError::NotFound { .. })
    ));
    assert!(registry_b.observe(&cell_id).is_err());
    assert!(!registry_b.stop(&cell_id));
    assert!(registry_b.list().await.is_empty());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if store_a
                .list_background_cells("duplicate-run")
                .unwrap_or_default()
                .iter()
                .any(|cell| cell.cell_id == cell_id && !cell.is_active())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "workspace A cell did not settle".to_string())?;
    assert!(
        store_b
            .list_background_cells("duplicate-run")
            .map_err(|error| error.to_string())?
            .is_empty()
    );
    let other =
        SqliteExecutionStore::new(store_b.sqlite_database().ok_or("missing second database")?);
    assert!(
        other
            .receipt(&cell_id)
            .map_err(|e| e.to_string())?
            .is_none()
    );
    store_b.shutdown_operations().await?;
    fixture
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[tokio::test]
async fn request_cancel_signals_active_driver_and_drains_original_cell_only() -> anyhow::Result<()>
{
    use echo_agent::agent::CancellationToken;
    let _shell = SHELL.lock().await;
    let temp = tempfile::tempdir()?;
    let fixture = ExecutionFixture::open(temp.path(), "workspace")?;
    let store = &fixture.store;
    let run_id = "cancel-owned-cells";
    store.create_run(
        run_id,
        "workspace",
        "conversation",
        "message",
        DomainProfile::AiCoding,
        "cancel a background cell",
        "task",
        AttendedMode::Attended,
    )?;
    store.transition_run(run_id, TaskRunStatus::Running)?;
    let token = CancellationToken::new();
    let registration = store.register_run_cancellation(run_id, token.clone())?;
    let receipt = fixture
        .registry
        .launch(CommandCellRequest {
            command: "printf 'ready\\n'; exec sleep 30".into(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".into()),
                run_id: Some(run_id.into()),
                message_id: Some("message".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await?;
    let id = &receipt.cell_id;
    fixture.wait_for(id, CommandCellPhase::Running).await?;
    let kernel = SqliteExecutionStore::new(
        store
            .sqlite_database()
            .ok_or_else(|| anyhow::anyhow!("execution database missing"))?,
    );
    assert_eq!(
        kernel.receipt(id)?.map(|receipt| receipt.status),
        Some(ExecutionStatus::Running)
    );
    assert!(store.request_cancel(run_id)?);
    assert!(token.is_cancelled());
    assert!(store.is_run_active(run_id));
    assert_eq!(
        store.get_run(run_id)?.map(|run| run.status),
        Some(TaskRunStatus::Running)
    );
    let terminal = fixture.wait_for(id, CommandCellPhase::Cancelled).await?;
    assert!(terminal.is_drained());
    let saved = kernel
        .receipt(id)?
        .ok_or_else(|| anyhow::anyhow!("missing cancelled command receipt"))?;
    assert_eq!(
        saved.status,
        ExecutionStatus::Terminal(TerminalStatus::Cancelled)
    );
    assert!(saved.cancel_requested);
    drop(registration);
    fixture.shutdown().await?;
    let events = store.list_events(run_id, 0)?;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == RuntimeEventKind::BackgroundCellFinished)
            .count(),
        1
    );
    assert_eq!(
        store.get_run(run_id)?.map(|run| run.status),
        Some(TaskRunStatus::Running)
    );
    Ok(())
}
