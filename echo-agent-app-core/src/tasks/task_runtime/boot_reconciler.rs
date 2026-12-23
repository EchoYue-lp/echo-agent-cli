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
mod tests;
