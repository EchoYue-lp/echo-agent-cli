//! Evolution recovery owner: rule promotion, managed rule edits, background
//! review settlement and interrupted Skill operations.
//!
//! These methods used to be scattered through `review_integration.rs`. They
//! keep their original semantics; `initialize_rule_promotions` is also the
//! existing startup hook called by the bootstrap and workspace runtimes, so it
//! now additionally reconciles prepared Skill mutation batches (no runtime
//! call-site change is needed). Nothing here replays unknown effects or
//! re-runs a model.

use echo_agent::evolution::MutationPhase;

use super::background_review_owner::ReviewRecoveryReceipt;
use super::managed_memory::{ManagedMemoryMutationStatus, RuleEdit};
use super::review_integration::{ReviewGenerationLease, ReviewIntegration};
use super::rule_promoter::{RulePromoter, RulePromotionError, RulePromotionReceipt};

impl ReviewGenerationLease {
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
}

impl ReviewIntegration {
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
        // Reconcile any Skill mutation prepared before an interruption so UI
        // reads observe the settled curator/file state, not a stale Draft.
        self.recover_skill_lifecycle(&lease)?;
        if !pending.is_empty() || self.has_rule_projection_primary() {
            let snapshot = self.current_or_load_rule_projection(&lease)?;
            self.publish_reviewed_projection(snapshot, &pending).await?;
            self.commit_rule_projection_receipts(&lease, &pending)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn settle_managed_rule_edit(
        &self,
        lease: &ReviewGenerationLease,
        record: &echo_agent::evolution::MutationOperationRecord,
    ) -> anyhow::Result<ManagedMemoryMutationStatus> {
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

    pub(crate) async fn settle_managed_rule_edits(
        &self,
        lease: &ReviewGenerationLease,
    ) -> anyhow::Result<()> {
        let operations = lease.receipt.binding.operations()?;
        for record in operations.incomplete(super::rule_promoter::RULE_EDIT_KIND)? {
            self.settle_managed_rule_edit(lease, &record).await?;
        }
        Ok(())
    }

    pub(crate) async fn reconcile_rule_promotions_for_lease(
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

    pub(crate) async fn commit_rule_projection_receipts(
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

    /// Reconcile Skill mutations that were prepared before an interruption.
    ///
    /// `SkillMutationAuthority::reconcile` only completes batches whose
    /// before/after still match; anything else fails closed. This runs at the
    /// existing startup hook (`initialize_rule_promotions`) before the first
    /// UI read or new Skill action.
    fn recover_skill_lifecycle(
        &self,
        lease: &ReviewGenerationLease,
    ) -> Result<(), RulePromotionError> {
        lease
            .reconcile_skill_operations()
            .map_err(RulePromotionError::Projection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::evolution::{ChangeFilter, ChangeLog};
    use std::sync::Arc;

    #[tokio::test]
    async fn startup_hook_does_not_bind_skill_authority_without_pending_skill() -> Result<(), String>
    {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join("workspace/.echo");
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let database = crate::state::sqlite::open_workspace_database(
            &root.join("recovery-fixture.sqlite"),
            "recovery-test-generation",
            "global",
        )
        .map_err(|error| error.to_string())?;
        let store = echo_agent::memory::SqliteMemoryKv::new(database.clone(), "global")
            .map_err(|error| error.to_string())?;
        let owner = Arc::new(
            super::super::sqlite_ops::EvolutionStore::new(database, "global")
                .map_err(|error| error.to_string())?,
        );
        let integration = ReviewIntegration::new(
            echo_agent::evolution::ReviewConfig::default(),
            root,
            Arc::new(store),
        )
        .with_evolution_store(owner.clone());
        let before = owner
            .change_log()
            .query(&ChangeFilter::new())
            .map_err(|error| error.to_string())?
            .len();
        integration
            .initialize_rule_promotions()
            .await
            .map_err(|error| error.to_string())?;
        let after = owner
            .change_log()
            .query(&ChangeFilter::new())
            .map_err(|error| error.to_string())?
            .len();
        assert_eq!(
            before, after,
            "startup recovery without pending Skill batches must not bind a Skill authority marker"
        );
        Ok(())
    }
}
