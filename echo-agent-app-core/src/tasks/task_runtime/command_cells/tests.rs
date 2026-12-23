use super::*;
use echo_agent::tools::cell::CommandCellOwner;

use crate::tasks::task_runtime::types::{
    AttendedMode, DomainProfile, RuntimeEventKind, TaskRunStatus,
};

/// 仅在原断言失败后采样；不取得 observation lease、不等待新的生命周期边界。
fn fixture_cell_failure_metadata(
    service: &CommandCellRuntimeService,
    store: &TaskRuntimeStore,
    run_id: Option<&str>,
) -> String {
    let snapshots = futures::FutureExt::now_or_never(service.inner.list()).map(|cells| {
        cells
            .into_iter()
            .map(|cell| {
                serde_json::json!({
                    "phase": cell.phase,
                    "exit_code": cell.exit_code,
                    "terminal": cell.phase.is_terminal(),
                })
            })
            .collect::<Vec<_>>()
    });
    let persisted = run_id.map(|run_id| {
        store
            .list_background_cells(run_id)
            .map(|cells| {
                serde_json::json!({
                    "total": cells.len(),
                    "active": cells.iter().filter(|cell| cell.is_active()).count(),
                })
            })
            .map_err(|error| error.to_string())
    });
    serde_json::json!({
        "service_shell_available": service.governor.shell_semaphore().available_permits(),
        "uses_process_governor": Arc::ptr_eq(&service.governor, &super::super::executor::process_execution_governor()),
        "own_cells": snapshots,
        "run_owner_count": service.run_cells.try_read().ok().map(|cells| cells.values().map(HashSet::len).sum::<usize>()),
        "chat_owner_count": service.chat_cells.try_read().ok().map(|cells| cells.values().map(HashSet::len).sum::<usize>()),
        "projection_debt_count": service.projection_degraded.try_read().ok().map(|debts| debts.len()),
        "persisted": persisted,
    }).to_string()
}

fn test_service(root: &std::path::Path) -> Result<Arc<CommandCellRuntimeService>, String> {
    test_service_with_retention(root, crate::chat_event_log::ChatEventRetention::default())
}

fn test_service_with_retention(
    root: &std::path::Path,
    retention: crate::chat_event_log::ChatEventRetention,
) -> Result<Arc<CommandCellRuntimeService>, String> {
    test_service_with_config(root, retention, BackgroundCommandManagerConfig::default())
}

fn test_service_with_command_history(
    root: &std::path::Path,
    max_terminal_history: usize,
) -> Result<Arc<CommandCellRuntimeService>, String> {
    test_service_with_config(
        root,
        crate::chat_event_log::ChatEventRetention::default(),
        BackgroundCommandManagerConfig {
            max_terminal_history,
            ..BackgroundCommandManagerConfig::default()
        },
    )
}

fn test_service_with_config(
    root: &std::path::Path,
    retention: crate::chat_event_log::ChatEventRetention,
    manager_config: BackgroundCommandManagerConfig,
) -> Result<Arc<CommandCellRuntimeService>, String> {
    let chat_events =
        crate::chat_event_log::ChatEventLog::open(root.join("chat-events"), retention)
            .map_err(|error| error.to_string())?;
    CommandCellRuntimeService::compose(
        Arc::new(echo_agent::sandbox::LocalSandbox::new(
            echo_agent::sandbox::LocalConfig {
                enable_os_sandbox: false,
                ..Default::default()
            },
        )),
        Arc::new(chat_events),
        crate::product_data_io::ProductDataIoService::new(),
        manager_config,
        super::super::executor::ProcessExecutionGovernor::isolated_for_test(),
    )
}

fn terminal_cell(cell_id: &str) -> BackgroundCellState {
    BackgroundCellState {
        cell_id: cell_id.to_string(),
        name: "test cell".to_string(),
        command_hash: "sha256:test".to_string(),
        turn_id: Some("turn".to_string()),
        execution_id: Some("cell-execution".to_string()),
        call_id: Some("call".to_string()),
        phase: BackgroundCellPhase::Succeeded,
        terminal_cause: Some(BackgroundCellTerminalCause::Exited),
        terminal_message: None,
        exit_code: Some(0),
        artifact_status: BackgroundCellArtifactStatus::BelowThreshold,
        artifact_message: None,
        total_output_bytes: 2,
        output_truncated: false,
        output_excerpt: Some("ok".to_string()),
        artifact_path: None,
        artifact_sha256: None,
        started_at: chrono::Utc::now(),
        finished_at: Some(chrono::Utc::now()),
    }
}

#[test]
fn command_cells_and_task_runtime_share_the_process_execution_governor() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    // 直接进入生产构造器，不注入被断言的 governor，避免验证夹具自身。
    let service = CommandCellRuntimeService::new(
        Arc::new(echo_agent::sandbox::LocalSandbox::new(
            echo_agent::sandbox::LocalConfig {
                enable_os_sandbox: false,
                ..Default::default()
            },
        )),
        Arc::new(
            crate::chat_event_log::ChatEventLog::open(
                temp.path().join("chat-events"),
                crate::chat_event_log::ChatEventRetention::default(),
            )
            .map_err(|error| error.to_string())?,
        ),
        crate::product_data_io::ProductDataIoService::new(),
    )?;
    let process_governor = super::super::executor::process_execution_governor();
    assert!(Arc::ptr_eq(&service.governor, &process_governor));
    assert!(Arc::ptr_eq(
        &service.governor.shell_semaphore(),
        &process_governor.shell_semaphore()
    ));
    Ok(())
}

fn command_cell_watch(execution_id: &str, cell_id: &str) -> CommandCellWatchResult {
    CommandCellWatchResult {
        receipt: CommandCellWatchReceipt {
            execution_id: execution_id.to_string(),
            watch_generation: 1,
            cell_id: cell_id.to_string(),
            workspace_id: "global".to_string(),
            conversation_id: "conversation".to_string(),
            run_id: None,
            root_turn_id: "root-message".to_string(),
            state: CommandCellWatchState::Settled,
            started_at: chrono::Utc::now(),
            settled_at: Some(chrono::Utc::now()),
        },
        cell: terminal_cell(cell_id),
    }
}

async fn wait_for_chat_cell_terminal(
    service: &CommandCellRuntimeService,
    conversation_id: &str,
    root_turn_id: &str,
    cell_id: &str,
) -> Result<BackgroundCellState, String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let replay = service
                .chat_events
                .replay("global", Some(conversation_id), root_turn_id, 0)
                .map_err(|error| error.to_string())?;
            if let Some(cell) = find_chat_cell_fact(&replay.events, cell_id, true) {
                return Ok::<BackgroundCellState, String>(cell.clone());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| format!("cell {cell_id} did not reach durable terminal"))?
}

async fn wait_for_command_cell_watch_ready(
    service: &CommandCellRuntimeService,
    workspace_id: &str,
    conversation_id: &str,
    root_turn_id: &str,
    cell_id: &str,
) -> Result<CommandCellWatchResult, String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let pending = service
                .chat_events
                .pending_command_cell_watches(workspace_id, conversation_id, root_turn_id)
                .map_err(|error| error.to_string())?;
            if let Some(result) = pending
                .into_iter()
                .find(|result| result.cell.cell_id == cell_id)
            {
                return Ok::<CommandCellWatchResult, String>(result);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| format!("cell {cell_id} did not publish CommandCellWatch Ready"))?
}

async fn wait_for_live_cell_owner_retired(
    service: &CommandCellRuntimeService,
    key: &CommandCellWatchKey,
) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while service.owns_active_cell(key) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| format!("live owner for cell {} was not retired", key.cell_id))
}

fn recovery_barrier() -> (
    CommandCellWatchRecoveryTestBarrier,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    (
        CommandCellWatchRecoveryTestBarrier {
            entered: entered_tx,
            release: release_rx,
        },
        entered_rx,
        release_tx,
    )
}

fn started_barrier() -> (
    CommandCellWatchStartedTestBarrier,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    (
        CommandCellWatchStartedTestBarrier {
            entered: entered_tx,
            release: release_rx,
        },
        entered_rx,
        release_tx,
    )
}

fn watch_snapshot_barrier() -> (
    CommandCellWatchSnapshotTestBarrier,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    (
        CommandCellWatchSnapshotTestBarrier {
            entered: entered_tx,
            release: release_rx,
        },
        entered_rx,
        release_tx,
    )
}

fn watch_lease_barrier() -> (
    CommandCellWatchLeaseTestBarrier,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    (
        CommandCellWatchLeaseTestBarrier {
            entered: entered_tx,
            release: release_rx,
        },
        entered_rx,
        release_tx,
    )
}

#[tokio::test]
async fn shutdown_closes_watch_admission_after_lease_before_active_insert() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
            .map_err(|error| error.to_string())?,
    );
    let registry = service.scoped(scope.clone(), Some(store.clone()));
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "sleep 30".to_string(),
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
    let (barrier, entered, release) = watch_lease_barrier();
    *service
        .command_cell_watch_lease_barrier
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(barrier);
    let watching_service = service.clone();
    let watching_scope = scope.clone();
    let watching_cell_id = cell_id.clone();
    let watching = tokio::spawn(async move {
        watching_service
            .watch_cell(
                &watching_scope,
                &ToolContext {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    turn_id: Some("turn".to_string()),
                    ..ToolContext::default()
                },
                &watching_cell_id,
                false,
            )
            .await
    });
    entered
        .await
        .map_err(|_| "watch did not reach its lease barrier".to_string())?;
    service.begin_shutdown()?;
    release
        .send(())
        .map_err(|_| "watch lease barrier receiver was dropped".to_string())?;
    let result = watching.await.map_err(|error| error.to_string())?;
    assert_eq!(result, Err(CommandCellError::Shutdown));
    service.shutdown().await?;
    Ok(())
}

async fn accepted_command_cell_watch_fixture(
    root: &std::path::Path,
) -> Result<
    (
        Arc<CommandCellRuntimeService>,
        CommandCellWatchReceipt,
        Arc<TaskRuntimeStore>,
    ),
    String,
> {
    let service = test_service(root)?;
    service.ensure_command_cell_watch_recovery().await?;
    let scope = crate::workspace::WorkspaceExecutionScope::global(root);
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(root.join("tasks"), "global")
            .map_err(|error| error.to_string())?,
    );
    let registry = service.scoped(scope.clone(), Some(store.clone()));
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "sleep 30".to_string(),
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
    let receipt = service
        .watch_cell(
            &scope,
            &ToolContext {
                conversation_id: Some("conversation".to_string()),
                message_id: Some("root-message".to_string()),
                turn_id: Some("turn".to_string()),
                ..ToolContext::default()
            },
            &cell_id,
            false,
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok((service, receipt, store))
}

#[tokio::test]
async fn boot_recovery_settles_only_the_preexisting_started_command_cell_watch()
-> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let result = command_cell_watch("boot-orphan", "boot-cell");
    let acknowledgement = CommandCellWatchAcknowledgement {
        execution_id: result.receipt.execution_id.clone(),
        watch_generation: result.receipt.watch_generation,
        cell_id: result.receipt.cell_id.clone(),
        workspace_id: result.receipt.workspace_id.clone(),
        conversation_id: result.receipt.conversation_id.clone(),
        root_turn_id: result.receipt.root_turn_id.clone(),
        acknowledged_turn_id: "orphan-turn".to_string(),
        outcome: CommandCellWatchDeliveryOutcome::OutcomeUnknown,
    };
    service
        .chat_events
        .append(
            "global",
            Some("conversation"),
            "root-message",
            crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
                result: Box::new(result),
            },
        )
        .map_err(|error| error.to_string())?;
    service
        .chat_events
        .append(
            "global",
            Some("conversation"),
            "root-message",
            crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted {
                acknowledgement: acknowledgement.clone(),
            },
        )
        .map_err(|error| error.to_string())?;

    service.ensure_command_cell_watch_recovery().await?;
    let replay = service
        .chat_events
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    assert!(replay.events.iter().any(|event| matches!(
        &event.payload,
        crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement: ack }
            if ack == &acknowledgement
    )));
    Ok(())
}

#[tokio::test]
async fn publish_waits_for_boot_recovery_readiness() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    service.ensure_command_cell_watch_recovery().await?;
    let (barrier, entered, release) = recovery_barrier();
    service
        .reset_command_cell_watch_recovery_for_test(Some(barrier))
        .await;
    let publisher = service.clone();
    let publishing = tokio::spawn(async move {
        publisher
            .publish_command_cell_watch(command_cell_watch("blocked-publish", "blocked-cell"))
            .await
    });
    entered
        .await
        .map_err(|_| "CommandCellWatch recovery did not reach its barrier".to_string())?;
    let replay = service
        .chat_events
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    assert!(replay.events.is_empty());
    release
        .send(())
        .map_err(|_| "CommandCellWatch recovery release was dropped".to_string())?;
    publishing.await.map_err(|error| error.to_string())??;
    let replay = service
        .chat_events
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    assert!(replay.events.iter().any(|event| matches!(
        event.payload,
        crate::chat_driver::ChatDriverEvent::CommandCellWatchReady { .. }
    )));
    Ok(())
}

#[tokio::test]
async fn per_turn_projection_never_acknowledges_a_live_started_delivery() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    service.ensure_command_cell_watch_recovery().await?;
    let result = command_cell_watch("live-started", "live-cell");
    let mut acknowledgement = CommandCellWatchAcknowledgement {
        execution_id: result.receipt.execution_id.clone(),
        watch_generation: result.receipt.watch_generation,
        cell_id: result.receipt.cell_id.clone(),
        workspace_id: result.receipt.workspace_id.clone(),
        conversation_id: result.receipt.conversation_id.clone(),
        root_turn_id: result.receipt.root_turn_id.clone(),
        acknowledged_turn_id: "live-turn".to_string(),
        outcome: CommandCellWatchDeliveryOutcome::OutcomeUnknown,
    };
    for event in [
        crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
            result: Box::new(result),
        },
        crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted {
            acknowledgement: acknowledgement.clone(),
        },
    ] {
        service
            .chat_events
            .append("global", Some("conversation"), "root-message", event)
            .map_err(|error| error.to_string())?;
    }
    assert!(
        service
            .project_pending_command_cell_watches("global", "conversation", "another-turn")
            .await?
            .is_none()
    );
    let replay = service
        .chat_events
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    assert!(!replay.events.iter().any(|event| matches!(
        event.payload,
        crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { .. }
    )));

    acknowledgement.outcome = CommandCellWatchDeliveryOutcome::Drained;
    service
        .chat_events
        .append(
            "global",
            Some("conversation"),
            "root-message",
            crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged {
                acknowledgement: acknowledgement.clone(),
            },
        )
        .map_err(|error| error.to_string())?;
    let replay = service
        .chat_events
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    assert_eq!(
        replay
            .events
            .iter()
            .filter(|event| matches!(
                &event.payload,
                crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement: ack }
                    if ack == &acknowledgement
            ))
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn shutdown_after_delivery_started_is_acknowledged_by_the_publish_owner() -> Result<(), String>
{
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    service.ensure_command_cell_watch_recovery().await?;
    let turns = crate::foreground_turn::ForegroundTurnControl::default();
    let lease = turns
        .begin(
            crate::foreground_turn::ForegroundTurnSurface::Gui,
            "conversation",
            "root-message",
        )
        .map_err(|error| error.to_string())?;
    service.bind_foreground_turns(turns);
    let agent = crate::agent_handle::AgentHandle::new(
        echo_agent::agent::ReactAgentBuilder::new()
            .model("command_cell_watch-shutdown-test")
            .build()
            .map_err(|error| error.to_string())?,
    );
    service.bind_agent("global", "conversation", &agent);
    let (barrier, entered, release) = started_barrier();
    *service
        .command_cell_watch_started_barrier
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(barrier);
    let publisher = service.clone();
    let publishing = tokio::spawn(async move {
        publisher
            .publish_command_cell_watch(command_cell_watch("shutdown-started", "shutdown-cell"))
            .await
    });
    entered
        .await
        .map_err(|_| "publish owner did not persist DeliveryStarted".to_string())?;
    service.begin_shutdown()?;
    release
        .send(())
        .map_err(|_| "publish owner Started barrier was dropped".to_string())?;
    publishing.await.map_err(|error| error.to_string())??;
    let replay = service
        .chat_events
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    assert!(replay.events.iter().any(|event| matches!(
        &event.payload,
        crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement }
            if acknowledgement.execution_id == "shutdown-started"
                && acknowledgement.outcome == CommandCellWatchDeliveryOutcome::OutcomeUnknown
    )));
    lease.settle(crate::chat_driver::TurnOutcome::Cancelled);
    service.shutdown().await
}

#[tokio::test]
async fn accepted_command_cell_watch_drains_framework_terminal_and_persists_ready_during_shutdown()
-> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let (service, receipt, _store) = accepted_command_cell_watch_fixture(temp.path()).await?;
    service.begin_shutdown()?;
    service.shutdown().await?;
    let replay = service
        .chat_events
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    assert!(replay.events.iter().any(|event| matches!(
        &event.payload,
        crate::chat_driver::ChatDriverEvent::CommandCellWatchReady { result }
            if result.receipt.execution_id == receipt.execution_id
                && result.cell.phase.is_terminal()
                && result.cell.terminal_cause.is_some()
    )));
    Ok(())
}

#[tokio::test]
async fn accepted_command_cell_watch_publication_failure_becomes_shutdown_debt()
-> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let (service, receipt, _store) = accepted_command_cell_watch_fixture(temp.path()).await?;
    service
        .reset_command_cell_watch_recovery_for_test(None)
        .await;
    service.begin_shutdown()?;
    let error = service
        .shutdown()
        .await
        .err()
        .ok_or_else(|| "CommandCellWatch publication debt was silently accepted".to_string())?;
    assert!(error.contains("command-cell projection debt"));
    assert!(
        service
            .projection_diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.cell_id == receipt.execution_id)
    );
    Ok(())
}

#[tokio::test]
async fn recovery_failure_retries_and_shutdown_joins_the_owned_recovery() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    service.ensure_command_cell_watch_recovery().await?;
    service
        .reset_command_cell_watch_recovery_for_test(None)
        .await;
    service.fail_next_command_cell_watch_recovery_for_test();
    assert!(service.ensure_command_cell_watch_recovery().await.is_err());
    service.ensure_command_cell_watch_recovery().await?;

    let (barrier, entered, release) = recovery_barrier();
    service
        .reset_command_cell_watch_recovery_for_test(Some(barrier))
        .await;
    let recovering_service = service.clone();
    let recovering = tokio::spawn(async move {
        recovering_service
            .ensure_command_cell_watch_recovery()
            .await
    });
    entered
        .await
        .map_err(|_| "shutdown recovery did not reach its barrier".to_string())?;
    service.begin_shutdown()?;
    let shutdown_service = service.clone();
    let shutdown = tokio::spawn(async move { shutdown_service.shutdown().await });
    tokio::task::yield_now().await;
    assert!(!shutdown.is_finished());
    release
        .send(())
        .map_err(|_| "shutdown recovery release was dropped".to_string())?;
    recovering.await.map_err(|error| error.to_string())??;
    shutdown.await.map_err(|error| error.to_string())?
}

#[tokio::test]
async fn command_cell_watch_ready_is_idempotent_and_acknowledgement_clears_pending()
-> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let result = command_cell_watch("command_cell_watch-execution", "cell-ready");
    let event = || crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
        result: Box::new(result.clone()),
    };
    let first = service
        .chat_events
        .append("global", Some("conversation"), "root-message", event())
        .map_err(|error| error.to_string())?;
    let duplicate = service
        .chat_events
        .append("global", Some("conversation"), "root-message", event())
        .map_err(|error| error.to_string())?;
    assert_eq!(first.event_id, duplicate.event_id);
    let pending = service
        .chat_events
        .pending_command_cell_watches("global", "conversation", "root-message")
        .map_err(|error| error.to_string())?;
    assert_eq!(pending, vec![result.clone()]);
    assert_eq!(
        pending.first().map(|result| result.cell.phase),
        Some(BackgroundCellPhase::Succeeded)
    );

    let acknowledgement = CommandCellWatchAcknowledgement {
        execution_id: result.receipt.execution_id.clone(),
        watch_generation: result.receipt.watch_generation,
        cell_id: result.receipt.cell_id.clone(),
        workspace_id: result.receipt.workspace_id.clone(),
        conversation_id: result.receipt.conversation_id.clone(),
        root_turn_id: result.receipt.root_turn_id.clone(),
        acknowledged_turn_id: "next-turn".to_string(),
        outcome: CommandCellWatchDeliveryOutcome::Drained,
    };
    service
        .chat_events
        .append(
            "global",
            Some("conversation"),
            "root-message",
            crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted {
                acknowledgement: acknowledgement.clone(),
            },
        )
        .map_err(|error| error.to_string())?;
    service
        .chat_events
        .append(
            "global",
            Some("conversation"),
            "root-message",
            crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement },
        )
        .map_err(|error| error.to_string())?;
    let pending = service
        .chat_events
        .pending_command_cell_watches("global", "conversation", "root-message")
        .map_err(|error| error.to_string())?;
    assert!(pending.is_empty());
    Ok(())
}

#[test]
fn dedicated_surface_projection_preserves_typed_runtime_truth() {
    let result = command_cell_watch("command_cell_watch-surface", "cell-surface");
    let ready = crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
        result: Box::new(result.clone()),
    };
    assert_eq!(
        project_command_cell_watch_surface_event(&ready),
        Some(CommandCellWatchSurfaceProjection::Ready {
            execution_id: "command_cell_watch-surface".to_string(),
            cell_id: "cell-surface".to_string(),
            phase: BackgroundCellPhase::Succeeded,
            terminal_cause: Some(BackgroundCellTerminalCause::Exited),
            exit_code: Some(0),
            artifact_status: BackgroundCellArtifactStatus::BelowThreshold,
        })
    );
    let acknowledgement = crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged {
        acknowledgement: CommandCellWatchAcknowledgement {
            execution_id: result.receipt.execution_id,
            watch_generation: 1,
            cell_id: result.cell.cell_id,
            workspace_id: "global".to_string(),
            conversation_id: "conversation".to_string(),
            root_turn_id: "root-message".to_string(),
            acknowledged_turn_id: "safe-turn".to_string(),
            outcome: CommandCellWatchDeliveryOutcome::Drained,
        },
    };
    assert_eq!(
        project_command_cell_watch_surface_event(&acknowledgement),
        Some(CommandCellWatchSurfaceProjection::Acknowledged {
            execution_id: "command_cell_watch-surface".to_string(),
            cell_id: "cell-surface".to_string(),
            acknowledged_turn_id: "safe-turn".to_string(),
            outcome: CommandCellWatchDeliveryOutcome::Drained,
        })
    );
}

#[test]
fn unacknowledged_command_cell_watch_ready_pins_its_retained_segment() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service_with_retention(
        temp.path(),
        crate::chat_event_log::ChatEventRetention {
            segment_rollover_bytes: 1,
            max_segments: 2,
            max_replay_events: 128,
        },
    )?;
    let result = command_cell_watch("command_cell_watch-pinned", "cell-pinned");
    service
        .chat_events
        .append(
            "global",
            Some("conversation"),
            "root-message",
            crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
                result: Box::new(result.clone()),
            },
        )
        .map_err(|error| error.to_string())?;
    for index in 0..12 {
        service
            .chat_events
            .append(
                "global",
                Some("conversation"),
                "root-message",
                crate::chat_driver::ChatDriverEvent::ExecutionPath {
                    observed_path: format!("chat-{index}"),
                },
            )
            .map_err(|error| error.to_string())?;
    }
    let pending = service
        .chat_events
        .pending_command_cell_watches("global", "conversation", "root-message")
        .map_err(|error| error.to_string())?;
    assert_eq!(pending, vec![result]);
    Ok(())
}

#[tokio::test]
async fn next_turn_projection_delivers_and_acknowledges_pending_results() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let result = command_cell_watch("command_cell_watch-next-turn", "cell-next-turn");
    service
        .chat_events
        .append(
            "global",
            Some("conversation"),
            "root-message",
            crate::chat_driver::ChatDriverEvent::CommandCellWatchReady {
                result: Box::new(result.clone()),
            },
        )
        .map_err(|error| error.to_string())?;

    let projection = service
        .project_pending_command_cell_watches("global", "conversation", "next-turn")
        .await?
        .ok_or_else(|| "pending CommandCellWatch result was not projected".to_string())?;
    assert!(projection.contains("command_cell_watch-next-turn"));
    assert!(projection.contains("\"phase\":\"succeeded\""));
    let pending = service
        .chat_events
        .pending_command_cell_watches_for_conversation("global", "conversation")
        .map_err(|error| error.to_string())?;
    assert!(pending.is_empty());
    assert!(
        service
            .project_pending_command_cell_watches("global", "conversation", "later-turn")
            .await?
            .is_none()
    );
    let replay = service
        .chat_events
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    assert!(replay.events.iter().any(|event| matches!(
        &event.payload,
        crate::chat_driver::ChatDriverEvent::CommandCellWatchDeliveryStarted { .. }
    )));
    assert!(replay.events.iter().any(|event| matches!(
        &event.payload,
        crate::chat_driver::ChatDriverEvent::CommandCellWatchAcknowledged { acknowledgement }
            if acknowledgement.outcome == CommandCellWatchDeliveryOutcome::OutcomeUnknown
    )));
    Ok(())
}

#[tokio::test]
async fn exact_command_cell_watch_interrupt_does_not_stop_its_cell() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
            .map_err(|error| error.to_string())?,
    );
    let registry = service.scoped(
        crate::workspace::WorkspaceExecutionScope::global(temp.path()),
        Some(store.clone()),
    );
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "sleep 30".to_string(),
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
    let key = CommandCellWatchKey {
        access_scope: None,
        run_store_id: None,
        workspace_id: "global".to_string(),
        conversation_id: "conversation".to_string(),
        run_id: None,
        root_turn_id: "root-message".to_string(),
        current_turn_id: None,
        cell_id: cell_id.clone(),
    };
    let receipt = CommandCellWatchReceipt {
        execution_id: "command_cell_watch-interrupt".to_string(),
        watch_generation: 1,
        cell_id: cell_id.clone(),
        workspace_id: "global".to_string(),
        conversation_id: "conversation".to_string(),
        run_id: None,
        root_turn_id: "root-message".to_string(),
        state: CommandCellWatchState::Started,
        started_at: chrono::Utc::now(),
        settled_at: None,
    };
    let cancel = echo_agent::agent::CancellationToken::new();
    service
        .command_cell_watches
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .active
        .insert(
            key,
            ActiveCommandCellWatch {
                receipt: receipt.clone(),
                cancel: cancel.clone(),
            },
        );

    let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
    let context = ToolContext {
        conversation_id: Some("conversation".into()),
        message_id: Some("root-message".into()),
        ..ToolContext::default()
    };
    assert!(
        service
            .interrupt_command_cell_watch(&scope, &context, &receipt.execution_id, 2)
            .await
            .is_err()
    );
    assert!(!cancel.is_cancelled());
    service
        .interrupt_command_cell_watch(&scope, &context, &receipt.execution_id, 1)
        .await?;
    assert!(cancel.is_cancelled());
    let cell = registry
        .wait(&cell_id, 0, 0)
        .await
        .map_err(|error| error.to_string())?;
    assert!(!cell.snapshot.phase.is_terminal());
    registry.stop(&cell_id);
    Ok(())
}

#[tokio::test]
async fn agent_command_cells_require_the_original_session() -> anyhow::Result<()> {
    use crate::chat_resources::{ChatResources, ChatToolExecutionScope};
    use crate::workspace::WorkspaceExecutionScope;
    use echo_agent::agent::EventIdentity;
    use echo_agent::memory::{
        ConversationStore, EnsureConversationProjectionRequest, NewConversation,
        SqliteConversationStore,
    };

    struct SilentSink;
    impl crate::chat_driver::ChatSink for SilentSink {
        fn on_event(&self, _: crate::chat_driver::ChatDriverEvent) -> bool {
            true
        }
    }

    let root = tempfile::tempdir()?;
    let service = test_service(root.path()).map_err(anyhow::Error::msg)?;
    let store = Arc::new(TaskRuntimeStore::open_for_workspace(
        root.path().join("task"),
        "global",
    )?);
    let lifetime = store.test_resource_scope();
    let execution_scope = WorkspaceExecutionScope::global(root.path());
    let sandbox = Arc::new(echo_agent::sandbox::LocalSandbox::new(
        echo_agent::sandbox::LocalConfig {
            enable_os_sandbox: false,
            ..Default::default()
        },
    ));
    let registry = service.scoped_for_agent(execution_scope.clone(), Some(store.clone()), sandbox);
    let database = store
        .sqlite_database()
        .ok_or_else(|| anyhow::anyhow!("missing database"))?;
    let conversations = SqliteConversationStore::from_database(database)?;
    let context = async |conversation: &str, turn: &str| {
        let authority = conversations
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: NewConversation {
                    conversation_id: conversation.into(),
                    user_id: "fixture".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?
            .authority;
        let scope = ChatToolExecutionScope::capture_root(
            Arc::new(ChatResources {
                notification_source: None,
                execution_scope: execution_scope.clone(),
                workspace_io_receipt: None,
                pool: None,
                store: Some(store.clone()),
                sink: Arc::new(SilentSink),
                webhook_emitter: None,
                conv_id: Some(conversation.into()),
                root_message_id: turn.into(),
                attachments: Vec::new(),
                cancel: echo_agent::agent::CancellationToken::new(),
                review_integration: None,
                memory_generation: None,
                human_loop_provider: None,
            }),
            EventIdentity::for_chat(Some(conversation.into()), turn, turn, None)?,
        )
        .map_err(anyhow::Error::msg)?;
        scope.pin_conversation_authority(&authority)?;
        Ok::<_, anyhow::Error>(ToolContext {
            tool_execution_scope: Some(scope),
            conversation_id: Some(conversation.into()),
            turn_id: Some(turn.into()),
            message_id: Some(turn.into()),
            ..Default::default()
        })
    };
    let result = async {
        let owner = context("owner", "original-turn").await?;
        let next = context("owner", "next-turn").await?;
        let other = context("other", "other-turn").await?;
        let cell = owner
            .tool_execution_scope
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no owner scope"))?
            .scope(
                &owner,
                Box::pin(async {
                    let launch = registry
                        .launch(CommandCellRequest {
                            command: "sleep 30".into(),
                            owner: CommandCellOwner {
                                conversation_id: owner.conversation_id.clone(),
                                message_id: owner.message_id.clone(),
                                ..Default::default()
                            },
                            ..Default::default()
                        })
                        .await
                        .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?;
                    Ok(ToolResult::success(launch.cell_id))
                }),
            )
            .await?
            .output;
        let mut agent = echo_agent::agent::ReactAgentBuilder::new()
            .model("cell-isolation-fixture")
            .llm_client(Arc::new(echo_agent::testing::MockLlmClient::new()))
            .command_cells(registry.clone())
            .build()
            .map_err(anyhow::Error::msg)?;
        install_watch_cell_tool(&mut agent, service.clone(), execution_scope.clone());
        let manager = agent.tool_manager();
        let call = async |tool: &str, args: serde_json::Value, source: &ToolContext| {
            let mut context = source.clone();
            context.call_id = Some(uuid::Uuid::new_v4().to_string());
            context.canonical_invocation = Some(Arc::new(echo_agent::agent::ToolInvocation {
                requested_name: tool.into(),
                requested_args: args.clone(),
                name: tool.into(),
                args: args.clone(),
                rewrites: Vec::new(),
            }));
            manager
                .execute_tool_with_context(tool, serde_json::from_value(args)?, &context)
                .await
        };
        let cell_args = json!({"cell_id": cell});
        let watch = call("watch_cell", cell_args.clone(), &owner).await?;
        assert!(watch.success, "{watch:?}");
        let watch: CommandCellWatchReceipt = serde_json::from_str(&watch.output)?;
        let interrupt = json!({
            "execution_id": watch.execution_id,
            "expected_generation": watch.watch_generation
        });
        let wait = json!({"cell_id": cell, "yield_time_ms": 0});
        let listed = call("list_cells", json!({}), &other).await?;
        assert!(listed.success && !listed.output.contains(&cell));
        for (tool, arguments) in [
            ("wait", wait.clone()),
            ("stop_cell", cell_args.clone()),
            ("watch_cell", cell_args.clone()),
            ("interrupt_command_cell_watch", interrupt.clone()),
        ] {
            let denied = call(tool, arguments, &other).await?;
            assert!(
                !denied.success,
                "{tool} returned success for a different session"
            );
        }
        let listed = call("list_cells", json!({}), &next).await?;
        assert!(listed.success && listed.output.contains(&cell));
        assert!(
            call("interrupt_command_cell_watch", interrupt, &next)
                .await?
                .success
        );
        let waited = call("wait", wait, &next).await?;
        let delta: CommandCellDelta = serde_json::from_value(
            waited
                .data
                .ok_or_else(|| anyhow::anyhow!("missing own cell result"))?,
        )?;
        assert!(!delta.snapshot.phase.is_terminal());
        assert!(call("stop_cell", cell_args, &next).await?.success);
        let ready =
            wait_for_command_cell_watch_ready(&service, "global", "owner", "original-turn", &cell)
                .await
                .map_err(anyhow::Error::msg)?;
        assert_eq!(ready.receipt.state, CommandCellWatchState::Cancelled);
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let shutdown = service.shutdown().await;
    drop(lifetime);
    result?;
    shutdown.map_err(anyhow::Error::msg)?;
    Ok(())
}

#[tokio::test]
async fn completed_before_watch_dispatches_once_and_reuses_stable_receipt() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
            .map_err(|error| error.to_string())?,
    );
    let registry = service.scoped(scope.clone(), Some(store.clone()));
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "printf completed-before-watch".to_string(),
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
    let terminal =
        wait_for_chat_cell_terminal(&service, "conversation", "root-message", &cell_id).await?;
    assert_eq!(terminal.phase, BackgroundCellPhase::Succeeded);
    let key = CommandCellWatchKey {
        access_scope: None,
        run_store_id: None,
        workspace_id: "global".to_string(),
        conversation_id: "conversation".to_string(),
        run_id: None,
        root_turn_id: "root-message".to_string(),
        current_turn_id: Some("turn".to_string()),
        cell_id: cell_id.clone(),
    };
    wait_for_live_cell_owner_retired(&service, &key).await?;
    assert!(!service.owns_active_cell(&key));

    let context = ToolContext {
        conversation_id: Some("conversation".to_string()),
        message_id: Some("root-message".to_string()),
        turn_id: Some("turn".to_string()),
        ..ToolContext::default()
    };
    let receipt = service
        .watch_cell(&scope, &context, &cell_id, false)
        .await
        .map_err(|error| error.to_string())?;
    let ready = wait_for_command_cell_watch_ready(
        &service,
        "global",
        "conversation",
        "root-message",
        &cell_id,
    )
    .await?;
    assert_eq!(ready.receipt.execution_id, receipt.execution_id);
    assert_eq!(ready.cell.cell_id, terminal.cell_id);
    assert_eq!(ready.cell.phase, terminal.phase);
    assert_eq!(ready.cell.terminal_cause, terminal.terminal_cause);
    assert_eq!(ready.cell.exit_code, terminal.exit_code);
    assert_eq!(ready.cell.output_excerpt, terminal.output_excerpt);

    let repeated = service
        .watch_cell(&scope, &context, &cell_id, false)
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(repeated.execution_id, receipt.execution_id);
    assert_eq!(repeated.watch_generation, receipt.watch_generation);
    let replay = service
        .chat_events
        .replay("global", Some("conversation"), "root-message", 0)
        .map_err(|error| error.to_string())?;
    assert_eq!(
        replay
            .events
            .iter()
            .filter(|event| matches!(
                &event.payload,
                crate::chat_driver::ChatDriverEvent::CommandCellWatchReady { result }
                    if result.cell.cell_id == cell_id
            ))
            .count(),
        1
    );
    assert_eq!(
        replay
            .events
            .iter()
            .filter(|event| matches!(
                &event.payload,
                crate::chat_driver::ChatDriverEvent::CommandCellSettled { cell }
                    if cell.cell_id == cell_id
            ))
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn completed_cell_cross_owner_rejects_without_dispatch_or_ready() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
            .map_err(|error| error.to_string())?,
    );
    let registry = service.scoped(scope.clone(), Some(store.clone()));
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "printf exact-owner".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("owner-conversation".to_string()),
                message_id: Some("owner-root".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .map(|receipt| receipt.cell_id)
        .map_err(|error| error.to_string())?;
    wait_for_chat_cell_terminal(&service, "owner-conversation", "owner-root", &cell_id).await?;
    wait_for_live_cell_owner_retired(
        &service,
        &CommandCellWatchKey {
            access_scope: None,
            run_store_id: None,
            workspace_id: "global".to_string(),
            conversation_id: "owner-conversation".to_string(),
            run_id: None,
            root_turn_id: "owner-root".to_string(),
            current_turn_id: None,
            cell_id: cell_id.clone(),
        },
    )
    .await?;
    let error = service
        .watch_cell(
            &scope,
            &ToolContext {
                conversation_id: Some("other-conversation".to_string()),
                message_id: Some("other-root".to_string()),
                turn_id: Some("other-turn".to_string()),
                ..ToolContext::default()
            },
            &cell_id,
            false,
        )
        .await
        .err()
        .ok_or_else(|| "cross-owner watch unexpectedly succeeded".to_string())?;
    assert!(error.to_string().contains("exact cell owner scope"));
    let replay = service
        .chat_events
        .replay("global", Some("other-conversation"), "other-root", 0)
        .map_err(|error| error.to_string())?;
    assert!(!replay.events.iter().any(|event| matches!(
        event.payload,
        crate::chat_driver::ChatDriverEvent::CommandCellWatchReady { .. }
    )));
    Ok(())
}

#[tokio::test]
async fn task_run_watch_owner_uses_full_durable_identity() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
            .map_err(|error| error.to_string())?,
    );
    store
        .create_run(
            "run",
            "workspace",
            "conversation",
            "original-root",
            DomainProfile::AiCoding,
            "goal",
            "task",
            AttendedMode::Attended,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run("run", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
    let scope = crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path());
    let registry = service.scoped(scope.clone(), Some(store.clone()));
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "printf resumed-run-cell".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                run_id: Some("run".to_string()),
                turn_id: Some("owned-turn".to_string()),
                message_id: Some("original-root".to_string()),
                execution_id: Some("execution".to_string()),
                call_id: Some("call".to_string()),
            },
            ..Default::default()
        })
        .await
        .map(|receipt| receipt.cell_id)
        .map_err(|error| error.to_string())?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let cells = store
                .list_background_cells("run")
                .map_err(|error| error.to_string())?;
            if cells
                .iter()
                .any(|cell| cell.cell_id == cell_id && !cell.is_active())
            {
                return Ok::<(), String>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "TaskRun cell did not reach durable terminal".to_string())??;

    let context = ToolContext {
        conversation_id: Some("conversation".to_string()),
        run_id: Some("run".to_string()),
        message_id: Some("original-root".to_string()),
        turn_id: Some("owned-turn".to_string()),
        ..ToolContext::default()
    };
    let wrong_turn = ToolContext {
        turn_id: Some("other-current-turn".to_string()),
        ..context.clone()
    };
    let error = service
        .watch_cell(&scope, &wrong_turn, &cell_id, false)
        .await
        .err()
        .ok_or_else(|| "mismatched TaskRun turn unexpectedly resolved".to_string())?;
    assert!(error.to_string().contains("exact cell owner scope"));
    let receipt = service
        .watch_cell(&scope, &context, &cell_id, false)
        .await
        .map_err(|error| error.to_string())?;
    let error = service
        .watch_cell(&scope, &wrong_turn, &cell_id, false)
        .await
        .err()
        .ok_or_else(|| "mismatched turn reused the active receipt".to_string())?;
    assert!(error.to_string().contains("exact cell owner scope"));
    let duplicate = service
        .watch_cell(&scope, &context, &cell_id, false)
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(duplicate.execution_id, receipt.execution_id);
    assert_eq!(duplicate.watch_generation, receipt.watch_generation);
    let ready = wait_for_command_cell_watch_ready(
        &service,
        scope.workspace_id(),
        "conversation",
        "original-root",
        &cell_id,
    )
    .await?;
    assert_eq!(ready.receipt.execution_id, receipt.execution_id);
    assert_eq!(ready.cell.turn_id.as_deref(), Some("owned-turn"));
    Ok(())
}

#[tokio::test]
async fn watch_rechecks_durable_terminal_after_live_owner_retires() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
            .map_err(|error| error.to_string())?,
    );
    let registry = service.scoped(scope.clone(), Some(store.clone()));
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "sleep 0.2; printf snapshot-watch-race".to_string(),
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
    let key = CommandCellWatchKey {
        access_scope: None,
        run_store_id: None,
        workspace_id: "global".to_string(),
        conversation_id: "conversation".to_string(),
        run_id: None,
        root_turn_id: "root-message".to_string(),
        current_turn_id: None,
        cell_id: cell_id.clone(),
    };
    assert!(service.owns_active_cell(&key));
    let (barrier, entered, release) = watch_snapshot_barrier();
    *service
        .command_cell_watch_snapshot_barrier
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(barrier);
    let watching_service = service.clone();
    let watching_scope = scope.clone();
    let watching_cell_id = cell_id.clone();
    let watching = tokio::spawn(async move {
        watching_service
            .watch_cell(
                &watching_scope,
                &ToolContext {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    turn_id: Some("turn".to_string()),
                    ..ToolContext::default()
                },
                &watching_cell_id,
                false,
            )
            .await
    });
    entered
        .await
        .map_err(|_| "watch did not reach its durable snapshot barrier".to_string())?;
    wait_for_chat_cell_terminal(&service, "conversation", "root-message", &cell_id).await?;
    wait_for_live_cell_owner_retired(&service, &key).await?;
    release
        .send(())
        .map_err(|_| "watch snapshot barrier receiver was dropped".to_string())?;
    let receipt = watching
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let ready = wait_for_command_cell_watch_ready(
        &service,
        "global",
        "conversation",
        "root-message",
        &cell_id,
    )
    .await?;
    assert_eq!(ready.receipt.execution_id, receipt.execution_id);
    assert_eq!(ready.cell.phase, BackgroundCellPhase::Succeeded);
    Ok(())
}

#[tokio::test]
async fn watch_observation_pins_terminal_across_history_churn() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service_with_command_history(temp.path(), 1)?;
    let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
            .map_err(|error| error.to_string())?,
    );
    let registry = service.scoped(scope.clone(), Some(store.clone()));
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "printf retained-before-churn".to_string(),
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
    wait_for_chat_cell_terminal(&service, "conversation", "root-message", &cell_id).await?;
    let key = CommandCellWatchKey {
        access_scope: None,
        run_store_id: None,
        workspace_id: "global".to_string(),
        conversation_id: "conversation".to_string(),
        run_id: None,
        root_turn_id: "root-message".to_string(),
        current_turn_id: None,
        cell_id: cell_id.clone(),
    };
    wait_for_live_cell_owner_retired(&service, &key).await?;

    let (barrier, entered, release) = watch_lease_barrier();
    *service
        .command_cell_watch_lease_barrier
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(barrier);
    let watching_service = service.clone();
    let watching_scope = scope.clone();
    let watching_cell_id = cell_id.clone();
    let watching = tokio::spawn(async move {
        watching_service
            .watch_cell(
                &watching_scope,
                &ToolContext {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some("root-message".to_string()),
                    turn_id: Some("turn".to_string()),
                    ..ToolContext::default()
                },
                &watching_cell_id,
                false,
            )
            .await
    });
    entered
        .await
        .map_err(|_| "watch did not acquire its observation before the barrier".to_string())?;

    for index in 0..4 {
        let root_turn_id = format!("churn-root-{index}");
        let churn_cell = registry
            .launch(CommandCellRequest {
                command: format!("printf churn-{index}"),
                owner: CommandCellOwner {
                    conversation_id: Some("conversation".to_string()),
                    message_id: Some(root_turn_id.clone()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .map(|receipt| receipt.cell_id)
            .map_err(|error| error.to_string())?;
        wait_for_chat_cell_terminal(&service, "conversation", &root_turn_id, &churn_cell).await?;
        wait_for_live_cell_owner_retired(
            &service,
            &CommandCellWatchKey {
                access_scope: None,
                run_store_id: None,
                workspace_id: "global".to_string(),
                conversation_id: "conversation".to_string(),
                run_id: None,
                root_turn_id,
                current_turn_id: None,
                cell_id: churn_cell,
            },
        )
        .await?;
    }
    let retained = registry
        .wait(&cell_id, 0, 0)
        .await
        .map_err(|error| error.to_string())?;
    assert!(retained.snapshot.phase.is_terminal());
    release
        .send(())
        .map_err(|_| "watch snapshot barrier receiver was dropped".to_string())?;
    let receipt = watching
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let ready = wait_for_command_cell_watch_ready(
        &service,
        "global",
        "conversation",
        "root-message",
        &cell_id,
    )
    .await?;
    assert_eq!(ready.receipt.execution_id, receipt.execution_id);
    Ok(())
}

#[tokio::test]
async fn deterministic_command_cell_watch_returns_receipt_and_retains_until_ready()
-> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let scope = crate::workspace::WorkspaceExecutionScope::global(temp.path());
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
            .map_err(|error| error.to_string())?,
    );
    let registry = service.scoped(scope.clone(), Some(store.clone()));
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "sleep 1; printf owned-command_cell_watch-result".to_string(),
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
    let context = ToolContext {
        conversation_id: Some("conversation".to_string()),
        message_id: Some("root-message".to_string()),
        turn_id: Some("turn".to_string()),
        ..ToolContext::default()
    };
    let started = std::time::Instant::now();
    let receipt = service
        .watch_cell(&scope, &context, &cell_id, false)
        .await
        .map_err(|error| error.to_string())?;
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(receipt.state, CommandCellWatchState::Started);
    let duplicate = service
        .watch_cell(&scope, &context, &cell_id, false)
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(duplicate.execution_id, receipt.execution_id);
    assert_eq!(duplicate.watch_generation, receipt.watch_generation);

    let pending = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let pending = service
                .chat_events
                .pending_command_cell_watches("global", "conversation", "root-message")
                .map_err(|error| error.to_string())?;
            if let Some(result) = pending.into_iter().next() {
                return Ok::<CommandCellWatchResult, String>(result);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "owned CommandCellWatch did not publish Ready".to_string())??;
    assert_eq!(pending.receipt.execution_id, receipt.execution_id);
    assert_eq!(pending.cell.phase, BackgroundCellPhase::Succeeded);
    assert!(
        service
            .command_cell_watches
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn explicit_run_cancel_stops_owned_cells_without_turn_token_coupling() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
            .map_err(|error| error.to_string())?,
    );
    store
        .create_run(
            "cancel-owned-cells",
            "workspace",
            "conversation",
            "message",
            DomainProfile::AiCoding,
            "cancel a background cell",
            "task",
            AttendedMode::Attended,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run("cancel-owned-cells", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
    let registry = service.scoped(
        crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
        Some(store.clone()),
    );
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "sleep 30".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                run_id: Some("cancel-owned-cells".to_string()),
                message_id: Some("message".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .map(|receipt| receipt.cell_id)
        .map_err(|error| error.to_string())?;

    assert_eq!(
        service.stop_run(store.command_cell_owner_id(), "cancel-owned-cells"),
        1
    );
    // CI runner 高负载时,取消传播可能超过单轮 wait 的预算,拿到 Running
    // 快照后直接断言会误报;轮询到 terminal 再断言,总预算 30s。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let phase = loop {
        let delta = service
            .inner
            .wait(&cell_id, 0, 1_000)
            .await
            .map_err(|error| error.to_string())?;
        if delta.snapshot.phase.is_terminal() {
            break delta.snapshot.phase;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "owned cell never reached a terminal phase after run cancel"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(phase, echo_agent::tools::cell::CommandCellPhase::Cancelled);
    use echo_agent::execution::{ExecutionStatus, ExecutionStore, TerminalStatus};
    let database = store
        .sqlite_database()
        .ok_or("missing execution database")?;
    let execution = echo_agent::sqlite::SqliteExecutionStore::new(database);
    let receipt = execution
        .receipt(&cell_id)
        .map_err(|error| error.to_string())?
        .ok_or("missing cancelled command receipt")?;
    assert_eq!(
        receipt.status,
        ExecutionStatus::Terminal(TerminalStatus::Cancelled)
    );
    assert!(receipt.cancel_requested);
    store.shutdown_operations().await?;
    service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn started_io_withdrawal_and_lost_observer_keep_the_original_launch_owner()
-> Result<(), String> {
    for withdraw in [true, false] {
        let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let service = test_service(temp.path())?;
        let store = Arc::new(
            TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
                .map_err(|e| e.to_string())?,
        );
        let registry = service.scoped(
            crate::workspace::WorkspaceExecutionScope::global(temp.path()),
            Some(store.clone()),
        );
        let (entered_send, entered) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        service.product_data_flow.service().install_test_barrier(
            "persist ordinary-chat command cell",
            entered_send,
            released,
        );
        let cancel = Arc::new(CancellationToken::new());
        let request = CommandCellRequest {
            command: "printf once >> effect".to_string(),
            working_dir: Some(temp.path().display().to_string()),
            admission: echo_agent::tools::cell::CommandCellAdmission {
                cancel: Some(cancel.clone()),
                deadline: None,
            },
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                message_id: Some("root".to_string()),
                execution_id: Some("execution".to_string()),
                call_id: Some("call".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let observer = tokio::spawn({
            let registry = registry.clone();
            let request = request.clone();
            async move { registry.launch(request).await }
        });
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        assert!(!temp.path().join("effect").exists());
        if withdraw {
            cancel.cancel();
        }
        observer.abort();
        assert!(observer.await.is_err_and(|error| error.is_cancelled()));
        release
            .send(())
            .map_err(|_| "Started I/O owner was lost".to_string())?;
        let result = tokio::time::timeout(Duration::from_secs(3), registry.launch(request.clone()))
            .await
            .map_err(|e| e.to_string())?;
        if withdraw {
            assert_eq!(result.err(), Some(CommandCellError::Cancelled));
            assert!(!temp.path().join("effect").exists());
        } else {
            let receipt = result.map_err(|e| e.to_string())?;
            let terminal =
                wait_for_chat_cell_terminal(&service, "conversation", "root", &receipt.cell_id)
                    .await?;
            assert_eq!(terminal.exit_code, Some(0));
            assert_eq!(
                std::fs::read_to_string(temp.path().join("effect")).map_err(|e| e.to_string())?,
                "once"
            );
            assert_eq!(
                registry.launch(request).await.map_err(|e| e.to_string())?,
                receipt
            );
        }
        service.shutdown().await?;
        store.shutdown_operations().await?;
    }
    Ok(())
}

#[tokio::test]
async fn ordinary_chat_terminal_debt_keeps_original_cell_and_shell_resource() -> Result<(), String>
{
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let service = test_service(temp.path())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
            .map_err(|e| e.to_string())?,
    );
    let registry = service.scoped(
        crate::workspace::WorkspaceExecutionScope::global(temp.path()),
        Some(store.clone()),
    );
    let held = service
        .governor
        .shell_semaphore()
        .acquire_owned()
        .await
        .map_err(|e| e.to_string())?;
    let receipt = registry
        .launch(CommandCellRequest {
            command: "printf chat-debt".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                message_id: Some("root".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .map_err(|e| e.to_string())?;
    // Started 已持久化；关闭原产品 I/O flow，迫使后续 Finished 真实失败。
    service.product_data_flow.settle(None);
    drop(held);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let retained = service
                .projection_degraded
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&receipt.cell_id)
                .is_some_and(|debt| {
                    debt._observation
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .is_some()
                });
            if retained {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(service.governor.shell_semaphore().available_permits(), 0);
    let terminal = registry
        .wait(&receipt.cell_id, 0, 0)
        .await
        .map_err(|e| e.to_string())?;
    assert!(terminal.snapshot.phase.is_terminal());
    assert_eq!(terminal.snapshot.exit_code, Some(0));
    assert!(terminal.new_output.contains("chat-debt"));
    let error = service
        .shutdown()
        .await
        .err()
        .ok_or_else(|| "shutdown lost terminal debt".to_string())?;
    assert!(error.contains("command-cell projection debt"));
    assert!(store.shutdown_operations().await.is_err());
    Ok(())
}

#[tokio::test]
async fn shutdown_waits_for_launch_admission_before_producer_registration() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(temp.path())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "global")
            .map_err(|error| error.to_string())?,
    );
    let registry = service.scoped(
        crate::workspace::WorkspaceExecutionScope::global(temp.path()),
        Some(store.clone()),
    );
    let held = service
        .governor
        .shell_semaphore()
        .acquire_owned()
        .await
        .map_err(|error| error.to_string())?;
    let (entered_send, entered) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    *service
        .launch_registration_barrier
        .lock()
        .map_err(|error| error.to_string())? = Some(CommandCellLaunchRegistrationTestBarrier {
        entered: entered_send,
        release: released,
    });
    let (closing_send, closing) = std::sync::mpsc::channel();
    *service
        .shutdown_registration_probe
        .lock()
        .map_err(|error| error.to_string())? = Some(closing_send);

    // 阻塞型测试屏障放在 Tokio blocking pool；实际 launch/shutdown 仍走原服务，
    // 不占用 async 执行线程，也不靠休眠猜测是否已越过关闭检查。
    let runtime = tokio::runtime::Handle::current();
    let launch = tokio::task::spawn_blocking(move || {
        runtime.block_on(registry.launch(CommandCellRequest {
            command: "printf must-not-start".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                message_id: Some("root".to_string()),
                execution_id: Some("registration-execution".to_string()),
                call_id: Some("registration-call".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }))
    });
    tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(2)))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("launch never crossed its admission check: {error}"))?;
    assert!(service.observers.is_empty());
    let runtime = tokio::runtime::Handle::current();
    let closing_service = service.clone();
    let mut shutdown =
        tokio::task::spawn_blocking(move || runtime.block_on(closing_service.shutdown()));
    tokio::task::spawn_blocking(move || closing.recv_timeout(Duration::from_secs(2)))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("shutdown never entered admission closure: {error}"))?;
    let early_shutdown = tokio::time::timeout(Duration::from_millis(100), &mut shutdown).await;
    let returned_before_registration = early_shutdown.is_ok();
    release
        .send(())
        .map_err(|error| format!("launch registration owner was lost: {error}"))?;
    let shutdown_result = match early_shutdown {
        Ok(result) => result,
        Err(_) => shutdown.await,
    };
    shutdown_result.map_err(|error| error.to_string())??;
    let launched = launch.await.map_err(|error| error.to_string())?;
    match launched {
        Ok(receipt) => {
            let terminal = service
                .inner
                .wait(&receipt.cell_id, 0, 0)
                .await
                .map_err(|error| error.to_string())?;
            assert!(terminal.snapshot.phase.is_terminal());
            assert_eq!(terminal.snapshot.exit_code, None);
        }
        Err(CommandCellError::Shutdown | CommandCellError::Cancelled) => {}
        Err(error) => return Err(format!("launch returned an unexpected failure: {error}")),
    }
    // 负控也先清理晚登记的原 producer，再对先前记录的关机结果作断言。
    service.observers.wait().await;
    assert!(service.observers.is_empty());
    drop(held);
    store.shutdown_operations().await?;
    assert!(
        !returned_before_registration,
        "shutdown returned while an admitted launch had not registered its original producer"
    );
    Ok(())
}

#[tokio::test]
async fn started_append_failure_executes_no_process_and_leaves_no_active_cell() -> Result<(), String>
{
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
            .map_err(|error| error.to_string())?,
    );
    store
        .create_run(
            "start-failure",
            "workspace",
            "conversation",
            "root-message",
            DomainProfile::AiCoding,
            "prove no side effect before Started",
            "task",
            AttendedMode::Attended,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run("start-failure", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    store.fail_next_cell_started_for_test();
    let service = test_service(temp.path())?;
    let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
    let registry = service.scoped(
        crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
        Some(store.clone()),
    );
    let side_effect = temp.path().join("must-not-exist");
    let result = registry
        .launch(CommandCellRequest {
            command: format!("touch {}", side_effect.display()),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                run_id: Some("start-failure".to_string()),
                message_id: Some("root-message".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
    assert!(matches!(result, Err(CommandCellError::Runtime { .. })));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!side_effect.exists());
    assert!(
        store
            .list_background_cells("start-failure")
            .map_err(|error| error.to_string())?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn committed_start_with_degraded_projection_aborts_and_repairs_terminal() -> Result<(), String>
{
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
            .map_err(|error| error.to_string())?,
    );
    store
        .create_run(
            "projection-failure",
            "workspace",
            "conversation",
            "root-message",
            DomainProfile::AiCoding,
            "repair committed start projection",
            "task",
            AttendedMode::Attended,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run("projection-failure", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    store.fail_next_cell_started_projection_for_test();
    let service = test_service(temp.path())?;
    let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
    let registry = service.scoped(
        crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
        Some(store.clone()),
    );
    let side_effect = temp.path().join("must-not-exist-after-degraded-projection");
    let result = registry
        .launch(CommandCellRequest {
            command: format!("touch {}", side_effect.display()),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                run_id: Some("projection-failure".to_string()),
                message_id: Some("root-message".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
    assert!(matches!(result, Err(CommandCellError::Runtime { .. })));

    let cell = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let cells = store
                .list_background_cells("projection-failure")
                .map_err(|error| error.to_string())?;
            if let Some(cell) = cells.into_iter().find(|cell| !cell.is_active()) {
                return Ok::<BackgroundCellState, String>(cell);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "committed start did not repair to terminal".to_string())??;
    assert!(!side_effect.exists());
    assert_eq!(cell.phase, BackgroundCellPhase::LaunchFailed);
    assert_eq!(
        cell.terminal_cause,
        Some(BackgroundCellTerminalCause::LaunchFailed)
    );
    let events = store
        .list_events("projection-failure", 0)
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
    Ok(())
}

#[tokio::test]
async fn terminal_persistence_failure_retains_owner_until_retry_succeeds() -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
            .map_err(|error| error.to_string())?,
    );
    store
        .create_run(
            "terminal-repair",
            "workspace",
            "conversation",
            "root-message",
            DomainProfile::AiCoding,
            "repair terminal persistence",
            "task",
            AttendedMode::Attended,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run("terminal-repair", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    store.fail_cell_terminal_writes_for_test(5);
    let service = test_service(temp.path())?;
    let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
    let registry = service.scoped(
        crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
        Some(store.clone()),
    );
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "printf repaired".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                run_id: Some("terminal-repair".to_string()),
                message_id: Some("root-message".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .map(|receipt| receipt.cell_id)
        .map_err(|error| error.to_string())?;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if service
                .projection_diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.cell_id == cell_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "projection degradation was not exposed; {}",
            fixture_cell_failure_metadata(&service, &store, Some("terminal-repair"))
        )
    })?;
    assert_eq!(
        service
            .run_cells
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .filter(|cells| cells.contains(&cell_id))
            .count(),
        1
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if store
                .list_background_cells("terminal-repair")
                .unwrap_or_default()
                .iter()
                .any(|cell| cell.cell_id == cell_id && !cell.is_active())
                && service
                    .run_cells
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .values()
                    .all(|cells| !cells.contains(&cell_id))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "terminal repair did not recover after the old retry window".to_string())?;
    assert!(service.projection_diagnostics().is_empty());
    assert!(
        service
            .run_cells
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .all(|cells| !cells.contains(&cell_id))
    );
    Ok(())
}

#[tokio::test]
async fn exhausted_terminal_repair_is_bounded_and_reported_as_lifecycle_debt() -> Result<(), String>
{
    let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace(temp.path().join("tasks"), "workspace")
            .map_err(|error| error.to_string())?,
    );
    store
        .create_run(
            "terminal-debt",
            "workspace",
            "conversation",
            "root-message",
            DomainProfile::AiCoding,
            "bound terminal repair",
            "task",
            AttendedMode::Attended,
        )
        .map_err(|error| error.to_string())?;
    store
        .transition_run("terminal-debt", TaskRunStatus::Running)
        .map_err(|error| error.to_string())?;
    store.fail_cell_terminal_writes_for_test(MAX_PROJECTION_REPAIR_ATTEMPTS as usize + 1);
    let service = test_service(temp.path())?;
    let workspace_id = crate::workspace::WorkspaceId::from_name("workspace");
    let registry = service.scoped(
        crate::workspace::WorkspaceExecutionScope::workspace(&workspace_id, temp.path()),
        Some(store.clone()),
    );
    let cell_id = registry
        .launch(CommandCellRequest {
            command: "printf debt".to_string(),
            owner: CommandCellOwner {
                conversation_id: Some("conversation".to_string()),
                run_id: Some("terminal-debt".to_string()),
                message_id: Some("root-message".to_string()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .map(|receipt| receipt.cell_id)
        .map_err(|error| error.to_string())?;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if service
                .projection_diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.cell_id == cell_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "terminal debt was not exposed during repair".to_string())?;
    assert!(
        service
            .run_cells
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .any(|cells| cells.contains(&cell_id))
    );

    let shutdown_error = tokio::time::timeout(Duration::from_secs(8), store.shutdown_operations())
        .await
        .map_err(|_| "terminal repair exceeded its bounded retry window".to_string())?
        .err()
        .ok_or_else(|| {
            "exhausted terminal repair was not reported as lifecycle debt".to_string()
        })?;
    assert!(shutdown_error.contains("terminal persistence exhausted its repair budget"));
    assert!(
        service
            .run_cells
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .all(|cells| !cells.contains(&cell_id))
    );
    assert_eq!(store.active_operation_count(), 0);
    assert_eq!(service.governor.shell_semaphore().available_permits(), 0);
    let terminal = registry
        .wait(&cell_id, 0, 0)
        .await
        .map_err(|error| error.to_string())?;
    assert!(terminal.snapshot.phase.is_terminal());
    assert_eq!(terminal.snapshot.exit_code, Some(0));
    assert!(service.shutdown().await.is_err());
    Ok(())
}
#[tokio::test]
async fn scoped_chat_binding_keeps_one_physical_kernel_and_original_log() -> Result<(), String> {
    let global = tempfile::tempdir().map_err(|error| error.to_string())?;
    let workspace = tempfile::tempdir().map_err(|error| error.to_string())?;
    let service = test_service(global.path())?;
    let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
        echo_agent::sqlite::DatabaseKind::Workspace,
        "command-scope-test",
        Some("global"),
    )
    .map_err(|error| error.to_string())?;
    let store = Arc::new(
        TaskRuntimeStore::open_for_workspace_sqlite(database.clone(), "global")
            .map_err(|error| error.to_string())?,
    );
    let log = Arc::new(
        crate::chat_event_log::ChatEventLog::from_database(database.clone())
            .map_err(|error| error.to_string())?,
    );
    let scoped = service.for_chat_events(log.clone());
    scoped.ensure_command_cell_watch_recovery().await?;
    let equivalent = service.for_chat_events(Arc::new(
        crate::chat_event_log::ChatEventLog::from_database(database)
            .map_err(|error| error.to_string())?,
    ));
    assert!(
        Arc::ptr_eq(
            &scoped.command_cell_watch_recovery,
            &equivalent.command_cell_watch_recovery
        ),
        "another log handle must not reclassify this live owner's deliveries"
    );
    assert!(Arc::ptr_eq(&service.inner, &scoped.inner));
    assert!(Arc::ptr_eq(
        &service.command_cell_watches,
        &scoped.command_cell_watches
    ));
    let registry = scoped.scoped(
        crate::workspace::WorkspaceExecutionScope::global(workspace.path()),
        Some(store.clone()),
    );
    assert!(store.sqlite_database().is_some_and(|database| {
        log.sqlite_database()
            .is_ok_and(|log| database.same_owner(&log))
    }));
    assert!(
        store
            .original_chat_event_log()
            .is_some_and(|original| Arc::ptr_eq(&original, &log))
    );
    let launched = registry
        .launch(CommandCellRequest {
            command: "sleep 30".into(),
            owner: echo_agent::tools::cell::CommandCellOwner {
                conversation_id: Some("bound-conversation".into()),
                message_id: Some("bound-root".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .map_err(|error| error.to_string())?;
    assert!(
        service.inner.stop(&launched.cell_id),
        "the original kernel must own and cancel the scoped process"
    );
    service.shutdown().await?;
    assert!(
        !log.replay("global", Some("bound-conversation"), "bound-root", 0)
            .map_err(|error| error.to_string())?
            .events
            .is_empty()
    );
    assert!(
        service
            .chat_events
            .replay("global", Some("bound-conversation"), "bound-root", 0)
            .map_err(|error| error.to_string())?
            .events
            .is_empty(),
        "scoped command controls must not be written to the seed global log"
    );
    Ok(())
}
