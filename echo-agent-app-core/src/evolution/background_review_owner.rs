//! EKO's durable admission and settlement owner for lazy framework reviews.
//!
//! Receipts are current-state rows in `echo_product_review_operation` on the
//! shared workspace/user `SqliteDatabase` ([`EvolutionStore`]). Admission writes
//! one `prepared` row, the terminal result turns it `settled`, and restart
//! recovery reads the unfinished rows directly — there is no journal replay and
//! no `background-review.jsonl`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
#[cfg(test)]
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use echo_agent::evolution::{MemoryLayerManager, ReviewIdentity, ReviewOutcome};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::evidence::{EvidenceCandidate, EvidenceStore, capture_review_outcome};
use super::review_integration::{ReviewGenerationLease, ReviewIntegration};
use super::sqlite_ops::{EvolutionStore, REVIEW_STATUS_PREPARED, REVIEW_STATUS_SETTLED};

const MEMORY_FACT_FINGERPRINT: &str = "memory-fact-v1:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewTerminal {
    Settled {
        evidence_candidate_id: Option<String>,
    },
    Interrupted {
        /// None means a pre-existing key makes attribution indeterminate.
        memory_persisted: Option<bool>,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct ReviewRecoveryReceipt {
    pub operation_id: String,
    pub identity: ReviewIdentity,
    pub authority_scope: String,
    pub workspace_generation: String,
    pub result: ReviewTerminal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundReviewReceipt {
    pub operation_id: String,
    pub identity: ReviewIdentity,
    pub authority_scope: String,
    pub workspace_generation: String,
    pub outcome_recorded: bool,
    pub terminal: Option<ReviewTerminal>,
}

#[derive(Default)]
struct ReviewRecord {
    identity: Option<ReviewIdentity>,
    authority_scope: Option<String>,
    workspace_generation: Option<String>,
    memory_before: Option<String>,
    outcome: Option<ReviewOutcome>,
    terminal: Option<ReviewTerminal>,
}

/// Current-state payload of one `echo_product_review_operation` row.
///
/// The review outcome is kept as the original JSON string because the framework
/// serializes the f32 confidence itself; re-encoding a `serde_json::Value` would
/// change its number representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredReviewOperation {
    identity: ReviewIdentity,
    authority_scope: String,
    workspace_generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outcome_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal: Option<ReviewTerminal>,
}

#[derive(Clone)]
pub struct ReviewReceiptStore {
    store: Arc<EvolutionStore>,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewAppendFault {
    Outcome,
    Terminal,
}

#[cfg(test)]
fn append_faults() -> &'static Mutex<HashMap<String, ReviewAppendFault>> {
    static FAULTS: OnceLock<Mutex<HashMap<String, ReviewAppendFault>>> = OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The error every file-backed construction path now reports.
pub(crate) const UNWIRED_REVIEW_ERROR: &str = "background review receipts require an injected EvolutionStore (shared SQLite database \
     owner); the retired background-review.jsonl file journal no longer exists";

impl ReviewReceiptStore {
    /// Retired file-journal constructor.
    ///
    /// The `background-review.jsonl` journal is gone, so this fails explicitly
    /// instead of opening a second authority. Callers must build the store from
    /// the shared owner with [`Self::with_sqlite`] /
    /// [`crate::evolution::ReviewIntegration::with_evolution_store`].
    pub fn open(_echo_agent_dir: &Path) -> Result<Self, String> {
        Err(UNWIRED_REVIEW_ERROR.to_string())
    }

    /// SQLite-backed current state on the shared database owner.
    pub fn with_sqlite(store: Arc<EvolutionStore>) -> Self {
        Self { store }
    }

    /// Open the receipts on the workspace database living at
    /// `<state_root>/state.sqlite` for one workspace identity.
    ///
    /// Recovery callers that know the workspace but do not hold the running
    /// owner use this instead of a path-based journal: it binds the exact same
    /// `echo_product_review_operation` rows the host writes.
    pub fn open_in_workspace_root(
        state_root: &Path,
        workspace: &crate::workspace::Workspace,
    ) -> Result<Self, String> {
        let identity = crate::workspace::WorkspaceIoIdentity::workspace(workspace);
        Self::open_in_identity(state_root, &identity)
    }

    /// Open the receipts on the global (non-workspace) database of one data root.
    pub fn open_in_global_root(state_root: &Path) -> Result<Self, String> {
        let identity = crate::workspace::WorkspaceIoIdentity::global(state_root);
        Self::open_in_identity(state_root, &identity)
    }

    fn open_in_identity(
        state_root: &Path,
        identity: &crate::workspace::WorkspaceIoIdentity,
    ) -> Result<Self, String> {
        let database = crate::state::sqlite::open_workspace_database_in(state_root, identity)
            .map_err(|error| error.to_string())?;
        let scope = crate::state::business_schema::business_scope_id(&database);
        let store = EvolutionStore::new(database, scope).map_err(|error| error.to_string())?;
        Ok(Self::with_sqlite(Arc::new(store)))
    }

    /// Whether receipts are stored in the shared SQLite database.
    ///
    /// Every constructible store is SQLite-backed; the accessor remains so a
    /// caller can assert the authority it got.
    pub fn is_sqlite(&self) -> bool {
        true
    }

    /// Arm one injected failure for the operation's next receipt write.
    ///
    /// Keyed by the operation identity so concurrent tests on the same
    /// database owner cannot interfere with each other.
    #[cfg(test)]
    pub(crate) fn fail_next_append_for_test(operation_id: &str, fault: ReviewAppendFault) {
        let mut faults = append_faults()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        faults.insert(operation_id.to_string(), fault);
    }

    /// Consume an armed failure for this write, if any.
    #[cfg(test)]
    fn take_injected_fault(operation_id: &str, fault: ReviewAppendFault) -> bool {
        let mut faults = append_faults()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if faults.get(operation_id) == Some(&fault) {
            faults.remove(operation_id);
            return true;
        }
        false
    }

    pub fn admit(
        &self,
        operation_id: String,
        identity: ReviewIdentity,
        authority_scope: &str,
        workspace_generation: &str,
        memory_before: Option<String>,
    ) -> Result<(), String> {
        if authority_scope.is_empty() || workspace_generation.is_empty() {
            return Err("background review admission requires workspace identity".to_string());
        }
        self.store
            .mutate_review_operation::<StoredReviewOperation, _>(&operation_id, |current| {
                if current.is_some() {
                    return Err(format!(
                        "duplicate background review admission {operation_id}"
                    ));
                }
                Ok((
                    (),
                    Some((
                        REVIEW_STATUS_PREPARED,
                        StoredReviewOperation {
                            identity,
                            authority_scope: authority_scope.to_string(),
                            workspace_generation: workspace_generation.to_string(),
                            memory_before,
                            outcome_json: None,
                            terminal: None,
                        },
                    )),
                ))
            })
    }

    pub fn record_outcome(&self, operation_id: &str, outcome: ReviewOutcome) -> Result<(), String> {
        // Keep the framework's own f32 confidence inside a JSON string so the
        // stored bytes survive serde_json's arbitrary-precision feature, the
        // same reason the file journal stored the string.
        let outcome_json = serde_json::to_string(&outcome).map_err(|error| error.to_string())?;
        #[cfg(test)]
        if Self::take_injected_fault(operation_id, ReviewAppendFault::Outcome) {
            return Err("injected background review receipt append failure".to_string());
        }
        self.store
            .mutate_review_operation::<StoredReviewOperation, _>(operation_id, |current| {
                let mut payload = current
                    .ok_or_else(|| {
                        format!("background review {operation_id} has no durable admission")
                    })?
                    .payload;
                if payload.terminal.is_some() {
                    if payload.outcome_json.as_ref() == Some(&outcome_json) {
                        return Ok(((), None));
                    }
                    return Err(format!(
                        "background review {operation_id} is already settled"
                    ));
                }
                if let Some(existing) = payload.outcome_json.as_ref() {
                    if existing != &outcome_json {
                        return Err(format!(
                            "background review {operation_id} outcome identity conflict"
                        ));
                    }
                    return Ok(((), None));
                }
                payload.outcome_json = Some(outcome_json);
                Ok(((), Some((REVIEW_STATUS_PREPARED, payload))))
            })
    }

    pub fn settle(&self, operation_id: &str, result: ReviewTerminal) -> Result<(), String> {
        #[cfg(test)]
        if Self::take_injected_fault(operation_id, ReviewAppendFault::Terminal) {
            return Err("injected background review receipt append failure".to_string());
        }
        self.store
            .mutate_review_operation::<StoredReviewOperation, _>(operation_id, |current| {
                let mut payload = current
                    .ok_or_else(|| {
                        format!("background review {operation_id} has no durable admission")
                    })?
                    .payload;
                if let Some(existing) = payload.terminal.as_ref() {
                    if serde_json::to_value(existing).map_err(|e| e.to_string())?
                        == serde_json::to_value(&result).map_err(|e| e.to_string())?
                    {
                        return Ok(((), None));
                    }
                    return Err(format!(
                        "background review {operation_id} terminal identity conflict"
                    ));
                }
                payload.terminal = Some(result);
                Ok(((), Some((REVIEW_STATUS_SETTLED, payload))))
            })
    }

    fn records(&self) -> Result<HashMap<String, ReviewRecord>, String> {
        records_from_sqlite(&self.store)
    }

    pub fn receipt(&self, operation_id: &str) -> Result<Option<BackgroundReviewReceipt>, String> {
        let Some(row) = self
            .store
            .read_review_operation::<StoredReviewOperation>(operation_id)?
        else {
            return Ok(None);
        };
        let mut records = records_from_rows(vec![row])?;
        let record = records
            .remove(operation_id)
            .ok_or_else(|| "review receipt disappeared".to_string())?;
        Ok(Some(BackgroundReviewReceipt {
            operation_id: operation_id.to_string(),
            identity: record.identity.ok_or_else(|| {
                format!("background review {operation_id} has no durable identity")
            })?,
            authority_scope: record.authority_scope.ok_or_else(|| {
                format!("background review {operation_id} has no authority scope")
            })?,
            workspace_generation: record.workspace_generation.ok_or_else(|| {
                format!("background review {operation_id} has no workspace generation")
            })?,
            outcome_recorded: record.outcome.is_some(),
            terminal: record.terminal,
        }))
    }

    pub fn pending_for_identity(
        &self,
        identity: &ReviewIdentity,
    ) -> Result<Option<String>, String> {
        for (operation_id, record) in self.records()? {
            if record.terminal.is_none() && record.identity.as_ref() == Some(identity) {
                return Ok(Some(operation_id));
            }
        }
        Ok(None)
    }

    pub async fn settle_interrupted(
        &self,
        operation_id: &str,
        identity: &ReviewIdentity,
        memory_before: Option<&str>,
        layer_manager: &MemoryLayerManager,
        reason: String,
    ) -> Result<ReviewTerminal, String> {
        layer_manager
            .reconcile_pending()
            .await
            .map_err(|error| error.to_string())?;
        let memory_after = memory_fingerprint(layer_manager, &identity.persistence_key).await?;
        let memory_persisted = match (memory_before, memory_after.as_deref()) {
            (None, None) => Some(false),
            (None, Some(_)) => Some(true),
            (Some(before), Some(after))
                if before.starts_with(MEMORY_FACT_FINGERPRINT)
                    && after.starts_with(MEMORY_FACT_FINGERPRINT)
                    && before != after =>
            {
                Some(true)
            }
            (Some(_), _) => None,
        };
        let result = ReviewTerminal::Interrupted {
            memory_persisted,
            reason,
        };
        self.settle(operation_id, result.clone())?;
        Ok(result)
    }

    pub async fn recover(
        &self,
        layer_manager: &MemoryLayerManager,
        evidence_store: &EvidenceStore,
        authority_scope: &str,
        workspace_generation: &str,
    ) -> Result<Vec<ReviewRecoveryReceipt>, String> {
        layer_manager
            .reconcile_pending()
            .await
            .map_err(|error| error.to_string())?;
        let mut recovered = Vec::new();
        for (operation_id, record) in self.records()? {
            if record.terminal.is_some() {
                continue;
            }
            let identity = record.identity.ok_or_else(|| {
                format!("background review {operation_id} has no durable identity")
            })?;
            if record.authority_scope.as_deref() != Some(authority_scope)
                || record.workspace_generation.as_deref() != Some(workspace_generation)
            {
                return Err(format!(
                    "background review {operation_id} belongs to a different workspace generation"
                ));
            }
            let result = if let Some(outcome) = record.outcome {
                if outcome.run_id != identity.run_id {
                    return Err(format!(
                        "background review {operation_id} outcome run ID does not match admission"
                    ));
                }
                let candidate = capture_review_outcome(evidence_store, &outcome)?;
                let result = ReviewTerminal::Settled {
                    evidence_candidate_id: candidate.map(|item| item.candidate_id),
                };
                self.settle(&operation_id, result.clone())?;
                result
            } else {
                self.settle_interrupted(
                    &operation_id,
                    &identity,
                    record.memory_before.as_deref(),
                    layer_manager,
                    "process exited before review outcome was recorded".to_string(),
                )
                .await?
            };
            recovered.push(ReviewRecoveryReceipt {
                operation_id,
                identity,
                authority_scope: authority_scope.to_string(),
                workspace_generation: workspace_generation.to_string(),
                result,
            });
        }
        Ok(recovered)
    }
}

fn records_from_sqlite(store: &EvolutionStore) -> Result<HashMap<String, ReviewRecord>, String> {
    let rows =
        store.read_review_operations::<StoredReviewOperation>(Some(REVIEW_STATUS_PREPARED))?;
    records_from_rows(rows)
}

fn records_from_rows(
    rows: Vec<super::sqlite_ops::StoredEvolutionRow<StoredReviewOperation>>,
) -> Result<HashMap<String, ReviewRecord>, String> {
    let mut records: HashMap<String, ReviewRecord> = HashMap::new();
    for row in rows {
        if records.contains_key(&row.id) {
            return Err(format!("duplicate background review operation {}", row.id));
        }
        let outcome = match row.payload.outcome_json.as_deref() {
            Some(outcome_json) => Some(
                serde_json::from_str(outcome_json)
                    .map_err(|error| format!("invalid persisted review outcome: {error}"))?,
            ),
            None => None,
        };
        records.insert(
            row.id,
            ReviewRecord {
                identity: Some(row.payload.identity),
                authority_scope: Some(row.payload.authority_scope),
                workspace_generation: Some(row.payload.workspace_generation),
                memory_before: row.payload.memory_before,
                outcome,
                terminal: row.payload.terminal,
            },
        );
    }
    Ok(records)
}

pub async fn memory_fingerprint(
    manager: &MemoryLayerManager,
    key: &str,
) -> Result<Option<String>, String> {
    let entry = manager
        .locate(key)
        .await
        .map_err(|error| error.to_string())?;
    entry
        .map(|(_, entry)| {
            // Recall telemetry is not a Memory fact mutation. The versioned
            // prefix also keeps older full-metadata receipts from confirming a
            // new write merely because the fingerprint algorithm changed.
            let mut meta = entry.meta;
            meta.recall_count = 0;
            meta.last_recalled_at = None;
            let bytes =
                serde_json::to_vec(&(entry.content, meta)).map_err(|error| error.to_string())?;
            Ok(format!(
                "{MEMORY_FACT_FINGERPRINT}{:x}",
                Sha256::digest(bytes)
            ))
        })
        .transpose()
}

pub fn evidence_terminal(candidate: &Option<EvidenceCandidate>) -> ReviewTerminal {
    ReviewTerminal::Settled {
        evidence_candidate_id: candidate.as_ref().map(|item| item.candidate_id.clone()),
    }
}

// ── Background review orchestration owner ────────────────────────────────
//
// Moved from `review_integration.rs`: admission registry, lease-retaining
// supervisor, pass/settlement handle, shutdown and identity lookup. The
// durable receipt store above stays the only receipt authority; the
// orchestration keeps the original lock order and drops the lease only after
// evidence settlement completes.

pub(crate) struct BackgroundReviewRegistry {
    pub(crate) accepting: bool,
    pub(crate) tasks: Vec<OwnedBackgroundReview>,
}

pub(crate) struct OwnedBackgroundReview {
    pub(crate) identity: echo_agent::evolution::ReviewIdentity,
    pub(crate) abort_handle: tokio::task::AbortHandle,
    pub(crate) release: echo_agent::agent::CancellationToken,
    pub(crate) supervisor: tokio::task::JoinHandle<Result<(), String>>,
}

impl ReviewGenerationLease {
    /// Admit a lazy framework review before its first poll and retain its
    /// generation through durable outcome and evidence settlement.
    pub async fn track_background_review(
        self,
        handle: echo_agent::evolution::BackgroundReviewHandle,
    ) -> Result<BackgroundReviewPass, String> {
        let identity = handle.identity().clone();
        self.track_review_operation(identity, handle).await
    }

    pub(crate) async fn track_review_operation<F>(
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

pub(crate) async fn await_owned_background_reviews(
    tasks: Vec<OwnedBackgroundReview>,
) -> Option<String> {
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

impl ReviewIntegration {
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
    pub(crate) fn background_review_registry_counts(&self) -> (usize, usize) {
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

    /// Look up the unsettled background review operation for one run identity.
    ///
    /// The original operation id is the only valid key for `get_review_receipt`;
    /// callers must not start a second review or discard the original receipt.
    pub fn pending_background_review(
        &self,
        identity: &echo_agent::evolution::ReviewIdentity,
    ) -> Result<Option<String>, String> {
        self.binding_snapshot()
            .receipt_store()?
            .pending_for_identity(identity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::evolution::{
        ChangeLog, MemoryRuntimeIntegrationBuilder, ReviewCandidate, ReviewCandidateKind,
        SqliteChangeLog,
    };
    use echo_agent::memory::{InMemoryStore, MemoryMeta, MemorySource, MemoryType, Store};
    use echo_agent::sqlite::SqliteDatabase;

    fn test_database(root: &Path) -> Result<SqliteDatabase, String> {
        SqliteDatabase::open_workspace(
            root.join("workspace.db"),
            "test-generation",
            "workspace-test",
        )
        .map_err(|error| error.to_string())
    }

    fn test_receipts(root: &Path) -> Result<ReviewReceiptStore, String> {
        let evolution = Arc::new(
            EvolutionStore::new(test_database(root)?, "workspace-test")
                .map_err(|error| error.to_string())?,
        );
        Ok(ReviewReceiptStore::with_sqlite(evolution))
    }

    fn test_evidence(root: &Path) -> Result<EvidenceStore, String> {
        let evolution = Arc::new(
            EvolutionStore::new(test_database(root)?, "workspace-test")
                .map_err(|error| error.to_string())?,
        );
        Ok(EvidenceStore::with_sqlite(evolution, root))
    }

    fn manager(echo_agent_dir: &Path, store: Arc<dyn Store>) -> Result<MemoryLayerManager, String> {
        let change_log: Arc<dyn ChangeLog> = Arc::new(
            SqliteChangeLog::new(test_database(echo_agent_dir)?, "workspace-test")
                .map_err(|error| error.to_string())?,
        );
        MemoryRuntimeIntegrationBuilder::new(echo_agent_dir.to_path_buf(), store)
            .change_log(change_log)
            .build_layer_manager()
            .map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn recovery_replays_outcome_into_inbox_once() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let store = Arc::new(InMemoryStore::new()) as Arc<dyn Store>;
        let manager = manager(&root, store)?;
        let receipts = test_receipts(&root)?;
        let identity = ReviewIdentity::for_run("review-replay");
        receipts.admit(
            "operation-a".to_string(),
            identity.clone(),
            "scope-a",
            "generation-a",
            None,
        )?;
        receipts.record_outcome(
            "operation-a",
            ReviewOutcome {
                run_id: identity.run_id.clone(),
                actions: vec!["candidate proposed".to_string()],
                nothing_to_save: false,
                candidate: Some(ReviewCandidate {
                    kind: ReviewCandidateKind::ProjectFact,
                    content: "workspace uses Rust".to_string(),
                    evidence: "Cargo.toml declares Rust crates".to_string(),
                    confidence: 0.9,
                    persisted: Some(false),
                }),
                error: None,
            },
        )?;
        let inbox = test_evidence(&root)?;
        let reopened = test_receipts(&root)?;
        let recovered = reopened
            .recover(&manager, &inbox, "scope-a", "generation-a")
            .await?;
        assert_eq!(recovered.len(), 1);
        assert!(matches!(
            recovered.first().map(|item| &item.result),
            Some(ReviewTerminal::Settled { .. })
        ));
        assert_eq!(inbox.list()?.len(), 1);
        assert!(
            reopened
                .recover(&manager, &inbox, "scope-a", "generation-a")
                .await?
                .is_empty()
        );
        assert_eq!(inbox.list()?.len(), 1);
        Ok(())
    }

    /// One admission per operation, one durable terminal, and recovery that
    /// only settles rows still in `prepared`.
    #[tokio::test]
    async fn settle_is_idempotent_and_recovery_only_settles_unfinished_rows() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let store = Arc::new(InMemoryStore::new()) as Arc<dyn Store>;
        let manager = manager(&root, store)?;
        let evolution = Arc::new(
            EvolutionStore::new(test_database(&root)?, "workspace-test")
                .map_err(|error| error.to_string())?,
        );
        let receipts = ReviewReceiptStore::with_sqlite(Arc::clone(&evolution));
        let identity = ReviewIdentity::for_run("review-idempotent");
        receipts.admit(
            "settled-operation".to_string(),
            identity.clone(),
            "scope-idempotent",
            "generation-idempotent",
            None,
        )?;
        assert!(
            receipts
                .admit(
                    "settled-operation".to_string(),
                    identity.clone(),
                    "scope-idempotent",
                    "generation-idempotent",
                    None,
                )
                .is_err(),
            "a second admission for one operation must fail closed"
        );
        receipts.settle(
            "settled-operation",
            ReviewTerminal::Interrupted {
                memory_persisted: Some(false),
                reason: "settled before restart".to_string(),
            },
        )?;
        let prepared = evolution
            .read_review_operations::<StoredReviewOperation>(Some(REVIEW_STATUS_PREPARED))?;
        assert!(
            prepared.is_empty(),
            "a settled operation must not stay prepared"
        );
        let settled = evolution
            .read_review_operations::<StoredReviewOperation>(Some(REVIEW_STATUS_SETTLED))?;
        assert_eq!(settled.len(), 1);
        assert_eq!(
            settled.first().map(|row| row.id.as_str()),
            Some("settled-operation")
        );

        // Restart: an already settled row is never settled twice.
        let reopened = ReviewReceiptStore::with_sqlite(Arc::clone(&evolution));
        let reopened_evidence = EvidenceStore::with_sqlite(Arc::clone(&evolution), &root);
        assert!(
            reopened
                .recover(
                    &manager,
                    &reopened_evidence,
                    "scope-idempotent",
                    "generation-idempotent"
                )
                .await?
                .is_empty()
        );

        // An admission without a terminal is the only crash residue recovery
        // settles, and it settles exactly once.
        receipts.admit(
            "unfinished-operation".to_string(),
            ReviewIdentity::for_run("review-unfinished"),
            "scope-idempotent",
            "generation-idempotent",
            None,
        )?;
        let reopened = ReviewReceiptStore::with_sqlite(Arc::clone(&evolution));
        let recovered = reopened
            .recover(
                &manager,
                &reopened_evidence,
                "scope-idempotent",
                "generation-idempotent",
            )
            .await?;
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            recovered.first().map(|item| item.operation_id.as_str()),
            Some("unfinished-operation")
        );
        assert!(matches!(
            recovered.first().map(|item| &item.result),
            Some(ReviewTerminal::Interrupted {
                memory_persisted: Some(false),
                ..
            })
        ));
        assert!(
            reopened
                .recover(
                    &manager,
                    &reopened_evidence,
                    "scope-idempotent",
                    "generation-idempotent"
                )
                .await?
                .is_empty(),
            "recovery must not replay a settled operation"
        );
        let prepared = evolution
            .read_review_operations::<StoredReviewOperation>(Some(REVIEW_STATUS_PREPARED))?;
        assert!(prepared.is_empty(), "no operation may remain prepared");
        Ok(())
    }

    #[tokio::test]
    async fn recovery_exposes_persisted_memory_without_inventing_outcome() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let store = Arc::new(InMemoryStore::new()) as Arc<dyn Store>;
        let manager = manager(&root, store)?;
        let receipts = test_receipts(&root)?;
        let identity = ReviewIdentity::for_run("review-interrupted");
        receipts.admit(
            "operation-b".to_string(),
            identity.clone(),
            "scope-b",
            "generation-b",
            None,
        )?;
        manager
            .write_memory(
                &identity.persistence_key,
                "explicit durable preference",
                MemoryMeta::new(
                    MemoryType::UserPreference,
                    MemorySource::ExplicitSave,
                    "background-review-test",
                ),
            )
            .await
            .map_err(|error| error.to_string())?;
        let inbox = test_evidence(&root)?;
        let reopened = test_receipts(&root)?;
        assert!(
            reopened
                .recover(&manager, &inbox, "scope-b", "generation-other")
                .await
                .is_err()
        );
        let recovered = reopened
            .recover(&manager, &inbox, "scope-b", "generation-b")
            .await?;
        assert_eq!(recovered.len(), 1);
        assert!(matches!(
            recovered.first().map(|item| &item.result),
            Some(ReviewTerminal::Interrupted {
                memory_persisted: Some(true),
                ..
            })
        ));
        assert!(inbox.list()?.is_empty());
        assert!(
            reopened
                .recover(&manager, &inbox, "scope-b", "generation-b")
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn preexisting_run_memory_is_not_attributed_to_interrupted_review() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let manager = manager(&root, Arc::new(InMemoryStore::new()))?;
        let identity = ReviewIdentity::for_run("review-repeated");
        manager
            .write_memory(
                &identity.persistence_key,
                "previous review memory",
                MemoryMeta::new(
                    MemoryType::UserPreference,
                    MemorySource::ExplicitSave,
                    "background-review-test",
                ),
            )
            .await
            .map_err(|error| error.to_string())?;
        let before = memory_fingerprint(&manager, &identity.persistence_key).await?;
        let receipts = test_receipts(&root)?;
        receipts.admit(
            "operation-repeat".to_string(),
            identity,
            "scope-repeat",
            "generation-repeat",
            before,
        )?;
        let recovered = test_receipts(&root)?
            .recover(
                &manager,
                &test_evidence(&root)?,
                "scope-repeat",
                "generation-repeat",
            )
            .await?;
        assert!(matches!(
            recovered.first().map(|item| &item.result),
            Some(ReviewTerminal::Interrupted {
                memory_persisted: None,
                ..
            })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn recall_telemetry_does_not_attribute_an_old_memory_write() -> Result<(), String> {
        use echo_agent::memory::TypedMemoryStore;

        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let store = Arc::new(InMemoryStore::new()) as Arc<dyn Store>;
        let manager = manager(&root, store.clone())?;
        let identity = ReviewIdentity::for_run("recall-only");
        manager
            .write_memory(
                &identity.persistence_key,
                "previous review memory",
                MemoryMeta::new(
                    MemoryType::UserPreference,
                    MemorySource::ExplicitSave,
                    "test",
                ),
            )
            .await
            .map_err(|error| error.to_string())?;
        let before = memory_fingerprint(&manager, &identity.persistence_key).await?;
        let (_, entry) = manager
            .locate(&identity.persistence_key)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "old memory missing".to_string())?;
        let mut meta = entry.meta;
        meta.recall_count = meta.recall_count.saturating_add(1);
        meta.last_recalled_at = Some(12345);
        TypedMemoryStore::new(store)
            .update_meta(
                echo_agent::evolution::layer::WARM_NAMESPACE,
                &identity.persistence_key,
                meta,
            )
            .await
            .map_err(|error| error.to_string())?;
        let receipts = test_receipts(&root)?;
        receipts.admit(
            "recall-operation".into(),
            identity.clone(),
            "scope",
            "generation",
            before.clone(),
        )?;
        let terminal = receipts
            .settle_interrupted(
                "recall-operation",
                &identity,
                before.as_deref(),
                &manager,
                "cancelled before writing".into(),
            )
            .await?;
        assert!(matches!(
            terminal,
            ReviewTerminal::Interrupted {
                memory_persisted: None,
                ..
            }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn legacy_fingerprint_cannot_confirm_a_new_memory_write() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let manager = manager(&root, Arc::new(InMemoryStore::new()))?;
        let identity = ReviewIdentity::for_run("legacy-receipt");
        manager
            .write_memory(
                &identity.persistence_key,
                "old value",
                MemoryMeta::new(
                    MemoryType::UserPreference,
                    MemorySource::ExplicitSave,
                    "test",
                ),
            )
            .await
            .map_err(|error| error.to_string())?;
        let (_, old) = manager
            .locate(&identity.persistence_key)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "old memory missing".to_string())?;
        let legacy = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(old.content, old.meta)).map_err(|error| error.to_string())?
            )
        );
        manager
            .write_memory(
                &identity.persistence_key,
                "value after interruption",
                MemoryMeta::new(
                    MemoryType::UserPreference,
                    MemorySource::ExplicitSave,
                    "test",
                ),
            )
            .await
            .map_err(|error| error.to_string())?;
        let receipts = test_receipts(&root)?;
        receipts.admit(
            "legacy-operation".into(),
            identity.clone(),
            "scope",
            "generation",
            Some(legacy.clone()),
        )?;
        let terminal = receipts
            .settle_interrupted(
                "legacy-operation",
                &identity,
                Some(&legacy),
                &manager,
                "process interrupted".into(),
            )
            .await?;
        assert!(matches!(
            terminal,
            ReviewTerminal::Interrupted {
                memory_persisted: None,
                ..
            }
        ));
        Ok(())
    }
    #[test]
    fn concurrent_admissions_have_one_winner_and_terminal_cannot_regress() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let receipts = test_receipts(root.path())?;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let owner = receipts.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                owner.admit(
                    "same-operation".into(),
                    ReviewIdentity::for_run("same-run"),
                    "scope",
                    "generation",
                    None,
                )
            }));
        }
        let results = handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| "admission thread panicked".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        let terminal = ReviewTerminal::Interrupted {
            memory_persisted: Some(false),
            reason: "settled".into(),
        };
        receipts.settle("same-operation", terminal.clone())?;
        assert!(
            receipts
                .record_outcome(
                    "same-operation",
                    ReviewOutcome {
                        run_id: "same-run".into(),
                        actions: Vec::new(),
                        nothing_to_save: true,
                        candidate: None,
                        error: None
                    }
                )
                .is_err()
        );
        assert_eq!(
            receipts.receipt("same-operation")?.and_then(|r| r.terminal),
            Some(terminal)
        );
        Ok(())
    }

    #[tokio::test]
    async fn restart_queries_only_pending_review_rows() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let database = test_database(root.path())?;
        let evolution =
            Arc::new(EvolutionStore::new(database, "workspace-test").map_err(|e| e.to_string())?);
        evolution.write_review_operation(
            "terminal-with-bad-payload",
            REVIEW_STATUS_SETTLED,
            1,
            chrono::Utc::now(),
            &serde_json::json!({"invalid":"terminal payload is not read by recovery"}),
        )?;
        let receipts = ReviewReceiptStore::with_sqlite(evolution);
        receipts.admit(
            "pending".into(),
            ReviewIdentity::for_run("pending-run"),
            "scope",
            "generation",
            None,
        )?;
        let store: Arc<dyn Store> = Arc::new(InMemoryStore::new());
        let manager = manager(root.path(), store)?;
        let evidence = test_evidence(root.path())?;
        assert_eq!(
            receipts
                .recover(&manager, &evidence, "scope", "generation")
                .await?
                .len(),
            1
        );
        assert!(receipts.receipt("terminal-with-bad-payload").is_err());
        Ok(())
    }
}
