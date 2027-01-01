//! Workspace-scoped evidence candidates.
//!
//! Current state lives in `echo_product_review_candidate` on the shared
//! workspace/user `SqliteDatabase` ([`EvolutionStore`]); one row per candidate
//! carries its status, revision, content reference, update time and the user
//! interactions recorded for it. Reading the Review Inbox is a direct current
//! table query — there is no event replay and no JSONL file.
//!
//! SQLite is the only backend. A store built without an injected owner fails
//! every stateful operation explicitly; it never falls back to the retired
//! `evidence-candidates.jsonl` file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::sqlite_ops::{EvidenceMutation, EvolutionStore};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SCHEMA_VERSION: u32 = 4;
const MAX_EVIDENCE_ITEMS: usize = 16;
const MAX_EVIDENCE_CHARS: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    BackgroundReviewer,
    TriggerDetector,
    AutoMemory,
    MemoryReviewer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    UserPreference,
    ProjectFact,
    DebuggingLesson,
    ErrorResolution,
    WorkflowPattern,
    Skill,
    MemoryConflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum EvidenceScope {
    User(String),
    Workspace(String),
    Session(String),
}

impl EvidenceScope {
    fn fingerprint_key(&self) -> String {
        match self {
            Self::User(id) => format!("user:{id}"),
            Self::Workspace(id) => format!("workspace:{id}"),
            Self::Session(id) => format!("session:{id}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRef {
    pub source: EvidenceSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_turn: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_memory_key: Option<String>,
    pub quote: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvidenceAction {
    #[default]
    SaveMemory,
    MergeMemories {
        proposal: echo_agent::evolution::MemoryConflictProposal,
    },
}

/// Hand-written `Deserialize` instead of `#[derive(Deserialize)]` on the tagged
/// enum.
///
/// `echo_core` enables `serde_json`'s `arbitrary_precision` feature, and Cargo
/// unifies it for the whole graph. Under that feature serde buffers a tagged
/// enum's body through `Content`, where every JSON number is represented as the
/// private `{"$serde_json::private::Number": "..."}` map. A buffered `f32`
/// field (the merge proposal's `confidence`s) then fails to decode with
/// `invalid type: map, expected f32`. Reading the same wire shape as a plain
/// struct keeps every field a direct, typed read, so the numbers decode
/// normally. The serialized format is unchanged.
impl<'de> Deserialize<'de> for EvidenceAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum ActionKind {
            SaveMemory,
            MergeMemories,
        }

        #[derive(Deserialize)]
        struct RawAction {
            kind: ActionKind,
            #[serde(default)]
            proposal: Option<echo_agent::evolution::MemoryConflictProposal>,
        }

        let raw = RawAction::deserialize(deserializer)?;
        match raw.kind {
            ActionKind::SaveMemory => {
                if raw.proposal.is_some() {
                    return Err(<D::Error as serde::de::Error>::custom(
                        "save_memory evidence action cannot carry a merge proposal",
                    ));
                }
                Ok(Self::SaveMemory)
            }
            ActionKind::MergeMemories => raw
                .proposal
                .map(|proposal| Self::MergeMemories { proposal })
                .ok_or_else(|| <D::Error as serde::de::Error>::missing_field("proposal")),
        }
    }
}

impl EvidenceAction {
    fn fingerprint_key(&self) -> String {
        match self {
            Self::SaveMemory => "save_memory".to_string(),
            Self::MergeMemories { proposal } => {
                let members = proposal
                    .members
                    .iter()
                    .map(|member| format!("{}:{}", member.key, normalize_content(&member.content)))
                    .collect::<Vec<_>>()
                    .join("|");
                format!(
                    "merge:{:?}:{}:{}:{}",
                    proposal.memory_type, proposal.topic, proposal.recommended_primary_key, members
                )
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceCandidateStatus {
    Pending,
    Applied,
    Rejected,
}

/// User interaction recorded alongside a candidate's current-state row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "failure_kind", rename_all = "snake_case")]
pub enum EvidenceInteractionAction {
    AcceptAttempt,
    AcceptSucceeded,
    AcceptFailed(EvidenceInteractionFailureKind),
    Rejected,
    UndoAttempt,
    UndoSucceeded,
    UndoFailed(EvidenceInteractionFailureKind),
}

/// Stable failure classes used by Review Inbox diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceInteractionFailureKind {
    StaleProposal,
    Validation,
    Mutation,
    Persistence,
    Rollback,
}

/// One interaction event appended to the candidate row that owns it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceInteractionEvent {
    pub schema_version: u32,
    pub record_type: String,
    pub event_id: String,
    pub candidate_id: String,
    pub action: EvidenceInteractionAction,
    pub timestamp: DateTime<Utc>,
}

impl EvidenceInteractionEvent {
    fn new(candidate_id: &str, action: EvidenceInteractionAction) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            record_type: "interaction".to_string(),
            event_id: format!("ei_{}", uuid::Uuid::new_v4().simple()),
            candidate_id: candidate_id.to_string(),
            action,
            timestamp: Utc::now(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvidenceTarget {
    Memory {
        key: String,
        batch_id: Option<String>,
        memory_effect: bool,
    },
    MemoryMerge {
        primary_key: String,
        superseded_keys: Vec<String>,
        batch_id: String,
    },
    SkillCandidate {
        name: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceCandidate {
    pub schema_version: u32,
    pub candidate_id: String,
    pub fingerprint: String,
    pub kind: EvidenceKind,
    pub scope: EvidenceScope,
    pub content: String,
    pub evidence: Vec<EvidenceRef>,
    /// Original memory source, when the producer supplied one. Older rows may
    /// omit this field and retain the legacy fallback during acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_source: Option<echo_agent::memory::MemorySource>,
    /// Original topic used by typed-memory review and Skill candidate grouping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(default)]
    pub action: EvidenceAction,
    pub confidence: f32,
    pub status: EvidenceCandidateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<EvidenceTarget>,
    pub revision: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Candidate plus transient Review Inbox state derived from interaction events.
#[derive(Debug, Clone, Serialize)]
pub struct EvidenceReviewItem {
    #[serde(flatten)]
    pub candidate: EvidenceCandidate,
    pub expired: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceReviewFilter {
    Pending,
    Expired,
    Undoable,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewCursor {
    database: String,
    generation: String,
    scope: String,
    filter: String,
    at: String,
    id: String,
}

impl EvidenceReviewItem {
    fn from_stored(row: super::sqlite_ops::StoredEvidenceCandidate) -> Self {
        let candidate = row.candidate;
        let expired = candidate.status == EvidenceCandidateStatus::Pending
            && row.interactions.iter().any(|event| {
                event.timestamp >= candidate.updated_at
                    && matches!(
                        event.action,
                        EvidenceInteractionAction::AcceptFailed(
                            EvidenceInteractionFailureKind::StaleProposal
                        )
                    )
            });
        Self { candidate, expired }
    }
}

impl EvidenceReviewFilter {
    pub fn matches(self, item: &EvidenceReviewItem) -> bool {
        match self {
            Self::Pending => {
                item.candidate.status == EvidenceCandidateStatus::Pending && !item.expired
            }
            Self::Expired => {
                item.candidate.status == EvidenceCandidateStatus::Pending && item.expired
            }
            Self::Undoable => item.candidate.status == EvidenceCandidateStatus::Applied,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EvidenceCandidateDraft {
    pub kind: EvidenceKind,
    pub scope: Option<EvidenceScope>,
    pub content: String,
    pub evidence: Vec<EvidenceRef>,
    pub memory_source: Option<echo_agent::memory::MemorySource>,
    pub topic: Option<String>,
    pub action: Option<EvidenceAction>,
    pub confidence: f32,
}

#[derive(Clone)]
enum EvidenceBackend {
    /// SQLite current state on the shared database owner.
    Sqlite(Arc<EvolutionStore>),
    /// No owner was injected. Every stateful operation fails explicitly with
    /// [`UNWIRED_EVIDENCE_ERROR`]; there is no file fallback. The state root is
    /// kept only so a caller can log where the database would live.
    Unwired(PathBuf),
}

/// Error rendered by every stateful operation of an owner-less store.
const UNWIRED_EVIDENCE_ERROR: &str = "evidence candidates require an injected EvolutionStore (shared SQLite database owner); \
     the retired evidence-candidates.jsonl file backend no longer exists";

#[derive(Clone)]
pub struct EvidenceStore {
    backend: EvidenceBackend,
    scope: EvidenceScope,
    expected_candidate: Option<(String, u64, String)>,
}

async fn rollback_memory_merge(
    layer_manager: &Arc<echo_agent::evolution::MemoryLayerManager>,
    batch_id: &str,
) -> Result<(), String> {
    use echo_agent::evolution::{MemoryRollbackOutcome, MemoryRollbackTarget};

    let result = layer_manager
        .rollback_memory(
            &uuid::Uuid::new_v4().to_string(),
            MemoryRollbackTarget::batch_id(batch_id),
        )
        .await
        .map_err(|error| error.to_string())?;
    match result {
        MemoryRollbackOutcome::Applied(_) | MemoryRollbackOutcome::AlreadyApplied(_) => Ok(()),
        other => Err(format!("memory merge rollback did not settle: {other:?}")),
    }
}

/// Convert and persist a framework background-review proposal.
pub fn capture_review_outcome(
    store: &EvidenceStore,
    outcome: &echo_agent::evolution::ReviewOutcome,
) -> Result<Option<EvidenceCandidate>, String> {
    let Some(candidate) = &outcome.candidate else {
        return Ok(None);
    };
    let kind = match candidate.kind {
        echo_agent::evolution::ReviewCandidateKind::UserPreference => EvidenceKind::UserPreference,
        echo_agent::evolution::ReviewCandidateKind::ProjectFact => EvidenceKind::ProjectFact,
        echo_agent::evolution::ReviewCandidateKind::DebuggingLesson => {
            EvidenceKind::DebuggingLesson
        }
        echo_agent::evolution::ReviewCandidateKind::Skill => EvidenceKind::Skill,
    };
    store
        .upsert(EvidenceCandidateDraft {
            kind,
            scope: matches!(kind, EvidenceKind::UserPreference)
                .then(|| EvidenceScope::User("local-user".to_string())),
            content: candidate.content.clone(),
            evidence: vec![EvidenceRef {
                source: EvidenceSource::BackgroundReviewer,
                source_run_id: Some(outcome.run_id.clone()),
                source_role: Some(if kind == EvidenceKind::UserPreference {
                    "user".to_string()
                } else {
                    "assistant".to_string()
                }),
                source_turn: None,
                source_memory_key: None,
                quote: candidate.evidence.clone(),
            }],
            memory_source: Some(echo_agent::memory::MemorySource::AutoExtracted),
            topic: Some(
                match kind {
                    EvidenceKind::UserPreference => "user",
                    EvidenceKind::ProjectFact => "project",
                    EvidenceKind::DebuggingLesson => "debugging",
                    EvidenceKind::Skill => "skill",
                    _ => "review",
                }
                .to_string(),
            ),
            action: None,
            confidence: candidate.confidence,
        })
        .map(Some)
}

/// Persist an analysis-only memory conflict as an actionable inbox proposal.
pub fn capture_memory_conflict(
    store: &EvidenceStore,
    proposal: &echo_agent::evolution::MemoryConflictProposal,
) -> Result<EvidenceCandidate, String> {
    let member_keys = proposal
        .members
        .iter()
        .map(|member| member.key.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let confidence = proposal
        .members
        .iter()
        .find(|member| member.key == proposal.recommended_primary_key)
        .map(|member| member.confidence)
        .unwrap_or(0.5);
    let evidence = proposal
        .members
        .iter()
        .map(|member| EvidenceRef {
            source: EvidenceSource::MemoryReviewer,
            source_run_id: None,
            source_role: None,
            source_turn: None,
            source_memory_key: Some(member.key.clone()),
            quote: member.content.clone(),
        })
        .collect();
    store.upsert(EvidenceCandidateDraft {
        kind: EvidenceKind::MemoryConflict,
        scope: None,
        content: format!(
            "Resolve {:?} conflict for topic '{}'; recommended primary '{}' among [{}]",
            proposal.memory_type, proposal.topic, proposal.recommended_primary_key, member_keys
        ),
        evidence,
        memory_source: None,
        topic: Some(proposal.topic.clone()),
        action: Some(EvidenceAction::MergeMemories {
            proposal: proposal.clone(),
        }),
        confidence,
    })
}

impl EvidenceStore {
    /// Store without an injected owner.
    ///
    /// Constructed only by [`crate::evolution::ReviewIntegration`] when no
    /// [`EvolutionStore`] was injected. Every operation then fails explicitly
    /// instead of silently writing a JSONL inbox.
    pub(crate) fn unwired(echo_agent_dir: &Path) -> Self {
        Self {
            expected_candidate: None,
            backend: EvidenceBackend::Unwired(echo_agent_dir.to_path_buf()),
            scope: EvidenceScope::Workspace(
                evidence_scope_root(echo_agent_dir).display().to_string(),
            ),
        }
    }

    /// SQLite-backed current state on the shared database owner.
    ///
    /// The scope identity is passed in because it feeds the candidate
    /// fingerprint; it must be the same workspace identity the previous
    /// file-backed store derived from the state directory.
    pub fn with_sqlite(store: Arc<EvolutionStore>, echo_agent_dir: &Path) -> Self {
        Self {
            expected_candidate: None,
            backend: EvidenceBackend::Sqlite(store),
            scope: EvidenceScope::Workspace(
                evidence_scope_root(echo_agent_dir).display().to_string(),
            ),
        }
    }

    /// Whether this store writes through the shared SQLite owner.
    pub fn is_sqlite(&self) -> bool {
        matches!(self.backend, EvidenceBackend::Sqlite(_))
    }

    /// Storage identity a caller should follow for inbox changes.
    ///
    /// With an owner this is the shared database file (never a JSONL inbox
    /// path). Without one it is the state root that would hold that database.
    pub fn path(&self) -> &Path {
        match &self.backend {
            EvidenceBackend::Sqlite(store) => store.physical_path(),
            EvidenceBackend::Unwired(state_root) => state_root.as_path(),
        }
    }

    /// 将页面观察值绑定到实际写入者，最终比较仍发生在原 SQLite 事务内。
    pub fn with_expected_candidate(
        &self,
        candidate_id: &str,
        revision: u64,
        fingerprint: &str,
    ) -> Self {
        let mut store = self.clone();
        store.expected_candidate =
            Some((candidate_id.to_owned(), revision, fingerprint.to_owned()));
        store
    }

    fn check_candidate_witness(&self, candidate: Option<&EvidenceCandidate>) -> Result<(), String> {
        if let Some((id, revision, fingerprint)) = &self.expected_candidate
            && candidate.is_none_or(|candidate| {
                candidate.candidate_id != *id
                    || candidate.revision != *revision
                    || candidate.fingerprint != *fingerprint
            })
        {
            return Err("evidence candidate changed since review; refresh before mutation".into());
        }
        Ok(())
    }

    fn update_state<T, F>(&self, operation: F) -> Result<T, String>
    where
        F: FnOnce(
            &HashMap<String, EvidenceCandidate>,
            &mut Vec<EvidenceInteractionEvent>,
        ) -> Result<(T, Option<EvidenceMutation>), String>,
    {
        match &self.backend {
            EvidenceBackend::Sqlite(store) => store.update_evidence(|latest, interactions| {
                if let Some((id, _, _)) = &self.expected_candidate {
                    self.check_candidate_witness(latest.get(id))?;
                }
                operation(latest, interactions)
            }),
            EvidenceBackend::Unwired(_) => Err(UNWIRED_EVIDENCE_ERROR.to_string()),
        }
    }

    pub fn scope(&self) -> &EvidenceScope {
        &self.scope
    }

    pub fn upsert(&self, mut draft: EvidenceCandidateDraft) -> Result<EvidenceCandidate, String> {
        if self.expected_candidate.is_some() {
            return Err("reviewed candidate cannot be used for upsert".into());
        }
        draft.content = normalize_content(&draft.content);
        if draft.content.is_empty() {
            return Err("evidence candidate content cannot be empty".to_string());
        }
        draft.confidence = draft.confidence.clamp(0.0, 1.0);
        draft.evidence = sanitize_evidence(draft.evidence);
        if draft.evidence.is_empty() {
            return Err("evidence candidate requires at least one source excerpt".to_string());
        }

        self.update_state(|latest, _interactions| {
            let scope = draft.scope.clone().unwrap_or_else(|| self.scope.clone());
            let action = draft.action.clone().unwrap_or_default();
            let fingerprint = candidate_fingerprint(draft.kind, &scope, &draft.content, &action);
            if let Some(existing) = latest
                .values()
                .find(|candidate| candidate.fingerprint == fingerprint)
            {
                let serial=self.external_action_serial(&existing.candidate_id)?;
                let _guard=serial.try_lock().map_err(|_|"candidate has an external memory action in progress; retry after it settles".to_string())?;
                let mut updated = existing.clone();
                let mut changed = false;
                if updated.status == EvidenceCandidateStatus::Pending && updated.action != action {
                    updated.action = action;
                    changed = true;
                }
                for evidence in &draft.evidence {
                    if updated.evidence.len() >= MAX_EVIDENCE_ITEMS {
                        break;
                    }
                    if !updated.evidence.contains(evidence) {
                        updated.evidence.push(evidence.clone());
                        changed = true;
                    }
                }
                let confidence = updated.confidence.max(draft.confidence);
                if (confidence - updated.confidence).abs() > f32::EPSILON {
                    updated.confidence = confidence;
                    changed = true;
                }
                if updated.memory_source.is_none() && draft.memory_source.is_some() {
                    updated.memory_source = draft.memory_source;
                    changed = true;
                }
                if updated.topic.is_none() && draft.topic.is_some() {
                    updated.topic = draft.topic.clone();
                    changed = true;
                }
                if changed {
                    updated.revision = updated.revision.checked_add(1).ok_or("candidate revision exhausted")?;
                    updated.updated_at = Utc::now();
                    return Ok((
                        updated.clone(),
                        Some(EvidenceMutation::Candidate(Box::new(updated))),
                    ));
                }
                return Ok((updated, None));
            }

            let now = Utc::now();
            let candidate = EvidenceCandidate {
                schema_version: SCHEMA_VERSION,
                candidate_id: format!("ec_{}", uuid::Uuid::new_v4().simple()),
                fingerprint,
                kind: draft.kind,
                scope,
                content: draft.content,
                evidence: draft.evidence,
                memory_source: draft.memory_source,
                topic: draft.topic,
                action,
                confidence: draft.confidence,
                status: EvidenceCandidateStatus::Pending,
                target: None,
                revision: 1,
                created_at: now,
                updated_at: now,
            };
            Ok((
                candidate.clone(),
                Some(EvidenceMutation::Candidate(Box::new(candidate))),
            ))
        })
    }

    pub fn list(&self) -> Result<Vec<EvidenceCandidate>, String> {
        let mut candidates: Vec<_> = self.read_latest()?.into_values().collect();
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.updated_at));
        Ok(candidates)
    }

    /// Build the small, on-demand Review Inbox projection.
    pub fn review_items(&self) -> Result<Vec<EvidenceReviewItem>, String> {
        let stale_failures = self.latest_stale_failures()?;
        Ok(self
            .list()?
            .into_iter()
            .map(|candidate| {
                let expired = candidate.status == EvidenceCandidateStatus::Pending
                    && stale_failures
                        .get(&candidate.candidate_id)
                        .is_some_and(|timestamp| *timestamp >= candidate.updated_at);
                EvidenceReviewItem { candidate, expired }
            })
            .collect())
    }

    pub fn review_item(&self, candidate_id: &str) -> Result<Option<EvidenceReviewItem>, String> {
        let EvidenceBackend::Sqlite(store) = &self.backend else {
            return Err(UNWIRED_EVIDENCE_ERROR.into());
        };
        let row = store.read_evidence_candidate(candidate_id)?;
        self.check_candidate_witness(row.as_ref().map(|row| &row.candidate))?;
        Ok(row.map(EvidenceReviewItem::from_stored))
    }

    /// 过期信息位于原交互记录中，因此本页可能为空但仍有后续游标。
    pub fn review_page(
        &self,
        filter: EvidenceReviewFilter,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<EvidenceReviewItem>, Option<String>), String> {
        let EvidenceBackend::Sqlite(store) = &self.backend else {
            return Err(UNWIRED_EVIDENCE_ERROR.into());
        };
        let (name, status) = match filter {
            EvidenceReviewFilter::Pending => ("pending", EvidenceCandidateStatus::Pending),
            EvidenceReviewFilter::Expired => ("expired", EvidenceCandidateStatus::Pending),
            EvidenceReviewFilter::Undoable => ("applied", EvidenceCandidateStatus::Applied),
        };
        let db = store.database();
        let cursor = after
            .map(|text| {
                serde_json::from_str::<ReviewCursor>(text).map_err(|_| "invalid evidence cursor")
            })
            .transpose()?;
        if let Some(value) = &cursor
            && (value.database != db.database_id()
                || value.generation != db.product_data_generation()
                || value.scope != store.scope_id()
                || value.filter != name
                || value.id.is_empty()
                || DateTime::parse_from_rfc3339(&value.at).is_err())
        {
            return Err("stale evidence cursor".into());
        }
        let (rows, more) = store.evidence_window(
            status,
            cursor
                .as_ref()
                .map(|value| (value.at.as_str(), value.id.as_str())),
            limit,
        )?;
        let next = if more {
            let candidate = &rows.last().ok_or("empty evidence cursor")?.candidate;
            Some(
                serde_json::to_string(&ReviewCursor {
                    database: db.database_id().to_owned(),
                    generation: db.product_data_generation().to_owned(),
                    scope: store.scope_id().to_owned(),
                    filter: name.into(),
                    at: candidate
                        .updated_at
                        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
                    id: candidate.candidate_id.clone(),
                })
                .map_err(|err| err.to_string())?,
            )
        } else {
            None
        };
        Ok((
            rows.into_iter()
                .map(EvidenceReviewItem::from_stored)
                .filter(|item| filter.matches(item))
                .collect(),
            next,
        ))
    }

    pub fn get(&self, candidate_id: &str) -> Result<Option<EvidenceCandidate>, String> {
        match &self.backend {
            EvidenceBackend::Sqlite(store) => {
                let candidate = store
                    .read_evidence_candidate(candidate_id)?
                    .map(|row| row.candidate);
                self.check_candidate_witness(candidate.as_ref())?;
                Ok(candidate)
            }
            EvidenceBackend::Unwired(_) => Err(UNWIRED_EVIDENCE_ERROR.to_string()),
        }
    }

    pub fn edit(&self, candidate_id: &str, content: &str) -> Result<EvidenceCandidate, String> {
        let serial = self.external_action_serial(candidate_id)?;
        let _guard = serial.try_lock().map_err(|_| {
            "candidate has an external memory action in progress; retry after it settles"
                .to_string()
        })?;
        self.edit_unlocked(candidate_id, content)
    }

    fn edit_unlocked(
        &self,
        candidate_id: &str,
        content: &str,
    ) -> Result<EvidenceCandidate, String> {
        let normalized = normalize_content(content);
        if normalized.is_empty() {
            return Err("edited candidate content cannot be empty".to_string());
        }
        self.update(candidate_id, None, |candidate, latest| {
            if candidate.status == EvidenceCandidateStatus::Applied {
                return Err("undo an applied candidate before editing it".to_string());
            }
            if !matches!(candidate.action, EvidenceAction::SaveMemory) {
                return Err("semantic action proposals cannot edit their summary".to_string());
            }
            let fingerprint = candidate_fingerprint(
                candidate.kind,
                &candidate.scope,
                &normalized,
                &candidate.action,
            );
            if latest.values().any(|other| {
                other.candidate_id != candidate.candidate_id && other.fingerprint == fingerprint
            }) {
                return Err("edited content duplicates another candidate".to_string());
            }
            candidate.content = normalized;
            candidate.fingerprint = fingerprint;
            Ok(())
        })
    }

    pub fn reject(&self, candidate_id: &str) -> Result<EvidenceCandidate, String> {
        let serial = self.external_action_serial(candidate_id)?;
        let _guard = serial.try_lock().map_err(|_| {
            "candidate has an external memory action in progress; retry after it settles"
                .to_string()
        })?;
        self.update(
            candidate_id,
            Some(EvidenceInteractionAction::Rejected),
            |candidate, _| {
                if candidate.status == EvidenceCandidateStatus::Applied {
                    return Err("undo an applied candidate before rejecting it".to_string());
                }
                candidate.status = EvidenceCandidateStatus::Rejected;
                Ok(())
            },
        )
    }

    /// 仅跨后端外部效果路径使用进程内串行；SQL 原子路径依靠最终事务 CAS，
    /// 不把此锁声明为跨库或文件事务。
    fn external_action_serial(
        &self,
        candidate_id: &str,
    ) -> Result<Arc<tokio::sync::Mutex<()>>, String> {
        type Serials = HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>;
        static SERIALS: std::sync::OnceLock<std::sync::Mutex<Serials>> = std::sync::OnceLock::new();
        let store = self.evolution_store()?;
        let key = serde_json::to_string(&(
            store.database().path().to_string_lossy(),
            store.scope_id(),
            candidate_id,
        ))
        .map_err(|e| e.to_string())?;
        let mut serials = SERIALS
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .map_err(|e| e.to_string())?;
        serials.retain(|_, weak| weak.strong_count() > 0);
        Ok(serials
            .get(&key)
            .and_then(std::sync::Weak::upgrade)
            .unwrap_or_else(|| {
                let serial = Arc::new(tokio::sync::Mutex::new(()));
                serials.insert(key, Arc::downgrade(&serial));
                serial
            }))
    }

    fn atomic_memory_committer(
        &self,
        manager: &echo_agent::evolution::MemoryLayerManager,
    ) -> Result<Option<echo_agent::evolution::SqliteMemoryMutationCommitter>, String> {
        let EvidenceBackend::Sqlite(store) = &self.backend else {
            return Err(UNWIRED_EVIDENCE_ERROR.into());
        };
        echo_agent::evolution::SqliteMemoryMutationCommitter::with_memory(
            store.database().clone(),
            store.scope_id(),
            manager.memory_store(),
        )
        .map_err(|e| e.to_string())
    }

    fn evolution_store(&self) -> Result<&EvolutionStore, String> {
        match &self.backend {
            EvidenceBackend::Sqlite(store) => Ok(store),
            EvidenceBackend::Unwired(_) => Err(UNWIRED_EVIDENCE_ERROR.into()),
        }
    }

    /// 同库路径只准备原领域 mutation；最终 SQL 事务同时提交候选和记忆。
    pub async fn accept(
        &self,
        candidate_id: &str,
        edited_content: Option<&str>,
        manager: &Arc<echo_agent::evolution::MemoryLayerManager>,
    ) -> Result<EvidenceCandidate, String> {
        match self.atomic_memory_committer(manager)? {
            Some(committer) => {
                self.accept_atomic(candidate_id, edited_content, manager, &committer)
                    .await
            }
            None => {
                if self.expected_candidate.is_some() {
                    return Err("evidence candidate changed: reviewed mutation requires the original atomic memory owner".into());
                }
                let serial = self.external_action_serial(candidate_id)?;
                let _guard = serial.lock().await;
                self.accept_external(candidate_id, edited_content, manager)
                    .await
            }
        }
    }

    /// Settle one reviewed Skill evidence item after the dedicated Skill owner
    /// has created its candidate. This keeps the inbox fact separate from the
    /// candidate lifecycle and is idempotent for a repeated response.
    pub fn mark_skill_candidate_applied(
        &self,
        candidate_id: &str,
        name: &str,
    ) -> Result<EvidenceCandidate, String> {
        if name.trim().is_empty() {
            return Err("Skill candidate name cannot be empty".to_string());
        }
        self.update_state(|latest, interactions| {
            let mut candidate = latest
                .get(candidate_id)
                .cloned()
                .ok_or_else(|| format!("evidence candidate '{candidate_id}' not found"))?;
            self.check_candidate_witness(Some(&candidate))?;
            if candidate.status == EvidenceCandidateStatus::Applied {
                return Ok((candidate, None));
            }
            if candidate.kind != EvidenceKind::Skill {
                return Err("only Skill evidence can use the dedicated candidate path".into());
            }
            candidate.status = EvidenceCandidateStatus::Applied;
            candidate.target = Some(EvidenceTarget::SkillCandidate {
                name: name.to_string(),
            });
            candidate.revision = candidate
                .revision
                .checked_add(1)
                .ok_or("evidence revision exhausted")?;
            candidate.updated_at = Utc::now();
            interactions.push(EvidenceInteractionEvent::new(
                candidate_id,
                EvidenceInteractionAction::AcceptSucceeded,
            ));
            Ok((
                candidate.clone(),
                Some(EvidenceMutation::Candidate(Box::new(candidate))),
            ))
        })
    }

    pub async fn undo(
        &self,
        candidate_id: &str,
        manager: &Arc<echo_agent::evolution::MemoryLayerManager>,
    ) -> Result<EvidenceCandidate, String> {
        match self.atomic_memory_committer(manager)? {
            Some(committer) => self.undo_atomic(candidate_id, manager, &committer).await,
            None => {
                if self.expected_candidate.is_some() {
                    return Err("evidence candidate changed: reviewed mutation requires the original atomic memory owner".into());
                }
                let serial = self.external_action_serial(candidate_id)?;
                let _guard = serial.lock().await;
                self.undo_external(candidate_id, manager).await
            }
        }
    }

    async fn accept_atomic(
        &self,
        candidate_id: &str,
        edited_content: Option<&str>,
        manager: &Arc<echo_agent::evolution::MemoryLayerManager>,
        committer: &echo_agent::evolution::SqliteMemoryMutationCommitter,
    ) -> Result<EvidenceCandidate, String> {
        let expected = self
            .get(candidate_id)?
            .ok_or_else(|| format!("evidence candidate '{candidate_id}' not found"))?;
        if expected.status == EvidenceCandidateStatus::Applied {
            return Ok(expected);
        }
        let mut result = expected.clone();
        if let Some(content) = edited_content {
            if !matches!(result.action, EvidenceAction::SaveMemory) {
                return Err("memory merge proposals cannot be edited during accept".into());
            }
            let content = normalize_content(content);
            if content.is_empty() {
                return Err("edited candidate content cannot be empty".into());
            }
            result.content = content;
            result.fingerprint =
                candidate_fingerprint(result.kind, &result.scope, &result.content, &result.action);
        }
        let (operation_id, digest) = evidence_action_identity("accept", &expected, edited_content)?;
        let store = self.evolution_store()?;
        if let Some(receipt) = store.evidence_action_receipt(&operation_id, digest)? {
            return Ok(receipt);
        }
        let memory_operation_id = format!("{operation_id}:memory");
        let prepared = match result.action.clone() {
            EvidenceAction::SaveMemory => {
                let key = format!("evidence_{}", result.candidate_id);
                let meta = memory_meta_for_candidate(&result)?;
                let prepared = manager
                    .prepare_write_memory(&memory_operation_id, &key, &result.content, meta)
                    .await
                    .map_err(|e| e.to_string())?;
                result.target = Some(EvidenceTarget::Memory {
                    key,
                    batch_id: prepared
                        .has_memory_effect()
                        .then(|| prepared.batch_id().to_string()),
                    memory_effect: prepared.has_memory_effect(),
                });
                Some(prepared)
            }
            EvidenceAction::MergeMemories { proposal } => {
                let (prepared, applied) = match manager
                    .prepare_merge_proposal(&memory_operation_id, &proposal)
                    .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        let kind = if echo_agent::evolution::is_stale_memory_proposal_error(&error)
                        {
                            EvidenceInteractionFailureKind::StaleProposal
                        } else {
                            EvidenceInteractionFailureKind::Mutation
                        };
                        self.record_interaction_best_effort(
                            candidate_id,
                            EvidenceInteractionAction::AcceptFailed(kind),
                        );
                        return Err(error.to_string());
                    }
                };
                result.target = Some(EvidenceTarget::MemoryMerge {
                    primary_key: applied.primary_key,
                    superseded_keys: applied.superseded_keys,
                    batch_id: prepared.batch_id().to_owned(),
                });
                Some(prepared)
            }
        };
        result.status = EvidenceCandidateStatus::Applied;
        result.revision = expected
            .revision
            .checked_add(1)
            .ok_or_else(|| "evidence revision exhausted".to_string())?;
        result.updated_at = Utc::now();
        self.wait_atomic_boundary(candidate_id, false).await;
        let committed = store.commit_evidence_action(super::sqlite_ops::EvidenceAtomicCommit {
            operation_id: &operation_id,
            action: "accept",
            request_digest: digest,
            expected: &expected,
            result,
            committer,
            prepared: prepared.as_ref(),
        })?;
        self.wait_atomic_boundary(candidate_id, true).await;
        if committed.newly_committed
            && let Some(prepared) = prepared.as_ref()
        {
            manager.notify_prepared_committed(prepared).await;
        }
        Ok(committed.candidate)
    }

    async fn undo_atomic(
        &self,
        candidate_id: &str,
        manager: &Arc<echo_agent::evolution::MemoryLayerManager>,
        committer: &echo_agent::evolution::SqliteMemoryMutationCommitter,
    ) -> Result<EvidenceCandidate, String> {
        let expected = self
            .get(candidate_id)?
            .ok_or_else(|| format!("evidence candidate '{candidate_id}' not found"))?;
        let store = self.evolution_store()?;
        if expected.status == EvidenceCandidateStatus::Pending && expected.target.is_none() {
            if let Some(receipt) = store.latest_evidence_action_receipt(candidate_id, "undo")?
                && receipt.revision == expected.revision
            {
                return Ok(receipt);
            }
            return Err("candidate has no applied action to undo".into());
        }
        let (operation_id, digest) = evidence_action_identity("undo", &expected, None)?;
        if let Some(receipt) = store.evidence_action_receipt(&operation_id, digest)? {
            return Ok(receipt);
        }
        let target = expected
            .target
            .as_ref()
            .ok_or_else(|| "candidate has no applied action to undo".to_string())?;
        let batch = match target {
            EvidenceTarget::Memory {
                memory_effect: false,
                ..
            } => None,
            EvidenceTarget::Memory {
                batch_id: Some(batch),
                memory_effect: true,
                ..
            } => Some(batch.clone()),
            EvidenceTarget::Memory { .. } => {
                return Err(
                    "applied memory has no original mutation batch; cannot safely undo".into(),
                );
            }
            EvidenceTarget::MemoryMerge { batch_id, .. } => Some(batch_id.clone()),
            EvidenceTarget::SkillCandidate { .. } => {
                return Err("Skill candidate undo requires the Skill lifecycle review".into());
            }
        };
        let memory_operation_id = format!("{operation_id}:memory");
        let prepared = if let Some(batch) = batch {
            match manager
                .prepare_rollback_memory(
                    &memory_operation_id,
                    echo_agent::evolution::MemoryRollbackTarget::batch_id(batch),
                )
                .await
                .map_err(|e| e.to_string())?
            {
                echo_agent::evolution::MemoryRollbackPreparation::Ready { mutation, .. } => {
                    Some(*mutation)
                }
                echo_agent::evolution::MemoryRollbackPreparation::AlreadyApplied(_) => {
                    return Err(
                        "memory inverse exists without the matching evidence action receipt".into(),
                    );
                }
                echo_agent::evolution::MemoryRollbackPreparation::Conflict(conflict) => {
                    return Err(format!(
                        "evidence undo conflicts with a later memory mutation: {conflict:?}"
                    ));
                }
                echo_agent::evolution::MemoryRollbackPreparation::HistoryUnavailable(
                    unavailable,
                ) => {
                    return Err(format!(
                        "evidence undo history is unavailable: {unavailable:?}"
                    ));
                }
            }
        } else {
            None
        };
        let mut result = expected.clone();
        result.status = EvidenceCandidateStatus::Pending;
        result.target = None;
        result.revision = expected
            .revision
            .checked_add(1)
            .ok_or_else(|| "evidence revision exhausted".to_string())?;
        result.updated_at = Utc::now();
        self.wait_atomic_boundary(candidate_id, false).await;
        let committed = store.commit_evidence_action(super::sqlite_ops::EvidenceAtomicCommit {
            operation_id: &operation_id,
            action: "undo",
            request_digest: digest,
            expected: &expected,
            result,
            committer,
            prepared: prepared.as_ref(),
        })?;
        self.wait_atomic_boundary(candidate_id, true).await;
        if committed.newly_committed
            && let Some(prepared) = prepared.as_ref()
        {
            manager.notify_prepared_committed(prepared).await;
        }
        Ok(committed.candidate)
    }

    #[cfg(not(test))]
    async fn wait_atomic_boundary(&self, _candidate_id: &str, _after_commit: bool) {}

    #[cfg(test)]
    async fn wait_atomic_boundary(&self, candidate_id: &str, after_commit: bool) {
        let barrier = evidence_atomic_barriers()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(candidate_id.to_owned(), after_commit));
        if let Some((entered, release)) = barrier {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    async fn accept_external(
        &self,
        candidate_id: &str,
        edited_content: Option<&str>,
        layer_manager: &Arc<echo_agent::evolution::MemoryLayerManager>,
    ) -> Result<EvidenceCandidate, String> {
        let mut candidate = self
            .get(candidate_id)?
            .ok_or_else(|| format!("evidence candidate '{candidate_id}' not found"))?;
        if candidate.status == EvidenceCandidateStatus::Applied {
            return Ok(candidate);
        }
        self.record_interaction(candidate_id, EvidenceInteractionAction::AcceptAttempt)?;
        if let Some(content) = edited_content {
            candidate = match self.edit_unlocked(candidate_id, content) {
                Ok(candidate) => candidate,
                Err(error) => {
                    self.record_interaction_best_effort(
                        candidate_id,
                        EvidenceInteractionAction::AcceptFailed(
                            EvidenceInteractionFailureKind::Validation,
                        ),
                    );
                    return Err(error);
                }
            };
        }
        match candidate.action.clone() {
            EvidenceAction::SaveMemory => {
                let key = format!("evidence_{}", candidate.candidate_id);
                let meta = memory_meta_for_candidate(&candidate)?;
                if let Err(error) = layer_manager
                    .write_memory(&key, &candidate.content, meta)
                    .await
                {
                    self.record_interaction_best_effort(
                        candidate_id,
                        EvidenceInteractionAction::AcceptFailed(
                            EvidenceInteractionFailureKind::Mutation,
                        ),
                    );
                    return Err(format!("failed to apply evidence candidate: {error}"));
                }

                let update_result = self.update(candidate_id, None, |candidate, _| {
                    candidate.status = EvidenceCandidateStatus::Applied;
                    candidate.target = Some(EvidenceTarget::Memory {
                        key: key.clone(),
                        batch_id: None,
                        memory_effect: true,
                    });
                    Ok(())
                });
                match update_result {
                    Ok(candidate) => {
                        self.record_interaction_best_effort(
                            candidate_id,
                            EvidenceInteractionAction::AcceptSucceeded,
                        );
                        Ok(candidate)
                    }
                    Err(update_error) => match layer_manager.delete_memory(&key).await {
                        Ok(_) => {
                            self.record_interaction_best_effort(
                                candidate_id,
                                EvidenceInteractionAction::AcceptFailed(
                                    EvidenceInteractionFailureKind::Persistence,
                                ),
                            );
                            Err(format!(
                                "failed to record applied evidence candidate; memory write was rolled back: {update_error}"
                            ))
                        }
                        Err(rollback_error) => {
                            self.record_interaction_best_effort(
                                candidate_id,
                                EvidenceInteractionAction::AcceptFailed(
                                    EvidenceInteractionFailureKind::Rollback,
                                ),
                            );
                            Err(format!(
                                "failed to record applied evidence candidate ({update_error}); failed to roll back memory write ({rollback_error})"
                            ))
                        }
                    },
                }
            }
            EvidenceAction::MergeMemories { proposal } => {
                if edited_content.is_some() {
                    return Err("memory merge proposals cannot be edited during accept".to_string());
                }
                let applied = match layer_manager.apply_merge_proposal(&proposal).await {
                    Ok(applied) => applied,
                    Err(error) => {
                        let failure_kind =
                            if echo_agent::evolution::is_stale_memory_proposal_error(&error) {
                                EvidenceInteractionFailureKind::StaleProposal
                            } else {
                                EvidenceInteractionFailureKind::Mutation
                            };
                        self.record_interaction_best_effort(
                            candidate_id,
                            EvidenceInteractionAction::AcceptFailed(failure_kind),
                        );
                        return Err(format!("failed to apply memory merge proposal: {error}"));
                    }
                };
                let batch_id = applied.batch_id.clone().ok_or_else(|| {
                    "memory merge committed without a durable batch ID".to_string()
                })?;
                let primary_key = applied.primary_key.clone();
                let superseded_keys = applied.superseded_keys.clone();
                let update_result = self.update(candidate_id, None, |candidate, _| {
                    candidate.status = EvidenceCandidateStatus::Applied;
                    candidate.target = Some(EvidenceTarget::MemoryMerge {
                        primary_key,
                        superseded_keys,
                        batch_id: batch_id.clone(),
                    });
                    Ok(())
                });
                match update_result {
                    Ok(candidate) => {
                        self.record_interaction_best_effort(
                            candidate_id,
                            EvidenceInteractionAction::AcceptSucceeded,
                        );
                        Ok(candidate)
                    }
                    Err(update_error) => {
                        match rollback_memory_merge(layer_manager, &batch_id).await {
                            Ok(()) => {
                                self.record_interaction_best_effort(
                                    candidate_id,
                                    EvidenceInteractionAction::AcceptFailed(
                                        EvidenceInteractionFailureKind::Persistence,
                                    ),
                                );
                                Err(format!(
                                    "failed to record applied memory merge; merge was rolled back: {update_error}"
                                ))
                            }
                            Err(rollback_error) => {
                                self.record_interaction_best_effort(
                                    candidate_id,
                                    EvidenceInteractionAction::AcceptFailed(
                                        EvidenceInteractionFailureKind::Rollback,
                                    ),
                                );
                                Err(format!(
                                    "failed to record applied memory merge ({update_error}); failed to roll back merge ({rollback_error})"
                                ))
                            }
                        }
                    }
                }
            }
        }
    }

    async fn undo_external(
        &self,
        candidate_id: &str,
        layer_manager: &Arc<echo_agent::evolution::MemoryLayerManager>,
    ) -> Result<EvidenceCandidate, String> {
        let candidate = self
            .get(candidate_id)?
            .ok_or_else(|| format!("evidence candidate '{candidate_id}' not found"))?;
        self.record_interaction(candidate_id, EvidenceInteractionAction::UndoAttempt)?;
        let target = match candidate.target.clone() {
            Some(target) => target,
            None => {
                self.record_interaction_best_effort(
                    candidate_id,
                    EvidenceInteractionAction::UndoFailed(
                        EvidenceInteractionFailureKind::Validation,
                    ),
                );
                return Err("candidate has no applied action to undo".to_string());
            }
        };
        match target {
            EvidenceTarget::Memory { key, .. } => {
                let memory_type = memory_type_for_kind(candidate.kind)?;
                if let Err(error) = layer_manager.delete_memory(&key).await {
                    self.record_interaction_best_effort(
                        candidate_id,
                        EvidenceInteractionAction::UndoFailed(
                            EvidenceInteractionFailureKind::Mutation,
                        ),
                    );
                    return Err(format!("failed to remove applied memory: {error}"));
                }
                let update_result = self.mark_pending(candidate_id);
                match update_result {
                    Ok(candidate) => {
                        self.record_interaction_best_effort(
                            candidate_id,
                            EvidenceInteractionAction::UndoSucceeded,
                        );
                        Ok(candidate)
                    }
                    Err(update_error) => {
                        let meta = echo_agent::memory::MemoryMeta::new(
                            memory_type,
                            echo_agent::memory::MemorySource::ExplicitSave,
                            "evidence_inbox",
                        )
                        .with_confidence(candidate.confidence);
                        match layer_manager
                            .write_memory(&key, &candidate.content, meta)
                            .await
                        {
                            Ok(_) => {
                                self.record_interaction_best_effort(
                                    candidate_id,
                                    EvidenceInteractionAction::UndoFailed(
                                        EvidenceInteractionFailureKind::Persistence,
                                    ),
                                );
                                Err(format!(
                                    "failed to record evidence undo; memory deletion was rolled back: {update_error}"
                                ))
                            }
                            Err(rollback_error) => {
                                self.record_interaction_best_effort(
                                    candidate_id,
                                    EvidenceInteractionAction::UndoFailed(
                                        EvidenceInteractionFailureKind::Rollback,
                                    ),
                                );
                                Err(format!(
                                    "failed to record evidence undo ({update_error}); failed to restore memory ({rollback_error})"
                                ))
                            }
                        }
                    }
                }
            }
            EvidenceTarget::MemoryMerge { batch_id, .. } => {
                if let Err(error) = rollback_memory_merge(layer_manager, &batch_id).await {
                    self.record_interaction_best_effort(
                        candidate_id,
                        EvidenceInteractionAction::UndoFailed(
                            EvidenceInteractionFailureKind::Mutation,
                        ),
                    );
                    return Err(format!("failed to undo memory merge: {error}"));
                }
                let update_result = self.mark_pending(candidate_id);
                match update_result {
                    Ok(candidate) => {
                        self.record_interaction_best_effort(
                            candidate_id,
                            EvidenceInteractionAction::UndoSucceeded,
                        );
                        Ok(candidate)
                    }
                    Err(update_error) => {
                        let EvidenceAction::MergeMemories { proposal } = &candidate.action else {
                            return Err(format!(
                                "failed to record merge undo and candidate action is invalid: {update_error}"
                            ));
                        };
                        match layer_manager.apply_merge_proposal(proposal).await {
                            Ok(_) => {
                                self.record_interaction_best_effort(
                                    candidate_id,
                                    EvidenceInteractionAction::UndoFailed(
                                        EvidenceInteractionFailureKind::Persistence,
                                    ),
                                );
                                Err(format!(
                                    "failed to record merge undo; merge was re-applied: {update_error}"
                                ))
                            }
                            Err(rollback_error) => {
                                self.record_interaction_best_effort(
                                    candidate_id,
                                    EvidenceInteractionAction::UndoFailed(
                                        EvidenceInteractionFailureKind::Rollback,
                                    ),
                                );
                                Err(format!(
                                    "failed to record merge undo ({update_error}); failed to re-apply merge ({rollback_error})"
                                ))
                            }
                        }
                    }
                }
            }
            EvidenceTarget::SkillCandidate { .. } => {
                Err("Skill candidate undo requires the Skill lifecycle review".to_string())
            }
        }
    }

    fn mark_pending(&self, candidate_id: &str) -> Result<EvidenceCandidate, String> {
        self.update(candidate_id, None, |candidate, _| {
            candidate.status = EvidenceCandidateStatus::Pending;
            candidate.target = None;
            Ok(())
        })
    }

    fn update<F>(
        &self,
        candidate_id: &str,
        interaction: Option<EvidenceInteractionAction>,
        mutate: F,
    ) -> Result<EvidenceCandidate, String>
    where
        F: FnOnce(
            &mut EvidenceCandidate,
            &HashMap<String, EvidenceCandidate>,
        ) -> Result<(), String>,
    {
        self.update_state(|latest, interactions| {
            self.check_candidate_witness(latest.get(candidate_id))?;
            let mut candidate = latest
                .get(candidate_id)
                .cloned()
                .ok_or_else(|| format!("evidence candidate '{candidate_id}' not found"))?;
            mutate(&mut candidate, latest)?;
            if let Some(action) = interaction {
                interactions.push(EvidenceInteractionEvent::new(candidate_id, action));
            }
            candidate.revision = candidate
                .revision
                .checked_add(1)
                .ok_or("candidate revision exhausted")?;
            candidate.updated_at = Utc::now();
            Ok((
                candidate.clone(),
                Some(EvidenceMutation::Candidate(Box::new(candidate))),
            ))
        })
    }

    fn read_latest(&self) -> Result<HashMap<String, EvidenceCandidate>, String> {
        match &self.backend {
            EvidenceBackend::Sqlite(store) => Ok(store.read_evidence_state()?.0),
            EvidenceBackend::Unwired(_) => Err(UNWIRED_EVIDENCE_ERROR.to_string()),
        }
    }

    fn read_interactions(&self) -> Result<Vec<EvidenceInteractionEvent>, String> {
        match &self.backend {
            EvidenceBackend::Sqlite(store) => Ok(store.read_evidence_state()?.1),
            EvidenceBackend::Unwired(_) => Err(UNWIRED_EVIDENCE_ERROR.to_string()),
        }
    }

    fn latest_stale_failures(&self) -> Result<HashMap<String, DateTime<Utc>>, String> {
        let mut latest: HashMap<String, DateTime<Utc>> = HashMap::new();
        for event in self.read_interactions()? {
            if matches!(
                event.action,
                EvidenceInteractionAction::AcceptFailed(
                    EvidenceInteractionFailureKind::StaleProposal
                )
            ) {
                latest
                    .entry(event.candidate_id)
                    .and_modify(|timestamp| *timestamp = (*timestamp).max(event.timestamp))
                    .or_insert(event.timestamp);
            }
        }
        Ok(latest)
    }

    fn record_interaction(
        &self,
        candidate_id: &str,
        action: EvidenceInteractionAction,
    ) -> Result<(), String> {
        self.update_state(|latest, _interactions| {
            self.check_candidate_witness(latest.get(candidate_id))?;
            if !latest.contains_key(candidate_id) {
                return Err(format!("evidence candidate '{candidate_id}' not found"));
            }
            Ok((
                (),
                Some(EvidenceMutation::Interaction(
                    EvidenceInteractionEvent::new(candidate_id, action),
                )),
            ))
        })
    }

    fn record_interaction_best_effort(
        &self,
        candidate_id: &str,
        action: EvidenceInteractionAction,
    ) {
        if let Err(error) = self.record_interaction(candidate_id, action) {
            tracing::warn!(
                candidate_id,
                error = %error,
                "failed to append Evidence interaction event"
            );
        }
    }
}

fn evidence_action_identity(
    action: &str,
    candidate: &EvidenceCandidate,
    edited: Option<&str>,
) -> Result<(String, [u8; 32]), String> {
    let operation_id = format!(
        "evidence-{action}-{}-{}",
        candidate.candidate_id, candidate.revision
    );
    let payload = serde_json::json!({"action":action,"candidate":candidate,"edited_content":edited.map(normalize_content)});
    let digest =
        echo_agent::evolution::mutation_payload_digest(&payload).map_err(|e| e.to_string())?;
    Ok((operation_id, digest))
}

#[cfg(test)]
type AtomicBoundary = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);
#[cfg(test)]
fn evidence_atomic_barriers() -> &'static std::sync::Mutex<HashMap<(String, bool), AtomicBoundary>>
{
    static BARRIERS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<(String, bool), AtomicBoundary>>,
    > = std::sync::OnceLock::new();
    BARRIERS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn evidence_scope_root(echo_agent_dir: &Path) -> PathBuf {
    let scope_root = echo_agent_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| echo_agent_dir.to_path_buf());
    scope_root.canonicalize().unwrap_or(scope_root)
}

fn normalize_content(content: &str) -> String {
    content.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn sanitize_evidence(evidence: Vec<EvidenceRef>) -> Vec<EvidenceRef> {
    let mut result = Vec::new();
    for mut item in evidence {
        item.quote = item.quote.trim().chars().take(MAX_EVIDENCE_CHARS).collect();
        if !item.quote.is_empty() && !result.contains(&item) {
            result.push(item);
        }
        if result.len() >= MAX_EVIDENCE_ITEMS {
            break;
        }
    }
    result
}

fn candidate_fingerprint(
    kind: EvidenceKind,
    scope: &EvidenceScope,
    content: &str,
    action: &EvidenceAction,
) -> String {
    let normalized = normalize_content(content).to_lowercase();
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "{kind:?}\n{}\n{normalized}\n{}",
        scope.fingerprint_key(),
        action.fingerprint_key()
    ));
    hex::encode(hasher.finalize())
}

fn memory_type_for_kind(kind: EvidenceKind) -> Result<echo_agent::memory::MemoryType, String> {
    match kind {
        EvidenceKind::UserPreference => Ok(echo_agent::memory::MemoryType::UserPreference),
        EvidenceKind::ProjectFact => Ok(echo_agent::memory::MemoryType::ProjectFact),
        EvidenceKind::DebuggingLesson => Ok(echo_agent::memory::MemoryType::DebuggingLesson),
        EvidenceKind::ErrorResolution => Ok(echo_agent::memory::MemoryType::ErrorResolution),
        EvidenceKind::WorkflowPattern => Ok(echo_agent::memory::MemoryType::WorkflowPattern),
        EvidenceKind::Skill => {
            Err("skill evidence must use the dedicated skill candidate review flow".to_string())
        }
        EvidenceKind::MemoryConflict => {
            Err("memory conflict evidence must use an explicit merge action".to_string())
        }
    }
}

fn evidence_role_for_candidate(
    candidate: &EvidenceCandidate,
    evidence: &EvidenceRef,
) -> echo_agent::memory::MemoryEvidenceRole {
    match evidence.source_role.as_deref().map(str::to_ascii_lowercase) {
        Some(role) if role == "user" => echo_agent::memory::MemoryEvidenceRole::User,
        Some(role) if role == "assistant" => echo_agent::memory::MemoryEvidenceRole::Assistant,
        Some(role) if role == "tool" || role.starts_with("tool_") => {
            echo_agent::memory::MemoryEvidenceRole::Tool
        }
        _ if candidate.kind == EvidenceKind::UserPreference => {
            echo_agent::memory::MemoryEvidenceRole::User
        }
        _ => echo_agent::memory::MemoryEvidenceRole::Assistant,
    }
}

fn memory_trust_for_evidence(
    evidence: &[echo_agent::memory::MemoryEvidence],
) -> echo_agent::memory::MemoryTrust {
    let has_user = evidence
        .iter()
        .any(|item| item.role == echo_agent::memory::MemoryEvidenceRole::User);
    let has_assistant = evidence
        .iter()
        .any(|item| item.role == echo_agent::memory::MemoryEvidenceRole::Assistant);
    let has_tool = evidence
        .iter()
        .any(|item| item.role == echo_agent::memory::MemoryEvidenceRole::Tool);
    match [has_user, has_assistant, has_tool]
        .into_iter()
        .filter(|present| *present)
        .count()
    {
        1 if has_user => echo_agent::memory::MemoryTrust::User,
        1 if has_assistant => echo_agent::memory::MemoryTrust::Assistant,
        1 => echo_agent::memory::MemoryTrust::Tool,
        _ => echo_agent::memory::MemoryTrust::Mixed,
    }
}

fn memory_meta_for_candidate(
    candidate: &EvidenceCandidate,
) -> Result<echo_agent::memory::MemoryMeta, String> {
    let memory_type = memory_type_for_kind(candidate.kind)?;
    let source = candidate
        .memory_source
        .unwrap_or(echo_agent::memory::MemorySource::ExplicitSave);
    let topic = candidate
        .topic
        .clone()
        .filter(|topic| !topic.trim().is_empty())
        .unwrap_or_else(|| "evidence_inbox".to_string());
    let mut evidence = candidate
        .evidence
        .iter()
        .map(|item| {
            echo_agent::memory::MemoryEvidence::new(
                evidence_role_for_candidate(candidate, item),
                item.quote.clone(),
            )
        })
        .collect::<Vec<_>>();
    if candidate.kind == EvidenceKind::UserPreference {
        evidence.retain(|item| item.role == echo_agent::memory::MemoryEvidenceRole::User);
    }
    if evidence.is_empty() {
        return Err("evidence candidate requires provenance evidence".to_string());
    }
    Ok(
        echo_agent::memory::MemoryMeta::new(memory_type, source, topic)
            .with_confidence(candidate.confidence)
            .with_provenance(echo_agent::memory::MemoryProvenance::draft(
                memory_trust_for_evidence(&evidence),
                evidence,
            )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::evolution::SqliteChangeLog;
    use echo_agent::sqlite::SqliteDatabase;

    fn test_database(root: &Path) -> Result<SqliteDatabase, String> {
        SqliteDatabase::open_workspace(
            root.join("workspace.db"),
            "test-generation",
            "workspace-test",
        )
        .map_err(|error| error.to_string())
    }

    fn test_store(root: &Path) -> Result<EvidenceStore, String> {
        let evolution = std::sync::Arc::new(
            EvolutionStore::new(test_database(root)?, "workspace-test")
                .map_err(|error| error.to_string())?,
        );
        Ok(EvidenceStore::with_sqlite(evolution, root))
    }

    fn test_change_log(root: &Path) -> Result<Box<SqliteChangeLog>, String> {
        SqliteChangeLog::new(test_database(root)?, "workspace-test")
            .map(Box::new)
            .map_err(|error| error.to_string())
    }

    fn conflict_proposal() -> echo_agent::evolution::MemoryConflictProposal {
        echo_agent::evolution::MemoryConflictProposal {
            topic: "build".to_string(),
            memory_type: echo_agent::memory::MemoryType::ProjectFact,
            recommended_primary_key: "cargo".to_string(),
            members: vec![
                echo_agent::evolution::MemoryConflictMember {
                    key: "cargo".to_string(),
                    content: "Build uses cargo".to_string(),
                    confidence: 0.9,
                    status: echo_agent::memory::MemoryStatus::Draft,
                    recall_count: 0,
                    updated_at: 1,
                },
                echo_agent::evolution::MemoryConflictMember {
                    key: "make".to_string(),
                    content: "Build uses make".to_string(),
                    confidence: 0.5,
                    status: echo_agent::memory::MemoryStatus::Draft,
                    recall_count: 0,
                    updated_at: 1,
                },
            ],
        }
    }

    async fn seed_conflict(
        layer_manager: &echo_agent::evolution::MemoryLayerManager,
    ) -> Result<(), String> {
        let high = echo_agent::memory::MemoryMeta::new(
            echo_agent::memory::MemoryType::ProjectFact,
            echo_agent::memory::MemorySource::ExplicitSave,
            "build",
        )
        .with_confidence(0.9);
        let low = echo_agent::memory::MemoryMeta::new(
            echo_agent::memory::MemoryType::ProjectFact,
            echo_agent::memory::MemorySource::AutoExtracted,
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
        Ok(())
    }

    fn draft(content: &str, quote: &str) -> EvidenceCandidateDraft {
        EvidenceCandidateDraft {
            kind: EvidenceKind::ProjectFact,
            scope: None,
            content: content.to_string(),
            evidence: vec![EvidenceRef {
                source: EvidenceSource::AutoMemory,
                source_run_id: None,
                source_role: Some("assistant".to_string()),
                source_turn: Some(1),
                source_memory_key: None,
                quote: quote.to_string(),
            }],
            memory_source: None,
            topic: None,
            action: None,
            confidence: 0.8,
        }
    }

    #[test]
    fn deduplicates_by_scope_kind_and_normalized_content() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let first = store.upsert(draft("Project uses Rust", "first"))?;
        let second = store.upsert(draft("  project   uses RUST ", "second"))?;

        assert_eq!(first.candidate_id, second.candidate_id);
        assert_eq!(second.evidence.len(), 2);
        assert_eq!(store.list()?.len(), 1);
        Ok(())
    }

    #[test]
    fn candidate_current_state_round_trips_through_sqlite() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let store = test_store(&root)?;
        assert!(store.is_sqlite(), "test store must use the SQLite owner");
        let candidate = store.upsert(draft("Round trip candidate", "source"))?;
        let reloaded = store
            .get(&candidate.candidate_id)?
            .ok_or_else(|| "candidate missing after upsert".to_string())?;
        assert_eq!(reloaded.candidate_id, candidate.candidate_id);
        assert_eq!(reloaded.content, candidate.content);
        assert_eq!(reloaded.revision, candidate.revision);
        Ok(())
    }

    #[test]
    fn recorded_interactions_are_part_of_candidate_current_state() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let store = test_store(&root)?;
        let candidate = store.upsert(draft("Interaction round trip", "source"))?;
        store.record_interaction(
            &candidate.candidate_id,
            EvidenceInteractionAction::AcceptAttempt,
        )?;
        store.record_interaction(
            &candidate.candidate_id,
            EvidenceInteractionAction::AcceptFailed(EvidenceInteractionFailureKind::StaleProposal),
        )?;
        store.record_interaction(&candidate.candidate_id, EvidenceInteractionAction::Rejected)?;

        // Reading after a reopen returns the current row and every recorded
        // interaction, in the order the user interactions happened.
        let reopened = test_store(&root)?;
        let interactions = reopened.read_interactions()?;
        assert_eq!(interactions.len(), 3);
        assert_eq!(
            interactions
                .iter()
                .map(|event| event.candidate_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                candidate.candidate_id.as_str(),
                candidate.candidate_id.as_str(),
                candidate.candidate_id.as_str()
            ]
        );
        let actions = interactions
            .iter()
            .map(|event| event.action)
            .collect::<Vec<_>>();
        assert_eq!(
            actions,
            vec![
                EvidenceInteractionAction::AcceptAttempt,
                EvidenceInteractionAction::AcceptFailed(
                    EvidenceInteractionFailureKind::StaleProposal
                ),
                EvidenceInteractionAction::Rejected,
            ]
        );
        let current = reopened
            .get(&candidate.candidate_id)?
            .ok_or_else(|| "candidate missing after reopen".to_string())?;
        // Interactions are history, not status: the candidate stays pending.
        assert_eq!(current.status, EvidenceCandidateStatus::Pending);
        assert_eq!(current.revision, candidate.revision);
        assert_eq!(current.content, candidate.content);
        // Recording for an absent candidate fails closed.
        assert!(
            reopened
                .record_interaction("absent", EvidenceInteractionAction::Rejected)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn evidence_pages_bind_filters_and_only_decode_selected_rows() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|err| err.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let old = store.upsert(draft("old candidate", "first"))?;
        let newest = store.upsert(draft("new candidate", "last"))?;
        let (first, next) = store.review_page(EvidenceReviewFilter::Pending, None, 1)?;
        assert_eq!(
            first.first().map(|i| &i.candidate.candidate_id),
            Some(&newest.candidate_id)
        );
        let next = next.ok_or("missing next page")?;
        assert!(
            store
                .review_page(EvidenceReviewFilter::Expired, Some(&next), 1)
                .is_err()
        );
        assert!(
            store
                .review_page(EvidenceReviewFilter::Pending, None, 0)
                .is_err()
        );
        let (second, end) = store.review_page(EvidenceReviewFilter::Pending, Some(&next), 1)?;
        assert_eq!(
            second.first().map(|i| &i.candidate.candidate_id),
            Some(&old.candidate_id)
        );
        assert!(end.is_none());
        store.record_interaction(
            &newest.candidate_id,
            EvidenceInteractionAction::AcceptFailed(EvidenceInteractionFailureKind::StaleProposal),
        )?;
        let (filtered, more) = store.review_page(EvidenceReviewFilter::Pending, None, 1)?;
        assert!(filtered.is_empty() && more.is_some());
        assert_eq!(
            store
                .review_page(EvidenceReviewFilter::Expired, None, 1)?
                .0
                .len(),
            1
        );
        let EvidenceBackend::Sqlite(owner) = &store.backend else {
            return Err("missing owner".into());
        };
        owner.database().transaction_blocking(None,|tx|{
            tx.execute("UPDATE echo_product_review_candidate SET payload_content_id=(SELECT payload_content_id FROM echo_product_review_candidate WHERE candidate_id=?1) WHERE candidate_id=?2",[&newest.candidate_id,&old.candidate_id]).map_err(|err|echo_agent::error::ReactError::Other(err.to_string()))?;
            Ok(())
        }).map_err(|err|err.to_string())?;
        assert!(
            store
                .review_page(EvidenceReviewFilter::Expired, None, 1)
                .is_ok()
        );
        assert!(store.review_item(&old.candidate_id).is_err());
        assert!(
            store
                .review_page(EvidenceReviewFilter::Pending, Some(&next), 1)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn unwired_store_fails_explicitly_and_writes_no_file() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let root = temp.path().join(".echo");
        let store = EvidenceStore::unwired(&root);
        assert!(!store.is_sqlite());
        assert_eq!(store.path(), root.as_path());
        let error = store
            .upsert(draft("unwired candidate", "quote"))
            .err()
            .ok_or_else(|| "unwired inbox write unexpectedly succeeded".to_string())?;
        assert!(
            error.contains("EvolutionStore"),
            "error must name the required injection: {error}"
        );
        assert!(store.list().is_err());
        assert!(store.get("anything").is_err());
        assert!(store.review_items().is_err());
        assert!(!root.exists(), "unwired store created {}", root.display());
        Ok(())
    }

    #[test]
    fn rejected_candidate_is_not_resurrected_by_duplicate_evidence() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let candidate = store.upsert(draft("Keep the project fact", "first"))?;
        store.reject(&candidate.candidate_id)?;
        let duplicate = store.upsert(draft("keep the project fact", "second"))?;

        assert_eq!(duplicate.status, EvidenceCandidateStatus::Rejected);
        assert_eq!(duplicate.evidence.len(), 2);
        let rejected_item = store
            .review_item(&candidate.candidate_id)?
            .ok_or_else(|| "rejected candidate missing from audit log".to_string())?;
        assert!(!EvidenceReviewFilter::Pending.matches(&rejected_item));
        assert!(!EvidenceReviewFilter::Expired.matches(&rejected_item));
        assert!(!EvidenceReviewFilter::Undoable.matches(&rejected_item));
        Ok(())
    }

    #[test]
    fn pending_merge_candidate_refreshes_nonsemantic_proposal_metadata() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let proposal = conflict_proposal();
        let first = capture_memory_conflict(&store, &proposal)?;
        let mut refreshed = proposal;
        if let Some(member) = refreshed
            .members
            .iter_mut()
            .find(|member| member.key == "make")
        {
            member.confidence = 0.6;
            member.updated_at = 2;
        }
        let second = capture_memory_conflict(&store, &refreshed)?;

        assert_eq!(first.candidate_id, second.candidate_id);
        assert!(second.revision > first.revision);
        assert_eq!(
            second.action,
            EvidenceAction::MergeMemories {
                proposal: refreshed
            }
        );
        Ok(())
    }

    #[test]
    fn editing_does_not_reuse_fingerprint_derived_candidate_ids() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let original = store.upsert(draft("Original project fact", "first"))?;
        let edited = store.edit(&original.candidate_id, "Edited project fact")?;
        let repeated_original = store.upsert(draft("Original project fact", "second"))?;

        assert_eq!(edited.candidate_id, original.candidate_id);
        assert_ne!(repeated_original.candidate_id, original.candidate_id);
        assert_eq!(store.list()?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn accept_and_undo_are_backed_by_layered_memory() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let candidate = store.upsert(draft("Use the SQLite inbox", "decision evidence"))?;
        let memory_store = Arc::new(echo_agent::memory::InMemoryStore::new());
        let change_log = test_change_log(&temp.path().join(".echo"))?;
        let layer_manager = Arc::new(echo_agent::evolution::MemoryLayerManager::new(
            temp.path().join(".echo"),
            memory_store,
            change_log,
        ));

        let accepted = store
            .accept(&candidate.candidate_id, None, &layer_manager)
            .await?;
        assert_eq!(accepted.status, EvidenceCandidateStatus::Applied);
        assert!(accepted.target.is_some());
        let accepted_item = store
            .review_item(&candidate.candidate_id)?
            .ok_or_else(|| "accepted candidate missing from Review Inbox".to_string())?;
        assert!(EvidenceReviewFilter::Undoable.matches(&accepted_item));

        let undone = store.undo(&candidate.candidate_id, &layer_manager).await?;
        assert_eq!(undone.status, EvidenceCandidateStatus::Pending);
        assert!(undone.target.is_none());
        let review_item = store
            .review_item(&candidate.candidate_id)?
            .ok_or_else(|| "undone candidate missing from Review Inbox".to_string())?;
        assert!(!review_item.expired);
        assert!(EvidenceReviewFilter::Pending.matches(&review_item));
        Ok(())
    }

    #[tokio::test]
    async fn accepted_candidate_preserves_source_topic_and_provenance() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let memory_store = Arc::new(echo_agent::memory::InMemoryStore::new());
        let change_log = test_change_log(&temp.path().join(".echo"))?;
        let manager = Arc::new(echo_agent::evolution::MemoryLayerManager::new(
            temp.path().join(".echo"),
            memory_store,
            change_log,
        ));
        let candidate = store.upsert(EvidenceCandidateDraft {
            kind: EvidenceKind::WorkflowPattern,
            scope: None,
            content: "Repeated paper search workflow".to_string(),
            evidence: vec![EvidenceRef {
                source: EvidenceSource::TriggerDetector,
                source_run_id: Some("run-1".to_string()),
                source_role: Some("tool_sequence".to_string()),
                source_turn: None,
                source_memory_key: None,
                quote: "search_paper".to_string(),
            }],
            memory_source: Some(echo_agent::memory::MemorySource::RepeatedWorkflow),
            topic: Some("research".to_string()),
            action: None,
            confidence: 0.75,
        })?;

        store
            .accept(&candidate.candidate_id, None, &manager)
            .await?;
        let key = format!("evidence_{}", candidate.candidate_id);
        let entry = manager
            .management_entry(&key)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "accepted memory missing".to_string())?;
        assert_eq!(
            entry.entry.meta.source,
            echo_agent::memory::MemorySource::RepeatedWorkflow
        );
        assert_eq!(entry.entry.meta.topic, "research");
        assert!(entry.entry.meta.provenance.is_well_formed());
        assert_eq!(
            entry.entry.meta.provenance.evidence[0].role,
            echo_agent::memory::MemoryEvidenceRole::Tool
        );
        assert!(
            manager
                .preview_activation(&key)
                .await
                .map_err(|error| error.to_string())?
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn reviewed_skill_candidate_can_settle_its_dedicated_target() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let candidate = store.upsert(EvidenceCandidateDraft {
            kind: EvidenceKind::Skill,
            scope: None,
            content: "Use the reviewed workflow".to_string(),
            evidence: vec![EvidenceRef {
                source: EvidenceSource::BackgroundReviewer,
                source_run_id: Some("run-skill".to_string()),
                source_role: Some("assistant".to_string()),
                source_turn: None,
                source_memory_key: None,
                quote: "Use the reviewed workflow".to_string(),
            }],
            memory_source: Some(echo_agent::memory::MemorySource::AutoExtracted),
            topic: Some("reviewed-skill".to_string()),
            action: None,
            confidence: 0.9,
        })?;
        let applied = store
            .with_expected_candidate(
                &candidate.candidate_id,
                candidate.revision,
                &candidate.fingerprint,
            )
            .mark_skill_candidate_applied(&candidate.candidate_id, "reviewed-skill-1")?;
        assert_eq!(applied.status, EvidenceCandidateStatus::Applied);
        assert!(matches!(
            applied.target,
            Some(EvidenceTarget::SkillCandidate { name }) if name == "reviewed-skill-1"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn memory_merge_candidate_accepts_and_restores_exact_metadata() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let memory_store = Arc::new(echo_agent::memory::InMemoryStore::new());
        let change_log = test_change_log(&temp.path().join(".echo"))?;
        let layer_manager = Arc::new(echo_agent::evolution::MemoryLayerManager::new(
            temp.path().join(".echo"),
            memory_store,
            change_log,
        ));
        seed_conflict(&layer_manager).await?;
        let proposal = conflict_proposal();
        let candidate = capture_memory_conflict(&store, &proposal)?;

        let accepted = store
            .accept(&candidate.candidate_id, None, &layer_manager)
            .await?;
        assert_eq!(accepted.status, EvidenceCandidateStatus::Applied);
        let secondary = layer_manager
            .locate("make")
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "merged secondary memory disappeared".to_string())?;
        assert_eq!(
            secondary.1.meta.status,
            echo_agent::memory::MemoryStatus::Superseded
        );
        assert_eq!(secondary.1.meta.superseded_by.as_deref(), Some("cargo"));

        let undone = store.undo(&candidate.candidate_id, &layer_manager).await?;
        assert_eq!(undone.status, EvidenceCandidateStatus::Pending);
        let restored = layer_manager
            .locate("make")
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "undone secondary memory disappeared".to_string())?;
        assert_eq!(
            restored.1.meta.status,
            echo_agent::memory::MemoryStatus::Draft
        );
        assert_eq!(restored.1.meta.superseded_by, None);
        assert_eq!(restored.1.content, "Build uses make");
        Ok(())
    }

    #[tokio::test]
    async fn stale_memory_merge_candidate_fails_before_mutation() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let memory_store = Arc::new(echo_agent::memory::InMemoryStore::new());
        let change_log = test_change_log(&temp.path().join(".echo"))?;
        let layer_manager = Arc::new(echo_agent::evolution::MemoryLayerManager::new(
            temp.path().join(".echo"),
            memory_store,
            change_log,
        ));
        seed_conflict(&layer_manager).await?;
        let proposal = conflict_proposal();
        let candidate = capture_memory_conflict(&store, &proposal)?;
        let changed_meta = echo_agent::memory::MemoryMeta::new(
            echo_agent::memory::MemoryType::ProjectFact,
            echo_agent::memory::MemorySource::ExplicitSave,
            "build",
        )
        .with_confidence(0.5);
        layer_manager
            .write_memory("make", "Build uses ninja", changed_meta)
            .await
            .map_err(|error| error.to_string())?;

        let error = store
            .accept(&candidate.candidate_id, None, &layer_manager)
            .await
            .err()
            .ok_or_else(|| "stale merge unexpectedly succeeded".to_string())?;
        assert!(error.contains("refresh Review Inbox"));
        let current = layer_manager
            .locate("make")
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "stale secondary memory disappeared".to_string())?;
        assert_eq!(current.1.content, "Build uses ninja");
        assert_eq!(
            current.1.meta.status,
            echo_agent::memory::MemoryStatus::Draft
        );
        let review_item = store
            .review_item(&candidate.candidate_id)?
            .ok_or_else(|| "stale candidate missing from Review Inbox".to_string())?;
        assert!(review_item.expired);
        assert!(EvidenceReviewFilter::Expired.matches(&review_item));
        assert!(!EvidenceReviewFilter::Pending.matches(&review_item));
        Ok(())
    }

    #[test]
    fn refreshed_candidate_clears_older_stale_marker() -> Result<(), String> {
        let temp = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = test_store(&temp.path().join(".echo"))?;
        let proposal = conflict_proposal();
        let candidate = capture_memory_conflict(&store, &proposal)?;
        store.record_interaction(
            &candidate.candidate_id,
            EvidenceInteractionAction::AcceptFailed(EvidenceInteractionFailureKind::StaleProposal),
        )?;
        let expired = store
            .review_item(&candidate.candidate_id)?
            .ok_or_else(|| "candidate missing after stale interaction".to_string())?;
        assert!(expired.expired);

        let mut refreshed = proposal;
        if let Some(member) = refreshed
            .members
            .iter_mut()
            .find(|member| member.key == "make")
        {
            member.updated_at = member.updated_at.saturating_add(1);
        }
        capture_memory_conflict(&store, &refreshed)?;
        let current = store
            .review_item(&candidate.candidate_id)?
            .ok_or_else(|| "refreshed candidate missing".to_string())?;
        assert!(!current.expired);
        Ok(())
    }
    struct AtomicEvidenceFixture {
        _root: tempfile::TempDir,
        store: EvidenceStore,
        evolution: Arc<EvolutionStore>,
        manager: Arc<echo_agent::evolution::MemoryLayerManager>,
    }

    fn atomic_evidence_fixture() -> Result<AtomicEvidenceFixture, String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let database = SqliteDatabase::open_workspace_core(
            root.path().join("state.sqlite"),
            "atomic-evidence",
            "workspace-test",
        )
        .map_err(|e| e.to_string())?;
        let evolution = Arc::new(
            EvolutionStore::new(database.clone(), "workspace-test").map_err(|e| e.to_string())?,
        );
        let committer = Arc::new(
            echo_agent::evolution::SqliteMemoryMutationCommitter::new(database, "workspace-test")
                .map_err(|e| e.to_string())?,
        );
        let manager = Arc::new(
            echo_agent::evolution::MemoryLayerManager::try_new_with_warm_committer(
                root.path().to_path_buf(),
                committer,
            )
            .map_err(|e| e.to_string())?,
        );
        let store = EvidenceStore::with_sqlite(evolution.clone(), root.path());
        Ok(AtomicEvidenceFixture {
            _root: root,
            store,
            evolution,
            manager,
        })
    }

    fn atomic_barrier(
        candidate_id: &str,
        after_commit: bool,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, observe) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        evidence_atomic_barriers()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((candidate_id.to_owned(), after_commit), (entered, held));
        (observe, release)
    }

    fn candidate_memory_key(candidate: &EvidenceCandidate) -> String {
        format!("evidence_{}", candidate.candidate_id)
    }

    #[tokio::test]
    async fn atomic_accept_rejects_concurrent_edit_before_any_memory_effect() -> Result<(), String>
    {
        let fixture = atomic_evidence_fixture()?;
        let candidate = fixture.store.upsert(draft("original value", "source"))?;
        let (entered, release) = atomic_barrier(&candidate.candidate_id, false);
        let store = fixture.store.clone();
        let manager = fixture.manager.clone();
        let id = candidate.candidate_id.clone();
        let accept = tokio::spawn(async move { store.accept(&id, None, &manager).await });
        tokio::time::timeout(std::time::Duration::from_secs(3), entered)
            .await
            .map_err(|e| format!("atomic boundary was not reached: {e}"))?
            .map_err(|e| e.to_string())?;
        let peer = EvidenceStore::with_sqlite(fixture.evolution.clone(), fixture._root.path());
        let edited = peer.edit(&candidate.candidate_id, "new reviewed value")?;
        release
            .send(())
            .map_err(|_| "accept barrier disappeared".to_string())?;
        let failure = accept
            .await
            .map_err(|e| e.to_string())?
            .err()
            .ok_or_else(|| "stale accept succeeded".to_string())?;
        assert!(failure.contains("candidate changed"));
        assert!(
            fixture
                .manager
                .locate(&candidate_memory_key(&candidate))
                .await
                .map_err(|e| e.to_string())?
                .is_none()
        );
        assert_eq!(
            fixture
                .store
                .get(&candidate.candidate_id)?
                .map(|c| (c.content, c.status, c.revision)),
            Some((
                edited.content,
                EvidenceCandidateStatus::Pending,
                edited.revision
            ))
        );
        assert!(
            fixture
                .evolution
                .operations()
                .history("memory_operation")
                .map_err(|e| e.to_string())?
                .is_empty()
        );
        assert!(
            fixture
                .evolution
                .operations()
                .history("evidence_action")
                .map_err(|e| e.to_string())?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn atomic_duplicate_accept_returns_one_original_action_receipt() -> Result<(), String> {
        let fixture = atomic_evidence_fixture()?;
        let candidate = fixture.store.upsert(draft("one value", "source"))?;
        let (entered, release) = atomic_barrier(&candidate.candidate_id, false);
        let store = fixture.store.clone();
        let manager = fixture.manager.clone();
        let id = candidate.candidate_id.clone();
        let first = tokio::spawn(async move { store.accept(&id, None, &manager).await });
        tokio::time::timeout(std::time::Duration::from_secs(3), entered)
            .await
            .map_err(|e| format!("atomic boundary was not reached: {e}"))?
            .map_err(|e| e.to_string())?;
        let second = fixture
            .store
            .accept(&candidate.candidate_id, None, &fixture.manager)
            .await?;
        release
            .send(())
            .map_err(|_| "first accept disappeared".to_string())?;
        let first = first.await.map_err(|e| e.to_string())??;
        assert_eq!(first.revision, second.revision);
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(
            fixture
                .evolution
                .operations()
                .history("memory_operation")
                .map_err(|e| e.to_string())?
                .len(),
            1
        );
        assert_eq!(
            fixture
                .evolution
                .operations()
                .history("evidence_action")
                .map_err(|e| e.to_string())?
                .len(),
            1
        );
        let (id, digest) = evidence_action_identity("accept", &candidate, None)?;
        assert!(
            fixture
                .evolution
                .evidence_action_receipt(&id, [0; 32])
                .is_err()
        );
        assert!(
            fixture
                .evolution
                .evidence_action_receipt(&id, digest)?
                .is_some()
        );
        Ok(())
    }

    #[tokio::test]
    async fn candidate_terminal_write_failure_rolls_back_memory_audit_and_both_receipts()
    -> Result<(), String> {
        let fixture = atomic_evidence_fixture()?;
        let candidate = fixture.store.upsert(draft("transaction value", "source"))?;
        fixture.evolution.database().transaction_blocking(None,|transaction|{
            transaction.execute_batch("CREATE TRIGGER echo_agent_evidence_atomic_fault BEFORE UPDATE ON echo_product_review_candidate WHEN NEW.status='applied' BEGIN SELECT RAISE(ABORT,'injected terminal persistence failure'); END").map_err(|e|echo_agent::error::ReactError::Other(e.to_string()))?;Ok(())
        }).map_err(|e|e.to_string())?;
        assert!(
            fixture
                .store
                .accept(&candidate.candidate_id, None, &fixture.manager)
                .await
                .is_err()
        );
        assert!(
            fixture
                .manager
                .locate(&candidate_memory_key(&candidate))
                .await
                .map_err(|e| e.to_string())?
                .is_none()
        );
        assert_eq!(
            fixture
                .store
                .get(&candidate.candidate_id)?
                .map(|c| c.status),
            Some(EvidenceCandidateStatus::Pending)
        );
        assert!(
            fixture
                .evolution
                .change_log_dyn()
                .query(&echo_agent::evolution::ChangeFilter::new())
                .map_err(|e| e.to_string())?
                .is_empty()
        );
        assert!(
            fixture
                .evolution
                .operations()
                .history("memory_operation")
                .map_err(|e| e.to_string())?
                .is_empty()
        );
        assert!(
            fixture
                .evolution
                .operations()
                .history("evidence_action")
                .map_err(|e| e.to_string())?
                .is_empty()
        );
        fixture
            .evolution
            .database()
            .transaction_blocking(None, |transaction| {
                transaction
                    .execute_batch("DROP TRIGGER echo_agent_evidence_atomic_fault")
                    .map_err(|e| echo_agent::error::ReactError::Other(e.to_string()))?;
                Ok(())
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(
            fixture
                .store
                .accept(&candidate.candidate_id, None, &fixture.manager)
                .await?
                .status,
            EvidenceCandidateStatus::Applied
        );
        Ok(())
    }

    #[tokio::test]
    async fn merge_cancel_before_commit_is_empty_and_after_commit_returns_durable_receipt()
    -> Result<(), String> {
        let fixture = atomic_evidence_fixture()?;
        seed_conflict(&fixture.manager).await?;
        let candidate = capture_memory_conflict(&fixture.store, &conflict_proposal())?;
        let before = fixture
            .evolution
            .operations()
            .history("memory_operation")
            .map_err(|e| e.to_string())?
            .len();
        let (entered, _release) = atomic_barrier(&candidate.candidate_id, false);
        let store = fixture.store.clone();
        let manager = fixture.manager.clone();
        let id = candidate.candidate_id.clone();
        let cancelled = tokio::spawn(async move { store.accept(&id, None, &manager).await });
        tokio::time::timeout(std::time::Duration::from_secs(3), entered)
            .await
            .map_err(|e| format!("atomic boundary was not reached: {e}"))?
            .map_err(|e| e.to_string())?;
        cancelled.abort();
        assert!(cancelled.await.err().is_some_and(|e| e.is_cancelled()));
        assert_eq!(
            fixture
                .store
                .get(&candidate.candidate_id)?
                .map(|c| c.status),
            Some(EvidenceCandidateStatus::Pending)
        );
        assert_eq!(
            fixture
                .evolution
                .operations()
                .history("memory_operation")
                .map_err(|e| e.to_string())?
                .len(),
            before
        );
        assert_eq!(
            fixture
                .manager
                .locate("make")
                .await
                .map_err(|e| e.to_string())?
                .map(|v| v.1.meta.status),
            Some(echo_agent::memory::MemoryStatus::Draft)
        );
        let (entered, _release) = atomic_barrier(&candidate.candidate_id, true);
        let store = fixture.store.clone();
        let manager = fixture.manager.clone();
        let id = candidate.candidate_id.clone();
        let cancelled = tokio::spawn(async move { store.accept(&id, None, &manager).await });
        tokio::time::timeout(std::time::Duration::from_secs(3), entered)
            .await
            .map_err(|e| format!("atomic boundary was not reached: {e}"))?
            .map_err(|e| e.to_string())?;
        cancelled.abort();
        assert!(cancelled.await.err().is_some_and(|e| e.is_cancelled()));
        let committed = fixture
            .store
            .get(&candidate.candidate_id)?
            .ok_or_else(|| "merged candidate missing".to_string())?;
        assert_eq!(committed.status, EvidenceCandidateStatus::Applied);
        assert_eq!(
            fixture
                .manager
                .locate("make")
                .await
                .map_err(|e| e.to_string())?
                .map(|v| v.1.meta.status),
            Some(echo_agent::memory::MemoryStatus::Superseded)
        );
        let peer = EvidenceStore::with_sqlite(fixture.evolution.clone(), fixture._root.path());
        let retry = peer
            .accept(&candidate.candidate_id, None, &fixture.manager)
            .await?;
        assert_eq!(retry.revision, committed.revision);
        assert_eq!(
            fixture
                .evolution
                .operations()
                .history("memory_operation")
                .map_err(|e| e.to_string())?
                .len(),
            before + 1
        );
        Ok(())
    }

    #[tokio::test]
    async fn undo_response_loss_is_idempotent_and_non_tip_memory_is_preserved() -> Result<(), String>
    {
        let fixture = atomic_evidence_fixture()?;
        let candidate = fixture
            .store
            .upsert(draft("original undo value", "source"))?;
        fixture
            .store
            .accept(&candidate.candidate_id, None, &fixture.manager)
            .await?;
        let (entered, _release) = atomic_barrier(&candidate.candidate_id, true);
        let store = fixture.store.clone();
        let manager = fixture.manager.clone();
        let id = candidate.candidate_id.clone();
        let cancelled = tokio::spawn(async move { store.undo(&id, &manager).await });
        tokio::time::timeout(std::time::Duration::from_secs(3), entered)
            .await
            .map_err(|e| format!("atomic boundary was not reached: {e}"))?
            .map_err(|e| e.to_string())?;
        cancelled.abort();
        assert!(cancelled.await.err().is_some_and(|e| e.is_cancelled()));
        let undone = fixture
            .store
            .undo(&candidate.candidate_id, &fixture.manager)
            .await?;
        assert_eq!(undone.status, EvidenceCandidateStatus::Pending);
        assert!(undone.target.is_none());
        assert!(
            fixture
                .manager
                .locate(&candidate_memory_key(&candidate))
                .await
                .map_err(|e| e.to_string())?
                .is_none()
        );
        let accepted = fixture
            .store
            .accept(&candidate.candidate_id, None, &fixture.manager)
            .await?;
        let key = candidate_memory_key(&candidate);
        let meta = echo_agent::memory::MemoryMeta::new(
            echo_agent::memory::MemoryType::ProjectFact,
            echo_agent::memory::MemorySource::ExplicitSave,
            "external later edit",
        );
        fixture
            .manager
            .write_memory(&key, "later external value", meta)
            .await
            .map_err(|e| e.to_string())?;
        assert!(
            fixture
                .store
                .undo(&candidate.candidate_id, &fixture.manager)
                .await
                .is_err()
        );
        assert_eq!(
            fixture
                .manager
                .locate(&key)
                .await
                .map_err(|e| e.to_string())?
                .map(|v| v.1.content),
            Some("later external value".into())
        );
        assert_eq!(
            fixture
                .store
                .get(&candidate.candidate_id)?
                .map(|c| c.revision),
            Some(accepted.revision)
        );
        Ok(())
    }

    #[tokio::test]
    async fn prepared_memory_same_value_aba_and_foreign_owner_cannot_commit_candidate()
    -> Result<(), String> {
        let fixture = atomic_evidence_fixture()?;
        let candidate = fixture.store.upsert(draft("ABA preserved", "source"))?;
        fixture
            .store
            .accept(&candidate.candidate_id, None, &fixture.manager)
            .await?;
        let (entered, release) = atomic_barrier(&candidate.candidate_id, false);
        let store = fixture.store.clone();
        let manager = fixture.manager.clone();
        let id = candidate.candidate_id.clone();
        let undo = tokio::spawn(async move { store.undo(&id, &manager).await });
        tokio::time::timeout(std::time::Duration::from_secs(3), entered)
            .await
            .map_err(|e| format!("atomic boundary was not reached: {e}"))?
            .map_err(|e| e.to_string())?;
        let key = candidate_memory_key(&candidate);
        let meta = echo_agent::memory::MemoryMeta::new(
            echo_agent::memory::MemoryType::ProjectFact,
            echo_agent::memory::MemorySource::ExplicitSave,
            "ABA external",
        );
        fixture
            .manager
            .write_memory(&key, "temporary", meta.clone())
            .await
            .map_err(|e| e.to_string())?;
        fixture
            .manager
            .write_memory(&key, "ABA preserved", meta)
            .await
            .map_err(|e| e.to_string())?;
        release
            .send(())
            .map_err(|_| "undo disappeared".to_string())?;
        assert!(undo.await.map_err(|e| e.to_string())?.is_err());
        assert_eq!(
            fixture
                .store
                .get(&candidate.candidate_id)?
                .map(|c| c.status),
            Some(EvidenceCandidateStatus::Applied)
        );
        let foreign = atomic_evidence_fixture()?;
        assert!(
            fixture
                .store
                .accept(&candidate.candidate_id, None, &foreign.manager)
                .await
                .is_err(),
            "foreign SQL owner silently became a fallback"
        );
        Ok(())
    }
    #[tokio::test]
    async fn accepting_existing_approved_fact_does_not_downgrade_or_delete_it_on_undo()
    -> Result<(), String> {
        use echo_agent::memory::{
            MemoryApproval, MemoryEvidence, MemoryEvidenceRole, MemoryMeta, MemoryProvenance,
            MemorySource, MemoryStatus, MemoryTrust, MemoryType, TypedMemoryStore,
        };
        let fixture = atomic_evidence_fixture()?;
        let candidate = fixture
            .store
            .upsert(draft("approved existing fact", "source"))?;
        let key = candidate_memory_key(&candidate);
        let mut provenance = MemoryProvenance::draft(
            MemoryTrust::User,
            vec![MemoryEvidence::new(
                MemoryEvidenceRole::User,
                "approved existing fact",
            )],
        );
        provenance.approval = Some(MemoryApproval::new("preexisting-approval", "reviewer", 1));
        let meta = MemoryMeta::new(
            MemoryType::ProjectFact,
            MemorySource::ExplicitSave,
            "preexisting",
        )
        .with_status(MemoryStatus::Active)
        .with_provenance(provenance);
        TypedMemoryStore::new(fixture.manager.memory_store())
            .put_typed(
                echo_agent::evolution::layer::WARM_NAMESPACE,
                &key,
                "approved existing fact",
                meta.clone(),
            )
            .await
            .map_err(|e| e.to_string())?;
        let accepted = fixture
            .store
            .accept(&candidate.candidate_id, None, &fixture.manager)
            .await?;
        assert!(matches!(
            accepted.target,
            Some(EvidenceTarget::Memory {
                memory_effect: false,
                batch_id: None,
                ..
            })
        ));
        assert!(
            fixture
                .evolution
                .operations()
                .history("memory_operation")
                .map_err(|e| e.to_string())?
                .is_empty()
        );
        let undone = fixture
            .store
            .undo(&candidate.candidate_id, &fixture.manager)
            .await?;
        assert_eq!(undone.status, EvidenceCandidateStatus::Pending);
        let current = fixture
            .manager
            .locate(&key)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "undo deleted preexisting approved fact".to_string())?
            .1;
        assert_eq!(current.content, "approved existing fact");
        assert_eq!(current.meta, meta);
        Ok(())
    }
    #[tokio::test]
    async fn reviewed_candidate_witness_is_checked_by_each_mutation_owner() -> Result<(), String> {
        let fixture = atomic_evidence_fixture()?;
        let first = fixture.store.upsert(draft("reviewed original", "source"))?;
        let reviewed = fixture.store.with_expected_candidate(
            &first.candidate_id,
            first.revision,
            &first.fingerprint,
        );
        let other = fixture.store.upsert(draft("different target", "source"))?;
        assert!(reviewed.reject(&other.candidate_id).is_err());
        assert!(
            reviewed
                .edit(&other.candidate_id, "wrong mutation")
                .is_err()
        );
        assert_eq!(
            fixture
                .store
                .get(&other.candidate_id)?
                .ok_or("missing other")?
                .revision,
            other.revision
        );
        assert!(fixture.store.read_interactions()?.is_empty());
        let current = fixture.store.with_expected_candidate(
            &other.candidate_id,
            other.revision,
            &other.fingerprint,
        );
        current.reject(&other.candidate_id)?;
        assert!(current.reject(&other.candidate_id).is_err());
        let events = fixture.store.read_interactions()?;
        assert!(
            matches!(events.as_slice(), [event] if event.candidate_id==other.candidate_id && event.action==EvidenceInteractionAction::Rejected)
        );
        let changed = fixture
            .store
            .edit(&first.candidate_id, "updated after page read")?;
        assert!(
            reviewed
                .edit(&first.candidate_id, "stale edit")
                .is_err_and(|error| error.contains("candidate changed"))
        );
        assert!(
            reviewed
                .reject(&first.candidate_id)
                .is_err_and(|error| error.contains("candidate changed"))
        );
        assert!(
            reviewed
                .accept(&first.candidate_id, None, &fixture.manager)
                .await
                .is_err_and(|error| error.contains("candidate changed"))
        );
        assert!(
            reviewed
                .undo(&first.candidate_id, &fixture.manager)
                .await
                .is_err_and(|error| error.contains("candidate changed"))
        );
        let actual = fixture
            .store
            .get(&first.candidate_id)?
            .ok_or("candidate missing")?;
        assert_eq!(actual.revision, changed.revision);
        assert_eq!(actual.content, changed.content);
        assert!(
            fixture
                .manager
                .locate(&candidate_memory_key(&first))
                .await
                .map_err(|error| error.to_string())?
                .is_none()
        );
        Ok(())
    }
}
