//! Skill lifecycle owner.
//!
//! Owns every Skill mutation the workspace review binding can trigger:
//! candidate draft generation, pinning, user-skill registration, inactivity
//! transitions, reviewed draft activation and the skill load policy consulted by
//! the prompt assembler. All durable mutations keep using the framework
//! `SkillMutationAuthority` (approval digest, request dedupe, prepared-batch
//! reconciliation and audit) - this module adds only the application-level
//! review scope, receipt projection and "reconcile before read" ordering.
//!
//! Before this split the same methods lived on `ReviewGenerationLease` inside
//! `review_integration.rs`, and the curated activation artifact builder lived
//! in `extension_control/policy.rs`; the receipt returned by the framework was
//! discarded in both places. `ReviewGenerationLease` keeps the old methods as
//! thin delegations so callers do not change.

use echo_agent::evolution::{
    DraftResult, SkillApprovalArtifact, SkillCandidate, SkillDraftGenerator, SkillFileMutation,
    SkillLifecycle, SkillMutationAuthority, SkillMutationKind, SkillMutationOutcome,
    SkillMutationReceipt, SkillMutationRequest,
};
use echo_agent::memory::{MemoryFilter, TypedMemoryStore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::review_integration::{ReviewGenerationLease, ReviewIntegration};

const SKILL_CANDIDATE_NAMESPACE: &[&str] = echo_agent::evolution::candidate::CANDIDATE_NAMESPACE;

/// Durable `mutation_kind` used by the framework `SkillMutationAuthority` for
/// its prepared Skill batches. The framework keeps this constant private; the
/// stored string is part of the persisted operation format, so reading it here
/// (only to skip opening a Skill authority when nothing is pending) is stable.
const SKILL_MUTATION_OPERATION_KIND: &str = "skill_mutation";

// ── Receipt and reviewed-draft types ─────────────────────────────────────

/// Outcome of one application-level Skill lifecycle action (C09 vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillMutationState {
    /// The durable mutation (curator and/or SKILL.md files) was applied now.
    Applied,
    /// The requested state already held (a retry of the same reviewed action).
    Unchanged,
    /// The reviewed state no longer matches the owner; nothing was written.
    Conflict,
    /// The request was rejected before a durable mutation was admitted.
    Rejected,
    /// The durable result could not be established; re-read the original receipt.
    Unknown,
}

/// Structured conflict of a reviewed Skill activation (zero-write).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillLifecycleConflict {
    pub code: String,
    pub reason: String,
}

/// Observable result of one Skill lifecycle action.
///
/// `receipt` is the framework [`SkillMutationReceipt`] (`request_id`,
/// `batch_id`, `generation`, `change_ids`, `approval_id`). It is present when
/// the framework reported `Applied`/`AlreadyApplied`; a state-based
/// `unchanged` replay after the first response was lost may not be able to
/// recover the original receipt (the framework exposes no history lookup), in
/// which case `receipt` is `None` while `mutation_state` stays `Unchanged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillLifecycleReceipt {
    pub request_id: String,
    pub mutation_state: SkillMutationState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<SkillMutationReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<SkillLifecycleConflict>,
    pub idempotent: bool,
}

impl SkillLifecycleReceipt {
    pub fn applied(request_id: String, receipt: SkillMutationReceipt) -> Self {
        Self {
            request_id,
            mutation_state: SkillMutationState::Applied,
            receipt: Some(receipt),
            conflict: None,
            idempotent: false,
        }
    }

    pub fn unchanged(request_id: String, receipt: Option<SkillMutationReceipt>) -> Self {
        Self {
            request_id,
            mutation_state: SkillMutationState::Unchanged,
            receipt,
            conflict: None,
            idempotent: true,
        }
    }

    pub fn conflict(request_id: String, code: &str, reason: impl Into<String>) -> Self {
        Self {
            request_id,
            mutation_state: SkillMutationState::Conflict,
            receipt: None,
            conflict: Some(SkillLifecycleConflict {
                code: code.to_string(),
                reason: reason.into(),
            }),
            idempotent: false,
        }
    }

    pub fn rejected(request_id: String, code: &str, reason: impl Into<String>) -> Self {
        Self {
            mutation_state: SkillMutationState::Rejected,
            conflict: Some(SkillLifecycleConflict {
                code: code.to_string(),
                reason: reason.into(),
            }),
            ..Self::conflict(request_id, code, "")
        }
    }
}

/// Digest-only file state of one Skill artifact (no content copy).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum SkillFileState {
    Absent,
    Present { sha256: String },
}

/// Pinned review scope of one Skill draft list/activation.
///
/// Mirrors [`super::rule_promoter::RuleReviewScope`]: the page witness is only
/// accepted against the same original workspace, database, generation and
/// review generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillReviewScope {
    pub workspace_id: String,
    pub workspace_generation: String,
    pub database_id: String,
    pub product_data_generation: String,
    pub review_generation: String,
    pub skills_path_sha256: String,
}

/// Page witness for activating exactly the draft the user reviewed.
///
/// The caller must pass the object returned by `list_skill_drafts` back
/// unchanged. `activate_reviewed_skill` re-reads candidate, draft, active file
/// and curator lifecycle, compares digests, and rejects a stale page before any
/// write. A changed candidate, a hand-edited draft or a hand-edited active file
/// therefore reports a conflict and preserves the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedSkillDraft {
    pub scope: SkillReviewScope,
    pub name: String,
    pub candidate_sha256: String,
    pub draft: SkillFileState,
    pub active: SkillFileState,
    pub lifecycle: SkillLifecycle,
}

/// Durable result of the curated Skill activation artifact step.
///
/// Replaces the private `CuratedSkillArtifactCommit` that used to live in
/// `extension_control/types.rs`; it now carries the framework receipt too.
#[derive(Debug, Clone)]
pub struct SkillActivationArtifact {
    pub active_path: PathBuf,
    pub load_root: PathBuf,
    pub idempotent: bool,
    pub mutation_state: SkillMutationState,
    pub receipt: Option<SkillMutationReceipt>,
}

// ── Small deterministic helpers ──────────────────────────────────────────

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn skill_draft_path(echo_agent_dir: &Path, name: &str) -> PathBuf {
    echo_agent_dir
        .join("skills")
        .join("_drafts")
        .join(name)
        .join("SKILL.md")
}

fn skill_active_path(echo_agent_dir: &Path, name: &str) -> PathBuf {
    echo_agent_dir.join("skills").join(name).join("SKILL.md")
}

fn file_state(path: &Path) -> Result<SkillFileState, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(SkillFileState::Present {
            sha256: sha256_hex(&bytes),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SkillFileState::Absent),
        Err(error) => Err(format!(
            "failed to read Skill artifact '{}': {error}",
            path.display()
        )),
    }
}

fn reviewed_skill_request_id(reviewed: &ReviewedSkillDraft) -> String {
    let identity = serde_json::to_string(&(
        &reviewed.scope,
        &reviewed.name,
        &reviewed.candidate_sha256,
        &reviewed.draft,
        &reviewed.active,
    ))
    .unwrap_or_default();
    format!("skill-activation-{}", sha256_hex(identity.as_bytes()))
}

fn reconcile_before_read(authority: &SkillMutationAuthority) -> Result<(), SkillLifecycleConflict> {
    authority.reconcile().map_err(|error| {
        let reason = error.to_string();
        let code = if reason.contains("is active") {
            "concurrent_operation"
        } else {
            "state_changed"
        };
        SkillLifecycleConflict {
            code: code.to_string(),
            reason,
        }
    })
}

// ── ReviewGenerationLease: existing Skill lifecycle methods ──────────────

impl ReviewGenerationLease {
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

    /// Generate a draft SKILL.md for one detected candidate.
    ///
    /// Reads the candidate again instead of trusting a page name; reconciles a
    /// previously prepared Skill mutation before deriving state, and treats
    /// "already a Draft with a draft file" as an idempotent unchanged retry
    /// (never overwriting a hand-edited draft).
    pub async fn generate_skill_draft(
        &self,
        name: &str,
        approver: &str,
    ) -> Result<echo_agent::evolution::DraftResult, String> {
        let (result, _receipt) = self.generate_skill_draft_receipted(name, approver).await?;
        Ok(result)
    }

    /// Receipt-carrying draft generation (new API for 07d; the legacy
    /// `generate_skill_draft` above keeps its signature).
    pub async fn generate_skill_draft_receipted(
        &self,
        name: &str,
        approver: &str,
    ) -> Result<(echo_agent::evolution::DraftResult, SkillLifecycleReceipt), String> {
        self.generate_draft_checked(name, approver, None).await
    }

    /// 页面审核过的候选摘要必须一直传递到原始 Skill 准备事务。
    pub async fn generate_reviewed_skill_draft(
        &self,
        reviewed: &ReviewedSkillDraft,
        approver: &str,
    ) -> Result<(DraftResult, SkillLifecycleReceipt), String> {
        if reviewed.scope != self.skill_review_scope()? {
            return Err("review scope changed".into());
        }
        self.generate_draft_checked(&reviewed.name, approver, Some(reviewed))
            .await
    }

    async fn generate_draft_checked(
        &self,
        name: &str,
        approver: &str,
        reviewed: Option<&ReviewedSkillDraft>,
    ) -> Result<(DraftResult, SkillLifecycleReceipt), String> {
        let typed_store = TypedMemoryStore::new(self.memory_store());
        let entry = typed_store
            .get_typed(SKILL_CANDIDATE_NAMESPACE, name)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("Skill candidate '{name}' not found"))?;
        let digest = sha256_hex(entry.content.as_bytes());
        if reviewed.is_some_and(|item| item.candidate_sha256 != digest) {
            return Err("candidate_changed: reviewed Skill candidate changed".into());
        }
        let candidate: echo_agent::evolution::SkillCandidate =
            serde_json::from_str(&entry.content).map_err(|error| error.to_string())?;
        if candidate.name != name {
            return Err("Skill candidate name does not match its store key".to_string());
        }
        let authority = self
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        reconcile_before_read(&authority).map_err(|conflict| conflict.reason)?;
        let state = authority
            .curator()
            .load_state()
            .map_err(|error| error.to_string())?;
        let echo_agent_dir = self.echo_agent_dir().to_path_buf();
        let draft_path = skill_draft_path(&echo_agent_dir, name);
        let draft_state = file_state(&draft_path)?;
        if reviewed.is_some_and(|item| item.draft != draft_state) {
            return Err("draft_changed: reviewed Skill draft changed".into());
        }
        if state
            .skills
            .get(name)
            .is_some_and(|meta| meta.lifecycle == SkillLifecycle::Draft)
            && matches!(draft_state, SkillFileState::Present { .. })
        {
            // A retry after a lost response (or a crash already reconciled
            // above) is already at the Draft state. Keep the existing bytes.
            let skill_md_path =
                SkillFileMutation::canonical_path(&draft_path).map_err(|e| e.to_string())?;
            let request_id = format!("skill-draft:{name}");
            return Ok((
                DraftResult {
                    name: name.to_string(),
                    skill_md_path,
                    created: false,
                },
                SkillLifecycleReceipt::unchanged(request_id, None),
            ));
        }
        let request_id = format!("skill-draft:{name}");
        let generator = SkillDraftGenerator::new(echo_agent_dir, authority.clone());
        let preview = generator
            .preview_generate_from_candidate(&candidate, request_id.clone())
            .await
            .map_err(|error| error.to_string())?;
        let approval = SkillApprovalArtifact::new(
            uuid::Uuid::new_v4().to_string(),
            &preview.preview.operation_digest,
            approver,
            chrono::Utc::now(),
        );
        let operations = self
            .receipt
            .binding
            .operations()
            .map_err(|err| err.to_string())?;
        let outcome = authority
            .apply_with_sqlite_prepare_check(preview.request, approval, &operations, |tx| {
                self.check_skill_candidate(tx, name, &digest, &draft_path, &draft_state)
            })
            .await
            .map_err(|err| err.to_string())?;
        let receipt = match outcome {
            SkillMutationOutcome::Applied(receipt) => {
                SkillLifecycleReceipt::applied(request_id, receipt)
            }
            SkillMutationOutcome::AlreadyApplied(receipt) => {
                SkillLifecycleReceipt::unchanged(request_id, Some(receipt))
            }
            SkillMutationOutcome::Conflict { reason } => {
                return Err(format!("state_changed: {reason}"));
            }
            outcome => return Err(format!("draft mutation did not apply: {outcome:?}")),
        };
        Ok((preview.result, receipt))
    }

    fn check_skill_candidate(
        &self,
        transaction: &echo_agent::sqlite::rusqlite::Transaction<'_>,
        name: &str,
        expected_candidate: &str,
        draft_path: &Path,
        expected_draft: &SkillFileState,
    ) -> Result<(), echo_agent::error::ReactError> {
        let memory = self.memory_store();
        let kv = memory
            .as_any()
            .and_then(|store| store.downcast_ref::<echo_agent::memory::SqliteMemoryKv>())
            .ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "reviewed Skill candidate requires the original SQLite memory owner".into(),
                )
            })?;
        let item = kv
            .read_in_transaction(transaction, SKILL_CANDIDATE_NAMESPACE, name)?
            .ok_or_else(|| {
                echo_agent::error::ReactError::Other(
                    "reviewed Skill candidate disappeared before prepare".into(),
                )
            })?;
        let candidate = echo_agent::memory::TypedMemoryEntry::from_store_item(item);
        if sha256_hex(candidate.content.as_bytes()) != expected_candidate
            || file_state(draft_path).map_err(echo_agent::error::ReactError::Other)?
                != *expected_draft
        {
            return Err(echo_agent::error::ReactError::Other(
                "reviewed Skill candidate or draft changed before prepare".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn apply_skill_state(
        authority: &SkillMutationAuthority,
        name: &str,
        kind: echo_agent::evolution::SkillMutationKind,
        reason: &str,
        approver: &str,
        before: echo_agent::evolution::CuratorState,
        after: echo_agent::evolution::CuratorState,
    ) -> Result<SkillMutationReceipt, String> {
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
            echo_agent::evolution::SkillMutationOutcome::Applied(receipt)
            | echo_agent::evolution::SkillMutationOutcome::AlreadyApplied(receipt) => Ok(receipt),
            outcome => Err(format!("Skill mutation did not settle: {outcome:?}")),
        }
    }

    pub async fn set_skill_pinned(
        &self,
        name: &str,
        pinned: bool,
        approver: &str,
    ) -> Result<(), String> {
        self.set_skill_pinned_receipted(name, pinned, approver)
            .await
            .map(|_| ())
    }

    /// Receipt-carrying pin/unpin (new API for 07d).
    pub async fn set_skill_pinned_receipted(
        &self,
        name: &str,
        pinned: bool,
        approver: &str,
    ) -> Result<SkillLifecycleReceipt, String> {
        let authority = self
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        reconcile_before_read(&authority).map_err(|conflict| conflict.reason)?;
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
            return Ok(SkillLifecycleReceipt::unchanged(
                format!("skill-pin:{name}:{pinned}"),
                None,
            ));
        }
        meta.pinned = pinned;
        meta.last_modified_at = chrono::Utc::now();
        let receipt = Self::apply_skill_state(
            &authority,
            name,
            echo_agent::evolution::SkillMutationKind::Touch,
            if pinned { "pin Skill" } else { "unpin Skill" },
            approver,
            before,
            after,
        )
        .await?;
        Ok(SkillLifecycleReceipt::applied(
            receipt.request_id.clone(),
            receipt,
        ))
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
        reconcile_before_read(&authority).map_err(|conflict| conflict.reason)?;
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
        let _receipt = Self::apply_skill_state(
            &authority,
            name,
            echo_agent::evolution::SkillMutationKind::Promote,
            "register user Skill",
            approver,
            before,
            after,
        )
        .await?;
        Ok(())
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
        reconcile_before_read(&authority).map_err(|conflict| conflict.reason)?;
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
            let _receipt = Self::apply_skill_state(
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
}

// ── Reviewed Skill draft scope and activation (new 08a API) ──────────────

impl ReviewGenerationLease {
    /// Current pinned review scope for Skill draft listing/activation.
    pub fn skill_review_scope(&self) -> Result<SkillReviewScope, String> {
        let binding = &self.receipt.binding;
        let owner = binding
            .evolution
            .as_ref()
            .ok_or_else(|| "Skill review requires an injected EvolutionStore".to_string())?;
        let database = owner.database();
        let skills_root = binding.echo_agent_dir.join("skills");
        Ok(SkillReviewScope {
            workspace_id: binding.authority_scope.clone(),
            workspace_generation: binding.workspace_generation.clone(),
            database_id: database.database_id().to_owned(),
            product_data_generation: database.product_data_generation().to_owned(),
            review_generation: binding.generation.to_string(),
            skills_path_sha256: hex::encode(Sha256::digest(
                skills_root.as_os_str().as_encoded_bytes(),
            )),
        })
    }

    /// List Skill candidates with the digests of the files the user sees.
    ///
    /// Read errors are returned (never folded into an empty list). The order is
    /// stable (candidate key ascending) so two renders produce the same page.
    pub async fn list_skill_drafts(&self) -> Result<Vec<ReviewedSkillDraft>, String> {
        let scope = self.skill_review_scope()?;
        let authority = self
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        let state = authority
            .curator()
            .load_state()
            .map_err(|error| error.to_string())?;
        let typed_store = TypedMemoryStore::new(self.memory_store());
        let entries = typed_store
            .list_typed(SKILL_CANDIDATE_NAMESPACE, &MemoryFilter::new())
            .await
            .map_err(|error| error.to_string())?;
        let echo_agent_dir = self.echo_agent_dir().to_path_buf();
        let mut items = Vec::with_capacity(entries.len());
        for entry in entries {
            let name = entry.key.clone();
            let draft = file_state(&skill_draft_path(&echo_agent_dir, &name))?;
            let active = file_state(&skill_active_path(&echo_agent_dir, &name))?;
            let lifecycle = state
                .skills
                .get(&name)
                .map(|meta| meta.lifecycle)
                .unwrap_or(SkillLifecycle::Candidate);
            items.push(ReviewedSkillDraft {
                scope: scope.clone(),
                name,
                candidate_sha256: sha256_hex(entry.content.as_bytes()),
                draft,
                active,
                lifecycle,
            });
        }
        items.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(items)
    }

    /// Reconcile a Skill mutation that was prepared before a crash/interruption.
    ///
    /// Only opens a `SkillMutationAuthority` when a prepared Skill batch
    /// actually exists: opening a fresh authority would bind its ChangeLog
    /// marker and change the audit footprint of unrelated review recovery.
    pub fn reconcile_skill_operations(&self) -> Result<(), String> {
        let operations = self
            .receipt
            .binding
            .operations()
            .map_err(|error| error.to_string())?;
        let pending = operations
            .pending(Some(SKILL_MUTATION_OPERATION_KIND))
            .map_err(|error| error.to_string())?;
        if pending.is_empty() {
            return Ok(());
        }
        let authority = self
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        authority.reconcile().map_err(|error| error.to_string())
    }

    /// Activate exactly the reviewed draft, or report a zero-write conflict.
    ///
    /// Order: validate pinned scope -> reconcile an interrupted Skill batch ->
    /// re-read candidate/draft/active/curator state -> compare with the reviewed
    /// digests -> apply through `SkillMutationAuthority` with a deterministic
    /// request id. Already-active matching state is an idempotent `Unchanged`;
    /// a changed candidate/draft/active file or lifecycle is a `Conflict`
    /// without touching any file, curator state or audit row.
    ///
    /// Runtime loading (`enable_application_skill`) stays with the extension
    /// controller, which consumes the returned receipt as `mutation_state`.
    pub async fn activate_reviewed_skill(
        &self,
        reviewed: &ReviewedSkillDraft,
        approver: &str,
    ) -> SkillLifecycleReceipt {
        let request_id = reviewed_skill_request_id(reviewed);
        let conflict_request_id = request_id.clone();
        let conflict = move |code: &str, reason: String| {
            SkillLifecycleReceipt::conflict(conflict_request_id.clone(), code, reason)
        };
        let scope = match self.skill_review_scope() {
            Ok(scope) => scope,
            Err(error) => return conflict("scope_mismatch", error),
        };
        if scope != reviewed.scope {
            return conflict(
                "scope_mismatch",
                "Skill review scope changed; reload the draft list".to_string(),
            );
        }
        let authority = match self.skill_mutation_authority() {
            Ok(authority) => authority,
            Err(error) => return conflict("state_changed", error.to_string()),
        };
        if let Err(conflict_value) = reconcile_before_read(&authority) {
            return SkillLifecycleReceipt::conflict(
                request_id.clone(),
                &conflict_value.code,
                conflict_value.reason,
            );
        }
        let typed_store = TypedMemoryStore::new(self.memory_store());
        let entry = match typed_store
            .get_typed(SKILL_CANDIDATE_NAMESPACE, &reviewed.name)
            .await
        {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                return conflict(
                    "candidate_changed",
                    "Skill candidate no longer exists; reload the draft list".to_string(),
                );
            }
            Err(error) => return conflict("state_changed", error.to_string()),
        };
        if sha256_hex(entry.content.as_bytes()) != reviewed.candidate_sha256 {
            return conflict(
                "candidate_changed",
                "Skill candidate changed since it was shown; reload the draft list".to_string(),
            );
        }
        let echo_agent_dir = self.echo_agent_dir().to_path_buf();
        let draft_path = skill_draft_path(&echo_agent_dir, &reviewed.name);
        let active_path = skill_active_path(&echo_agent_dir, &reviewed.name);
        let draft_state = match file_state(&draft_path) {
            Ok(state) => state,
            Err(error) => return conflict("state_changed", error),
        };
        if draft_state != reviewed.draft {
            return conflict(
                "draft_changed",
                "Skill draft changed since it was shown; review it again".to_string(),
            );
        }
        let state = match authority.curator().load_state() {
            Ok(state) => state,
            Err(error) => return conflict("state_changed", error.to_string()),
        };
        let current_lifecycle = state.skills.get(&reviewed.name).map(|meta| meta.lifecycle);
        if current_lifecycle == Some(SkillLifecycle::Active) {
            let active_state = match file_state(&active_path) {
                Ok(state) => state,
                Err(error) => return conflict("state_changed", error),
            };
            if active_state == draft_state && active_state != SkillFileState::Absent {
                return SkillLifecycleReceipt::unchanged(request_id, None);
            }
            return conflict(
                "state_changed",
                "Skill is already active with different content; reload before retrying"
                    .to_string(),
            );
        }
        if current_lifecycle != Some(SkillLifecycle::Draft) {
            return conflict(
                "state_changed",
                "Skill draft is no longer in the Draft lifecycle; reload the draft list"
                    .to_string(),
            );
        }
        let active_state = match file_state(&active_path) {
            Ok(state) => state,
            Err(error) => return conflict("state_changed", error),
        };
        if active_state != reviewed.active {
            return conflict(
                "active_changed",
                "Active Skill artifact changed since it was shown; it was preserved".to_string(),
            );
        }
        if active_state != SkillFileState::Absent && active_state != draft_state {
            // A differing Active artifact is never overwritten, even when the
            // page witness was listed after the manual edit.
            return conflict(
                "active_changed",
                "Active Skill artifact differs from the draft; the original file was preserved"
                    .to_string(),
            );
        }
        let draft_bytes = match std::fs::read(&draft_path) {
            Ok(bytes) => bytes,
            Err(error) => return conflict("state_changed", error.to_string()),
        };
        if (SkillFileState::Present {
            sha256: sha256_hex(&draft_bytes),
        }) != reviewed.draft
        {
            return conflict(
                "draft_changed",
                "Skill draft changed while preparing activation".to_owned(),
            );
        }
        let active_before = match &active_state {
            SkillFileState::Present { .. } => match std::fs::read(&active_path) {
                Ok(bytes) => Some(bytes),
                Err(error) => return conflict("state_changed", error.to_string()),
            },
            SkillFileState::Absent => None,
        };
        let files = if active_state == draft_state {
            Vec::new()
        } else {
            match SkillFileMutation::new(&active_path, active_before, Some(draft_bytes)) {
                Ok(file) => vec![file],
                Err(error) => return conflict("rejected", error.to_string()),
            }
        };
        let active_path = match SkillFileMutation::canonical_path(&active_path) {
            Ok(path) => path,
            Err(error) => return conflict("rejected", error.to_string()),
        };
        let before = state;
        let mut after = before.clone();
        let Some(meta) = after.skills.get_mut(&reviewed.name) else {
            return conflict(
                "state_changed",
                "Skill disappeared from curator state; reload the draft list".to_string(),
            );
        };
        meta.lifecycle = SkillLifecycle::Active;
        meta.path = Some(active_path);
        meta.last_modified_at = chrono::Utc::now();
        let request = SkillMutationRequest {
            request_id: request_id.clone(),
            entity_key: reviewed.name.clone(),
            kind: SkillMutationKind::Promote,
            reason: "user activated the reviewed curated Skill draft".to_string(),
            files,
            curator_before: before,
            curator_after: after,
            rollback_of: None,
        };
        let preview = match authority.preview(&request) {
            Ok(preview) => preview,
            Err(error) => return conflict("state_changed", error.to_string()),
        };
        let approval = SkillApprovalArtifact::new(
            uuid::Uuid::new_v4().to_string(),
            preview.operation_digest,
            approver,
            chrono::Utc::now(),
        );
        let operations = match self.receipt.binding.operations() {
            Ok(operations) => operations,
            Err(error) => return conflict("state_changed", error.to_string()),
        };
        let applied = authority
            .apply_with_sqlite_prepare_check(request, approval, &operations, |transaction| {
                self.check_skill_candidate(
                    transaction,
                    &reviewed.name,
                    &reviewed.candidate_sha256,
                    &draft_path,
                    &reviewed.draft,
                )
            })
            .await;
        match applied {
            Ok(SkillMutationOutcome::Applied(receipt)) => {
                SkillLifecycleReceipt::applied(request_id, receipt)
            }
            Ok(SkillMutationOutcome::AlreadyApplied(receipt)) => {
                SkillLifecycleReceipt::unchanged(request_id, Some(receipt))
            }
            Ok(SkillMutationOutcome::Conflict { reason }) => conflict("state_changed", reason),
            Ok(SkillMutationOutcome::HistoryUnavailable { reason }) => conflict("unknown", reason),
            Err(error) => conflict("unknown", error.to_string()),
        }
    }
}

// ── Skill load policy (moved from review_integration.rs) ─────────────────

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

// ── Auto-draft helper used by run_review_inner ───────────────────────────

/// Generate one draft for an auto-draft policy decision.
///
/// The configured policy authorizes this exact preview digest; it never writes
/// curator state or files directly.
pub(crate) async fn auto_generate_draft(
    echo_agent_dir: &Path,
    authority: Arc<SkillMutationAuthority>,
    candidate: &SkillCandidate,
) -> Result<DraftResult, String> {
    let generator = SkillDraftGenerator::new(echo_agent_dir.to_path_buf(), authority);
    let preview = generator
        .preview_generate_from_candidate(candidate, uuid::Uuid::new_v4().to_string())
        .await
        .map_err(|error| error.to_string())?;
    let approval = SkillApprovalArtifact::new(
        uuid::Uuid::new_v4().to_string(),
        &preview.preview.operation_digest,
        "eko:configured-auto-draft",
        chrono::Utc::now(),
    );
    generator
        .generate_from_preview(preview, approval)
        .await
        .map_err(|error| error.to_string())
}

// ── Curated Skill activation artifact (moved from extension_control) ─────

/// Promote one curated Draft Skill into its Active artifact through
/// `SkillMutationAuthority` and report the framework receipt.
///
/// Keeps the existing conflict rules: an `Active` Skill is an idempotent
/// no-op; a different file already present at the active path is never
/// overwritten; the draft is read only after an interrupted Skill batch was
/// reconciled.
pub(crate) async fn activate_curated_skill_artifact(
    echo_agent_dir: PathBuf,
    name: &str,
    authority: Arc<SkillMutationAuthority>,
) -> Result<SkillActivationArtifact, String> {
    let name_path = std::path::Path::new(name);
    if name.trim().is_empty()
        || name_path
            .file_name()
            .is_none_or(|component| component != std::ffi::OsStr::new(name))
    {
        return Err("curated Skill name must be one non-empty path component".to_string());
    }
    reconcile_before_read(&authority).map_err(|conflict| conflict.reason)?;
    let curator = authority.curator();
    let state = curator.load_state().map_err(|error| error.to_string())?;
    let lifecycle = state
        .skills
        .get(name)
        .map(|metadata| metadata.lifecycle)
        .ok_or_else(|| format!("Skill '{name}' was not found in curator state"))?;
    let draft_path = echo_agent_dir
        .join("skills")
        .join("_drafts")
        .join(name)
        .join("SKILL.md");
    let active_path = echo_agent_dir.join("skills").join(name).join("SKILL.md");
    let load_root = echo_agent_dir.join("skills");

    if lifecycle == echo_agent::evolution::SkillLifecycle::Active {
        if !active_path.is_file() {
            return Err(format!(
                "Skill '{name}' is Active but its artifact is missing at {}",
                active_path.display()
            ));
        }
        return Ok(SkillActivationArtifact {
            active_path,
            load_root,
            idempotent: true,
            mutation_state: SkillMutationState::Unchanged,
            receipt: None,
        });
    }
    if lifecycle != echo_agent::evolution::SkillLifecycle::Draft {
        return Err(format!(
            "Skill '{name}' is in {lifecycle:?} state and cannot be promoted"
        ));
    }

    let draft = std::fs::read(&draft_path).map_err(|error| {
        format!(
            "failed to read curated Skill draft '{}': {error}",
            draft_path.display()
        )
    })?;
    let existing = match std::fs::read(&active_path) {
        Ok(existing) if existing == draft => Some(existing),
        Ok(_) => {
            return Err(format!(
                "refusing to overwrite a different active Skill artifact at {}",
                active_path.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!(
                "failed to inspect active Skill artifact '{}': {error}",
                active_path.display()
            ));
        }
    };
    let mut after = state.clone();
    let metadata = after
        .skills
        .get_mut(name)
        .ok_or_else(|| format!("Skill '{name}' disappeared from curator state"))?;
    metadata.lifecycle = echo_agent::evolution::SkillLifecycle::Active;
    metadata.path = Some(
        echo_agent::evolution::SkillFileMutation::canonical_path(&active_path)
            .map_err(|error| format!("invalid active Skill path: {error}"))?,
    );
    metadata.last_modified_at = chrono::Utc::now();
    let files = if existing.is_some() {
        Vec::new()
    } else {
        vec![
            echo_agent::evolution::SkillFileMutation::new(&active_path, None, Some(draft))
                .map_err(|error| format!("failed to prepare Skill artifact: {error}"))?,
        ]
    };
    let request = echo_agent::evolution::SkillMutationRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        entity_key: name.to_string(),
        kind: echo_agent::evolution::SkillMutationKind::Promote,
        reason: "user requested curated Skill publication".to_string(),
        files,
        curator_before: state,
        curator_after: after,
        rollback_of: None,
    };
    let preview = authority
        .preview(&request)
        .map_err(|error| format!("failed to preview Skill promotion: {error}"))?;
    let approval = echo_agent::evolution::SkillApprovalArtifact::new(
        uuid::Uuid::new_v4().to_string(),
        preview.operation_digest,
        "eko:user-publish-curated-skill",
        chrono::Utc::now(),
    );
    match authority
        .apply(request, approval)
        .await
        .map_err(|error| error.to_string())?
    {
        echo_agent::evolution::SkillMutationOutcome::Applied(receipt) => {
            Ok(SkillActivationArtifact {
                active_path,
                load_root,
                idempotent: false,
                mutation_state: SkillMutationState::Applied,
                receipt: Some(receipt),
            })
        }
        echo_agent::evolution::SkillMutationOutcome::AlreadyApplied(receipt) => {
            Ok(SkillActivationArtifact {
                active_path,
                load_root,
                idempotent: true,
                mutation_state: SkillMutationState::Unchanged,
                receipt: Some(receipt),
            })
        }
        outcome => Err(format!(
            "Skill '{name}' promotion did not settle: {outcome:?}"
        )),
    }
}

// ── Test-only SQLite authority helper (kept reachable by old path) ───────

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
        super::review_integration::curator_with_database(
            database,
            &crate::state::business_schema::business_scope_id(database),
        ),
        change_log,
        store.operations_arc(),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::evolution::SkillMeta;
    use echo_agent::memory::Store;
    use echo_agent::memory::{MemoryMeta, MemorySource, MemoryType};

    fn skill_test_owner(
        root: &Path,
        scope: &str,
    ) -> anyhow::Result<(
        Arc<dyn Store>,
        Arc<super::super::sqlite_ops::EvolutionStore>,
    )> {
        std::fs::create_dir_all(root)?;
        let database = crate::state::sqlite::open_workspace_database(
            &root.join("skill-fixture.sqlite"),
            "skill-test-generation",
            scope,
        )?;
        let store = echo_agent::memory::SqliteMemoryKv::new(database.clone(), scope)?;
        Ok((
            Arc::new(store),
            Arc::new(super::super::sqlite_ops::EvolutionStore::new(
                database, scope,
            )?),
        ))
    }

    fn skill_test_lease() -> Result<
        (
            tempfile::TempDir,
            PathBuf,
            Arc<super::super::sqlite_ops::EvolutionStore>,
            ReviewGenerationLease,
        ),
        String,
    > {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let echo_dir = temp.path().join("workspace/.echo");
        std::fs::create_dir_all(&echo_dir).map_err(|error| error.to_string())?;
        let (store, owner) = skill_test_owner(&echo_dir, "global").map_err(|e| e.to_string())?;
        let integration = ReviewIntegration::new(
            echo_agent::evolution::ReviewConfig::default(),
            echo_dir.clone(),
            store,
        )
        .with_evolution_store(owner.clone());
        let lease = integration
            .lease_generation()
            .map_err(|error| error.to_string())?;
        Ok((temp, echo_dir, owner, lease))
    }

    async fn seed_candidate_and_draft(
        lease: &ReviewGenerationLease,
        echo_agent_dir: &Path,
        name: &str,
    ) -> Result<(), String> {
        let candidate = SkillCandidate {
            name: name.to_string(),
            description: "fixture candidate".to_string(),
            trigger_patterns: vec!["demo".to_string()],
            tool_sequence: vec!["bash".to_string()],
            sample_count: 3,
            confidence: 0.9,
            topic: name.to_string(),
            source_type: MemoryType::WorkflowPattern,
            created_at: chrono::Utc::now(),
        };
        let content = serde_json::to_string(&candidate).map_err(|error| error.to_string())?;
        TypedMemoryStore::new(lease.memory_store())
            .put_typed(
                SKILL_CANDIDATE_NAMESPACE,
                name,
                &content,
                MemoryMeta::new(
                    MemoryType::WorkflowPattern,
                    MemorySource::ExplicitSave,
                    "skill-test",
                ),
            )
            .await
            .map_err(|error| error.to_string())?;

        let draft_path = skill_draft_path(echo_agent_dir, name);
        if let Some(parent) = draft_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(
            &draft_path,
            "---\nname: demo\ndescription: fixture\n---\nbody\n",
        )
        .map_err(|error| error.to_string())?;

        let authority = lease
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        let before = authority
            .curator()
            .load_state()
            .map_err(|error| error.to_string())?;
        let now = chrono::Utc::now();
        let mut after = before.clone();
        after.skills.insert(
            name.to_string(),
            SkillMeta {
                name: name.to_string(),
                path: Some(
                    SkillFileMutation::canonical_path(&draft_path)
                        .map_err(|error| error.to_string())?,
                ),
                lifecycle: SkillLifecycle::Draft,
                created_at: now,
                last_used_at: now,
                last_modified_at: now,
                pinned: false,
                agent_created: true,
                superseded_by: None,
            },
        );
        let request = SkillMutationRequest {
            request_id: format!("seed-draft-{name}"),
            entity_key: name.to_string(),
            kind: SkillMutationKind::Draft,
            reason: "seed Draft fixture".to_string(),
            files: Vec::new(),
            curator_before: before,
            curator_after: after,
            rollback_of: None,
        };
        let preview = authority.preview(&request).map_err(|e| e.to_string())?;
        let approval = SkillApprovalArtifact::new(
            format!("seed-approval-{name}"),
            preview.operation_digest,
            "test",
            chrono::Utc::now(),
        );
        match authority
            .apply(request, approval)
            .await
            .map_err(|error| error.to_string())?
        {
            SkillMutationOutcome::Applied(_) | SkillMutationOutcome::AlreadyApplied(_) => Ok(()),
            outcome => Err(format!("seed Draft did not settle: {outcome:?}")),
        }
    }

    fn skill_mutation_rows(owner: &super::super::sqlite_ops::EvolutionStore) -> usize {
        owner
            .operations()
            .history("skill_mutation")
            .map(|rows| rows.len())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn reviewed_generation_keeps_original_candidate_guard_and_returns_real_receipt()
    -> Result<(), String> {
        let (_temp, echo_dir, owner, lease) = skill_test_lease()?;
        let name = "candidate-draft";
        seed_candidate_and_draft(&lease, &echo_dir, name).await?;
        let path = skill_draft_path(&echo_dir, name);
        std::fs::remove_file(&path).map_err(|error| error.to_string())?;
        let reviewed = lease
            .list_skill_drafts()
            .await?
            .into_iter()
            .find(|item| item.name == name)
            .ok_or("candidate missing")?;
        let before = skill_mutation_rows(&owner);
        let (result, receipt) = lease
            .generate_reviewed_skill_draft(&reviewed, "eko:test")
            .await?;
        assert!(result.created && path.is_file() && receipt.receipt.is_some());
        assert_eq!(receipt.mutation_state, SkillMutationState::Applied);
        assert_eq!(skill_mutation_rows(&owner), before.saturating_add(1));
        let (_, retry) = lease
            .generate_skill_draft_receipted(name, "eko:test")
            .await?;
        assert!(retry.idempotent);
        assert_eq!(skill_mutation_rows(&owner), before.saturating_add(1));
        Ok(())
    }

    #[tokio::test]
    async fn skill_activation_retry_is_idempotent_and_reports_receipt() -> Result<(), String> {
        let (_temp, echo_dir, owner, lease) = skill_test_lease()?;
        seed_candidate_and_draft(&lease, &echo_dir, "retry-skill").await?;
        let rows_before = skill_mutation_rows(&owner);
        assert_eq!(rows_before, 1, "seed Draft should be one Skill batch");

        let drafts = lease.list_skill_drafts().await?;
        let reviewed = drafts
            .iter()
            .find(|item| item.name == "retry-skill")
            .ok_or_else(|| "candidate missing from reviewed Skill drafts".to_string())?
            .clone();

        let first = lease
            .activate_reviewed_skill(&reviewed, "eko:test-user")
            .await;
        assert_eq!(first.mutation_state, SkillMutationState::Applied);
        let receipt = first
            .receipt
            .clone()
            .ok_or_else(|| "missing Skill receipt".to_string())?;
        assert!(!receipt.batch_id.is_empty());
        assert!(!receipt.approval_id.is_empty());
        assert!(!receipt.request_id.is_empty());
        assert!(!receipt.change_ids.is_empty());
        let rows_after_first = skill_mutation_rows(&owner);
        assert_eq!(rows_after_first, rows_before + 1);
        let draft_state = file_state(&skill_draft_path(&echo_dir, "retry-skill"))?;
        let active_state = file_state(&skill_active_path(&echo_dir, "retry-skill"))?;
        assert_eq!(active_state, draft_state);

        let replay = lease
            .activate_reviewed_skill(&reviewed, "eko:test-user")
            .await;
        assert_eq!(replay.mutation_state, SkillMutationState::Unchanged);
        assert!(replay.idempotent);
        assert_eq!(
            skill_mutation_rows(&owner),
            rows_after_first,
            "idempotent retry must not create a second Skill batch"
        );
        assert_eq!(
            file_state(&skill_active_path(&echo_dir, "retry-skill"))?,
            active_state,
            "retry must not rewrite the active artifact"
        );
        Ok(())
    }

    #[tokio::test]
    async fn skill_activation_preserves_manually_edited_active_file() -> Result<(), String> {
        let (_temp, echo_dir, owner, lease) = skill_test_lease()?;
        seed_candidate_and_draft(&lease, &echo_dir, "hand-edit-skill").await?;
        let reviewed = lease
            .list_skill_drafts()
            .await?
            .into_iter()
            .find(|item| item.name == "hand-edit-skill")
            .ok_or_else(|| "candidate missing".to_string())?;
        let rows_before = skill_mutation_rows(&owner);

        let active_path = skill_active_path(&echo_dir, "hand-edit-skill");
        if let Some(parent) = active_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let hand_edited = b"hand edited active skill\n";
        std::fs::write(&active_path, hand_edited).map_err(|error| error.to_string())?;

        let outcome = lease
            .activate_reviewed_skill(&reviewed, "eko:test-user")
            .await;
        assert_eq!(outcome.mutation_state, SkillMutationState::Conflict);
        let conflict = outcome
            .conflict
            .ok_or_else(|| "missing conflict".to_string())?;
        assert_eq!(conflict.code, "active_changed");
        assert_eq!(
            std::fs::read(&active_path).map_err(|e| e.to_string())?,
            hand_edited
        );
        assert_eq!(skill_mutation_rows(&owner), rows_before);
        let authority = lease
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        assert_eq!(
            authority
                .curator()
                .load_state()
                .map_err(|e| e.to_string())?
                .skills
                .get("hand-edit-skill")
                .map(|meta| meta.lifecycle),
            Some(SkillLifecycle::Draft),
            "hand edit must keep the Draft lifecycle"
        );
        Ok(())
    }

    #[tokio::test]
    async fn skill_activation_rejects_changed_draft_or_candidate_without_writes()
    -> Result<(), String> {
        for (field, expected_code) in [
            ("candidate", "candidate_changed"),
            ("draft", "draft_changed"),
        ] {
            let (_temp, echo_dir, owner, lease) = skill_test_lease()?;
            seed_candidate_and_draft(&lease, &echo_dir, "changed-skill").await?;
            let reviewed = lease
                .list_skill_drafts()
                .await?
                .into_iter()
                .find(|item| item.name == "changed-skill")
                .ok_or_else(|| "candidate missing".to_string())?;
            let rows_before = skill_mutation_rows(&owner);
            let active_before = file_state(&skill_active_path(&echo_dir, "changed-skill"))?;
            if field == "candidate" {
                let mut candidate: SkillCandidate = serde_json::from_str(
                    &TypedMemoryStore::new(lease.memory_store())
                        .get_typed(SKILL_CANDIDATE_NAMESPACE, "changed-skill")
                        .await
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| "candidate missing".to_string())?
                        .content,
                )
                .map_err(|e| e.to_string())?;
                candidate.description = "changed after review".to_string();
                TypedMemoryStore::new(lease.memory_store())
                    .put_typed(
                        SKILL_CANDIDATE_NAMESPACE,
                        "changed-skill",
                        &serde_json::to_string(&candidate).map_err(|e| e.to_string())?,
                        MemoryMeta::new(
                            MemoryType::WorkflowPattern,
                            MemorySource::ExplicitSave,
                            "skill-test",
                        ),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
            } else {
                let draft_path = skill_draft_path(&echo_dir, "changed-skill");
                std::fs::write(&draft_path, "---\nname: demo\n---\nchanged after review\n")
                    .map_err(|error| error.to_string())?;
            }
            assert!(
                lease
                    .generate_reviewed_skill_draft(&reviewed, "eko:test-user")
                    .await
                    .is_err_and(|err| err.contains(expected_code))
            );
            assert_eq!(skill_mutation_rows(&owner), rows_before);
            let outcome = lease
                .activate_reviewed_skill(&reviewed, "eko:test-user")
                .await;
            assert_eq!(
                outcome.mutation_state,
                SkillMutationState::Conflict,
                "{field}"
            );
            let conflict = outcome
                .conflict
                .ok_or_else(|| "missing conflict".to_string())?;
            assert_eq!(conflict.code, expected_code, "{field}");
            assert_eq!(
                skill_mutation_rows(&owner),
                rows_before,
                "{field} conflict must not create a Skill batch"
            );
            assert_eq!(
                file_state(&skill_active_path(&echo_dir, "changed-skill"))?,
                active_before,
                "{field} conflict must not write the active artifact"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn pending_skill_operation_is_reconciled_before_activation_reads_state()
    -> Result<(), String> {
        let (_temp, echo_dir, owner, lease) = skill_test_lease()?;
        seed_candidate_and_draft(&lease, &echo_dir, "pending-skill").await?;
        let reviewed = lease
            .list_skill_drafts()
            .await?
            .into_iter()
            .find(|item| item.name == "pending-skill")
            .ok_or_else(|| "candidate missing".to_string())?;
        let rows_before = skill_mutation_rows(&owner);

        // Persist the exact reviewed activation as a prepared batch (the state a
        // crash after Skill preparation would leave), without applying it.
        let authority = lease
            .skill_mutation_authority()
            .map_err(|error| error.to_string())?;
        let state = authority
            .curator()
            .load_state()
            .map_err(|error| error.to_string())?;
        let draft_path = skill_draft_path(&echo_dir, "pending-skill");
        let active_path = skill_active_path(&echo_dir, "pending-skill");
        let draft_bytes = std::fs::read(&draft_path).map_err(|error| error.to_string())?;
        let mut after = state.clone();
        let meta = after
            .skills
            .get_mut("pending-skill")
            .ok_or_else(|| "skill missing".to_string())?;
        meta.lifecycle = SkillLifecycle::Active;
        meta.path =
            Some(SkillFileMutation::canonical_path(&active_path).map_err(|e| e.to_string())?);
        meta.last_modified_at = chrono::Utc::now();
        let request = SkillMutationRequest {
            request_id: reviewed_skill_request_id(&reviewed),
            entity_key: "pending-skill".to_string(),
            kind: SkillMutationKind::Promote,
            reason: "pending Skill activation".to_string(),
            files: vec![
                SkillFileMutation::new(&active_path, None, Some(draft_bytes))
                    .map_err(|e| e.to_string())?,
            ],
            curator_before: state,
            curator_after: after,
            rollback_of: None,
        };
        let preview = authority.preview(&request).map_err(|e| e.to_string())?;
        let approval = SkillApprovalArtifact::new(
            "pending-approval".to_string(),
            preview.operation_digest,
            "test",
            chrono::Utc::now(),
        );
        let batch_id = "pending-skill-batch".to_string();
        let payload = serde_json::json!({
            "authority_id": authority.audit_authority_id(),
            "batch": {
                "id": batch_id,
                "request": request,
                "approval": approval,
                "audits": [],
                "rollback_of": null,
            }
        });
        let digest =
            echo_agent::evolution::mutation_payload_digest(&payload).map_err(|e| e.to_string())?;
        assert!(
            owner
                .operations()
                .prepare(
                    &batch_id,
                    "skill_mutation",
                    "pending-skill",
                    digest,
                    &payload,
                )
                .map_err(|error| error.to_string())?,
            "pending Skill batch must be admitted"
        );

        let outcome = lease
            .activate_reviewed_skill(&reviewed, "eko:test-user")
            .await;
        assert_eq!(outcome.mutation_state, SkillMutationState::Unchanged);
        assert_eq!(
            skill_mutation_rows(&owner),
            rows_before + 1,
            "recovery must finish the original batch and not add another"
        );
        let active_state = file_state(&active_path)?;
        assert_eq!(
            active_state,
            file_state(&draft_path)?,
            "the original prepared file must be projected"
        );
        assert_eq!(
            authority
                .curator()
                .load_state()
                .map_err(|e| e.to_string())?
                .skills
                .get("pending-skill")
                .map(|meta| meta.lifecycle),
            Some(SkillLifecycle::Active),
            "reconciliation must publish the reviewed curator state"
        );
        Ok(())
    }
}
