//! Review scheduling — wires [`MemoryReviewer`] into the product lifecycle.
//!
//! Trigger paths (stage4 F1):
//! 1. **Optional — session end**: Disabled by default; callers may opt in.
//! 2. **Manual — `/memory-review` command**: User-initiated full review.
//! 3. **Scheduled — Dreaming**: A cron-driven `Dreaming::run` pass does
//!    recall-frequency-driven promotion + staleness demote (replaces the old
//!    "every-N-writes" write-counter trigger, which coupled review cadence to
//!    write volume instead of recall value).
//!
//! The struct is self-contained: given a `Store`, an `echo_agent_dir`, and a
//! [`ReviewConfig`], it creates analysis and audit dependencies on demand and
//! persists semantic proposals into the workspace Review Inbox.

use echo_agent::evolution::{
    Curator, CuratorConfig, EvolutionObserver, MemoryLayerManager, MemoryReviewer,
    MemoryRuntimeIntegrationBuilder, ReviewChange, ReviewConfig, ReviewReport,
    SkillCandidateDetector,
};
use echo_agent::memory::Store;
use echo_agent::memory::TypedMemoryStore;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};

use super::background_review_owner::{
    BackgroundReviewReceipt, BackgroundReviewRegistry, ReviewReceiptStore,
};
use super::evidence::{
    EvidenceCandidate, EvidenceCandidateDraft, EvidenceKind, EvidenceRef, EvidenceSource,
    EvidenceStore, capture_memory_conflict,
};
#[cfg(test)]
use super::managed_memory::ManagedMemoryMutationStatus;
use super::managed_memory::{
    ManagedMemoryAction, ManagedMemoryMutation, ManagedMemoryPage, ManagedMemoryRow, RuleEdit,
    list_managed_rule_conflicts, memory_approval, validate_memory_content,
};
use super::projection::{
    HotMemoryProjectionControl, HotMemoryProjectionRepair, MemoryProjectionObserver,
    RuleProjectionTargets,
};
pub use super::projection::{MemoryProjectionSettlementReceipt, MemoryProjectionSettlementStatus};
#[cfg(test)]
use super::projection::{
    RuleProjectionFault, projection_target_bindings, settle_hot_memory_projection_for_binding,
};
use super::rule_promoter::{
    ReviewedRuleProposal, RulePromotionPhase, RuleProposalPage, RuleReviewScope,
};
use super::rule_promoter::{RulePromoter, RulePromotionError, RulePromotionReceipt, RuleProposal};
#[cfg(test)]
pub(crate) use super::skill_lifecycle::skill_mutation_authority_with_database;
use super::sqlite_ops::EvolutionStore;

#[derive(Clone)]
pub(crate) struct ReviewBinding {
    pub(crate) authority_scope: String,
    pub(crate) workspace_generation: String,
    pub(crate) echo_agent_dir: PathBuf,
    /// Optional linked repository root. Its `AGENTS.md` chain and
    /// `.echo/skills/` are project-owned inputs, distinct from EKO state.
    pub(crate) project_root: Option<PathBuf>,
    store: Arc<dyn Store>,
    pub(crate) generation: u64,
    layer_manager: Arc<Mutex<Option<Arc<MemoryLayerManager>>>>,
    pub(crate) projection_observer: Arc<MemoryProjectionObserver>,
    /// Shared SQLite evolution owner.
    ///
    /// `None` means no owner was injected: receipts, inboxes, change audits and
    /// memory layer managers fail explicitly without opening file backends.
    /// Echo production injects the owner in
    /// [`ReviewIntegration::with_evolution_store`].
    pub(crate) evolution: Option<Arc<EvolutionStore>>,
}

impl ReviewBinding {
    pub(crate) fn curator(&self) -> Curator {
        match &self.evolution {
            Some(store) => curator_with_database(store.database(), store.scope_id()),
            None => failed_curator("curator requires an injected EvolutionStore".into()),
        }
    }

    /// Shared mutation-operation owner of this binding.
    pub(crate) fn operations(
        &self,
    ) -> Result<Arc<echo_agent::evolution::SqliteMutationOperations>, echo_agent::error::ReactError>
    {
        let store = self.evolution.as_ref().ok_or_else(|| {
            echo_agent::error::ReactError::Other(
                "skill/candidate/rule operations require an injected EvolutionStore (shared SQLite \
                 database owner); the retired curator operation journals no longer exist"
                    .to_string(),
            )
        })?;
        Ok(store.operations_arc())
    }

    /// Review Inbox store pinned to this binding.
    ///
    /// Without an injected owner the store is owner-less and every operation
    /// fails explicitly; there is no JSONL inbox fallback.
    pub(crate) fn evidence_store(&self) -> EvidenceStore {
        match &self.evolution {
            Some(store) => EvidenceStore::with_sqlite(Arc::clone(store), &self.echo_agent_dir),
            None => EvidenceStore::unwired(&self.echo_agent_dir),
        }
    }

    /// Background review receipt owner pinned to this binding.
    pub(crate) fn receipt_store(&self) -> Result<ReviewReceiptStore, String> {
        let store = self.evolution.as_ref().ok_or_else(|| {
            "background review receipts require an injected EvolutionStore (shared SQLite \
             database owner); the retired background-review.jsonl file journal no longer exists"
                .to_string()
        })?;
        Ok(ReviewReceiptStore::with_sqlite(Arc::clone(store)))
    }

    /// Durable audit log for memory/skill/rule mutations.
    ///
    /// The log is the shared SQLite change log of the injected owner. Without
    /// one this fails explicitly instead of opening `change-log.jsonl`.
    pub(crate) fn change_log(
        &self,
    ) -> Result<Arc<dyn echo_agent::evolution::ChangeLog>, echo_agent::error::ReactError> {
        let store = self.evolution.as_ref().ok_or_else(|| {
            echo_agent::error::ReactError::Other(
                "evolution change audit requires an injected EvolutionStore (shared SQLite \
                 database owner); the retired change-log.jsonl file log no longer exists"
                    .to_string(),
            )
        })?;
        Ok(store.change_log_dyn())
    }
}

struct ReviewBindingState {
    current: ReviewBinding,
    active_passes: usize,
    pending_triggers: VecDeque<QueuedTrigger>,
    trigger_delivery_failures: u64,
    rejected_triggers: u64,
    last_trigger_delivery_error: Option<String>,
}

pub(crate) struct ReviewBindingControl {
    state: Mutex<ReviewBindingState>,
    pub(crate) background_review_admission: tokio::sync::Mutex<()>,
    pub(crate) background_reviews: Mutex<BackgroundReviewRegistry>,
}

#[derive(Clone)]
struct QueuedTrigger {
    /// Inbox store of the binding that accepted this trigger. Holding the store
    /// keeps SQLite rows on the same database owner as the Review Inbox.
    evidence_store: EvidenceStore,
    draft: EvidenceCandidateDraft,
}

const MAX_PENDING_TRIGGERS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TriggerDeliveryStatus {
    pub pending: usize,
    pub failures: u64,
    pub rejected: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewGenerationError {
    CounterExhausted(&'static str),
    TriggerSettlement { pending: usize, last_error: String },
}

impl std::fmt::Display for ReviewGenerationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CounterExhausted(counter) => {
                write!(formatter, "memory evolution {counter} counter exhausted")
            }
            Self::TriggerSettlement {
                pending,
                last_error,
            } => write!(
                formatter,
                "memory trigger settlement failed with {pending} candidate(s) still pending: {last_error}"
            ),
        }
    }
}

impl std::error::Error for ReviewGenerationError {}

/// Pins one review or evolution pass to an immutable workspace binding.
/// Dropping the lease, including through future cancellation, releases the
/// workspace transition admission automatically.
#[must_use]
#[derive(Clone)]
pub struct ReviewGenerationLease {
    pub(crate) receipt: Arc<ReviewGenerationReceipt>,
}

pub(crate) struct MemoryBackupGuard {
    _memory: tokio::sync::OwnedMutexGuard<()>,
    _rule: tokio::sync::OwnedMutexGuard<()>,
    _lease: ReviewGenerationLease,
}

pub(crate) struct ReviewGenerationReceipt {
    pub(crate) control: Arc<ReviewBindingControl>,
    pub(crate) binding: ReviewBinding,
    pub(crate) projection_observer: Arc<MemoryProjectionObserver>,
    pub(crate) hot_memory_projection: Arc<HotMemoryProjectionControl>,
}

impl ReviewGenerationLease {
    pub fn layer_manager(&self) -> echo_agent::error::Result<Arc<MemoryLayerManager>> {
        layer_manager_for_binding(&self.receipt.binding, &self.receipt.projection_observer)
    }

    /// Evidence inbox pinned to the same workspace as this pass.
    pub fn evidence_store(&self) -> EvidenceStore {
        self.receipt.binding.evidence_store()
    }

    /// Re-run the deterministic Skill candidate detector against this exact
    /// workspace binding. The caller may use this after accepting a reviewed
    /// WorkflowPattern or DebuggingLesson without starting a second review
    /// generation or creating a competing memory owner.
    pub async fn detect_skill_candidates(
        &self,
    ) -> Result<echo_agent::evolution::CandidateReport, String> {
        let binding = &self.receipt.binding;
        let evolution = binding
            .evolution
            .as_ref()
            .ok_or_else(|| "candidate detection requires injected EvolutionStore".to_string())?;
        let committer = echo_agent::evolution::SqliteMemoryMutationCommitter::with_memory(
            evolution.database().clone(),
            evolution.scope_id(),
            binding.store.clone(),
        )
        .map_err(|error| error.to_string())?;
        let typed_store = TypedMemoryStore::new(binding.store.clone());
        let mut detector = SkillCandidateDetector::new(binding.curator());
        if let Some(committer) = committer {
            detector = detector.with_binding_committer(Arc::new(committer));
            detector
                .detect_with_binding_committer()
                .await
                .map_err(|error| error.to_string())
        } else {
            detector =
                detector.with_operations(binding.operations().map_err(|error| error.to_string())?);
            let change_log = binding.change_log().map_err(|error| error.to_string())?;
            detector
                .detect(&typed_store, change_log.as_ref())
                .await
                .map_err(|error| error.to_string())
        }
    }

    /// Turn one explicitly reviewed Background Reviewer Skill proposal into a
    /// durable candidate through the framework Skill owner. The candidate is
    /// still a proposal and requires the existing draft review and activation
    /// gates before runtime publication.
    pub async fn register_reviewed_skill_candidate(
        &self,
        evidence: &EvidenceCandidate,
    ) -> Result<echo_agent::evolution::SkillCandidate, String> {
        if evidence.kind != EvidenceKind::Skill {
            return Err("candidate is not a Skill review proposal".to_string());
        }
        let digest = Sha256::digest(evidence.content.as_bytes());
        let name = format!("reviewed-skill-{}", hex::encode(&digest[..8]));
        let topic = evidence
            .topic
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "reviewed-skill".to_string());
        let candidate = echo_agent::evolution::SkillCandidate::from_reviewed(
            &name,
            evidence.content.clone(),
            topic,
            evidence.confidence,
        );
        let binding = &self.receipt.binding;
        let evolution = binding
            .evolution
            .as_ref()
            .ok_or_else(|| "Skill candidate registration requires EvolutionStore".to_string())?;
        let committer = echo_agent::evolution::SqliteMemoryMutationCommitter::with_memory(
            evolution.database().clone(),
            evolution.scope_id(),
            binding.store.clone(),
        )
        .map_err(|error| error.to_string())?;
        let typed_store = TypedMemoryStore::new(binding.store.clone());
        let mut detector = SkillCandidateDetector::new(binding.curator());
        let report = if let Some(committer) = committer {
            detector = detector.with_binding_committer(Arc::new(committer));
            let change_log = binding.change_log().map_err(|error| error.to_string())?;
            detector
                .register_explicit_candidate(&typed_store, change_log.as_ref(), candidate.clone())
                .await
        } else {
            detector =
                detector.with_operations(binding.operations().map_err(|error| error.to_string())?);
            let change_log = binding.change_log().map_err(|error| error.to_string())?;
            detector
                .register_explicit_candidate(&typed_store, change_log.as_ref(), candidate.clone())
                .await
        }
        .map_err(|error| error.to_string())?;
        Ok(report
            .new_candidates
            .into_iter()
            .next()
            .or_else(|| report.reinforced.first().map(|_| candidate.clone()))
            .unwrap_or(candidate))
    }

    /// Framework memory store pinned to the same workspace generation.
    pub fn memory_store(&self) -> Arc<dyn Store> {
        self.receipt.binding.store.clone()
    }

    /// Compare one pinned binding; separate live getters could observe a
    /// workspace rebind between reading the root and its durable generation.
    pub(crate) fn matches_workspace_binding(
        &self,
        echo_agent_dir: &std::path::Path,
        authority_scope: &str,
        workspace_generation: &str,
    ) -> Result<bool, String> {
        let binding = &self.receipt.binding;
        let matches = binding.echo_agent_dir == echo_agent_dir
            && binding.authority_scope == authority_scope
            && binding.workspace_generation == workspace_generation;
        if matches
            && !self
                .receipt
                .control
                .background_reviews
                .lock()
                .map_err(|_| "Background Review admission registry is poisoned".to_string())?
                .accepting
        {
            return Err("workspace Background Review owner is closed".to_string());
        }
        Ok(matches)
    }

    pub(crate) fn receipt_store(&self) -> Result<ReviewReceiptStore, String> {
        self.receipt.binding.receipt_store()
    }

    pub fn background_review_receipt(
        &self,
        operation_id: &str,
    ) -> Result<Option<BackgroundReviewReceipt>, String> {
        self.receipt_store()?.receipt(operation_id)
    }

    /// Workspace-local `.echo` root pinned by this generation.
    pub fn echo_agent_dir(&self) -> &std::path::Path {
        &self.receipt.binding.echo_agent_dir
    }
}

pub(crate) fn layer_manager_for_binding(
    binding: &ReviewBinding,
    observer: &Arc<MemoryProjectionObserver>,
) -> echo_agent::error::Result<Arc<MemoryLayerManager>> {
    let evolution = binding.evolution.as_ref().ok_or_else(|| {
        echo_agent::error::ReactError::Other(
            "memory layer manager requires an injected EvolutionStore".into(),
        )
    })?;
    let mut manager = binding
        .layer_manager
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(manager) = manager.as_ref() {
        return Ok(Arc::clone(manager));
    }
    let mut builder =
        MemoryRuntimeIntegrationBuilder::new(binding.echo_agent_dir.clone(), binding.store.clone())
            .evolution_observer(observer.clone());
    let committer = echo_agent::evolution::SqliteMemoryMutationCommitter::with_memory(
        evolution.database().clone(),
        evolution.scope_id(),
        binding.store.clone(),
    )?;
    builder = builder
        .change_log(binding.change_log()?)
        .mutation_operations(binding.operations()?);
    if let Some(committer) = committer {
        builder = builder.warm_mutation_committer(Arc::new(committer));
    }
    let created = Arc::new(builder.build_layer_manager()?);
    *manager = Some(Arc::clone(&created));
    Ok(created)
}

impl crate::tasks::task_runtime::store::RunDriverExecutionReceipt for ReviewGenerationLease {
    fn release(self: Box<Self>) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(async move {
            let receipt = self.settle_hot_memory_projection().await;
            if receipt.status == MemoryProjectionSettlementStatus::Degraded {
                tracing::warn!(
                    authority_scope = %receipt.authority_scope,
                    workspace_generation = %receipt.workspace_generation,
                    revision = %receipt.revision,
                    pending_revision = ?receipt.pending_revision,
                    error = ?receipt.error,
                    "run release retained committed hot-memory projection debt"
                );
            }
            drop(self);
        })
    }
}

impl Drop for ReviewGenerationReceipt {
    fn drop(&mut self) {
        let mut state = self
            .control
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active_passes = state.active_passes.saturating_sub(1);
    }
}

fn flush_queued_triggers_locked(state: &mut ReviewBindingState) {
    while let Some(queued) = state.pending_triggers.front().cloned() {
        match queued.evidence_store.upsert(queued.draft) {
            Ok(_) => {
                state.pending_triggers.pop_front();
            }
            Err(error) => {
                state.trigger_delivery_failures = state.trigger_delivery_failures.saturating_add(1);
                let failures = state.trigger_delivery_failures;
                state.last_trigger_delivery_error = Some(error.clone());
                tracing::error!(%error, failures, "queued memory trigger delivery failed");
                break;
            }
        }
    }
}

/// Bridges the framework's review system into the product lifecycle.
///
/// Self-contained: callers only need a `Store`, the `.echo-agent/` directory
/// path, and an optional [`ReviewConfig`]. All framework-level plumbing
/// (`MemoryLayerManager`, `ChangeLog`, `TypedMemoryStore`) is created
/// internally on each review pass.
pub struct ReviewIntegration {
    config: ReviewConfig,
    /// Immutable project I/O of this original host. Learned rules and review
    /// receipts remain in the local binding's EKO data directory.
    pub(crate) project_file_system: Option<Arc<dyn echo_agent::tools::filesystem::FileSystem>>,
    /// Single authority for workspace directory, Store and generation. The
    /// pair must never be read or published through independent locks.
    pub(crate) binding: Arc<ReviewBindingControl>,
    /// One observer shared by the generation-bound layer manager. It marks the
    /// latest hot-memory revision dirty and forwards framework hook events.
    pub(crate) forwarding_evolution_observer: Arc<RwLock<Option<Arc<dyn EvolutionObserver>>>>,
    /// Serializes promotion recovery, publication, and projection settlement.
    pub(crate) promotion_gate: Arc<tokio::sync::Mutex<()>>,
    /// Every live primary/pool sharing this binding belongs to one target set.
    /// Workspace host reuse adds targets rather than replacing bootstrap ones.
    pub(crate) rule_projection_targets: Arc<RwLock<RuleProjectionTargets>>,
    /// Canonical binding snapshot acknowledged after publishing every target's
    /// project context. Instruction files remain the content authority; this
    /// is only a runtime publication receipt, not a second rule authority.
    pub(crate) rule_projection_snapshot:
        RwLock<Option<crate::unified_memory::InstructionProjectionSnapshot>>,
    pub(crate) hot_memory_projection: Arc<HotMemoryProjectionControl>,
    #[cfg(test)]
    pub(crate) rule_projection_fault: Mutex<Option<RuleProjectionFault>>,
}

impl ReviewIntegration {
    pub(crate) fn try_memory_backup_guard(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
    ) -> anyhow::Result<MemoryBackupGuard> {
        let rule = self
            .promotion_gate
            .clone()
            .try_lock_owned()
            .map_err(|_| anyhow::anyhow!("learned rules are being updated; retry backup"))?;
        let lease = self.lease_generation()?;
        self.validate_memory_runtime(&lease, runtime)?;
        let memory = lease.layer_manager()?.try_backup_guard()?;
        let operations = lease.receipt.binding.operations()?;
        anyhow::ensure!(
            operations
                .incomplete(super::rule_promoter::PROMOTION_KIND)?
                .is_empty()
                && operations
                    .incomplete(super::rule_promoter::RULE_EDIT_KIND)?
                    .is_empty(),
            "learned-rule changes are awaiting settlement; retry backup"
        );
        Ok(MemoryBackupGuard {
            _memory: memory,
            _rule: rule,
            _lease: lease,
        })
    }

    fn validate_memory_runtime(
        &self,
        lease: &ReviewGenerationLease,
        runtime: &crate::state::ScopedChatRuntime,
    ) -> anyhow::Result<()> {
        let database = runtime.business_database();
        let binding = &lease.receipt.binding;
        anyhow::ensure!(
            lease
                .matches_workspace_binding(
                    &runtime.product_data_root(),
                    &crate::state::business_schema::business_scope_id(&database),
                    runtime.workspace_generation(),
                )
                .map_err(anyhow::Error::msg)?
                && binding
                    .evolution
                    .as_ref()
                    .is_some_and(|owner| owner.database().same_owner(&database)),
            "memory owner differs from the captured workspace"
        );
        Ok(())
    }

    pub async fn list_managed_memories(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
        after: Option<&str>,
        limit: Option<usize>,
    ) -> anyhow::Result<ManagedMemoryPage> {
        let _rule = self.promotion_gate.lock().await;
        let lease = self.lease_generation()?;
        self.validate_memory_runtime(&lease, runtime)?;
        self.settle_managed_rule_edits(&lease).await?;
        let manager = lease.layer_manager()?;
        let limit = limit.unwrap_or(25).clamp(1, 50);
        let mut entries = manager.management_entries(after, limit + 1).await?;
        let has_more = entries.len() > limit;
        entries.truncate(limit);
        let next_cursor = if has_more {
            entries.last().map(|memory| memory.entry.key.clone())
        } else {
            None
        };
        let rule_conflicts = list_managed_rule_conflicts(
            &lease.echo_agent_dir().join("learned-rules.md"),
            lease.receipt.binding.operations()?.as_ref(),
        )?;
        Ok(ManagedMemoryPage {
            rule_conflicts,
            entries: entries
                .into_iter()
                .map(ManagedMemoryRow::from_entry)
                .collect::<anyhow::Result<_>>()?,
            next_cursor,
        })
    }

    pub async fn mutate_managed_memory(
        &self,
        runtime: &crate::state::ScopedChatRuntime,
        memory_id: &str,
        expected_version: u64,
        action: ManagedMemoryAction,
        request_id: uuid::Uuid,
        content: Option<&str>,
    ) -> anyhow::Result<ManagedMemoryMutation> {
        use super::managed_memory::ManagedMemoryMutationStatus::*;
        let replacement = match action {
            ManagedMemoryAction::Revise => Some(validate_memory_content(content)?),
            _ => None,
        };
        let _rule = self.promotion_gate.lock().await;
        let lease = self.lease_generation()?;
        if self.validate_memory_runtime(&lease, runtime).is_err() {
            return Ok(ManagedMemoryMutation::stale_scope());
        }
        self.settle_managed_rule_edits(&lease).await?;
        let manager = lease.layer_manager()?;
        let current = manager.management_entry(memory_id).await?;
        let binding = &lease.receipt.binding;
        let approval = memory_approval(
            &binding.authority_scope,
            &binding.workspace_generation,
            memory_id,
            expected_version,
            action,
            request_id,
        );
        let operations = binding.operations()?;
        let prior = if action == ManagedMemoryAction::Confirm {
            None
        } else {
            operations.record(&approval.approval_id)?
        };
        let status = if let Some(record) = prior {
            let edit = RuleEdit::from_record(&record)?;
            anyhow::ensure!(
                edit.matches_request(memory_id, expected_version, action, replacement)?,
                "memory request ID was reused for a different edit"
            );
            self.settle_managed_rule_edit(&lease, &record).await?
        } else if let Some(current) = current {
            let retry_confirm = action == ManagedMemoryAction::Confirm
                && current.entry.meta.status == echo_agent::memory::MemoryStatus::Active
                && current
                    .entry
                    .meta
                    .provenance
                    .approval
                    .as_ref()
                    .is_some_and(|saved| {
                        saved.approval_id == approval.approval_id
                            && saved.reviewer == approval.reviewer
                    });
            if retry_confirm {
                AlreadyConfirmed
            } else if current.generation != expected_version {
                Conflict
            } else {
                let (_, linked_rule) =
                    super::rule_promoter::split_promotion_marker(&current.entry.content)?;
                if let Some(linked_rule) =
                    linked_rule.filter(|_| action != ManagedMemoryAction::Confirm)
                {
                    self.preflight_rule_projection(&lease)?;
                    let promoter = RulePromoter::new(lease.memory_store());
                    let edit = RuleEdit::prepare(
                        &promoter,
                        operations.as_ref(),
                        &current,
                        linked_rule,
                        replacement,
                        approval,
                        &lease.echo_agent_dir().join("learned-rules.md"),
                    )?;
                    let record = edit.claim(operations.as_ref())?;
                    self.settle_managed_rule_edit(&lease, &record).await?
                } else {
                    let result = match action {
                        ManagedMemoryAction::Confirm => manager
                            .confirm_managed_memory(memory_id, expected_version, approval)
                            .await
                            .map(|_| Applied),
                        ManagedMemoryAction::Revise => manager
                            .revise_managed_memory(
                                memory_id,
                                expected_version,
                                replacement.ok_or_else(|| {
                                    anyhow::anyhow!("missing content for memory revision")
                                })?,
                                Some(approval),
                            )
                            .await
                            .map(|_| Applied),
                        ManagedMemoryAction::Forget => manager
                            .delete_managed_memory(memory_id, expected_version)
                            .await
                            .map(|deleted| if deleted { Deleted } else { Conflict }),
                    };
                    match result {
                        Ok(status) => status,
                        Err(error)
                            if echo_agent::evolution::is_stale_memory_proposal_error(&error) =>
                        {
                            Conflict
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        } else {
            Conflict
        };
        // Mutation state and projection state are separately observable: a
        // committed memory value must not be reported as a failed write just
        // because the prompt snapshot could not be refreshed.
        let mut projection = None;
        if matches!(status, Applied | AlreadyConfirmed | Deleted) {
            projection = Some(lease.settle_hot_memory_projection().await);
        }
        let entry = if status == Deleted {
            None
        } else {
            manager
                .management_entry(memory_id)
                .await?
                .map(ManagedMemoryRow::from_entry)
                .transpose()?
        };
        let message = match status {
            Conflict => {
                Some("This memory changed. Reload it and review the latest version.".to_string())
            }
            PartialRuleConflict => {
                let path = lease.echo_agent_dir().join("learned-rules.md");
                let effect = if action == ManagedMemoryAction::Forget {
                    "记忆已忘记"
                } else {
                    "记忆已修订"
                };
                Some(format!(
                    "{effect}。已保留外部修改的关联规则。请在 {} 检查规则。",
                    path.display()
                ))
            }
            _ => None,
        };
        let mut message = message;
        if message.is_none()
            && projection.as_ref().is_some_and(|settlement| {
                settlement.status != MemoryProjectionSettlementStatus::Settled
            })
        {
            let reason = projection
                .as_ref()
                .and_then(|settlement| settlement.error.as_deref())
                .unwrap_or("unknown error");
            message = Some(format!(
                "已保存，但界面显示尚未更新：{reason}。只需重试投影，不要重写记忆。"
            ));
        }
        Ok(ManagedMemoryMutation {
            status,
            entry,
            message,
            projection,
        })
    }

    pub(crate) async fn publish_managed_hot_memory(
        &self,
        lease: &ReviewGenerationLease,
    ) -> anyhow::Result<()> {
        let projection = lease.settle_hot_memory_projection().await;
        anyhow::ensure!(
            projection.status == MemoryProjectionSettlementStatus::Settled,
            "memory was updated but context publication is pending: {}",
            projection.error.as_deref().unwrap_or("unknown error")
        );
        Ok(())
    }

    pub fn with_project_file_system(
        mut self,
        files: Arc<dyn echo_agent::tools::filesystem::FileSystem>,
    ) -> Self {
        self.project_file_system = Some(files);
        self
    }

    /// Inject the shared SQLite evolution owner.
    ///
    /// With this set, the Review Inbox, background review receipts, mutation
    /// operations and the rule/skill change log all use the workspace database
    /// instead of the retired JSONL files. Echo production wiring calls this
    /// right after construction.
    pub fn with_evolution_store(self, evolution: Arc<EvolutionStore>) -> Self {
        {
            let mut state = self
                .binding
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.current.evolution = Some(evolution);
        }
        self
    }

    /// Create a new review integration with the given config.
    pub fn new(config: ReviewConfig, echo_agent_dir: PathBuf, store: Arc<dyn Store>) -> Self {
        Self::new_scoped_with_project_root(
            config,
            echo_agent_dir,
            store,
            "global".to_string(),
            "global".to_string(),
            None,
        )
    }

    pub fn new_with_project_root(
        config: ReviewConfig,
        echo_agent_dir: PathBuf,
        store: Arc<dyn Store>,
        project_root: Option<PathBuf>,
    ) -> Self {
        Self::new_scoped_with_project_root(
            config,
            echo_agent_dir,
            store,
            "global".to_string(),
            "global".to_string(),
            project_root,
        )
    }

    pub fn new_scoped(
        config: ReviewConfig,
        echo_agent_dir: PathBuf,
        store: Arc<dyn Store>,
        authority_scope: String,
        workspace_generation: String,
    ) -> Self {
        Self::new_scoped_with_project_root(
            config,
            echo_agent_dir,
            store,
            authority_scope,
            workspace_generation,
            None,
        )
    }

    pub fn new_scoped_with_project_root(
        config: ReviewConfig,
        echo_agent_dir: PathBuf,
        store: Arc<dyn Store>,
        authority_scope: String,
        workspace_generation: String,
        project_root: Option<PathBuf>,
    ) -> Self {
        let forwarding_evolution_observer = Arc::new(RwLock::new(None));
        let projection_gate = Arc::new(tokio::sync::Mutex::new(()));
        let memory_projection_observer = Arc::new(MemoryProjectionObserver::new(
            forwarding_evolution_observer.clone(),
            projection_gate.clone(),
        ));
        let rule_projection_targets = Arc::new(RwLock::new(RuleProjectionTargets::default()));
        let hot_memory_projection = Arc::new(HotMemoryProjectionControl {
            gate: projection_gate,
            repair: tokio::sync::Mutex::new(HotMemoryProjectionRepair {
                accepting: true,
                task: None,
            }),
            snapshot: RwLock::new(None),
            targets: rule_projection_targets.clone(),
            source: Arc::new(crate::unified_memory::HotMemoryProjectionSource::new()),
            active_generation: AtomicU64::new(0),
            settled_dirty_epoch: AtomicU64::new(0),
            #[cfg(test)]
            projection_reads: AtomicU64::new(0),
        });
        #[allow(unused_mut)]
        let mut integration = Self {
            config,
            project_file_system: None,
            binding: Arc::new(ReviewBindingControl {
                state: Mutex::new(ReviewBindingState {
                    current: ReviewBinding {
                        authority_scope,
                        workspace_generation,
                        echo_agent_dir,
                        project_root,
                        store,
                        generation: 0,
                        layer_manager: Arc::new(Mutex::new(None)),
                        projection_observer: memory_projection_observer,
                        evolution: None,
                    },
                    active_passes: 0,
                    pending_triggers: VecDeque::new(),
                    trigger_delivery_failures: 0,
                    rejected_triggers: 0,
                    last_trigger_delivery_error: None,
                }),
                background_review_admission: tokio::sync::Mutex::new(()),
                background_reviews: Mutex::new(BackgroundReviewRegistry {
                    accepting: true,
                    tasks: Vec::new(),
                }),
            }),
            forwarding_evolution_observer,
            promotion_gate: Arc::new(tokio::sync::Mutex::new(())),
            rule_projection_targets,
            rule_projection_snapshot: RwLock::new(None),
            hot_memory_projection,
            #[cfg(test)]
            rule_projection_fault: Mutex::new(None),
        };
        // Tests get a real SQLite owner derived from their fixture state root so
        // no case silently exercises a file backend. Production must inject the
        // shared owner explicitly with `with_evolution_store`.
        #[cfg(test)]
        let integration = {
            let _ = integration.adopt_test_evolution_store();
            integration
        };
        integration
    }

    /// Bind a SQLite owner derived from this fixture's state root.
    ///
    /// Test wiring only: production injects the database the rest of the
    /// product already owns.
    #[cfg(test)]
    fn adopt_test_evolution_store(&self) -> Result<(), String> {
        let echo_agent_dir = self
            .binding
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .current
            .echo_agent_dir
            .clone();
        let owner = test_evolution_store(&echo_agent_dir)?;
        let mut state = self
            .binding
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.current.evolution.is_none() {
            state.current.evolution = Some(owner);
        }
        Ok(())
    }

    /// Drop the owner so a case can assert the explicit un-injected failure.
    #[cfg(test)]
    fn clear_evolution_store(&self) {
        self.binding
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .current
            .evolution = None;
    }

    /// 仅给隔离测试的已有记忆构造历史时间，候选仍经真实的分页、资格和写入检查。
    #[cfg(test)]
    pub(crate) async fn historical_rule_for_test(
        &self,
        key: &str,
    ) -> anyhow::Result<ReviewedRuleProposal> {
        use echo_agent::sqlite::{CODEC_JSON, put_json, rusqlite::params};
        let lease = self.rule_lease()?;
        let (promoter, _) = Self::rule_context(&lease, None)?;
        let kv = promoter.sqlite_memory()?;
        let storage_key =
            serde_json::to_string(&(echo_agent::evolution::layer::WARM_NAMESPACE, key))?;
        kv.database().transaction_blocking(None, |tx| {
            let sql_error = |e: echo_agent::sqlite::rusqlite::Error| echo_agent::error::ReactError::Other(e.to_string());
            let bytes: Vec<u8> = tx.query_row(
                "SELECT b.payload FROM echo_agent_memory_kv k JOIN echo_agent_content_blob b
                   ON b.content_id=k.value_content_id WHERE k.scope_id=?1 AND k.key=?2",
                params![kv.scope_id(), storage_key], |row| row.get(0)
            ).map_err(sql_error)?;
            let mut entry: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?;
            let then = chrono::Utc::now() - chrono::Duration::days(8);
            entry["created_at"] = serde_json::json!(then.timestamp());
            entry["updated_at"] = serde_json::json!(then.timestamp());
            let id = put_json(tx, CODEC_JSON, &entry)?;
            tx.execute("UPDATE echo_agent_memory_kv SET value_content_id=?3,updated_at=?4 WHERE scope_id=?1 AND key=?2",
                params![kv.scope_id(), storage_key, id, then.to_rfc3339()]).map_err(sql_error)?;
            tx.execute("UPDATE echo_agent_memory_kv_fts SET value_content_id=?3 WHERE scope_id=?1 AND storage_key=?2",
                params![kv.scope_id(), storage_key, id]).map_err(sql_error)?;
            Ok(())
        })?;
        let mut after = None;
        loop {
            let page = self.list_rule_proposals(after.as_deref(), 25).await?;
            if let Some(item) = page
                .items
                .into_iter()
                .find(|row| row.proposal.memory_key == key)
            {
                return Ok(item);
            }
            after = page.next;
            anyhow::ensure!(after.is_some(), "missing eligible rule {key}");
        }
    }

    // 读列表、查回执、过期点击均不能触发队列写入或待办恢复。
    fn rule_lease(&self) -> Result<ReviewGenerationLease, RulePromotionError> {
        self.lease_generation_inner(false)
            .map_err(|error| RulePromotionError::Memory(error.to_string()))
    }

    fn rule_context(
        lease: &ReviewGenerationLease,
        expected: Option<&RuleReviewScope>,
    ) -> Result<(RulePromoter, RuleReviewScope), RulePromotionError> {
        use sha2::{Digest, Sha256};
        let binding = &lease.receipt.binding;
        let owner = binding
            .evolution
            .as_ref()
            .ok_or(RulePromotionError::ScopeMismatch)?;
        let database = owner.database();
        let path = binding.echo_agent_dir.join("learned-rules.md");
        let scope = RuleReviewScope {
            workspace_id: binding.authority_scope.clone(),
            workspace_generation: binding.workspace_generation.clone(),
            database_id: database.database_id().to_owned(),
            product_data_generation: database.product_data_generation().to_owned(),
            review_generation: binding.generation.to_string(),
            rules_path_sha256: hex::encode(Sha256::digest(path.as_os_str().as_encoded_bytes())),
        };
        if expected.is_some_and(|original| original != &scope)
            || database.workspace_id() != Some(scope.workspace_id.as_str())
            || owner.scope_id() != scope.workspace_id.as_str()
            || !lease
                .matches_workspace_binding(
                    &binding.echo_agent_dir,
                    &scope.workspace_id,
                    &scope.workspace_generation,
                )
                .map_err(RulePromotionError::Memory)?
        {
            return Err(RulePromotionError::ScopeMismatch);
        }
        let promoter = RulePromoter::new(lease.memory_store())
            .with_rules_path(path)
            .with_promotion_operations(owner.operations_arc());
        let kv = promoter.sqlite_memory()?;
        if kv.scope_id() != owner.scope_id() || !kv.database().same_owner(database) {
            return Err(RulePromotionError::ScopeMismatch);
        }
        Ok((promoter, scope))
    }

    /// 旧端仅允许读取原展示结构。
    pub async fn scan_rule_proposals(&self) -> Result<Vec<RuleProposal>, RulePromotionError> {
        let _gate = self.promotion_gate.lock().await;
        let lease = self.rule_lease()?;
        RulePromoter::new(lease.memory_store())
            .scan_for_proposals()
            .await
    }

    pub async fn list_rule_proposals(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<RuleProposalPage, RulePromotionError> {
        let _gate = self.promotion_gate.lock().await;
        let lease = self.rule_lease()?;
        let (promoter, scope) = Self::rule_context(&lease, None)?;
        promoter.page(scope, after, limit).await
    }

    /// 没有原始展示版本时不能在当前作用域重选同名项。
    pub async fn promote_rule(
        &self,
        _proposal: &RuleProposal,
    ) -> Result<RulePromotionReceipt, RulePromotionError> {
        Err(RulePromotionError::RefreshRequired)
    }

    pub async fn rule_promotion_receipt(
        &self,
        scope: &RuleReviewScope,
        promotion_id: &str,
    ) -> Result<Option<RulePromotionReceipt>, RulePromotionError> {
        let _gate = self.promotion_gate.lock().await;
        let lease = self.rule_lease()?;
        let (promoter, _) = Self::rule_context(&lease, Some(scope))?;
        promoter.read_receipt(promotion_id)
    }

    /// 只发布已完成文件、标记和审计的原操作，不重新应用候选或触发晋升事件。
    pub async fn refresh_rule_projection(
        &self,
        scope: &RuleReviewScope,
        promotion_id: &str,
    ) -> Result<RulePromotionReceipt, RulePromotionError> {
        let _gate = self.promotion_gate.lock().await;
        let lease = self.rule_lease()?;
        let (promoter, _) = Self::rule_context(&lease, Some(scope))?;
        let receipt = promoter
            .read_receipt(promotion_id)?
            .ok_or(RulePromotionError::RefreshRequired)?;
        match receipt.phase {
            RulePromotionPhase::NotApplied => return Err(RulePromotionError::NotApplied),
            RulePromotionPhase::Committed => return Ok(receipt),
            RulePromotionPhase::Prepared => return Err(RulePromotionError::RefreshRequired),
            RulePromotionPhase::EffectsApplied => {}
        }
        promoter.verify_rule_file(&receipt)?;
        if !self.has_rule_projection_primary() {
            return Err(RulePromotionError::Projection(
                "primary rule projection target is not bound".into(),
            ));
        }
        let snapshot = self.current_or_load_rule_projection(&lease)?;
        self.publish_reviewed_projection(snapshot, std::slice::from_ref(&receipt))
            .await?;
        promoter.commit_projection(&receipt).await
    }

    pub async fn promote_reviewed_rule(
        &self,
        reviewed: &ReviewedRuleProposal,
    ) -> Result<RulePromotionReceipt, RulePromotionError> {
        let _gate = self.promotion_gate.lock().await;
        let lease = self
            .rule_lease()
            .map_err(RulePromotionError::before_admission)?;
        let (promoter, _) = Self::rule_context(&lease, Some(&reviewed.scope))
            .map_err(RulePromotionError::before_admission)?;
        self.preflight_rule_projection(&lease)
            .map_err(RulePromotionError::before_admission)?;
        if !self.has_rule_projection_primary() {
            return Err(RulePromotionError::Preflight(
                "primary rule projection target is not bound".into(),
            ));
        }
        let owner = lease
            .receipt
            .binding
            .evolution
            .as_ref()
            .ok_or(RulePromotionError::ScopeMismatch)?;
        let effects = promoter.promote_reviewed(reviewed, owner).await?;
        let binding = self.binding_snapshot();
        let snapshot = self
            .load_project_projection(
                binding.project_root.as_deref(),
                Some(&binding.echo_agent_dir),
            )
            .map_err(|error| RulePromotionError::Projection(error.to_string()))?;
        let (mut primaries, _) = self
            .rule_projection_targets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .live_targets();
        let primary = primaries.pop().ok_or_else(|| {
            RulePromotionError::Projection(
                "primary rule projection target is not bound during promotion".to_string(),
            )
        })?;
        // Pin the selected hook target across publication and durable commit;
        // runtime owners may release a weakly registered Agent concurrently.
        self.publish_reviewed_projection(snapshot, std::slice::from_ref(&effects))
            .await?;
        let receipt = promoter.commit_projection(&effects).await?;
        super::fire_evolution_hook(
            &primary.target,
            echo_agent::hooks::HookEvent::RulePromoted,
            &receipt.memory_key,
        )
        .await;
        Ok(receipt)
    }

    pub(crate) fn rule_promotion_change_log(
        &self,
        lease: &ReviewGenerationLease,
    ) -> Result<Arc<dyn echo_agent::evolution::ChangeLog>, RulePromotionError> {
        lease
            .receipt
            .binding
            .change_log()
            .map_err(|error| RulePromotionError::Audit(error.to_string()))
    }

    /// Get the current review config.
    pub fn config(&self) -> &ReviewConfig {
        &self.config
    }

    /// Workspace-scoped evidence store bound to the current memory root.
    pub fn evidence_store(&self) -> EvidenceStore {
        self.binding_snapshot().evidence_store()
    }

    /// Durable audit log of the current binding.
    pub fn change_log(
        &self,
    ) -> Result<Arc<dyn echo_agent::evolution::ChangeLog>, echo_agent::error::ReactError> {
        self.binding_snapshot().change_log()
    }

    /// Current workspace-local `.echo` root used by evolution artifacts.
    pub fn echo_agent_dir(&self) -> PathBuf {
        self.current_echo_agent_dir()
    }

    /// Observable delivery state for queued trigger persistence.
    pub fn trigger_delivery_status(&self) -> TriggerDeliveryStatus {
        let state = self
            .binding
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        TriggerDeliveryStatus {
            pending: state.pending_triggers.len(),
            failures: state.trigger_delivery_failures,
            rejected: state.rejected_triggers,
            last_error: state.last_trigger_delivery_error.clone(),
        }
    }

    /// Workspace-scoped curator bound to the current memory root.
    pub fn curator(&self) -> Curator {
        self.binding_snapshot().curator()
    }

    /// Called at session end. Runs a full review if configured.
    pub async fn on_session_end(&self) -> Option<Result<ReviewReport, String>> {
        if !self.config.review_on_session_end {
            return None;
        }

        tracing::info!("Review triggered by session end");
        Some(self.run_review_inner().await)
    }

    /// Manual trigger for `/memory-review` command.
    pub async fn run_review(&self) -> Result<ReviewReport, String> {
        tracing::info!("Review triggered by /memory-review command");
        self.run_review_inner().await
    }

    /// Internal: run the review and return the report.
    ///
    /// Creates framework plumbing through `MemoryRuntimeIntegrationBuilder` on
    /// each call. Reviews are manual by default, so this overhead is negligible.
    async fn run_review_inner(&self) -> Result<ReviewReport, String> {
        let _promotion_gate = self.promotion_gate.lock().await;
        let lease = self.lease_generation().map_err(|error| error.to_string())?;
        let echo_agent_dir = lease.echo_agent_dir().to_path_buf();
        let pending = self
            .reconcile_rule_promotions_for_lease(&lease)
            .await
            .map_err(|error| error.to_string())?;
        if !pending.is_empty() || self.has_rule_projection_primary() {
            let snapshot = self
                .current_or_load_rule_projection(&lease)
                .map_err(|error| error.to_string())?;
            self.publish_reviewed_projection(snapshot, &pending)
                .await
                .map_err(|error| error.to_string())?;
            self.commit_rule_projection_receipts(&lease, &pending)
                .await
                .map_err(|error| error.to_string())?;
        }
        let store = lease.receipt.binding.store.clone();
        let typed_store = TypedMemoryStore::new(store);
        let reviewer = MemoryReviewer::new();
        let mut report = reviewer
            .review(&typed_store, &self.config)
            .await
            .map_err(|e| format!("Memory review failed: {e}"))?;

        let evidence_store = self.evidence_store();
        for proposal in &report.conflict_proposals {
            capture_memory_conflict(&evidence_store, proposal)?;
        }

        // ── Skill candidate detection ──────────────────────────────
        if self.config.detect_skill_candidates {
            let binding = &lease.receipt.binding;
            let evolution = binding.evolution.as_ref().ok_or_else(|| {
                "candidate detection requires injected EvolutionStore".to_string()
            })?;
            let committer = echo_agent::evolution::SqliteMemoryMutationCommitter::with_memory(
                evolution.database().clone(),
                evolution.scope_id(),
                binding.store.clone(),
            )
            .map_err(|e| e.to_string())?;
            let mut detector = SkillCandidateDetector::new(binding.curator());
            let uses_atomic_binding = committer.is_some();
            if let Some(committer) = committer {
                detector = detector.with_binding_committer(Arc::new(committer));
            } else {
                detector =
                    detector.with_operations(binding.operations().map_err(|e| e.to_string())?);
            }
            if let Some(observer) = self.current_evolution_observer() {
                detector = detector.with_evolution_observer(observer);
            }
            let candidate_result = if uses_atomic_binding {
                detector.detect_with_binding_committer().await
            } else {
                let change_log = binding.change_log().map_err(|e| e.to_string())?;
                detector.detect(&typed_store, change_log.as_ref()).await
            };
            match candidate_result {
                Ok(candidate_report) => {
                    for candidate in &candidate_report.new_candidates {
                        report.candidates_proposed += 1;
                        report.changes.push(ReviewChange::CandidateProposed {
                            name: candidate.name.clone(),
                            sample_count: candidate.sample_count,
                        });
                    }

                    // The configured auto-draft policy authorizes the exact
                    // preview digest, not a direct curator or file write.
                    if self.config.auto_generate_drafts
                        && !candidate_report.new_candidates.is_empty()
                    {
                        let authority = lease.skill_mutation_authority().map_err(|error| {
                            format!("Skill mutation authority unavailable: {error}")
                        })?;
                        for candidate in &candidate_report.new_candidates {
                            match super::skill_lifecycle::auto_generate_draft(
                                echo_agent_dir.as_path(),
                                authority.clone(),
                                candidate,
                            )
                            .await
                            {
                                Ok(draft_result) => {
                                    report.drafts_generated += 1;
                                    report.changes.push(ReviewChange::DraftGenerated {
                                        name: draft_result.name,
                                        path: draft_result
                                            .skill_md_path
                                            .to_string_lossy()
                                            .to_string(),
                                    });
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        name = %candidate.name,
                                        error = %e,
                                        "review: failed to generate draft for candidate"
                                    );
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "review: skill candidate detection failed");
                }
            }
        }

        Ok(report)
    }

    fn current_echo_agent_dir(&self) -> PathBuf {
        self.binding_snapshot().echo_agent_dir
    }

    pub(crate) fn binding_snapshot(&self) -> ReviewBinding {
        self.binding
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .current
            .clone()
    }

    pub fn lease_generation(&self) -> Result<ReviewGenerationLease, ReviewGenerationError> {
        self.lease_generation_inner(true)
    }

    fn lease_generation_inner(
        &self,
        flush_triggers: bool,
    ) -> Result<ReviewGenerationLease, ReviewGenerationError> {
        let binding = {
            let mut state = self
                .binding
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if flush_triggers {
                flush_queued_triggers_locked(&mut state);
            }
            state.active_passes = state
                .active_passes
                .checked_add(1)
                .ok_or(ReviewGenerationError::CounterExhausted("active pass"))?;
            state.current.clone()
        };
        let projection_observer = binding.projection_observer.clone();
        let lease = ReviewGenerationLease {
            receipt: Arc::new(ReviewGenerationReceipt {
                control: self.binding.clone(),
                binding,
                projection_observer,
                hot_memory_projection: self.hot_memory_projection.clone(),
            }),
        };
        Ok(lease)
    }

    fn queue_trigger(&self, draft: EvidenceCandidateDraft, delivery_error: Option<String>) {
        let (pending, failures, overflowed) = {
            let mut state = self
                .binding
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.pending_triggers.len() >= MAX_PENDING_TRIGGERS {
                state.trigger_delivery_failures = state.trigger_delivery_failures.saturating_add(1);
                state.rejected_triggers = state.rejected_triggers.saturating_add(1);
                state.last_trigger_delivery_error = Some(delivery_error.unwrap_or_else(|| {
                    format!("memory trigger queue reached its capacity of {MAX_PENDING_TRIGGERS}")
                }));
                (
                    state.pending_triggers.len(),
                    state.trigger_delivery_failures,
                    true,
                )
            } else {
                let evidence_store = state.current.evidence_store();
                if let Some(error) = delivery_error {
                    state.trigger_delivery_failures =
                        state.trigger_delivery_failures.saturating_add(1);
                    state.last_trigger_delivery_error = Some(error);
                }
                state.pending_triggers.push_back(QueuedTrigger {
                    evidence_store,
                    draft,
                });
                (
                    state.pending_triggers.len(),
                    state.trigger_delivery_failures,
                    false,
                )
            }
        };
        if overflowed {
            tracing::error!(
                pending,
                failures,
                capacity = MAX_PENDING_TRIGGERS,
                "memory trigger queue is full; candidate delivery rejected"
            );
        } else {
            tracing::warn!(pending, "memory trigger queued during workspace transition");
        }
    }
}

impl echo_agent::evolution::MemoryTriggerSink for ReviewIntegration {
    fn on_trigger<'a>(
        &'a self,
        trigger: &'a echo_agent::evolution::TriggerMatch,
    ) -> futures::future::BoxFuture<
        'a,
        std::result::Result<echo_agent::evolution::MemoryTriggerDisposition, String>,
    > {
        Box::pin(async move {
            let kind = match trigger.memory_type {
                echo_agent::memory::MemoryType::UserPreference => EvidenceKind::UserPreference,
                echo_agent::memory::MemoryType::DebuggingLesson => EvidenceKind::DebuggingLesson,
                echo_agent::memory::MemoryType::ErrorResolution => EvidenceKind::ErrorResolution,
                echo_agent::memory::MemoryType::WorkflowPattern => EvidenceKind::WorkflowPattern,
                _ => EvidenceKind::ProjectFact,
            };
            let evidence = trigger
                .evidence
                .iter()
                .map(|item| EvidenceRef {
                    source: EvidenceSource::TriggerDetector,
                    source_run_id: None,
                    source_role: Some(item.source_role.clone()),
                    source_turn: None,
                    source_memory_key: None,
                    quote: item.quote.clone(),
                })
                .collect();
            let draft = EvidenceCandidateDraft {
                kind,
                scope: matches!(kind, EvidenceKind::UserPreference)
                    .then(|| super::evidence::EvidenceScope::User("local-user".to_string())),
                content: trigger.content.clone(),
                evidence,
                memory_source: Some(trigger.source),
                topic: Some(trigger.topic.clone()),
                action: None,
                confidence: trigger.confidence,
            };
            let lease = match self.lease_generation() {
                Ok(lease) => lease,
                Err(error) => {
                    self.queue_trigger(draft, Some(error.to_string()));
                    tracing::error!(%error, "memory trigger could not acquire generation lease");
                    return Ok(echo_agent::evolution::MemoryTriggerDisposition::Captured);
                }
            };
            if let Err(error) = lease.evidence_store().upsert(draft.clone()) {
                self.queue_trigger(draft, Some(error.clone()));
                let failures = self.trigger_delivery_status().failures;
                // EKO treats inferred memory as review-only. Do not let an inbox
                // storage failure fall through to the framework's direct durable
                // write path and silently bypass that review gate.
                tracing::error!(%error, failures, "failed to persist trigger evidence");
            }
            Ok(echo_agent::evolution::MemoryTriggerDisposition::Captured)
        })
    }
}

/// Fixture-only SQLite owner for a test's state root.
///
/// Every test case that needs receipts, the Review Inbox or the change audit
/// gets a real database file under its own temp root, with one stable identity
/// so reopening the same root in a case observes the same owner.
#[cfg(test)]
fn test_evolution_store(echo_agent_dir: &std::path::Path) -> Result<Arc<EvolutionStore>, String> {
    // A separate fixture database file: a case that also drives the production
    // workspace owner for the same state root must never see two identities
    // bound to one `state.sqlite`.
    let database = echo_agent::sqlite::SqliteDatabase::open_workspace_core(
        echo_agent_dir.join("evolution-fixture.sqlite"),
        "fixture-generation",
        "fixture-workspace",
    )
    .map_err(|error| error.to_string())?;
    Ok(Arc::new(
        EvolutionStore::new(database, "fixture-workspace").map_err(|error| error.to_string())?,
    ))
}

/// Construct the authoritative curator for one `.echo`/framework state directory.
pub fn workspace_curator(echo_agent_dir: &std::path::Path) -> Curator {
    match crate::state::sqlite::open_global_database_in(echo_agent_dir) {
        Ok(database) => curator_with_database(
            &database,
            &crate::state::business_schema::business_scope_id(&database),
        ),
        Err(error) => failed_curator(error.to_string()),
    }
}

pub(crate) fn curator_with_database(
    database: &echo_agent::sqlite::SqliteDatabase,
    scope: &str,
) -> Curator {
    match echo_agent::evolution::SqliteCuratorStateStore::new(database.clone(), scope) {
        Ok(store) => Curator::with_store(CuratorConfig::default(), Arc::new(store)),
        Err(error) => failed_curator(error.to_string()),
    }
}

struct UnavailableCuratorStore(String);
impl echo_agent::evolution::CuratorStateStore for UnavailableCuratorStore {
    fn read(&self) -> echo_agent::error::Result<echo_agent::evolution::CuratorStorageSnapshot> {
        Err(echo_agent::error::ReactError::Other(self.0.clone()))
    }
    fn update(
        &self,
        _update: &mut dyn FnMut(
            &mut echo_agent::evolution::CuratorStorageSnapshot,
        ) -> echo_agent::error::Result<bool>,
    ) -> echo_agent::error::Result<()> {
        Err(echo_agent::error::ReactError::Other(self.0.clone()))
    }
}
fn failed_curator(error: String) -> Curator {
    Curator::with_store(
        CuratorConfig::default(),
        Arc::new(UnavailableCuratorStore(error)),
    )
}

/// Discover the `.echo/` directory for the current project.
///
/// Walks up from the current working directory to find a directory containing
/// `.echo/` or `.git/`. Falls back to `$HOME/.echo/` if no project root is found.
pub fn discover_echo_agent_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let home_dir = PathBuf::from(&home);

    // Try to find project root by walking up from cwd
    if let Ok(cwd) = std::env::current_dir() {
        let mut dir = cwd.as_path();
        loop {
            if dir.join(".echo").is_dir() || dir.join(".git").is_dir() {
                return dir.join(".echo");
            }
            dir = match dir.parent() {
                Some(p) => p,
                None => break,
            };
        }
    }

    // Fallback to global directory
    home_dir.join(".echo")
}

/// Format a [`ReviewReport`] for display to the user.
pub fn format_review_report(report: &ReviewReport) -> String {
    let mut lines = Vec::new();

    lines.push(format!(
        "📋 Memory Review Report — {} entries scanned",
        report.total_scanned
    ));

    if report.total_scanned == 0 {
        lines.push("  No memories to review.".to_string());
        return lines.join("\n");
    }

    lines.push(format!(
        "  🕐 Stale entries (flagged): {}",
        report.stale_count
    ));
    lines.push(format!(
        "  ⚠️  Conflict groups found: {}",
        report.conflict_groups
    ));
    lines.push(format!(
        "  🔀 Conflict proposals queued: {}",
        report.conflict_proposals.len()
    ));
    if report.candidates_proposed > 0 {
        lines.push(format!(
            "  🎯 Skill candidates proposed: {}",
            report.candidates_proposed
        ));
    }
    if report.drafts_generated > 0 {
        lines.push(format!(
            "  📝 Draft SKILL.md generated: {}",
            report.drafts_generated
        ));
    }

    if !report.changes.is_empty() {
        lines.push(String::new());
        lines.push("Proposals:".to_string());
        for change in &report.changes {
            match change {
                echo_agent::evolution::ReviewChange::StalenessSuggested {
                    key,
                    recommended_status,
                    staleness,
                } => {
                    lines.push(format!(
                        "  🕐 '{}' → suggested {:?} (staleness: {:.2})",
                        key, recommended_status, staleness
                    ));
                }
                echo_agent::evolution::ReviewChange::ConflictProposed {
                    topic,
                    recommended_primary_key,
                    member_keys,
                } => {
                    lines.push(format!(
                        "  🔀 Conflict '{}' among [{}]; recommended primary '{}'",
                        topic,
                        member_keys.join(", "),
                        recommended_primary_key
                    ));
                }
                echo_agent::evolution::ReviewChange::CandidateProposed { name, sample_count } => {
                    lines.push(format!(
                        "  🎯 Candidate '{}' proposed ({} observations)",
                        name, sample_count
                    ));
                }
                echo_agent::evolution::ReviewChange::DraftGenerated { name, path } => {
                    lines.push(format!("  📝 Draft '{}' → {}", name, path));
                }
            }
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn rule_reload_uses_project_provider_and_keeps_learned_state_local() -> Result<(), String>
    {
        let fixture =
            crate::tasks::task_runtime::project_environment_tests::EnvironmentFixture::new()?;
        fixture
            .files
            .create_dir_all(&fixture.visible_root.join(".echo"))
            .map_err(|error| error.to_string())?;
        fixture
            .files
            .create_dir_all(&fixture.visible_root.join(".git"))
            .map_err(|error| error.to_string())?;
        std::fs::create_dir_all(fixture.visible_root.join(".echo"))
            .map_err(|error| error.to_string())?;
        std::fs::create_dir_all(fixture.visible_root.join(".git"))
            .map_err(|error| error.to_string())?;
        std::fs::write(fixture.visible_root.join(".echo/project.md"), "LOCAL_RULE")
            .map_err(|error| error.to_string())?;
        fixture
            .files
            .write(
                &fixture.visible_root.join(".echo/project.md"),
                b"TARGET_RULE",
            )
            .map_err(|error| error.to_string())?;
        let state = fixture.data_root.join("local-review-state");
        std::fs::create_dir_all(&state).map_err(|error| error.to_string())?;
        std::fs::write(state.join("learned-rules.md"), "LOCAL_LEARNED_RULE")
            .map_err(|error| error.to_string())?;
        let integration = ReviewIntegration::new_with_project_root(
            ReviewConfig::default(),
            state.clone(),
            Arc::new(echo_agent::memory::InMemoryStore::new()),
            Some(fixture.visible_root.clone()),
        )
        .with_project_file_system(fixture.files.clone());
        let first =
            integration.load_project_projection(Some(&fixture.visible_root), Some(&state))?;
        let local = crate::unified_memory::load_instruction_projection_strict_with_state(
            Some(&fixture.visible_root),
            Some(&state),
        )
        .map_err(|error| error.to_string())?;
        assert_ne!(first.revision(), local.revision());
        std::fs::write(
            fixture.visible_root.join(".echo/project.md"),
            "LOCAL_CHANGED",
        )
        .map_err(|error| error.to_string())?;
        assert_eq!(
            first.revision(),
            integration
                .load_project_projection(Some(&fixture.visible_root), Some(&state))?
                .revision()
        );
        std::fs::write(state.join("learned-rules.md"), "LOCAL_LEARNED_UPDATED")
            .map_err(|error| error.to_string())?;
        assert_ne!(
            first.revision(),
            integration
                .load_project_projection(Some(&fixture.visible_root), Some(&state))?
                .revision()
        );
        fixture
            .files
            .write(&fixture.visible_root.join(".echo/project.md"), &[0xff])
            .map_err(|error| error.to_string())?;
        assert!(
            integration
                .load_project_projection(Some(&fixture.visible_root), Some(&state))
                .is_err()
        );
        Ok(())
    }
    use super::super::background_review_owner::{ReviewAppendFault, ReviewTerminal};
    use super::*;
    use futures::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn rule_test_owner(
        root: &std::path::Path,
        scope: &str,
    ) -> anyhow::Result<(Arc<dyn Store>, Arc<EvolutionStore>)> {
        std::fs::create_dir_all(root)?;
        let database = crate::state::sqlite::open_workspace_database(
            &root.join("rule-fixture.sqlite"),
            "rule-test-generation",
            scope,
        )?;
        let store = echo_agent::memory::SqliteMemoryKv::new(database.clone(), scope)?;
        Ok((
            Arc::new(store),
            Arc::new(EvolutionStore::new(database, scope)?),
        ))
    }

    fn projection_test_agent() -> Result<crate::agent_handle::AgentHandle, String> {
        use echo_agent::agent::ReactAgentBuilder;
        use echo_agent::testing::MockLlmClient;

        let model = Arc::new(MockLlmClient::new().with_model_name("projection-test"));
        ReactAgentBuilder::new()
            .model("projection-test")
            .llm_client(model)
            .build()
            .map(crate::agent_handle::AgentHandle::new)
            .map_err(|error| error.to_string())
    }

    async fn projected_instruction_text(handle: &crate::agent_handle::AgentHandle) -> String {
        let context = handle.read(|agent| agent.context().clone()).await;
        context
            .lock()
            .await
            .messages()
            .iter()
            .filter_map(|message| message.content.as_text_ref())
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn projected_rule_message(
        handle: &crate::agent_handle::AgentHandle,
    ) -> Result<String, String> {
        let context = handle.read(|agent| agent.context().clone()).await;
        context
            .lock()
            .await
            .messages()
            .iter()
            .filter_map(|message| message.content.as_text_ref())
            .find(|text| text.contains("eko:instruction-context"))
            .map(str::to_string)
            .ok_or_else(|| "Agent instruction projection missing".to_string())
    }

    fn inject_projection_fault(integration: &ReviewIntegration, fault: RuleProjectionFault) {
        *integration
            .rule_projection_fault
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(fault);
    }

    async fn seed_rule_for_review(
        integration: &ReviewIntegration,
        content: &str,
    ) -> anyhow::Result<ReviewedRuleProposal> {
        use echo_agent::memory::{MemoryMeta, MemorySource, MemoryType};
        TypedMemoryStore::new(integration.rule_lease()?.memory_store())
            .put_typed(
                echo_agent::evolution::layer::WARM_NAMESPACE,
                "rule-x",
                content,
                MemoryMeta::new(
                    MemoryType::ProjectFact,
                    MemorySource::ExplicitSave,
                    "rule-test",
                ),
            )
            .await?;
        integration.historical_rule_for_test("rule-x").await
    }

    // 对照所有操作、审计、记忆内容与池中块数，防止错误返回掩盖部分写入。
    fn rule_footprint(owner: &EvolutionStore) -> anyhow::Result<(i64, i64, String, i64)> {
        Ok(owner.database().read_blocking(None, |db| {
            db.query_row(
                "SELECT (SELECT count(*) FROM echo_agent_mutation_operation),
                        (SELECT count(*) FROM echo_agent_change_entry),
                        (SELECT value_content_id FROM echo_agent_memory_kv WHERE scope_id=?1 AND key=?2),
                        (SELECT count(*) FROM echo_agent_content_blob)",
                echo_agent::sqlite::rusqlite::params![owner.scope_id(), r#"[["agent","memories"],"rule-x"]"#],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            ).map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))
        })?)
    }

    #[tokio::test]
    async fn prepared_review_conflicts_stay_terminated_after_reopen() -> anyhow::Result<()> {
        for change_file in [true, false] {
            let root = tempfile::tempdir()?;
            let path = root.path().join("learned-rules.md");
            std::fs::write(&path, "original file")?;
            let reviewed = {
                let (store, owner) = rule_test_owner(root.path(), "global")?;
                let integration =
                    ReviewIntegration::new(ReviewConfig::default(), root.path().into(), store)
                        .with_evolution_store(owner.clone());
                let reviewed =
                    seed_rule_for_review(&integration, "Do not replay a stale approval").await?;
                let lease = integration.rule_lease()?;
                let (mut promoter, _) =
                    ReviewIntegration::rule_context(&lease, Some(&reviewed.scope))?;
                let id = reviewed.promotion_id.clone();
                let fixture = path.clone();
                let observed = owner.clone();
                let memory = lease.memory_store();
                let before = rule_footprint(&owner)?;
                // 在真实 Prepared 持久化与第一次文件写入之间变更原件或同值重写原键。
                promoter.after_prepared = Some(Box::new(move || {
                    let record = observed
                        .operations()
                        .record(&id)?
                        .ok_or_else(|| anyhow::anyhow!("missing admission at barrier"))?;
                    assert_eq!(record.phase, echo_agent::evolution::MutationPhase::Prepared);
                    if change_file {
                        std::fs::write(&fixture, "external edit")?;
                    } else {
                        let kv = memory
                            .as_any()
                            .and_then(|m| m.downcast_ref::<echo_agent::memory::SqliteMemoryKv>())
                            .ok_or_else(|| anyhow::anyhow!("missing fixture memory"))?;
                        kv.database().transaction_blocking(None, |tx| {
                            let ns = echo_agent::evolution::layer::WARM_NAMESPACE;
                            let item =
                                kv.read_in_transaction(tx, ns, "rule-x")?.ok_or_else(|| {
                                    echo_agent::error::ReactError::Other(
                                        "missing fixture entry".into(),
                                    )
                                })?;
                            kv.put_in_transaction(tx, ns, "rule-x", item.value)
                        })?;
                    }
                    Ok(())
                }));
                assert!(matches!(
                    promoter.promote_reviewed(&reviewed, &owner).await,
                    Err(RulePromotionError::NotApplied)
                ));
                let receipt = integration
                    .rule_promotion_receipt(&reviewed.scope, &reviewed.promotion_id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("lost stopped operation"))?;
                let stopped = owner
                    .operations()
                    .record(&reviewed.promotion_id)?
                    .ok_or_else(|| anyhow::anyhow!("lost terminated row"))?;
                assert_eq!(stopped.phase, echo_agent::evolution::MutationPhase::Settled);
                let stored: RulePromotionReceipt = serde_json::from_value(stopped.payload)?;
                assert_eq!(stored.version, 1);
                assert_eq!(stored.phase, RulePromotionPhase::Prepared);
                assert_eq!(stored.promotion_id, receipt.promotion_id);
                assert_eq!(receipt.phase, RulePromotionPhase::NotApplied);
                let after = rule_footprint(&owner)?;
                assert_eq!(before.1, after.1);
                if change_file {
                    assert_eq!(before.2, after.2);
                }
                reviewed
            };
            let (store, owner) = rule_test_owner(root.path(), "global")?;
            let restarted =
                ReviewIntegration::new(ReviewConfig::default(), root.path().into(), store.clone())
                    .with_evolution_store(owner.clone());
            let primary = projection_test_agent().map_err(anyhow::Error::msg)?;
            restarted.bind_rule_projection_primary(primary.clone());
            let before = rule_footprint(&owner)?;
            restarted.initialize_rule_promotions().await?;
            assert_eq!(
                std::fs::read_to_string(&path)?,
                if change_file {
                    "external edit"
                } else {
                    "original file"
                }
            );
            assert_eq!(rule_footprint(&owner)?, before);
            assert!(
                restarted
                    .list_rule_proposals(None, 10)
                    .await?
                    .pending
                    .is_empty()
            );
            assert!(
                !projected_instruction_text(&primary)
                    .await
                    .contains("Do not replay a stale approval")
            );
            let entry = TypedMemoryStore::new(store)
                .get_typed(echo_agent::evolution::layer::WARM_NAMESPACE, "rule-x")
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing source after restart"))?;
            assert_eq!(entry.content, "Do not replay a stale approval");
            let original = restarted
                .rule_promotion_receipt(&reviewed.scope, &reviewed.promotion_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing terminal receipt"))?;
            assert_eq!(original.phase, RulePromotionPhase::NotApplied);
            assert!(
                restarted
                    .refresh_rule_projection(&reviewed.scope, &reviewed.promotion_id)
                    .await
                    .is_err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_reviewed_file_write_keeps_prepared_until_recovery() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("learned-rules.md");
        let (reviewed, written, before) = {
            let (store, owner) = rule_test_owner(root.path(), "global")?;
            let integration =
                ReviewIntegration::new(ReviewConfig::default(), root.path().into(), store)
                    .with_evolution_store(owner.clone());
            let reviewed =
                seed_rule_for_review(&integration, "Preserve interrupted writes").await?;
            let lease = integration.rule_lease()?;
            let (promoter, _) = ReviewIntegration::rule_context(&lease, Some(&reviewed.scope))?;
            let interrupted =
                promoter.with_fault(super::super::rule_promoter::PromotionFault::Rule);
            let before = rule_footprint(&owner)?;
            assert!(matches!(
                interrupted.promote_reviewed(&reviewed, &owner).await,
                Err(RulePromotionError::Injected("rule write"))
            ));
            let written = std::fs::read_to_string(&path)?;
            assert_eq!(written.matches("Preserve interrupted writes").count(), 1);
            let after = rule_footprint(&owner)?;
            assert_eq!(after.0, before.0 + 1);
            assert_eq!(after.1, before.1);
            assert_eq!(after.2, before.2);
            let page = integration.list_rule_proposals(None, 20).await?;
            let [pending] = page.pending.as_slice() else {
                anyhow::bail!("expected prepared operation")
            };
            assert_eq!(pending.phase, RulePromotionPhase::Prepared);
            assert_eq!(pending.promotion_id, reviewed.promotion_id);
            assert!(
                integration
                    .refresh_rule_projection(&reviewed.scope, &reviewed.promotion_id)
                    .await
                    .is_err()
            );
            assert_eq!(after, rule_footprint(&owner)?);
            (reviewed, written, after)
        };
        let (store, owner) = rule_test_owner(root.path(), "global")?;
        let restarted = ReviewIntegration::new(ReviewConfig::default(), root.path().into(), store)
            .with_evolution_store(owner.clone());
        let primary = projection_test_agent().map_err(anyhow::Error::msg)?;
        restarted.bind_rule_projection_primary(primary.clone());
        restarted.initialize_rule_promotions().await?;
        let receipt = restarted
            .rule_promotion_receipt(&reviewed.scope, &reviewed.promotion_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing original receipt after restart"))?;
        assert_eq!(receipt.phase, RulePromotionPhase::Committed);
        let after = rule_footprint(&owner)?;
        assert_eq!(before.0, after.0);
        assert_eq!(before.1 + 1, after.1);
        assert_ne!(before.2, after.2);
        restarted.initialize_rule_promotions().await?;
        assert_eq!(rule_footprint(&owner)?, after);
        assert_eq!(std::fs::read_to_string(path)?, written);
        Ok(())
    }

    #[tokio::test]
    async fn pending_rule_survives_empty_page_and_blocks_only_by_original_identity()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let (store, owner) = rule_test_owner(root.path(), "global")?;
        let integration =
            ReviewIntegration::new(ReviewConfig::default(), root.path().into(), store.clone())
                .with_evolution_store(owner.clone());
        let primary = projection_test_agent().map_err(anyhow::Error::msg)?;
        integration.bind_rule_projection_primary(primary.clone());
        let first = seed_rule_for_review(&integration, "Pending first rule").await?;
        inject_projection_fault(&integration, RuleProjectionFault::Primary);
        assert!(matches!(
            integration.promote_reviewed_rule(&first).await,
            Err(RulePromotionError::Projection(_))
        ));
        let path = root.path().join("learned-rules.md");
        let file = std::fs::read(&path)?;
        let before = rule_footprint(&owner)?;
        let page = integration.list_rule_proposals(None, 1).await?;
        assert_eq!(page.observed_scope, first.scope);
        assert!(page.items.is_empty());
        let [pending] = page.pending.as_slice() else {
            anyhow::bail!("missing original pending receipt")
        };
        assert_eq!(pending.promotion_id, first.promotion_id);
        assert_eq!(pending.phase, RulePromotionPhase::EffectsApplied);
        assert_eq!(rule_footprint(&owner)?, before);
        use echo_agent::memory::{MemoryMeta, MemorySource, MemoryType};
        TypedMemoryStore::new(store)
            .put_typed(
                echo_agent::evolution::layer::WARM_NAMESPACE,
                "rule-y",
                "Next rule",
                MemoryMeta::new(MemoryType::ProjectFact, MemorySource::ExplicitSave, "test"),
            )
            .await?;
        let second = integration.historical_rule_for_test("rule-y").await?;
        let before = rule_footprint(&owner)?;
        assert!(matches!(
            integration.promote_reviewed_rule(&second).await,
            Err(RulePromotionError::Blocked)
        ));
        assert!(
            integration
                .rule_promotion_receipt(&second.scope, &second.promotion_id)
                .await?
                .is_none()
        );
        let reloaded = integration.list_rule_proposals(None, 10).await?;
        assert_eq!(reloaded.pending, page.pending);
        assert_eq!(rule_footprint(&owner)?, before);
        let committed = integration
            .refresh_rule_projection(&page.observed_scope, &pending.promotion_id)
            .await?;
        assert_eq!(committed.phase, RulePromotionPhase::Committed);
        assert_eq!(committed.prepared_at, pending.prepared_at);
        assert_eq!(rule_footprint(&owner)?, before);
        assert_eq!(std::fs::read(&path)?, file);
        assert!(
            integration
                .list_rule_proposals(None, 10)
                .await?
                .pending
                .is_empty()
        );
        assert!(
            projected_instruction_text(&primary)
                .await
                .contains("Pending first rule")
        );
        Ok(())
    }

    #[tokio::test]
    async fn missing_or_changed_rule_cannot_commit_during_projection_recovery() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let path = root.path().join("learned-rules.md");
        let (reviewed, original_file) = {
            let (store, owner) = rule_test_owner(root.path(), "global")?;
            let integration =
                ReviewIntegration::new(ReviewConfig::default(), root.path().into(), store)
                    .with_evolution_store(owner);
            let primary = projection_test_agent().map_err(anyhow::Error::msg)?;
            integration.bind_rule_projection_primary(primary.clone());
            let reviewed = seed_rule_for_review(&integration, "Verify this original rule").await?;
            inject_projection_fault(&integration, RuleProjectionFault::Primary);
            assert!(matches!(
                integration.promote_reviewed_rule(&reviewed).await,
                Err(RulePromotionError::Projection(_))
            ));
            (reviewed, std::fs::read_to_string(&path)?)
        };
        let (store, owner) = rule_test_owner(root.path(), "global")?;
        let restarted = ReviewIntegration::new(ReviewConfig::default(), root.path().into(), store)
            .with_evolution_store(owner.clone());
        let primary = projection_test_agent().map_err(anyhow::Error::msg)?;
        restarted.bind_rule_projection_primary(primary.clone());
        let pending = restarted
            .rule_promotion_receipt(&reviewed.scope, &reviewed.promotion_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing pending receipt"))?;
        assert_eq!(pending.phase, RulePromotionPhase::EffectsApplied);
        let before = rule_footprint(&owner)?;
        for replacement in [
            None,
            Some("unrelated text".to_string()),
            Some(original_file.replace("Verify this original rule", "Different content")),
        ] {
            if let Some(text) = &replacement {
                std::fs::write(&path, text)?;
            } else {
                std::fs::remove_file(&path)?;
            }
            assert!(
                restarted
                    .refresh_rule_projection(&reviewed.scope, &reviewed.promotion_id)
                    .await
                    .is_err()
            );
            assert!(restarted.initialize_rule_promotions().await.is_err());
            assert!(restarted.run_review_inner().await.is_err());
            assert!(
                restarted
                    .commit_rule_projection_receipts(
                        &restarted.rule_lease()?,
                        std::slice::from_ref(&pending)
                    )
                    .await
                    .is_err()
            );
            assert_eq!(
                restarted
                    .rule_promotion_receipt(&reviewed.scope, &reviewed.promotion_id)
                    .await?,
                Some(pending.clone())
            );
            assert_eq!(rule_footprint(&owner)?, before);
            assert_eq!(std::fs::read_to_string(&path).ok(), replacement);
            assert!(
                !projected_instruction_text(&primary)
                    .await
                    .contains("Different content")
            );
        }
        // 原件含完整块，但经过 YAML 头剥离后实际投影已不含规则。
        let hidden = format!("---\n{original_file}\n---\nVisible unrelated content");
        std::fs::write(&path, &hidden)?;
        pending.verify_block(&hidden)?;
        assert!(restarted.initialize_rule_promotions().await.is_err());
        assert_eq!(
            restarted
                .rule_promotion_receipt(&reviewed.scope, &reviewed.promotion_id)
                .await?,
            Some(pending.clone())
        );
        assert_eq!(rule_footprint(&owner)?, before);
        std::fs::write(&path, &original_file)?;
        restarted.initialize_rule_promotions().await?;
        let committed = restarted
            .rule_promotion_receipt(&reviewed.scope, &reviewed.promotion_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing confirmed receipt"))?;
        assert_eq!(committed.phase, RulePromotionPhase::Committed);
        assert_eq!(pending.prepared_at, committed.prepared_at);
        assert_eq!(rule_footprint(&owner)?, before);
        assert_eq!(std::fs::read_to_string(path)?, original_file);
        assert!(
            projected_instruction_text(&primary)
                .await
                .contains("Verify this original rule")
        );
        Ok(())
    }

    #[tokio::test]
    async fn rule_scan_propagates_storage_failure_instead_of_empty_success() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let (store, owner) = rule_test_owner(root.path(), "global")?;
        let integration =
            ReviewIntegration::new(ReviewConfig::default(), root.path().into(), store)
                .with_evolution_store(owner.clone());
        assert!(integration.scan_rule_proposals().await?.is_empty());
        assert!(
            integration
                .list_rule_proposals(None, 20)
                .await?
                .items
                .is_empty()
        );
        seed_rule_for_review(&integration, "Release process").await?;
        assert_eq!(integration.scan_rule_proposals().await?.len(), 1);
        owner.database().transaction_blocking(None, |tx| {
            let invalid = echo_agent::sqlite::put_text(tx, "invalid memory codec")?;
            let changed = tx
                .execute(
                    "UPDATE echo_agent_memory_kv SET value_content_id=?1 WHERE key=?2",
                    echo_agent::sqlite::rusqlite::params![
                        invalid,
                        r#"[["agent","memories"],"rule-x"]"#
                    ],
                )
                .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?;
            assert_eq!(changed, 1);
            Ok(())
        })?;
        let before = rule_footprint(&owner)?;
        assert!(matches!(integration.scan_rule_proposals().await,
            Err(RulePromotionError::Memory(e)) if e.contains("unexpected codec")));
        assert!(matches!(integration.list_rule_proposals(None, 20).await,
            Err(RulePromotionError::Memory(e)) if e.contains("unexpected codec")));
        assert_eq!(rule_footprint(&owner)?, before);
        Ok(())
    }

    #[tokio::test]
    async fn rule_review_rejects_foreign_owner_generation_and_legacy_click_without_writes()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let a = root.path().join("a");
        let b = root.path().join("b");
        let (store_a, owner_a) = rule_test_owner(&a, "A")?;
        let (store_b, owner_b) = rule_test_owner(&b, "B")?;
        let first = ReviewIntegration::new_scoped(
            ReviewConfig::default(),
            a.clone(),
            store_a,
            "A".into(),
            "g1".into(),
        )
        .with_evolution_store(owner_a.clone());
        let second = ReviewIntegration::new_scoped(
            ReviewConfig::default(),
            b.clone(),
            store_b,
            "B".into(),
            "g1".into(),
        )
        .with_evolution_store(owner_b.clone());
        let reviewed = seed_rule_for_review(&first, "Require approval").await?;
        let other = seed_rule_for_review(&second, "Require approval").await?;
        assert_eq!(other.promotion_id, reviewed.promotion_id);
        let before_a = rule_footprint(&owner_a)?;
        let before_b = rule_footprint(&owner_b)?;
        assert!(matches!(
            second.promote_reviewed_rule(&reviewed).await,
            Err(RulePromotionError::ScopeMismatch)
        ));
        assert!(matches!(
            second
                .rule_promotion_receipt(&reviewed.scope, &reviewed.promotion_id)
                .await,
            Err(RulePromotionError::ScopeMismatch)
        ));
        let mut stale = reviewed.clone();
        stale.scope.workspace_generation = "g0".into();
        assert!(matches!(
            first.promote_reviewed_rule(&stale).await,
            Err(RulePromotionError::ScopeMismatch)
        ));
        stale.scope = reviewed.scope.clone();
        stale.scope.database_id = other.scope.database_id;
        assert!(matches!(
            first.promote_reviewed_rule(&stale).await,
            Err(RulePromotionError::ScopeMismatch)
        ));
        stale.scope = reviewed.scope.clone();
        stale.scope.product_data_generation = "other-generation".into();
        assert!(matches!(
            first.promote_reviewed_rule(&stale).await,
            Err(RulePromotionError::ScopeMismatch)
        ));
        let legacy = first
            .scan_rule_proposals()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("missing legacy candidate"))?;
        assert!(matches!(
            first.promote_rule(&legacy).await,
            Err(RulePromotionError::RefreshRequired)
        ));
        assert!(matches!(
            second.promote_rule(&legacy).await,
            Err(RulePromotionError::RefreshRequired)
        ));
        assert_eq!(rule_footprint(&owner_a)?, before_a);
        assert_eq!(rule_footprint(&owner_b)?, before_b);
        assert!(!a.join("learned-rules.md").exists() && !b.join("learned-rules.md").exists());
        Ok(())
    }

    #[tokio::test]
    async fn rule_review_rechecks_revision_digests_and_file_before_admission() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let (store, owner) = rule_test_owner(root.path(), "global")?;
        let integration =
            ReviewIntegration::new(ReviewConfig::default(), root.path().into(), store)
                .with_evolution_store(owner.clone());
        let primary = projection_test_agent().map_err(anyhow::Error::msg)?;
        integration.bind_rule_projection_primary(primary.clone());
        let original = seed_rule_for_review(&integration, "Review all builds  \n").await?;
        let changed = seed_rule_for_review(&integration, "Review new builds").await?;
        let current = seed_rule_for_review(&integration, "Review all builds  \n").await?;
        assert_ne!(original.expected_revision, current.expected_revision);
        assert_eq!(original.promotion_id, current.promotion_id);
        let mut wrong_source = current.clone();
        wrong_source.source_sha256 = changed.source_sha256.clone();
        let mut wrong_rule = current.clone();
        wrong_rule.rule_sha256 = changed.rule_sha256.clone();
        let mut wrong_namespace = current.clone();
        wrong_namespace.proposal.namespace = vec!["other".into()];
        let mut wrong_text = current.clone();
        wrong_text.proposal.rule_text = changed.proposal.rule_text.clone();
        let before = rule_footprint(&owner)?;
        let rules = root.path().join("learned-rules.md");
        for stale in [
            original,
            changed,
            wrong_source,
            wrong_rule,
            wrong_namespace,
            wrong_text,
        ] {
            assert!(matches!(integration.promote_reviewed_rule(&stale).await,
                Err(RulePromotionError::Conflict {reason,..}) if reason=="source_changed"));
            assert_eq!(rule_footprint(&owner)?, before);
            assert!(!rules.exists());
        }
        for external in ["", "Hand edited"] {
            std::fs::write(&rules, external)?;
            assert!(matches!(integration.promote_reviewed_rule(&current).await,
                Err(RulePromotionError::Conflict {reason,..}) if reason=="file_changed"));
            assert_eq!(std::fs::read_to_string(&rules)?, external);
            assert_eq!(rule_footprint(&owner)?, before);
        }
        let refreshed = integration
            .list_rule_proposals(None, 1)
            .await?
            .items
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("missing refreshed candidate"))?;
        let roundtrip: ReviewedRuleProposal =
            serde_json::from_slice(&serde_json::to_vec(&refreshed)?)?;
        let receipt = integration.promote_reviewed_rule(&roundtrip).await?;
        assert_eq!(receipt.phase, RulePromotionPhase::Committed);
        assert_eq!(receipt.promotion_id, current.promotion_id);
        let after = rule_footprint(&owner)?;
        assert_eq!(after.0, before.0 + 1);
        assert_eq!(after.1, before.1 + 1);
        assert!(std::fs::read_to_string(&rules)?.starts_with("Hand edited"));
        assert_eq!(
            integration
                .rule_promotion_receipt(&current.scope, &current.promotion_id)
                .await?,
            Some(receipt)
        );
        assert!(integration.promote_reviewed_rule(&roundtrip).await.is_err());
        assert_eq!(rule_footprint(&owner)?, after);
        Ok(())
    }

    #[tokio::test]
    async fn linked_memory_revision_and_forget_recover_into_live_rule_context() -> anyhow::Result<()>
    {
        use echo_agent::memory::{MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir()?;
        let root = temp.path().join(".echo");
        let (store, evolution) = rule_test_owner(&root, "global")?;
        let integration =
            ReviewIntegration::new(ReviewConfig::default(), root.clone(), store.clone())
                .with_evolution_store(evolution);
        let primary = projection_test_agent().map_err(anyhow::Error::msg)?;
        integration.bind_rule_projection_primary(primary.clone());
        let lease = integration.lease_generation()?;
        let namespace = echo_agent::evolution::layer::WARM_NAMESPACE;
        let key = "release-policy";
        TypedMemoryStore::new(store.clone())
            .put_typed(
                namespace,
                key,
                "Require review for each release",
                MemoryMeta::new(MemoryType::ProjectFact, MemorySource::ExplicitSave, key),
            )
            .await?;
        let reviewed = integration.historical_rule_for_test(key).await?;
        let promoted = integration.promote_reviewed_rule(&reviewed).await?;
        assert!(
            projected_instruction_text(&primary)
                .await
                .contains("each release")
        );
        let manager = lease.layer_manager()?;
        let operations = lease.receipt.binding.operations()?;
        let rules_path = root.join("learned-rules.md");
        let promoter = RulePromoter::new(store);
        let entry = manager
            .management_entry(key)
            .await?
            .expect("promoted entry");
        // A rejected submission leaves the original version current. A new
        // user submission can reuse the version with a different body.
        let rejected = RuleEdit::prepare(
            &promoter,
            operations.as_ref(),
            &entry,
            promoted.promotion_id.clone(),
            Some("Require review for all production changes"),
            memory_approval(
                "global",
                "global",
                key,
                entry.generation,
                ManagedMemoryAction::Revise,
                uuid::Uuid::new_v4(),
            ),
            &rules_path,
        )?;
        let rejected = rejected.claim(operations.as_ref())?;
        assert!(operations.complete(&rejected.operation_id)?);
        assert!(
            integration
                .settle_managed_rule_edit(&lease, &rejected)
                .await?
                == ManagedMemoryMutationStatus::Conflict
        );
        let edit = RuleEdit::prepare(
            &promoter,
            operations.as_ref(),
            &entry,
            promoted.promotion_id.clone(),
            Some("Require review for production releases"),
            memory_approval(
                "global",
                "global",
                key,
                entry.generation,
                ManagedMemoryAction::Revise,
                uuid::Uuid::new_v4(),
            ),
            &rules_path,
        )?;
        let record = edit.claim(operations.as_ref())?;
        inject_projection_fault(&integration, RuleProjectionFault::Primary);
        assert!(
            integration
                .settle_managed_rule_edit(&lease, &record)
                .await
                .is_err()
        );
        assert!(
            projected_instruction_text(&primary)
                .await
                .contains("each release")
        );
        assert_eq!(
            operations
                .record(&record.operation_id)?
                .expect("durable intent")
                .phase,
            echo_agent::evolution::MutationPhase::EffectsApplied,
        );
        integration.initialize_rule_promotions().await?;
        let live = projected_instruction_text(&primary).await;
        assert!(live.contains("production releases"));
        assert!(!live.contains("each release"));
        let entry = manager
            .management_entry(key)
            .await?
            .expect("same revised entry");
        assert_eq!(entry.entry.key, key);
        let forget = RuleEdit::prepare(
            &promoter,
            operations.as_ref(),
            &entry,
            promoted.promotion_id,
            None,
            memory_approval(
                "global",
                "global",
                key,
                entry.generation,
                ManagedMemoryAction::Forget,
                uuid::Uuid::new_v4(),
            ),
            &rules_path,
        )?;
        let record = forget.claim(operations.as_ref())?;
        assert!(
            integration
                .settle_managed_rule_edit(&lease, &record)
                .await?
                == ManagedMemoryMutationStatus::Deleted
        );
        assert!(manager.management_entry(key).await?.is_none());
        let live = projected_instruction_text(&primary).await;
        assert!(!live.contains("production releases"));
        assert!(!std::fs::read_to_string(rules_path)?.contains("EKO_RULE_PROMOTION:"));
        Ok(())
    }

    #[tokio::test]
    async fn linked_memory_rule_collision_settles_without_overwriting_external_edit()
    -> anyhow::Result<()> {
        use echo_agent::memory::{MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir()?;
        let root = temp.path().join(".echo");
        let (store, evolution) = rule_test_owner(&root, "global")?;
        let integration =
            ReviewIntegration::new(ReviewConfig::default(), root.clone(), store.clone())
                .with_evolution_store(evolution);
        let primary = projection_test_agent().map_err(anyhow::Error::msg)?;
        integration.bind_rule_projection_primary(primary.clone());
        let lease = integration.lease_generation()?;
        let namespace = echo_agent::evolution::layer::WARM_NAMESPACE;
        let key = "release-policy";
        TypedMemoryStore::new(store.clone())
            .put_typed(
                namespace,
                key,
                "Review each deployment",
                MemoryMeta::new(MemoryType::ProjectFact, MemorySource::ExplicitSave, key),
            )
            .await?;
        let reviewed = integration.historical_rule_for_test(key).await?;
        let promoted = integration.promote_reviewed_rule(&reviewed).await?;
        let manager = lease.layer_manager()?;
        let operations = lease.receipt.binding.operations()?;
        let rules_path = root.join("learned-rules.md");
        let entry = manager
            .management_entry(key)
            .await?
            .expect("promoted entry");
        let approval = memory_approval(
            "global",
            "global",
            key,
            entry.generation,
            ManagedMemoryAction::Revise,
            uuid::Uuid::new_v4(),
        );
        let edit = RuleEdit::prepare(
            &RulePromoter::new(store),
            operations.as_ref(),
            &entry,
            promoted.promotion_id.clone(),
            Some("Review production deployment"),
            approval.clone(),
            &rules_path,
        )?;
        let record = edit.claim(operations.as_ref())?;
        let replacement = format!(
            "Review production deployment\n\n{}",
            super::super::rule_promoter::promotion_marker(&promoted.promotion_id),
        );
        manager
            .revise_managed_memory(key, entry.generation, &replacement, Some(approval))
            .await?;
        let externally_edited = std::fs::read_to_string(&rules_path)?.replace(
            "Review each deployment",
            "Review independently edited policy",
        );
        std::fs::write(&rules_path, &externally_edited)?;

        assert!(
            integration
                .settle_managed_rule_edit(&lease, &record)
                .await?
                == ManagedMemoryMutationStatus::PartialRuleConflict
        );
        assert_eq!(std::fs::read_to_string(&rules_path)?, externally_edited);
        assert!(
            projected_instruction_text(&primary)
                .await
                .contains("independently edited policy")
        );
        let settled = operations
            .record(&record.operation_id)?
            .expect("durable intent");
        assert_eq!(
            settled.phase,
            echo_agent::evolution::MutationPhase::Committed
        );
        assert!(
            integration
                .settle_managed_rule_edit(&lease, &settled)
                .await?
                == ManagedMemoryMutationStatus::PartialRuleConflict
        );
        integration.initialize_rule_promotions().await?;
        let audit = integration.rule_promotion_change_log(&lease)?;
        let conflict = audit
            .latest_for(
                echo_agent::evolution::EntityType::Rule,
                &promoted.promotion_id,
            )?
            .expect("rule conflict recorded");
        let outcome = conflict.after.expect("rule conflict outcome");
        assert_eq!(outcome["status"], "conflict");
        assert_eq!(outcome["memory_applied"], true);
        let notices = list_managed_rule_conflicts(&rules_path, operations.as_ref())?;
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].path, rules_path);
        assert_eq!(notices[0].rule_id, promoted.promotion_id);
        let without_markers = externally_edited
            .lines()
            .filter(|line| !line.contains(&promoted.promotion_id))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&rules_path, without_markers)?;
        assert_eq!(
            list_managed_rule_conflicts(&rules_path, operations.as_ref())?.len(),
            1,
            "a still-active rule without markers must remain visible after reopening"
        );
        std::fs::write(
            &rules_path,
            externally_edited.replace(
                "Review independently edited policy",
                "Review production deployment",
            ),
        )?;
        assert!(list_managed_rule_conflicts(&rules_path, operations.as_ref())?.is_empty());
        Ok(())
    }

    struct CountingEvolutionObserver {
        writes: Arc<AtomicUsize>,
    }

    impl EvolutionObserver for CountingEvolutionObserver {
        fn on_memory_write<'a>(&'a self, _key: &'a str, _source: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.writes.fetch_add(1, Ordering::Relaxed);
            })
        }
    }

    #[test]
    fn test_discover_echo_agent_dir_returns_path() {
        let dir = discover_echo_agent_dir();
        // Should return a non-empty path ending in .echo
        assert!(dir.to_string_lossy().ends_with(".echo"));
    }

    #[test]
    fn test_format_review_report_empty() {
        let report = ReviewReport::default();
        let text = format_review_report(&report);
        assert!(text.contains("No memories to review"));
    }

    #[test]
    fn test_format_review_report_with_data() {
        let report = ReviewReport {
            total_scanned: 10,
            stale_count: 3,
            conflict_groups: 2,
            staleness_suggestions: Vec::new(),
            conflict_proposals: Vec::new(),
            candidates_proposed: 0,
            drafts_generated: 0,
            changes: vec![echo_agent::evolution::ReviewChange::StalenessSuggested {
                key: "old_fact".to_string(),
                recommended_status: echo_agent::memory::MemoryStatus::Archived,
                staleness: 0.75,
            }],
        };
        let text = format_review_report(&report);
        assert!(text.contains("10 entries scanned"));
        assert!(text.contains("Stale entries (flagged): 3"));
        assert!(text.contains("'old_fact' → suggested Archived"));
    }

    #[tokio::test]
    async fn skill_policy_blocks_drafts_and_foreign_workspaces() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let echo_dir = temp.path().join("workspace-a/.echo");
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = ReviewIntegration::new(ReviewConfig::default(), echo_dir.clone(), store);
        let mut descriptor = echo_agent::skills::external::SkillDocument::parse(
            "---\nname: test-skill\ndescription: test skill\n---\nbody",
        )
        .map_err(|error| error.to_string())?
        .into_descriptor();

        descriptor.location = echo_dir.join("skills/_drafts/test-skill/SKILL.md");
        assert!(
            !echo_agent::skills::external::SkillLoadPolicy::allows(&integration, &descriptor,)
                .await
        );

        descriptor.location = echo_dir.join("skills/test-skill/SKILL.md");
        assert!(
            echo_agent::skills::external::SkillLoadPolicy::allows(&integration, &descriptor,).await
        );

        descriptor.location = temp
            .path()
            .join("workspace-b/.echo/skills/test-skill/SKILL.md");
        assert!(
            !echo_agent::skills::external::SkillLoadPolicy::allows(&integration, &descriptor,)
                .await
        );
        Ok(())
    }

    #[tokio::test]
    async fn skill_policy_allows_linked_project_skills() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let echo_dir = temp.path().join("workspace/.echo");
        let project_root = temp.path().join("project");
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = ReviewIntegration::new_with_project_root(
            ReviewConfig::default(),
            echo_dir,
            store,
            Some(project_root.clone()),
        );
        let mut descriptor = echo_agent::skills::external::SkillDocument::parse(
            "---\nname: project-skill\ndescription: project skill\n---\nbody",
        )
        .map_err(|error| error.to_string())?
        .into_descriptor();
        descriptor.location = project_root.join(".echo/skills/project-skill/SKILL.md");

        assert!(
            echo_agent::skills::external::SkillLoadPolicy::allows(&integration, &descriptor,).await
        );
        Ok(())
    }

    #[tokio::test]
    async fn skill_policy_rejects_unreadable_curator_state() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let echo_dir = temp.path().join("workspace/.echo");
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = ReviewIntegration::new(ReviewConfig::default(), echo_dir.clone(), store);
        let evolution = integration
            .binding_snapshot()
            .evolution
            .ok_or_else(|| "fixture evolution owner missing".to_string())?;
        let invalid = serde_json::json!({"not":"a valid SkillMeta"});
        let digest =
            echo_agent::evolution::mutation_payload_digest(&invalid).map_err(|e| e.to_string())?;
        evolution.database().transaction_blocking(None,|transaction|{
            let content=echo_agent::sqlite::put_json(transaction,echo_agent::sqlite::CODEC_JSON,&invalid)?;
            transaction.execute("INSERT INTO echo_agent_mutation_operation(scope_id,operation_id,mutation_kind,target_key,phase,request_digest,payload_content_id,updated_at) VALUES(?1,'corrupt-curator','curator_skill','test-skill','settled',?2,?3,?4)",echo_agent::sqlite::rusqlite::params![evolution.scope_id(),digest.as_slice(),content,chrono::Utc::now().to_rfc3339()]).map_err(|e|echo_agent::error::ReactError::Other(e.to_string()))?;
            Ok(())
        }).map_err(|e|e.to_string())?;
        let mut descriptor = echo_agent::skills::external::SkillDocument::parse(
            "---\nname: test-skill\ndescription: test skill\n---\nbody",
        )
        .map_err(|error| error.to_string())?
        .into_descriptor();
        descriptor.location = echo_dir.join("skills/test-skill/SKILL.md");

        assert!(
            !echo_agent::skills::external::SkillLoadPolicy::allows(&integration, &descriptor,)
                .await
        );
        assert!(
            integration.curator().load_state().is_err(),
            "corrupt authoritative SQL row must remain unchanged"
        );
        assert!(!echo_dir.join("evolution/curator-state.json").exists());
        Ok(())
    }

    #[tokio::test]
    async fn memory_conflicts_are_queued_without_mutating_the_store() -> Result<(), String> {
        use echo_agent::evolution::ReviewConfig;
        use echo_agent::memory::{MemoryMeta, MemorySource, MemoryStatus, MemoryType};

        let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let root = temp.path().join(".echo");
        let evolution = test_evolution_store(&root)?;
        let store = Arc::new(
            echo_agent::memory::SqliteMemoryKv::new(
                evolution.database().clone(),
                evolution.scope_id(),
            )
            .map_err(|e| e.to_string())?,
        ) as Arc<dyn Store>;
        let ri = ReviewIntegration::new(ReviewConfig::default(), root, store)
            .with_evolution_store(evolution);
        let layer_manager = ri
            .lease_generation()
            .map_err(|error| error.to_string())?
            .layer_manager()
            .map_err(|error| error.to_string())?;
        let high = MemoryMeta::new(MemoryType::ProjectFact, MemorySource::ExplicitSave, "build")
            .with_confidence(0.9);
        let low = MemoryMeta::new(
            MemoryType::ProjectFact,
            MemorySource::AutoExtracted,
            "build",
        )
        .with_confidence(0.5);

        layer_manager
            .write_memory("cargo", "Build uses cargo", high)
            .await
            .map_err(|error| error.to_string())?;
        layer_manager
            .write_memory("make", "Build uses make", low)
            .await
            .map_err(|error| error.to_string())?;

        let report = ri.run_review().await?;
        assert_eq!(report.conflict_proposals.len(), 1);
        let queued = ri.evidence_store().list()?;
        assert_eq!(queued.len(), 1);
        let candidate = queued
            .first()
            .ok_or_else(|| "review did not queue a conflict candidate".to_string())?;
        assert!(matches!(
            candidate.action,
            crate::evolution::EvidenceAction::MergeMemories { .. }
        ));
        let secondary = layer_manager
            .locate("make")
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "secondary memory disappeared during review".to_string())?;
        assert_eq!(secondary.1.meta.status, MemoryStatus::Draft);
        Ok(())
    }

    #[tokio::test]
    async fn rule_projection_bindings_deduplicate_and_release_retired_targets() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let integration = Arc::new(ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace/.echo"),
            Arc::new(echo_agent::memory::InMemoryStore::new()),
        ));
        let primary = projection_test_agent()?;
        let weak_primary = Arc::downgrade(primary.inner());
        let pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(
                primary.clone(),
                Some(integration.clone()),
                None,
                2,
                false,
            )
            .await,
        );
        let weak_pool = Arc::downgrade(&pool);
        for _ in 0..3 {
            integration.bind_rule_projection_primary(primary.clone());
            integration
                .bind_rule_projection_pool(&pool)
                .await
                .map_err(|error| error.to_string())?;
        }
        {
            let targets = integration
                .rule_projection_targets
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(targets.primaries.len(), 1);
            assert_eq!(targets.pools.len(), 1);
        }
        drop(pool);
        drop(primary);
        assert!(weak_pool.upgrade().is_none());
        assert!(weak_primary.upgrade().is_none());
        assert_eq!(
            projection_target_bindings(&integration.hot_memory_projection),
            (false, false, false)
        );
        {
            let targets = integration
                .rule_projection_targets
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(targets.primaries.is_empty());
            assert!(targets.pools.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn shared_seed_and_workspace_owner_projects_rules_to_every_agent() -> Result<(), String> {
        use crate::agent_pool::AgentPool;
        use crate::workspace::runtime::WorkspaceRuntimeRegistry;
        use crate::workspace::{Workspace, WorkspaceId, WorkspaceKind, WorkspaceMetadata};
        use echo_agent::memory::{MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("shared-rule-projection");
        std::fs::create_dir_all(root.join(".echo")).map_err(|error| error.to_string())?;
        {
            // 真实 Git 准备不能借用夹具父目录中的仓库；在本目录初始化并核对根。
            let directory = root.as_path();
            std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
            let initialized = std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(directory)
                .output()
                .map_err(|error| error.to_string())?;
            if !initialized.status.success() {
                return Err(format!(
                    "fixture git init failed ({}): {}",
                    initialized.status,
                    String::from_utf8_lossy(&initialized.stderr),
                ));
            }
            let toplevel = std::process::Command::new("git")
                .args(["rev-parse", "--show-toplevel"])
                .current_dir(directory)
                .output()
                .map_err(|error| error.to_string())?;
            if !toplevel.status.success() {
                return Err(format!(
                    "fixture git root discovery failed ({}): {}",
                    toplevel.status,
                    String::from_utf8_lossy(&toplevel.stderr),
                ));
            }
            let reported_root =
                String::from_utf8(toplevel.stdout).map_err(|error| error.to_string())?;
            assert_eq!(
                std::path::Path::new(reported_root.trim())
                    .canonicalize()
                    .map_err(|error| error.to_string())?,
                directory
                    .canonicalize()
                    .map_err(|error| error.to_string())?,
                "fixture git must use its own project root",
            );
        }
        let root = root.canonicalize().map_err(|error| error.to_string())?;
        let workspace = Workspace {
            id: WorkspaceId::from_name("shared-rule-projection"),
            name: "shared-rule-projection".to_string(),
            root: root.clone(),
            project_root: None,
            kind: WorkspaceKind::General,
            metadata: WorkspaceMetadata::new(crate::workspace::ProjectLocation::Local {
                path: root.clone(),
            }),
            product_data_generation: String::new(),
            created_at: chrono::Utc::now(),
            last_active: chrono::Utc::now(),
        };
        let echo_dir = root.join(".echo");
        std::fs::write(echo_dir.join("learned-rules.md"), "ORIGINAL_SHARED_RULE")
            .map_err(|error| error.to_string())?;
        let (store, owner) =
            rule_test_owner(&echo_dir, workspace.id.as_str()).map_err(|e| e.to_string())?;
        let integration = Arc::new(
            ReviewIntegration::new_scoped_with_project_root(
                ReviewConfig::default(),
                echo_dir.clone(),
                store.clone(),
                workspace.id.to_string(),
                workspace.opaque_product_data_generation(),
                None,
            )
            .with_evolution_store(owner),
        );
        let seed_primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(seed_primary.clone());
        integration
            .initialize_rule_promotions()
            .await
            .map_err(|error| error.to_string())?;
        // This seed needs process services, while the original workspace Host
        // remains the sole owner of its SQLite data and execution target.
        let product_data_io = crate::product_data_io::ProductDataIoService::new();
        let resources = crate::runtime::ApplicationLifecycleRetention::resource_scope_for_test();
        let registry = WorkspaceRuntimeRegistry::new_with_product_data_io(product_data_io.clone());
        registry.bind_lifecycle_retention(&resources);
        let host = registry
            .get_or_open(workspace)
            .await
            .map_err(|error| error.to_string())?;
        let command_cells =
            crate::tasks::task_runtime::command_cells::CommandCellRuntimeService::new(
                host.project_executor(),
                host.resources().chat_events(),
                product_data_io.clone(),
            )?;
        let mcp_runtime = crate::mcp_config_runtime::McpConfigRuntime::from_snapshot(
            temp.path().join("mcp.json"),
            Default::default(),
        );
        let seed = Arc::new(
            AgentPool::new_for_test(
                seed_primary.clone(),
                Some(integration.clone()),
                Some(store.clone()),
                4,
                false,
            )
            .await
            .with_workspace_fork_services_for_test(command_cells.clone(), product_data_io.clone())
            .map_err(|error| error.to_string())?,
        );
        seed.bind_lifecycle_retention(&resources);
        seed.update_mcp_config_snapshot(mcp_runtime.snapshot().await)
            .await;
        integration
            .bind_rule_projection_pool(&seed)
            .await
            .map_err(|error| error.to_string())?;
        let seed_existing = seed
            .acquire("seed-existing")
            .await
            .map_err(|error| error.to_string())?;
        let seed_existing_agent = seed_existing.agent();
        drop(seed_existing);
        let execution = host
            .get_or_open_execution(&seed)
            .await
            .map_err(|error| error.to_string())?;
        assert!(Arc::ptr_eq(&integration, &execution.review_integration()));
        let workspace_pool = execution.pool();
        let workspace_primary = execution.primary_agent();
        let workspace_existing = workspace_pool
            .acquire("workspace-existing")
            .await
            .map_err(|error| error.to_string())?;
        let workspace_existing_agent = workspace_existing.agent();
        drop(workspace_existing);

        TypedMemoryStore::new(store.clone())
            .put_typed(
                echo_agent::evolution::layer::WARM_NAMESPACE,
                "shared-rule-promotion",
                "PROMOTED_SHARED_RULE",
                MemoryMeta::new(
                    MemoryType::ProjectFact,
                    MemorySource::ExplicitSave,
                    "shared-rule-projection-test",
                )
                .with_confidence(0.99),
            )
            .await
            .map_err(|error| error.to_string())?;
        let proposal = integration
            .historical_rule_for_test("shared-rule-promotion")
            .await
            .map_err(|e| e.to_string())?;
        // A malformed instruction source belonging to another live target is
        // rejected before rule files or the source Memory acquire new effects.
        let broken_project = temp.path().join("broken-explicit-project");
        std::fs::create_dir_all(broken_project.join(".echo")).map_err(|error| error.to_string())?;
        std::fs::create_dir(broken_project.join(".git")).map_err(|error| error.to_string())?;
        std::fs::write(broken_project.join(".echo/project.md"), [0xff])
            .map_err(|error| error.to_string())?;
        let broken_primary = projection_test_agent()?;
        integration
            .bind_rule_projection_primary_for_project(broken_primary.clone(), Some(broken_project));
        let previous_rules =
            std::fs::read(echo_dir.join("learned-rules.md")).map_err(|error| error.to_string())?;
        assert!(matches!(
            integration.promote_reviewed_rule(&proposal).await,
            Err(RulePromotionError::Preflight(_))
        ));
        assert!(
            integration
                .rule_promotion_receipt(&proposal.scope, &proposal.promotion_id)
                .await
                .map_err(|e| e.to_string())?
                .is_none()
        );
        assert_eq!(
            std::fs::read(echo_dir.join("learned-rules.md")).map_err(|error| error.to_string())?,
            previous_rules
        );
        let unpromoted = TypedMemoryStore::new(store)
            .get_typed(
                echo_agent::evolution::layer::WARM_NAMESPACE,
                "shared-rule-promotion",
            )
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "failed projection discarded source Memory".to_string())?;
        assert_eq!(unpromoted.content, "PROMOTED_SHARED_RULE");
        drop(broken_primary);
        let reloaded = integration
            .list_rule_proposals(None, 10)
            .await
            .map_err(|e| e.to_string())?;
        assert!(reloaded.pending.is_empty());
        let proposal = reloaded
            .items
            .into_iter()
            .find(|item| item.promotion_id == proposal.promotion_id)
            .ok_or("preflight failure lost the original candidate")?;

        // A later pool's admission failure must leave every previous runtime
        // projection unchanged, while the durable effects remain retryable.
        let previous_revision = seed.instruction_projection_revision_for_test().await;
        let blocked_pool = if Arc::as_ptr(&seed) as usize > Arc::as_ptr(&workspace_pool) as usize {
            &seed
        } else {
            &workspace_pool
        };
        let held_transition = blocked_pool
            .preflight_workspace_transition()
            .await
            .map_err(|error| error.to_string())?;
        assert!(integration.promote_reviewed_rule(&proposal).await.is_err());
        for target in [
            &seed_primary,
            &seed_existing_agent,
            &workspace_primary,
            &workspace_existing_agent,
        ] {
            let text = projected_instruction_text(target).await;
            assert!(text.contains("ORIGINAL_SHARED_RULE"));
            assert!(!text.contains("PROMOTED_SHARED_RULE"));
        }
        for pool in [&seed, &workspace_pool] {
            assert_eq!(
                pool.instruction_projection_revision_for_test().await,
                previous_revision
            );
        }
        drop(held_transition);

        let receipt = integration
            .refresh_rule_projection(&proposal.scope, &proposal.promotion_id)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(receipt.phase, RulePromotionPhase::Committed);
        let seed_future = seed
            .acquire("seed-future")
            .await
            .map_err(|error| error.to_string())?;
        let workspace_future = workspace_pool
            .acquire("workspace-future")
            .await
            .map_err(|error| error.to_string())?;
        let seed_future_agent = seed_future.agent();
        let workspace_future_agent = workspace_future.agent();
        drop(seed_future);
        drop(workspace_future);
        let expected = integration
            .rule_projection_snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|snapshot| snapshot.revision().to_string())
            .ok_or_else(|| "shared owner projection revision missing".to_string())?;
        let mut projection_text = None;
        for target in [
            &seed_primary,
            &seed_existing_agent,
            &seed_future_agent,
            &workspace_primary,
            &workspace_existing_agent,
            &workspace_future_agent,
        ] {
            let text = projected_instruction_text(target).await;
            assert!(text.contains("PROMOTED_SHARED_RULE"));
            let projection = projected_rule_message(target).await?;
            if let Some(expected_text) = &projection_text {
                assert_eq!(&projection, expected_text);
            } else {
                projection_text = Some(projection);
            }
        }
        for pool in [&seed, &workspace_pool] {
            assert_eq!(
                pool.instruction_projection_revision_for_test().await,
                Some(expected.clone())
            );
        }
        let workspaces_closed = registry.shutdown().await.map_err(|error| error.to_string());
        let seed_closed = seed.shutdown().await;
        let cells_closed = command_cells.shutdown().await;
        let product_io_closed = product_data_io.join_shutdown().await;
        workspaces_closed?;
        seed_closed?;
        cells_closed?;
        product_io_closed?;
        Ok(())
    }

    #[tokio::test]
    async fn projection_failure_preserves_the_previous_primary_and_pool_generation()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace");
        let echo_dir = root.join(".echo");
        std::fs::create_dir_all(root.join(".git")).map_err(|error| error.to_string())?;
        std::fs::create_dir_all(&echo_dir).map_err(|error| error.to_string())?;
        let rules_path = echo_dir.join("learned-rules.md");
        std::fs::write(&rules_path, "old projection").map_err(|error| error.to_string())?;
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = Arc::new(ReviewIntegration::new(
            ReviewConfig::default(),
            echo_dir,
            store,
        ));
        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        integration
            .initialize_rule_promotions()
            .await
            .map_err(|error| error.to_string())?;
        let pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(primary.clone(), None, None, 4, false).await,
        );
        let existing = pool
            .acquire("existing")
            .await
            .map_err(|error| error.to_string())?;
        drop(existing);
        integration
            .bind_rule_projection_pool(&pool)
            .await
            .map_err(|error| error.to_string())?;

        std::fs::write(&rules_path, "new projection").map_err(|error| error.to_string())?;
        inject_projection_fault(&integration, RuleProjectionFault::Pool);
        assert!(integration.initialize_rule_promotions().await.is_err());
        assert!(
            projected_instruction_text(&primary)
                .await
                .contains("old projection")
        );
        let existing = pool
            .acquire("existing")
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            projected_instruction_text(&existing.agent())
                .await
                .contains("old projection")
        );
        drop(existing);

        integration
            .initialize_rule_promotions()
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            projected_instruction_text(&primary)
                .await
                .contains("new projection")
        );
        let future = pool
            .acquire("future")
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            projected_instruction_text(&future.agent())
                .await
                .contains("new projection")
        );
        let primary_revision = integration
            .rule_projection_snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|snapshot| snapshot.revision().to_string())
            .ok_or_else(|| "primary projection revision missing".to_string())?;
        assert_eq!(
            pool.instruction_projection_revision_for_test().await,
            Some(primary_revision)
        );
        Ok(())
    }

    #[tokio::test]
    async fn promotion_receipt_commits_only_after_projection_retry() -> Result<(), String> {
        use echo_agent::memory::{MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace");
        let echo_dir = root.join(".echo");
        std::fs::create_dir_all(root.join(".git")).map_err(|error| error.to_string())?;
        let (store, owner) = rule_test_owner(&echo_dir, "global").map_err(|e| e.to_string())?;
        TypedMemoryStore::new(store.clone())
            .put_typed(
                echo_agent::evolution::layer::WARM_NAMESPACE,
                "promotion-projection",
                "Run the canonical projection transaction",
                MemoryMeta::new(
                    MemoryType::ProjectFact,
                    MemorySource::ExplicitSave,
                    "projection-test",
                )
                .with_confidence(0.99),
            )
            .await
            .map_err(|error| error.to_string())?;
        let integration =
            ReviewIntegration::new(ReviewConfig::default(), echo_dir.clone(), store.clone())
                .with_evolution_store(owner.clone());
        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        integration
            .initialize_rule_promotions()
            .await
            .map_err(|error| error.to_string())?;
        let pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(
                projection_test_agent()?,
                None,
                None,
                2,
                false,
            )
            .await,
        );
        integration
            .bind_rule_projection_pool(&pool)
            .await
            .map_err(|error| error.to_string())?;
        let proposal = integration
            .historical_rule_for_test("promotion-projection")
            .await
            .map_err(|e| e.to_string())?;
        inject_projection_fault(&integration, RuleProjectionFault::Pool);
        assert!(integration.promote_reviewed_rule(&proposal).await.is_err());
        let operations = integration
            .binding_snapshot()
            .operations()
            .map_err(|e| e.to_string())?;
        let effects = operations
            .incomplete("rule_promotion")
            .map_err(|e| e.to_string())?;
        assert_eq!(effects.len(), 1, "effects receipt was not persisted");
        assert_eq!(
            effects.first().map(|row| row.phase),
            Some(echo_agent::evolution::MutationPhase::EffectsApplied)
        );
        assert!(!echo_dir.join("evolution/rule-promotions").exists());

        let original = integration
            .rule_promotion_receipt(&proposal.scope, &proposal.promotion_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("missing original receipt")?;
        assert_eq!(original.phase, RulePromotionPhase::EffectsApplied);
        assert!(
            integration
                .scan_rule_proposals()
                .await
                .map_err(|e| e.to_string())?
                .is_empty()
        );
        assert_eq!(
            integration
                .rule_promotion_receipt(&proposal.scope, &proposal.promotion_id)
                .await
                .map_err(|e| e.to_string())?,
            Some(original.clone())
        );
        let committed = integration
            .refresh_rule_projection(&proposal.scope, &proposal.promotion_id)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(committed.phase, RulePromotionPhase::Committed);
        assert_eq!(original.promotion_id, committed.promotion_id);
        assert_eq!(original.prepared_at, committed.prepared_at);

        let restarted = ReviewIntegration::new(ReviewConfig::default(), echo_dir, store)
            .with_evolution_store(owner);
        let restarted_primary = projection_test_agent()?;
        restarted.bind_rule_projection_primary(restarted_primary.clone());
        restarted
            .initialize_rule_promotions()
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            projected_instruction_text(&restarted_primary)
                .await
                .contains("Run the canonical projection transaction")
        );
        Ok(())
    }

    #[tokio::test]
    async fn generation_manager_is_shared_and_forwards_observer_events() -> Result<(), String> {
        use echo_agent::memory::{InMemoryStore, MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let first_store = Arc::new(InMemoryStore::new()) as Arc<dyn Store>;
        let ri = ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("first/.echo"),
            first_store,
        );
        let writes = Arc::new(AtomicUsize::new(0));
        ri.set_evolution_observer(Arc::new(CountingEvolutionObserver {
            writes: writes.clone(),
        }));

        let meta = || {
            MemoryMeta::new(
                MemoryType::ProjectFact,
                MemorySource::AutoExtracted,
                "observer-test",
            )
            .with_confidence(0.6)
        };
        let first_lease = ri.lease_generation().map_err(|error| error.to_string())?;
        let first_manager = first_lease
            .layer_manager()
            .map_err(|error| error.to_string())?;
        first_manager
            .write_memory("first", "first write", meta())
            .await
            .map_err(|error| error.to_string())?;
        let second_lease = ri.lease_generation().map_err(|error| error.to_string())?;
        let second_manager = second_lease
            .layer_manager()
            .map_err(|error| error.to_string())?;
        assert!(Arc::ptr_eq(&first_manager, &second_manager));
        second_manager
            .write_memory("second", "second write", meta())
            .await
            .map_err(|error| error.to_string())?;

        assert_eq!(writes.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[tokio::test]
    async fn run_release_publishes_dirty_snapshot_and_unchanged_turn_is_noop() -> Result<(), String>
    {
        use echo_agent::memory::{InMemoryStore, MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let echo_dir = temp.path().join("workspace/.echo");
        std::fs::create_dir_all(&echo_dir).map_err(|error| error.to_string())?;
        let integration = Arc::new(ReviewIntegration::new_scoped(
            ReviewConfig::default(),
            echo_dir,
            Arc::new(InMemoryStore::new()),
            "workspace:alpha".to_string(),
            "generation-alpha".to_string(),
        ));
        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        lease
            .layer_manager()
            .map_err(|error| error.to_string())?
            .write_memory(
                "release-fact",
                "the release path publishes this fact",
                MemoryMeta::new(
                    MemoryType::ProjectFact,
                    MemorySource::ExplicitSave,
                    "release-test",
                )
                .with_confidence(0.99)
                .with_stability(0.90),
            )
            .await
            .map_err(|error| error.to_string())?;
        assert!(
            integration
                .hot_memory_projection_source()
                .snapshot()
                .is_none()
        );

        crate::tasks::task_runtime::store::RunDriverExecutionReceipt::release(Box::new(lease))
            .await;
        let published = integration
            .hot_memory_projection_source()
            .snapshot()
            .ok_or_else(|| "run release did not publish hot memory".to_string())?;
        assert!(!published.revision().is_empty());
        assert_eq!(integration.hot_memory_projection_read_count(), 1);

        let unchanged = integration
            .lease_generation()
            .map_err(|error| error.to_string())?
            .settle_hot_memory_projection()
            .await;
        assert_eq!(unchanged.status, MemoryProjectionSettlementStatus::Settled);
        assert!(!unchanged.changed);
        assert_eq!(unchanged.authority_scope, "workspace:alpha");
        assert_eq!(unchanged.workspace_generation, "generation-alpha");
        assert_eq!(unchanged.revision, published.revision());
        assert_eq!(integration.hot_memory_projection_read_count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn cloned_review_owner_preserves_generation_and_original_settles_once()
    -> Result<(), String> {
        use echo_agent::memory::{InMemoryStore, MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let integration = ReviewIntegration::new_scoped(
            ReviewConfig::default(),
            temp.path().join("workspace/.echo"),
            Arc::new(InMemoryStore::new()),
            "workspace:review".to_string(),
            "generation-review".to_string(),
        );
        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        let initial = integration.settle_hot_memory_projection().await;
        assert_eq!(initial.status, MemoryProjectionSettlementStatus::Settled);
        let review_lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        review_lease
            .layer_manager()
            .map_err(|error| error.to_string())?
            .write_memory(
                "review-hot-fact",
                "review completion settles this hot-memory generation once",
                MemoryMeta::new(
                    MemoryType::ArchitectureDecision,
                    MemorySource::ExplicitSave,
                    "review-clone-test",
                )
                .with_confidence(0.99)
                .with_stability(0.90),
            )
            .await
            .map_err(|error| error.to_string())?;
        let child = async {
            echo_agent::evolution::ReviewOutcome {
                run_id: "review-clone-run".to_string(),
                actions: vec!["capture reusable decision".to_string()],
                nothing_to_save: false,
                candidate: Some(echo_agent::evolution::ReviewCandidate {
                    kind: echo_agent::evolution::ReviewCandidateKind::ProjectFact,
                    content: "review generation remains stable".to_string(),
                    evidence: "the background owner captured this candidate".to_string(),
                    confidence: 0.95,
                    persisted: Some(false),
                }),
                error: None,
            }
        };
        let mut pass = review_lease
            .clone()
            .track_review_operation(
                echo_agent::evolution::ReviewIdentity::for_run("review-clone-run"),
                child,
            )
            .await?;
        let settlement = pass.settle().await?;
        assert!(settlement.evidence_candidate.is_some());
        drop(pass);
        assert_eq!(review_lease.evidence_store().list()?.len(), 1);

        let receipt = review_lease.settle_hot_memory_projection().await;
        assert_eq!(receipt.status, MemoryProjectionSettlementStatus::Settled);
        assert_eq!(receipt.authority_scope, "workspace:review");
        assert_eq!(receipt.workspace_generation, "generation-review");
        assert!(!receipt.changed);
        assert_eq!(integration.hot_memory_projection_read_count(), 1);
        let unchanged = review_lease.settle_hot_memory_projection().await;
        assert!(!unchanged.changed);
        assert_eq!(integration.hot_memory_projection_read_count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn warm_only_write_settles_without_hot_projection_read() -> Result<(), String> {
        use echo_agent::memory::{InMemoryStore, MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace/.echo"),
            Arc::new(InMemoryStore::new()),
        );
        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        let initial = integration.settle_hot_memory_projection().await;
        assert_eq!(initial.status, MemoryProjectionSettlementStatus::Settled);
        assert_eq!(integration.hot_memory_projection_read_count(), 1);

        let generation = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        generation
            .layer_manager()
            .map_err(|error| error.to_string())?
            .write_memory(
                "warm-only",
                "this memory intentionally remains in the warm layer",
                MemoryMeta::new(
                    MemoryType::ProjectFact,
                    MemorySource::ExplicitSave,
                    "warm-only-test",
                )
                .with_confidence(0.99),
            )
            .await
            .map_err(|error| error.to_string())?;
        let settled = generation.settle_hot_memory_projection().await;
        assert_eq!(settled.status, MemoryProjectionSettlementStatus::Settled);
        assert!(!settled.changed);
        assert_eq!(settled.revision, initial.revision);
        assert_eq!(integration.hot_memory_projection_read_count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn durable_write_degrades_without_primary_and_repairs_on_retry() -> Result<(), String> {
        use echo_agent::memory::{InMemoryStore, MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace/.echo"),
            Arc::new(InMemoryStore::new()),
        );
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        lease
            .layer_manager()
            .map_err(|error| error.to_string())?
            .write_memory(
                "durable-before-projection",
                "durable write remains committed while projection is degraded",
                MemoryMeta::new(
                    MemoryType::ProjectFact,
                    MemorySource::ExplicitSave,
                    "degraded-repair-test",
                )
                .with_confidence(0.99)
                .with_stability(0.90),
            )
            .await
            .map_err(|error| error.to_string())?;
        let degraded = lease.settle_hot_memory_projection().await;
        assert_eq!(degraded.status, MemoryProjectionSettlementStatus::Degraded);
        assert!(
            degraded
                .pending_revision
                .as_deref()
                .is_some_and(|revision| !revision.starts_with("dirty:"))
        );
        assert!(
            integration
                .hot_memory_projection_source()
                .snapshot()
                .is_none()
        );

        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        let repaired = lease.settle_hot_memory_projection().await;
        assert_eq!(repaired.status, MemoryProjectionSettlementStatus::Settled);
        assert!(repaired.changed);
        assert!(repaired.pending_revision.is_none());
        assert!(
            integration
                .hot_memory_projection_source()
                .snapshot()
                .is_some()
        );
        assert_eq!(integration.hot_memory_projection_read_count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn strict_read_failure_preserves_last_good_and_owned_repair_publishes_next()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let echo_dir = temp.path().join("workspace/.echo");
        std::fs::create_dir_all(&echo_dir).map_err(|error| error.to_string())?;
        let memory_path = echo_dir.join("MEMORY.md");
        std::fs::write(&memory_path, "last known good").map_err(|error| error.to_string())?;
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            echo_dir,
            Arc::new(echo_agent::memory::InMemoryStore::new()),
        );
        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        let initial = integration.settle_hot_memory_projection().await;
        assert_eq!(initial.status, MemoryProjectionSettlementStatus::Settled);
        let initial_revision = initial.revision.clone();

        std::fs::remove_file(&memory_path).map_err(|error| error.to_string())?;
        std::fs::create_dir(&memory_path).map_err(|error| error.to_string())?;
        let binding = integration.binding_snapshot();
        {
            let _gate = binding.projection_observer.projection_gate.lock().await;
            binding.projection_observer.mark_dirty();
        }
        let degraded = integration.settle_hot_memory_projection().await;
        assert_eq!(degraded.status, MemoryProjectionSettlementStatus::Degraded);
        assert_eq!(degraded.revision, initial_revision);
        assert!(
            degraded
                .error
                .as_deref()
                .is_some_and(|error| error.contains("read failed"))
        );
        assert_eq!(
            integration
                .hot_memory_projection_source()
                .snapshot()
                .map(|snapshot| snapshot.revision().to_string())
                .as_deref(),
            Some(initial_revision.as_str())
        );

        std::fs::remove_dir(&memory_path).map_err(|error| error.to_string())?;
        std::fs::write(&memory_path, "repaired projection").map_err(|error| error.to_string())?;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let repaired = integration
                    .hot_memory_projection_source()
                    .snapshot()
                    .is_some_and(|snapshot| snapshot.revision() != initial_revision);
                if repaired {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "owned hot-memory projection repair did not publish".to_string())?;
        integration.shutdown_background_reviews().await?;
        Ok(())
    }

    #[tokio::test]
    async fn settlement_does_not_wait_for_live_primary_agent_lock() -> Result<(), String> {
        use echo_agent::memory::{InMemoryStore, MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace/.echo"),
            Arc::new(InMemoryStore::new()),
        );
        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        lease
            .layer_manager()
            .map_err(|error| error.to_string())?
            .write_memory(
                "live-agent-write",
                "publication cannot wait for the agent that initiated this write",
                MemoryMeta::new(
                    MemoryType::ProjectFact,
                    MemorySource::ExplicitSave,
                    "active-agent-test",
                )
                .with_confidence(0.99)
                .with_stability(0.90),
            )
            .await
            .map_err(|error| error.to_string())?;
        let primary_owner = Arc::clone(primary.inner());
        let _primary_guard = primary_owner.write_owned().await;
        let receipt = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            lease.settle_hot_memory_projection(),
        )
        .await
        .map_err(|_| "hot-memory settlement waited for live primary agent".to_string())?;
        assert_eq!(receipt.status, MemoryProjectionSettlementStatus::Settled);
        Ok(())
    }

    #[tokio::test]
    async fn receipt_reports_current_pool_lifetime_without_stale_bound_flags() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace/.echo"),
            Arc::new(echo_agent::memory::InMemoryStore::new()),
        );
        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        let pool = Arc::new(
            crate::agent_pool::AgentPool::new_for_test(primary.clone(), None, None, 2, false).await,
        );
        integration
            .rule_projection_targets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .bind_pool(&pool, None);

        let bound = integration.settle_hot_memory_projection().await;
        assert!(bound.primary_bound);
        assert!(bound.pool_bound);
        assert!(bound.future_bound);
        drop(pool);

        let retired = integration.settle_hot_memory_projection().await;
        assert!(retired.primary_bound);
        assert!(!retired.pool_bound);
        assert!(!retired.future_bound);
        assert_eq!(integration.hot_memory_projection_read_count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn retired_generation_cannot_publish_or_report_stale_targets() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace/.echo"),
            Arc::new(echo_agent::memory::InMemoryStore::new()),
        );
        let primary = projection_test_agent()?;
        integration.bind_rule_projection_primary(primary.clone());
        let stale = integration.binding_snapshot();
        stale.projection_observer.mark_dirty();
        integration.shutdown_background_reviews().await?;

        let rejected =
            settle_hot_memory_projection_for_binding(&stale, &integration.hot_memory_projection)
                .await;
        assert_eq!(rejected.status, MemoryProjectionSettlementStatus::Degraded);
        assert!(
            rejected
                .error
                .as_deref()
                .is_some_and(|error| error.contains("stale memory generation"))
        );
        assert!(!rejected.primary_bound);
        assert!(!rejected.pool_bound);
        assert!(!rejected.future_bound);
        assert!(
            integration
                .hot_memory_projection_source()
                .snapshot()
                .is_none()
        );
        assert_eq!(integration.hot_memory_projection_read_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_review_integration_session_end_disabled() -> Result<(), String> {
        use echo_agent::evolution::ReviewConfig;
        use echo_agent::memory::InMemoryStore;

        let store = Arc::new(InMemoryStore::new()) as Arc<dyn Store>;
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let dir = temp.path().to_path_buf();
        let config = ReviewConfig {
            review_on_session_end: false,
            ..Default::default()
        };

        let ri = ReviewIntegration::new(config, dir, store);
        let result = ri.on_session_end().await;
        assert!(result.is_none(), "should not review when disabled");
        Ok(())
    }

    #[tokio::test]
    async fn aborting_a_parked_pass_releases_generation_admission() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store_a = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = Arc::new(ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace-a/.echo"),
            store_a,
        ));
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let parked_integration = integration.clone();
        let parked = tokio::spawn(async move {
            let _lease = parked_integration
                .lease_generation()
                .map_err(|error| error.to_string())?;
            let _ignored = started_sender.send(());
            futures::future::pending::<Result<(), String>>().await
        });
        started_receiver
            .await
            .map_err(|error| format!("parked pass did not start: {error}"))?;

        parked.abort();
        let aborted = parked.await;
        assert!(
            aborted
                .as_ref()
                .is_err_and(tokio::task::JoinError::is_cancelled),
            "parked pass should be cancelled"
        );

        let next = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        assert_eq!(next.echo_agent_dir(), temp.path().join("workspace-a/.echo"));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborting_background_review_caller_aborts_child_and_releases_lease()
    -> Result<(), String> {
        struct BlockingDrop {
            entered: Option<tokio::sync::oneshot::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
        }

        impl Drop for BlockingDrop {
            fn drop(&mut self) {
                if let Some(sender) = self.entered.take() {
                    let _ignored = sender.send(());
                }
                let _released = self.release.recv();
            }
        }

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = Arc::new(ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace-a/.echo"),
            store,
        ));
        let (child_started_sender, child_started_receiver) = tokio::sync::oneshot::channel();
        let (drop_entered_sender, drop_entered_receiver) = tokio::sync::oneshot::channel();
        let (drop_release_sender, drop_release_receiver) = std::sync::mpsc::channel();
        let child = async move {
            let _drop_signal = BlockingDrop {
                entered: Some(drop_entered_sender),
                release: drop_release_receiver,
            };
            let _ignored = child_started_sender.send(());
            futures::future::pending::<echo_agent::evolution::ReviewOutcome>().await
        };

        let caller_integration = integration.clone();
        let (pass_started_sender, pass_started_receiver) = tokio::sync::oneshot::channel();
        let caller = tokio::spawn(async move {
            let lease = caller_integration
                .lease_generation()
                .map_err(|error| error.to_string())?;
            let _pass = lease
                .track_review_operation(
                    echo_agent::evolution::ReviewIdentity::for_run("cancelled-review"),
                    child,
                )
                .await?;
            let _ignored = pass_started_sender.send(());
            futures::future::pending::<Result<(), String>>().await
        });
        pass_started_receiver
            .await
            .map_err(|error| format!("background review receipt was not installed: {error}"))?;
        child_started_receiver
            .await
            .map_err(|error| format!("background review child did not start: {error}"))?;
        caller.abort();
        let _caller_result = caller.await;
        drop_entered_receiver
            .await
            .map_err(|error| format!("background review child did not begin abort: {error}"))?;

        drop_release_sender
            .send(())
            .map_err(|error| format!("failed to release background review child: {error}"))?;
        integration.shutdown_background_reviews().await?;
        Ok(())
    }

    #[tokio::test]
    async fn dropped_observer_does_not_cancel_completed_evidence_settlement() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let echo_dir = temp.path().join("workspace-a/.echo");
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = Arc::new(ReviewIntegration::new(
            ReviewConfig::default(),
            echo_dir,
            store,
        ));
        let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
        let child = async move {
            let _released = release_receiver.await;
            echo_agent::evolution::ReviewOutcome {
                run_id: "run-a".to_string(),
                actions: vec!["capture project fact".to_string()],
                nothing_to_save: false,
                candidate: Some(echo_agent::evolution::ReviewCandidate {
                    kind: echo_agent::evolution::ReviewCandidateKind::ProjectFact,
                    content: "workspace uses Rust".to_string(),
                    evidence: "Cargo.toml declares Rust crates".to_string(),
                    confidence: 0.9,
                    persisted: Some(false),
                }),
                error: None,
            }
        };
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let pass = lease
            .track_review_operation(
                echo_agent::evolution::ReviewIdentity::for_run("run-a"),
                child,
            )
            .await?;
        release_sender
            .send(())
            .map_err(|_| "failed to release background review".to_string())?;
        let mut evidence_settled = false;
        for _attempt in 0..128 {
            if integration.evidence_store().list()?.len() == 1 {
                evidence_settled = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            evidence_settled,
            "integration owner did not persist completed review evidence"
        );
        drop(pass);

        integration.shutdown_background_reviews().await?;
        let candidates = integration.evidence_store().list()?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates
                .first()
                .map(|candidate| candidate.content.as_str()),
            Some("workspace uses Rust")
        );
        Ok(())
    }

    #[tokio::test]
    async fn later_admission_collects_finished_background_review_supervisors() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = Arc::new(ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace-a/.echo"),
            store,
        ));
        let completed_child = async {
            echo_agent::evolution::ReviewOutcome {
                run_id: "completed-review".to_string(),
                actions: Vec::new(),
                nothing_to_save: true,
                candidate: None,
                error: None,
            }
        };
        let completed_lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let mut completed_pass = completed_lease
            .track_review_operation(
                echo_agent::evolution::ReviewIdentity::for_run("completed-review"),
                completed_child,
            )
            .await?;
        let _settlement = completed_pass.settle().await?;
        drop(completed_pass);

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if integration.background_review_registry_counts().1 == 1 {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "completed background review supervisor did not settle".to_string())?;

        let active_child =
            async { futures::future::pending::<echo_agent::evolution::ReviewOutcome>().await };
        let active_lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let active_pass = active_lease
            .track_review_operation(
                echo_agent::evolution::ReviewIdentity::for_run("active-review"),
                active_child,
            )
            .await?;
        assert_eq!(integration.background_review_registry_counts(), (1, 0));

        drop(active_pass);
        integration.shutdown_background_reviews().await?;
        assert_eq!(integration.background_review_registry_counts(), (0, 0));
        Ok(())
    }

    async fn review_receipt_append_failure_recovers(
        fault: ReviewAppendFault,
    ) -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace/.echo");
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration =
            ReviewIntegration::new(ReviewConfig::default(), root.clone(), store.clone());
        let run_id = match fault {
            ReviewAppendFault::Outcome => "outcome-append-fault",
            ReviewAppendFault::Terminal => "terminal-append-fault",
        };
        let identity = echo_agent::evolution::ReviewIdentity::for_run(run_id);
        let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
        let review_run_id = run_id.to_string();
        let review = async move {
            let _released = release_receiver.await;
            echo_agent::evolution::ReviewOutcome {
                run_id: review_run_id,
                actions: vec!["capture fact".to_string()],
                nothing_to_save: false,
                candidate: Some(echo_agent::evolution::ReviewCandidate {
                    kind: echo_agent::evolution::ReviewCandidateKind::ProjectFact,
                    content: "workspace uses Rust".to_string(),
                    evidence: "Cargo.toml declares Rust crates".to_string(),
                    confidence: 0.9,
                    persisted: Some(false),
                }),
                error: None,
            }
        };
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let mut pass = lease
            .track_review_operation(identity.clone(), review)
            .await?;
        let operation_id = pass.operation_id().to_string();
        ReviewReceiptStore::fail_next_append_for_test(&operation_id, fault);
        release_sender
            .send(())
            .map_err(|_| "review release failed".to_string())?;
        assert!(pass.settle().await.is_err());
        assert!(integration.shutdown_background_reviews().await.is_err());
        assert_eq!(integration.background_review_registry_counts(), (0, 0));
        let pending = integration
            .lease_generation()
            .map_err(|error| error.to_string())?
            .background_review_receipt(&operation_id)?
            .ok_or_else(|| "review receipt missing".to_string())?;
        assert!(pending.terminal.is_none());
        assert_eq!(
            pending.outcome_recorded,
            fault == ReviewAppendFault::Terminal
        );
        let before = integration.evidence_store().list()?.len();
        assert_eq!(before, usize::from(fault == ReviewAppendFault::Terminal));
        drop(integration);

        let reopened = ReviewIntegration::new(ReviewConfig::default(), root, store);
        let recovered = reopened
            .lease_generation()
            .map_err(|error| error.to_string())?
            .recover_background_reviews()
            .await?;
        assert_eq!(recovered.len(), 1);
        let terminal = reopened
            .lease_generation()
            .map_err(|error| error.to_string())?
            .background_review_receipt(&operation_id)?
            .and_then(|receipt| receipt.terminal)
            .ok_or_else(|| "review terminal missing after recovery".to_string())?;
        match fault {
            ReviewAppendFault::Outcome => assert!(matches!(
                terminal,
                ReviewTerminal::Interrupted {
                    memory_persisted: Some(false),
                    ..
                }
            )),
            ReviewAppendFault::Terminal => assert!(matches!(
                terminal,
                ReviewTerminal::Settled {
                    evidence_candidate_id: Some(_)
                }
            )),
        }
        assert_eq!(reopened.evidence_store().list()?.len(), before);
        assert!(
            reopened
                .lease_generation()
                .map_err(|error| error.to_string())?
                .recover_background_reviews()
                .await?
                .is_empty()
        );
        let lease = reopened
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let retry_run_id = run_id.to_string();
        let mut retry = lease
            .track_review_operation(identity, async move {
                echo_agent::evolution::ReviewOutcome {
                    run_id: retry_run_id,
                    actions: Vec::new(),
                    nothing_to_save: true,
                    candidate: None,
                    error: None,
                }
            })
            .await?;
        retry.settle().await?;
        reopened.shutdown_background_reviews().await?;
        Ok(())
    }

    #[tokio::test]
    async fn outcome_receipt_append_failure_is_recovered_after_owner_shutdown() -> Result<(), String>
    {
        review_receipt_append_failure_recovers(ReviewAppendFault::Outcome).await
    }

    #[tokio::test]
    async fn terminal_receipt_append_failure_replays_inbox_once() -> Result<(), String> {
        review_receipt_append_failure_recovers(ReviewAppendFault::Terminal).await
    }

    #[tokio::test]
    async fn shutdown_closes_background_review_admission_and_awaits_supervisors()
    -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = Arc::new(ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace-a/.echo"),
            store,
        ));
        let child =
            async { futures::future::pending::<echo_agent::evolution::ReviewOutcome>().await };
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let mut pass = lease
            .track_review_operation(
                echo_agent::evolution::ReviewIdentity::for_run("shutdown-review"),
                child,
            )
            .await?;

        integration.shutdown_background_reviews().await?;
        assert!(pass.settle().await.is_err());

        let rejected_child =
            async { futures::future::pending::<echo_agent::evolution::ReviewOutcome>().await };
        let rejected_lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        assert!(
            rejected_lease
                .track_review_operation(
                    echo_agent::evolution::ReviewIdentity::for_run("rejected-review"),
                    rejected_child
                )
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn admission_failure_never_polls_the_review() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace/.echo");
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            root.clone(),
            Arc::new(echo_agent::memory::InMemoryStore::new()),
        );
        // Without a durable receipt owner the admission fails closed; the case
        // also proves the retired journal path is never created. The owner is
        // dropped before the generation lease pins the binding.
        integration.clear_evolution_store();
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let manager_error = lease
            .layer_manager()
            .err()
            .ok_or_else(|| "un-injected layer manager unexpectedly succeeded".to_string())?;
        assert!(manager_error.to_string().contains("EvolutionStore"));
        let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = polled.clone();
        let review = async move {
            observed.store(true, Ordering::SeqCst);
            echo_agent::evolution::ReviewOutcome {
                run_id: "never-polled".to_string(),
                actions: Vec::new(),
                nothing_to_save: true,
                candidate: None,
                error: None,
            }
        };
        assert!(
            lease
                .track_review_operation(
                    echo_agent::evolution::ReviewIdentity::for_run("never-polled"),
                    review,
                )
                .await
                .is_err()
        );
        assert!(!polled.load(Ordering::SeqCst));
        assert!(
            !root
                .join("evolution")
                .join("background-review.jsonl")
                .exists(),
            "the retired review journal must never be created"
        );
        assert!(
            !root.join("evolution").exists(),
            "missing owner must not open any retired evolution journal"
        );
        Ok(())
    }

    #[tokio::test]
    async fn durable_unsettled_identity_blocks_retry_until_terminal() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace/.echo");
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            root.clone(),
            Arc::new(echo_agent::memory::InMemoryStore::new()),
        );
        let identity = echo_agent::evolution::ReviewIdentity::for_run("durable-retry");
        let receipts = ReviewReceiptStore::with_sqlite(test_evolution_store(&root)?);
        receipts.admit(
            "interrupted-operation".to_string(),
            identity.clone(),
            "workspace",
            "generation",
            None,
        )?;
        let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = polled.clone();
        let blocked_review = async move {
            observed.store(true, Ordering::SeqCst);
            echo_agent::evolution::ReviewOutcome {
                run_id: "durable-retry".to_string(),
                actions: Vec::new(),
                nothing_to_save: true,
                candidate: None,
                error: None,
            }
        };
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        assert!(
            lease
                .track_review_operation(identity.clone(), blocked_review)
                .await
                .is_err()
        );
        assert!(!polled.load(Ordering::SeqCst));

        receipts.settle(
            "interrupted-operation",
            super::super::background_review_owner::ReviewTerminal::Interrupted {
                memory_persisted: Some(false),
                reason: "reconciled".to_string(),
            },
        )?;
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let retry = async {
            echo_agent::evolution::ReviewOutcome {
                run_id: "durable-retry".to_string(),
                actions: Vec::new(),
                nothing_to_save: true,
                candidate: None,
                error: None,
            }
        };
        let mut pass = lease.track_review_operation(identity, retry).await?;
        pass.settle().await?;
        integration.shutdown_background_reviews().await?;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_settles_a_write_before_observer_completion() -> Result<(), String> {
        use echo_agent::evolution::{BackgroundReviewConfig, BackgroundReviewer};
        use echo_agent::testing::MockLlmClient;

        struct ObserverHold(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for ObserverHold {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        struct ParkedObserver {
            entered: tokio::sync::Notify,
            dropped: Arc<std::sync::atomic::AtomicBool>,
        }
        impl EvolutionObserver for ParkedObserver {
            fn on_memory_write<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    let _hold = ObserverHold(self.dropped.clone());
                    self.entered.notify_one();
                    std::future::pending::<()>().await;
                })
            }
        }

        // Exercise the real lazy handle and observer interval, rather than a
        // synthetic pending future after write_memory has already returned.
        for drop_caller in [false, true] {
            let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
            let integration = ReviewIntegration::new(
                ReviewConfig::default(),
                temp.path().join("workspace/.echo"),
                Arc::new(echo_agent::memory::InMemoryStore::new()),
            );
            let observer = Arc::new(ParkedObserver {
                entered: tokio::sync::Notify::new(),
                dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            });
            integration.set_evolution_observer(observer.clone());
            let lease = integration
                .lease_generation()
                .map_err(|error| error.to_string())?;
            let manager = lease.layer_manager().map_err(|error| error.to_string())?;
            let run = echo_agent::trace::Run {
                run_id: "write-before-observer".into(),
                parent_run_id: None,
                agent_name: "review-test".into(),
                model: "test".into(),
                provider: None,
                turn_id: None,
                execution_id: None,
                session_id: "review-session".into(),
                status: echo_agent::trace::RunStatus::Completed,
                input: "I prefer concise answers".into(),
                events: Vec::new(),
                final_output: Some("Preference noted".into()),
                error: None,
                token_usage: Default::default(),
                timings: Default::default(),
                started_at: chrono::Utc::now(),
                finished_at: Some(chrono::Utc::now()),
            };
            let reviewer = BackgroundReviewer::new(
                BackgroundReviewConfig { auto_persist_user_preferences: true, ..Default::default() },
                Arc::new(MockLlmClient::new().with_response(
                    r#"{"decision":"candidate","kind":"user_preference","content":"The user prefers concise answers","evidence":"I prefer concise answers","confidence":0.98}"#,
                )),
                None,
                None,
            ).with_layer_manager(manager.clone());
            let handle = reviewer.review(&run);
            let identity = handle.identity().clone();
            let mut pass = lease.track_background_review(handle).await?;
            let operation_id = pass.operation_id().to_string();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                observer.entered.notified(),
            )
            .await
            .map_err(|_| "real review observer was not reached".to_string())?;
            assert!(
                manager
                    .locate(&identity.persistence_key)
                    .await
                    .map_err(|error| error.to_string())?
                    .is_some()
            );
            if drop_caller {
                drop(pass);
                integration.shutdown_background_reviews().await?;
            } else {
                integration.shutdown_background_reviews().await?;
                assert!(pass.settle().await.is_err());
            }
            assert!(observer.dropped.load(Ordering::SeqCst));
            let receipt = integration
                .lease_generation()
                .map_err(|error| error.to_string())?
                .background_review_receipt(&operation_id)?
                .ok_or_else(|| "review receipt missing after observer cancellation".to_string())?;
            assert!(!receipt.outcome_recorded);
            assert!(matches!(
                receipt.terminal,
                Some(ReviewTerminal::Interrupted {
                    memory_persisted: Some(true),
                    ..
                })
            ));
            assert!(integration.evidence_store().list()?.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn skill_metadata_actions_use_bound_mutation_authority() -> Result<(), String> {
        use echo_agent::evolution::{SkillLifecycle, SkillMeta, SkillMutationKind};

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace/.echo");
        let skill_path = root.join("skills/manual/SKILL.md");
        std::fs::create_dir_all(
            skill_path
                .parent()
                .ok_or_else(|| "Skill fixture has no parent".to_string())?,
        )
        .map_err(|error| error.to_string())?;
        std::fs::write(
            &skill_path,
            "---\nname: manual\ndescription: fixture\n---\nbody",
        )
        .map_err(|error| error.to_string())?;
        let generated_path = root.join("skills/old-generated/SKILL.md");
        std::fs::create_dir_all(
            generated_path
                .parent()
                .ok_or_else(|| "generated Skill fixture has no parent".to_string())?,
        )
        .map_err(|error| error.to_string())?;
        std::fs::write(
            &generated_path,
            "---\nname: old-generated\ndescription: fixture\n---\nbody",
        )
        .map_err(|error| error.to_string())?;
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            root.clone(),
            Arc::new(echo_agent::memory::InMemoryStore::new()),
        );
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        lease
            .register_user_skill("manual", &skill_path, "eko:test-user")
            .await?;
        let authority = lease
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        let registered = authority
            .curator()
            .load_state()
            .map_err(|error| error.to_string())?;
        let manual = registered
            .skills
            .get("manual")
            .ok_or_else(|| "registered Skill missing".to_string())?;
        assert_eq!(manual.lifecycle, SkillLifecycle::Active);
        assert!(!manual.agent_created);

        let before = registered;
        let mut after = before.clone();
        let now = chrono::Utc::now();
        after.skills.insert(
            "old-generated".to_string(),
            SkillMeta {
                name: "old-generated".to_string(),
                path: Some(
                    echo_agent::evolution::SkillFileMutation::canonical_path(&generated_path)
                        .map_err(|error| error.to_string())?,
                ),
                lifecycle: SkillLifecycle::Active,
                created_at: now - chrono::Duration::days(100),
                last_used_at: now - chrono::Duration::days(100),
                last_modified_at: now - chrono::Duration::days(100),
                pinned: false,
                agent_created: true,
                superseded_by: None,
            },
        );
        ReviewGenerationLease::apply_skill_state(
            &authority,
            "old-generated",
            SkillMutationKind::Promote,
            "seed generated Skill fixture",
            "eko:test-user",
            before,
            after,
        )
        .await?;
        lease
            .set_skill_pinned("old-generated", true, "eko:test-user")
            .await?;
        assert!(
            lease
                .run_skill_transitions("eko:test-user")
                .await?
                .is_empty()
        );
        lease
            .set_skill_pinned("old-generated", false, "eko:test-user")
            .await?;
        let transitions = lease.run_skill_transitions("eko:test-user").await?;
        assert_eq!(transitions.len(), 1);
        assert_eq!(
            transitions.first().map(|(_, _, next)| *next),
            Some(SkillLifecycle::Stale)
        );
        assert_eq!(
            authority
                .curator()
                .load_state()
                .map_err(|error| error.to_string())?
                .skills
                .get("old-generated")
                .map(|meta| meta.lifecycle),
            Some(SkillLifecycle::Stale)
        );
        Ok(())
    }

    #[test]
    fn failed_trigger_flush_stays_owned_and_retries_exactly_once() -> Result<(), String> {
        const CONTENT: &str = "queued trigger survives an inbox failure";
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let echo_dir = temp.path().join("workspace-a/.echo");
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = ReviewIntegration::new(ReviewConfig::default(), echo_dir.clone(), store);
        integration.queue_trigger(
            EvidenceCandidateDraft {
                kind: EvidenceKind::ProjectFact,
                scope: None,
                content: CONTENT.to_string(),
                evidence: vec![EvidenceRef {
                    source: EvidenceSource::TriggerDetector,
                    source_run_id: None,
                    source_role: Some("user".to_string()),
                    source_turn: None,
                    source_memory_key: None,
                    quote: CONTENT.to_string(),
                }],
                memory_source: None,
                topic: None,
                action: None,
                confidence: 0.9,
            },
            None,
        );

        // The next inbox write for this exact candidate fails, so the pass must
        // keep the item owned instead of dropping or duplicating it.
        crate::evolution::sqlite_ops::fail_next_evidence_write_for_content(CONTENT);
        let first = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let failed = integration.trigger_delivery_status();
        assert_eq!(failed.pending, 1);
        assert_eq!(failed.failures, 1);
        drop(first);

        let retry = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        assert_eq!(integration.trigger_delivery_status().pending, 0);
        assert_eq!(retry.evidence_store().list()?.len(), 1);
        drop(retry);

        let final_pass = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        assert_eq!(final_pass.evidence_store().list()?.len(), 1);
        Ok(())
    }

    #[test]
    fn full_trigger_queue_reports_unowned_candidate() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            temp.path().join("workspace-a/.echo"),
            store,
        );
        for index in 0..=MAX_PENDING_TRIGGERS {
            integration.queue_trigger(
                EvidenceCandidateDraft {
                    kind: EvidenceKind::ProjectFact,
                    scope: None,
                    content: format!("candidate {index}"),
                    evidence: Vec::new(),
                    memory_source: None,
                    topic: None,
                    action: None,
                    confidence: 0.9,
                },
                None,
            );
        }

        let delivery = integration.trigger_delivery_status();
        assert_eq!(delivery.pending, MAX_PENDING_TRIGGERS);
        assert_eq!(delivery.rejected, 1);
        assert_eq!(delivery.failures, 1);
        assert!(
            delivery
                .last_error
                .is_some_and(|error| error.contains("capacity"))
        );
        Ok(())
    }

    /// An un-injected owner must fail explicitly and must not create any of the
    /// retired evolution files.
    #[test]
    fn un_injected_owner_fails_explicitly_without_creating_files() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace/.echo");
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            root.clone(),
            Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>,
        );
        // A cached manager from the original valid binding cannot grant
        // access after that binding no longer has its required owner.
        let _cached_manager = integration
            .lease_generation()
            .map_err(|error| error.to_string())?
            .layer_manager()
            .map_err(|error| error.to_string())?;
        integration.clear_evolution_store();

        let evidence = integration.evidence_store();
        assert!(!evidence.is_sqlite(), "no owner means no SQLite authority");
        assert_eq!(
            evidence.path(),
            root.as_path(),
            "without an owner the state root is reported, not an inbox file"
        );
        let upsert_error = evidence
            .upsert(EvidenceCandidateDraft {
                kind: EvidenceKind::ProjectFact,
                scope: None,
                content: "un-injected inbox candidate".to_string(),
                evidence: vec![EvidenceRef {
                    source: EvidenceSource::AutoMemory,
                    source_run_id: None,
                    source_role: None,
                    source_turn: None,
                    source_memory_key: None,
                    quote: "no durable owner".to_string(),
                }],
                memory_source: None,
                topic: None,
                action: None,
                confidence: 0.9,
            })
            .err()
            .ok_or_else(|| "un-injected inbox write unexpectedly succeeded".to_string())?;
        assert!(
            upsert_error.contains("EvolutionStore"),
            "error must name the required injection: {upsert_error}"
        );
        assert!(
            evidence.list().is_err(),
            "un-injected read must fail closed"
        );

        let change_error = integration
            .change_log()
            .err()
            .ok_or_else(|| "un-injected change audit unexpectedly succeeded".to_string())?;
        assert!(
            change_error.to_string().contains("EvolutionStore"),
            "audit error must name the required injection: {change_error}"
        );

        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        let manager_error = lease
            .layer_manager()
            .err()
            .ok_or_else(|| "cached manager bypassed the missing owner".to_string())?;
        assert!(
            manager_error.to_string().contains("EvolutionStore"),
            "manager error must name the required injection: {manager_error}"
        );
        let receipt_error = lease
            .background_review_receipt("un-injected-operation")
            .err()
            .ok_or_else(|| "un-injected review receipt unexpectedly resolved".to_string())?;
        assert!(
            receipt_error.contains("EvolutionStore"),
            "receipt error must name the required injection: {receipt_error}"
        );
        assert!(
            !root.join("evolution").exists(),
            "retired evolution directory was created under {root:?}"
        );
        Ok(())
    }

    #[test]
    fn un_injected_layer_manager_preserves_legacy_files_without_sidecars() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace/.echo");
        let evolution = root.join("evolution");
        std::fs::create_dir_all(&evolution).map_err(|error| error.to_string())?;
        let fixtures: [(&str, &[u8]); 2] = [
            ("change-log.jsonl", b"invalid synthetic legacy change log\n"),
            (
                "memory-operations.jsonl",
                b"invalid synthetic legacy operations\n",
            ),
        ];
        for (name, bytes) in &fixtures {
            std::fs::write(evolution.join(name), bytes).map_err(|error| error.to_string())?;
        }
        let integration = ReviewIntegration::new(
            ReviewConfig::default(),
            root,
            Arc::new(echo_agent::memory::InMemoryStore::new()),
        );
        integration.clear_evolution_store();
        let error = integration
            .lease_generation()
            .map_err(|error| error.to_string())?
            .layer_manager()
            .err()
            .ok_or_else(|| "missing owner opened a legacy layer manager".to_string())?;
        assert!(error.to_string().contains("EvolutionStore"));
        for (name, bytes) in &fixtures {
            assert_eq!(
                std::fs::read(evolution.join(name)).map_err(|error| error.to_string())?,
                *bytes,
                "legacy bytes changed for {name}"
            );
        }
        let mut names = std::fs::read_dir(&evolution)
            .map_err(|error| error.to_string())?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        names.sort();
        assert_eq!(
            names,
            vec![
                "change-log.jsonl".to_string(),
                "memory-operations.jsonl".to_string()
            ],
            "missing owner created a retired journal or sidecar"
        );
        Ok(())
    }

    /// The injected SQLite owner replaces the review/evidence JSONL files for
    /// the same integration, and reopening sees the current rows directly.
    #[tokio::test]
    async fn injected_sqlite_owner_replaces_review_and_evidence_files() -> Result<(), String> {
        use echo_agent::evolution::ChangeLog;
        use echo_agent::sqlite::SqliteDatabase;

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let database = SqliteDatabase::open_workspace(
            root.join("state.sqlite"),
            "test-generation",
            "workspace-test",
        )
        .map_err(|error| error.to_string())?;
        let evolution = Arc::new(
            EvolutionStore::new(database, "workspace-test").map_err(|error| error.to_string())?,
        );
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
        let integration = ReviewIntegration::new(ReviewConfig::default(), root.clone(), store)
            .with_evolution_store(evolution.clone());
        let evidence = integration.evidence_store();
        assert!(
            evidence.is_sqlite(),
            "review inbox must use the SQLite owner"
        );
        assert_eq!(
            evidence.path(),
            evolution.physical_path(),
            "review inbox must read the shared database file"
        );
        evidence
            .upsert(EvidenceCandidateDraft {
                kind: EvidenceKind::ProjectFact,
                scope: None,
                content: "sqlite review inbox".to_string(),
                evidence: vec![EvidenceRef {
                    source: EvidenceSource::BackgroundReviewer,
                    source_run_id: Some("run-sql".to_string()),
                    source_role: None,
                    source_turn: None,
                    source_memory_key: None,
                    quote: "durable row".to_string(),
                }],
                memory_source: None,
                topic: None,
                action: None,
                confidence: 0.9,
            })
            .map_err(|error| error.to_string())?;
        let change = echo_agent::evolution::ChangeEntryBuilder::new(
            echo_agent::evolution::EntityType::Rule,
            "learned-rules.md",
            echo_agent::evolution::ChangeType::Promote,
        )
        .reason("sqlite rule promotion")
        .trigger("review")
        .build_with("chg-sql-owner", chrono::Utc::now());
        integration
            .change_log()
            .map_err(|error| error.to_string())?
            .record(change)
            .map_err(|error| error.to_string())?;
        assert_eq!(evolution.change_log().len(), 1);

        // Reopen on the same database: current rows are read directly and no
        // evidence/review JSONL file was created.
        let reopened = ReviewIntegration::new(
            ReviewConfig::default(),
            root.clone(),
            Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>,
        )
        .with_evolution_store(evolution);
        assert_eq!(
            reopened
                .evidence_store()
                .list()
                .map_err(|error| error.to_string())?
                .len(),
            1
        );
        for retired in [
            root.join("evolution").join("evidence-candidates.jsonl"),
            root.join("evolution").join("background-review.jsonl"),
            root.join("evolution").join("change-log.jsonl"),
        ] {
            assert!(!retired.exists(), "retired path was recreated: {retired:?}");
        }
        Ok(())
    }
}
