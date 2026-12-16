//! Ordinary chat checkpoint identity, read through the original managed owners.
//! Product conversation/session IDs and independent Task/Framework generations
//! are not rewritten or selected by this application-private key family.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use echo_agent::memory::{
    ConversationProjectionCapability, ConversationProjectionLifecycle, ConversationStore,
    PersistenceCallContext,
};
use echo_agent::state::{
    RuntimeScopeLifecycle, RuntimeStateStore, RuntimeStateVersion, ScopeRetirementStatus,
};

const ORDINARY_GENERATION: &str = "echo-ordinary-runtime-v1";
pub(crate) const RESERVED_CONVERSATION_ID: &str =
    "conversation ID is reserved for internal checkpoints";

pub(crate) struct OrdinaryRuntimeSelection {
    pub(crate) runtime_state_id: String,
    pub(crate) committed_import_pending: bool,
}

fn ordinary_generation_base(identity: &str) -> Option<String> {
    let Ok((tag, captured_base, token)) =
        serde_json::from_str::<(String, String, String)>(identity)
    else {
        return None;
    };
    (tag == ORDINARY_GENERATION
        && uuid::Uuid::parse_str(&token).is_ok_and(|uuid| uuid.to_string() == token)
        && serde_json::to_string(&(tag, &captured_base, token)).is_ok_and(|wire| wire == identity))
    .then_some(captured_base)
}

pub(crate) fn is_reserved_ordinary_runtime_id(identity: &str) -> bool {
    ordinary_generation_base(identity).is_some()
}

pub(crate) fn is_ordinary_runtime_generation(identity: &str, base: &str) -> bool {
    ordinary_generation_base(identity).as_deref() == Some(base)
}

/// Select a committed ordinary checkpoint, or the first candidate for a truly
/// recreated conversation. The candidate becomes authoritative only when the
/// original pre-model checkpoint CAS commits it into the existing scope index.
/// The caller retains the original foreground/Pool/operation admission.
pub(crate) async fn select_ordinary_runtime_state_id(
    conversations: &dyn ConversationStore,
    runtime: &dyn RuntimeStateStore,
    base: &str,
) -> Result<OrdinaryRuntimeSelection> {
    if base.trim().is_empty() {
        bail!("ordinary runtime base identity must not be empty");
    }
    if conversations.projection_capability() != ConversationProjectionCapability::AtomicV1 {
        return Ok(OrdinaryRuntimeSelection {
            runtime_state_id: base.to_owned(),
            committed_import_pending: false,
        });
    }
    let started = Instant::now();
    let context = PersistenceCallContext::with_timeout(Duration::from_secs(30))?;
    let authority = conversations
        .get_projection_authority_with_context(context, base)
        .await?;
    if authority.as_ref().is_some_and(|authority| {
        authority.conversation_id != base
            || authority.lifecycle != ConversationProjectionLifecycle::Live
            || authority.epoch == 0
    }) {
        bail!("ordinary runtime conversation authority is not the original live owner");
    }
    let scope = runtime
        .load_scope_authority_with_context(context, base)
        .await?;
    if scope.as_ref().is_some_and(|scope| {
        scope.scope_id != base || scope.lifecycle == RuntimeScopeLifecycle::Retiring
    }) {
        bail!("ordinary runtime scope is foreign or still retiring");
    }
    // This existing index API has its original store deadline, not a new
    // timeout wrapper that could drop an in-flight physical store operation.
    let mut identities = runtime.runtime_state_ids(base).await?;
    if !identities.iter().any(|identity| identity == base) {
        identities.push(base.to_owned());
    }
    let mut current = None;
    let mut committed_import_pending = false;
    let mut retired = Vec::new();
    let mut inspected = 0usize;
    for identity in identities.iter().filter(|identity| {
        identity.as_str() == base || is_ordinary_runtime_generation(identity, base)
    }) {
        inspected += 1;
        let Some(state) = runtime
            .load_runtime_state_with_context(context, base, identity)
            .await?
        else {
            if identity != base {
                bail!("indexed ordinary runtime generation is absent");
            }
            continue;
        };
        if state.scope.scope_id != base || state.runtime_state_id != *identity {
            bail!("ordinary runtime generation belongs to another owner");
        }
        if matches!(state.version, RuntimeStateVersion::Retired { .. }) {
            if state.checkpoint.is_some() {
                bail!("retired ordinary runtime unexpectedly retains a checkpoint");
            }
            retired.push(identity.as_str());
            continue;
        }
        let checkpoint = state
            .checkpoint
            .as_ref()
            .context("ordinary runtime lost its checkpoint")?;
        if checkpoint.conversation_id != *identity {
            bail!("ordinary checkpoint identity differs from its runtime generation");
        }
        let payload = checkpoint.restore_managed_runtime_payload()?;
        if payload
            .transcript_projection
            .as_ref()
            .is_some_and(|projection| projection.generation_id != *identity)
        {
            bail!("ordinary checkpoint projection belongs to another generation");
        }
        if state.scope.lifecycle != RuntimeScopeLifecycle::Active {
            bail!("ordinary checkpoint scope is not active");
        }
        let live = authority
            .as_ref()
            .context("ordinary checkpoint has no conversation authority")?;
        if state.scope.conversation_epoch != Some(live.epoch)
            && !(identity == base
                && state.scope.conversation_epoch.is_none()
                && matches!(state.version, RuntimeStateVersion::Unmanaged { .. }))
        {
            // An existing import can advance the transcript before checkpoint
            // CAS. Its original managed consumer must repair that exact locator.
            let locator = conversations
                .get_latest_managed_import(base)
                .await?
                .context("ordinary runtime has no matching committed import")?;
            if locator.generation_id != *identity
                || locator.applied_epoch != live.epoch
                || state.scope.conversation_epoch != Some(locator.expected_epoch)
            {
                bail!("ordinary runtime epoch differs from its original import");
            }
            committed_import_pending = true;
        }
        if current.replace(identity.clone()).is_some() {
            bail!("multiple ordinary runtime generations claim the same conversation");
        }
        // Pending transcript work is kept on this identity and is settled by
        // the original Framework/managed consumer, never treated as empty.
    }
    let import = match (current.as_ref(), authority.as_ref()) {
        (None, Some(live)) => {
            let import = conversations
                .get_latest_managed_import_with_context(context, base)
                .await?
                .filter(|locator| locator.applied_epoch == live.epoch);
            if import.as_ref().is_some_and(|locator| {
                locator.conversation_id != base
                    || locator.expected_epoch == 0
                    || locator.expected_epoch.checked_add(1) != Some(live.epoch)
            }) {
                bail!("ordinary import has inconsistent conversation identity");
            }
            import
        }
        _ => None,
    };
    // A Framework checkpoint can reopen the scope even if the deleted
    // incarnation never had an ordinary checkpoint. A committed import can
    // also advance the live epoch before its ordinary checkpoint is saved.
    let epoch_before_import = authority.as_ref().map(|live| {
        import
            .as_ref()
            .map_or(live.epoch, |locator| locator.expected_epoch)
    });
    let runtime_state_id = if let Some(identity) = current {
        identity
    } else if !retired.is_empty()
        || scope
            .as_ref()
            .is_some_and(|scope| scope.lifecycle == RuntimeScopeLifecycle::Tombstoned)
        || epoch_before_import.is_some_and(|epoch| epoch > 1)
    {
        let persisted_scope = scope
            .as_ref()
            .context("recreated conversation has no scope authority")?;
        let live = authority
            .as_ref()
            .context("recreated conversation has no live authority")?;
        let recreated_epoch = epoch_before_import.context("recreated conversation has no epoch")?;
        let deleted_epoch = recreated_epoch
            .checked_sub(1)
            .filter(|epoch| *epoch > 0)
            .context("recreated conversation has no predecessor epoch")?;
        let expected_scope_epoch = match persisted_scope.lifecycle {
            RuntimeScopeLifecycle::Tombstoned => deleted_epoch,
            RuntimeScopeLifecycle::Active => recreated_epoch,
            RuntimeScopeLifecycle::Retiring => bail!("ordinary runtime scope is still retiring"),
        };
        if persisted_scope.conversation_epoch != Some(expected_scope_epoch) {
            bail!("retired ordinary runtime cannot be reused without completed recreation");
        }
        let receipt = runtime
            .load_completed_scope_retirement(context, base, deleted_epoch)
            .await?
            .context("recreated conversation is missing completed scope retirement")?;
        receipt.validate()?;
        let revision_matches = match persisted_scope.lifecycle {
            RuntimeScopeLifecycle::Tombstoned => receipt.scope.revision == persisted_scope.revision,
            _ => receipt.scope.revision < persisted_scope.revision,
        };
        if receipt.status != ScopeRetirementStatus::AlreadyCompleted
            || receipt.scope.scope_id != base
            || receipt.scope.conversation_epoch != Some(deleted_epoch)
            || !revision_matches
            || live.delete_receipt_retention_floor_epoch >= deleted_epoch
        {
            bail!("completed scope retirement does not match the recreated conversation");
        }
        for identity in &retired {
            let retired_epoch = runtime
                .load_retired_runtime_epoch_with_context(context, base, identity)
                .await?
                .context("retired ordinary checkpoint has no recorded conversation epoch")?;
            if retired_epoch > deleted_epoch {
                bail!("ordinary checkpoint retired in the current conversation");
            }
        }
        // A committed import can precede its checkpoint CAS. Preserve its
        // exact original generation even before that key enters the index.
        match import {
            Some(locator) => {
                let valid_generation = if !retired.is_empty() {
                    is_ordinary_runtime_generation(&locator.generation_id, base)
                } else {
                    locator.generation_id == base
                };
                if !valid_generation || retired.contains(&locator.generation_id.as_str()) {
                    bail!("recreated ordinary import does not name its new generation");
                }
                committed_import_pending = true;
                locator.generation_id
            }
            _ if !retired.is_empty() => serde_json::to_string(&(
                ORDINARY_GENERATION,
                base,
                uuid::Uuid::new_v4().to_string(),
            ))?,
            _ => base.to_owned(),
        }
    } else {
        if let Some(locator) = import {
            if locator.generation_id != base {
                bail!("ordinary import does not name its base generation");
            }
            committed_import_pending = true;
        }
        base.to_owned()
    };
    tracing::debug!(
        inspected,
        indexed_generations = identities.len(),
        elapsed_ms = started.elapsed().as_millis(),
        "ordinary runtime checkpoint identity selected from original stores"
    );
    Ok(OrdinaryRuntimeSelection {
        runtime_state_id,
        committed_import_pending,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_canonical_family_members_are_selected() -> Result<()> {
        let token = uuid::Uuid::new_v4().to_string();
        let identity = serde_json::to_string(&(ORDINARY_GENERATION, "original", token))?;
        assert!(is_ordinary_runtime_generation(&identity, "original"));
        assert!(!is_ordinary_runtime_generation(&identity, "foreign"));
        assert!(!is_ordinary_runtime_generation(
            &format!(" {identity}"),
            "original"
        ));
        assert!(!is_ordinary_runtime_generation(
            "echo-ordinary-runtime-v1:original:pretend",
            "original"
        ));
        assert!(!is_ordinary_runtime_generation(
            r#"["echo-ordinary-runtime-v1","original","not-a-uuid"]"#,
            "original"
        ));
        Ok(())
    }

    async fn stores() -> Result<(
        echo_agent::memory::SqliteConversationStore,
        echo_agent::state::SqliteRuntimeStateStore,
        u64,
    )> {
        let database = echo_agent::sqlite::SqliteDatabase::open_in_memory_core(
            echo_agent::sqlite::DatabaseKind::Workspace,
            "ordinary-runtime-tests",
            Some("global"),
        )?;
        let conversations =
            echo_agent::memory::SqliteConversationStore::from_database(database.clone())?;
        let runtime = echo_agent::state::SqliteRuntimeStateStore::from_database(database)?;
        let receipt = conversations
            .ensure_projection_epoch(echo_agent::memory::EnsureConversationProjectionRequest {
                conversation: echo_agent::memory::NewConversation {
                    conversation_id: "original".into(),
                    user_id: "fixture".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: None,
            })
            .await?;
        Ok((conversations, runtime, receipt.authority.epoch))
    }

    async fn save(runtime: &dyn RuntimeStateStore, identity: &str, epoch: u64) -> Result<()> {
        let scope = runtime.load_scope_authority("original").await?;
        let mut checkpoint = echo_agent::state::AgentCheckpoint::new(identity);
        checkpoint.payload = echo_agent::state::AgentCheckpoint::prepare_payload(
            Vec::new(),
            Some(echo_agent::state::TranscriptProjectionCheckpoint {
                generation_id: identity.into(),
                next_ordinal: 0,
                projected: Vec::new(),
                context_only: None,
            }),
        )?;
        let receipt = runtime
            .compare_and_save_checkpoint(echo_agent::state::RuntimeCheckpointCasRequest {
                scope_id: "original".into(),
                runtime_state_id: identity.into(),
                conversation_epoch: Some(epoch),
                expected_scope_revision: scope.map_or(0, |scope| scope.revision),
                expected_state_version: echo_agent::state::RuntimeStateExpectedVersion::Absent,
                checkpoint,
                managed_import: None,
            })
            .await?;
        assert_eq!(
            receipt.status,
            echo_agent::state::RuntimeCheckpointCasStatus::Applied
        );
        Ok(())
    }

    #[tokio::test]
    async fn original_base_coexists_with_independent_framework_generation() -> Result<()> {
        let (conversations, runtime, epoch) = stores().await?;
        save(&runtime, "independent-framework-owned-generation", epoch).await?;
        assert_eq!(
            select_ordinary_runtime_state_id(&conversations, &runtime, "original")
                .await?
                .runtime_state_id,
            "original"
        );
        save(&runtime, "original", epoch).await?;
        assert_eq!(
            select_ordinary_runtime_state_id(&conversations, &runtime, "original")
                .await?
                .runtime_state_id,
            "original"
        );
        assert_eq!(runtime.runtime_state_ids("original").await?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn recreated_active_scope_requires_completed_predecessor_retirement() -> Result<()> {
        check_recreated_active_scope_retirement(true).await
    }

    #[tokio::test]
    async fn recreated_active_scope_without_prior_chat_requires_completed_retirement() -> Result<()>
    {
        check_recreated_active_scope_retirement(false).await
    }

    async fn check_recreated_active_scope_retirement(had_ordinary_checkpoint: bool) -> Result<()> {
        use echo_agent::memory::{
            EnsureConversationProjectionRequest, ManagedConversationDelete, NewConversation,
        };

        let (conversations, runtime, epoch) = stores().await?;
        if had_ordinary_checkpoint {
            save(&runtime, "original", epoch).await?;
        }
        let deletion = echo_agent::state::delete_persisted_conversation_managed(
            &conversations,
            &runtime,
            ManagedConversationDelete::prepare("original", epoch)?,
        )
        .await?;
        assert_eq!(
            deletion.retirement.context("missing retirement")?.status,
            ScopeRetirementStatus::Completed
        );
        let recreated = conversations
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: NewConversation {
                    conversation_id: "original".into(),
                    user_id: "fixture".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: Some(epoch),
            })
            .await?;
        assert_eq!(recreated.authority.epoch, epoch + 1);
        save(&runtime, "independent-framework", recreated.authority.epoch).await?;
        let selected = select_ordinary_runtime_state_id(&conversations, &runtime, "original")
            .await?
            .runtime_state_id;
        if had_ordinary_checkpoint {
            assert!(is_ordinary_runtime_generation(&selected, "original"));
        } else {
            assert_eq!(selected, "original");
        }
        assert!(
            runtime
                .load_runtime_state("original", &selected)
                .await?
                .is_none()
        );

        runtime
            .database()
            .transaction(None, |tx| {
                tx.execute(
                    "UPDATE echo_agent_runtime_state_authorities
                     SET completed_retirements_json = '[]' WHERE scope_id = 'original'",
                    [],
                )
                .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
                Ok(())
            })
            .await?;
        let error = select_ordinary_runtime_state_id(&conversations, &runtime, "original")
            .await
            .err()
            .context("the reopened scope admitted ordinary chat without a retirement receipt")?;
        assert!(
            error
                .to_string()
                .contains("missing completed scope retirement")
        );
        assert_eq!(
            runtime.runtime_state_ids("original").await?.len(),
            1 + usize::from(had_ordinary_checkpoint)
        );
        Ok(())
    }

    #[tokio::test]
    async fn recreated_conversation_does_not_replace_checkpoint_retired_in_current_epoch()
    -> Result<()> {
        use echo_agent::memory::{
            EnsureConversationProjectionRequest, ManagedConversationDelete, NewConversation,
        };
        use echo_agent::state::{
            RuntimeGenerationRetireRequest, RuntimeGenerationRetireStatus,
            RuntimeStateExpectedVersion,
        };

        let (conversations, runtime, epoch) = stores().await?;
        let deletion = echo_agent::state::delete_persisted_conversation_managed(
            &conversations,
            &runtime,
            ManagedConversationDelete::prepare("original", epoch)?,
        )
        .await?;
        let completed = deletion.retirement.context("missing retirement")?;
        assert_eq!(completed.status, ScopeRetirementStatus::Completed);
        assert!(completed.manifest.items.is_empty());
        let recreated = conversations
            .ensure_projection_epoch(EnsureConversationProjectionRequest {
                conversation: NewConversation {
                    conversation_id: "original".into(),
                    user_id: "fixture".into(),
                    agent_type: None,
                    title: None,
                },
                expected_tombstone_epoch: Some(epoch),
            })
            .await?;
        assert_eq!(recreated.authority.epoch, epoch + 1);
        assert_eq!(
            select_ordinary_runtime_state_id(&conversations, &runtime, "original")
                .await?
                .runtime_state_id,
            "original"
        );
        save(&runtime, "original", recreated.authority.epoch).await?;
        let saved = runtime
            .load_runtime_state("original", "original")
            .await?
            .context("missing checkpoint before retirement")?;
        let RuntimeStateVersion::Managed { revision } = saved.version else {
            bail!("expected a managed checkpoint");
        };
        let retired = runtime
            .retire_runtime_generation(RuntimeGenerationRetireRequest::prepare(
                "original",
                "original",
                saved.scope.revision,
                RuntimeStateExpectedVersion::Managed { revision },
            )?)
            .await?;
        assert_eq!(retired.status, RuntimeGenerationRetireStatus::Retired);
        let error = select_ordinary_runtime_state_id(&conversations, &runtime, "original")
            .await
            .err()
            .context("selected a replacement for a checkpoint retired in the current epoch")?;
        assert!(
            error
                .to_string()
                .contains("retired in the current conversation")
        );
        assert_eq!(runtime.runtime_state_ids("original").await?, ["original"]);
        Ok(())
    }

    #[tokio::test]
    async fn committed_family_is_stable_and_two_ordinary_candidates_fail_closed() -> Result<()> {
        let (conversations, runtime, epoch) = stores().await?;
        let first = serde_json::to_string(&(
            ORDINARY_GENERATION,
            "original",
            uuid::Uuid::new_v4().to_string(),
        ))?;
        save(&runtime, &first, epoch).await?;
        assert_eq!(
            select_ordinary_runtime_state_id(&conversations, &runtime, "original")
                .await?
                .runtime_state_id,
            first
        );
        assert_eq!(
            select_ordinary_runtime_state_id(&conversations, &runtime, "original")
                .await?
                .runtime_state_id,
            first
        );
        let second = serde_json::to_string(&(
            ORDINARY_GENERATION,
            "original",
            uuid::Uuid::new_v4().to_string(),
        ))?;
        save(&runtime, &second, epoch).await?;
        let error = select_ordinary_runtime_state_id(&conversations, &runtime, "original")
            .await
            .err()
            .context("multiple ordinary runtime generations were accepted")?;
        assert!(
            error
                .to_string()
                .contains("multiple ordinary runtime generations")
        );
        Ok(())
    }
}
