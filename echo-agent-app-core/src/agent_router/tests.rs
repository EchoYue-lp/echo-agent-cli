#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::delivery::DeliveryEnvelope;

    fn address() -> AgentAddress {
        AgentAddress::new(WorkspaceId::from_name("workspace-b"), "conversation-b")
    }

    fn group_member(role: &str) -> AgentGroupMember {
        AgentGroupMember {
            address: address(),
            subagent_role: role.to_string(),
            label: Some("Remote specialist".to_string()),
        }
    }

    fn no_delivery_recovery() -> Arc<dyn Fn(AgentAddress) + Send + Sync> {
        Arc::new(|_| {})
    }

    fn envelope_from_message(
        message: &AgentMessage,
        wake_delivery: bool,
    ) -> Result<DeliveryEnvelope<AgentAddress, AgentMessage>, String> {
        let mut envelope = DeliveryEnvelope::new(
            message.message_id.clone(),
            message.to.clone(),
            message.clone(),
        );
        envelope
            .metadata
            .insert("wake_delivery".to_string(), wake_delivery.to_string());
        Ok(envelope)
    }

    fn message_from_envelope(
        envelope: DeliveryEnvelope<AgentAddress, AgentMessage>,
    ) -> Result<(AgentMessage, bool), String> {
        let wake_delivery = envelope
            .metadata
            .get("wake_delivery")
            .ok_or_else(|| "envelope is missing wake metadata".to_string())?
            .parse::<bool>()
            .map_err(|error| error.to_string())?;
        Ok((envelope.payload, wake_delivery))
    }

    #[test]
    fn delivery_envelope_round_trip_preserves_authorship_and_wake_policy() -> Result<(), String> {
        let source = AgentAddress::new(WorkspaceId::from_name("source"), "source-conversation");
        let target = address();
        let mut user = AgentMessage::user_text(Some(source.clone()), target.clone(), "question");
        user.message_id = "stable-user".to_string();
        user.correlation_id = Some("correlation".to_string());
        user.causation_id = Some("causation".to_string());
        let reply =
            AgentMessage::agent_reply(target.clone(), source, "answer", "correlation", "causation");
        for (message, wake_delivery) in [(user, false), (reply, true)] {
            let expected = message.clone();
            let envelope = envelope_from_message(&message, wake_delivery)?;
            envelope.validate().map_err(|error| error.to_string())?;
            let (actual, actual_wake) = message_from_envelope(envelope)?;
            assert_eq!(actual, expected);
            assert_eq!(actual_wake, wake_delivery);
        }
        Ok(())
    }

    #[test]
    fn ordinary_invocation_target_remains_outside_conversation_delivery_envelope()
    -> Result<(), String> {
        let target = crate::agent_control::AgentTarget::AgentInvocation {
            target: crate::agent_control::OrdinaryInvocationTarget {
                workspace_id: "workspace-b".into(),
                parent_run_id: "run-1".into(),
                session_id: "original-session".into(),
                execution_id: "execution-1".into(),
                scope_generation: "original-product-generation".into(),
            },
        };
        assert!(matches!(
            &target,
            crate::agent_control::AgentTarget::AgentInvocation { .. }
        ));
        let wire = serde_json::to_value(&target).map_err(|error| error.to_string())?;
        assert_eq!(
            wire.get("type").and_then(serde_json::Value::as_str),
            Some("agent_invocation")
        );
        assert!(
            wire.get("conversation_id").is_none(),
            "a session identity cannot become a Conversation inbox address"
        );
        assert!(
            serde_json::from_value::<AgentAddress>(wire).is_err(),
            "ordinary invocation control cannot be routed as Conversation delivery"
        );
        Ok(())
    }

    async fn mark_completed(
        router: &AgentRouter,
        claim: &AgentDeliveryClaim,
        turn_id: &str,
    ) -> Result<(), String> {
        router
            .begin_injection(claim, turn_id)
            .await
            .map_err(|error| error.to_string())?;
        router
            .mailbox_accepted(claim, turn_id)
            .await
            .map_err(|error| error.to_string())?;
        router
            .drained(claim, turn_id)
            .await
            .map_err(|error| error.to_string())?;
        router
            .turn_settled(
                claim,
                Some(turn_id.to_string()),
                AgentDeliveryOutcome::Completed,
                true,
                None,
                false,
                None,
            )
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn delivery_supervisor_closes_admission_before_join() -> Result<(), String> {
        let supervisor = AgentDeliverySupervisor::default();
        let cancel = supervisor.cancellation_token();
        let started = Arc::new(tokio::sync::Notify::new());
        let task_started = Arc::clone(&started);
        supervisor
            .supervise(
                address(),
                no_delivery_recovery(),
                move |_cycle| async move {
                    task_started.notify_one();
                    cancel.cancelled().await;
                },
            )
            .map_err(|error| error.to_string())?;
        started.notified().await;

        supervisor
            .close_admission_and_cancel()
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            supervisor.supervise(address(), no_delivery_recovery(), |_cycle| {
                std::future::pending()
            },),
            Err(AgentRouterError::ShuttingDown)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(1), supervisor.join())
            .await
            .map_err(|_| "delivery supervisor join ignored cancellation".to_string())?
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn target_retirement_linearizes_admission_and_waits_for_active_driver()
    -> Result<(), String> {
        let supervisor = Arc::new(AgentDeliverySupervisor::default());
        let target = address();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let task_started = Arc::clone(&started);
        let task_release = Arc::clone(&release);
        supervisor
            .supervise(
                target.clone(),
                no_delivery_recovery(),
                move |_cycle| async move {
                    task_started.notify_one();
                    task_release.notified().await;
                },
            )
            .map_err(|error| error.to_string())?;
        started.notified().await;

        let retiring_supervisor = Arc::clone(&supervisor);
        let retiring_target = target.clone();
        let retirement =
            tokio::spawn(async move { retiring_supervisor.retire_target(retiring_target).await });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !supervisor.is_retiring_target(&target) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "target retirement did not close admission".to_string())?;
        assert!(matches!(
            supervisor.supervise(target.clone(), no_delivery_recovery(), |_cycle| async {}),
            Err(AgentRouterError::Retiring { .. })
        ));
        release.notify_one();
        let guard = retirement
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            supervisor.supervise(target.clone(), no_delivery_recovery(), |_cycle| async {}),
            Err(AgentRouterError::Retiring { .. })
        ));
        drop(guard);
        assert!(
            supervisor
                .supervise(target, no_delivery_recovery(), |cycle| async move {
                    let _ = cycle.complete();
                })
                .map_err(|error| error.to_string())?
        );
        supervisor
            .shutdown()
            .await
            .map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn workspace_retirement_blocks_only_that_workspace_delivery_admission()
    -> Result<(), String> {
        let supervisor = AgentDeliverySupervisor::default();
        let target = address();
        let guard = supervisor
            .retire_workspace(target.workspace_id.clone())
            .await
            .map_err(|error| error.to_string())?;
        assert!(matches!(
            supervisor.supervise(target, no_delivery_recovery(), |_cycle| async {}),
            Err(AgentRouterError::Retiring { .. })
        ));
        let other = AgentAddress::new(WorkspaceId::from_name("other"), "conversation");
        assert!(
            supervisor
                .supervise(other, no_delivery_recovery(), |cycle| async move {
                    let _ = cycle.complete();
                })
                .map_err(|error| error.to_string())?
        );
        drop(guard);
        supervisor
            .shutdown()
            .await
            .map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn router_two_phase_retirement_closes_mutation_before_purge() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let target = address();
        let router = AgentRouter::new(temp.path().to_path_buf());
        router
            .enqueue(AgentMessage::user_text(
                None,
                target.clone(),
                "accepted before retirement",
            ))
            .await
            .map_err(|error| error.to_string())?;
        let guard = router
            .begin_target_retirement(target.clone())
            .map_err(|error| error.to_string())?;
        // The retirement cut closes mutation first; it must retain the SQL
        // address and the accepted delivery until the explicit purge. Inbox
        // directories are no longer a storage authority and are never created.
        assert!(
            router
                .target_exists(&target)
                .await
                .map_err(|error| error.to_string())?
        );
        let metadata = router
            .delivery
            .metadata()
            .map_err(|error| error.to_string())?;
        let retained_count = || -> Result<i64, String> {
            metadata.read(|connection| {
                connection.query_row(
                    "SELECT COUNT(*) FROM echo_product_notification_obligation WHERE scope_id = ?1 AND target_key = ?2",
                    routing_params![metadata.scope_id, agent_address_key(&target)],
                    |row| row.get(0),
                ).map_err(routing_failure)
            }).map_err(|error| error.to_string())
        };
        assert_eq!(retained_count()?, 1);
        assert!(!inbox_dir(temp.path(), &target).exists());
        assert!(matches!(
            router
                .enqueue(AgentMessage::user_text(
                    None,
                    target.clone(),
                    "rejected after retirement cut",
                ))
                .await,
            Err(AgentRouterError::Retiring { .. })
        ));
        assert!(matches!(
            router.claim_next(&target).await,
            Err(AgentRouterError::Retiring { .. })
        ));
        guard.purge().await.map_err(|error| error.to_string())?;
        assert!(
            !router
                .target_exists(&target)
                .await
                .map_err(|error| error.to_string())?
        );
        assert_eq!(retained_count()?, 0);
        assert!(!inbox_dir(temp.path(), &target).exists());
        drop(guard);
        assert!(
            router
                .records(&target)
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn delivery_driver_panic_clears_active_and_reaches_shutdown_receipt() -> Result<(), String>
    {
        let supervisor = AgentDeliverySupervisor::default();
        let target = address();
        let workspace = target.workspace_id.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let task_started = Arc::clone(&started);
        let task_release = Arc::clone(&release);
        supervisor
            .supervise(
                target.clone(),
                no_delivery_recovery(),
                move |_cycle| async move {
                    task_started.notify_one();
                    task_release.notified().await;
                    let should_complete = std::hint::black_box(false);
                    assert!(should_complete, "injected delivery driver panic");
                },
            )
            .map_err(|error| error.to_string())?;
        started.notified().await;
        release.notify_one();

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while supervisor.has_active_workspace(&workspace) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "panicked delivery driver retained active target".to_string())?;
        assert!(!supervisor.has_active_workspace(&workspace));

        let error = supervisor
            .join()
            .await
            .err()
            .ok_or_else(|| "delivery driver panic was not reported".to_string())?;
        assert!(error.to_string().contains(target.conversation_id.as_str()));
        Ok(())
    }

    #[tokio::test]
    async fn dirty_delivery_is_restarted_after_driver_panic() -> Result<(), String> {
        let supervisor = Arc::new(AgentDeliverySupervisor::default());
        let target = address();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let recovered = Arc::new(tokio::sync::Notify::new());
        let weak_supervisor = Arc::downgrade(&supervisor);
        let recovered_callback = Arc::clone(&recovered);
        let recover: Arc<dyn Fn(AgentAddress) + Send + Sync> = Arc::new(move |target| {
            let Some(supervisor) = weak_supervisor.upgrade() else {
                return;
            };
            let recovered = Arc::clone(&recovered_callback);
            let _ = supervisor.supervise(target, no_delivery_recovery(), move |cycle| async move {
                let _ = cycle.complete();
                recovered.notify_one();
            });
        });
        let task_started = Arc::clone(&started);
        let task_release = Arc::clone(&release);
        supervisor
            .supervise(target.clone(), recover, move |_cycle| async move {
                task_started.notify_one();
                task_release.notified().await;
                let should_complete = std::hint::black_box(false);
                assert!(should_complete, "injected dirty delivery panic");
            })
            .map_err(|error| error.to_string())?;
        started.notified().await;
        assert!(
            !supervisor
                .supervise(target, no_delivery_recovery(), |_cycle| {
                    std::future::pending()
                },)
                .map_err(|error| error.to_string())?,
            "dirty wake created a duplicate delivery owner"
        );
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), recovered.notified())
            .await
            .map_err(|_| "dirty delivery was not restarted after panic".to_string())?;

        let error = supervisor
            .shutdown()
            .await
            .err()
            .ok_or_else(|| "recovered driver panic was not retained in receipt".to_string())?;
        assert!(error.to_string().contains("panicked"));
        Ok(())
    }

    #[tokio::test]
    async fn delayed_old_driver_drop_cannot_clear_replacement_generation() -> Result<(), String> {
        let supervisor = Arc::new(AgentDeliverySupervisor::default());
        let target = address();
        let a_removed = Arc::new(tokio::sync::Notify::new());
        let allow_a_drop = Arc::new(tokio::sync::Notify::new());
        let a_removed_task = Arc::clone(&a_removed);
        let allow_a_drop_task = Arc::clone(&allow_a_drop);
        supervisor
            .supervise(
                target.clone(),
                no_delivery_recovery(),
                move |cycle| async move {
                    let repeated = cycle.complete().unwrap_or(false);
                    assert!(!repeated, "driver A unexpectedly retained its generation");
                    a_removed_task.notify_one();
                    allow_a_drop_task.notified().await;
                },
            )
            .map_err(|error| error.to_string())?;
        a_removed.notified().await;

        let allow_b_cycles = Arc::new(tokio::sync::Notify::new());
        let b_completed = Arc::new(tokio::sync::Notify::new());
        let allow_b_cycles_task = Arc::clone(&allow_b_cycles);
        let b_completed_task = Arc::clone(&b_completed);
        let inserted = supervisor
            .supervise(
                target.clone(),
                no_delivery_recovery(),
                move |cycle| async move {
                    allow_b_cycles_task.notified().await;
                    let repeated = cycle.complete().unwrap_or(false);
                    assert!(repeated, "driver B lost its dirty notification");
                    let repeated = cycle.complete().unwrap_or(true);
                    assert!(!repeated, "driver B did not release its generation");
                    b_completed_task.notify_one();
                },
            )
            .map_err(|error| error.to_string())?;
        assert!(inserted, "driver B did not acquire the released target");
        assert!(
            !supervisor
                .supervise(target.clone(), no_delivery_recovery(), |_cycle| {
                    std::future::pending()
                },)
                .map_err(|error| error.to_string())?,
            "a second B wake created a duplicate owner"
        );

        allow_a_drop.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let _ = supervisor.supervise(target.clone(), no_delivery_recovery(), |_cycle| {
                    std::future::pending()
                });
                let old_driver_collected = supervisor
                    .state
                    .lock()
                    .map(|state| state.driver_targets.len() == 1)
                    .unwrap_or(false);
                if old_driver_collected {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "driver A did not reach its delayed Drop barrier".to_string())?;

        {
            let state = supervisor
                .state
                .lock()
                .map_err(|_| "delivery supervisor state is unavailable".to_string())?;
            let b_generation = state
                .active
                .get(&target)
                .copied()
                .ok_or_else(|| "driver A Drop cleared driver B active owner".to_string())?;
            assert_eq!(
                state.dirty.get(&target),
                Some(&b_generation),
                "driver A Drop cleared driver B dirty notification"
            );
        }

        allow_b_cycles.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), b_completed.notified())
            .await
            .map_err(|_| "driver B did not complete both owned cycles".to_string())?;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while supervisor.has_active_workspace(&target.workspace_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "driver B retained its active generation".to_string())?;
        supervisor
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn groups_persist_update_and_delete_without_runtime_state() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let router = AgentRouter::new(temp.path().to_path_buf());
        let leader = AgentAddress::new(WorkspaceId::from_name("workspace-a"), "conversation-a");
        let created = router
            .create_group(
                "Product team",
                leader.clone(),
                vec![group_member("explorer")],
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(created.member_for_role("explorer"), created.members.first());
        drop(router);

        let restarted = AgentRouter::new(temp.path().to_path_buf());
        assert_eq!(
            restarted
                .list_groups()
                .await
                .map_err(|error| error.to_string())?,
            vec![created.clone()]
        );
        let updated = restarted
            .update_group(
                created.group_id.clone(),
                "Product delivery",
                leader,
                vec![group_member("reviewer")],
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(updated.created_at, created.created_at);
        assert!(updated.updated_at >= created.updated_at);
        assert!(updated.member_for_role("reviewer").is_some());
        assert!(
            restarted
                .delete_group(&created.group_id)
                .await
                .map_err(|error| error.to_string())?
        );
        assert!(
            restarted
                .list_groups()
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn groups_reject_duplicate_roles_addresses_and_leader_membership() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let router = AgentRouter::new(temp.path().to_path_buf());
        let leader = AgentAddress::new(WorkspaceId::from_name("workspace-a"), "conversation-a");
        let duplicate_address = vec![group_member("explorer"), group_member("reviewer")];
        assert!(matches!(
            router
                .create_group("Duplicate address", leader.clone(), duplicate_address)
                .await,
            Err(AgentRouterError::Validation(_))
        ));

        let mut duplicate_role = group_member("explorer");
        duplicate_role.address =
            AgentAddress::new(WorkspaceId::from_name("workspace-c"), "conversation-c");
        assert!(matches!(
            router
                .create_group(
                    "Duplicate role",
                    leader.clone(),
                    vec![group_member("explorer"), duplicate_role],
                )
                .await,
            Err(AgentRouterError::Validation(_))
        ));

        assert!(matches!(
            router
                .create_group(
                    "Leader member",
                    leader.clone(),
                    vec![AgentGroupMember {
                        address: leader,
                        subagent_role: "explorer".to_string(),
                        label: None,
                    }],
                )
                .await,
            Err(AgentRouterError::Validation(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn reply_identity_is_stable_for_one_causal_message() -> Result<(), String> {
        let source = AgentAddress::new(WorkspaceId::from_name("source"), "source-conversation");
        let target = address();
        let first = AgentMessage::agent_reply(
            target.clone(),
            source.clone(),
            "answer",
            "correlation",
            "causal-message",
        );
        let second = AgentMessage::agent_reply(
            target.clone(),
            source,
            "answer",
            "correlation",
            "causal-message",
        );
        assert_eq!(first.message_id, second.message_id);
        assert_eq!(first.delivery_turn_id(), second.delivery_turn_id());
        let other_target =
            AgentAddress::new(WorkspaceId::from_name("other-target"), "other-conversation");
        let other_reply = AgentMessage::agent_reply(
            other_target,
            target,
            "answer",
            "correlation",
            "causal-message",
        );
        assert_ne!(first.message_id, other_reply.message_id);

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let router = AgentRouter::new(temp.path().to_path_buf());
        router
            .enqueue(first)
            .await
            .map_err(|error| error.to_string())?;
        let duplicate = router
            .enqueue(second)
            .await
            .map_err(|error| error.to_string())?;
        assert!(duplicate.duplicate);
        Ok(())
    }

    fn workspace_database() -> Result<echo_agent::sqlite::SqliteDatabase, String> {
        echo_agent::sqlite::SqliteDatabase::open_in_memory(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "agent-router-tests",
            Some("workspace-b"),
        )
        .map_err(|error| error.to_string())
    }

    fn user_text(message_id: &str, target: &AgentAddress, text: &str) -> AgentMessage {
        let mut message = AgentMessage::user_text(None, target.clone(), text);
        message.message_id = message_id.to_string();
        message
    }

    #[tokio::test]
    async fn injected_database_claims_settles_and_reopens_by_query() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let database = workspace_database()?;
        let target = address();
        let router = AgentRouter::with_database(temp.path().join("manifests"), database.clone())
            .map_err(|error| error.to_string())?;
        let message = user_text("delivery-1", &target, "persist across restart");
        router
            .enqueue(message.clone())
            .await
            .map_err(|error| error.to_string())?;
        let claim = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "claim is missing".to_string())?;
        assert_eq!(claim.attempt, 1);
        mark_completed(&router, &claim, &message.delivery_turn_id()).await?;
        let before_restart = router
            .records(&target)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(before_restart.len(), 1);
        let settled = before_restart
            .first()
            .ok_or_else(|| "settled record is missing".to_string())?;
        assert_eq!(settled.phase, AgentDeliveryPhase::TurnSettled);
        assert_eq!(settled.outcome, Some(AgentDeliveryOutcome::Completed));
        assert!(settled.terminal);
        let cursor_before = router
            .event_cursor(&target)
            .await
            .map_err(|error| error.to_string())?;
        drop(router);

        // Recovery over the same database reads the current row; no replay.
        let restarted =
            AgentRouter::with_database(temp.path().join("manifests-restarted"), database.clone())
                .map_err(|error| error.to_string())?;
        let after_restart = restarted
            .records(&target)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(after_restart.len(), 1);
        let record = after_restart
            .first()
            .ok_or_else(|| "record is missing after restart".to_string())?;
        assert_eq!(record.phase, AgentDeliveryPhase::TurnSettled);
        assert_eq!(record.attempt, 1);
        assert_eq!(
            restarted
                .event_cursor(&target)
                .await
                .map_err(|error| error.to_string())?,
            cursor_before,
            "a restart must not invent delivery facts"
        );
        assert!(
            restarted
                .pending(&target)
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        assert!(
            restarted
                .claim_next(&target)
                .await
                .map_err(|error| error.to_string())?
                .is_none()
        );
        assert!(
            restarted
                .in_flight_claim(&target)
                .await
                .map_err(|error| error.to_string())?
                .is_none()
        );

        // Idempotent admission keeps the settled identity.
        let duplicate = restarted
            .enqueue(message)
            .await
            .map_err(|error| error.to_string())?;
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.phase, AgentDeliveryPhase::TurnSettled);
        Ok(())
    }

    #[tokio::test]
    async fn fifo_claims_block_on_started_effects_and_resume_after_settlement() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let router = AgentRouter::new(temp.path().to_path_buf());
        let target = address();
        for message_id in ["fifo-1", "fifo-2"] {
            router
                .enqueue(user_text(message_id, &target, message_id))
                .await
                .map_err(|error| error.to_string())?;
        }
        let first = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "first claim is missing".to_string())?;
        assert_eq!(first.message_id, "fifo-1");
        router
            .begin_injection(&first, "turn-fifo-1")
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            router
                .claim_next(&target)
                .await
                .map_err(|error| error.to_string())?
                .is_none(),
            "a started effect must block the next delivery"
        );
        router
            .turn_settled(
                &first,
                Some("turn-fifo-1".to_string()),
                AgentDeliveryOutcome::Completed,
                true,
                None,
                false,
                None,
            )
            .await
            .map_err(|error| error.to_string())?;
        let second = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "second claim is missing".to_string())?;
        assert_eq!(second.message_id, "fifo-2");
        Ok(())
    }

    #[tokio::test]
    async fn deferred_delivery_waits_for_its_deadline_then_retries() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let router = AgentRouter::new(temp.path().to_path_buf());
        let target = address();
        router
            .enqueue(user_text("deferred-1", &target, "retry me"))
            .await
            .map_err(|error| error.to_string())?;
        let claim = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "claim is missing".to_string())?;
        router
            .defer(&claim, "mailbox busy")
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            router
                .claim_next(&target)
                .await
                .map_err(|error| error.to_string())?
                .is_none(),
            "a deferred delivery must not be claimed before its deadline"
        );
        let deadline = router
            .next_attempt_at(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "deferred delivery has no deadline".to_string())?;
        assert!(deadline > Utc::now(), "the retry deadline is in the future");
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let retry = loop {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Some(claim) = router
                .claim_next(&target)
                .await
                .map_err(|error| error.to_string())?
            {
                break claim;
            }
            assert!(
                std::time::Instant::now() < give_up,
                "deferred delivery never became claimable"
            );
        };
        assert_eq!(retry.attempt, 2);
        assert_eq!(retry.message_id, "deferred-1");
        Ok(())
    }

    #[tokio::test]
    async fn restart_rejects_late_attempts_and_keeps_unknown_effect_unconfirmed()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let router = AgentRouter::new(temp.path().to_path_buf());
        let target = address();
        router
            .enqueue(user_text("late-1", &target, "external effect"))
            .await
            .map_err(|error| error.to_string())?;
        let first = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "claim is missing".to_string())?;
        router
            .defer(&first, "retry later")
            .await
            .map_err(|error| error.to_string())?;
        // A deferred delivery owns the frontier until its retry deadline, so the
        // replacement attempt only exists after that deadline has passed.
        let deadline = router
            .next_attempt_at(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "deferred delivery has no deadline".to_string())?;
        let delay = deadline
            .signed_duration_since(Utc::now())
            .to_std()
            .unwrap_or(std::time::Duration::ZERO);
        if !delay.is_zero() {
            tokio::time::sleep(delay.saturating_add(std::time::Duration::from_millis(5))).await;
        }
        let second = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "second claim is missing".to_string())?;
        assert!(second.attempt > first.attempt);
        assert!(matches!(
            router
                .turn_settled(
                    &first,
                    None,
                    AgentDeliveryOutcome::Completed,
                    true,
                    None,
                    false,
                    None,
                )
                .await,
            Err(AgentRouterError::StaleClaim { .. })
        ));
        router
            .begin_injection(&second, "turn-late-2")
            .await
            .map_err(|error| error.to_string())?;
        drop(router);

        let restarted = AgentRouter::new(temp.path().to_path_buf());
        let in_flight = restarted
            .in_flight_claim(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "in-flight attempt must survive the restart".to_string())?;
        assert_eq!(in_flight.claim.attempt_id, second.attempt_id);
        assert!(in_flight.effect_started);
        assert_eq!(in_flight.phase, AgentDeliveryPhase::EffectStarted);
        assert!(
            restarted
                .claim_next(&target)
                .await
                .map_err(|error| error.to_string())?
                .is_none(),
            "an unconfirmed external effect must not be re-claimed"
        );
        // The unknown effect stays owned by the pending frontier (so a cold host
        // reconciles it) even though it must never be claimed again.
        let pending = restarted
            .pending(&target)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            pending.len(),
            1,
            "the unconfirmed delivery is still pending"
        );
        assert_eq!(
            pending.first().map(|message| message.message_id.as_str()),
            Some("late-1")
        );
        restarted
            .turn_settled(
                &in_flight.claim,
                Some(in_flight.turn_id),
                AgentDeliveryOutcome::OutcomeUnknown,
                true,
                Some("external effect outcome is unknown".to_string()),
                false,
                None,
            )
            .await
            .map_err(|error| error.to_string())?;
        let settled = restarted
            .records(&target)
            .await
            .map_err(|error| error.to_string())?;
        let record = settled
            .first()
            .ok_or_else(|| "settled record is missing".to_string())?;
        assert_eq!(record.phase, AgentDeliveryPhase::TurnSettled);
        assert_eq!(record.outcome, Some(AgentDeliveryOutcome::OutcomeUnknown));
        Ok(())
    }

    #[tokio::test]
    async fn lifecycle_phases_report_the_retained_provable_path() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let router = AgentRouter::new(temp.path().to_path_buf());
        let target = address();
        router
            .enqueue(user_text("phases-drained", &target, "drain me"))
            .await
            .map_err(|error| error.to_string())?;
        let claim = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "claim is missing".to_string())?;
        mark_completed(&router, &claim, "turn-drained").await?;
        assert_eq!(
            router
                .event_phases_for_test(&target, "phases-drained")
                .await
                .map_err(|error| error.to_string())?,
            vec![
                AgentDeliveryPhase::Persisted.as_str(),
                AgentDeliveryPhase::Claimed.as_str(),
                AgentDeliveryPhase::EffectStarted.as_str(),
                AgentDeliveryPhase::MailboxAccepted.as_str(),
                AgentDeliveryPhase::Drained.as_str(),
                AgentDeliveryPhase::TurnSettled.as_str(),
            ]
        );

        router
            .enqueue(user_text("phases-rejected", &target, "reject me"))
            .await
            .map_err(|error| error.to_string())?;
        let claim = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "claim is missing".to_string())?;
        router
            .begin_injection(&claim, "turn-rejected")
            .await
            .map_err(|error| error.to_string())?;
        router
            .turn_settled(
                &claim,
                Some("turn-rejected".to_string()),
                AgentDeliveryOutcome::Failed,
                false,
                Some("target turn failed".to_string()),
                false,
                None,
            )
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            router
                .event_phases_for_test(&target, "phases-rejected")
                .await
                .map_err(|error| error.to_string())?,
            vec![
                AgentDeliveryPhase::Persisted.as_str(),
                AgentDeliveryPhase::Claimed.as_str(),
                AgentDeliveryPhase::EffectStarted.as_str(),
                AgentDeliveryPhase::TurnSettled.as_str(),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn target_and_workspace_retirement_forget_only_that_scope() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let database = workspace_database()?;
        let router = AgentRouter::with_database(temp.path().to_path_buf(), database)
            .map_err(|error| error.to_string())?;
        let retired = AgentAddress::new(WorkspaceId::from_name("workspace-b"), "retired");
        let sibling = AgentAddress::new(WorkspaceId::from_name("workspace-b"), "sibling");
        let other = AgentAddress::new(WorkspaceId::from_name("workspace-other"), "other");
        // `echo_product_notification_obligation` identifies a delivery by `(scope_id,
        // delivery_id)`, so one database scope admits each id exactly once even
        // when different inboxes share it. The fixture therefore gives every
        // target its own id; retirement only has to forget one target's rows.
        for (target, message_id) in [
            (&retired, "retirement-message"),
            (&sibling, "sibling-message"),
            (&other, "other-message"),
        ] {
            let message = user_text(message_id, target, "forget me");
            router
                .enqueue(message)
                .await
                .map_err(|error| error.to_string())?;
            let claim = router
                .claim_next(target)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "claim is missing".to_string())?;
            mark_completed(&router, &claim, &claim.payload.delivery_turn_id()).await?;
        }
        drop(
            router
                .retire_target(retired.clone())
                .await
                .map_err(|error| error.to_string())?,
        );
        assert!(
            router
                .records(&retired)
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        // The identity was purged, so the same id is admitted again rather than
        // reported as a duplicate.
        let readmitted = router
            .enqueue(user_text("retirement-message", &retired, "forget me"))
            .await
            .map_err(|error| error.to_string())?;
        assert!(!readmitted.duplicate);

        drop(
            router
                .retire_workspace(WorkspaceId::from_name("workspace-b"))
                .await
                .map_err(|error| error.to_string())?,
        );
        assert!(
            router
                .records(&sibling)
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        assert_eq!(
            router
                .records(&other)
                .await
                .map_err(|error| error.to_string())?
                .len(),
            1,
            "another workspace keeps its delivery history"
        );
        Ok(())
    }

    #[tokio::test]
    async fn three_workspace_inboxes_survive_restart_and_concurrent_drain() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().to_path_buf();
        let targets = [
            AgentAddress::new(WorkspaceId::from_name("workspace-a"), "conversation-a"),
            AgentAddress::new(WorkspaceId::from_name("workspace-b"), "conversation-b"),
            AgentAddress::new(WorkspaceId::from_name("workspace-c"), "conversation-c"),
        ];
        let router = AgentRouter::new(root.clone());
        for (index, target) in targets.iter().enumerate() {
            for message in 0..3 {
                router
                    .enqueue(user_text(
                        &format!("restart-{index}-{message}"),
                        target,
                        "survive",
                    ))
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        drop(router);

        let restarted = Arc::new(AgentRouter::new(root));
        let mut drains = Vec::new();
        for target in targets {
            let router = Arc::clone(&restarted);
            drains.push(tokio::spawn(async move {
                let mut delivered = 0_usize;
                while let Some(claim) = router
                    .claim_next(&target)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    mark_completed(&router, &claim, &claim.payload.delivery_turn_id()).await?;
                    delivered = delivered.saturating_add(1);
                }
                Ok::<usize, String>(delivered)
            }));
        }
        for drain in drains {
            let delivered = drain.await.map_err(|error| error.to_string())??;
            assert_eq!(delivered, 3);
        }
        Ok(())
    }

    #[tokio::test]
    async fn pending_and_claims_follow_admission_order_not_message_id() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let router = AgentRouter::new(temp.path().to_path_buf());
        let target = address();
        // The ids deliberately sort in the opposite order of admission, so any
        // id-based tie-break would deliver the newest turn first.
        for (message_id, text) in [
            ("z-first", "first"),
            ("m-second", "second"),
            ("a-third", "third"),
        ] {
            router
                .enqueue(user_text(message_id, &target, text))
                .await
                .map_err(|error| error.to_string())?;
        }
        let pending = router
            .pending(&target)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            pending
                .iter()
                .map(|message| message.message_id.as_str())
                .collect::<Vec<_>>(),
            vec!["z-first", "m-second", "a-third"],
            "pending keeps the FIFO admission order"
        );

        let first = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "first claim is missing".to_string())?;
        assert_eq!(first.message_id, "z-first");
        let turn_id = "turn-fifo-order".to_string();
        router
            .begin_injection(&first, turn_id.clone())
            .await
            .map_err(|error| error.to_string())?;
        router
            .mailbox_accepted(&first, turn_id.clone())
            .await
            .map_err(|error| error.to_string())?;
        // An attempt that already started an effect still owns a pending
        // delivery (a cold host must reconcile it) and still blocks newer work.
        let pending = router
            .pending(&target)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            pending
                .iter()
                .map(|message| message.message_id.as_str())
                .collect::<Vec<_>>(),
            vec!["z-first", "m-second", "a-third"]
        );
        assert!(
            router
                .claim_next(&target)
                .await
                .map_err(|error| error.to_string())?
                .is_none(),
            "the in-flight head must block the next delivery"
        );

        // The head already started its effect, so settlement continues from the
        // accepted mailbox instead of re-injecting it.
        router
            .drained(&first, turn_id.clone())
            .await
            .map_err(|error| error.to_string())?;
        router
            .turn_settled(
                &first,
                Some(turn_id),
                AgentDeliveryOutcome::Completed,
                true,
                None,
                false,
                None,
            )
            .await
            .map_err(|error| error.to_string())?;
        let second = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "second claim is missing".to_string())?;
        assert_eq!(second.message_id, "m-second");
        mark_completed(&router, &second, &second.payload.delivery_turn_id()).await?;
        let third = router
            .claim_next(&target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "third claim is missing".to_string())?;
        assert_eq!(third.message_id, "a-third");
        mark_completed(&router, &third, &third.payload.delivery_turn_id()).await?;
        assert!(
            router
                .pending(&target)
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn address_and_group_discovery_reopens_from_sql_without_any_sidecar() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let database = workspace_database()?;
        let root = temp.path().join("never-created-router-root");
        let router = AgentRouter::with_database(root.clone(), database.clone())
            .map_err(|error| error.to_string())?;
        let target = address();
        assert!(
            !router
                .target_exists(&target)
                .await
                .map_err(|error| error.to_string())?
        );
        assert!(
            router
                .list_targets()
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        router
            .enqueue(user_text("sql-discovery", &target, "one inbox"))
            .await
            .map_err(|error| error.to_string())?;
        let group = router
            .create_group(
                "SQL discovery group",
                AgentAddress::new(WorkspaceId::from_name("leader"), "leader"),
                vec![group_member("explorer")],
            )
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            !root.exists(),
            "the injected router must not create a metadata directory"
        );
        drop(router);

        let restarted_root = temp.path().join("another-uncreated-root");
        let restarted = AgentRouter::with_database(restarted_root.clone(), database)
            .map_err(|error| error.to_string())?;
        assert_eq!(
            restarted
                .list_targets()
                .await
                .map_err(|error| error.to_string())?,
            vec![target.clone()]
        );
        assert!(
            restarted
                .target_exists(&target)
                .await
                .map_err(|error| error.to_string())?
        );
        assert_eq!(
            restarted
                .list_groups()
                .await
                .map_err(|error| error.to_string())?,
            vec![group]
        );
        assert!(
            !restarted_root.exists(),
            "cold discovery must use SQL rather than sidecars"
        );
        let retirement = restarted
            .retire_target(target.clone())
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            !restarted
                .target_exists(&target)
                .await
                .map_err(|error| error.to_string())?
        );
        assert!(
            restarted
                .list_targets()
                .await
                .map_err(|error| error.to_string())?
                .is_empty()
        );
        drop(retirement);
        assert!(!restarted_root.exists());
        Ok(())
    }

    #[tokio::test]
    async fn target_retirement_rolls_back_delivery_when_metadata_delete_fails() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let database = workspace_database()?;
        let router = AgentRouter::with_database(temp.path().join("router"), database.clone())
            .map_err(|error| error.to_string())?;
        let target = address();
        router
            .enqueue(user_text(
                "rollback-retirement",
                &target,
                "keep current delivery",
            ))
            .await
            .map_err(|error| error.to_string())?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute_batch(
                "CREATE TEMP TRIGGER fail_agent_target_delete BEFORE DELETE ON echo_product_agent_inbox_target
                 BEGIN SELECT RAISE(ABORT, 'injected target retirement fault'); END;"
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        }).map_err(|error| error.to_string())?;
        assert!(router.retire_target(target.clone()).await.is_err());
        assert!(
            router
                .target_exists(&target)
                .await
                .map_err(|error| error.to_string())?
        );
        let records = router
            .records(&target)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            records.len(),
            1,
            "delivery deletion must roll back with discovery deletion"
        );
        assert_eq!(
            records.first().map(|record| record.phase),
            Some(AgentDeliveryPhase::Persisted)
        );
        Ok(())
    }

    #[tokio::test]
    async fn group_mutations_serialize_and_failed_write_keeps_old_current_content()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let database = workspace_database()?;
        let first = AgentRouter::with_database(temp.path().join("first"), database.clone())
            .map_err(|error| error.to_string())?;
        let second = AgentRouter::with_database(temp.path().join("second"), database.clone())
            .map_err(|error| error.to_string())?;
        let group = first
            .create_group(
                "group",
                AgentAddress::new(WorkspaceId::from_name("leader"), "leader"),
                vec![group_member("explorer")],
            )
            .await
            .map_err(|error| error.to_string())?;
        let (a, b) = tokio::join!(
            first.mutate_group_record(group.group_id.clone(), |group| {
                group.name.push('a');
                Ok(())
            }),
            second.mutate_group_record(group.group_id.clone(), |group| {
                group.name.push('b');
                Ok(())
            }),
        );
        a.map_err(|error| error.to_string())?;
        b.map_err(|error| error.to_string())?;
        let current = first
            .list_groups()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .next()
            .ok_or_else(|| "missing current group".to_string())?;
        assert!(matches!(current.name.as_str(), "groupab" | "groupba"));
        let before: i64 = database
            .read_blocking(None, |connection| {
                connection
                    .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                        row.get(0)
                    })
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
            })
            .map_err(|error| error.to_string())?;
        database.transaction_blocking(None, |transaction| {
            transaction.execute_batch(
                "CREATE TEMP TRIGGER fail_agent_group_update BEFORE UPDATE ON echo_product_agent_group
                 WHEN NEW.name = 'reject' BEGIN SELECT RAISE(ABORT, 'injected group write fault'); END;"
            ).map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
        }).map_err(|error| error.to_string())?;
        assert!(
            first
                .mutate_group_record(group.group_id, |group| {
                    group.name = "reject".into();
                    Ok(())
                })
                .await
                .is_err()
        );
        assert_eq!(
            second
                .list_groups()
                .await
                .map_err(|error| error.to_string())?,
            vec![current]
        );
        let after: i64 = database
            .read_blocking(None, |connection| {
                connection
                    .query_row("SELECT COUNT(*) FROM echo_agent_content_blob", [], |row| {
                        row.get(0)
                    })
                    .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))
            })
            .map_err(|error| error.to_string())?;
        assert_eq!(
            before, after,
            "a failed current-row update must not leak committed content"
        );
        Ok(())
    }
}
