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
    SkillApprovalArtifact, SkillCandidateDetector, SkillDraftGenerator, SkillMutationAuthority,
};
use echo_agent::memory::Store;
use echo_agent::memory::TypedMemoryStore;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use super::background_review_owner::{
    BackgroundReviewReceipt, ReviewReceiptStore, ReviewRecoveryReceipt, evidence_terminal,
    memory_fingerprint,
};
use super::evidence::{
    EvidenceCandidate, EvidenceCandidateDraft, EvidenceKind, EvidenceRef, EvidenceSource,
    EvidenceStore, capture_memory_conflict, capture_review_outcome,
};
use super::managed_memory::{
    ManagedMemoryAction, ManagedMemoryMutation, ManagedMemoryMutationStatus, ManagedMemoryPage,
    ManagedMemoryRow, RuleEdit, list_managed_rule_conflicts, memory_approval,
    validate_memory_content,
};
#[cfg(test)]
use super::rule_promoter::RulePromotionPhase;
use super::rule_promoter::{RulePromoter, RulePromotionError, RulePromotionReceipt, RuleProposal};
use super::sqlite_ops::EvolutionStore;

#[derive(Default)]
struct RuleProjectionTargets {
    // Runtime/pool owners keep Agents alive. Review tools can point back to
    // this owner, so retaining strong targets here would create ownership
    // cycles and preserve every retired workspace Agent indefinitely.
    primaries: Vec<RuleProjectionTarget<Weak<tokio::sync::RwLock<echo_agent::agent::ReactAgent>>>>,
    pools: Vec<RuleProjectionTarget<Weak<crate::agent_pool::AgentPool>>>,
}

struct RuleProjectionTarget<T> {
    target: T,
    // A bootstrap --project can differ from the workspace's linked project.
    // This is instruction context only; the Review binding still owns the
    // single state directory, Store and durable generation.
    project_root: Option<PathBuf>,
}

impl RuleProjectionTargets {
    fn clear_expired(&mut self) {
        self.primaries
            .retain(|primary| primary.target.strong_count() > 0);
        self.pools.retain(|pool| pool.target.strong_count() > 0);
    }

    fn bind_primary(
        &mut self,
        primary: &crate::agent_handle::AgentHandle,
        project_root: Option<PathBuf>,
    ) {
        self.clear_expired();
        let primary = Arc::downgrade(primary.inner());
        self.primaries
            .retain(|bound| !Weak::ptr_eq(&bound.target, &primary));
        // Preserve the most recently bound primary for the one promotion
        // lifecycle hook, without making it the sole publication target.
        self.primaries.push(RuleProjectionTarget {
            target: primary,
            project_root,
        });
    }

    fn bind_pool(
        &mut self,
        pool: &Arc<crate::agent_pool::AgentPool>,
        project_root: Option<PathBuf>,
    ) {
        self.clear_expired();
        let pool = Arc::downgrade(pool);
        self.pools
            .retain(|bound| !Weak::ptr_eq(&bound.target, &pool));
        self.pools.push(RuleProjectionTarget {
            target: pool,
            project_root,
        });
    }

    fn live_targets(
        &mut self,
    ) -> (
        Vec<RuleProjectionTarget<crate::agent_handle::AgentHandle>>,
        Vec<RuleProjectionTarget<Arc<crate::agent_pool::AgentPool>>>,
    ) {
        self.clear_expired();
        (
            self.primaries
                .iter()
                .filter_map(|bound| {
                    bound.target.upgrade().map(|target| RuleProjectionTarget {
                        target: crate::agent_handle::AgentHandle::from_arc(target),
                        project_root: bound.project_root.clone(),
                    })
                })
                .collect(),
            self.pools
                .iter()
                .filter_map(|bound| {
                    bound.target.upgrade().map(|target| RuleProjectionTarget {
                        target,
                        project_root: bound.project_root.clone(),
                    })
                })
                .collect(),
        )
    }
}

struct HotMemoryProjectionControl {
    gate: Arc<tokio::sync::Mutex<()>>,
    repair: tokio::sync::Mutex<HotMemoryProjectionRepair>,
    snapshot: RwLock<Option<crate::unified_memory::HotMemoryProjectionSnapshot>>,
    targets: Arc<RwLock<RuleProjectionTargets>>,
    source: Arc<crate::unified_memory::HotMemoryProjectionSource>,
    active_generation: AtomicU64,
    settled_dirty_epoch: AtomicU64,
    #[cfg(test)]
    projection_reads: AtomicU64,
}

struct HotMemoryProjectionRepair {
    accepting: bool,
    task: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleProjectionFault {
    Primary,
    Pool,
}

#[derive(Clone)]
struct ReviewBinding {
    authority_scope: String,
    workspace_generation: String,
    echo_agent_dir: PathBuf,
    /// Optional linked repository root. Its `AGENTS.md` chain and
    /// `.echo/skills/` are project-owned inputs, distinct from EKO state.
    project_root: Option<PathBuf>,
    store: Arc<dyn Store>,
    generation: u64,
    layer_manager: Arc<Mutex<Option<Arc<MemoryLayerManager>>>>,
    projection_observer: Arc<MemoryProjectionObserver>,
    /// Shared SQLite evolution owner.
    ///
    /// `None` means no owner was injected: receipts, inboxes, change audits and
    /// memory layer managers fail explicitly without opening file backends.
    /// Echo production injects the owner in
    /// [`ReviewIntegration::with_evolution_store`].
    evolution: Option<Arc<EvolutionStore>>,
}

impl ReviewBinding {
    fn curator(&self) -> Curator {
        match &self.evolution {
            Some(store) => curator_with_database(store.database(), store.scope_id()),
            None => failed_curator("curator requires an injected EvolutionStore".into()),
        }
    }

    /// Shared mutation-operation owner of this binding.
    fn operations(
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
    fn evidence_store(&self) -> EvidenceStore {
        match &self.evolution {
            Some(store) => EvidenceStore::with_sqlite(Arc::clone(store), &self.echo_agent_dir),
            None => EvidenceStore::unwired(&self.echo_agent_dir),
        }
    }

    /// Background review receipt owner pinned to this binding.
    fn receipt_store(&self) -> Result<ReviewReceiptStore, String> {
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
    fn change_log(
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

struct MemoryProjectionObserver {
    revision: AtomicU64,
    downstream: Arc<RwLock<Option<Arc<dyn EvolutionObserver>>>>,
    projection_gate: Arc<tokio::sync::Mutex<()>>,
}

impl MemoryProjectionObserver {
    fn new(
        downstream: Arc<RwLock<Option<Arc<dyn EvolutionObserver>>>>,
        projection_gate: Arc<tokio::sync::Mutex<()>>,
    ) -> Self {
        Self {
            revision: AtomicU64::new(0),
            downstream,
            projection_gate,
        }
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn mark_dirty(&self) {
        let _ = self
            .revision
            .try_update(Ordering::AcqRel, Ordering::Acquire, |revision| {
                revision.checked_add(1)
            });
    }

    fn downstream(&self) -> Option<Arc<dyn EvolutionObserver>> {
        self.downstream
            .read()
            .map(|observer| observer.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }
}

impl EvolutionObserver for MemoryProjectionObserver {
    fn on_memory_write<'a>(
        &'a self,
        key: &'a str,
        source: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(observer) = self.downstream() {
                observer.on_memory_write(key, source).await;
            }
        })
    }

    fn on_memory_layer_change<'a>(
        &'a self,
        key: &'a str,
        from_layer: &'a str,
        to_layer: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            if from_layer == "hot" || to_layer == "hot" {
                let _gate = self.projection_gate.lock().await;
                self.mark_dirty();
            }
            if let Some(observer) = self.downstream() {
                observer
                    .on_memory_layer_change(key, from_layer, to_layer)
                    .await;
            }
        })
    }

    fn on_skill_candidate_detected<'a>(
        &'a self,
        skill_name: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(observer) = self.downstream() {
                observer.on_skill_candidate_detected(skill_name).await;
            }
        })
    }

    fn on_skill_health_check<'a>(
        &'a self,
        skill_name: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(observer) = self.downstream() {
                observer.on_skill_health_check(skill_name).await;
            }
        })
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

struct ReviewBindingControl {
    state: Mutex<ReviewBindingState>,
    background_review_admission: tokio::sync::Mutex<()>,
    background_reviews: Mutex<BackgroundReviewRegistry>,
}

struct BackgroundReviewRegistry {
    accepting: bool,
    tasks: Vec<OwnedBackgroundReview>,
}

struct OwnedBackgroundReview {
    identity: echo_agent::evolution::ReviewIdentity,
    abort_handle: tokio::task::AbortHandle,
    release: echo_agent::agent::CancellationToken,
    supervisor: tokio::task::JoinHandle<Result<(), String>>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryProjectionSettlementStatus {
    Settled,
    Degraded,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MemoryProjectionSettlementReceipt {
    pub authority_scope: String,
    pub workspace_generation: String,
    pub revision: String,
    pub changed: bool,
    pub status: MemoryProjectionSettlementStatus,
    pub primary_bound: bool,
    pub pool_bound: bool,
    pub future_bound: bool,
    pub pending_revision: Option<String>,
    pub error: Option<String>,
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
    receipt: Arc<ReviewGenerationReceipt>,
}

pub(crate) struct MemoryBackupGuard {
    _memory: tokio::sync::OwnedMutexGuard<()>,
    _rule: tokio::sync::OwnedMutexGuard<()>,
    _lease: ReviewGenerationLease,
}

struct ReviewGenerationReceipt {
    control: Arc<ReviewBindingControl>,
    binding: ReviewBinding,
    projection_observer: Arc<MemoryProjectionObserver>,
    hot_memory_projection: Arc<HotMemoryProjectionControl>,
}

impl ReviewGenerationLease {
    pub fn layer_manager(&self) -> echo_agent::error::Result<Arc<MemoryLayerManager>> {
        layer_manager_for_binding(&self.receipt.binding, &self.receipt.projection_observer)
    }

    /// Evidence inbox pinned to the same workspace as this pass.
    pub fn evidence_store(&self) -> EvidenceStore {
        self.receipt.binding.evidence_store()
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

    fn receipt_store(&self) -> Result<ReviewReceiptStore, String> {
        self.receipt.binding.receipt_store()
    }

    pub fn skill_mutation_authority(
        &self,
    ) -> echo_agent::error::Result<Arc<SkillMutationAuthority>> {
        let change_log = self.receipt.binding.change_log()?;
        let operations = self.receipt.binding.operations()?;
        Ok(Arc::new(SkillMutationAuthority::open_with_operations(
            self.receipt.binding.curator(),
            change_log,
            operations,
        )?))
    }

    pub async fn generate_skill_draft(
        &self,
        name: &str,
        approver: &str,
    ) -> Result<echo_agent::evolution::DraftResult, String> {
        let typed_store = TypedMemoryStore::new(self.memory_store());
        let entry = typed_store
            .get_typed(echo_agent::evolution::candidate::CANDIDATE_NAMESPACE, name)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("Skill candidate '{name}' not found"))?;
        let candidate: echo_agent::evolution::SkillCandidate =
            serde_json::from_str(&entry.content).map_err(|error| error.to_string())?;
        if candidate.name != name {
            return Err("Skill candidate name does not match its store key".to_string());
        }
        let authority = self
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        let generator = SkillDraftGenerator::new(self.echo_agent_dir().to_path_buf(), authority);
        let preview = generator
            .preview_generate_from_candidate(&candidate, uuid::Uuid::new_v4().to_string())
            .await
            .map_err(|error| error.to_string())?;
        let approval = SkillApprovalArtifact::new(
            uuid::Uuid::new_v4().to_string(),
            &preview.preview.operation_digest,
            approver,
            chrono::Utc::now(),
        );
        generator
            .generate_from_preview(preview, approval)
            .await
            .map_err(|error| error.to_string())
    }

    async fn apply_skill_state(
        authority: &SkillMutationAuthority,
        name: &str,
        kind: echo_agent::evolution::SkillMutationKind,
        reason: &str,
        approver: &str,
        before: echo_agent::evolution::CuratorState,
        after: echo_agent::evolution::CuratorState,
    ) -> Result<(), String> {
        let request = echo_agent::evolution::SkillMutationRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            entity_key: name.to_string(),
            kind,
            reason: reason.to_string(),
            files: Vec::new(),
            curator_before: before,
            curator_after: after,
            rollback_of: None,
        };
        let preview = authority
            .preview(&request)
            .map_err(|error| error.to_string())?;
        let approval = SkillApprovalArtifact::new(
            uuid::Uuid::new_v4().to_string(),
            preview.operation_digest,
            approver,
            chrono::Utc::now(),
        );
        match authority
            .apply(request, approval)
            .await
            .map_err(|error| error.to_string())?
        {
            echo_agent::evolution::SkillMutationOutcome::Applied(_)
            | echo_agent::evolution::SkillMutationOutcome::AlreadyApplied(_) => Ok(()),
            outcome => Err(format!("Skill mutation did not settle: {outcome:?}")),
        }
    }

    pub async fn set_skill_pinned(
        &self,
        name: &str,
        pinned: bool,
        approver: &str,
    ) -> Result<(), String> {
        let authority = self
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        let before = authority
            .curator()
            .load_state()
            .map_err(|error| error.to_string())?;
        let mut after = before.clone();
        let meta = after
            .skills
            .get_mut(name)
            .ok_or_else(|| format!("Skill '{name}' was not found"))?;
        if meta.pinned == pinned {
            return Ok(());
        }
        meta.pinned = pinned;
        meta.last_modified_at = chrono::Utc::now();
        Self::apply_skill_state(
            &authority,
            name,
            echo_agent::evolution::SkillMutationKind::Touch,
            if pinned { "pin Skill" } else { "unpin Skill" },
            approver,
            before,
            after,
        )
        .await
    }

    pub async fn register_user_skill(
        &self,
        name: &str,
        path: &std::path::Path,
        approver: &str,
    ) -> Result<(), String> {
        if name.trim().is_empty()
            || std::path::Path::new(name)
                .file_name()
                .is_none_or(|component| component != std::ffi::OsStr::new(name))
        {
            return Err("Skill name must be one non-empty path component".to_string());
        }
        if !path.is_file() {
            return Err(format!("Skill file does not exist: {}", path.display()));
        }
        let canonical_path = echo_agent::evolution::SkillFileMutation::canonical_path(path)
            .map_err(|error| error.to_string())?;
        let expected = echo_agent::evolution::SkillFileMutation::canonical_path(
            self.echo_agent_dir()
                .join("skills")
                .join(name)
                .join("SKILL.md"),
        )
        .map_err(|error| error.to_string())?;
        if canonical_path != expected {
            return Err("Skill path does not match the selected workspace and name".to_string());
        }
        let authority = self
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        let before = authority
            .curator()
            .load_state()
            .map_err(|error| error.to_string())?;
        let mut after = before.clone();
        let now = chrono::Utc::now();
        if let Some(meta) = after.skills.get_mut(name) {
            meta.last_used_at = now;
            meta.path = Some(canonical_path);
            meta.last_modified_at = now;
        } else {
            after.skills.insert(
                name.to_string(),
                echo_agent::evolution::SkillMeta {
                    name: name.to_string(),
                    path: Some(canonical_path),
                    lifecycle: echo_agent::evolution::SkillLifecycle::Active,
                    created_at: now,
                    last_used_at: now,
                    last_modified_at: now,
                    pinned: false,
                    agent_created: false,
                    superseded_by: None,
                },
            );
        }
        Self::apply_skill_state(
            &authority,
            name,
            echo_agent::evolution::SkillMutationKind::Promote,
            "register user Skill",
            approver,
            before,
            after,
        )
        .await
    }

    pub async fn run_skill_transitions(
        &self,
        approver: &str,
    ) -> Result<
        Vec<(
            String,
            echo_agent::evolution::SkillLifecycle,
            echo_agent::evolution::SkillLifecycle,
        )>,
        String,
    > {
        use echo_agent::evolution::SkillLifecycle;

        let authority = self
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        let state = authority
            .curator()
            .load_state()
            .map_err(|error| error.to_string())?;
        let config = echo_agent::evolution::CuratorConfig::default();
        if !config.enabled {
            return Ok(Vec::new());
        }
        let now = chrono::Utc::now();
        let mut planned = Vec::new();
        for meta in state.skills.values() {
            if meta.pinned || !meta.agent_created {
                continue;
            }
            let idle_days = (now - meta.last_used_at).num_days().max(0) as u64;
            let next = match meta.lifecycle {
                SkillLifecycle::Active if idle_days >= config.stale_days => {
                    Some(SkillLifecycle::Stale)
                }
                SkillLifecycle::Stale if idle_days >= config.deprecate_days => {
                    Some(SkillLifecycle::Deprecated)
                }
                SkillLifecycle::Deprecated if idle_days >= config.archive_days => {
                    Some(SkillLifecycle::Archived)
                }
                _ => None,
            };
            if let Some(next) = next {
                planned.push((meta.name.clone(), meta.lifecycle, next));
            }
        }
        planned.sort_by(|left, right| left.0.cmp(&right.0));
        for (name, _, next) in &planned {
            let before = authority
                .curator()
                .load_state()
                .map_err(|error| error.to_string())?;
            let mut after = before.clone();
            let meta = after
                .skills
                .get_mut(name)
                .ok_or_else(|| format!("Skill '{name}' disappeared during maintenance"))?;
            meta.lifecycle = *next;
            meta.last_modified_at = now;
            Self::apply_skill_state(
                &authority,
                name,
                echo_agent::evolution::SkillMutationKind::Deprecate,
                "run Skill inactivity transition",
                approver,
                before,
                after,
            )
            .await?;
        }
        Ok(planned)
    }

    pub async fn recover_background_reviews(&self) -> Result<Vec<ReviewRecoveryReceipt>, String> {
        let store = self.receipt_store()?;
        let layer_manager = self.layer_manager().map_err(|error| error.to_string())?;
        store
            .recover(
                &layer_manager,
                &self.evidence_store(),
                &self.receipt.binding.authority_scope,
                &self.receipt.binding.workspace_generation,
            )
            .await
    }

    pub fn background_review_receipt(
        &self,
        operation_id: &str,
    ) -> Result<Option<BackgroundReviewReceipt>, String> {
        self.receipt_store()?.receipt(operation_id)
    }

    pub async fn settle_hot_memory_projection(&self) -> MemoryProjectionSettlementReceipt {
        let receipt = settle_hot_memory_projection_for_binding(
            &self.receipt.binding,
            &self.receipt.hot_memory_projection,
        )
        .await;
        if receipt.status == MemoryProjectionSettlementStatus::Degraded {
            self.schedule_hot_memory_projection_repair().await;
        }
        receipt
    }

    async fn schedule_hot_memory_projection_repair(&self) {
        let mut repair = self.receipt.hot_memory_projection.repair.lock().await;
        if !repair.accepting {
            return;
        }
        if let Some(existing) = repair.task.take() {
            if !existing.is_finished() {
                repair.task = Some(existing);
                return;
            }
            if let Err(error) = existing.await {
                tracing::error!(%error, "hot-memory projection repair task failed to join");
            }
        }
        let binding = self.receipt.binding.clone();
        let control = self.receipt.hot_memory_projection.clone();
        repair.task = Some(tokio::spawn(async move {
            let mut last_receipt = None;
            for delay_ms in [25_u64, 50, 100] {
                if control.active_generation.load(Ordering::Acquire) != binding.generation {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                let receipt = settle_hot_memory_projection_for_binding(&binding, &control).await;
                if receipt.status == MemoryProjectionSettlementStatus::Settled {
                    return;
                }
                last_receipt = Some(receipt);
            }
            if let Some(receipt) = last_receipt {
                tracing::warn!(
                    authority_scope = %receipt.authority_scope,
                    workspace_generation = %receipt.workspace_generation,
                    revision = %receipt.revision,
                    pending_revision = ?receipt.pending_revision,
                    error = ?receipt.error,
                    "bounded hot-memory projection repair remains degraded"
                );
            }
        }));
    }

    /// Admit a lazy framework review before its first poll and retain its
    /// generation through durable outcome and evidence settlement.
    pub async fn track_background_review(
        self,
        handle: echo_agent::evolution::BackgroundReviewHandle,
    ) -> Result<BackgroundReviewPass, String> {
        let identity = handle.identity().clone();
        self.track_review_operation(identity, handle).await
    }

    async fn track_review_operation<F>(
        self,
        identity: echo_agent::evolution::ReviewIdentity,
        handle: F,
    ) -> Result<BackgroundReviewPass, String>
    where
        F: std::future::Future<Output = echo_agent::evolution::ReviewOutcome> + Send + 'static,
    {
        let operation_id = uuid::Uuid::new_v4().to_string();
        let admission_control = self.receipt.control.clone();
        let _admission_gate = admission_control.background_review_admission.lock().await;
        let receipt_store = self.receipt_store()?;
        if let Some(pending_operation_id) = receipt_store.pending_for_identity(&identity)? {
            return Err(format!(
                "background review for run '{}' has unsettled operation {pending_operation_id}",
                identity.run_id
            ));
        }
        let layer_manager = self.layer_manager().map_err(|error| error.to_string())?;
        let memory_before = memory_fingerprint(&layer_manager, &identity.persistence_key).await?;
        let evidence_store = self.evidence_store();
        let control = self.receipt.control.clone();
        let admission = {
            let mut registry = control
                .background_reviews
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !registry.accepting {
                Err("background review admission is closed".to_string())
            } else {
                if registry
                    .tasks
                    .iter()
                    .any(|task| !task.supervisor.is_finished() && task.identity == identity)
                {
                    return Err(format!(
                        "background review for run '{}' is already active",
                        identity.run_id
                    ));
                }
                receipt_store.admit(
                    operation_id.clone(),
                    identity.clone(),
                    &self.receipt.binding.authority_scope,
                    &self.receipt.binding.workspace_generation,
                    memory_before.clone(),
                )?;
                let (completed, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut registry.tasks)
                    .into_iter()
                    .partition(|task| task.supervisor.is_finished());
                registry.tasks = pending;
                let child = tokio::spawn(handle);
                let abort_handle = child.abort_handle();
                let (outcome_sender, outcome_receiver) = tokio::sync::oneshot::channel();
                let release = echo_agent::agent::CancellationToken::new();
                let supervisor_release = release.clone();
                let supervisor_identity = identity.clone();
                let supervisor_memory_before = memory_before.clone();
                let supervisor_operation_id = operation_id.clone();
                let supervisor = tokio::spawn(async move {
                    let (settlement, owner_error) = match child.await {
                        Ok(outcome) => {
                            let result = (|| {
                                if outcome.run_id != supervisor_identity.run_id {
                                    return Err(
                                        "review outcome run ID differs from admission".to_string()
                                    );
                                }
                                receipt_store
                                    .record_outcome(&supervisor_operation_id, outcome.clone())?;
                                let evidence_candidate =
                                    capture_review_outcome(&evidence_store, &outcome)?;
                                receipt_store.settle(
                                    &supervisor_operation_id,
                                    evidence_terminal(&evidence_candidate),
                                )?;
                                Ok(BackgroundReviewSettlement {
                                    operation_id: supervisor_operation_id.clone(),
                                    outcome,
                                    evidence_candidate,
                                })
                            })();
                            let error = result.as_ref().err().cloned();
                            (result, error)
                        }
                        Err(error) => {
                            let was_cancelled = error.is_cancelled();
                            let message = format!("Background review task failed to join: {error}");
                            let owner_error = receipt_store
                                .settle_interrupted(
                                    &supervisor_operation_id,
                                    &supervisor_identity,
                                    supervisor_memory_before.as_deref(),
                                    &layer_manager,
                                    message.clone(),
                                )
                                .await
                                .err()
                                .or_else(|| (!was_cancelled).then(|| message.clone()));
                            (Err(message), owner_error)
                        }
                    };
                    if let Some(error) = owner_error.as_ref() {
                        tracing::error!(%error, "integration-owned background review settlement failed");
                    }
                    let _delivered = outcome_sender.send(settlement);
                    supervisor_release.cancelled().await;
                    drop(self);
                    match owner_error {
                        Some(error) => Err(error),
                        None => Ok(()),
                    }
                });
                registry.tasks.push(OwnedBackgroundReview {
                    identity: identity.clone(),
                    abort_handle: abort_handle.clone(),
                    release: release.clone(),
                    supervisor,
                });
                Ok((completed, outcome_receiver, abort_handle, release))
            }
        };
        let (completed, outcome_receiver, abort_handle, release) = match admission {
            Ok(accepted) => accepted,
            Err(error) => return Err(error),
        };
        // Finished supervisors logged their own settlement errors. Removing
        // their handles keeps the registry bounded; no await is allowed after
        // admitting the new child and before returning its observer pass.
        drop(completed);
        Ok(BackgroundReviewPass {
            operation_id,
            outcome: Some(outcome_receiver),
            abort_handle,
            release,
            settled: false,
        })
    }

    /// Workspace-local `.echo` root pinned by this generation.
    pub fn echo_agent_dir(&self) -> &std::path::Path {
        &self.receipt.binding.echo_agent_dir
    }
}

fn layer_manager_for_binding(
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

/// Skill mutation authority on the shared workspace/user database owner.
///
/// The audit destination identity is `(physical database path, business scope)`,
/// so a later authority opened on the same database and scope reuses the exact
/// same audit authority marker instead of binding a second one.
#[cfg(test)]
pub(crate) fn skill_mutation_authority_with_database(
    database: &echo_agent::sqlite::SqliteDatabase,
    _echo_agent_dir: &std::path::Path,
) -> echo_agent::error::Result<Arc<SkillMutationAuthority>> {
    let scope = crate::state::business_schema::business_scope_id(database);
    let store = crate::evolution::sqlite_ops::EvolutionStore::new(database.clone(), scope.clone())
        .map_err(|error| echo_agent::error::ReactError::Other(error.to_string()))?;
    let change_log: Arc<dyn echo_agent::evolution::ChangeLog> = Arc::new(
        echo_agent::evolution::SqliteChangeLog::new(database.clone(), scope)?,
    );
    Ok(Arc::new(SkillMutationAuthority::open_with_operations(
        curator_with_database(
            database,
            &crate::state::business_schema::business_scope_id(database),
        ),
        change_log,
        store.operations_arc(),
    )?))
}

fn projection_target_bindings(control: &HotMemoryProjectionControl) -> (bool, bool, bool) {
    let (primaries, pools) = control
        .targets
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .live_targets();
    let pool_bound = !pools.is_empty();
    (!primaries.is_empty(), pool_bound, pool_bound)
}

async fn settle_hot_memory_projection_for_binding(
    binding: &ReviewBinding,
    control: &HotMemoryProjectionControl,
) -> MemoryProjectionSettlementReceipt {
    let _gate = control.gate.lock().await;
    let dirty_epoch = binding.projection_observer.revision();
    let previous = control
        .snapshot
        .read()
        .map(|snapshot| snapshot.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
    let previous_revision = previous
        .as_ref()
        .map(|snapshot| snapshot.revision().to_string())
        .unwrap_or_else(|| "unpublished".to_string());
    let degraded = |error: String,
                    pending_revision: Option<String>,
                    changed: bool|
     -> MemoryProjectionSettlementReceipt {
        let (primary_bound, pool_bound, future_bound) = projection_target_bindings(control);
        MemoryProjectionSettlementReceipt {
            authority_scope: binding.authority_scope.clone(),
            workspace_generation: binding.workspace_generation.clone(),
            revision: previous_revision.clone(),
            changed,
            status: MemoryProjectionSettlementStatus::Degraded,
            primary_bound,
            pool_bound,
            future_bound,
            pending_revision,
            error: Some(error),
        }
    };
    if control.active_generation.load(Ordering::Acquire) != binding.generation {
        return degraded(
            "stale memory generation cannot publish projection".to_string(),
            Some(format!("dirty:{dirty_epoch}")),
            false,
        );
    }
    if previous.is_some() && control.settled_dirty_epoch.load(Ordering::Acquire) == dirty_epoch {
        let (primary_bound, pool_bound, future_bound) = projection_target_bindings(control);
        return MemoryProjectionSettlementReceipt {
            authority_scope: binding.authority_scope.clone(),
            workspace_generation: binding.workspace_generation.clone(),
            revision: previous_revision,
            changed: false,
            status: MemoryProjectionSettlementStatus::Settled,
            primary_bound,
            pool_bound,
            future_bound,
            pending_revision: None,
            error: None,
        };
    }
    if let Err(error) = layer_manager_for_binding(binding, &binding.projection_observer) {
        return degraded(
            format!("memory layer manager unavailable: {error}"),
            Some(format!("dirty:{dirty_epoch}")),
            false,
        );
    }
    #[cfg(test)]
    control.projection_reads.fetch_add(1, Ordering::AcqRel);
    let snapshot = match crate::unified_memory::load_hot_memory_projection_snapshot(
        binding.echo_agent_dir.clone(),
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return degraded(error, Some(format!("dirty:{dirty_epoch}")), false);
        }
    };
    let changed = previous
        .as_ref()
        .is_none_or(|previous| !previous.same_content(&snapshot));
    if control.active_generation.load(Ordering::Acquire) != binding.generation {
        return degraded(
            "memory generation retired during projection read".to_string(),
            Some(snapshot.revision().to_string()),
            changed,
        );
    }
    let latest_dirty_epoch = binding.projection_observer.revision();
    if latest_dirty_epoch != dirty_epoch {
        return degraded(
            "hot memory changed during projection read".to_string(),
            Some(format!("dirty:{latest_dirty_epoch}")),
            false,
        );
    }
    let (primary_bound, pool_bound, future_bound) = projection_target_bindings(control);
    if !primary_bound {
        return degraded(
            "primary hot-memory projection target is not bound".to_string(),
            Some(snapshot.revision().to_string()),
            changed,
        );
    }
    let revision = snapshot.revision().to_string();
    control.source.publish(snapshot.clone());
    let final_dirty_epoch = binding.projection_observer.revision();
    if control.active_generation.load(Ordering::Acquire) != binding.generation
        || final_dirty_epoch != dirty_epoch
    {
        return degraded(
            "hot-memory projection changed before settlement commit".to_string(),
            Some(format!("dirty:{final_dirty_epoch}")),
            false,
        );
    }
    *control
        .snapshot
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
    control
        .settled_dirty_epoch
        .store(dirty_epoch, Ordering::Release);
    MemoryProjectionSettlementReceipt {
        authority_scope: binding.authority_scope.clone(),
        workspace_generation: binding.workspace_generation.clone(),
        revision,
        changed,
        status: MemoryProjectionSettlementStatus::Settled,
        primary_bound: true,
        pool_bound,
        future_bound,
        pending_revision: None,
        error: None,
    }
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

/// Completed application settlement for one framework background review.
pub struct BackgroundReviewSettlement {
    pub operation_id: String,
    pub outcome: echo_agent::evolution::ReviewOutcome,
    pub evidence_candidate: Option<EvidenceCandidate>,
}

/// Observes one integration-owned background review settlement. A dropped
/// caller aborts the framework task; the registry still awaits the owner that
/// retains the generation through evidence persistence.
#[must_use]
pub struct BackgroundReviewPass {
    operation_id: String,
    outcome: Option<tokio::sync::oneshot::Receiver<Result<BackgroundReviewSettlement, String>>>,
    abort_handle: tokio::task::AbortHandle,
    release: echo_agent::agent::CancellationToken,
    settled: bool,
}

impl BackgroundReviewPass {
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    pub async fn settle(&mut self) -> Result<BackgroundReviewSettlement, String> {
        let outcome = self
            .outcome
            .take()
            .ok_or_else(|| "background review pass was already settled".to_string())?;
        let settlement = outcome
            .await
            .map_err(|_| "background review supervisor dropped its outcome".to_string())?;
        self.settled = true;
        self.release.cancel();
        settlement
    }
}

impl Drop for BackgroundReviewPass {
    fn drop(&mut self) {
        if !self.settled {
            self.abort_handle.abort();
        }
        self.release.cancel();
    }
}

async fn await_owned_background_reviews(tasks: Vec<OwnedBackgroundReview>) -> Option<String> {
    let mut first_error = None;
    for task in tasks {
        let error = match task.supervisor.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(error) => Some(format!(
                "background review supervisor failed to join: {error}"
            )),
        };
        if let Some(error) = error {
            tracing::error!(%error, "owned background review settlement failed");
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    first_error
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
    project_file_system: Option<Arc<dyn echo_agent::tools::filesystem::FileSystem>>,
    /// Single authority for workspace directory, Store and generation. The
    /// pair must never be read or published through independent locks.
    binding: Arc<ReviewBindingControl>,
    /// One observer shared by the generation-bound layer manager. It marks the
    /// latest hot-memory revision dirty and forwards framework hook events.
    forwarding_evolution_observer: Arc<RwLock<Option<Arc<dyn EvolutionObserver>>>>,
    /// Serializes promotion recovery, publication, and projection settlement.
    promotion_gate: Arc<tokio::sync::Mutex<()>>,
    /// Every live primary/pool sharing this binding belongs to one target set.
    /// Workspace host reuse adds targets rather than replacing bootstrap ones.
    rule_projection_targets: Arc<RwLock<RuleProjectionTargets>>,
    /// Canonical binding snapshot acknowledged after publishing every target's
    /// project context. Instruction files remain the content authority; this
    /// is only a runtime publication receipt, not a second rule authority.
    rule_projection_snapshot: RwLock<Option<crate::unified_memory::InstructionProjectionSnapshot>>,
    hot_memory_projection: Arc<HotMemoryProjectionControl>,
    #[cfg(test)]
    rule_projection_fault: Mutex<Option<RuleProjectionFault>>,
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
        if matches!(status, Applied | AlreadyConfirmed | Deleted) {
            self.publish_managed_hot_memory(&lease).await?;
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
        Ok(ManagedMemoryMutation {
            status,
            entry,
            message,
        })
    }

    async fn publish_managed_hot_memory(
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

    async fn settle_managed_rule_edit(
        &self,
        lease: &ReviewGenerationLease,
        record: &echo_agent::evolution::MutationOperationRecord,
    ) -> anyhow::Result<ManagedMemoryMutationStatus> {
        use echo_agent::evolution::MutationPhase;
        let operations = lease.receipt.binding.operations()?;
        let record = operations
            .record(&record.operation_id)?
            .ok_or_else(|| anyhow::anyhow!("learned-rule edit no longer exists"))?;
        let edit = RuleEdit::from_record(&record)?;
        let manager = lease.layer_manager()?;
        let audit = self.rule_promotion_change_log(lease)?;
        manager.reconcile_pending().await?;
        let status = edit
            .settle_effects(
                &record,
                operations.as_ref(),
                &manager,
                &lease.echo_agent_dir().join("learned-rules.md"),
                audit.as_ref(),
            )
            .await?;
        if status != ManagedMemoryMutationStatus::Conflict
            && record.phase != MutationPhase::Committed
        {
            let snapshot = self.current_or_load_rule_projection(lease)?;
            self.publish_rule_projection(snapshot).await?;
            self.publish_managed_hot_memory(lease).await?;
            anyhow::ensure!(
                operations.advance_phase(
                    &record.operation_id,
                    MutationPhase::EffectsApplied,
                    MutationPhase::Committed
                )?,
                "learned-rule edit phase changed"
            );
        }
        Ok(status)
    }

    async fn settle_managed_rule_edits(&self, lease: &ReviewGenerationLease) -> anyhow::Result<()> {
        let operations = lease.receipt.binding.operations()?;
        for record in operations.incomplete(super::rule_promoter::RULE_EDIT_KIND)? {
            self.settle_managed_rule_edit(lease, &record).await?;
        }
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

    fn load_project_projection(
        &self,
        project_root: Option<&std::path::Path>,
        state_dir: Option<&std::path::Path>,
    ) -> Result<crate::unified_memory::InstructionProjectionSnapshot, String> {
        let Some(files) = self.project_file_system.as_ref() else {
            return crate::unified_memory::load_instruction_projection_strict_with_state(
                project_root,
                state_dir,
            )
            .map_err(|error| error.to_string());
        };
        // Review's existing projection pipeline is synchronous. A joined
        // bridge lets its original loader use synchronous remote I/O without
        // entering Tokio on a runtime thread or publishing a partial snapshot.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    crate::unified_memory::load_instruction_projection_with_file_system(
                        project_root,
                        state_dir,
                        files.as_ref(),
                    )
                })
                .join()
        })
        .map_err(|_| "project rule projection bridge failed".to_string())?
        .map_err(|error| error.to_string())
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

    pub fn bind_rule_projection_primary(&self, primary: crate::agent_handle::AgentHandle) {
        self.bind_rule_projection_primary_for_project(
            primary,
            self.binding_snapshot().project_root,
        );
    }

    pub(crate) fn bind_rule_projection_primary_for_project(
        &self,
        primary: crate::agent_handle::AgentHandle,
        project_root: Option<PathBuf>,
    ) {
        self.rule_projection_targets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .bind_primary(&primary, project_root);
    }

    pub async fn bind_rule_projection_pool(
        &self,
        pool: &Arc<crate::agent_pool::AgentPool>,
    ) -> Result<(), RulePromotionError> {
        self.bind_rule_projection_pool_for_project(pool, self.binding_snapshot().project_root)
            .await
    }

    pub(crate) async fn bind_rule_projection_pool_for_project(
        &self,
        pool: &Arc<crate::agent_pool::AgentPool>,
        project_root: Option<PathBuf>,
    ) -> Result<(), RulePromotionError> {
        let _gate = self.promotion_gate.lock().await;
        self.rule_projection_targets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .bind_pool(pool, project_root);
        let lease = self
            .lease_generation()
            .map_err(|error| RulePromotionError::Projection(error.to_string()))?;
        let snapshot = self.current_or_load_rule_projection(&lease)?;
        self.publish_rule_projection(snapshot).await
    }

    /// Reconcile prepared rule promotions for the bootstrap binding before any
    /// review or promotion admission is published.
    pub async fn initialize_rule_promotions(&self) -> Result<(), RulePromotionError> {
        let _gate = self.promotion_gate.lock().await;
        let lease = self
            .lease_generation()
            .map_err(|error| RulePromotionError::Projection(error.to_string()))?;
        let pending = self.reconcile_rule_promotions_for_lease(&lease).await?;
        self.settle_managed_rule_edits(&lease)
            .await
            .map_err(|error| RulePromotionError::Projection(error.to_string()))?;
        if !pending.is_empty() || self.has_rule_projection_primary() {
            let snapshot = self.current_or_load_rule_projection(&lease)?;
            self.publish_rule_projection(snapshot).await?;
            self.commit_rule_projection_receipts(&lease, &pending)
                .await?;
        }
        Ok(())
    }

    pub async fn scan_rule_proposals(&self) -> Result<Vec<RuleProposal>, RulePromotionError> {
        let _gate = self.promotion_gate.lock().await;
        let lease = self
            .lease_generation()
            .map_err(|error| RulePromotionError::Projection(error.to_string()))?;
        let pending = self.reconcile_rule_promotions_for_lease(&lease).await?;
        self.settle_managed_rule_edits(&lease)
            .await
            .map_err(|error| RulePromotionError::Projection(error.to_string()))?;
        let snapshot = self.current_or_load_rule_projection(&lease)?;
        self.publish_rule_projection(snapshot).await?;
        self.commit_rule_projection_receipts(&lease, &pending)
            .await?;
        Ok(RulePromoter::new(lease.memory_store())
            .with_rules_path(lease.echo_agent_dir().join("learned-rules.md"))
            .scan_for_proposals()
            .await)
    }

    pub async fn promote_rule(
        &self,
        proposal: &RuleProposal,
    ) -> Result<RulePromotionReceipt, RulePromotionError> {
        let _gate = self.promotion_gate.lock().await;
        let lease = self
            .lease_generation()
            .map_err(|error| RulePromotionError::Projection(error.to_string()))?;
        self.preflight_rule_projection(&lease)?;
        self.settle_managed_rule_edits(&lease)
            .await
            .map_err(|error| RulePromotionError::Projection(error.to_string()))?;
        let promoter = RulePromoter::new(lease.memory_store())
            .with_rules_path(lease.echo_agent_dir().join("learned-rules.md"))
            .with_promotion_operations(
                lease
                    .receipt
                    .binding
                    .operations()
                    .map_err(|e| RulePromotionError::Memory(e.to_string()))?,
            );
        let change_log = self.rule_promotion_change_log(&lease)?;
        let recovered = promoter.reconcile_pending(&change_log).await?;
        if !recovered.is_empty() {
            let recovered_snapshot = self.current_or_load_rule_projection(&lease)?;
            self.publish_rule_projection(recovered_snapshot).await?;
            self.commit_rule_projection_receipts(&lease, &recovered)
                .await?;
        }
        let effects = promoter.promote_rule(proposal, &change_log).await?;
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
        self.publish_rule_projection(snapshot).await?;
        let receipt = promoter.commit_projection(&effects).await?;
        super::fire_evolution_hook(
            &primary.target,
            echo_agent::hooks::HookEvent::RulePromoted,
            &receipt.memory_key,
        )
        .await;
        Ok(receipt)
    }

    async fn reconcile_rule_promotions_for_lease(
        &self,
        lease: &ReviewGenerationLease,
    ) -> Result<Vec<RulePromotionReceipt>, RulePromotionError> {
        self.preflight_rule_projection(lease)?;
        let promoter = RulePromoter::new(lease.memory_store())
            .with_rules_path(lease.echo_agent_dir().join("learned-rules.md"))
            .with_promotion_operations(
                lease
                    .receipt
                    .binding
                    .operations()
                    .map_err(|e| RulePromotionError::Memory(e.to_string()))?,
            );
        let change_log = self.rule_promotion_change_log(lease)?;
        promoter.reconcile_pending(&change_log).await
    }

    async fn commit_rule_projection_receipts(
        &self,
        lease: &ReviewGenerationLease,
        receipts: &[RulePromotionReceipt],
    ) -> Result<(), RulePromotionError> {
        if receipts.is_empty() {
            return Ok(());
        }
        let promoter = RulePromoter::new(lease.memory_store())
            .with_rules_path(lease.echo_agent_dir().join("learned-rules.md"))
            .with_promotion_operations(
                lease
                    .receipt
                    .binding
                    .operations()
                    .map_err(|e| RulePromotionError::Memory(e.to_string()))?,
            );
        for receipt in receipts {
            promoter.commit_projection(receipt).await?;
        }
        Ok(())
    }

    fn rule_promotion_change_log(
        &self,
        lease: &ReviewGenerationLease,
    ) -> Result<Arc<dyn echo_agent::evolution::ChangeLog>, RulePromotionError> {
        lease
            .receipt
            .binding
            .change_log()
            .map_err(|error| RulePromotionError::Audit(error.to_string()))
    }

    fn current_or_load_rule_projection(
        &self,
        _lease: &ReviewGenerationLease,
    ) -> Result<crate::unified_memory::InstructionProjectionSnapshot, RulePromotionError> {
        let binding = self.binding_snapshot();
        self.load_project_projection(
            binding.project_root.as_deref(),
            Some(&binding.echo_agent_dir),
        )
        .map_err(|error| RulePromotionError::Projection(error.to_string()))
    }

    fn has_rule_projection_primary(&self) -> bool {
        !self
            .rule_projection_targets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .live_targets()
            .0
            .is_empty()
    }

    fn preflight_rule_projection(
        &self,
        lease: &ReviewGenerationLease,
    ) -> Result<(), RulePromotionError> {
        let snapshot = self.current_or_load_rule_projection(lease)?;
        let (primaries, pools) = self
            .rule_projection_targets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .live_targets();
        self.load_rule_projection_target_snapshots(&snapshot, &primaries, &pools)?;
        Ok(())
    }

    fn load_rule_projection_target_snapshots(
        &self,
        canonical: &crate::unified_memory::InstructionProjectionSnapshot,
        primaries: &[RuleProjectionTarget<crate::agent_handle::AgentHandle>],
        pools: &[RuleProjectionTarget<Arc<crate::agent_pool::AgentPool>>],
    ) -> Result<
        (
            Vec<crate::unified_memory::InstructionProjectionSnapshot>,
            Vec<crate::unified_memory::InstructionProjectionSnapshot>,
        ),
        RulePromotionError,
    > {
        let binding = self.binding_snapshot();
        // Cache only for this publication: targets with the same project get
        // byte-identical instructions, while every project reads learned rules
        // from the owner's one state directory.
        let mut snapshots = BTreeMap::from([(binding.project_root, canonical.clone())]);
        let mut load = |project_root: &Option<PathBuf>| {
            if let Some(snapshot) = snapshots.get(project_root) {
                return Ok(snapshot.clone());
            }
            let snapshot = self
                .load_project_projection(project_root.as_deref(), Some(&binding.echo_agent_dir))
                .map_err(|error| RulePromotionError::Projection(error.to_string()))?;
            snapshots.insert(project_root.clone(), snapshot.clone());
            Ok(snapshot)
        };
        let primary_snapshots = primaries
            .iter()
            .map(|primary| load(&primary.project_root))
            .collect::<Result<Vec<_>, RulePromotionError>>()?;
        let pool_snapshots = pools
            .iter()
            .map(|pool| load(&pool.project_root))
            .collect::<Result<Vec<_>, RulePromotionError>>()?;
        Ok((primary_snapshots, pool_snapshots))
    }

    async fn publish_rule_projection(
        &self,
        snapshot: crate::unified_memory::InstructionProjectionSnapshot,
    ) -> Result<(), RulePromotionError> {
        let (mut primaries, mut pools) = self
            .rule_projection_targets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .live_targets();
        if primaries.is_empty() {
            return Err(RulePromotionError::Projection(
                "primary rule projection target is not bound during bootstrap".to_string(),
            ));
        }
        // Distinct owners may reference the same live Agent. Pointer order is
        // stable for the upgraded lifetime and prevents opposite lock orders.
        primaries.sort_by_key(|primary| Arc::as_ptr(primary.target.inner()) as usize);
        pools.sort_by_key(|pool| Arc::as_ptr(&pool.target) as usize);
        let (primary_snapshots, pool_snapshots) =
            self.load_rule_projection_target_snapshots(&snapshot, &primaries, &pools)?;
        let mut primary_execution_guards = Vec::with_capacity(primaries.len());
        for primary in &primaries {
            let execution = primary
                .target
                .read(|agent| Arc::clone(agent.execution_mutex()))
                .await;
            primary_execution_guards.push(execution.lock_owned().await);
        }
        let mut primary_agents = Vec::with_capacity(primaries.len());
        for primary in &primaries {
            primary_agents.push(Arc::clone(primary.target.inner()).write_owned().await);
        }
        let mut pool_publications = Vec::with_capacity(pools.len());
        for pool in &pools {
            // Acquire every pool's admission before preparing any Agent. A
            // later pool failure must not partially apply the new snapshot.
            pool_publications.push(
                pool.target
                    .begin_instruction_publication()
                    .await
                    .map_err(RulePromotionError::Projection)?,
            );
        }
        #[cfg(test)]
        if self.take_rule_projection_fault(RuleProjectionFault::Primary) {
            return Err(RulePromotionError::Projection(
                "injected primary instruction projection failure".to_string(),
            ));
        }
        #[cfg(test)]
        if self.take_rule_projection_fault(RuleProjectionFault::Pool) {
            return Err(RulePromotionError::Projection(
                "injected pool instruction projection failure".to_string(),
            ));
        }
        for (publication, snapshot) in pool_publications.iter_mut().zip(&pool_snapshots) {
            publication
                .prepare(snapshot.clone())
                .await
                .map_err(RulePromotionError::Projection)?;
        }
        for (primary_agent, snapshot) in primary_agents.iter_mut().zip(&primary_snapshots) {
            crate::unified_memory::apply_instruction_projection_snapshot(primary_agent, snapshot)
                .await;
        }
        for publication in pool_publications {
            publication
                .commit()
                .await
                .map_err(RulePromotionError::Projection)?;
        }
        *self
            .rule_projection_snapshot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
        Ok(())
    }

    #[cfg(test)]
    fn take_rule_projection_fault(&self, expected: RuleProjectionFault) -> bool {
        let mut fault = self
            .rule_projection_fault
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *fault == Some(expected) {
            *fault = None;
            true
        } else {
            false
        }
    }

    /// Attach the runtime observer used by memory, candidate and health paths.
    pub fn set_evolution_observer(&self, observer: Arc<dyn EvolutionObserver>) {
        *self
            .forwarding_evolution_observer
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(observer);
    }

    fn current_evolution_observer(&self) -> Option<Arc<dyn EvolutionObserver>> {
        self.forwarding_evolution_observer
            .read()
            .map(|observer| observer.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    pub(crate) fn hot_memory_projection_source(
        &self,
    ) -> Arc<crate::unified_memory::HotMemoryProjectionSource> {
        self.hot_memory_projection.source.clone()
    }

    #[cfg(test)]
    fn hot_memory_projection_read_count(&self) -> u64 {
        self.hot_memory_projection
            .projection_reads
            .load(Ordering::Acquire)
    }

    pub async fn settle_hot_memory_projection(&self) -> MemoryProjectionSettlementReceipt {
        match self.lease_generation() {
            Ok(lease) => lease.settle_hot_memory_projection().await,
            Err(error) => {
                let binding = self.binding_snapshot();
                let (primary_bound, pool_bound, future_bound) =
                    projection_target_bindings(&self.hot_memory_projection);
                let revision = self
                    .hot_memory_projection
                    .snapshot
                    .read()
                    .map(|snapshot| {
                        snapshot
                            .as_ref()
                            .map(|snapshot| snapshot.revision().to_string())
                            .unwrap_or_else(|| "unpublished".to_string())
                    })
                    .unwrap_or_else(|poisoned| {
                        poisoned
                            .into_inner()
                            .as_ref()
                            .map(|snapshot| snapshot.revision().to_string())
                            .unwrap_or_else(|| "unpublished".to_string())
                    });
                MemoryProjectionSettlementReceipt {
                    authority_scope: binding.authority_scope,
                    workspace_generation: binding.workspace_generation,
                    revision,
                    changed: false,
                    status: MemoryProjectionSettlementStatus::Degraded,
                    primary_bound,
                    pool_bound,
                    future_bound,
                    pending_revision: Some(format!(
                        "dirty:{}",
                        binding.projection_observer.revision()
                    )),
                    error: Some(error.to_string()),
                }
            }
        }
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

    /// Close background-review admission, cancel every accepted inner task,
    /// and await the owned supervisors that retain generation leases until the
    /// inner framework JoinHandle and evidence settlement have both ended.
    pub fn begin_background_review_shutdown(&self) {
        let mut registry = self
            .binding
            .background_reviews
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.accepting = false;
        for task in &registry.tasks {
            task.abort_handle.abort();
            task.release.cancel();
        }
    }

    pub async fn shutdown_background_reviews(&self) -> Result<(), String> {
        self.begin_background_review_shutdown();
        {
            let _projection_gate = self.hot_memory_projection.gate.lock().await;
            let mut targets = self
                .rule_projection_targets
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            targets.primaries.clear();
            targets.pools.clear();
            let _advanced = self.hot_memory_projection.active_generation.try_update(
                Ordering::AcqRel,
                Ordering::Acquire,
                |generation| generation.checked_add(1),
            );
        }
        let tasks = {
            let mut registry = self
                .binding
                .background_reviews
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut registry.tasks)
        };
        for task in &tasks {
            task.abort_handle.abort();
            task.release.cancel();
        }
        let projection_repair = {
            let mut repair = self.hot_memory_projection.repair.lock().await;
            repair.accepting = false;
            repair.task.take()
        };
        let mut errors = Vec::new();
        if let Some(error) = await_owned_background_reviews(tasks).await {
            errors.push(error);
        }
        if let Some(repair) = projection_repair
            && let Err(error) = repair.await
        {
            errors.push(format!(
                "hot-memory projection repair failed to join: {error}"
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    #[cfg(test)]
    fn background_review_registry_counts(&self) -> (usize, usize) {
        let registry = self
            .binding
            .background_reviews
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let completed = registry
            .tasks
            .iter()
            .filter(|task| task.supervisor.is_finished())
            .count();
        (registry.tasks.len(), completed)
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
            self.publish_rule_projection(snapshot)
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
                        let generator = SkillDraftGenerator::new(echo_agent_dir.clone(), authority);
                        for candidate in &candidate_report.new_candidates {
                            let generated = async {
                                let preview = generator
                                    .preview_generate_from_candidate(
                                        candidate,
                                        uuid::Uuid::new_v4().to_string(),
                                    )
                                    .await?;
                                let approval = SkillApprovalArtifact::new(
                                    uuid::Uuid::new_v4().to_string(),
                                    &preview.preview.operation_digest,
                                    "eko:configured-auto-draft",
                                    chrono::Utc::now(),
                                );
                                generator.generate_from_preview(preview, approval).await
                            }
                            .await;
                            match generated {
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

    fn binding_snapshot(&self) -> ReviewBinding {
        self.binding
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .current
            .clone()
    }

    pub fn lease_generation(&self) -> Result<ReviewGenerationLease, ReviewGenerationError> {
        let binding = {
            let mut state = self
                .binding
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            flush_queued_triggers_locked(&mut state);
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

impl echo_agent::skills::external::SkillLoadPolicy for ReviewIntegration {
    fn allows<'a>(
        &'a self,
        descriptor: &'a echo_agent::skills::external::SkillDescriptor,
    ) -> futures::future::BoxFuture<'a, bool> {
        Box::pin(async move {
            if descriptor.location.ancestors().any(|ancestor| {
                ancestor.file_name().and_then(|name| name.to_str()) == Some("_drafts")
            }) {
                return false;
            }
            // One snapshot keeps the policy root and curator state on the same
            // generation even if a workspace transition publishes next.
            let binding = self.binding_snapshot();
            let current_root = binding.echo_agent_dir.join("skills");
            if let Some(skill_root) = workspace_skill_root(&descriptor.location)
                && normalize_path(&skill_root) != normalize_path(&current_root)
                && binding
                    .project_root
                    .as_ref()
                    .map(|root| normalize_path(&root.join(".echo").join("skills")))
                    .is_none_or(|project_root| normalize_path(&skill_root) != project_root)
            {
                return false;
            }
            match binding.curator().skill_for_path(&descriptor.location) {
                Ok(Some(meta)) => matches!(
                    meta.lifecycle,
                    echo_agent::evolution::SkillLifecycle::Active
                        | echo_agent::evolution::SkillLifecycle::Stale
                ),
                Ok(None) => true,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        path = %descriptor.location.display(),
                        "refusing to load skill because curator state is unreadable"
                    );
                    false
                }
            }
        })
    }
}

fn workspace_skill_root(path: &std::path::Path) -> Option<PathBuf> {
    path.ancestors().find_map(|ancestor| {
        let is_skills = ancestor.file_name().and_then(|name| name.to_str()) == Some("skills");
        let parent_is_echo = ancestor
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            == Some(".echo");
        (is_skills && parent_is_echo).then(|| ancestor.to_path_buf())
    })
}

fn normalize_path(path: &std::path::Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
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

fn curator_with_database(database: &echo_agent::sqlite::SqliteDatabase, scope: &str) -> Curator {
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

    #[tokio::test]
    async fn linked_memory_revision_and_forget_recover_into_live_rule_context() -> anyhow::Result<()>
    {
        use echo_agent::memory::{MemoryMeta, MemorySource, MemoryType};

        let temp = tempfile::tempdir()?;
        let root = temp.path().join(".echo");
        let evolution = test_evolution_store(&root).map_err(anyhow::Error::msg)?;
        let store: Arc<dyn Store> = Arc::new(echo_agent::memory::SqliteMemoryKv::new(
            evolution.database().clone(),
            evolution.scope_id(),
        )?);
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
        let promoted = integration
            .promote_rule(&RuleProposal {
                memory_key: key.to_string(),
                namespace: namespace.iter().map(|part| part.to_string()).collect(),
                rule_text: "- **Project fact**: Require review for each release".to_string(),
                confidence: 0.99,
                memory_type: MemoryType::ProjectFact,
                proposed_at: chrono::Utc::now(),
                reason: "Explicit approval in the fixture".to_string(),
            })
            .await?;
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
        let evolution = test_evolution_store(&root).map_err(anyhow::Error::msg)?;
        let store: Arc<dyn Store> = Arc::new(echo_agent::memory::SqliteMemoryKv::new(
            evolution.database().clone(),
            evolution.scope_id(),
        )?);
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
        let promoted = integration
            .promote_rule(&RuleProposal {
                memory_key: key.to_string(),
                namespace: namespace.iter().map(|part| part.to_string()).collect(),
                rule_text: "- **Project fact**: Review each deployment".to_string(),
                confidence: 0.99,
                memory_type: MemoryType::ProjectFact,
                proposed_at: chrono::Utc::now(),
                reason: "Explicit approval in the fixture".to_string(),
            })
            .await?;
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
        use echo_agent::memory::{InMemoryStore, MemoryMeta, MemorySource, MemoryType};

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
        let store = Arc::new(InMemoryStore::new()) as Arc<dyn Store>;
        let integration = Arc::new(ReviewIntegration::new_scoped_with_project_root(
            ReviewConfig::default(),
            echo_dir.clone(),
            store.clone(),
            workspace.id.to_string(),
            workspace.opaque_product_data_generation(),
            None,
        ));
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
        let proposal = RuleProposal {
            memory_key: "shared-rule-promotion".to_string(),
            namespace: echo_agent::evolution::layer::WARM_NAMESPACE
                .iter()
                .map(|part| (*part).to_string())
                .collect(),
            rule_text: "- **Project fact**: PROMOTED_SHARED_RULE".to_string(),
            confidence: 0.99,
            memory_type: MemoryType::ProjectFact,
            proposed_at: chrono::Utc::now(),
            reason: "one owner must publish to seed and workspace".to_string(),
        };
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
        assert!(integration.promote_rule(&proposal).await.is_err());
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
        assert!(integration.promote_rule(&proposal).await.is_err());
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
            .promote_rule(&proposal)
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
        let store = Arc::new(echo_agent::memory::InMemoryStore::new()) as Arc<dyn Store>;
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
            ReviewIntegration::new(ReviewConfig::default(), echo_dir.clone(), store.clone());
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
        let proposal = RuleProposal {
            memory_key: "promotion-projection".to_string(),
            namespace: echo_agent::evolution::layer::WARM_NAMESPACE
                .iter()
                .map(|part| (*part).to_string())
                .collect(),
            rule_text: "- **Project fact**: Run the canonical projection transaction".to_string(),
            confidence: 0.99,
            memory_type: MemoryType::ProjectFact,
            proposed_at: chrono::Utc::now(),
            reason: "projection transaction test".to_string(),
        };

        inject_projection_fault(&integration, RuleProjectionFault::Pool);
        assert!(integration.promote_rule(&proposal).await.is_err());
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

        let committed = integration
            .promote_rule(&proposal)
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(committed.phase, RulePromotionPhase::Committed);

        let restarted = ReviewIntegration::new(ReviewConfig::default(), echo_dir, store);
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
