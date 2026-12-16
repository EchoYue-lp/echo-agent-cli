impl AgentInboxAuthority {
    /// Open one inbox target over an already-injected delivery store.
    ///
    /// Discovery and group state live in the same injected SQL owner. The
    /// directory below is diagnostic context only and is never created/read.
    fn open(
        root: &Path,
        target: &AgentAddress,
        store: Arc<FrameworkDeliveryStore>,
    ) -> Result<Arc<Self>, AgentRouterError> {
        let inbox = inbox_dir(root, target);
        Ok(Arc::new(Self {
            directory: inbox,
            expected_target: target.clone(),
            operation: StdMutex::new(()),
            store: StdMutex::new(Some(store)),
        }))
    }

    /// Clone the injected store for one operation.
    ///
    /// The state lock is released before the operation runs, so a slow database
    /// write never blocks retirement from observing a closed inbox.
    fn store(&self) -> Result<Arc<FrameworkDeliveryStore>, AgentRouterError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| AgentRouterError::StateUnavailable)?;
        guard
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| AgentRouterError::Corrupt {
                path: self.directory.clone(),
                message: "Agent inbox authority is closed".to_string(),
            })
    }

    /// Run one delivery-store operation against this exact target.
    fn with_store<T>(
        &self,
        operation: impl FnOnce(&FrameworkDeliveryStore) -> Result<T, AgentRouterError>,
    ) -> Result<T, AgentRouterError> {
        let store = self.store()?;
        operation(store.as_ref())
    }

    fn lock_operation(&self) -> Result<std::sync::MutexGuard<'_, ()>, AgentRouterError> {
        self.operation
            .lock()
            .map_err(|_| AgentRouterError::StateUnavailable)
    }

    /// Reject a store that answered for another target.
    ///
    /// The SQLite store is already scoped to one target key; this guard keeps
    /// that invariant observable for any injected implementation.
    fn ensure_route(&self, record: &AgentDeliveryRecord) -> Result<(), AgentRouterError> {
        if record.route != self.expected_target {
            return Err(AgentRouterError::Corrupt {
                path: self.directory.clone(),
                message: format!(
                    "message {} targets another Agent address",
                    record.message_id
                ),
            });
        }
        Ok(())
    }

    fn close(&self) -> Result<(), AgentRouterError> {
        let _operation = self.lock_operation()?;
        let stale = self
            .store
            .lock()
            .map_err(|_| AgentRouterError::StateUnavailable)?
            .take();
        drop(stale);
        Ok(())
    }
}
