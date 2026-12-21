//! Prompt projection owner for the workspace review binding.
//!
//! Owns both prompt-level projections derived from evolution state:
//! the instruction projection (learned rules plus project instructions) and the
//! hot-memory projection (`MEMORY.md`). The state types, the generation-bound
//! dirty observer, the weak target registry, the publication algorithm and the
//! bounded repair task live here; `ReviewIntegration` / `ReviewGenerationLease`
//! keep their existing public methods as thin delegations, so callers do not
//! change. Existing `review_integration::MemoryProjectionSettlementStatus`
//! paths stay valid through re-exports in `review_integration.rs`.

use echo_agent::evolution::EvolutionObserver;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};

use super::review_integration::{
    ReviewBinding, ReviewGenerationLease, ReviewIntegration, layer_manager_for_binding,
};
use super::rule_promoter::{RulePromotionError, RulePromotionReceipt};

#[derive(Default)]
pub(crate) struct RuleProjectionTargets {
    // Runtime/pool owners keep Agents alive. Review tools can point back to
    // this owner, so retaining strong targets here would create ownership
    // cycles and preserve every retired workspace Agent indefinitely.
    pub(crate) primaries:
        Vec<RuleProjectionTarget<Weak<tokio::sync::RwLock<echo_agent::agent::ReactAgent>>>>,
    pub(crate) pools: Vec<RuleProjectionTarget<Weak<crate::agent_pool::AgentPool>>>,
}

pub(crate) struct RuleProjectionTarget<T> {
    pub(crate) target: T,
    // A bootstrap --project can differ from the workspace's linked project.
    // This is instruction context only; the Review binding still owns the
    // single state directory, Store and durable generation.
    pub(crate) project_root: Option<PathBuf>,
}

impl RuleProjectionTargets {
    pub(crate) fn clear_expired(&mut self) {
        self.primaries
            .retain(|primary| primary.target.strong_count() > 0);
        self.pools.retain(|pool| pool.target.strong_count() > 0);
    }

    pub(crate) fn bind_primary(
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

    pub(crate) fn bind_pool(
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

    pub(crate) fn live_targets(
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

pub(crate) struct HotMemoryProjectionControl {
    pub(crate) gate: Arc<tokio::sync::Mutex<()>>,
    pub(crate) repair: tokio::sync::Mutex<HotMemoryProjectionRepair>,
    pub(crate) snapshot: RwLock<Option<crate::unified_memory::HotMemoryProjectionSnapshot>>,
    pub(crate) targets: Arc<RwLock<RuleProjectionTargets>>,
    pub(crate) source: Arc<crate::unified_memory::HotMemoryProjectionSource>,
    pub(crate) active_generation: AtomicU64,
    pub(crate) settled_dirty_epoch: AtomicU64,
    #[cfg(test)]
    pub(crate) projection_reads: AtomicU64,
}

pub(crate) struct HotMemoryProjectionRepair {
    pub(crate) accepting: bool,
    pub(crate) task: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleProjectionFault {
    Primary,
    Pool,
}

pub(crate) struct MemoryProjectionObserver {
    pub(crate) revision: AtomicU64,
    pub(crate) downstream: Arc<RwLock<Option<Arc<dyn EvolutionObserver>>>>,
    pub(crate) projection_gate: Arc<tokio::sync::Mutex<()>>,
}

impl MemoryProjectionObserver {
    pub(crate) fn new(
        downstream: Arc<RwLock<Option<Arc<dyn EvolutionObserver>>>>,
        projection_gate: Arc<tokio::sync::Mutex<()>>,
    ) -> Self {
        Self {
            revision: AtomicU64::new(0),
            downstream,
            projection_gate,
        }
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub(crate) fn mark_dirty(&self) {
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

pub(crate) fn projection_target_bindings(
    control: &HotMemoryProjectionControl,
) -> (bool, bool, bool) {
    let (primaries, pools) = control
        .targets
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .live_targets();
    let pool_bound = !pools.is_empty();
    (!primaries.is_empty(), pool_bound, pool_bound)
}

pub(crate) async fn settle_hot_memory_projection_for_binding(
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

impl ReviewGenerationLease {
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
}

impl ReviewIntegration {
    pub(crate) fn load_project_projection(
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

    pub(crate) fn current_or_load_rule_projection(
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

    pub(crate) fn has_rule_projection_primary(&self) -> bool {
        !self
            .rule_projection_targets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .live_targets()
            .0
            .is_empty()
    }

    pub(crate) fn preflight_rule_projection(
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

    pub(crate) async fn publish_rule_projection(
        &self,
        snapshot: crate::unified_memory::InstructionProjectionSnapshot,
    ) -> Result<(), RulePromotionError> {
        self.publish_reviewed_projection(snapshot, &[]).await
    }

    pub(crate) async fn publish_reviewed_projection(
        &self,
        snapshot: crate::unified_memory::InstructionProjectionSnapshot,
        expected: &[RulePromotionReceipt],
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
        // 核实实际将要发布的每份快照。文件另由 commit_projection 在确认前复核，
        // 不能把不含原规则的旧快照或其他项目指令当作本次投影成功。
        if !expected.is_empty() {
            for projected in std::iter::once(&snapshot)
                .chain(&primary_snapshots)
                .chain(&pool_snapshots)
            {
                let projection = projected.projection();
                let text = projection
                    .message
                    .as_ref()
                    .and_then(|message| message.content.as_text_ref())
                    .unwrap_or_default();
                for receipt in expected {
                    receipt.verify_block(text)?;
                }
            }
        }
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

    pub(crate) fn current_evolution_observer(&self) -> Option<Arc<dyn EvolutionObserver>> {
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
    pub(crate) fn hot_memory_projection_read_count(&self) -> u64 {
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
}
