fn authority_for(
    router: &AgentRouter,
    target: &AgentAddress,
) -> Result<Arc<AgentInboxAuthority>, AgentRouterError> {
    let inboxes = &router.inboxes;
    // Opening the store registers the address in the same database. Keep the
    // lifecycle admission lock until registration has finished so retirement
    // cannot purge then race a late metadata re-creation in this registry.
    let _lifecycle = inboxes
        .lifecycle
        .lock()
        .map_err(|_| AgentRouterError::StateUnavailable)?;
    ensure_inbox_not_retiring(inboxes, target)?;
    if let Some(existing) = inboxes.authorities.get(target) {
        return Ok(Arc::clone(existing.value()));
    }
    let store = router.delivery.open(target)?;
    let opened = AgentInboxAuthority::open(&router.root, target, store)?;
    let entry = inboxes
        .authorities
        .entry(target.clone())
        .or_insert_with(|| Arc::clone(&opened));
    Ok(Arc::clone(entry.value()))
}

fn ensure_inbox_not_retiring(
    inboxes: &AgentInboxRegistry,
    target: &AgentAddress,
) -> Result<(), AgentRouterError> {
    if inboxes.retiring_targets.contains_key(target)
        || inboxes
            .retiring_workspaces
            .contains_key(&target.workspace_id)
    {
        Err(AgentRouterError::Retiring {
            workspace_id: target.workspace_id.to_string(),
            conversation_id: Some(target.conversation_id.clone()),
        })
    } else {
        Ok(())
    }
}

fn retire_target_sync(
    _root: &Path,
    inboxes: &AgentInboxRegistry,
    delivery: &Arc<dyn AgentDeliveryAuthority>,
    target: &AgentAddress,
) -> Result<(), AgentRouterError> {
    if let Some((_, authority)) = inboxes.authorities.remove(target) {
        authority.close()?;
    }
    // Both discovery and delivery rows retire together. No filesystem path
    // is an alternate current authority or a cleanup target.
    delivery.purge_target(target)
}

fn retire_workspace_sync(
    _root: &Path,
    inboxes: &AgentInboxRegistry,
    delivery: &Arc<dyn AgentDeliveryAuthority>,
    workspace_id: &WorkspaceId,
) -> Result<(), AgentRouterError> {
    let targets = inboxes
        .authorities
        .iter()
        .filter(|entry| &entry.key().workspace_id == workspace_id)
        .map(|entry| entry.key().clone())
        .collect::<Vec<_>>();
    for target in targets {
        if let Some((_, authority)) = inboxes.authorities.remove(&target) {
            authority.close()?;
        }
    }
    delivery.purge_workspace(workspace_id)
}

fn enqueue_sync(
    router: &AgentRouter,
    message: AgentMessage,
) -> Result<AgentDeliveryReceipt, AgentRouterError> {
    let target = message.to.clone();
    let authority = authority_for(router, &target)?;
    let _operation = authority.lock_operation()?;
    let _lifecycle = router
        .inboxes
        .lifecycle
        .lock()
        .map_err(|_| AgentRouterError::StateUnavailable)?;
    ensure_inbox_not_retiring(&router.inboxes, &target)?;
    let envelope =
        DeliveryEnvelope::new(message.message_id.clone(), target.clone(), message.clone());
    let admission = authority.with_store(|store| {
        store
            .enqueue(envelope, Utc::now())
            .map_err(|error| store_failure(&authority.directory, error))
    })?;
    if admission.duplicate {
        let existing = &admission.record;
        if existing.route != target || !same_logical_message(&existing.payload, &message) {
            return Err(AgentRouterError::IdCollision {
                message_id: message.message_id,
            });
        }
        return Ok(AgentDeliveryReceipt {
            message_id: existing.message_id.clone(),
            target: existing.route.clone(),
            phase: existing.phase,
            outcome: existing.outcome,
            drained: existing.drained,
            reason: existing.reason.clone(),
            persisted_at: existing.persisted_at,
            duplicate: true,
            durability: AgentDeliveryDurability::Confirmed,
        });
    }
    let record = admission.record;
    Ok(AgentDeliveryReceipt {
        message_id: record.message_id,
        target: record.route,
        phase: record.phase,
        outcome: record.outcome,
        drained: record.drained,
        reason: record.reason,
        persisted_at: record.persisted_at,
        duplicate: false,
        durability: AgentDeliveryDurability::Confirmed,
    })
}

fn same_logical_message(left: &AgentMessage, right: &AgentMessage) -> bool {
    left.message_id == right.message_id
        && left.from == right.from
        && left.to == right.to
        && left.payload == right.payload
        && left.correlation_id == right.correlation_id
        && left.causation_id == right.causation_id
        && left.origin == right.origin
}

fn pending_sync(
    router: &AgentRouter,
    target: &AgentAddress,
) -> Result<Vec<AgentMessage>, AgentRouterError> {
    let authority = authority_for(router, target)?;
    authority.with_store(|store| {
        let records = store
            .pending()
            .map_err(|error| store_failure(&authority.directory, error))?;
        let mut pending = Vec::with_capacity(records.len());
        for record in records {
            authority.ensure_route(&record)?;
            pending.push(record.payload);
        }
        Ok(pending)
    })
}

fn claim_next_sync(
    router: &AgentRouter,
    target: &AgentAddress,
) -> Result<Option<AgentDeliveryClaim>, AgentRouterError> {
    let authority = authority_for(router, target)?;
    let _operation = authority.lock_operation()?;
    let _lifecycle = router
        .inboxes
        .lifecycle
        .lock()
        .map_err(|_| AgentRouterError::StateUnavailable)?;
    ensure_inbox_not_retiring(&router.inboxes, target)?;
    authority.with_store(|store| {
        store
            .claim_next(Utc::now())
            .map_err(|error| store_failure(&authority.directory, error))
    })
}

fn in_flight_claim_sync(
    router: &AgentRouter,
    target: &AgentAddress,
) -> Result<Option<AgentDeliveryInFlight>, AgentRouterError> {
    let authority = authority_for(router, target)?;
    authority.with_store(|store| {
        let in_flight = store
            .in_flight()
            .map_err(|error| store_failure(&authority.directory, error))?;
        if let Some(in_flight) = in_flight.as_ref()
            && in_flight.claim.route != authority.expected_target
        {
            return Err(AgentRouterError::Corrupt {
                path: authority.directory.clone(),
                message: format!(
                    "in-flight delivery {} targets another Agent address",
                    in_flight.claim.message_id
                ),
            });
        }
        Ok(in_flight)
    })
}

fn settle_claim_sync(
    router: &AgentRouter,
    claim: &AgentDeliveryClaim,
    transition: DeliveryTransition,
) -> Result<AgentDeliveryReceipt, AgentRouterError> {
    let target = claim.payload.to.clone();
    let authority = authority_for(router, &target)?;
    let _operation = authority.lock_operation()?;
    authority.with_store(|store| {
        let record = store
            .transition(claim, transition, Utc::now())
            .map_err(|error| store_failure(&authority.directory, error))?;
        Ok(AgentDeliveryReceipt {
            message_id: record.message_id,
            target: record.route,
            phase: record.phase,
            outcome: record.outcome,
            drained: record.drained,
            reason: record.reason,
            persisted_at: record.persisted_at,
            duplicate: false,
            durability: AgentDeliveryDurability::Confirmed,
        })
    })
}

fn records_sync(
    router: &AgentRouter,
    target: &AgentAddress,
) -> Result<Vec<AgentDeliveryRecord>, AgentRouterError> {
    let authority = authority_for(router, target)?;
    authority.with_store(|store| {
        let records = store
            .records()
            .map_err(|error| store_failure(&authority.directory, error))?;
        for record in &records {
            authority.ensure_route(record)?;
        }
        Ok(records)
    })
}

fn next_attempt_at_sync(
    router: &AgentRouter,
    target: &AgentAddress,
) -> Result<Option<DateTime<Utc>>, AgentRouterError> {
    let authority = authority_for(router, target)?;
    authority.with_store(|store| {
        store
            .next_attempt_at()
            .map_err(|error| store_failure(&authority.directory, error))
    })
}

fn retry_deadline(attempt: u32) -> DateTime<Utc> {
    let delay = RetryPolicy::default()
        .delay_for(attempt.max(1))
        .max(std::time::Duration::from_millis(100));
    let chrono_delay =
        chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::seconds(30));
    Utc::now() + chrono_delay
}

/// Map a business delivery failure onto the router error surface.
///
/// A stale claim keeps its own variant because the application reconciles it;
/// every other business failure is a real corruption or backend error for this
/// target and is reported with the inbox path.
fn store_failure(directory: &Path, error: DeliveryStoreError) -> AgentRouterError {
    match error {
        DeliveryStoreError::StaleClaim {
            message_id,
            attempt_id,
        } => AgentRouterError::StaleClaim {
            message_id,
            attempt_id,
        },
        DeliveryStoreError::IdentityConflict { message_id, .. } => {
            AgentRouterError::IdCollision { message_id }
        }
        other => AgentRouterError::Corrupt {
            path: directory.to_path_buf(),
            message: other.to_string(),
        },
    }
}
