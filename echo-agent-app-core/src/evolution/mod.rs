//! Product-layer evolution integration.
//!
//! Bridges analysis-only framework reviewers into EKO's workspace-scoped
//! Review Inbox. Semantic mutations require an explicit inbox action; scheduled
//! deterministic maintenance remains owned by Dreaming.

pub mod background_review_owner;
pub mod dashboard;
pub mod evidence;
pub mod hook_fire;
mod managed_memory;
pub mod projection;
pub mod recovery;
pub mod review_integration;
pub mod rule_promoter;
pub mod skill_lifecycle;
pub mod sqlite_ops;

pub use background_review_owner::{
    BackgroundReviewPass, BackgroundReviewReceipt, BackgroundReviewSettlement, ReviewTerminal,
};
pub use dashboard::{ActivityEntry, Dashboard, DashboardMetrics, MemoryStats, ToolDiagnostics};
pub use evidence::{
    EvidenceAction, EvidenceCandidate, EvidenceCandidateDraft, EvidenceCandidateStatus,
    EvidenceInteractionAction, EvidenceInteractionEvent, EvidenceInteractionFailureKind,
    EvidenceKind, EvidenceRef, EvidenceReviewFilter, EvidenceReviewItem, EvidenceScope,
    EvidenceSource, EvidenceStore, EvidenceTarget, capture_memory_conflict, capture_review_outcome,
};
pub use hook_fire::{evolution_hook_observer, fire_evolution_hook};
pub use managed_memory::{
    ManagedMemoryAction, ManagedMemoryMutation, ManagedMemoryMutationStatus, ManagedMemoryPage,
    ManagedMemoryRow, ManagedRuleConflict,
};
pub use review_integration::{
    MemoryProjectionSettlementReceipt, MemoryProjectionSettlementStatus, ReviewGenerationError,
    ReviewGenerationLease, ReviewIntegration, TriggerDeliveryStatus, discover_echo_agent_dir,
    format_review_report, workspace_curator,
};
pub use rule_promoter::{
    PromotionCriteria, ReviewedRuleProposal, RuleFileState, RulePromoter, RulePromotionError,
    RulePromotionPhase, RulePromotionReceipt, RuleProposal, RuleProposalPage, RuleReviewScope,
};
pub use skill_lifecycle::{
    ReviewedSkillDraft, SkillFileState, SkillLifecycleConflict, SkillLifecycleReceipt,
    SkillMutationState, SkillReviewScope,
};
pub use sqlite_ops::{
    EVIDENCE_CANDIDATE_DDL, EvolutionStore, REVIEW_OPERATION_DDL, REVIEW_STATUS_PREPARED,
    REVIEW_STATUS_SETTLED, ensure_evolution_schema,
};
