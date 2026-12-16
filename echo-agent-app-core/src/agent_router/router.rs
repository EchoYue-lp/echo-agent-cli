impl AgentRouter {
    /// Router whose delivery authority is its own current-format database under
    /// `root`.
    ///
    /// Standalone hosts and tests use this; production wiring injects the
    /// application database with [`Self::with_database`] instead of creating a
    /// second database.
    pub fn new(root: PathBuf) -> Self {
        let authority = Arc::new(LocalDeliveryAuthority::new(root.clone()));
        Self::with_delivery_authority(root, authority)
    }

    /// Router that writes delivery rows into an injected application database.
    ///
    /// The business scope is derived from the database identity, so workspace
    /// and user databases never share delivery rows, and the delivery tables are
    /// created idempotently in that owner before the first inbox opens.
    pub fn with_database(
        root: PathBuf,
        database: echo_agent::sqlite::SqliteDatabase,
    ) -> anyhow::Result<Self> {
        let scope_id = crate::state::business_schema::business_scope_id(&database);
        let authority = Arc::new(SqliteDeliveryAuthority::new(database, scope_id));
        authority.ensure_schema()?;
        Ok(Self::with_delivery_authority(root, authority))
    }

    /// Router that uses a caller-provided delivery authority.
    pub(crate) fn with_delivery_authority(
        root: PathBuf,
        delivery: Arc<dyn AgentDeliveryAuthority>,
    ) -> Self {
        Self {
            root,
            inboxes: Arc::new(AgentInboxRegistry::default()),
            delivery,
        }
    }

    pub fn at_default_root() -> Arc<Self> {
        Arc::new(Self::new(crate::data_root::user_data_path("agent-router")))
    }

    /// Production constructor: the application hands in its current-format user
    /// database; the router root is only diagnostic context.
    pub fn at_default_root_with_database(
        database: echo_agent::sqlite::SqliteDatabase,
    ) -> anyhow::Result<Arc<Self>> {
        Ok(Arc::new(Self::with_database(
            crate::data_root::user_data_path("agent-router"),
            database,
        )?))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Discover current inbox addresses from the injected database, including
    /// empty addresses retained independently of terminal delivery history.
    pub async fn list_targets(&self) -> Result<Vec<AgentAddress>, AgentRouterError> {
        let delivery = Arc::clone(&self.delivery);
        tokio::task::spawn_blocking(move || delivery.metadata()?.list_targets())
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    /// Inspect an address without opening or creating its inbox.
    pub async fn target_exists(&self, target: &AgentAddress) -> Result<bool, AgentRouterError> {
        target.validate()?;
        let delivery = Arc::clone(&self.delivery);
        let target = target.clone();
        tokio::task::spawn_blocking(move || delivery.metadata()?.target_exists(&target))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub fn begin_target_retirement(
        &self,
        target: AgentAddress,
    ) -> Result<AgentRouterRetirementGuard, AgentRouterError> {
        target.validate()?;
        {
            let _lifecycle = self
                .inboxes
                .lifecycle
                .lock()
                .map_err(|_| AgentRouterError::StateUnavailable)?;
            if self
                .inboxes
                .retiring_workspaces
                .contains_key(&target.workspace_id)
                || self
                    .inboxes
                    .retiring_targets
                    .insert(target.clone(), ())
                    .is_some()
            {
                return Err(AgentRouterError::Retiring {
                    workspace_id: target.workspace_id.to_string(),
                    conversation_id: Some(target.conversation_id),
                });
            }
        }
        let marker = Arc::new(AgentRouterRetirementMarker {
            registry: Arc::clone(&self.inboxes),
            target: Some(target.clone()),
            workspace_id: None,
        });
        let guard = AgentRouterRetirementGuard {
            _marker: marker,
            root: self.root.clone(),
            inboxes: Arc::clone(&self.inboxes),
            delivery: Arc::clone(&self.delivery),
            scope: AgentRouterRetirementScope::Target(target),
        };
        Ok(guard)
    }

    pub async fn retire_target(
        &self,
        target: AgentAddress,
    ) -> Result<AgentRouterRetirementGuard, AgentRouterError> {
        let guard = self.begin_target_retirement(target)?;
        guard.purge().await?;
        Ok(guard)
    }

    pub fn begin_workspace_retirement(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<AgentRouterRetirementGuard, AgentRouterError> {
        {
            let _lifecycle = self
                .inboxes
                .lifecycle
                .lock()
                .map_err(|_| AgentRouterError::StateUnavailable)?;
            if self.inboxes.retiring_workspaces.contains_key(&workspace_id)
                || self
                    .inboxes
                    .retiring_targets
                    .iter()
                    .any(|entry| entry.key().workspace_id == workspace_id)
            {
                return Err(AgentRouterError::Retiring {
                    workspace_id: workspace_id.to_string(),
                    conversation_id: None,
                });
            }
            self.inboxes
                .retiring_workspaces
                .insert(workspace_id.clone(), ());
        }
        let marker = Arc::new(AgentRouterRetirementMarker {
            registry: Arc::clone(&self.inboxes),
            target: None,
            workspace_id: Some(workspace_id.clone()),
        });
        let guard = AgentRouterRetirementGuard {
            _marker: marker,
            root: self.root.clone(),
            inboxes: Arc::clone(&self.inboxes),
            delivery: Arc::clone(&self.delivery),
            scope: AgentRouterRetirementScope::Workspace(workspace_id),
        };
        Ok(guard)
    }

    pub async fn retire_workspace(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<AgentRouterRetirementGuard, AgentRouterError> {
        let guard = self.begin_workspace_retirement(workspace_id)?;
        guard.purge().await?;
        Ok(guard)
    }

    pub async fn list_groups(&self) -> Result<Vec<AgentGroup>, AgentRouterError> {
        let groups = self.list_group_records().await?;
        Ok(groups
            .into_iter()
            .filter(|group| group.side_conversation.is_none())
            .collect())
    }

    pub(crate) async fn list_group_records(&self) -> Result<Vec<AgentGroup>, AgentRouterError> {
        let delivery = Arc::clone(&self.delivery);
        tokio::task::spawn_blocking(move || delivery.metadata()?.list_groups())
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub async fn create_group(
        &self,
        name: impl Into<String>,
        leader: AgentAddress,
        members: Vec<AgentGroupMember>,
    ) -> Result<AgentGroup, AgentRouterError> {
        let now = Utc::now();
        let group = AgentGroup {
            group_id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
            leader,
            members,
            side_conversation: None,
            created_at: now,
            updated_at: now,
        };
        group.validate()?;
        let delivery = Arc::clone(&self.delivery);
        tokio::task::spawn_blocking(move || delivery.metadata()?.create_group(group))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub(crate) async fn create_group_record(
        &self,
        group: AgentGroup,
    ) -> Result<AgentGroup, AgentRouterError> {
        group.validate()?;
        let delivery = Arc::clone(&self.delivery);
        tokio::task::spawn_blocking(move || delivery.metadata()?.create_group(group))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub(crate) async fn mutate_group_record<F>(
        &self,
        group_id: impl Into<String>,
        mutate: F,
    ) -> Result<AgentGroup, AgentRouterError>
    where
        F: FnOnce(&mut AgentGroup) -> Result<(), AgentRouterError> + Send + 'static,
    {
        let group_id = group_id.into();
        let delivery = Arc::clone(&self.delivery);
        tokio::task::spawn_blocking(move || delivery.metadata()?.mutate_group(&group_id, mutate))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub async fn update_group(
        &self,
        group_id: impl Into<String>,
        name: impl Into<String>,
        leader: AgentAddress,
        members: Vec<AgentGroupMember>,
    ) -> Result<AgentGroup, AgentRouterError> {
        let group_id = group_id.into();
        let name = name.into();
        let delivery = Arc::clone(&self.delivery);
        tokio::task::spawn_blocking(move || {
            delivery.metadata()?.mutate_group(&group_id, |group| {
                if group.side_conversation.is_some() {
                    return Err(AgentRouterError::Validation(
                        "Side Conversation groups are managed by the Side Conversation service"
                            .into(),
                    ));
                }
                group.name = name;
                group.leader = leader;
                group.members = members;
                Ok(())
            })
        })
        .await
        .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub async fn delete_group(&self, group_id: &str) -> Result<bool, AgentRouterError> {
        if group_id.trim().is_empty() {
            return Err(AgentRouterError::Validation(
                "Agent group id must not be empty".to_string(),
            ));
        }
        let delivery = Arc::clone(&self.delivery);
        let group_id = group_id.to_string();
        tokio::task::spawn_blocking(move || delivery.metadata()?.delete_group(&group_id, false))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub(crate) async fn delete_group_record(
        &self,
        group_id: &str,
    ) -> Result<bool, AgentRouterError> {
        if group_id.trim().is_empty() {
            return Err(AgentRouterError::Validation(
                "Agent group id must not be empty".to_string(),
            ));
        }
        let delivery = Arc::clone(&self.delivery);
        let group_id = group_id.to_string();
        tokio::task::spawn_blocking(move || delivery.metadata()?.delete_group(&group_id, true))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    /// Persist a message once within the retained target inbox window.
    /// Repeating a retained `message_id` returns the original acceptance;
    /// identities evicted by the terminal retention bound may be admitted again
    /// immediately after eviction.
    pub async fn enqueue(
        &self,
        message: AgentMessage,
    ) -> Result<AgentDeliveryReceipt, AgentRouterError> {
        message.validate()?;
        let router = self.clone_handle();
        tokio::task::spawn_blocking(move || enqueue_sync(&router, message))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub async fn pending(
        &self,
        target: &AgentAddress,
    ) -> Result<Vec<AgentMessage>, AgentRouterError> {
        target.validate()?;
        let router = self.clone_handle();
        let target = target.clone();
        tokio::task::spawn_blocking(move || pending_sync(&router, &target))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub async fn claim_next(
        &self,
        target: &AgentAddress,
    ) -> Result<Option<AgentDeliveryClaim>, AgentRouterError> {
        target.validate()?;
        let router = self.clone_handle();
        let target = target.clone();
        tokio::task::spawn_blocking(move || claim_next_sync(&router, &target))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub async fn next_attempt_at(
        &self,
        target: &AgentAddress,
    ) -> Result<Option<DateTime<Utc>>, AgentRouterError> {
        target.validate()?;
        let router = self.clone_handle();
        let target = target.clone();
        tokio::task::spawn_blocking(move || next_attempt_at_sync(&router, &target))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    /// Return the exact non-terminal attempt whose input already reached model
    /// context. Cold recovery must reconcile this attempt against transcript
    /// facts and must never create a new claim that could replay side effects.
    pub async fn in_flight_claim(
        &self,
        target: &AgentAddress,
    ) -> Result<Option<AgentDeliveryInFlight>, AgentRouterError> {
        target.validate()?;
        let router = self.clone_handle();
        let target = target.clone();
        tokio::task::spawn_blocking(move || in_flight_claim_sync(&router, &target))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    pub async fn defer(
        &self,
        claim: &AgentDeliveryClaim,
        reason: impl Into<String>,
    ) -> Result<AgentDeliveryReceipt, AgentRouterError> {
        let next_attempt_at = retry_deadline(claim.attempt);
        self.settle_claim(claim, DeliveryTransition::deferred(reason, next_attempt_at))
            .await
    }

    pub async fn begin_injection(
        &self,
        claim: &AgentDeliveryClaim,
        turn_id: impl Into<String>,
    ) -> Result<AgentDeliveryReceipt, AgentRouterError> {
        self.settle_claim(claim, DeliveryTransition::effect_started(turn_id))
            .await
    }

    pub(crate) async fn mailbox_accepted(
        &self,
        claim: &AgentDeliveryClaim,
        turn_id: impl Into<String>,
    ) -> Result<AgentDeliveryReceipt, AgentRouterError> {
        self.settle_claim(claim, DeliveryTransition::mailbox_accepted(turn_id))
            .await
    }

    pub(crate) async fn drained(
        &self,
        claim: &AgentDeliveryClaim,
        turn_id: impl Into<String>,
    ) -> Result<AgentDeliveryReceipt, AgentRouterError> {
        self.settle_claim(claim, DeliveryTransition::drained(turn_id))
            .await
    }

    // These fields are the terminal fact itself; keeping them explicit avoids
    // a second mutable builder or status authority at call sites.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn turn_settled(
        &self,
        claim: &AgentDeliveryClaim,
        turn_id: Option<String>,
        outcome: AgentDeliveryOutcome,
        drained: bool,
        reason: Option<String>,
        retryable: bool,
        reply_message_id: Option<String>,
    ) -> Result<AgentDeliveryReceipt, AgentRouterError> {
        let next_attempt_at = retryable.then(|| retry_deadline(claim.attempt));
        self.settle_claim(
            claim,
            DeliveryTransition::settled(DeliverySettlement {
                turn_id,
                outcome,
                drained: Some(drained),
                reason,
                retryable,
                next_attempt_at,
                reply_message_id,
            }),
        )
        .await
    }

    /// Return the retained delivery window of one target.
    pub async fn records(
        &self,
        target: &AgentAddress,
    ) -> Result<Vec<AgentDeliveryRecord>, AgentRouterError> {
        target.validate()?;
        let router = self.clone_handle();
        let target = target.clone();
        tokio::task::spawn_blocking(move || records_sync(&router, &target))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    /// Return the authoritative commit cursor for one exact inbox target.
    ///
    /// The cursor advances with every committed delivery fact for that target;
    /// it is intentionally a read-only primitive so application adapters can
    /// implement bounded wait without owning a second inbox or status reducer.
    pub async fn event_cursor(&self, target: &AgentAddress) -> Result<u64, AgentRouterError> {
        target.validate()?;
        let router = self.clone_handle();
        let target = target.clone();
        tokio::task::spawn_blocking(move || {
            let authority = authority_for(&router, &target)?;
            authority.with_store(|store| {
                store
                    .cursor()
                    .map_err(|error| store_failure(&authority.directory, error))
            })
        })
        .await
        .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }

    /// Rebuild the lifecycle phases of the retained attempt.
    ///
    /// A current-state authority cannot replay history, so this reports the
    /// phase path the retained record proves (each phase is ordered and
    /// monotonic, so the furthest phase implies the ones before it).
    #[cfg(test)]
    pub(crate) async fn event_phases_for_test(
        &self,
        target: &AgentAddress,
        message_id: &str,
    ) -> Result<Vec<&'static str>, AgentRouterError> {
        let records = self.records(target).await?;
        let record = records
            .iter()
            .find(|record| record.message_id == message_id)
            .ok_or_else(|| AgentRouterError::Corrupt {
                path: inbox_dir(&self.root, target),
                message: format!("delivery {message_id} is not retained"),
            })?;
        Ok(delivery_phases(record))
    }

    fn clone_handle(&self) -> AgentRouter {
        AgentRouter {
            root: self.root.clone(),
            inboxes: Arc::clone(&self.inboxes),
            delivery: Arc::clone(&self.delivery),
        }
    }

    async fn settle_claim(
        &self,
        claim: &AgentDeliveryClaim,
        transition: DeliveryTransition,
    ) -> Result<AgentDeliveryReceipt, AgentRouterError> {
        let router = self.clone_handle();
        let claim = claim.clone();
        tokio::task::spawn_blocking(move || settle_claim_sync(&router, &claim, transition))
            .await
            .map_err(|error| AgentRouterError::Task(error.to_string()))?
    }
}

/// Phase path proven by a retained record.
#[cfg(test)]
fn delivery_phases(record: &AgentDeliveryRecord) -> Vec<&'static str> {
    let mut phases = vec![AgentDeliveryPhase::Persisted.as_str()];
    if record.attempt == 0 {
        return phases;
    }
    phases.push(AgentDeliveryPhase::Claimed.as_str());
    if record.effect_started_at.is_some() {
        phases.push(AgentDeliveryPhase::EffectStarted.as_str());
    }
    if record.mailbox_accepted_at.is_some() {
        phases.push(AgentDeliveryPhase::MailboxAccepted.as_str());
    }
    if record.drained_at.is_some() {
        phases.push(AgentDeliveryPhase::Drained.as_str());
    }
    match record.phase {
        AgentDeliveryPhase::Deferred => phases.push(AgentDeliveryPhase::Deferred.as_str()),
        AgentDeliveryPhase::TurnSettled => phases.push(AgentDeliveryPhase::TurnSettled.as_str()),
        _ => {}
    }
    phases
}
