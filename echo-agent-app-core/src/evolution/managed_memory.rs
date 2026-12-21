use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use echo_agent::evolution::{
    ChangeEntry, ChangeLog, ChangeType, EntityType, MemoryLayerManager, MutationOperationRecord,
    MutationOperationStore, MutationPhase, is_stale_memory_proposal_error,
    layer::ManagedMemoryEntry, mutation_payload_digest,
};
use echo_agent::memory::{MemoryApproval, MemoryStatus};
use serde::{Deserialize, Serialize};
use std::path::Path;

use super::rule_promoter::{
    PROMOTION_KIND, RULE_EDIT_KIND, RulePromoter, RulePromotionReceipt, digest_text,
    edit_rule_block, promotion_marker, read_optional_text, rule_block_matches,
    split_promotion_marker,
};
use crate::instruction_provider::InstructionProvider;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManagedMemoryAction {
    Confirm,
    Revise,
    Forget,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedMemoryRow {
    pub memory_id: String,
    pub version: String,
    pub status: MemoryStatus,
    pub content: String,
    pub linked_rule: bool,
}

impl ManagedMemoryRow {
    pub(super) fn from_entry(memory: ManagedMemoryEntry) -> anyhow::Result<Self> {
        let (mut content, marker) = split_promotion_marker(&memory.entry.content)?;
        if marker.is_none() {
            content = memory.entry.content;
        }
        Ok(Self {
            memory_id: memory.entry.key,
            version: memory.generation.to_string(),
            status: memory.entry.meta.status,
            content,
            linked_rule: marker.is_some(),
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedMemoryPage {
    pub entries: Vec<ManagedMemoryRow>,
    pub next_cursor: Option<String>,
    pub rule_conflicts: Vec<ManagedRuleConflict>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedRuleConflict {
    pub rule_id: String,
    pub path: std::path::PathBuf,
    pub message: String,
}

pub(super) fn list_managed_rule_conflicts(
    rules_path: &Path,
    operations: &dyn MutationOperationStore,
) -> anyhow::Result<Vec<ManagedRuleConflict>> {
    let rules = read_optional_text(rules_path)?;
    if rules.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut visited = std::collections::BTreeSet::new();
    let mut conflicts = Vec::new();
    // Read the durable result even when an editor removed both rule markers.
    // A missing marker alone cannot prove that the rule text was removed.
    for record in operations.history(RULE_EDIT_KIND)?.into_iter().rev() {
        if record.phase != MutationPhase::Committed {
            continue;
        }
        let edit = RuleEdit::from_record(&record)?;
        if !visited.insert(edit.promotion_id.clone()) || !edit.partial_rule_conflict {
            continue;
        }
        if edit.replacement_rule.as_deref().is_some_and(|expected| {
            super::rule_promoter::published_rule(&rules, &edit.promotion_id) == Some(expected)
        }) {
            continue;
        }
        let effect = if edit.replacement_memory.is_none() {
            "记忆已忘记"
        } else {
            "记忆已修订"
        };
        conflicts.push(ManagedRuleConflict {
            rule_id: edit.promotion_id,
            path: rules_path.to_path_buf(),
            message: format!(
                "{effect}。关联规则曾被外部编辑，请在 {} 核对剩余内容。",
                rules_path.display()
            ),
        });
    }
    Ok(conflicts)
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManagedMemoryMutationStatus {
    Applied,
    AlreadyConfirmed,
    Deleted,
    Conflict,
    PartialRuleConflict,
    StaleScope,
}

#[derive(Serialize)]
pub struct ManagedMemoryMutation {
    pub status: ManagedMemoryMutationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<ManagedMemoryRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Prompt-projection settlement for this mutation. `Some(Degraded)` means
    /// the memory value was already written but the display snapshot still
    /// needs a projection retry; callers must not re-apply the memory change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projection: Option<super::projection::MemoryProjectionSettlementReceipt>,
}

impl ManagedMemoryMutation {
    pub fn stale_scope() -> Self {
        Self {
            status: ManagedMemoryMutationStatus::StaleScope,
            entry: None,
            message: Some("The workspace changed. Reload the memory list.".to_string()),
            projection: None,
        }
    }
}

pub(super) fn memory_approval(
    scope: &str,
    workspace_generation: &str,
    key: &str,
    version: u64,
    action: ManagedMemoryAction,
    request_id: uuid::Uuid,
) -> MemoryApproval {
    let intent = match action {
        ManagedMemoryAction::Confirm => "confirm",
        ManagedMemoryAction::Revise => "revise",
        ManagedMemoryAction::Forget => "forget",
    };
    let identity = if action == ManagedMemoryAction::Confirm {
        serde_json::json!([scope, workspace_generation, key, version, intent])
    } else {
        serde_json::json!([scope, workspace_generation, request_id.to_string()])
    };
    MemoryApproval::new(
        format!("desktop-memory-{}", digest_text(&identity.to_string())),
        "echo-desktop-user",
        Utc::now().timestamp().max(0) as u64,
    )
}

/// One recoverable edit to a rule derived from a memory entry. The request
/// contains the exact prior rule and replacement, and never names a file path.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RuleEdit {
    pub(super) memory_id: String,
    version: u64,
    promotion_id: String,
    previous_rule: String,
    replacement_rule: Option<String>,
    replacement_memory: Option<String>,
    approval: MemoryApproval,
    created_at: DateTime<Utc>,
    #[serde(default)]
    partial_rule_conflict: bool,
}

impl RuleEdit {
    pub(super) fn prepare(
        promoter: &RulePromoter,
        operations: &dyn MutationOperationStore,
        current: &ManagedMemoryEntry,
        promotion_id: String,
        replacement: Option<&str>,
        approval: MemoryApproval,
        rules_path: &Path,
    ) -> anyhow::Result<Self> {
        let promotion = operations
            .record(&promotion_id)?
            .context("learned-rule marker has no promotion receipt")?;
        let receipt: RulePromotionReceipt = serde_json::from_value(promotion.payload)?;
        ensure!(
            promotion.mutation_kind == PROMOTION_KIND
                && promotion.phase == MutationPhase::Committed
                && receipt.promotion_id == promotion_id
                && receipt.memory_key == current.entry.key
                && receipt
                    .namespace
                    .iter()
                    .map(String::as_str)
                    .eq(echo_agent::evolution::layer::WARM_NAMESPACE.iter().copied()),
            "learned-rule marker belongs to another promoted memory"
        );
        let (source, _) = split_promotion_marker(&current.entry.content)?;
        let memory_type = current.entry.meta.memory_type;
        let previous_rule = promoter.format_rule_text_from_parts(&source, memory_type);
        let replacement_rule = replacement
            .map(|content| promoter.validate_revised_rule(content, memory_type))
            .transpose()?;
        let replacement_memory = replacement.map(|content| {
            format!(
                "{}\n\n{}",
                content.trim_end(),
                promotion_marker(&promotion_id)
            )
        });
        let rules = read_optional_text(rules_path)?;
        ensure!(
            rule_block_matches(&rules, &promotion_id, Some(&previous_rule)),
            "linked learned rule changed; reload the memory and rule"
        );
        Ok(Self {
            memory_id: current.entry.key.clone(),
            version: current.generation,
            promotion_id,
            previous_rule,
            replacement_rule,
            replacement_memory,
            approval,
            created_at: Utc::now(),
            partial_rule_conflict: false,
        })
    }

    pub(super) fn claim(
        &self,
        operations: &dyn MutationOperationStore,
    ) -> anyhow::Result<MutationOperationRecord> {
        let payload = serde_json::to_value(self)?;
        let digest = self.request_digest()?;
        Ok(operations
            .claim(
                &self.approval.approval_id,
                RULE_EDIT_KIND,
                &self.memory_id,
                digest,
                &payload,
            )?
            .record()
            .clone())
    }

    pub(super) fn from_record(record: &MutationOperationRecord) -> anyhow::Result<Self> {
        let edit: Self = serde_json::from_value(record.payload.clone())?;
        ensure!(
            record.mutation_kind == RULE_EDIT_KIND
                && record.target_key == edit.memory_id
                && record.operation_id == edit.approval.approval_id
                && record.request_digest == edit.request_digest()?,
            "linked learned-rule edit does not match its durable intent"
        );
        Ok(edit)
    }

    fn request_digest(&self) -> anyhow::Result<[u8; 32]> {
        Ok(mutation_payload_digest(&serde_json::json!([
            self.memory_id,
            self.version,
            self.promotion_id,
            self.previous_rule,
            self.replacement_rule,
            self.replacement_memory,
            self.approval.approval_id
        ]))?)
    }

    pub(super) fn matches_request(
        &self,
        memory_id: &str,
        version: u64,
        action: ManagedMemoryAction,
        replacement: Option<&str>,
    ) -> anyhow::Result<bool> {
        let matches_action = match action {
            ManagedMemoryAction::Confirm => false,
            ManagedMemoryAction::Revise => {
                let content = self
                    .replacement_memory
                    .as_deref()
                    .map(split_promotion_marker)
                    .transpose()?;
                content.as_ref().map(|(source, _)| source.as_str()) == replacement
            }
            ManagedMemoryAction::Forget => self.replacement_memory.is_none(),
        };
        Ok(self.memory_id == memory_id && self.version == version && matches_action)
    }

    /// Replay only the previously approved local effects. A matching approval
    /// identifies a revision that reached the memory owner before a crash.
    pub(super) async fn settle_effects(
        &self,
        record: &MutationOperationRecord,
        operations: &dyn MutationOperationStore,
        manager: &MemoryLayerManager,
        rules_path: &Path,
        audit: &dyn ChangeLog,
    ) -> anyhow::Result<ManagedMemoryMutationStatus> {
        if record.phase == MutationPhase::Settled {
            return Ok(ManagedMemoryMutationStatus::Conflict);
        }
        let status = if self.partial_rule_conflict {
            ManagedMemoryMutationStatus::PartialRuleConflict
        } else if self.replacement_memory.is_some() {
            ManagedMemoryMutationStatus::Applied
        } else {
            ManagedMemoryMutationStatus::Deleted
        };
        if record.phase != MutationPhase::Prepared {
            return Ok(status);
        }
        if self.partial_rule_conflict {
            return self.settle_rule_conflict(record, operations, audit, true);
        }
        let current = manager.management_entry(&self.memory_id).await?;
        let memory_applied = match (&self.replacement_memory, &current) {
            (Some(replacement), Some(current)) => {
                current.entry.content == *replacement
                    && current.entry.meta.provenance.approval.as_ref() == Some(&self.approval)
            }
            (None, None) => true,
            _ => false,
        };
        let before_hash = digest_text(&self.previous_rule);
        let rules = read_optional_text(rules_path)?;
        let rule_applied =
            rule_block_matches(&rules, &self.promotion_id, self.replacement_rule.as_deref());
        if !memory_applied {
            if !rule_block_matches(&rules, &self.promotion_id, Some(&self.previous_rule)) {
                return self.settle_rule_conflict(record, operations, audit, false);
            }
            let result = if let Some(content) = &self.replacement_memory {
                manager
                    .revise_managed_memory(
                        &self.memory_id,
                        self.version,
                        content,
                        Some(self.approval.clone()),
                    )
                    .await
            } else {
                manager
                    .delete_managed_memory(&self.memory_id, self.version)
                    .await
                    .map(|_| ())
            };
            if let Err(error) = result {
                if is_stale_memory_proposal_error(&error) {
                    ensure!(
                        operations.complete(&record.operation_id)?,
                        "learned-rule edit phase changed"
                    );
                    return Ok(ManagedMemoryMutationStatus::Conflict);
                }
                // Input validation happens before a memory write. Close this
                // operation only when a settled read still sees its preimage.
                if matches!(error, echo_agent::error::ReactError::Config(_))
                    && manager
                        .management_entry(&self.memory_id)
                        .await?
                        .is_some_and(|entry| entry.generation == self.version)
                {
                    ensure!(
                        operations.complete(&record.operation_id)?,
                        "learned-rule edit phase changed"
                    );
                }
                return Err(error.into());
            }
        }
        if !rule_applied {
            // Re-read after the await to preserve external edits to other
            // blocks and reject changes to the block this user reviewed.
            let current_rules = read_optional_text(rules_path)?;
            if !rule_block_matches(
                &current_rules,
                &self.promotion_id,
                self.replacement_rule.as_deref(),
            ) {
                if !rule_block_matches(
                    &current_rules,
                    &self.promotion_id,
                    Some(&self.previous_rule),
                ) {
                    return self.settle_rule_conflict(record, operations, audit, true);
                }
                let updated = edit_rule_block(
                    &current_rules,
                    &self.promotion_id,
                    &before_hash,
                    self.replacement_rule.as_deref(),
                )?;
                InstructionProvider::save_agents_instructions_at(rules_path, &updated)?;
            }
        }
        audit.record_idempotent(ChangeEntry {
            change_id: record.operation_id.clone(),
            timestamp: self.created_at,
            entity_type: EntityType::Rule,
            entity_key: self.promotion_id.clone(),
            change_type: if self.replacement_rule.is_some() {
                ChangeType::Update
            } else {
                ChangeType::Delete
            },
            before: Some(serde_json::json!({ "sha256": before_hash })),
            after: self
                .replacement_rule
                .as_deref()
                .map(|rule| serde_json::json!({ "sha256": digest_text(rule) })),
            reason: "User updated the source memory in the Evolution panel".to_string(),
            trigger: RULE_EDIT_KIND.to_string(),
        })?;
        ensure!(
            operations.advance_phase(
                &record.operation_id,
                MutationPhase::Prepared,
                MutationPhase::EffectsApplied
            )?,
            "learned-rule edit phase changed"
        );
        Ok(status)
    }

    fn settle_rule_conflict(
        &self,
        record: &MutationOperationRecord,
        operations: &dyn MutationOperationStore,
        audit: &dyn ChangeLog,
        memory_applied: bool,
    ) -> anyhow::Result<ManagedMemoryMutationStatus> {
        if memory_applied && !self.partial_rule_conflict {
            let mut payload = record.payload.clone();
            payload["partial_rule_conflict"] = serde_json::Value::Bool(true);
            ensure!(
                operations.update_payload(
                    &record.operation_id,
                    MutationPhase::Prepared,
                    &payload
                )?,
                "learned-rule conflict phase changed"
            );
        }
        audit.record_idempotent(ChangeEntry {
            change_id: format!("{}:rule-conflict", record.operation_id),
            timestamp: self.created_at,
            entity_type: EntityType::Rule,
            entity_key: self.promotion_id.clone(),
            change_type: ChangeType::Update,
            before: Some(serde_json::json!({ "sha256": digest_text(&self.previous_rule) })),
            after: Some(serde_json::json!({
                "status": "conflict",
                "memory_applied": memory_applied,
                "memory_action": if self.replacement_rule.is_some() { "revise" } else { "forget" },
                "expected_rule_sha256": self.replacement_rule.as_deref().map(digest_text),
                "rule_effect": "preserved_external_edit",
            })),
            reason: "The linked learned rule was edited outside this operation".to_string(),
            trigger: RULE_EDIT_KIND.to_string(),
        })?;
        if memory_applied {
            ensure!(
                operations.advance_phase(
                    &record.operation_id,
                    MutationPhase::Prepared,
                    MutationPhase::EffectsApplied,
                )?,
                "learned-rule conflict phase changed"
            );
            Ok(ManagedMemoryMutationStatus::PartialRuleConflict)
        } else {
            ensure!(
                operations.complete(&record.operation_id)?,
                "learned-rule edit phase changed"
            );
            Ok(ManagedMemoryMutationStatus::Conflict)
        }
    }
}

pub(super) fn validate_memory_content(content: Option<&str>) -> anyhow::Result<&str> {
    let content = content
        .context("Memory revision content is required")?
        .trim();
    ensure!(
        !content.is_empty() && content.len() <= 64 * 1024,
        "Memory revision must contain 1 to 65536 bytes"
    );
    ensure!(
        !content.contains("<!-- PROMOTED_TO_RULE") && !content.contains("<!-- EKO_RULE_PROMOTION:"),
        "Memory revision contains a reserved learned-rule marker"
    );
    Ok(content)
}
