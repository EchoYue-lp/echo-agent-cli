//! Scheduler-to-application runtime lookup for user workspaces.
//!
//! The framework scheduler owns occurrences while each TaskRun belongs to the
//! workspace that was captured with the occurrence. Scheduler construction
//! happens before `Arc<AppState>` is published, so the callback waits on this
//! weak bridge instead of retaining an application owner or guessing a
//! workspace from GUI focus.

use std::sync::{Arc, OnceLock, Weak};

use echo_agent::agent::CancellationToken;
use echo_agent::error::ReactError;

use crate::state::{AppState, ScopedChatRuntime};

pub(crate) struct CronRuntimeBinding {
    state: OnceLock<Weak<AppState>>,
    ready: tokio::sync::Notify,
    shutdown: CancellationToken,
}

impl CronRuntimeBinding {
    pub(crate) fn new(shutdown: CancellationToken) -> Self {
        Self {
            state: OnceLock::new(),
            ready: tokio::sync::Notify::new(),
            shutdown,
        }
    }

    pub(crate) fn bind(&self, state: &Arc<AppState>) -> Result<(), String> {
        if let Some(existing) = self.state.get() {
            return if existing.ptr_eq(&Arc::downgrade(state)) {
                Ok(())
            } else {
                Err("cron runtime is already bound to another application".to_string())
            };
        }
        let weak = Arc::downgrade(state);
        if self.state.set(weak).is_err() {
            return Err("cron runtime was published concurrently".to_string());
        }
        self.ready.notify_waiters();
        Ok(())
    }

    /// Resolve the original runtime for one task workspace.
    ///
    /// The caller must already have captured the workspace with the occurrence;
    /// this method never consults the currently focused GUI workspace.
    pub(crate) async fn resolve(
        &self,
        workspace_id: &str,
    ) -> Result<Arc<ScopedChatRuntime>, ReactError> {
        loop {
            // Register before inspecting the OnceLock so publication between
            // the inspection and await cannot be missed by notify_waiters.
            let ready = self.ready.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.shutdown.is_cancelled() {
                return Err(ReactError::Other(
                    "cron scheduler is shutting down".to_string(),
                ));
            }
            if let Some(state) = self.state.get() {
                let state = state.upgrade().ok_or_else(|| {
                    ReactError::Other("cron application owner is unavailable".to_string())
                })?;
                let runtime =
                    state
                        .chat_runtime_for_scope(workspace_id)
                        .await
                        .map_err(|error| {
                            ReactError::Other(format!(
                                "cron workspace '{workspace_id}' is unavailable: {error}"
                            ))
                        })?;
                return Ok(Arc::new(runtime));
            }
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {
                    return Err(ReactError::Other(
                        "cron scheduler is shutting down".to_string(),
                    ));
                }
                _ = ready => {}
            }
        }
    }
}
