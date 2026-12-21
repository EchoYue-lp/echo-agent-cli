//! 原TaskRuntime当前行的只读查询适配；无文件重放或图读取旁路。
use super::store::RunSummary;
use super::types::{
    Artifact, RunStateSnapshot, RuntimeTaskEvent, TaskRun, TaskRunPage, TaskRunStatus,
};

/// Read store over one `TaskRuntimeShadow` authority. Cheap to clone (one Arc).
///
/// The read model is the authority's own: for the file backend it is the
/// journal/checkpoint projections, for the SQLite backend it is the current
/// business rows. No second store or replay is involved.
#[derive(Clone)]
pub(crate) struct FileTaskStore {
    shadow: std::sync::Arc<dyn super::store::TaskRuntimeShadow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskRunLoadIssue {
    pub run_id: String,
    pub error: String,
}

#[derive(Debug, Default)]
pub(crate) struct TaskRunScan {
    pub runs: Vec<TaskRun>,
    pub issues: Vec<TaskRunLoadIssue>,
}

// Read-only cursor state travels with the caller, never in a second registry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct TaskRunPageKey {
    pub(crate) created_at: chrono::DateTime<chrono::Utc>,
    pub(crate) run_id: String,
}

impl From<&TaskRun> for TaskRunPageKey {
    fn from(run: &TaskRun) -> Self {
        Self {
            created_at: run.created_at,
            run_id: run.run_id.clone(),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskRunContinuation {
    version: u8,
    workspace_id: String,
    workspace_generation: String,
    statuses: Vec<String>,
    limit: usize,
    upper: TaskRunPageKey,
    after: TaskRunPageKey,
}

/// Header-only SQL inventory query. Current entity payloads are loaded only
/// for selected headers; task/attempt/history families are never hydrated.
#[derive(Default)]
pub(crate) struct RunHeaderQuery<'a> {
    pub(crate) workspace_id: Option<&'a str>,
    pub(crate) conversation_id: Option<&'a str>,
    pub(crate) statuses: &'a [TaskRunStatus],
    pub(crate) visible_only: bool,
    pub(crate) upper: Option<&'a TaskRunPageKey>,
    pub(crate) after: Option<&'a TaskRunPageKey>,
    pub(crate) limit: Option<usize>,
}

impl FileTaskStore {
    /// Read through a store's already-owned authority instance.
    pub(crate) fn from_shadow(shadow: std::sync::Arc<dyn super::store::TaskRuntimeShadow>) -> Self {
        Self { shadow }
    }

    fn read_run_state_resilient(
        &self,
        run_id: &str,
    ) -> Result<Option<RunStateSnapshot>, FileReadError> {
        self.shadow.read_run_state(run_id).map_err(Into::into)
    }

    pub(crate) fn get_run(&self, run_id: &str) -> Result<Option<TaskRun>, FileReadError> {
        Ok(self
            .read_run_state_resilient(run_id)?
            .map(|state| state.run))
    }

    /// Read the checkpoint-backed runtime projection after validating and
    /// repairing its event suffix through the one shadow authority.
    pub(crate) fn get_run_state(
        &self,
        run_id: &str,
    ) -> Result<Option<RunStateSnapshot>, FileReadError> {
        self.read_run_state_resilient(run_id)
    }

    /// Enumerate every run under root, returning the run headers ordered by
    /// `created_at` descending (matching SQL `list_runs_in` ordering). Replaces
    /// `SELECT ... FROM tr_runs ORDER BY created_at DESC`.
    ///
    /// Each candidate must own a valid event authority; its checkpoint is
    /// recovered and only a missing journal tail is replayed. Cost is
    /// O(runs + missing tails), while the shadow LRU bounds retained journal
    /// handles and fold state after the scan.
    pub(crate) fn scan_runs(&self) -> Result<TaskRunScan, FileReadError> {
        let mut runs = Vec::new();
        let mut issues = Vec::new();
        for run_id in self.shadow.list_run_ids()? {
            match self.read_run_state_resilient(&run_id) {
                Ok(Some(state)) => runs.push(state.run),
                Ok(None) => {}
                Err(error) => issues.push(TaskRunLoadIssue {
                    run_id,
                    error: error.to_string(),
                }),
            }
        }
        // Descending by created_at (stable on ties, matching SQL behavior closely
        // enough for the run-list UI; exact tie-break is not load-bearing here).
        runs.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(TaskRunScan { runs, issues })
    }

    /// The same provenance rule serves latest-conversation and historical views.
    pub(crate) fn task_ui_visible(&self, state: &RunStateSnapshot) -> Result<bool, FileReadError> {
        Ok(super::business_tables::state::task_run_ui_visible(
            &state.run,
            state.execution_profile,
        ))
    }

    /// Bound retained headers and transport. ID enumeration and authority recovery
    /// still scan the collection; this is not a persistent index or a transaction snapshot.
    pub(crate) fn task_run_page(
        &self,
        workspace_id: &str,
        workspace_generation: &str,
        statuses: &[TaskRunStatus],
        limit: usize,
        continuation: Option<&str>,
    ) -> Result<TaskRunPage, FileReadError> {
        if !(1..=20).contains(&limit) || workspace_generation.is_empty() {
            return Err(FileReadError::InvalidPlan(
                "task page requires a generation and limit 1..20".into(),
            ));
        }
        let mut status_keys = statuses
            .iter()
            .map(|value| value.as_str().to_string())
            .collect::<Vec<_>>();
        status_keys.sort();
        status_keys.dedup();
        let cursor = continuation
            .map(|value| {
                if value.chars().take(4097).count() > 4096 {
                    return Err(FileReadError::InvalidPlan(
                        "task continuation is too long".into(),
                    ));
                }
                let cursor: TaskRunContinuation = serde_json::from_str(value).map_err(|error| {
                    FileReadError::InvalidPlan(format!("invalid task continuation: {error}"))
                })?;
                if cursor.version != 1
                    || cursor.workspace_id != workspace_id
                    || cursor.workspace_generation != workspace_generation
                    || cursor.statuses != status_keys
                    || cursor.limit != limit
                    || cursor.after > cursor.upper
                {
                    return Err(FileReadError::InvalidPlan(
                        "task continuation does not match this query; refresh the list".into(),
                    ));
                }
                Ok(cursor)
            })
            .transpose()?;
        let mut upper = cursor.as_ref().map(|value| value.upper.clone());
        let mut items = Vec::with_capacity(limit.saturating_add(1));
        let header_query = RunHeaderQuery {
            workspace_id: Some(workspace_id),
            statuses,
            visible_only: true,
            upper: cursor.as_ref().map(|value| &value.upper),
            after: cursor.as_ref().map(|value| &value.after),
            limit: Some(limit.saturating_add(1)),
            ..Default::default()
        };
        if let Some(headers) = self.shadow.query_run_headers(&header_query)? {
            items = headers;
            if upper.is_none() {
                upper = items.first().map(TaskRunPageKey::from);
            }
        } else {
            for run_id in self.shadow.list_task_query_run_ids()? {
                // Unlike the generic legacy list, a failed candidate is not silently
                // omitted: a partial collection must not look like a complete page.
                let Some(state) = self.read_run_state_resilient(&run_id)? else {
                    continue;
                };
                if state.run.workspace_id != workspace_id {
                    return Err(FileReadError::InvalidPlan(format!(
                        "TaskRun {run_id} belongs to another workspace"
                    )));
                }
                if (!statuses.is_empty() && !statuses.contains(&state.run.status))
                    || !self.task_ui_visible(&state)?
                {
                    continue;
                }
                let key = TaskRunPageKey::from(&state.run);
                if let Some(cursor) = &cursor {
                    if key > cursor.upper || key >= cursor.after {
                        continue;
                    }
                } else if upper.as_ref().is_none_or(|value| key > *value) {
                    upper = Some(key);
                }
                items.push(state.run);
                items.sort_by(|left, right| {
                    right
                        .created_at
                        .cmp(&left.created_at)
                        .then_with(|| right.run_id.cmp(&left.run_id))
                });
                items.truncate(limit.saturating_add(1));
            }
        }
        let has_more = items.len() > limit;
        items.truncate(limit);
        let next_continuation = if has_more {
            match (upper, items.last()) {
                (Some(upper), Some(last)) => Some(
                    serde_json::to_string(&TaskRunContinuation {
                        version: 1,
                        workspace_id: workspace_id.to_string(),
                        workspace_generation: workspace_generation.to_string(),
                        statuses: status_keys,
                        limit,
                        upper,
                        after: TaskRunPageKey::from(last),
                    })
                    .map_err(|error| FileReadError::InvalidPlan(error.to_string()))?,
                ),
                _ => {
                    return Err(FileReadError::InvalidPlan(
                        "task page lost its continuation position".into(),
                    ));
                }
            }
        } else {
            None
        };
        Ok(TaskRunPage {
            items,
            next_continuation,
        })
    }

    pub(crate) fn list_runs(&self) -> Result<Vec<TaskRun>, FileReadError> {
        if let Some(headers) = self.shadow.query_run_headers(&RunHeaderQuery::default())? {
            return Ok(headers);
        }
        let scan = self.scan_runs()?;
        for issue in scan.issues {
            tracing::warn!(
                run_id = %issue.run_id,
                error = %issue.error,
                "isolating unreadable TaskRun from collection query"
            );
        }
        Ok(scan.runs)
    }

    /// 会话归属与任务面板可见性无关。只有限定用途的定位请求才传上限。
    pub(crate) fn runs_in_conversation(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<TaskRun>, FileReadError> {
        if let Some(runs) = self.shadow.query_run_headers(&RunHeaderQuery {
            workspace_id: Some(workspace_id),
            conversation_id: Some(conversation_id),
            limit,
            ..Default::default()
        })? {
            return Ok(runs);
        }
        // 仅无头查询能力的适配器走扫描。缺行不能让删除漏项或让歧义变成唯一。
        let scan = self.scan_runs()?;
        if let Some(issue) = scan.issues.first() {
            return Err(FileReadError::InvalidPlan(format!(
                "cannot enumerate conversation runs: {}: {}",
                issue.run_id, issue.error
            )));
        }
        Ok(scan
            .runs
            .into_iter()
            .filter(|run| {
                run.workspace_id == workspace_id && run.conversation_id == conversation_id
            })
            .take(limit.unwrap_or(usize::MAX))
            .collect())
    }

    /// Four-field projection of the conversation lookup. Same scope, ordering
    /// and limit as `runs_in_conversation`; `None` from a backend without a
    /// summary query falls back to the full read, never to a second scan.
    pub(crate) fn run_summaries_in_conversation(
        &self,
        workspace_id: &str,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<RunSummary>, FileReadError> {
        if let Some(summaries) = self.shadow.query_run_summaries(&RunHeaderQuery {
            workspace_id: Some(workspace_id),
            conversation_id: Some(conversation_id),
            limit,
            ..Default::default()
        })? {
            return Ok(summaries);
        }
        self.runs_in_conversation(workspace_id, conversation_id, limit)
            .map(|runs| runs.into_iter().map(RunSummary::from).collect())
    }

    /// Most recent run for a conversation (replaces
    /// `SELECT ... WHERE conversation_id = ? ORDER BY created_at DESC LIMIT 1`).
    pub(crate) fn latest_run_for_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<TaskRun>, FileReadError> {
        if let Some(headers) = self.shadow.query_run_headers(&RunHeaderQuery {
            conversation_id: Some(conversation_id),
            limit: Some(1),
            ..Default::default()
        })? {
            return Ok(headers.into_iter().next());
        }
        Ok(self
            .list_runs()?
            .into_iter()
            .find(|r| r.conversation_id == conversation_id))
    }

    /// Find an in-progress (Running or Paused) run for a conversation, if any.
    /// Replaces `WHERE conversation_id = ? AND status IN ('running','paused')`.
    pub(crate) fn find_in_progress_run_by_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<TaskRun>, FileReadError> {
        if let Some(headers) = self.shadow.query_run_headers(&RunHeaderQuery {
            conversation_id: Some(conversation_id),
            statuses: &[TaskRunStatus::Running, TaskRunStatus::Paused],
            limit: Some(1),
            ..Default::default()
        })? {
            return Ok(headers.into_iter().next());
        }
        Ok(self.list_runs()?.into_iter().find(|r| {
            r.conversation_id == conversation_id
                && matches!(
                    r.status,
                    super::types::TaskRunStatus::Running | super::types::TaskRunStatus::Paused
                )
        }))
    }

    /// Runs whose status is in `statuses` (replaces
    /// `WHERE status IN (...)`). Empty `statuses` → empty result.
    pub(crate) fn list_runs_in(
        &self,
        statuses: &[super::types::TaskRunStatus],
    ) -> Result<Vec<TaskRun>, FileReadError> {
        if statuses.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(headers) = self.shadow.query_run_headers(&RunHeaderQuery {
            statuses,
            ..Default::default()
        })? {
            return Ok(headers);
        }
        Ok(self
            .list_runs()?
            .into_iter()
            .filter(|r| statuses.contains(&r.status))
            .collect())
    }

    /// Four-field projection of the status lookup. Empty `statuses` stays empty,
    /// exactly like the full query; errors are propagated without rescanning.
    pub(crate) fn list_run_summaries_in(
        &self,
        statuses: &[TaskRunStatus],
    ) -> Result<Vec<RunSummary>, FileReadError> {
        if statuses.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(summaries) = self.shadow.query_run_summaries(&RunHeaderQuery {
            statuses,
            ..Default::default()
        })? {
            return Ok(summaries);
        }
        self.list_runs_in(statuses)
            .map(|runs| runs.into_iter().map(RunSummary::from).collect())
    }

    pub(crate) fn list_events(
        &self,
        run_id: &str,
        since_seq: i64,
    ) -> Result<Vec<RuntimeTaskEvent>, FileReadError> {
        let after_sequence = u64::try_from(since_seq).unwrap_or_default();
        self.shadow
            .read_events_after(run_id, after_sequence)
            .map_err(FileReadError::Shadow)
    }

    pub(crate) fn list_events_bounded(
        &self,
        run_id: &str,
        since_seq: i64,
        limit: usize,
    ) -> Result<Vec<RuntimeTaskEvent>, FileReadError> {
        let after_sequence = u64::try_from(since_seq).unwrap_or_default();
        self.shadow
            .read_events_after_bounded(run_id, after_sequence, limit)
            .map_err(FileReadError::Shadow)
    }

    /// Artifacts come from the journal-derived incremental history segment.
    /// Query cost is proportional to returned artifacts plus an uncheckpointed
    /// journal suffix, not the full journal length.
    pub(crate) fn list_artifacts(&self, run_id: &str) -> Result<Vec<Artifact>, FileReadError> {
        self.shadow
            .read_artifacts_projection(run_id)
            .map_err(FileReadError::Shadow)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FileReadError {
    #[error(transparent)]
    Shadow(#[from] super::file_shadow::ShadowError),
    #[error("invalid task graph: {0}")]
    InvalidPlan(String),
}
