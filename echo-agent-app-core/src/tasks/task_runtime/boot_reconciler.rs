use std::sync::{Arc, Weak};

use tokio::sync::Mutex;

use super::TaskRuntimeStore;

/// Store-scoped cold interruption. Original live owners keep their physical
/// lifetime; a later user/model decision enters through a new Run.
pub struct TaskRunBootReconciler {
    store: Weak<TaskRuntimeStore>,
    recovered: Mutex<BootRecoveryState>,
    #[cfg(test)]
    recovery_barrier: std::sync::Mutex<Option<TestRecoveryBarrier>>,
}

#[cfg(test)]
struct TestRecoveryBarrier {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[derive(Default)]
struct BootRecoveryState {
    completed: Option<usize>,
    running: Option<tokio::sync::watch::Receiver<Option<Result<usize, String>>>>,
}

impl TaskRunBootReconciler {
    pub(crate) fn for_store(store: &Arc<TaskRuntimeStore>) -> Arc<Self> {
        store
            .boot_reconciler
            .get_or_init(|| {
                Arc::new(Self {
                    store: Arc::downgrade(store),
                    recovered: Mutex::new(BootRecoveryState::default()),
                    #[cfg(test)]
                    recovery_barrier: std::sync::Mutex::new(None),
                })
            })
            .clone()
    }

    pub async fn recover_once(self: &Arc<Self>) -> Result<usize, String> {
        let mut receipt = {
            let mut recovered = self.recovered.lock().await;
            if let Some(count) = recovered.completed {
                return Ok(count);
            }
            match recovered.running.as_ref() {
                Some(running) => running.clone(),
                None => {
                    let (settled, receipt) = tokio::sync::watch::channel(None);
                    recovered.running = Some(receipt.clone());
                    let owner = Arc::downgrade(self);
                    let store = self.store.clone();
                    tokio::spawn(async move {
                        #[cfg(test)]
                        if let Some(owner) = owner.upgrade() {
                            let barrier = owner
                                .recovery_barrier
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .take();
                            if let Some(barrier) = barrier {
                                let _ = barrier.entered.send(());
                                let _ = barrier.release.await;
                            }
                        }
                        let result =
                            match store.upgrade() {
                                Some(store) => super::TaskRuntimeOperation::new(store)
                                    .run_store("recover TaskRuntime at boot", |store| {
                                        store.recover_incomplete()
                                    })
                                    .await
                                    .map_err(|error| error.to_string()),
                                None => Err("TaskRuntimeStore was released before boot recovery"
                                    .to_string()),
                            };
                        if let Some(owner) = owner.upgrade() {
                            let mut state = owner.recovered.lock().await;
                            match &result {
                                Ok(count) => state.completed = Some(*count),
                                Err(_) => state.completed = None,
                            }
                            state.running = None;
                        }
                        let _ = settled.send(Some(result));
                    });
                    receipt
                }
            }
        };
        loop {
            if let Some(result) = receipt.borrow().clone() {
                return result;
            }
            receipt.changed().await.map_err(|_| {
                "TaskRuntime boot recovery owner closed without a receipt".to_string()
            })?;
        }
    }

    #[cfg(test)]
    fn install_recovery_barrier(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self
            .recovery_barrier
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(TestRecoveryBarrier {
            entered: entered_tx,
            release: release_rx,
        });
        (entered_rx, release_tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::task_runtime::{AttendedMode, DomainProfile, TaskRunStatus};

    fn recoverable_store(attended_mode: AttendedMode) -> Result<Arc<TaskRuntimeStore>, String> {
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let workspace_id = store.active_workspace_id();
        store
            .create_run(
                "ordinary-run",
                &workspace_id,
                "ordinary-conversation",
                "root-message",
                DomainProfile::General,
                "ordinary long task",
                "task",
                attended_mode,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("ordinary-run", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        store
            .configure_run_continuation("ordinary-run", true, true, None, None)
            .map_err(|error| error.to_string())?;
        Ok(store)
    }

    #[tokio::test]
    async fn cold_run_is_interrupted_and_new_run_can_continue_same_conversation()
    -> Result<(), String> {
        let store = recoverable_store(AttendedMode::Unattended)?;
        let reconciler = TaskRunBootReconciler::for_store(&store);
        assert_eq!(reconciler.recover_once().await?, 1);
        let old = store
            .get_run("ordinary-run")
            .map_err(|error| error.to_string())?
            .ok_or("old run disappeared")?;
        assert_eq!(old.status, TaskRunStatus::Interrupted);
        assert!(store.resume_task_run("ordinary-run").is_err());
        store
            .create_run(
                "next-run",
                &store.active_workspace_id(),
                "ordinary-conversation",
                "next-message",
                DomainProfile::General,
                "continue from saved results",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        store
            .transition_run("next-run", TaskRunStatus::Running)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            store
                .get_run("ordinary-run")
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Interrupted)
        );
        assert_eq!(
            store
                .get_run("next-run")
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Running)
        );
        Ok(())
    }

    #[tokio::test]
    async fn cold_attended_run_is_terminal_without_borrowing_an_interactive_owner()
    -> Result<(), String> {
        let store = recoverable_store(AttendedMode::Attended)?;
        let reconciler = TaskRunBootReconciler::for_store(&store);
        assert_eq!(reconciler.recover_once().await?, 1);
        assert_eq!(
            store
                .get_run("ordinary-run")
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Interrupted)
        );
        assert!(store.resume_task_run("ordinary-run").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn deliberate_pause_without_unsettled_work_survives_cold_start() -> Result<(), String> {
        let store = recoverable_store(AttendedMode::Attended)?;
        store
            .transition_run("ordinary-run", TaskRunStatus::Paused)
            .map_err(|error| error.to_string())?;
        let reconciler = TaskRunBootReconciler::for_store(&store);
        assert_eq!(reconciler.recover_once().await?, 0);
        assert_eq!(
            store
                .get_run("ordinary-run")
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Paused)
        );
        assert_eq!(
            store
                .resume_task_run("ordinary-run")
                .map_err(|error| error.to_string())?
                .status,
            TaskRunStatus::Running
        );
        Ok(())
    }

    #[tokio::test]
    async fn accepted_pending_run_without_an_execution_owner_is_interrupted() -> Result<(), String>
    {
        let store = Arc::new(TaskRuntimeStore::new_in_memory().map_err(|error| error.to_string())?);
        let workspace_id = store.active_workspace_id();
        store
            .create_run(
                "accepted-run",
                &workspace_id,
                "ordinary-conversation",
                "accepted-message",
                DomainProfile::General,
                "accepted work",
                "task",
                AttendedMode::Attended,
            )
            .map_err(|error| error.to_string())?;
        let reconciler = TaskRunBootReconciler::for_store(&store);
        assert_eq!(reconciler.recover_once().await?, 1);
        assert_eq!(
            store
                .get_run("accepted-run")
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Interrupted)
        );
        assert!(
            store
                .transition_run("accepted-run", TaskRunStatus::Running)
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn recover_once_is_stable_for_every_adapter() -> Result<(), String> {
        let store = recoverable_store(AttendedMode::Unattended)?;
        let first = TaskRunBootReconciler::for_store(&store);
        let second = TaskRunBootReconciler::for_store(&store);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.recover_once().await?, 1);
        assert_eq!(second.recover_once().await?, 1);
        assert_eq!(
            store
                .recover_incomplete()
                .map_err(|error| error.to_string())?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn transient_recovery_failure_is_not_cached() -> Result<(), String> {
        let store = recoverable_store(AttendedMode::Unattended)?;
        store.fail_next_recovery_commit_for_test();
        let reconciler = TaskRunBootReconciler::for_store(&store);

        let first = reconciler.recover_once().await;
        assert!(matches!(first, Err(error) if error.contains("injected recovery commit failure")));
        assert_eq!(reconciler.recover_once().await?, 1);
        assert_eq!(reconciler.recover_once().await?, 1);
        assert_eq!(
            store
                .get_run("ordinary-run")
                .map_err(|error| error.to_string())?
                .map(|run| run.status),
            Some(TaskRunStatus::Interrupted)
        );
        Ok(())
    }

    #[tokio::test]
    async fn caller_abort_does_not_cancel_owned_recovery_singleflight() -> Result<(), String> {
        let store = recoverable_store(AttendedMode::Unattended)?;
        let reconciler = TaskRunBootReconciler::for_store(&store);
        let (entered, release) = reconciler.install_recovery_barrier();
        let first_owner = Arc::clone(&reconciler);
        let first = tokio::spawn(async move { first_owner.recover_once().await });
        entered
            .await
            .map_err(|_| "recovery did not reach its owner barrier".to_string())?;
        first.abort();
        let second_owner = Arc::clone(&reconciler);
        let second = tokio::spawn(async move { second_owner.recover_once().await });
        release
            .send(())
            .map_err(|_| "recovery owner dropped its release barrier".to_string())?;
        assert_eq!(
            second.await.map_err(|error| error.to_string())??,
            1,
            "second caller did not share the owner recovery"
        );
        assert_eq!(
            store
                .recover_incomplete()
                .map_err(|error| error.to_string())?,
            0,
            "caller abort caused recovery to execute twice"
        );
        Ok(())
    }
}
