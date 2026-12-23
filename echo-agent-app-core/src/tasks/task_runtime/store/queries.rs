//! 读取当前 SQL 行。工作区操作租约由调用者持有至整个查询或多页筛选结束。
//! 续页身份随调用者传递，未再维护一份分页缓存。
use super::super::types::{TaskRun, TaskRunPage, TaskRunStatus};
use super::{RunSummary, StoreError, TaskRuntimeStore};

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

impl TaskRuntimeStore {
    pub(super) fn current_run_headers(
        &self,
        query: &RunHeaderQuery<'_>,
    ) -> Result<Vec<TaskRun>, StoreError> {
        self.repository.run_headers(query).map_err(Into::into)
    }

    pub(super) fn current_run_summaries(
        &self,
        query: &RunHeaderQuery<'_>,
    ) -> Result<Vec<RunSummary>, StoreError> {
        self.repository.run_summaries(query).map_err(Into::into)
    }

    /// 有界按键查询。使用最初的上界和最后一条实际返回记录，额外一行仅用于确认还有下一页。
    pub(super) fn task_run_page(
        &self,
        workspace_id: &str,
        workspace_generation: &str,
        statuses: &[TaskRunStatus],
        limit: usize,
        continuation: Option<&str>,
    ) -> Result<TaskRunPage, StoreError> {
        if !(1..=20).contains(&limit) || workspace_generation.is_empty() {
            return Err(StoreError::InvalidPlan(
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
                    return Err(StoreError::InvalidPlan(
                        "task continuation is too long".into(),
                    ));
                }
                let cursor: TaskRunContinuation = serde_json::from_str(value).map_err(|error| {
                    StoreError::InvalidPlan(format!("invalid task continuation: {error}"))
                })?;
                if cursor.version != 1
                    || cursor.workspace_id != workspace_id
                    || cursor.workspace_generation != workspace_generation
                    || cursor.statuses != status_keys
                    || cursor.limit != limit
                    || cursor.after > cursor.upper
                {
                    return Err(StoreError::InvalidPlan(
                        "task continuation does not match this query; refresh the list".into(),
                    ));
                }
                Ok(cursor)
            })
            .transpose()?;
        let header_query = RunHeaderQuery {
            workspace_id: Some(workspace_id),
            statuses,
            visible_only: true,
            upper: cursor.as_ref().map(|value| &value.upper),
            after: cursor.as_ref().map(|value| &value.after),
            limit: Some(limit.saturating_add(1)),
            ..Default::default()
        };
        let mut items = self.current_run_headers(&header_query)?;
        let upper = cursor
            .map(|value| value.upper)
            .or_else(|| items.first().map(TaskRunPageKey::from));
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
                    .map_err(|error| StoreError::InvalidPlan(error.to_string()))?,
                ),
                _ => {
                    return Err(StoreError::InvalidPlan(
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
}
